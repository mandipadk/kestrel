mod bdp;
mod buffer_table;
mod frame;
mod outgoing;

use std::{
    convert::Infallible,
    fmt::Debug,
    io::ErrorKind,
    ops::Deref,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    task::Poll,
    time::{Duration, Instant},
};

use anyhow::Context;

use std::future::Future;

use bdp::BwEstimate;
use buffer_table::BufferTable;
use bytes::Bytes;
use frame::{CMD_FIN, CMD_MORE, CMD_NOP, CMD_PING, CMD_PONG, CMD_PSH, CMD_SYN, Frame};
use futures_concurrency::future::Race;
use futures_util::{FutureExt, future::Shared};
use geph5_rt::{Task, TaskReaper, pooled_read, spawn};
use outgoing::Outgoing;
use parking_lot::Mutex;
use pin_project::pin_project;
use rand::Rng;
use tachyonix::{Receiver, Sender};
use tap::Tap;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::sync::oneshot;

use crate::frame::{Header, PingInfo};

const INIT_WINDOW: usize = 10;
const MAX_WINDOW: usize = 1500;
const MSS: usize = 8192;

#[derive(Clone, Copy, Debug)]
pub struct LivenessConfig {
    pub ping_interval: Duration,
    pub timeout: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PingStats {
    pub seq: u64,
    pub last: Duration,
    pub srtt: Duration,
    pub jitter: Duration,
}

impl PingStats {
    /// Updates a Jacobson EWMA RTT/jitter estimator with a new sample
    /// (`alpha = 1/4`, `beta = 1/2` for responsive tracking).
    pub fn record(slot: &mut Option<Self>, sample: Duration) {
        match slot {
            Some(stats) => {
                let diff = stats.srtt.abs_diff(sample);
                stats.srtt = Duration::from_secs_f64(
                    stats.srtt.as_secs_f64() * 0.75 + sample.as_secs_f64() * 0.25,
                );
                stats.jitter = Duration::from_secs_f64(
                    stats.jitter.as_secs_f64() * 0.5 + diff.as_secs_f64() * 0.5,
                );
                stats.last = sample;
                stats.seq = stats.seq.wrapping_add(1);
            }
            None => {
                *slot = Some(Self {
                    seq: 1,
                    last: sample,
                    srtt: sample,
                    jitter: Duration::ZERO,
                });
            }
        }
    }
}

impl Default for LivenessConfig {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(1800),
            timeout: Duration::from_secs(30),
        }
    }
}

/// When the mux last heard anything from the peer. Any frame proves the peer
/// is alive, so a busy session never needs its pong to get through.
struct RxClock {
    epoch: Instant,
    last_rx_ms: AtomicU64,
}

impl RxClock {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            last_rx_ms: AtomicU64::new(0),
        }
    }

    fn heard(&self) {
        let now = self.epoch.elapsed().as_millis() as u64;
        self.last_rx_ms.fetch_max(now, Ordering::Relaxed);
    }

    /// Changes whenever something is heard.
    fn mark(&self) -> u64 {
        self.last_rx_ms.load(Ordering::Relaxed)
    }

    fn quiet_for(&self) -> Duration {
        self.epoch
            .elapsed()
            .saturating_sub(Duration::from_millis(self.mark()))
    }
}

/// A probe skips its ping when the peer was heard this recently.
const PROBE_FRESH: Duration = Duration::from_millis(500);

/// A request to check the peer is there.
#[derive(Clone, Copy, Debug)]
struct ProbeReq {
    /// How long the peer has to answer, across all the pings.
    timeout: Duration,
    /// How many pings that time is spread over (sent again while unanswered).
    pings: u32,
    /// After a sleep: ping even if the peer was heard within `PROBE_FRESH`,
    /// and until `timeout` has passed, no other probe can declare the peer
    /// gone sooner.
    after_sleep: bool,
}

impl ProbeReq {
    /// Merges probes in flight: an after-sleep probe keeps its own (longer)
    /// time; otherwise the shortest timeout.
    fn merge(self, other: Self) -> Self {
        match (self.after_sleep, other.after_sleep) {
            (true, true) => {
                if self.timeout >= other.timeout {
                    self
                } else {
                    other
                }
            }
            (true, false) => self,
            (false, true) => other,
            (false, false) => {
                if self.timeout <= other.timeout {
                    self
                } else {
                    other
                }
            }
        }
    }

    /// Whether this probe needs a ping, the peer having been quiet `quiet`.
    fn wants_ping(self, quiet: Duration) -> bool {
        self.after_sleep || quiet >= PROBE_FRESH
    }

    /// How long each ping waits before the next goes out (stretched to a
    /// few measured round trips on a slow link).
    fn per_ping(self, stats: Option<PingStats>) -> Duration {
        let pings = self.pings.max(1);
        probe_timeout(self.timeout / pings, stats)
    }
}

/// The timeout for a probe: at least `requested`, and never less than a few
/// round trips on this mux as measured, so a slow link isn't taken for dead.
fn probe_timeout(requested: Duration, stats: Option<PingStats>) -> Duration {
    match stats {
        Some(stats) => requested.max(stats.srtt * 3 + stats.jitter * 4),
        None => requested,
    }
}

pub struct PicoMux {
    task: Shared<Task<Arc<std::io::Result<Infallible>>>>,
    send_open_req: Sender<(Bytes, oneshot::Sender<Stream>)>,

    recv_accepted: async_channel::Receiver<Stream>,
    send_liveness: async_channel::Sender<LivenessConfig>,
    liveness: LivenessConfig,
    send_probe: async_channel::Sender<ProbeReq>,
    misses: Arc<AtomicU32>,

    ping_stats: Arc<Mutex<Option<PingStats>>>,

    debloat: Arc<AtomicBool>,
    /// Set when the mux is killed or dies, before its streams are torn down,
    /// so a stream that fails because the mux died sees it dead already.
    killed: Arc<AtomicBool>,
    kill_tx: Mutex<Option<oneshot::Sender<std::io::Error>>>,
}

impl PicoMux {
    /// Creates a new picomux wrapping the given underlying connection.
    pub fn new(
        read: impl AsyncRead + 'static + Send + Unpin,
        write: impl AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let (send_open_req, recv_open_req) = tachyonix::channel(1);
        let (send_accepted, recv_accepted) = async_channel::bounded(100);
        let (send_liveness, recv_liveness) = async_channel::unbounded();
        let liveness = LivenessConfig::default();
        send_liveness.try_send(liveness).unwrap();
        let (send_probe, recv_probe) = async_channel::unbounded();
        let misses = Arc::new(AtomicU32::new(1));
        let ping_stats = Arc::new(Mutex::new(None));
        let debloat: Arc<AtomicBool> = Arc::new(Default::default());
        let killed = Arc::new(AtomicBool::new(false));
        let (kill_tx, kill_rx) = oneshot::channel();
        let task = spawn(
            picomux_inner(
                read,
                write,
                send_accepted,
                recv_open_req,
                recv_liveness,
                recv_probe,
                misses.clone(),
                ping_stats.clone(),
                debloat.clone(),
                killed.clone(),
                kill_rx,
            )
            .map(Arc::new),
        )
        .shared();
        Self {
            task,
            recv_accepted,
            send_open_req,

            send_liveness,
            liveness,
            send_probe,
            misses,

            ping_stats,
            debloat,
            killed,
            kill_tx: Mutex::new(Some(kill_tx)),
        }
    }

    /// Returns whether the mux is alive.
    pub fn is_alive(&self) -> bool {
        !self.killed.load(Ordering::Acquire) && self.task.peek().is_none()
    }

    /// Forcibly terminates the mux with the given error, tearing down all
    /// streams and waking any `wait_until_dead` / `open` / `accept` callers.
    pub fn kill(&self, err: std::io::Error) {
        self.killed.store(true, Ordering::Release);
        if let Some(tx) = self.kill_tx.lock().take() {
            let _ = tx.send(err);
        }
    }

    /// Returns whether debloat mode is on. Turning on debloat mode activates a **receive-side** anti-bufferbloat algorithm.
    pub fn is_debloat(&self) -> bool {
        self.debloat.load(Ordering::SeqCst)
    }

    /// Turns debloat mode on or off. Turning on debloat mode activates a **receive-side** anti-bufferbloat algorithm.
    pub fn set_debloat(&self, is_on: bool) {
        self.debloat.store(is_on, Ordering::SeqCst)
    }

    /// Waits for the whole mux to die of some error.
    pub async fn wait_until_dead(&self) -> anyhow::Result<()> {
        self.wait_error().await?
    }

    /// Sets the liveness maintenance configuration for this session.
    pub fn set_liveness(&mut self, liveness: LivenessConfig) {
        self.liveness = liveness;
        let _ = self.send_liveness.try_send(liveness);
    }

    /// How many pings in a row may go unanswered, while nothing else arrives
    /// from the peer either, before the mux counts as dead (default 1). A
    /// missed ping is sent again at once.
    pub fn set_liveness_misses(&self, misses: u32) {
        self.misses.store(misses.max(1), Ordering::Relaxed);
    }

    /// Checks now that the peer is still there: unless it was heard in the
    /// last second, sends a ping, and kills the mux if neither the pong nor
    /// anything else arrives within `timeout` (stretched to a few measured
    /// round trips on a slow link). Returns at once; probes in flight merge.
    pub fn probe(&self, timeout: Duration) {
        let _ = self.send_probe.try_send(ProbeReq {
            timeout,
            pings: 1,
            after_sleep: false,
        });
    }

    /// The check for after a sleep: always pings, however recently the peer
    /// was heard (on some systems the monotonic clock stops while the device
    /// sleeps, so the last thing heard before it can look moments old), and
    /// sends the ping again while unanswered, `pings` times in all across
    /// `within`. The mux dies only if nothing at all comes from the peer in
    /// that time; until then no other probe can kill it sooner, so a link
    /// still waking up (a phone back on cellular, Wi-Fi rejoining) keeps its
    /// sessions. Returns at once.
    pub fn probe_after_sleep(&self, within: Duration, pings: u32) {
        let _ = self.send_probe.try_send(ProbeReq {
            timeout: within,
            pings: pings.max(1),
            after_sleep: true,
        });
    }

    /// Accepts a new stream from the peer.
    pub async fn accept(&self) -> std::io::Result<Stream> {
        let err = self.wait_error();
        let recv = async {
            if let Ok(val) = self.recv_accepted.recv().await {
                Ok(val)
            } else {
                futures_util::future::pending().await
            }
        };
        (recv, err).race().await
    }

    /// Reads the latency from the last successful ping.
    pub fn last_latency(&self) -> Option<Duration> {
        self.ping_stats.lock().map(|stats| stats.last)
    }

    /// Reads smoothed RTT and jitter statistics from successful pings.
    pub fn ping_stats(&self) -> Option<PingStats> {
        *self.ping_stats.lock()
    }

    /// Opens a new stream to the peer, putting the given metadata in the stream.
    pub async fn open(&self, metadata: &[u8]) -> std::io::Result<Stream> {
        let (send, recv) = oneshot::channel();
        let _ = self
            .send_open_req
            .send((Bytes::copy_from_slice(metadata), send))
            .await;
        let recv = async {
            if let Ok(val) = recv.await {
                Ok(val)
            } else {
                futures_util::future::pending().await
            }
        };
        (recv, self.wait_error()).race().await
    }

    fn wait_error<T>(&self) -> impl Future<Output = std::io::Result<T>> + 'static {
        let res = self.task.clone();
        async move {
            let res = res.await;
            match res.deref() {
                Err(err) => Err(std::io::Error::new(err.kind(), err.to_string())),
                _ => unreachable!(),
            }
        }
    }
}

static MUX_ID_CTR: AtomicU64 = AtomicU64::new(0);

#[tracing::instrument(skip_all, fields(mux_id=MUX_ID_CTR.fetch_add(1, Ordering::Relaxed)))]
async fn picomux_inner(
    read: impl AsyncRead + 'static + Send + Unpin,
    write: impl AsyncWrite + Send + Unpin + 'static,
    send_accepted: async_channel::Sender<Stream>,
    mut recv_open_req: Receiver<(Bytes, oneshot::Sender<Stream>)>,
    recv_liveness: async_channel::Receiver<LivenessConfig>,
    recv_probe: async_channel::Receiver<ProbeReq>,
    misses: Arc<AtomicU32>,
    ping_stats: Arc<Mutex<Option<PingStats>>>,
    debloat: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    kill_rx: oneshot::Receiver<std::io::Error>,
) -> Result<Infallible, std::io::Error> {
    let rx_clock = RxClock::new();
    let reaper = TaskReaper::new();
    let mut inner_read = BufReader::with_capacity(MSS * 4, read);

    let outgoing = Outgoing::new(write);
    let (send_pong, recv_pong) = async_channel::unbounded();
    let buffer_table = BufferTable::new();

    let create_stream = |stream_id, metadata: Bytes| {
        let mut buffer_recv = buffer_table.create_entry(stream_id);
        let (mut write_incoming, read_incoming) = tokio::io::duplex(MSS * 2);
        let (write_outgoing, mut read_outgoing) = tokio::io::duplex(MSS * 2);
        let (shutdown_send, shutdown) = oneshot::channel();
        let (closed_send, closed) = oneshot::channel();
        let stream = Stream {
            shutdown,
            shutdown_complete: false,
            _closed: closed_send,
            write_outgoing,
            read_incoming,
            metadata,
            on_write: Box::new(|_| {}),
            on_read: Box::new(|_| {}),
        };

        let receive_task = {
            let outgoing = outgoing.clone();
            let debloat = debloat.clone();
            async move {
                let receive = async {
                    let mut remote_window = INIT_WINDOW;
                    let mut target_remote_window = MAX_WINDOW;

                    let mut bw_estimate = BwEstimate::new(1_000_000.0);
                    loop {
                        let min_quantum = (target_remote_window / 10).clamp(1, 500);
                        let frame = buffer_recv.recv().await;
                        if frame.header.command == CMD_FIN {
                            write_incoming.shutdown().await?;
                            return Ok::<_, anyhow::Error>(());
                        }
                        let queue_delay = buffer_recv.queue_delay().unwrap();
                        tracing::trace!(
                            stream_id,
                            queue_delay = debug(queue_delay),
                            remote_window,
                            target_remote_window,
                            "queue delay measured"
                        );
                        bw_estimate.sample(frame.body.len());
                        write_incoming
                            .write_all(&frame.body)
                            .await
                            .context("could not write to incoming")?;
                        remote_window -= 1;

                        // assume the delay is 1s, very generously
                        if debloat.load(Ordering::Relaxed) {
                            target_remote_window = ((bw_estimate.read() / MSS as f64 * 1.0)
                                as usize)
                                .clamp(INIT_WINDOW, MAX_WINDOW);
                            tracing::debug!(
                                target_remote_window,
                                "setting target remote send window based on bw"
                            );
                        }

                        if remote_window + min_quantum <= target_remote_window {
                            let quantum = target_remote_window - remote_window;
                            outgoing.enqueue(Frame::new(
                                stream_id,
                                CMD_MORE,
                                &(quantum as u16).to_le_bytes(),
                            ));
                            tracing::debug!(
                                stream_id,
                                remote_window,
                                target_remote_window,
                                quantum,
                                queue_delay = debug(queue_delay),
                                "sending MORE"
                            );
                            remote_window += quantum;
                        }
                    }
                };
                let dropped = async {
                    let _ = closed.await;
                    Ok::<_, anyhow::Error>(())
                };
                (receive, dropped).race().await?;

                // MORE frames must still find the send window after remote EOF.
                // Keep the table entry until the send direction also finishes.
                Ok::<_, anyhow::Error>(buffer_recv)
            }
        };

        let send_task = {
            let buffer_table = buffer_table.clone();
            let outgoing = outgoing.clone();
            async move {
                while let Some(body) = pooled_read(&mut read_outgoing, MSS)
                    .await
                    .context("could not read_outgoing")?
                {
                    tracing::trace!(
                        stream_id,
                        n = body.len(),
                        "sending outgoing data into channel"
                    );
                    let frame = Frame {
                        header: Header {
                            version: 1,
                            command: CMD_PSH,
                            body_len: body.len() as _,
                            stream_id,
                        },
                        body,
                    };
                    buffer_table.wait_send_window(stream_id).await;
                    outgoing.send(frame).await?;
                }
                outgoing.enqueue(Frame::new_empty(stream_id, CMD_FIN));
                let _ = shutdown_send.send(());
                Ok::<_, anyhow::Error>(())
            }
        };

        {
            let outgoing = outgoing.clone();
            reaper.attach(spawn(async move {
                if let Err(error) = futures_util::future::try_join(send_task, receive_task).await {
                    outgoing.enqueue(Frame::new_empty(stream_id, CMD_FIN));
                    tracing::debug!(stream_id, ?error, "stream stopped");
                }
            }));
        }
        stream
    };

    // receive open requests
    let open_req_loop = async {
        loop {
            let (metadata, request) = recv_open_req.recv().await.map_err(|_e| {
                std::io::Error::new(ErrorKind::BrokenPipe, "open request channel died")
            })?;
            let stream_id = {
                let mut rng = rand::rng();
                std::iter::repeat_with(|| rng.random())
                    .find(|key| !buffer_table.is_reserved(*key))
                    .unwrap()
            };
            outgoing.enqueue(Frame::new_empty(stream_id, CMD_SYN).tap_mut(|f| {
                f.body = metadata.clone();
                f.header.body_len = metadata.len() as _;
            }));
            let stream = create_stream(stream_id, metadata);

            let _ = request.send(stream);
        }
    };

    // process pings
    let ping_loop = async {
        enum Event {
            Tick,
            Config(LivenessConfig),
            Probe(ProbeReq),
        }
        let mut lc: Option<LivenessConfig> = None;
        loop {
            // A ping is due once nothing at all has come from the peer for a
            // whole interval: traffic already proves it is there.
            let tick = async {
                if let Some(lc) = lc {
                    loop {
                        let quiet = rx_clock.quiet_for();
                        if quiet >= lc.ping_interval {
                            break Event::Tick;
                        }
                        tokio::time::sleep(lc.ping_interval - quiet).await;
                    }
                } else {
                    futures_util::future::pending().await
                }
            };
            let config = async {
                match recv_liveness.recv().await {
                    Ok(info) => Event::Config(info),
                    Err(_) => futures_util::future::pending().await,
                }
            };
            let probe = async {
                match recv_probe.recv().await {
                    Ok(req) => Event::Probe(req),
                    Err(_) => futures_util::future::pending().await,
                }
            };
            let event = (tick, config, probe).race().await;
            // after a sleep: how long the peer is sure to get
            let mut patience: Option<Duration> = None;
            let (mut timeout, allowed_misses) = match event {
                Event::Config(mut info) => {
                    while let Ok(newer) = recv_liveness.try_recv() {
                        info = newer;
                    }
                    lc = Some(info);
                    (info.timeout, misses.load(Ordering::Relaxed).max(1))
                }
                Event::Tick => {
                    let lc = lc.expect("ticks only with a config");
                    (lc.timeout, misses.load(Ordering::Relaxed).max(1))
                }
                Event::Probe(mut requested) => {
                    while let Ok(other) = recv_probe.try_recv() {
                        requested = requested.merge(other);
                    }
                    if !requested.wants_ping(rx_clock.quiet_for()) {
                        continue;
                    }
                    let per = requested.per_ping(*ping_stats.lock());
                    if requested.after_sleep {
                        patience = Some(per * requested.pings);
                    }
                    (per, requested.pings.max(1))
                }
            };
            let ping_body: Bytes = serde_json::to_vec(&PingInfo {
                next_ping_in_ms: lc.map(|lc| lc.ping_interval.as_millis() as _).unwrap_or(0),
            })
            .unwrap()
            .into();
            // a pong from an earlier, missed ping would make this one look quick
            while recv_pong.try_recv().is_ok() {}
            let send_ping = || {
                outgoing.enqueue_priority(Frame {
                    header: Header {
                        version: 1,
                        command: CMD_PING,
                        body_len: ping_body.len() as _,
                        stream_id: 0,
                    },
                    body: ping_body.clone(),
                })
            };
            let start = Instant::now();
            let mut heard_before = rx_clock.mark();
            // Unanswered pings are sent again every `timeout`; the mux dies
            // when the last allowed one goes unanswered and nothing else has
            // come from the peer either. A probe meanwhile can bring that
            // moment forward.
            let mut resend_at = start + timeout;
            let mut dead_at = start + timeout * allowed_misses;
            // no probe may bring the moment the mux dies before this
            let mut floor: Option<Instant> = patience.map(|p| start + p);
            let no_sooner = |at: Instant, floor: Option<Instant>| floor.map_or(at, |f| at.max(f));
            let mut resent = false;
            send_ping();
            loop {
                enum Wait {
                    Pong,
                    Timer,
                    Probe(ProbeReq),
                    Config(LivenessConfig),
                }
                let pong = async {
                    match recv_pong.recv().await {
                        Ok(()) => Wait::Pong,
                        Err(_) => futures_util::future::pending().await,
                    }
                };
                let timer = async {
                    tokio::time::sleep_until(resend_at.min(dead_at).into()).await;
                    Wait::Timer
                };
                let probe = async {
                    match recv_probe.recv().await {
                        Ok(req) => Wait::Probe(req),
                        Err(_) => futures_util::future::pending().await,
                    }
                };
                let config = async {
                    match recv_liveness.recv().await {
                        Ok(info) => Wait::Config(info),
                        Err(_) => futures_util::future::pending().await,
                    }
                };
                let waited = (pong, timer, probe, config).race().await;
                match waited {
                    Wait::Config(mut info) => {
                        // set while this ping was out: time it (and a fresh
                        // one) by the new settings
                        while let Ok(newer) = recv_liveness.try_recv() {
                            info = newer;
                        }
                        lc = Some(info);
                        timeout = info.timeout;
                        let now = Instant::now();
                        resend_at = now + timeout;
                        dead_at = no_sooner(
                            dead_at.min(now + timeout * misses.load(Ordering::Relaxed).max(1)),
                            floor,
                        );
                        send_ping();
                        resent = true;
                    }
                    Wait::Pong => {
                        if !resent {
                            let elapsed = start.elapsed();
                            tracing::debug!(latency = debug(elapsed), "PONG received");
                            PingStats::record(&mut ping_stats.lock(), elapsed);
                        }
                        break;
                    }
                    Wait::Probe(mut requested) => {
                        while let Ok(other) = recv_probe.try_recv() {
                            requested = requested.merge(other);
                        }
                        if requested.wants_ping(rx_clock.quiet_for()) {
                            // only what comes after the probe proves the
                            // peer is there now: send a fresh ping for it
                            let now = Instant::now();
                            let per = requested.per_ping(*ping_stats.lock());
                            let by = now + per * requested.pings.max(1);
                            if requested.after_sleep {
                                // the link gets its time after a sleep,
                                // sooner or later than the ping out now
                                // would have had
                                floor = Some(floor.map_or(by, |f| f.max(by)));
                                dead_at = by;
                                timeout = timeout.min(per);
                                resend_at = now + per;
                            } else {
                                dead_at = dead_at.min(no_sooner(by, floor));
                            }
                            heard_before = rx_clock.mark();
                            send_ping();
                            resent = true;
                        }
                    }
                    Wait::Timer => {
                        if rx_clock.mark() != heard_before {
                            // no pong yet, but the peer is sending: it is there
                            tracing::debug!("ping unanswered, but the peer is sending");
                            break;
                        }
                        let now = Instant::now();
                        if now >= dead_at {
                            return Err(std::io::Error::new(
                                ErrorKind::TimedOut,
                                "ping-pong timed out",
                            ));
                        }
                        tracing::debug!("ping unanswered; sending another");
                        send_ping();
                        resent = true;
                        resend_at = now + timeout;
                    }
                }
            }
        }
    };

    let read_loop = async {
        loop {
            let frame = Frame::read(&mut inner_read).await?;
            rx_clock.heard();
            let stream_id = frame.header.stream_id;
            tracing::trace!(
                command = frame.header.command,
                stream_id,
                body_len = frame.header.body_len,
                "got incoming frame"
            );
            match frame.header.command {
                CMD_SYN => {
                    if buffer_table.is_reserved(stream_id) {
                        return Err(std::io::Error::new(ErrorKind::InvalidData, "duplicate SYN"));
                    }
                    let stream = create_stream(stream_id, frame.body.clone());
                    if let Err(err) = send_accepted.try_send(stream) {
                        match err {
                            async_channel::TrySendError::Full(_) => {
                                tracing::warn!("receive queue is empty, ignoring SYN");
                            }
                            async_channel::TrySendError::Closed(_) => {
                                return Err(std::io::Error::new(ErrorKind::NotConnected, "dead"));
                            }
                        }
                    }
                }
                CMD_MORE => {
                    let window_increase =
                        u16::from_le_bytes((&frame.body[..]).try_into().ok().ok_or_else(|| {
                            std::io::Error::new(
                                ErrorKind::InvalidData,
                                "corrupt window increase message",
                            )
                        })?);
                    buffer_table.incr_send_window(stream_id, window_increase);
                }
                CMD_PSH | CMD_FIN => {
                    if frame.header.command == CMD_FIN {
                        tracing::debug!(stream_id, "FIN received");
                    }
                    buffer_table.send_to(stream_id, frame);
                }

                CMD_NOP => {}
                CMD_PING => {
                    let ping_info: PingInfo = serde_json::from_slice(&frame.body).map_err(|e| {
                        std::io::Error::new(
                            ErrorKind::InvalidData,
                            format!("invalid PING data {e}"),
                        )
                    })?;
                    tracing::debug!(
                        next_ping_in_ms = ping_info.next_ping_in_ms,
                        "responding to a PING"
                    );

                    // ahead of queued data, so a busy stream can't hold it up
                    outgoing.enqueue_priority(Frame::new_empty(0, CMD_PONG))
                }
                CMD_PONG => {
                    let _ = send_pong.try_send(());
                }
                other => {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidData,
                        format!("invalid command {other}"),
                    ));
                }
            }
        }
    };
    let kill_fut = async {
        match kill_rx.await {
            Ok(err) => Err(err),
            Err(_) => futures_util::future::pending().await,
        }
    };
    let result = (open_req_loop, ping_loop, read_loop, kill_fut).race().await;
    // before the streams close (as this returns), so none of them sees the
    // mux still alive
    dead.store(true, Ordering::Release);
    if let Err(e) = &result {
        tracing::warn!(
            err = %e,
            "MUX-DIED"
        );
    }
    result
}

/// A bidirectional stream with independent read and write shutdown.
///
/// `AsyncWriteExt::shutdown` queues all buffered writes followed by FIN. The
/// read direction remains usable until the peer closes its write direction.
/// Peers must also support half-close to send a response after receiving EOF.
#[pin_project]
pub struct Stream {
    #[pin]
    shutdown: oneshot::Receiver<()>,
    shutdown_complete: bool,
    _closed: oneshot::Sender<()>,
    #[pin]
    read_incoming: tokio::io::DuplexStream,
    #[pin]
    write_outgoing: tokio::io::DuplexStream,
    metadata: Bytes,
    on_write: Box<dyn Fn(usize) + Send + Sync + 'static>,
    on_read: Box<dyn Fn(usize) + Send + Sync + 'static>,
}

impl Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        "stream".fmt(f)
    }
}

impl Stream {
    pub fn metadata(&self) -> &[u8] {
        &self.metadata
    }

    pub fn set_on_write(&mut self, on_write: impl Fn(usize) + Send + Sync + 'static) {
        self.on_write = Box::new(on_write);
    }

    pub fn set_on_read(&mut self, on_read: impl Fn(usize) + Send + Sync + 'static) {
        self.on_read = Box::new(on_read);
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.project();
        let before = buf.filled().len();
        match this.read_incoming.poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let n = buf.filled().len() - before;
                if n > 0 {
                    (this.on_read)(n);
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl AsyncWrite for Stream {
    #[tracing::instrument(name = "picomux_stream_write", skip(self, cx, buf))]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        tracing::trace!(buf_len = buf.len(), "about to poll write");
        let this = self.project();
        match this.write_outgoing.poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n > 0 {
                    (this.on_write)(n);
                }
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.project().write_outgoing.poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut this = self.project();
        std::task::ready!(this.write_outgoing.as_mut().poll_shutdown(cx))?;
        if *this.shutdown_complete {
            return Poll::Ready(Ok(()));
        }
        match std::task::ready!(this.shutdown.poll(cx)) {
            Ok(()) => {
                *this.shutdown_complete = true;
                Poll::Ready(Ok(()))
            }
            Err(_) => Poll::Ready(Err(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "stream closed before writes drained",
            ))),
        }
    }
}

impl sillad::Pipe for Stream {
    fn protocol(&self) -> &str {
        "sillad-stream"
    }

    fn remote_addr(&self) -> Option<&str> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geph5_rt::{TimeoutExt, block_on};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tracing_test::traced_test;

    async fn setup_picomux_pair() -> (PicoMux, PicoMux) {
        let (a_write, b_read) = tokio::io::duplex(1);
        let (b_write, a_read) = tokio::io::duplex(1);

        let picomux_a = PicoMux::new(a_read, a_write);
        let picomux_b = PicoMux::new(b_read, b_write);

        (picomux_a, picomux_b)
    }

    #[traced_test]
    #[test]
    fn test_picomux_basic() {
        block_on(async move {
            let (picomux_a, picomux_b) = setup_picomux_pair().await;

            let a_proc = async move {
                let mut stream_a = picomux_a.open(b"").await.unwrap();
                stream_a.write_all(b"Hello, world!").await.unwrap();
                stream_a.flush().await.unwrap();
                drop(stream_a);
                futures_util::future::pending::<()>().await
            };
            let b_proc = async move {
                let mut stream_b = picomux_b.accept().await.unwrap();

                let mut buf = vec![0u8; 13];
                stream_b.read_exact(&mut buf).await.unwrap();

                assert_eq!(buf, b"Hello, world!");
            };
            (a_proc, b_proc).race().await
        })
    }

    #[test]
    fn test_ping_stats_ewma() {
        let mut slot = None;
        PingStats::record(&mut slot, Duration::from_millis(100));
        let first = slot.unwrap();
        assert_eq!(first.seq, 1);
        assert_eq!(first.last, Duration::from_millis(100));
        assert_eq!(first.srtt, Duration::from_millis(100));
        assert_eq!(first.jitter, Duration::ZERO);

        PingStats::record(&mut slot, Duration::from_millis(180));
        let second = slot.unwrap();
        assert_eq!(second.seq, 2);
        assert_eq!(second.last, Duration::from_millis(180));
        // srtt = 0.75 * 100 + 0.25 * 180 = 120ms
        assert_eq!(second.srtt, Duration::from_millis(120));
        // jitter = 0.5 * 0 + 0.5 * |180 - 100| = 40ms
        assert_eq!(second.jitter, Duration::from_millis(40));
    }

    #[test]
    fn test_picomux_kill_marks_dead_and_tears_down_streams() {
        block_on(async move {
            let (picomux_a, _picomux_b) = setup_picomux_pair().await;
            assert!(picomux_a.is_alive());

            let mut stream = picomux_a.open(b"hung").await.unwrap();

            picomux_a.kill(std::io::Error::new(
                ErrorKind::TimedOut,
                "tunnel open timed out",
            ));
            // Immediately visible before polling.
            assert!(!picomux_a.is_alive());
            // Idempotent on repeated calls.
            picomux_a.kill(std::io::Error::other("ignored second kill"));

            let err = picomux_a
                .wait_until_dead()
                .timeout(Duration::from_secs(1))
                .await
                .expect("wait_until_dead should resolve promptly")
                .unwrap_err();
            assert!(err.to_string().contains("tunnel open timed out"));

            // Existing open streams are torn down (EOF/error) immediately.
            let mut buf = [0u8; 8];
            let read_res = stream
                .read(&mut buf)
                .timeout(Duration::from_secs(1))
                .await
                .expect("stream read should unblock after kill");
            assert!(matches!(read_res, Ok(0) | Err(_)));
        })
    }

    /// A mux whose peer is played by the test: returns the mux and the
    /// peer's raw ends (frames the mux sends, and a writer for frames to it).
    fn raw_peer() -> (
        PicoMux,
        tokio::io::DuplexStream,
        tokio::io::DuplexStream,
    ) {
        let (mux_write, peer_read) = tokio::io::duplex(1 << 16);
        let (peer_write, mux_read) = tokio::io::duplex(1 << 16);
        (PicoMux::new(mux_read, mux_write), peer_read, peer_write)
    }

    /// Reads the peer's side and counts the pings the mux sends.
    async fn count_pings(mut peer_read: tokio::io::DuplexStream, pings: Arc<AtomicU64>) {
        while let Ok(frame) = Frame::read(&mut peer_read).await {
            if frame.header.command == CMD_PING {
                pings.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn a_peer_that_keeps_sending_is_alive_without_its_pong() {
        block_on(async move {
            let (mut mux, peer_read, mut peer_write) = raw_peer();
            mux.set_liveness(LivenessConfig {
                ping_interval: Duration::from_millis(100),
                timeout: Duration::from_millis(300),
            });
            let pings = Arc::new(AtomicU64::new(0));
            let _reader = spawn(count_pings(peer_read, pings.clone()));
            // the peer never answers a ping (its pong is stuck behind a busy
            // download), but frames keep coming
            let _busy = spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if peer_write
                        .write_all(&Frame::new_empty(0, CMD_NOP).bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(mux.is_alive(), "a busy peer was taken for dead");
            assert!(pings.load(Ordering::Relaxed) >= 1, "no ping was sent");
        })
    }

    #[test]
    fn a_silent_peer_dies_after_the_allowed_misses() {
        block_on(async move {
            let (mut mux, peer_read, _peer_write) = raw_peer();
            mux.set_liveness_misses(3);
            mux.set_liveness(LivenessConfig {
                ping_interval: Duration::from_millis(100),
                timeout: Duration::from_millis(150),
            });
            let pings = Arc::new(AtomicU64::new(0));
            let _reader = spawn(count_pings(peer_read, pings.clone()));
            let start = Instant::now();
            let err = mux
                .wait_until_dead()
                .timeout(Duration::from_secs(3))
                .await
                .expect("a silent peer was never taken for dead")
                .unwrap_err();
            assert!(err.to_string().contains("ping-pong timed out"));
            // three pings, 150 ms each, unanswered (plus the opening ping
            // when it went out before these settings did)
            assert!(start.elapsed() >= Duration::from_millis(450), "died too soon");
            let pings = pings.load(Ordering::Relaxed);
            assert!((3..=4).contains(&pings), "{pings} pings");
        })
    }

    #[test]
    fn idle_pings_come_back_from_a_live_peer() {
        block_on(async move {
            let (mut a, b) = setup_picomux_pair().await;
            a.set_liveness_misses(3);
            a.set_liveness(LivenessConfig {
                ping_interval: Duration::from_millis(50),
                timeout: Duration::from_millis(200),
            });
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(a.is_alive() && b.is_alive());
            assert!(a.ping_stats().is_some_and(|s| s.seq >= 3), "idle pings not sent");
        })
    }

    #[test]
    fn a_probe_leaves_a_live_peer_alone() {
        block_on(async move {
            let (a, b) = setup_picomux_pair().await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            a.probe(Duration::from_millis(200));
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(a.is_alive() && b.is_alive());
        })
    }

    #[test]
    fn a_probe_kills_a_silent_peer_in_its_timeout() {
        block_on(async move {
            // pings far apart, and a long wait for the opening one
            let (mut mux, peer_read, _peer_write) = raw_peer();
            mux.set_liveness(LivenessConfig {
                ping_interval: Duration::from_secs(1800),
                timeout: Duration::from_secs(30),
            });
            let _reader = spawn(count_pings(peer_read, Arc::new(AtomicU64::new(0))));
            tokio::time::sleep(Duration::from_millis(600)).await;
            let start = Instant::now();
            mux.probe(Duration::from_millis(300));
            mux.wait_until_dead()
                .timeout(Duration::from_secs(3))
                .await
                .expect("the probe did not kill a silent mux")
                .unwrap_err();
            let took = start.elapsed();
            assert!(took >= Duration::from_millis(250), "died before the probe's timeout: {took:?}");
        })
    }

    #[test]
    fn a_probe_during_a_ping_only_counts_what_comes_after_it() {
        block_on(async move {
            let (mut mux, peer_read, mut peer_write) = raw_peer();
            mux.set_liveness(LivenessConfig {
                ping_interval: Duration::from_secs(1800),
                timeout: Duration::from_secs(30),
            });
            let _reader = spawn(count_pings(peer_read, Arc::new(AtomicU64::new(0))));
            // the opening ping waits out its 30 s; the peer says something
            // once, then goes silent
            tokio::time::sleep(Duration::from_millis(100)).await;
            peer_write
                .write_all(&Frame::new_empty(0, CMD_NOP).bytes())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            mux.probe(Duration::from_millis(300));
            // the frame from before the probe must not keep the mux alive
            mux.wait_until_dead()
                .timeout(Duration::from_secs(3))
                .await
                .expect("a frame from before the probe hid a dead peer")
                .unwrap_err();
        })
    }

    /// A peer that answers pings while `answer` is set, each pong `delay_ms`
    /// late (a link still waking up), and otherwise only reads what the mux
    /// sends.
    fn answering_peer(
        mut peer_read: tokio::io::DuplexStream,
        peer_write: Arc<futures_util::lock::Mutex<tokio::io::DuplexStream>>,
        answer: Arc<AtomicBool>,
        delay_ms: Arc<AtomicU64>,
        pings: Arc<AtomicU64>,
    ) -> Task<()> {
        spawn(async move {
            while let Ok(frame) = Frame::read(&mut peer_read).await {
                if frame.header.command != CMD_PING {
                    continue;
                }
                pings.fetch_add(1, Ordering::Relaxed);
                if !answer.load(Ordering::SeqCst) {
                    continue;
                }
                let delay = Duration::from_millis(delay_ms.load(Ordering::SeqCst));
                let peer_write = peer_write.clone();
                spawn(async move {
                    tokio::time::sleep(delay).await;
                    let pong = Frame::new_empty(0, CMD_PONG).bytes();
                    let _ = peer_write.lock().await.write_all(&pong).await;
                })
                .detach();
            }
        })
    }

    struct Peer {
        mux: PicoMux,
        write: Arc<futures_util::lock::Mutex<tokio::io::DuplexStream>>,
        answer: Arc<AtomicBool>,
        delay_ms: Arc<AtomicU64>,
        pings: Arc<AtomicU64>,
        _task: Task<()>,
    }

    /// A mux whose peer answers its pings, rarely pinged on its own; the
    /// opening pings are answered by the time this returns.
    async fn answered_mux() -> Peer {
        let (mut mux, peer_read, peer_write) = raw_peer();
        mux.set_liveness(LivenessConfig {
            ping_interval: Duration::from_secs(1800),
            timeout: Duration::from_secs(30),
        });
        let write = Arc::new(futures_util::lock::Mutex::new(peer_write));
        let answer = Arc::new(AtomicBool::new(true));
        let delay_ms = Arc::new(AtomicU64::new(0));
        let pings = Arc::new(AtomicU64::new(0));
        let task = answering_peer(peer_read, write.clone(), answer.clone(), delay_ms.clone(), pings.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(mux.ping_stats().is_some(), "the opening ping was not answered");
        Peer {
            mux,
            write,
            answer,
            delay_ms,
            pings,
            _task: task,
        }
    }

    impl Peer {
        async fn say_something(&self) {
            let nop = Frame::new_empty(0, CMD_NOP).bytes();
            self.write.lock().await.write_all(&nop).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[test]
    fn a_probe_after_sleep_pings_a_peer_heard_moments_ago() {
        block_on(async move {
            let peer = answered_mux().await;
            // the peer goes silent (the device slept and the exit forgot it)
            peer.answer.store(false, Ordering::SeqCst);

            // heard just now: a plain probe trusts that and sends nothing
            peer.say_something().await;
            peer.mux.probe(Duration::from_millis(300));
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert!(peer.mux.is_alive(), "a plain probe pinged a peer heard moments ago");

            // the after-sleep probe pings anyway, and the silent peer is
            // found dead
            peer.say_something().await;
            peer.mux.probe_after_sleep(Duration::from_millis(300), 1);
            peer.mux
                .wait_until_dead()
                .timeout(Duration::from_secs(3))
                .await
                .expect("the after-sleep probe trusted a peer heard moments ago")
                .unwrap_err();
        })
    }

    #[test]
    fn a_probe_after_sleep_during_a_ping_pings_a_peer_heard_moments_ago() {
        block_on(async move {
            let (mut mux, peer_read, mut peer_write) = raw_peer();
            mux.set_liveness(LivenessConfig {
                ping_interval: Duration::from_secs(1800),
                timeout: Duration::from_secs(30),
            });
            let _reader = spawn(count_pings(peer_read, Arc::new(AtomicU64::new(0))));
            // the opening ping waits out its 30 s; the peer was heard just now
            tokio::time::sleep(Duration::from_millis(100)).await;
            peer_write
                .write_all(&Frame::new_empty(0, CMD_NOP).bytes())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            mux.probe_after_sleep(Duration::from_millis(300), 1);
            mux.wait_until_dead()
                .timeout(Duration::from_secs(3))
                .await
                .expect("the after-sleep probe during a ping trusted a peer heard moments ago")
                .unwrap_err();
        })
    }

    #[test]
    fn a_probe_after_sleep_waits_out_a_slow_link() {
        block_on(async move {
            let peer = answered_mux().await;
            // after the wake, everything the peer sends comes 1.5 s late
            peer.delay_ms.store(1500, Ordering::SeqCst);
            peer.say_something().await;
            peer.mux.probe_after_sleep(Duration::from_millis(2400), 3);
            // a new connection's own quick check meanwhile must not cut the
            // patience short
            tokio::time::sleep(Duration::from_millis(100)).await;
            peer.mux.probe(Duration::from_millis(300));
            tokio::time::sleep(Duration::from_millis(3000)).await;
            assert!(peer.mux.is_alive(), "a slow link after a sleep was taken for dead");
            // and the same during a ping already out
            peer.say_something().await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            peer.mux.probe(Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(100)).await;
            peer.mux.probe_after_sleep(Duration::from_millis(2400), 3);
            peer.mux.probe(Duration::from_millis(300));
            tokio::time::sleep(Duration::from_millis(3000)).await;
            assert!(peer.mux.is_alive(), "a slow link during a ping was taken for dead");
        })
    }

    #[test]
    fn a_probe_after_sleep_pings_again_and_gives_up_in_its_time() {
        block_on(async move {
            let peer = answered_mux().await;
            peer.answer.store(false, Ordering::SeqCst);
            let before = peer.pings.load(Ordering::Relaxed);
            let start = Instant::now();
            peer.mux.probe_after_sleep(Duration::from_millis(1200), 3);
            peer.mux
                .wait_until_dead()
                .timeout(Duration::from_secs(5))
                .await
                .expect("a silent peer outlived the after-sleep probe")
                .unwrap_err();
            let took = start.elapsed();
            assert!(took >= Duration::from_millis(1100), "gave up early: {took:?}");
            let sent = peer.pings.load(Ordering::Relaxed) - before;
            assert!(sent >= 3, "{sent} pings sent");
        })
    }

    #[test]
    fn a_probe_after_sleep_leaves_a_live_peer_alone() {
        block_on(async move {
            let (a, b) = setup_picomux_pair().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            a.probe_after_sleep(Duration::from_millis(300), 1);
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(a.is_alive() && b.is_alive());
        })
    }

    #[test]
    fn pings_and_pongs_go_ahead_of_queued_data() {
        block_on(async move {
            // a tiny pipe, so frames wait in the queue
            let (write, mut read) = tokio::io::duplex(16);
            let outgoing = outgoing::Outgoing::new(write);
            for _ in 0..20 {
                outgoing.enqueue(Frame::new(7, CMD_PSH, &[0u8; 64]));
            }
            outgoing.enqueue_priority(Frame::new_empty(0, CMD_PONG));
            let mut position = None;
            for i in 0..21 {
                let frame = Frame::read(&mut read).await.unwrap();
                if frame.header.command == CMD_PONG {
                    position = Some(i);
                    break;
                }
            }
            // at most the frame already being written goes first
            assert!(position.is_some_and(|p| p <= 1), "pong went out at {position:?}");
        })
    }
}
