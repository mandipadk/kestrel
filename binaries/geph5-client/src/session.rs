use anyctx::AnyCtx;
use anyhow::Context;
use bytes::Bytes;
use clone_macro::clone;
use ed25519_dalek::VerifyingKey;
use geph5_misc_rpc::{
    client_control::ConnectedInfo,
    exit::{ClientCryptHello, ClientExitCryptPipe, ClientHello, ExitHello, ExitHelloInner},
    read_prepend_length,
    tunnel_command::{RichTunnelCommand, RichTunnelResponse, TunnelCommand},
    write_prepend_length,
};

use geph5_rt::TimeoutExt;
use kestrel_braid::MuxStream;
use parking_lot::Mutex;
use picomux::{LivenessConfig, PicoMux, PingStats};
use rand::Rng;
use sillad::{EitherPipe, Pipe, dialer::Dialer as _};
use std::{
    collections::HashMap,
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use stdcode::StdcodeSerializeExt;

use crate::{
    auth::{IS_PLUS, get_connect_token},
    bw_accounting::{BwAccountant, bw_accounting_client_loop},
    china::is_chinese_host,
    client::CtxField,
    early_death::EARLY_DEATHS,
    get_dialer::{get_dialer, get_dialer_preferring},
    kestrel_links::{Links, Started},
    spoof_dns::fake_dns_backtranslate,
    stats::{stat_incr_num, stat_set_num},
    traffcount::TRAFF_COUNT,
};

use super::Config;

const MIN_TARGET_ACTIVE: usize = 6;
const MAX_TARGET_ACTIVE: usize = 10;
const MIN_MAX_TOTAL: usize = 16;
const MAX_MAX_TOTAL: usize = 24;

const SCALE_UP_STAGGER_SECS: (u64, u64) = (10, 30);
const SCALE_DOWN_COOLDOWN_SECS: (u64, u64) = (45, 120);
const IDLE_THRESHOLD_SECS: (u64, u64) = (120, 240);
const ROTATION_INTERVAL_SECS: (u64, u64) = (8 * 60, 12 * 60);
const ROTATION_RETRY_SECS: (u64, u64) = (60, 120);
const ACTIVE_DEMAND_WINDOW: Duration = Duration::from_secs(30);
const TUNNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// When a stream open times out, how long the session's peer gets to show it
/// is still there before the whole session counts as dead.
const OPEN_TIMEOUT_PROBE: Duration = Duration::from_secs(10);
/// After a wake, how long each session's peer gets to answer, across
/// `WAKE_PROBE_PINGS` pings, before the session counts as dead: a phone back
/// on cellular or Wi-Fi rejoining can take several seconds to pass traffic,
/// and the sessions (calls, SSH) are what a wake is meant to keep. New
/// connections don't wait on it while another session answers.
const WAKE_PROBE_WITHIN: Duration = Duration::from_secs(12);
const WAKE_PROBE_PINGS: u32 = 3;
const MIN_QUALITY_SCORE_MS: f64 = 10.0;
const DEFAULT_QUALITY_SCORE_MS: f64 = 100.0;

static SESSION_POOL: CtxField<SessionPool> = |_| SessionPool::new();
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct PoolLimits {
    target_active: usize,
    max_total: usize,
    allow_rotation: bool,
}

impl PoolLimits {
    fn for_config(cfg: &Config) -> Self {
        if cfg.diagnostic_route.is_some() {
            return Self {
                target_active: 1,
                max_total: 1,
                allow_rotation: false,
            };
        }
        let mut rng = rand::rng();
        let target_active = rng.random_range(MIN_TARGET_ACTIVE..=MAX_TARGET_ACTIVE);
        let max_total = rng
            .random_range(MIN_MAX_TOTAL..=MAX_MAX_TOTAL)
            .max(target_active + 4);
        Self {
            target_active,
            max_total,
            allow_rotation: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionState {
    Active,
    Draining,
}

struct SessionUseCounter {
    live_uses: AtomicUsize,
    zero_notify: async_event::Event,
}

impl SessionUseCounter {
    fn new() -> Self {
        Self {
            live_uses: AtomicUsize::new(0),
            zero_notify: async_event::Event::new(),
        }
    }

    fn count(&self) -> usize {
        self.live_uses.load(Ordering::Acquire)
    }

    fn acquire(self: &Arc<Self>) -> SessionUseGuard {
        self.live_uses.fetch_add(1, Ordering::AcqRel);
        SessionUseGuard(self.clone())
    }

    async fn wait_for_zero(&self) {
        self.zero_notify
            .wait_until(|| (self.count() == 0).then_some(()))
            .await;
    }
}

struct SessionUseGuard(Arc<SessionUseCounter>);

impl Drop for SessionUseGuard {
    fn drop(&mut self) {
        if self.0.live_uses.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.zero_notify.notify_all();
        }
    }
}

/// Wraps a session's stream so dropping the returned pipe automatically
/// decrements the parent session's active-stream counter for graceful draining.
struct TrackedPipe {
    inner: MuxStream,
    _guard: SessionUseGuard,
}

impl AsyncRead for TrackedPipe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TrackedPipe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl Pipe for TrackedPipe {
    fn protocol(&self) -> &str {
        self.inner.protocol()
    }

    fn remote_addr(&self) -> Option<&str> {
        self.inner.remote_addr()
    }

    fn shared_secret(&self) -> Option<&[u8]> {
        self.inner.shared_secret()
    }
}

#[derive(Default)]
struct LatencyTracker {
    stats: Option<PingStats>,
    last_mux_ping_seq: u64,
}

impl LatencyTracker {
    fn sync_mux_ping(&mut self, mux: &Mux) {
        if let Some(mux_stats) = mux.ping_stats()
            && mux_stats.seq != self.last_mux_ping_seq
        {
            self.last_mux_ping_seq = mux_stats.seq;
            PingStats::record(&mut self.stats, mux_stats.last);
        }
    }

    fn record_sample(&mut self, sample: Duration) -> PingStats {
        PingStats::record(&mut self.stats, sample);
        self.stats.expect("stats initialized by record")
    }
}

/// What carries a session's streams.
enum Mux {
    /// One connection, and the session ends with it.
    Pico(PicoMux),
    /// Kestrel: as many connections as it takes, one after another or several
    /// at once.
    Links(Links),
}

impl Mux {
    async fn open(&self, metadata: &[u8]) -> std::io::Result<MuxStream> {
        match self {
            Mux::Pico(mux) => Ok(mux.open(metadata).await?.into()),
            Mux::Links(links) => links.open(metadata).await,
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Mux::Pico(mux) => mux.is_alive(),
            Mux::Links(links) => links.is_alive(),
        }
    }

    /// Alive, and with a way through at the moment.
    fn is_connected(&self) -> bool {
        match self {
            Mux::Pico(mux) => mux.is_alive(),
            Mux::Links(links) => links.is_connected(),
        }
    }

    fn outlives_connections(&self) -> bool {
        matches!(self, Mux::Links(_))
    }

    fn kill(&self, why: &'static str) {
        match self {
            Mux::Pico(mux) => mux.kill(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                why,
            )),
            Mux::Links(links) => links.kill(why),
        }
    }

    async fn wait_until_dead(&self) -> anyhow::Result<()> {
        match self {
            Mux::Pico(mux) => mux.wait_until_dead().await,
            Mux::Links(links) => Err(anyhow::anyhow!(links.ended().await)),
        }
    }

    /// Checks the peer is there. A session on one connection dies if it says
    /// nothing within `timeout`; one on links looks for another.
    fn probe(&self, timeout: Duration) {
        match self {
            Mux::Pico(mux) => mux.probe(timeout),
            Mux::Links(links) => links.check(),
        }
    }

    fn probe_after_sleep(&self, within: Duration, pings: u32) {
        match self {
            Mux::Pico(mux) => mux.probe_after_sleep(within, pings),
            Mux::Links(links) => links.woke(),
        }
    }

    fn ping_stats(&self) -> Option<PingStats> {
        match self {
            Mux::Pico(mux) => mux.ping_stats(),
            // (opening streams measures it)
            Mux::Links(_) => None,
        }
    }
}

struct ConnectedSession {
    id: u64,
    exit_pubkey: [u8; 32],
    exit_label: String,
    bridge_addr: SocketAddr,
    connected_info: ConnectedInfo,
    connected_at: Instant,
    mux: Arc<Mux>,
    accounting: Arc<BwAccountant>,
    uses: Arc<SessionUseCounter>,
    pending_opens: AtomicUsize,
    latency: Mutex<LatencyTracker>,
    state: Mutex<SessionState>,
    retire_notify: async_event::Event,
    /// Kestrel: which of the device's exits this session is on, and the slot
    /// holding the exit in use. All new streams go to that exit, so sites see
    /// one address; sessions on another exit only drain.
    kestrel_exit: Option<(usize, Arc<AtomicUsize>)>,
}

impl ConnectedSession {
    fn is_active(&self) -> bool {
        *self.state.lock() == SessionState::Active && self.mux.is_alive() && self.on_exit_in_use()
    }

    /// Kestrel: whether this session is on the exit in use (always true for
    /// other sessions).
    fn on_exit_in_use(&self) -> bool {
        self.kestrel_exit
            .as_ref()
            .is_none_or(|(idx, slot)| slot.load(Ordering::SeqCst) == *idx)
    }

    fn is_kestrel(&self) -> bool {
        self.kestrel_exit.is_some()
    }

    fn is_draining(&self) -> bool {
        *self.state.lock() == SessionState::Draining
    }

    fn retire(&self) {
        let mut state = self.state.lock();
        if *state != SessionState::Draining {
            *state = SessionState::Draining;
            drop(state);
            self.retire_notify.notify_all();
        }
    }

    fn record_rtt(&self, sample: Duration) -> PingStats {
        let mut tracker = self.latency.lock();
        tracker.sync_mux_ping(&self.mux);
        tracker.record_sample(sample)
    }

    fn latency_stats(&self) -> Option<PingStats> {
        let mut tracker = self.latency.lock();
        tracker.sync_mux_ping(&self.mux);
        tracker.stats
    }

    fn quality_score_ms(&self) -> Option<f64> {
        self.latency_stats().map(|stats| {
            let combined = stats.srtt + stats.jitter.saturating_mul(2);
            (combined.as_secs_f64() * 1000.0).max(MIN_QUALITY_SCORE_MS)
        })
    }
}

#[derive(Default)]
struct PoolInner {
    sessions: Vec<Arc<ConnectedSession>>,
    accountants: HashMap<[u8; 32], Arc<BwAccountant>>,
    last_open_at: Option<Instant>,
    opens_since_scale_up: usize,
}

struct PoolSnapshot {
    active_count: usize,
    total_count: usize,
    active_streams_on_active: usize,
    draining_streams: usize,
    last_open_at: Option<Instant>,
    opens_since_scale_up: usize,
    preferred_bridge: Option<SocketAddr>,
    /// Kestrel: a session here sees to its own connections.
    outlives_connections: bool,
}

struct SessionPool {
    inner: Mutex<PoolInner>,
    /// Incremented and notified whenever sessions are added, retired, or removed.
    state_version: AtomicU64,
    state_notify: async_event::Event,
    /// Incremented and notified whenever a new client connection is requested.
    activity_version: AtomicU64,
    activity_notify: async_event::Event,
}

impl SessionPool {
    fn new() -> Self {
        Self {
            inner: Mutex::new(PoolInner::default()),
            state_version: AtomicU64::new(0),
            state_notify: async_event::Event::new(),
            activity_version: AtomicU64::new(0),
            activity_notify: async_event::Event::new(),
        }
    }

    fn state_version(&self) -> u64 {
        self.state_version.load(Ordering::Acquire)
    }

    fn activity_version(&self) -> u64 {
        self.activity_version.load(Ordering::Acquire)
    }

    fn notify_state(&self) {
        self.state_version.fetch_add(1, Ordering::Release);
        self.state_notify.notify_all();
    }

    fn notify_activity(&self) {
        self.activity_version.fetch_add(1, Ordering::Release);
        self.activity_notify.notify_all();
    }

    async fn wait_state_change(&self, seen: u64) {
        self.state_notify
            .wait_until(|| (self.state_version() != seen).then_some(()))
            .await;
    }

    async fn wait_activity_change(&self, seen: u64) {
        self.activity_notify
            .wait_until(|| (self.activity_version() != seen).then_some(()))
            .await;
    }

    fn accountant_for(&self, exit_pubkey: [u8; 32]) -> Arc<BwAccountant> {
        self.inner
            .lock()
            .accountants
            .entry(exit_pubkey)
            .or_insert_with(|| Arc::new(BwAccountant::new()))
            .clone()
    }

    fn insert(&self, session: Arc<ConnectedSession>) {
        // Kestrel: the device moved to another exit while this one connected
        if !session.on_exit_in_use() {
            session.mux.kill("the device moved to another exit");
        }
        self.inner.lock().sessions.push(session);
        self.notify_state();
    }

    fn remove(&self, session_id: u64) {
        let mut inner = self.inner.lock();
        inner.sessions.retain(|s| s.id != session_id);
        let live_exits: Vec<[u8; 32]> = inner.sessions.iter().map(|s| s.exit_pubkey).collect();
        inner
            .accountants
            .retain(|pubkey, _| live_exits.contains(pubkey));
        drop(inner);
        self.notify_state();
    }

    fn reset_scale_up_opens(&self) {
        self.inner.lock().opens_since_scale_up = 0;
    }

    fn snapshot(&self) -> PoolSnapshot {
        let inner = self.inner.lock();
        let mut active_count = 0;
        let mut active_streams_on_active = 0;
        let mut draining_streams = 0;
        let mut newest_active: Option<&Arc<ConnectedSession>> = None;

        for s in &inner.sessions {
            let uses = s.uses.count();
            if s.is_active() {
                active_count += 1;
                active_streams_on_active += uses;
                if newest_active.is_none_or(|cur| s.connected_at >= cur.connected_at) {
                    newest_active = Some(s);
                }
            } else {
                draining_streams += uses;
            }
        }

        PoolSnapshot {
            active_count,
            total_count: inner.sessions.len(),
            active_streams_on_active,
            draining_streams,
            last_open_at: inner.last_open_at,
            opens_since_scale_up: inner.opens_since_scale_up,
            preferred_bridge: newest_active.map(|s| s.bridge_addr),
            outlives_connections: inner
                .sessions
                .iter()
                .any(|s| s.is_active() && s.mux.outlives_connections()),
        }
    }

    /// Picks an active session using inverse-square quality weighting
    /// (`weight = 1 / cost^2`, where `cost = (srtt + 2 * jitter) * (1 + 0.25 * pending_opens)`),
    /// atomically acquiring a `SessionUseGuard` under the pool lock so a concurrent
    /// `retire` cannot close the session before the stream is tracked.
    fn select_session(
        &self,
        exclude_id: Option<u64>,
        record_activity: bool,
    ) -> Option<(Arc<ConnectedSession>, SessionUseGuard)> {
        let mut inner = self.inner.lock();
        if record_activity {
            inner.last_open_at = Some(Instant::now());
            inner.opens_since_scale_up = inner.opens_since_scale_up.saturating_add(1);
        }

        let candidates: Vec<&Arc<ConnectedSession>> = inner
            .sessions
            .iter()
            .filter(|s| s.is_active() && Some(s.id) != exclude_id)
            .collect();

        if candidates.is_empty() {
            drop(inner);
            if record_activity {
                self.notify_activity();
            }
            return None;
        }

        let mut known_scores: Vec<f64> = candidates
            .iter()
            .filter_map(|s| s.quality_score_ms())
            .collect();
        let median_ms = median_f64(&mut known_scores).unwrap_or(DEFAULT_QUALITY_SCORE_MS);

        let weights: Vec<f64> = candidates
            .iter()
            .map(|s| {
                let base_ms = s.quality_score_ms().unwrap_or(median_ms);
                let pending = s.pending_opens.load(Ordering::Relaxed) as f64;
                session_weight(base_ms, pending)
            })
            .collect();

        let chosen_idx = weighted_pick_index(&weights, rand::rng().random::<f64>());
        let chosen = candidates[chosen_idx].clone();
        let guard = chosen.uses.acquire();
        drop(inner);

        if record_activity {
            self.notify_activity();
        }
        Some((chosen, guard))
    }

    /// Retires one `Active` session (never `exclude_id`) to `Draining` on periodic
    /// rotation: prefers a clear latency outlier (>1.5x median score), otherwise
    /// retires the active session with the fewest live streams (tie-breaking by oldest).
    fn retire_for_rotation(&self, exclude_id: u64) -> Option<(u64, usize)> {
        let inner = self.inner.lock();
        let candidates: Vec<&Arc<ConnectedSession>> = inner
            .sessions
            .iter()
            .filter(|s| s.is_active() && s.id != exclude_id)
            .collect();
        if candidates.is_empty() {
            return None;
        }

        let mut scores: Vec<f64> = candidates
            .iter()
            .filter_map(|s| s.quality_score_ms())
            .collect();
        let median_ms = median_f64(&mut scores);

        let outlier = median_ms.and_then(|med| {
            candidates
                .iter()
                .filter_map(|s| s.quality_score_ms().map(|score| (*s, score)))
                .filter(|(_, score)| *score > med * 1.5)
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(s, _)| s)
        });

        let victim = outlier.unwrap_or_else(|| {
            candidates
                .iter()
                .copied()
                .min_by_key(|s| (s.uses.count(), s.connected_at, s.id))
                .expect("candidates non-empty")
        });

        victim.retire();
        let retired_id = victim.id;
        let remaining_streams = victim.uses.count();
        drop(inner);
        self.notify_state();
        Some((retired_id, remaining_streams))
    }

    /// Retires one `Active` session to `Draining` when scaling down while idle.
    /// Picks the session with the fewest live uses (tie-breaking by oldest) so
    /// 0-stream sessions close immediately while sessions with active streams
    /// finish uninterrupted.
    fn retire_for_scale_down(&self) -> Option<(u64, usize)> {
        let inner = self.inner.lock();
        let active: Vec<&Arc<ConnectedSession>> =
            inner.sessions.iter().filter(|s| s.is_active()).collect();
        if active.len() <= 1 {
            return None;
        }
        let victim = active
            .into_iter()
            .min_by_key(|s| (s.uses.count(), s.connected_at, s.id))?;
        victim.retire();
        let retired_id = victim.id;
        let remaining_streams = victim.uses.count();
        drop(inner);
        self.notify_state();
        Some((retired_id, remaining_streams))
    }

    /// Chooses one carrier session per distinct exit pubkey currently in the pool
    /// for the single `!bw-accounting-2` stream. Prefers keeping an existing
    /// `Active` carrier, otherwise picks the oldest `Active` session, and falls
    /// back to a `Draining` session only if no `Active` session exists for that exit.
    fn desired_bw_carriers(
        &self,
        current_carriers: &HashMap<[u8; 32], u64>,
    ) -> HashMap<[u8; 32], Arc<ConnectedSession>> {
        let inner = self.inner.lock();
        let mut by_exit: HashMap<[u8; 32], Vec<&Arc<ConnectedSession>>> = HashMap::new();
        for s in &inner.sessions {
            if s.mux.is_alive() {
                by_exit.entry(s.exit_pubkey).or_default().push(s);
            }
        }

        let mut desired = HashMap::with_capacity(by_exit.len());
        for (exit_pubkey, sessions) in by_exit {
            let current_id = current_carriers.get(&exit_pubkey).copied();
            if let Some(existing) = current_id.and_then(|id| {
                sessions
                    .iter()
                    .copied()
                    .find(|s| s.id == id && s.is_active())
            }) {
                desired.insert(exit_pubkey, existing.clone());
                continue;
            }
            if let Some(active) = sessions
                .iter()
                .copied()
                .filter(|s| s.is_active())
                .min_by_key(|s| (s.connected_at, s.id))
            {
                desired.insert(exit_pubkey, active.clone());
            } else if let Some(existing) = current_id.and_then(|id| {
                sessions.iter().copied().find(|s| s.id == id)
            }) {
                desired.insert(exit_pubkey, existing.clone());
            } else if let Some(draining) = sessions
                .into_iter()
                .min_by_key(|s| (s.connected_at, s.id))
            {
                desired.insert(exit_pubkey, draining.clone());
            }
        }
        desired
    }

    fn connected_infos(&self) -> Vec<ConnectedInfo> {
        let inner = self.inner.lock();
        let active: Vec<ConnectedInfo> = inner
            .sessions
            .iter()
            .filter(|s| s.is_active() && s.mux.is_connected())
            .map(|s| s.connected_info.clone())
            .collect();
        if !active.is_empty() {
            return active;
        }
        inner
            .sessions
            .iter()
            .filter(|s| s.mux.is_connected())
            .map(|s| s.connected_info.clone())
            .collect()
    }

    fn has_connected(&self) -> bool {
        self.inner.lock().sessions.iter().any(|s| s.mux.is_connected())
    }
}

pub(crate) fn connected_infos(ctx: &AnyCtx<Config>) -> Vec<ConnectedInfo> {
    ctx.get(SESSION_POOL).connected_infos()
}

/// Kestrel: how the sessions that outlive their connections are doing.
pub(crate) fn links_report(ctx: &AnyCtx<Config>) -> Vec<serde_json::Value> {
    ctx.get(SESSION_POOL)
        .inner
        .lock()
        .sessions
        .iter()
        .filter_map(|s| match &*s.mux {
            Mux::Links(links) => Some(links.report()),
            Mux::Pico(_) => None,
        })
        .collect()
}

pub(crate) fn has_connected_sessions(ctx: &AnyCtx<Config>) -> bool {
    ctx.get(SESSION_POOL).has_connected()
}

impl SessionPool {
    /// Kestrel: ends every session that is no longer on the exit in use, open
    /// streams and all, so sites never see the device at two addresses (the
    /// apps reconnect those streams through the new exit).
    fn close_off_exit(&self) {
        let closed = self.kill_where(|s| !s.on_exit_in_use(), "the device moved to another exit");
        if closed > 0 {
            tracing::info!(closed, "closed the sessions on the exit we left");
        }
    }

    /// Ends the sessions `which` picks at once, streams and all.
    fn kill_where(&self, which: impl Fn(&ConnectedSession) -> bool, why: &'static str) -> usize {
        let inner = self.inner.lock();
        let mut killed = 0;
        for s in inner.sessions.iter().filter(|s| which(s)) {
            s.mux.kill(why);
            killed += 1;
        }
        drop(inner);
        self.notify_state();
        killed
    }
}

impl SessionPool {
    /// After a sleep: checks every session is still answering; one that
    /// doesn't within `WAKE_PROBE_WITHIN` closes. Every session gets pinged,
    /// however recently it was heard: on Apple devices the clock stops
    /// while the device sleeps, so the last packet before the sleep can look
    /// moments old.
    fn probe_all_after_sleep(&self) {
        for s in self.inner.lock().sessions.iter() {
            s.mux.probe_after_sleep(WAKE_PROBE_WITHIN, WAKE_PROBE_PINGS);
        }
    }

    /// The device is on another network: sessions that outlive their
    /// connections are told, and make new ones there.
    fn move_to_new_network(&self) {
        for s in self.inner.lock().sessions.iter() {
            if let Mux::Links(links) = &*s.mux {
                links.network_changed();
            }
        }
    }

    /// Disguised addresses were just looked up: sessions that outlive their
    /// connections and have none left try again now.
    fn new_addresses(&self) {
        for s in self.inner.lock().sessions.iter() {
            if let Mux::Links(links) = &*s.mux {
                links.new_addresses();
            }
        }
    }

    /// Kestrel: checks every session on exit `idx` is still answering.
    fn probe_exit(&self, idx: usize) {
        for s in self.inner.lock().sessions.iter() {
            if s.kestrel_exit.as_ref().is_some_and(|(i, _)| *i == idx) {
                s.mux.probe(crate::kestrel_exits::PING_TIMEOUT);
            }
        }
    }
}

/// Starts over now: wakes the session manager out of any retry backoff (and
/// forgets the failures behind it), and closes every session so the next
/// ones are dialled on the network as it is now.
struct Reconnect {
    epoch: AtomicU64,
    notify: async_event::Event,
}

static RECONNECT: CtxField<Reconnect> = |_| Reconnect {
    epoch: AtomicU64::new(0),
    notify: async_event::Event::new(),
};

/// For the apps on wake or a network change (`kestrel_network_changed`):
/// closes every session (on a wake, only the ones that stop answering: a
/// short sleep leaves calls, SSH and downloads alive on the same network),
/// drops the retry backoff and early-death penalties, and (Kestrel)
/// rechecks which exit is fastest. "addresses" only hands over disguised
/// addresses the tunnel just looked up: it closes nothing and starts no
/// exit race (which could move the device and close its sessions); it
/// only ends the backoff, so a dial waiting for them goes now. Returns the
/// sessions closed at once.
pub(crate) fn reconnect(ctx: &AnyCtx<Config>, reason: &str) -> usize {
    let pool = ctx.get(SESSION_POOL);
    let closed = match reason {
        "wake" => {
            pool.probe_all_after_sleep();
            0
        }
        "addresses" => {
            pool.new_addresses();
            0
        }
        // a session that can move to the new network does
        _ => {
            crate::kestrel_links::forget_network(ctx);
            pool.move_to_new_network();
            pool.kill_where(|s| !s.mux.outlives_connections(), "reconnecting")
        }
    };
    ctx.get(EARLY_DEATHS).clear();
    let r = ctx.get(RECONNECT);
    r.epoch.fetch_add(1, Ordering::SeqCst);
    r.notify.notify_all();
    if reason != "addresses" {
        crate::kestrel_exits::rerace_soon(ctx);
    }
    tracing::info!(reason, closed, "reconnecting now");
    closed
}

/// Kestrel: the exit in use changed; sessions on the old one close.
pub(crate) fn exit_switched(ctx: &AnyCtx<Config>) {
    ctx.get(SESSION_POOL).close_off_exit();
}

/// Kestrel: ends every session, so new ones are dialled with what the engine
/// knows now (a disguised address just learnt).
pub(crate) fn close_all_sessions(ctx: &AnyCtx<Config>) {
    let n = ctx
        .get(SESSION_POOL)
        .kill_where(|_| true, "closed to dial again");
    tracing::info!(sessions = n, "closed every session");
}

/// Kestrel: ends the sessions opened before the device had an exit list, so
/// its connections start over on the list (one exit for all of them).
pub(crate) fn close_sessions_without_exit(ctx: &AnyCtx<Config>) {
    ctx.get(SESSION_POOL)
        .kill_where(|s| !s.is_kestrel(), "moving onto the exit list");
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) * 0.5)
    }
}

fn session_weight(base_ms: f64, pending_opens: f64) -> f64 {
    let cost = base_ms.max(MIN_QUALITY_SCORE_MS) * (1.0 + 0.25 * pending_opens);
    1.0 / (cost * cost)
}

fn weighted_pick_index(weights: &[f64], unit_sample: f64) -> usize {
    debug_assert!(!weights.is_empty());
    let total: f64 = weights.iter().copied().sum();
    if !total.is_finite() || total <= 0.0 {
        return 0;
    }
    let mut target = unit_sample.clamp(0.0, 1.0 - f64::EPSILON) * total;
    for (idx, &w) in weights.iter().enumerate() {
        target -= w;
        if target < 0.0 {
            return idx;
        }
    }
    weights.len() - 1
}

fn bridge_addr_for_session(
    remote_addr: Option<SocketAddr>,
    exit: &geph5_broker_protocol::ExitDescriptor,
) -> Option<SocketAddr> {
    remote_addr.filter(|remote_addr| remote_addr.ip() != exit.c2e_listen.ip())
}

fn exit_log_label(exit: &geph5_broker_protocol::ExitDescriptor) -> String {
    let exit_ip = exit.b2e_listen.ip();
    if exit.city.is_empty() {
        exit_ip.to_string()
    } else {
        format!("{}/{exit_ip}", exit.city)
    }
}

pub async fn open_conn(
    ctx: &AnyCtx<Config>,
    protocol: &str,
    dest_addr: &str,
) -> anyhow::Result<Box<dyn sillad::Pipe>> {
    let dest_addr = if let Ok(sock_addr) = SocketAddr::from_str(dest_addr) {
        if let IpAddr::V4(v4) = sock_addr.ip() {
            if let Some(orig) = fake_dns_backtranslate(ctx, v4) {
                format!("{orig}:{}", sock_addr.port())
            } else {
                dest_addr.to_string()
            }
        } else {
            dest_addr.to_string()
        }
    } else {
        dest_addr.to_string()
    };

    // Whitelisted (China/LAN) passthrough bypasses the tunnel with a direct
    // connection. It is only valid for TCP: `connect_addrs` opens a TCP socket,
    // so routing a UDP flow here would frame datagrams into a byte stream the
    // peer never understands. UDP to a whitelisted host falls through to the
    // tunnel instead.
    if protocol == "tcp"
        && let Some((dest_host, dest_port)) = dest_addr.rsplit_once(":")
        && whitelist_host(ctx, dest_host)
    {
        let addrs: Vec<SocketAddr> = if let Ok(port) = dest_port.parse::<u16>()
            && needs_direct_china_resolution(ctx, dest_host)
        {
            crate::china::resolve_via_alidns(dest_host, port).await?
        } else {
            tokio::net::lookup_host(&dest_addr).await?.collect()
        };
        tracing::debug!(
            dest_addr = debug(dest_addr),
            "passing through whitelisted address"
        );
        return Ok(Box::new(crate::bound_dialer::connect_addrs(&addrs).await?));
    }

    let cmd = RichTunnelCommand {
        protocol: protocol.to_string(),
        host: dest_addr.to_string(),
    };

    let (session, guard) = wait_for_session(ctx).await;
    // One limit for the whole open, retries and all, counted from here.
    let give_up_at = Instant::now() + TUNNEL_OPEN_TIMEOUT;
    let refusals_seen = crate::kestrel_exits::refusal_count(ctx);
    let mut err = match open_tunnel_on_session(ctx, &session, &cmd).await {
        Ok(conn) => return Ok(wrap_stream(ctx, &session, conn, guard)),
        Err(OpenTunnelError::RemoteRejected(err)) => return Err(err),
        Err(OpenTunnelError::Transport(err)) => err,
    };
    drop(guard);
    if session.mux.is_alive() {
        // only this stream failed; the session is fine
        tracing::warn!(
            session_id = session.id,
            bridge = %session.bridge_addr,
            protocol,
            host = %dest_addr,
            err = %format_args!("{err:#}"),
            "tunnel open failed on session"
        );
        return Err(err);
    }

    // The session died under the open: it was dead already (after a wake,
    // a session that died during the sleep is offered until its probe
    // fails) or died just then. The connection isn't at fault, so it goes
    // to another session, waiting for one as a new connection would (a
    // replacement when every session died), within the same limit. If an
    // exit refuses this device meanwhile (its key was revoked), no
    // replacement is coming: it fails at once, saying why.
    let mut dead_session = session;
    loop {
        let (next, next_guard) = match wait_for_session_until(ctx, give_up_at, refusals_seen).await
        {
            Waited::Session(next, next_guard) => (next, next_guard),
            Waited::Refused(why) => {
                tracing::warn!(
                    session_id = dead_session.id,
                    protocol,
                    host = %dest_addr,
                    refusal = why.as_str(),
                    "tunnel open failed: its session died and the exit refuses this device"
                );
                return Err(anyhow::anyhow!("the exit refused this device: {why}"));
            }
            Waited::TimedOut => {
                tracing::warn!(
                    session_id = dead_session.id,
                    bridge = %dead_session.bridge_addr,
                    protocol,
                    host = %dest_addr,
                    err = %format_args!("{err:#}"),
                    "tunnel open failed: its session died and no other came up in time"
                );
                return Err(err);
            }
        };
        tracing::debug!(
            failed_session_id = dead_session.id,
            fallback_session_id = next.id,
            protocol,
            host = %dest_addr,
            err = %format_args!("{err:#}"),
            "session died under a tunnel open; retrying on another"
        );
        let remaining = give_up_at.saturating_duration_since(Instant::now());
        match open_tunnel_on_session_with_timeout(ctx, &next, &cmd, remaining).await {
            Ok(conn) => return Ok(wrap_stream(ctx, &next, conn, next_guard)),
            Err(OpenTunnelError::RemoteRejected(retry_err)) => return Err(retry_err),
            Err(OpenTunnelError::Transport(retry_err)) => {
                drop(next_guard);
                if next.mux.is_alive() || Instant::now() >= give_up_at {
                    tracing::warn!(
                        session_id = next.id,
                        bridge = %next.bridge_addr,
                        protocol,
                        host = %dest_addr,
                        err = %format_args!("{retry_err:#}"),
                        "tunnel open failed on fallback session"
                    );
                    return Err(retry_err);
                }
                err = retry_err;
                dead_session = next;
            }
        }
    }
}

enum OpenTunnelError {
    RemoteRejected(anyhow::Error),
    Transport(anyhow::Error),
}

fn wrap_stream(
    ctx: &AnyCtx<Config>,
    session: &Arc<ConnectedSession>,
    mut conn: MuxStream,
    guard: SessionUseGuard,
) -> Box<dyn sillad::Pipe> {
    let ctx = ctx.clone();
    let accounting = session.accounting.clone();
    conn.set_on_read(clone!([ctx, accounting], move |n| {
        accounting.notify_bytes(&ctx, n);
        stat_incr_num(&ctx, "total_rx_bytes", n as _);
        ctx.get(TRAFF_COUNT).write().unwrap().incr(n as _);
    }));
    conn.set_on_write(clone!([ctx, accounting], move |n| {
        accounting.notify_bytes(&ctx, n);
        stat_incr_num(&ctx, "total_tx_bytes", n as _);
        ctx.get(TRAFF_COUNT).write().unwrap().incr(n as _);
    }));
    Box::new(TrackedPipe {
        inner: conn,
        _guard: guard,
    })
}

async fn wait_for_session(ctx: &AnyCtx<Config>) -> (Arc<ConnectedSession>, SessionUseGuard) {
    let pool = ctx.get(SESSION_POOL);
    pool.state_notify
        .wait_until(|| pool.select_session(None, true))
        .await
}

enum Waited {
    Session(Arc<ConnectedSession>, SessionUseGuard),
    /// An exit refused this device (why, in words).
    Refused(String),
    TimedOut,
}

/// Waits for a session to open a retried stream on, until `deadline`, or
/// until an exit refuses this device (after the first `refusals_seen`).
async fn wait_for_session_until(
    ctx: &AnyCtx<Config>,
    deadline: Instant,
    refusals_seen: u64,
) -> Waited {
    let pool = ctx.get(SESSION_POOL);
    let waited = async {
        tokio::select! {
            biased;
            (session, guard) = pool.state_notify.wait_until(|| pool.select_session(None, false)) => {
                Waited::Session(session, guard)
            }
            why = crate::kestrel_exits::refused_since(ctx, refusals_seen) => Waited::Refused(why),
        }
    };
    waited
        .timeout(deadline.saturating_duration_since(Instant::now()))
        .await
        .unwrap_or(Waited::TimedOut)
}

async fn open_tunnel_on_session(
    ctx: &AnyCtx<Config>,
    session: &Arc<ConnectedSession>,
    cmd: &RichTunnelCommand,
) -> Result<MuxStream, OpenTunnelError> {
    open_tunnel_on_session_with_timeout(ctx, session, cmd, TUNNEL_OPEN_TIMEOUT).await
}

async fn open_tunnel_on_session_with_timeout(
    ctx: &AnyCtx<Config>,
    session: &Arc<ConnectedSession>,
    cmd: &RichTunnelCommand,
    timeout: Duration,
) -> Result<MuxStream, OpenTunnelError> {
    session.pending_opens.fetch_add(1, Ordering::Relaxed);
    scopeguard::defer!({
        session.pending_opens.fetch_sub(1, Ordering::Relaxed);
    });

    if let Some(stats) = session.latency_stats() {
        stat_set_num(ctx, "ping", stats.srtt.as_secs_f64());
    }

    // Kestrel: every new stream checks the exit is there. Unless it was heard
    // from in the last second, a ping goes out; the owner's exits answer at
    // once, so a few seconds of silence means the exit is gone: the session
    // dies and the device fails over, rather than after the open timeout.
    if owner_exit(ctx, session) {
        session.mux.probe(crate::kestrel_exits::PING_TIMEOUT);
    }

    let cmd_str = TunnelCommand::Rich(cmd.clone()).to_string();
    let start = Instant::now();
    let (stream, open_response) = async {
        let mut stream = session
            .mux
            .open(cmd_str.as_bytes())
            .await
            .context("could not open stream on session")?;
        let open_response = geph5_misc_rpc::read_prepend_length(&mut stream)
            .await
            .context("could not read tunnel open response")?;
        anyhow::Ok((stream, open_response))
    }
    .timeout(timeout)
    .await
    .ok_or_else(|| {
        // Only this stream failed: the destination may just be slow. The
        // session dies only if its peer has gone silent too.
        session.mux.probe(if owner_exit(ctx, session) {
            crate::kestrel_exits::PING_TIMEOUT
        } else {
            OPEN_TIMEOUT_PROBE
        });
        OpenTunnelError::Transport(anyhow::anyhow!("tunnel open timed out after {timeout:?}"))
    })?
    .map_err(OpenTunnelError::Transport)?;

    let resp: RichTunnelResponse = serde_json::from_slice(&open_response)
        .context("could not parse tunnel open response")
        .map_err(OpenTunnelError::Transport)?;
    let open_ms = match resp {
        RichTunnelResponse::Success { open_ms, .. } => open_ms,
        RichTunnelResponse::Fail(error) => {
            tracing::debug!(
                session_id = session.id,
                bridge = %session.bridge_addr,
                protocol = %cmd.protocol,
                host = %cmd.host,
                err = %error,
                "tunnel open rejected by exit"
            );
            return Err(OpenTunnelError::RemoteRejected(anyhow::anyhow!(
                "exit failed to open tunnel: {error}"
            )));
        }
    };
    let total_elapsed = start.elapsed();
    let passive_rtt = match open_ms {
        Some(ms) => total_elapsed.saturating_sub(Duration::from_millis(ms as u64)),
        None => total_elapsed,
    };
    let stats = session.record_rtt(passive_rtt);
    stat_set_num(ctx, "ping", stats.srtt.as_secs_f64());
    tracing::debug!(
        session_id = session.id,
        bridge = %session.bridge_addr,
        protocol = %cmd.protocol,
        host = %cmd.host,
        rtt_ms = passive_rtt.as_millis(),
        remote_ms = open_ms,
        srtt_ms = stats.srtt.as_millis(),
        jitter_ms = stats.jitter.as_millis(),
        "tunnel opened"
    );
    // DNS isn't worth asking twice for; what else goes over UDP is meant to
    // cope with a lost packet, and better off for it than with a late one
    if cmd.protocol == "udp" && !cmd.host.ends_with(":53") {
        return Ok(stream.into_packets());
    }
    Ok(stream)
}

/// Kestrel: a device (no broker) whose sessions all go to the owner's exits.
fn is_kestrel_device(ctx: &AnyCtx<Config>) -> bool {
    ctx.init().kestrel_device.is_some() && ctx.init().broker.is_none()
}

/// Kestrel: whether `session` is to one of the owner's exits, which answer
/// pings at once (an exit-list session, or any session of a device).
fn owner_exit(ctx: &AnyCtx<Config>, session: &ConnectedSession) -> bool {
    session.is_kestrel() || is_kestrel_device(ctx)
}

fn rand_duration_secs((min_s, max_s): (u64, u64)) -> Duration {
    Duration::from_secs_f64(rand::rng().random_range(min_s as f64..=max_s as f64))
}

#[tracing::instrument(skip_all)]
pub async fn run_session(ctx: AnyCtx<Config>) -> Infallible {
    let limits = PoolLimits::for_config(ctx.init());
    tracing::info!(
        target_active = limits.target_active,
        max_total = limits.max_total,
        allow_rotation = limits.allow_rotation,
        "(re)starting session manager"
    );

    // Owned tasks: automatically aborted if `run_session` is cancelled.
    let _refresh = geph5_rt::spawn({
        let ctx = ctx.clone();
        async move {
            loop {
                let sleep_secs = rand::rng().random_range(1200..3600);
                tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
                let _ = get_dialer(&ctx).await;
            }
        }
    });

    let _bw_coordinator = geph5_rt::spawn(run_bw_accounting_coordinator(ctx.clone()));
    // Kestrel: every ~10 minutes (and on a network change), move back to the
    // faster exit if it is clearly faster
    let _rerace = geph5_rt::spawn(crate::kestrel_exits::rerace_loop(ctx.clone()));
    let reconnect = ctx.get(RECONNECT);
    let mut seen_reconnect = reconnect.epoch.load(Ordering::SeqCst);

    let pool = ctx.get(SESSION_POOL);
    let mut session_tasks = tokio::task::JoinSet::new();
    let mut consecutive_failures = 0.0f64;

    let idle_threshold = rand_duration_secs(IDLE_THRESHOLD_SECS);
    let now = Instant::now();
    let mut next_scale_up_at = now + rand_duration_secs(SCALE_UP_STAGGER_SECS);
    let mut next_scale_down_at = now + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
    let mut next_rotation_at = now + rand_duration_secs(ROTATION_INTERVAL_SECS);

    loop {
        while session_tasks.try_join_next().is_some() {}

        let reconnect_epoch = reconnect.epoch.load(Ordering::SeqCst);
        if reconnect_epoch != seen_reconnect {
            seen_reconnect = reconnect_epoch;
            consecutive_failures = 0.0;
        }

        let now = Instant::now();
        let seen_state = pool.state_version();
        let seen_activity = pool.activity_version();
        let snap = pool.snapshot();

        // Priority 1: Bootstrap whenever there are 0 active sessions (always allowed,
        // even if draining sessions occupy up to max_total).
        if snap.active_count == 0 {
            let timeout = dial_timeout(consecutive_failures);
            match establish_session(&ctx, None, timeout).await {
                Ok(established) => {
                    consecutive_failures = 0.0;
                    let session = established.session;
                    pool.insert(session.clone());
                    pool.reset_scale_up_opens();
                    log_session_connected(pool, &session, "bootstrap", "full_race", &established.timings);
                    session_tasks.spawn(drive_session(ctx.clone(), session));
                    let after = Instant::now();
                    next_scale_up_at = after + rand_duration_secs(SCALE_UP_STAGGER_SECS);
                    next_scale_down_at = after + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
                    next_rotation_at = after + rand_duration_secs(ROTATION_INTERVAL_SECS);
                }
                Err(err) => {
                    let wait = dial_backoff(consecutive_failures);
                    consecutive_failures += 1.0;
                    tracing::warn!(
                        wait_ms = wait.as_millis(),
                        err = %format_args!("{err:#}"),
                        "bootstrap session failed"
                    );
                    let woken = reconnect.notify.wait_until(|| {
                        (reconnect.epoch.load(Ordering::SeqCst) != seen_reconnect).then_some(())
                    });
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = woken => {}
                    }
                }
            }
            continue;
        }

        if snap.outlives_connections {
            // one session is enough: it adds and replaces connections itself
            tokio::select! {
                _ = pool.wait_state_change(seen_state) => {}
                Some(_) = session_tasks.join_next(), if !session_tasks.is_empty() => {}
            }
            continue;
        }

        // Priority 2: Continual graceful rotation via fresh full race (make-before-break).
        if limits.allow_rotation && now >= next_rotation_at {
            if snap.total_count < limits.max_total {
                let timeout = dial_timeout(consecutive_failures);
                match establish_session(&ctx, None, timeout).await {
                    Ok(established) => {
                        consecutive_failures = 0.0;
                        let session = established.session;
                        let new_id = session.id;
                        pool.insert(session.clone());
                        let retired = pool.retire_for_rotation(new_id);
                        log_session_connected(
                            pool,
                            &session,
                            "rotation",
                            "full_race",
                            &established.timings,
                        );
                        if let Some((retired_id, retired_streams)) = retired {
                            let after = pool.snapshot();
                            tracing::info!(
                                session_id = retired_id,
                                replaced_by = new_id,
                                reason = "rotation",
                                streams = retired_streams,
                                active = after.active_count,
                                draining = after.total_count.saturating_sub(after.active_count),
                                active_streams = after.active_streams_on_active,
                                draining_streams = after.draining_streams,
                                "session retired to draining"
                            );
                        }
                        session_tasks.spawn(drive_session(ctx.clone(), session));
                        next_rotation_at = Instant::now() + rand_duration_secs(ROTATION_INTERVAL_SECS);
                    }
                    Err(err) => {
                        consecutive_failures += 1.0;
                        tracing::warn!(
                            err = %format_args!("{err:#}"),
                            "rotation dial failed, keeping existing sessions"
                        );
                        next_rotation_at = Instant::now() + rand_duration_secs(ROTATION_RETRY_SECS);
                    }
                }
            } else {
                tracing::debug!(
                    total = snap.total_count,
                    max_total = limits.max_total,
                    active = snap.active_count,
                    draining = snap.total_count.saturating_sub(snap.active_count),
                    active_streams = snap.active_streams_on_active,
                    draining_streams = snap.draining_streams,
                    "skipping rotation while draining sessions remain at cap"
                );
                next_rotation_at = Instant::now() + rand_duration_secs(ROTATION_INTERVAL_SECS);
            }
            continue;
        }

        // Priority 3: Gradual activity-driven scale-up, preferring the newest
        // healthy active bridge before falling back to a full race.
        let has_active_demand = (snap.opens_since_scale_up >= 2
            && snap
                .last_open_at
                .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_DEMAND_WINDOW))
            || snap.active_streams_on_active > snap.active_count;

        if snap.active_count < limits.target_active
            && snap.total_count < limits.max_total
            && has_active_demand
            && now >= next_scale_up_at
        {
            let timeout = dial_timeout(consecutive_failures);
            let mode = if snap.preferred_bridge.is_some() {
                "preferred"
            } else {
                "full_race"
            };
            match establish_session(&ctx, snap.preferred_bridge, timeout).await {
                Ok(established) => {
                    consecutive_failures = 0.0;
                    let session = established.session;
                    pool.insert(session.clone());
                    pool.reset_scale_up_opens();
                    log_session_connected(pool, &session, "scale_up", mode, &established.timings);
                    session_tasks.spawn(drive_session(ctx.clone(), session));
                    let after = Instant::now();
                    next_scale_up_at = after + rand_duration_secs(SCALE_UP_STAGGER_SECS);
                    next_scale_down_at = after + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
                }
                Err(err) => {
                    let backoff = dial_backoff(consecutive_failures);
                    consecutive_failures += 1.0;
                    tracing::warn!(
                        backoff_ms = backoff.as_millis(),
                        err = %format_args!("{err:#}"),
                        "scale-up session failed"
                    );
                    next_scale_up_at =
                        Instant::now() + backoff.max(rand_duration_secs(SCALE_UP_STAGGER_SECS));
                }
            }
            continue;
        }

        // Priority 4: Gradual idle scale-down (sets excess active sessions to
        // Draining without interrupting any open streams).
        let is_idle = snap
            .last_open_at
            .is_none_or(|t| now.saturating_duration_since(t) >= idle_threshold)
            && snap.active_streams_on_active <= snap.active_count;

        if snap.active_count > 1 && is_idle && now >= next_scale_down_at {
            if let Some((retired_id, retired_streams)) = pool.retire_for_scale_down() {
                let after = pool.snapshot();
                tracing::debug!(
                    session_id = retired_id,
                    reason = "scale_down",
                    streams = retired_streams,
                    active = after.active_count,
                    draining = after.total_count.saturating_sub(after.active_count),
                    active_streams = after.active_streams_on_active,
                    draining_streams = after.draining_streams,
                    "session retired to draining"
                );
            }
            next_scale_down_at = Instant::now() + rand_duration_secs(SCALE_DOWN_COOLDOWN_SECS);
            continue;
        }

        // Compute the earliest next deadline and wait reactively.
        let mut next_wake = if limits.allow_rotation {
            next_rotation_at
        } else {
            now + Duration::from_secs(3600)
        };
        if snap.active_count < limits.target_active
            && snap.total_count < limits.max_total
            && has_active_demand
        {
            next_wake = next_wake.min(next_scale_up_at);
        }
        if snap.active_count > 1 {
            let idle_ready_at = snap
                .last_open_at
                .map(|t| t + idle_threshold)
                .unwrap_or(now);
            next_wake = next_wake.min(next_scale_down_at.max(idle_ready_at));
        }

        tokio::select! {
            _ = tokio::time::sleep_until(next_wake.into()) => {}
            _ = pool.wait_state_change(seen_state) => {}
            _ = pool.wait_activity_change(seen_activity) => {}
            Some(_) = session_tasks.join_next(), if !session_tasks.is_empty() => {}
        }
    }
}

fn dial_backoff(failures: f64) -> Duration {
    Duration::from_secs_f64((rand::rng().random_range(0.0..0.1) * failures.exp2()).min(120.0))
}

fn dial_timeout(failures: f64) -> Duration {
    Duration::from_secs_f64((rand::rng().random_range(30.0..60.0) * failures.exp2()).min(120.0))
}

struct EstablishTimings {
    dial_ms: u128,
    auth_ms: u128,
    level: Option<geph5_broker_protocol::AccountLevel>,
}

struct EstablishedSession {
    session: Arc<ConnectedSession>,
    timings: EstablishTimings,
}

fn log_session_connected(
    pool: &SessionPool,
    session: &ConnectedSession,
    reason: &'static str,
    mode: &'static str,
    timings: &EstablishTimings,
) {
    let snap = pool.snapshot();
    tracing::info!(
        session_id = session.id,
        reason,
        mode,
        protocol = %session.connected_info.protocol,
        bridge = %session.bridge_addr,
        exit = %session.exit_label,
        level = ?timings.level,
        dial_ms = timings.dial_ms,
        auth_ms = timings.auth_ms,
        active = snap.active_count,
        draining = snap.total_count.saturating_sub(snap.active_count),
        active_streams = snap.active_streams_on_active,
        draining_streams = snap.draining_streams,
        "session connected"
    );
}

async fn establish_session(
    ctx: &AnyCtx<Config>,
    preferred_addr: Option<SocketAddr>,
    timeout_time: Duration,
) -> anyhow::Result<EstablishedSession> {
    // Kestrel: a device with an exit list picks (and fails over between) exits
    if let Some(exits) = crate::kestrel_exits::candidates(ctx) {
        let dial_start = Instant::now();
        let (authed_pipe, pubkey, exit, idx) = crate::kestrel_exits::connect(ctx, exits)
            .timeout(timeout_time)
            .await
            .context("overall dial/mux/auth timeout")??;
        let addr: SocketAddr = authed_pipe
            .remote_addr()
            .context("dialed pipe has no remote address")?
            .parse()
            .context("invalid remote socket address")?;
        let timings = EstablishTimings {
            dial_ms: dial_start.elapsed().as_millis(),
            auth_ms: 0,
            level: None,
        };
        let slot = crate::kestrel_exits::active_slot(ctx);
        let single = ctx
            .init()
            .kestrel_device
            .as_ref()
            .is_some_and(|d| d.single_connection);
        let protocol = authed_pipe.protocol().to_string();
        let mux = if single {
            start_mux(authed_pipe, true)
        } else {
            let disguised = crate::kestrel_exits::link(ctx) == "disguised";
            match crate::kestrel_links::start(ctx, authed_pipe, idx, disguised).await? {
                Started::Links(links) => Mux::Links(links),
                Started::Pico(pipe) => start_mux(pipe, true),
            }
        };
        return finish_session(
            ctx,
            mux,
            protocol,
            pubkey,
            exit,
            addr,
            Instant::now(),
            timings,
            Some((idx, slot)),
        )
        .await;
    }
    let (authed_pipe, pubkey, exit, addr, connected_at, timings) = async {
        // Ensure we have valid connect credentials before fetching/dialing a
        // route so we don't spam connections to the exit while auth is still
        // minting a new epoch token.
        let (level, credentials) = session_credentials(ctx).await?;
        let (pubkey, exit, raw_dialer) = get_dialer_preferring(ctx, preferred_addr).await?;
        let dial_start = Instant::now();
        let raw_pipe = raw_dialer.dial().await.context("could not dial")?;
        let dial_ms = dial_start.elapsed().as_millis();
        let connected_at = Instant::now();
        let addr: SocketAddr = raw_pipe
            .remote_addr()
            .context("dialed pipe has no remote address")?
            .parse()
            .context("invalid remote socket address")?;

        let auth_start = Instant::now();
        let authed_pipe = client_auth(ctx, credentials, raw_pipe, pubkey)
            .await
            .inspect_err(|err| {
                if err.downcast_ref::<std::io::Error>().is_some() {
                    ctx.get(EARLY_DEATHS).record(addr, connected_at.elapsed());
                }
            })
            .context("could not client auth")?;
        let auth_ms = auth_start.elapsed().as_millis();

        anyhow::Ok((
            authed_pipe,
            pubkey,
            exit,
            addr,
            connected_at,
            EstablishTimings {
                dial_ms,
                auth_ms,
                level,
            },
        ))
    }
    .timeout(timeout_time)
    .await
    .context("overall dial/mux/auth timeout")??;
    let protocol = authed_pipe.protocol().to_string();
    // Kestrel: a device's sessions all go to the owner's exits, with or
    // without an exit list
    let mux = start_mux(authed_pipe, is_kestrel_device(ctx));
    finish_session(
        ctx,
        mux,
        protocol,
        pubkey,
        exit,
        addr,
        connected_at,
        timings,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_session(
    ctx: &AnyCtx<Config>,
    mux: Mux,
    protocol: String,
    pubkey: VerifyingKey,
    exit: geph5_broker_protocol::ExitDescriptor,
    addr: SocketAddr,
    connected_at: Instant,
    timings: EstablishTimings,
    kestrel_exit: Option<(usize, Arc<AtomicUsize>)>,
) -> anyhow::Result<EstablishedSession> {
    let connected_info = ConnectedInfo {
        protocol,
        exit: exit.clone(),
        bridge: bridge_addr_for_session(Some(addr), &exit),
    };
    // Register session metadata before exposing the session to the pool.
    mux.open(&serde_json::to_vec(&ctx.init().sess_metadata)?)
        .await
        .inspect_err(|_| {
            if kestrel_exit.is_none() {
                ctx.get(EARLY_DEATHS).record(addr, connected_at.elapsed())
            }
        })?;

    let exit_pubkey = pubkey.to_bytes();
    let accounting = ctx.get(SESSION_POOL).accountant_for(exit_pubkey);
    let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);

    let session = Arc::new(ConnectedSession {
        id,
        exit_pubkey,
        exit_label: exit_log_label(&exit),
        bridge_addr: addr,
        connected_info,
        connected_at,
        mux: Arc::new(mux),
        accounting,
        uses: Arc::new(SessionUseCounter::new()),
        pending_opens: AtomicUsize::new(0),
        latency: Mutex::new(LatencyTracker::default()),
        state: Mutex::new(SessionState::Active),
        retire_notify: async_event::Event::new(),
        kestrel_exit,
    });
    Ok(EstablishedSession { session, timings })
}

async fn wait_until_drained(session: &ConnectedSession) {
    session
        .retire_notify
        .wait_until(|| session.is_draining().then_some(()))
        .await;
    session.uses.wait_for_zero().await;
}

async fn drive_session(ctx: AnyCtx<Config>, session: Arc<ConnectedSession>) {
    let pool = ctx.get(SESSION_POOL);
    let death_err = tokio::select! {
        res = session.mux.wait_until_dead() => Some(res.err()),
        _ = wait_until_drained(&session) => None,
    };

    pool.remove(session.id);

    let after = pool.snapshot();
    let lifetime = session.connected_at.elapsed();
    let stats = session.latency_stats();
    let srtt_ms = stats.map(|s| s.srtt.as_millis());
    let jitter_ms = stats.map(|s| s.jitter.as_millis());

    match death_err {
        None => {
            tracing::info!(
                session_id = session.id,
                reason = "drained",
                bridge = %session.bridge_addr,
                exit = %session.exit_label,
                lifetime_s = lifetime.as_secs(),
                srtt_ms,
                jitter_ms,
                active = after.active_count,
                draining = after.total_count.saturating_sub(after.active_count),
                active_streams = after.active_streams_on_active,
                draining_streams = after.draining_streams,
                "session closed"
            );
            ctx.get(EARLY_DEATHS).record_healthy(session.bridge_addr);
        }
        Some(err) => {
            // Kestrel: sessions on one exit share its fate; check the others
            // now instead of waiting for each one's next stream or ping
            if let Some((idx, _)) = &session.kestrel_exit {
                pool.probe_exit(*idx);
            }
            let err_msg = err
                .map(|e| format!("{e:#}"))
                .unwrap_or_else(|| "mux closed".to_string());
            tracing::warn!(
                session_id = session.id,
                bridge = %session.bridge_addr,
                exit = %session.exit_label,
                lifetime_s = lifetime.as_secs(),
                srtt_ms,
                jitter_ms,
                streams = session.uses.count(),
                active = after.active_count,
                draining = after.total_count.saturating_sub(after.active_count),
                active_streams = after.active_streams_on_active,
                draining_streams = after.draining_streams,
                err = %err_msg,
                "session died"
            );
            // Kestrel: a device's own exits get no early-death delay: it
            // would cancel the exit in use's head start (sessions end early
            // on every wake or network change) and flip the device to the
            // other exit
            if session.is_kestrel() {
            } else if lifetime >= Duration::from_secs(5 * 60) {
                ctx.get(EARLY_DEATHS).record_healthy(session.bridge_addr);
            } else if !session.mux.is_alive() {
                ctx.get(EARLY_DEATHS).record(session.bridge_addr, lifetime);
            }
        }
    }
}

/// Maintains at most one `!bw-accounting-2` stream per distinct exit pubkey,
/// migrating it smoothly whenever its carrier session starts draining or dies.
async fn run_bw_accounting_coordinator(ctx: AnyCtx<Config>) {
    let pool = ctx.get(SESSION_POOL);
    let mut carriers: HashMap<[u8; 32], (u64, geph5_rt::Task<()>)> = HashMap::new();

    loop {
        let seen_state = pool.state_version();

        if !ctx.get(IS_PLUS).load(Ordering::SeqCst) {
            carriers.clear();
            tokio::select! {
                _ = pool.wait_state_change(seen_state) => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            continue;
        }

        let current_ids: HashMap<[u8; 32], u64> =
            carriers.iter().map(|(&k, &(id, _))| (k, id)).collect();
        let desired = pool.desired_bw_carriers(&current_ids);

        // Cancel carriers whose exit disappeared or whose session changed (e.g.
        // migrated off a draining session).
        carriers.retain(|exit_pubkey, (carrier_id, _)| {
            desired
                .get(exit_pubkey)
                .is_some_and(|session| session.id == *carrier_id)
        });

        for (exit_pubkey, session) in desired {
            if carriers.contains_key(&exit_pubkey) {
                continue;
            }
            let session_id = session.id;
            let ctx_clone = ctx.clone();
            let task = geph5_rt::spawn(async move {
                loop {
                    match session.mux.open(b"!bw-accounting-2").await {
                        Ok(stream) => {
                            if let Err(err) = bw_accounting_client_loop(
                                ctx_clone.clone(),
                                stream,
                                session.accounting.clone(),
                            )
                            .await
                            {
                                tracing::warn!(
                                    session_id,
                                    err = %format_args!("{err:#}"),
                                    "bw accounting stream ended"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::debug!(
                                session_id,
                                err = %format_args!("{err:#}"),
                                "failed to open bw accounting stream on carrier"
                            );
                        }
                    }
                    if !session.mux.is_alive() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
            carriers.insert(exit_pubkey, (session_id, task));
        }

        tokio::select! {
            _ = pool.wait_state_change(seen_state) => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// Whether a whitelisted host must be resolved via AliDNS instead of the system
/// resolver. Only Chinese *domains* (the LAN arm of `whitelist_host` only ever
/// matches IP literals, which need no resolution), and only in full-tunnel VPN
/// mode with `spoof_dns` on — where the system resolver's sole reachable
/// upstream is our own fake-DNS responder, so `lookup_host` would return a
/// fake-pool address and the direct dial would blackhole.
fn needs_direct_china_resolution(ctx: &AnyCtx<Config>, host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    ctx.init().spoof_dns && crate::bound_dialer::binding_active() && IpAddr::from_str(bare).is_err()
}

fn whitelist_host(ctx: &AnyCtx<Config>, host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    // Callers pass IPv6 literals bracketed (e.g. "[fd00::5]"); strip the
    // brackets so `IpAddr::from_str` below can parse them. Without this the
    // allow_lan IPv6 arms were unreachable and IPv6 LAN traffic was tunneled.
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if ctx.init().passthrough_china && is_chinese_host(host) {
        return true;
    }
    // Let local/LAN addresses bypass the tunnel and connect directly, unless the
    // user opted into a strict full tunnel.
    if ctx.init().allow_lan
        && let Ok(ip) = IpAddr::from_str(host)
    {
        return match ip {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            // IPv6 private ranges: loopback (::1), unique-local (fc00::/7),
            // link-local (fe80::/10).
            IpAddr::V6(v6) => {
                v6.is_loopback() || is_unique_local(v6) || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// IPv6 unique-local address (fc00::/7). `Ipv6Addr::is_unique_local` is unstable,
/// so check the prefix directly.
fn is_unique_local(addr: std::net::Ipv6Addr) -> bool {
    (addr.segments()[0] & 0xfe00) == 0xfc00
}

fn start_mux(authed_pipe: impl Pipe, kestrel: bool) -> Mux {
    let (read, write) = tokio::io::split(authed_pipe);
    let mut mux = PicoMux::new(read, write);
    if kestrel {
        // Kestrel: an idle session is checked every ~20 s, and dies after
        // three unanswered pings in a row with nothing else heard: a dead
        // link is noticed in about a minute
        mux.set_liveness_misses(crate::kestrel_exits::IDLE_PING_MISSES);
        mux.set_liveness(LivenessConfig {
            ping_interval: crate::kestrel_exits::IDLE_PING
                .mul_f64(rand::rng().random_range(0.9..=1.1)),
            timeout: crate::kestrel_exits::IDLE_PING_TIMEOUT,
        });
    } else {
        mux.set_liveness(LivenessConfig {
            ping_interval: Duration::from_secs(rand::rng().random_range(120..=180)),
            timeout: Duration::from_secs(30),
        });
    }
    mux.set_debloat(true);
    Mux::Pico(mux)
}

async fn session_credentials(
    ctx: &AnyCtx<Config>,
) -> anyhow::Result<(Option<geph5_broker_protocol::AccountLevel>, Bytes)> {
    Ok(if ctx.init().broker.is_none() {
        (None, Bytes::new())
    } else {
        let (level, token, sig) = get_connect_token(ctx)
            .await
            .context("cannot get connect token")?;
        (Some(level), (level, token, sig).stdcode().into())
    })
}

#[tracing::instrument(skip_all, fields(pubkey = hex::encode(pubkey.as_bytes())))]
pub(crate) async fn client_auth(
    ctx: &AnyCtx<Config>,
    credentials: Bytes,
    mut pipe: impl Pipe,
    pubkey: VerifyingKey,
) -> anyhow::Result<impl Pipe> {
    let server = pipe.remote_addr().unwrap_or("").to_string();

    // Kestrel devices always use full end-to-end authentication.
    let shared_secret = pipe
        .shared_secret()
        .filter(|_| ctx.init().kestrel_device.is_none())
        .map(|s| s.to_owned());
    match shared_secret {
        Some(ss) => {
            tracing::trace!(server, "using shared secret for authentication");
            let challenge = rand::random();
            let client_hello = ClientHello {
                credentials,
                crypt_hello: ClientCryptHello::SharedSecretChallenge(challenge),
            };
            write_prepend_length(&client_hello.stdcode(), &mut pipe).await?;

            let mac = blake3::keyed_hash(&challenge, &ss);
            let exit_response: ExitHello =
                stdcode::deserialize(&read_prepend_length(&mut pipe).await?)
                    .context("cannot deserialize exit hello")?;
            match exit_response.inner {
                ExitHelloInner::SharedSecretResponse(response_mac) => {
                    if mac == response_mac {
                        tracing::trace!(server, "authentication successful with shared secret");
                        Ok(EitherPipe::Left(pipe))
                    } else {
                        anyhow::bail!("authentication failed with shared secret");
                    }
                }
                _ => anyhow::bail!("unexpected response from server"),
            }
        }
        None => {
            tracing::trace!(server, "requiring full authentication");
            let my_esk = x25519_dalek::EphemeralSecret::random();
            // Kestrel: devices use the quantum-safe hybrid (X25519 + ML-KEM-768);
            // Geph's own exits only know plain X25519
            let kem = if ctx
                .init()
                .kestrel_device
                .as_ref()
                .is_some_and(|d| !d.classical_handshake)
                && ctx.init().broker.is_none()
            {
                Some(geph5_misc_rpc::kestrel_pq::DeviceKem::generate())
            } else {
                None
            };
            let crypt_hello = match &kem {
                Some((_, encapsulation_key)) => {
                    ClientCryptHello::X25519MlKem768((&my_esk).into(), encapsulation_key.clone())
                }
                None => ClientCryptHello::X25519((&my_esk).into()),
            };
            let credentials = match &ctx.init().kestrel_device {
                Some(device) if ctx.init().broker.is_none() => {
                    geph5_misc_rpc::kestrel::DeviceCredential::sign(device, &crypt_hello)?
                        .stdcode()
                        .into()
                }
                _ => credentials,
            };
            let client_hello = ClientHello {
                credentials,
                crypt_hello,
            };
            write_prepend_length(&client_hello.stdcode(), &mut pipe).await?;
            tracing::trace!(server, "wrote client hello");
            let exit_hello: ExitHello =
                stdcode::deserialize(&read_prepend_length(&mut pipe).await?)
                    .context("could not deserialize exit hello")?;
            tracing::trace!(server, "received exit hello");
            // verify the exit hello
            let signed_value = (&client_hello, &exit_hello.inner).stdcode();
            pubkey
                .verify_strict(&signed_value, &exit_hello.signature)
                .context("exit hello failed validation")?;
            match exit_hello.inner {
                ExitHelloInner::Reject(reason) => {
                    // Kestrel: an exit that knows this device says why (the
                    // answer is signed and checked above, so it is the exit's)
                    if let Some(refusal) = geph5_misc_rpc::kestrel::Refusal::from_reject(&reason) {
                        crate::kestrel_exits::note_refusal(ctx, &server, &refusal);
                        return Err(anyhow::Error::new(refusal));
                    }
                    anyhow::bail!("exit rejected our authentication attempt: {reason}")
                }
                ExitHelloInner::SharedSecretResponse(_) => {
                    anyhow::bail!(
                        "exit sent a shared-secret response to our full authentication request"
                    )
                }
                ExitHelloInner::X25519(_) if kem.is_some() => {
                    // we asked for the hybrid: a classical answer is a downgrade
                    anyhow::bail!("exit answered a quantum-safe hello with a classical one")
                }
                ExitHelloInner::X25519MlKem768(their_epk, ciphertext) => {
                    let Some((device_kem, _)) = &kem else {
                        anyhow::bail!("exit sent a quantum-safe answer we did not ask for")
                    };
                    let shared_secret = my_esk.diffie_hellman(&their_epk);
                    let kem_secret = device_kem.finish(&ciphertext)?;
                    let (write_key, read_key) = geph5_misc_rpc::kestrel_pq::session_keys(
                        shared_secret.as_bytes(),
                        &kem_secret,
                    );
                    tracing::debug!(server, "quantum-safe session keys agreed");
                    crate::kestrel_exits::clear_refusal(ctx);
                    Ok(EitherPipe::Right(ClientExitCryptPipe::new(
                        pipe, read_key, write_key,
                    )))
                }
                ExitHelloInner::X25519(their_epk) => {
                    crate::kestrel_exits::clear_refusal(ctx);
                    let shared_secret = my_esk.diffie_hellman(&their_epk);
                    let read_key = blake3::derive_key("e2c", shared_secret.as_bytes());
                    let write_key = blake3::derive_key("c2e", shared_secret.as_bytes());
                    Ok(EitherPipe::Right(ClientExitCryptPipe::new(
                        pipe, read_key, write_key,
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geph5_broker_protocol::ExitDescriptor;
    use isocountry::CountryCode;
    use std::net::{Ipv4Addr, SocketAddr};

    fn sample_exit() -> ExitDescriptor {
        ExitDescriptor {
            c2e_listen: SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 443)),
            b2e_listen: SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 8443)),
            country: CountryCode::USA,
            city: "Test".to_string(),
            load: 0.0,
            expiry: 0,
        }
    }

    fn dummy_session(
        id: u64,
        exit_pubkey: [u8; 32],
        connected_at: Instant,
    ) -> (Arc<ConnectedSession>, PicoMux) {
        let (a_write, b_read) = tokio::io::duplex(64);
        let (b_write, a_read) = tokio::io::duplex(64);
        let mux = Arc::new(Mux::Pico(PicoMux::new(a_read, a_write)));
        let peer_mux = PicoMux::new(b_read, b_write);
        let exit = sample_exit();
        let addr = SocketAddr::from((Ipv4Addr::new(203, 0, 113, id as u8), 443));
        let session = Arc::new(ConnectedSession {
            id,
            exit_pubkey,
            exit_label: exit_log_label(&exit),
            bridge_addr: addr,
            connected_info: ConnectedInfo {
                protocol: "test".into(),
                exit,
                bridge: Some(addr),
            },
            connected_at,
            mux,
            accounting: Arc::new(BwAccountant::new()),
            uses: Arc::new(SessionUseCounter::new()),
            pending_opens: AtomicUsize::new(0),
            latency: Mutex::new(LatencyTracker::default()),
            state: Mutex::new(SessionState::Active),
            retire_notify: async_event::Event::new(),
            kestrel_exit: None,
        });
        (session, peer_mux)
    }

    #[test]
    fn direct_session_does_not_report_bridge() {
        let exit = sample_exit();
        let direct_addr = SocketAddr::from((Ipv4Addr::new(198, 51, 100, 10), 443));
        assert_eq!(bridge_addr_for_session(Some(direct_addr), &exit), None);
    }

    #[test]
    fn bridged_session_reports_bridge() {
        let exit = sample_exit();
        let bridge_addr = SocketAddr::from((Ipv4Addr::new(203, 0, 113, 7), 9000));
        assert_eq!(
            bridge_addr_for_session(Some(bridge_addr), &exit),
            Some(bridge_addr)
        );
    }

    #[test]
    fn missing_remote_addr_does_not_report_bridge() {
        let exit = sample_exit();
        assert_eq!(bridge_addr_for_session(None, &exit), None);
    }

    #[test]
    fn exit_log_label_uses_city_and_ip() {
        let exit = sample_exit();
        assert_eq!(exit_log_label(&exit), "Test/198.51.100.10");
    }

    #[test]
    fn exit_log_label_falls_back_to_ip_when_city_missing() {
        let mut exit = sample_exit();
        exit.city.clear();
        assert_eq!(exit_log_label(&exit), "198.51.100.10");
    }

    #[test]
    fn inverse_square_weights_favor_faster_routes_without_starving_peers() {
        let fast = session_weight(80.0, 0.0);
        let close = session_weight(95.0, 0.0);
        let slow = session_weight(250.0, 0.0);

        // Near-equal sessions get comparable weights (~1.4x ratio).
        assert!(fast / close < 1.5);
        // A ~3x slower route gets ~10x less weight.
        assert!(fast / slow > 9.0);
        // Scale invariance: 2x faster is always 4x weight regardless of baseline RTT.
        assert!((session_weight(20.0, 0.0) / session_weight(40.0, 0.0) - 4.0).abs() < 1e-9);
        assert!((session_weight(150.0, 0.0) / session_weight(300.0, 0.0) - 4.0).abs() < 1e-9);
    }

    #[test]
    fn weighted_pick_index_respects_cumulative_weights() {
        let weights = [1.0, 3.0, 6.0];
        assert_eq!(weighted_pick_index(&weights, 0.0), 0);
        assert_eq!(weighted_pick_index(&weights, 0.09), 0);
        assert_eq!(weighted_pick_index(&weights, 0.11), 1);
        assert_eq!(weighted_pick_index(&weights, 0.39), 1);
        assert_eq!(weighted_pick_index(&weights, 0.41), 2);
        assert_eq!(weighted_pick_index(&weights, 0.9999), 2);
    }

    #[tokio::test]
    async fn draining_session_is_excluded_from_selection_and_waits_for_streams() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(1, [1; 32], t0);
        let (s2, _p2) = dummy_session(2, [1; 32], t0 + Duration::from_secs(1));
        pool.insert(s1.clone());
        pool.insert(s2.clone());

        // Hold an open stream guard on s1, then retire s1 to Draining.
        let guard = s1.uses.acquire();
        assert_eq!(pool.retire_for_rotation(2), Some((1, 1)));
        assert!(s1.is_draining());

        // New selections must never pick draining s1.
        for _ in 0..20 {
            let (picked, _g) = pool.select_session(None, false).unwrap();
            assert_eq!(picked.id, 2);
        }

        // wait_until_drained must stay pending while guard is held, then resolve immediately on drop.
        let drain_fut = wait_until_drained(&s1);
        tokio::pin!(drain_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut drain_fut)
                .await
                .is_err()
        );
        drop(guard);
        tokio::time::timeout(Duration::from_millis(100), drain_fut)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn scale_down_prefers_idle_session_and_migrates_bw_carrier() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let exit_pk = [9; 32];
        let (s1, _p1) = dummy_session(1, exit_pk, t0);
        let (s2, _p2) = dummy_session(2, exit_pk, t0 + Duration::from_secs(1));
        pool.insert(s1.clone());
        pool.insert(s2.clone());

        // s1 has an active stream; s2 has 0 streams.
        let _active_stream = s1.uses.acquire();
        // Scale down should retire s2 (fewest live uses), leaving s1 active.
        assert_eq!(pool.retire_for_scale_down(), Some((2, 0)));
        assert!(s2.is_draining());
        assert!(s1.is_active());

        // If s2 was the bw carrier, desired_bw_carriers migrates off draining s2 onto active s1.
        let mut current = HashMap::new();
        current.insert(exit_pk, 2);
        let desired = pool.desired_bw_carriers(&current);
        assert_eq!(desired.get(&exit_pk).map(|s| s.id), Some(1));

        // Never scales down below 1 active session.
        assert_eq!(pool.retire_for_scale_down(), None);
    }

    #[tokio::test]
    async fn rotation_retires_latency_outlier_before_older_healthy_sessions() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(1, [2; 32], t0);
        let (s2, _p2) = dummy_session(2, [2; 32], t0 + Duration::from_secs(10));
        let (s3, _p3) = dummy_session(3, [2; 32], t0 + Duration::from_secs(20));
        let (s4, _p4) = dummy_session(4, [2; 32], t0 + Duration::from_secs(30));

        // s1 and s2 are fast (50ms), s3 is a slow/jittery outlier (250ms), s4 is newly opened.
        s1.record_rtt(Duration::from_millis(50));
        s2.record_rtt(Duration::from_millis(55));
        s3.record_rtt(Duration::from_millis(250));

        pool.insert(s1.clone());
        pool.insert(s2.clone());
        pool.insert(s3.clone());
        pool.insert(s4.clone());

        // Rotation excludes newly added s4 and should evict slow outlier s3 over older s1.
        assert_eq!(pool.retire_for_rotation(4), Some((3, 0)));
        assert!(s3.is_draining());
        assert!(s1.is_active());
    }

    #[tokio::test]
    async fn rotation_prefers_fewest_streams_when_no_latency_outlier() {
        let pool = SessionPool::new();
        let t0 = Instant::now();
        let (s1, _p1) = dummy_session(1, [2; 32], t0);
        let (s2, _p2) = dummy_session(2, [2; 32], t0 + Duration::from_secs(10));
        let (s3, _p3) = dummy_session(3, [2; 32], t0 + Duration::from_secs(20));

        s1.record_rtt(Duration::from_millis(50));
        s2.record_rtt(Duration::from_millis(55));

        let _g1 = s1.uses.acquire();
        let _g2 = s1.uses.acquire();

        pool.insert(s1.clone());
        pool.insert(s2.clone());
        pool.insert(s3.clone());

        // s1 is older but has 2 streams; s2 has 0 streams and similar RTT -> retire s2.
        assert_eq!(pool.retire_for_rotation(3), Some((2, 0)));
        assert!(s2.is_draining());
        assert!(s1.is_active());
    }

    fn test_ctx() -> AnyCtx<Config> {
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "exit_constraint": "auto",
            "dry_run": true,
            "cache": ":memory:"
        }))
        .unwrap();
        AnyCtx::new(cfg)
    }

    fn rich_cmd() -> RichTunnelCommand {
        RichTunnelCommand {
            protocol: "tcp".to_string(),
            host: "example.com:443".to_string(),
        }
    }

    #[tokio::test]
    async fn an_open_timeout_fails_only_that_stream() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);

        let (s1, _peer1) = dummy_session(1, [3; 32], Instant::now());
        pool.insert(s1.clone());
        let _driver = tokio::spawn(drive_session(ctx.clone(), s1.clone()));

        // `_peer1` answers pings but never accepts the stream: a slow
        // destination, not a dead session
        let res =
            open_tunnel_on_session_with_timeout(&ctx, &s1, &rich_cmd(), Duration::from_millis(50))
                .await;
        assert!(matches!(res, Err(OpenTunnelError::Transport(_))));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(s1.mux.is_alive(), "one slow stream killed the whole session");
        assert!(s1.is_active());
        assert!(pool.select_session(None, false).is_some());
    }

    #[tokio::test]
    async fn an_open_timeout_on_a_silent_peer_kills_the_session() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);

        // the peer end is never read or answered: a blackholed session
        let (a_write, _b_read) = tokio::io::duplex(1 << 16);
        let (_b_write, a_read) = tokio::io::duplex(1 << 16);
        let (s1, _unused_peer) = dummy_session(1, [4; 32], Instant::now());
        let s1 = Arc::new(ConnectedSession {
            mux: Arc::new(Mux::Pico(PicoMux::new(a_read, a_write))),
            id: s1.id,
            exit_pubkey: s1.exit_pubkey,
            exit_label: s1.exit_label.clone(),
            bridge_addr: s1.bridge_addr,
            connected_info: s1.connected_info.clone(),
            connected_at: s1.connected_at,
            accounting: s1.accounting.clone(),
            uses: Arc::new(SessionUseCounter::new()),
            pending_opens: AtomicUsize::new(0),
            latency: Mutex::new(LatencyTracker::default()),
            state: Mutex::new(SessionState::Active),
            retire_notify: async_event::Event::new(),
            kestrel_exit: None,
        });
        pool.insert(s1.clone());
        let driver = tokio::spawn(drive_session(ctx.clone(), s1.clone()));

        // nothing heard for over a second, so the probe sends its ping
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let started = Instant::now();
        let res =
            open_tunnel_on_session_with_timeout(&ctx, &s1, &rich_cmd(), Duration::from_millis(50))
                .await;
        assert!(matches!(res, Err(OpenTunnelError::Transport(_))));
        tokio::time::timeout(Duration::from_secs(15), driver)
            .await
            .expect("a silent session was never taken for dead")
            .unwrap();
        assert!(started.elapsed() >= OPEN_TIMEOUT_PROBE.mul_f64(0.9));
        assert!(!s1.mux.is_alive());
        assert_eq!(pool.snapshot().total_count, 0);
    }

    #[tokio::test]
    async fn reconnect_closes_sessions_and_forgets_the_backoff() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let (s1, _p1) = dummy_session(1, [5; 32], Instant::now());
        let (s2, _p2) = dummy_session(2, [5; 32], Instant::now());
        pool.insert(s1.clone());
        pool.insert(s2.clone());
        let before = ctx.get(RECONNECT).epoch.load(Ordering::SeqCst);
        assert_eq!(reconnect(&ctx, "test"), 2);
        assert!(!s1.mux.is_alive() && !s2.mux.is_alive());
        assert_eq!(ctx.get(RECONNECT).epoch.load(Ordering::SeqCst), before + 1);
        assert!(pool.select_session(None, false).is_none());
    }

    #[tokio::test]
    async fn a_wake_keeps_sessions_that_still_answer() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let (s1, _p1) = dummy_session(1, [5; 32], Instant::now());
        pool.insert(s1.clone());
        let before = ctx.get(RECONNECT).epoch.load(Ordering::SeqCst);
        assert_eq!(reconnect(&ctx, "wake"), 0);
        assert_eq!(ctx.get(RECONNECT).epoch.load(Ordering::SeqCst), before + 1);
        // past the probe's timeout: the peer answered, so it is still open
        tokio::time::sleep(crate::kestrel_exits::PING_TIMEOUT + Duration::from_secs(1)).await;
        assert!(s1.mux.is_alive(), "a session that answers stays open");
    }

    /// A session whose peer is gone without a word: nothing it sends is
    /// read or answered. The returned ends must be kept for it to stay so.
    fn silent_session(
        id: u64,
        exit_pubkey: [u8; 32],
    ) -> (
        Arc<ConnectedSession>,
        (tokio::io::DuplexStream, tokio::io::DuplexStream),
    ) {
        let (a_write, b_read) = tokio::io::duplex(1 << 16);
        let (b_write, a_read) = tokio::io::duplex(1 << 16);
        let (s, _unused_peer) = dummy_session(id, exit_pubkey, Instant::now());
        let s = Arc::new(ConnectedSession {
            mux: Arc::new(Mux::Pico(PicoMux::new(a_read, a_write))),
            id: s.id,
            exit_pubkey: s.exit_pubkey,
            exit_label: s.exit_label.clone(),
            bridge_addr: s.bridge_addr,
            connected_info: s.connected_info.clone(),
            connected_at: s.connected_at,
            accounting: s.accounting.clone(),
            uses: Arc::new(SessionUseCounter::new()),
            pending_opens: AtomicUsize::new(0),
            latency: Mutex::new(LatencyTracker::default()),
            state: Mutex::new(SessionState::Active),
            retire_notify: async_event::Event::new(),
            kestrel_exit: None,
        });
        (s, (b_read, b_write))
    }

    /// Plays the exit on `peer`: every stream opened gets a success reply.
    fn answer_opens(peer: PicoMux) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut streams = vec![];
            while let Ok(mut stream) = peer.accept().await {
                let reply = serde_json::to_vec(&RichTunnelResponse::Success {
                    resolved_addr: SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 443)),
                    open_ms: Some(1),
                })
                .unwrap();
                if geph5_misc_rpc::write_prepend_length(&reply, &mut stream)
                    .await
                    .is_err()
                {
                    break;
                }
                streams.push(stream);
            }
        })
    }

    #[tokio::test]
    async fn a_connection_right_after_a_wake_with_every_session_dead_gets_the_replacement() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        // both sessions died during the sleep; the last thing heard on them
        // looks moments old (the clock stopped while the device slept)
        let (dead1, _ends1) = silent_session(1, [7; 32]);
        let (dead2, _ends2) = silent_session(2, [7; 32]);
        pool.insert(dead1.clone());
        pool.insert(dead2.clone());
        let _drivers = [
            tokio::spawn(drive_session(ctx.clone(), dead1.clone())),
            tokio::spawn(drive_session(ctx.clone(), dead2.clone())),
        ];

        // the session manager: once no session is left, a new one connects
        let (replacement, peer) = dummy_session(3, [7; 32], Instant::now());
        let _exit = answer_opens(peer);
        let manager = {
            let ctx = ctx.clone();
            let replacement = replacement.clone();
            tokio::spawn(async move {
                let pool = ctx.get(SESSION_POOL);
                pool.state_notify
                    .wait_until(|| (pool.snapshot().active_count == 0).then_some(()))
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                pool.insert(replacement);
            })
        };

        let started = Instant::now();
        assert_eq!(reconnect(&ctx, "wake"), 0);
        let conn = open_conn(&ctx, "tcp", "example.com:443")
            .await
            .expect("a connection right after a wake failed on a session that died in the sleep");
        let took = started.elapsed();
        manager.await.unwrap();
        assert!(!dead1.mux.is_alive() && !dead2.mux.is_alive());
        assert_eq!(replacement.uses.count(), 1, "the connection is not on the replacement");
        // the wake probe's time plus the replacement, inside the open timeout
        assert!(took < WAKE_PROBE_WITHIN + Duration::from_secs(5), "took {took:?}");
        drop(conn);
    }

    #[tokio::test]
    async fn a_connection_right_after_a_wake_stays_on_a_session_that_answers() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let (s1, peer) = dummy_session(1, [8; 32], Instant::now());
        let _exit = answer_opens(peer);
        pool.insert(s1.clone());
        assert_eq!(reconnect(&ctx, "wake"), 0);
        let _conn = open_conn(&ctx, "tcp", "example.com:443")
            .await
            .expect("a connection on a session that answers failed");
        assert_eq!(s1.uses.count(), 1);
        tokio::time::sleep(crate::kestrel_exits::PING_TIMEOUT + Duration::from_secs(1)).await;
        assert!(s1.mux.is_alive(), "a session that answers was closed");
    }

    #[tokio::test]
    async fn a_connection_whose_session_died_gives_up_after_the_open_timeout() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let (dead, _ends) = silent_session(1, [9; 32]);
        pool.insert(dead.clone());
        let _driver = tokio::spawn(drive_session(ctx.clone(), dead.clone()));
        reconnect(&ctx, "wake");
        // no replacement ever comes: the connection fails once the open
        // timeout, counted from when it started opening, is up (not that
        // long again after the session is found dead)
        let started = Instant::now();
        let res = open_conn(&ctx, "tcp", "example.com:443")
            .timeout(TUNNEL_OPEN_TIMEOUT + Duration::from_secs(15))
            .await
            .expect("the wait for a replacement was not bounded");
        let took = started.elapsed();
        assert!(res.is_err());
        assert!(
            took >= TUNNEL_OPEN_TIMEOUT - Duration::from_secs(1)
                && took < TUNNEL_OPEN_TIMEOUT + Duration::from_secs(3),
            "gave up after {took:?}, not the open timeout"
        );
    }

    #[tokio::test]
    async fn a_connection_whose_session_died_stops_waiting_when_the_exit_refuses_the_device() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let (doomed, _ends) = silent_session(1, [11; 32]);
        pool.insert(doomed.clone());
        let _driver = tokio::spawn(drive_session(ctx.clone(), doomed.clone()));
        // the exit revokes the device: it ends the session, and the redial
        // is refused
        let exit = {
            let ctx = ctx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                ctx.get(SESSION_POOL).kill_where(|_| true, "revoked");
                tokio::time::sleep(Duration::from_millis(300)).await;
                let now = geph5_misc_rpc::kestrel::now_secs();
                crate::kestrel_exits::note_refusal(
                    &ctx,
                    "Test",
                    &geph5_misc_rpc::kestrel::Refusal::revoked(now, now),
                );
            })
        };
        let started = Instant::now();
        let err = open_conn(&ctx, "tcp", "example.com:443")
            .await
            .err()
            .expect("a revoked device got a connection");
        let took = started.elapsed();
        exit.await.unwrap();
        assert!(took < Duration::from_secs(3), "waited {took:?} for a replacement that can't come");
        assert!(format!("{err:#}").contains("revoked"), "{err:#}");
    }

    /// A session whose link to its exit can be held up: while `hold` is in
    /// the future, everything either way arrives only then (late, not lost).
    /// A Kestrel exit-list session, so new streams on it check the exit
    /// answers, as on a device.
    fn session_over_slow_link(
        id: u64,
        hold: Arc<Mutex<Instant>>,
    ) -> (Arc<ConnectedSession>, PicoMux) {
        async fn forward(
            mut from: tokio::io::DuplexStream,
            mut to: tokio::io::DuplexStream,
            hold: Arc<Mutex<Instant>>,
        ) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = vec![0u8; 16384];
            loop {
                let n = match from.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let until = *hold.lock();
                if until > Instant::now() {
                    tokio::time::sleep_until(until.into()).await;
                }
                if to.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
        let (a_write, x_read) = tokio::io::duplex(1 << 16);
        let (y_write, b_read) = tokio::io::duplex(1 << 16);
        let (b_write, z_read) = tokio::io::duplex(1 << 16);
        let (w_write, a_read) = tokio::io::duplex(1 << 16);
        tokio::spawn(forward(x_read, y_write, hold.clone()));
        tokio::spawn(forward(z_read, w_write, hold));
        let (s, _unused_peer) = dummy_session(id, [12; 32], Instant::now());
        let s = Arc::new(ConnectedSession {
            mux: Arc::new(Mux::Pico(PicoMux::new(a_read, a_write))),
            id: s.id,
            exit_pubkey: s.exit_pubkey,
            exit_label: s.exit_label.clone(),
            bridge_addr: s.bridge_addr,
            connected_info: s.connected_info.clone(),
            connected_at: s.connected_at,
            accounting: s.accounting.clone(),
            uses: Arc::new(SessionUseCounter::new()),
            pending_opens: AtomicUsize::new(0),
            latency: Mutex::new(LatencyTracker::default()),
            state: Mutex::new(SessionState::Active),
            retire_notify: async_event::Event::new(),
            kestrel_exit: Some((0, Arc::new(AtomicUsize::new(0)))),
        });
        (s, PicoMux::new(b_read, b_write))
    }

    #[tokio::test]
    async fn a_wake_on_a_link_slow_to_come_back_keeps_its_sessions() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let hold = Arc::new(Mutex::new(Instant::now()));
        let (s1, peer) = session_over_slow_link(1, hold.clone());
        let _exit = answer_opens(peer);
        pool.insert(s1.clone());
        let _driver = tokio::spawn(drive_session(ctx.clone(), s1.clone()));
        // a long-lived stream (an SSH session, a call) from before the sleep
        let _ssh = open_conn(&ctx, "tcp", "example.com:22")
            .await
            .expect("the session did not work before the sleep");

        // the device wakes; for 5 s everything on the link comes late
        *hold.lock() = Instant::now() + Duration::from_secs(5);
        let woke = Instant::now();
        reconnect(&ctx, "wake");
        // a connection opened at once (with its own quick check of the exit)
        // waits for the link and gets through on the same session
        let _conn = open_conn(&ctx, "tcp", "example.com:443")
            .await
            .expect("a connection right after the wake failed on a slow link");
        assert!(woke.elapsed() >= Duration::from_secs(4), "the link was not held up");
        assert_eq!(s1.uses.count(), 2);
        // past the wake probe's whole time: the session is still there
        tokio::time::sleep((WAKE_PROBE_WITHIN + Duration::from_secs(1)).saturating_sub(woke.elapsed()))
            .await;
        assert!(s1.mux.is_alive(), "a slow link after a wake lost its session");
        assert!(pool.select_session(None, false).is_some_and(|(s, _)| s.id == 1));
    }

    #[tokio::test]
    async fn handing_over_addresses_closes_nothing_and_ends_the_backoff() {
        let ctx = test_ctx();
        let pool = ctx.get(SESSION_POOL);
        let (s1, _p1) = dummy_session(1, [10; 32], Instant::now());
        pool.insert(s1.clone());
        let before = ctx.get(RECONNECT).epoch.load(Ordering::SeqCst);
        assert_eq!(reconnect(&ctx, "addresses"), 0);
        assert!(s1.mux.is_alive());
        assert_eq!(ctx.get(RECONNECT).epoch.load(Ordering::SeqCst), before + 1);
        // and no exit race, which could move the device and close sessions
        assert!(!crate::kestrel_exits::rerace_asked(&ctx));
        reconnect(&ctx, "wake");
        assert!(crate::kestrel_exits::rerace_asked(&ctx), "the check above proves nothing");
    }

    #[tokio::test]
    async fn sessions_on_the_exit_left_close_and_new_streams_avoid_them() {
        let pool = SessionPool::new();
        let slot = Arc::new(AtomicUsize::new(0));
        let on = |id, idx| {
            let (s, p) = dummy_session(id, [6; 32], Instant::now());
            let s = Arc::new(ConnectedSession {
                mux: s.mux.clone(),
                id: s.id,
                exit_pubkey: s.exit_pubkey,
                exit_label: s.exit_label.clone(),
                bridge_addr: s.bridge_addr,
                connected_info: s.connected_info.clone(),
                connected_at: s.connected_at,
                accounting: s.accounting.clone(),
                uses: Arc::new(SessionUseCounter::new()),
                pending_opens: AtomicUsize::new(0),
                latency: Mutex::new(LatencyTracker::default()),
                state: Mutex::new(SessionState::Active),
                retire_notify: async_event::Event::new(),
                kestrel_exit: Some((idx, slot.clone())),
            });
            (s, p)
        };
        let (old, _p1) = on(1, 0);
        pool.insert(old.clone());
        let _stream = old.uses.acquire();
        // the device moves to exit 1
        slot.store(1, Ordering::SeqCst);
        assert!(!old.is_active(), "a session on the old exit still takes streams");
        pool.close_off_exit();
        assert!(!old.mux.is_alive(), "the old exit's session (and its streams) must close");
        assert!(pool.select_session(None, false).is_none());
        // a session that connected to the old exit just as it changed is
        // never offered, and closes too
        let (late, _p2) = on(2, 0);
        pool.insert(late.clone());
        assert!(!late.mux.is_alive());
        let (new, _p3) = on(3, 1);
        pool.insert(new.clone());
        assert_eq!(pool.select_session(None, false).unwrap().0.id, 3);
    }
}
