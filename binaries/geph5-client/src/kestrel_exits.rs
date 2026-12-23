//! Kestrel: the owner's exits (Chicago and Frankfurt). All of a device's
//! sessions use one exit at a time, so sites always see one address.
//!
//! Automatic mode races a full, authenticated handshake to every exit and
//! keeps the first to finish (the nearest, in practice). When the active exit
//! stops answering, it gets a short head start on each reconnect; after that
//! the others race it, and whichever finishes first takes over. Sessions on
//! the old exit then close, so new connections all move together.
//!
//! A pinned exit (`exit_choice`) is the only one used, with no failover.
//!
//! Exits tell a device the owner's exit list in its report. The engine takes
//! it at once (no reconnect, no saved settings): new exits are appended, so
//! the indexes sessions carry stay valid, and an automatic device races them
//! once to move to whichever is faster. A known exit (same key) reported at
//! another address is dialled there too when its address doesn't answer,
//! and stays there once it does.
//!
//! An automatic device races the exits again every ~10 minutes and after a
//! network change, and moves only to an exit that is clearly faster, so it
//! comes back to the nearer exit after a failover without flapping between
//! two close ones.

use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyctx::AnyCtx;
use anyhow::Context;
use futures_util::{StreamExt, stream::FuturesUnordered};
use geph5_broker_protocol::ExitDescriptor;
use geph5_misc_rpc::kestrel::{KestrelExit, Refusal};
use geph5_rt::TimeoutExt;
use sillad::{Pipe, dialer::Dialer as _};

use crate::{
    client::{Config, CtxField},
    get_dialer::{direct_dialer, disguised_dialer},
    session::client_auth,
};

const NONE: usize = usize::MAX;
/// How long the active exit gets before the others race it.
const HEAD_START: Duration = Duration::from_millis(1500);
/// How long a session's exit may take to answer a ping (sent with every new
/// connection unless the exit was just heard from) before the session counts
/// as dead and the device fails over. Stretched on links measured slower.
pub const PING_TIMEOUT: Duration = Duration::from_secs(3);
/// An idle session pings its exit this often...
pub const IDLE_PING: Duration = Duration::from_secs(20);
/// ...waits this long for each answer...
pub const IDLE_PING_TIMEOUT: Duration = Duration::from_secs(10);
/// ...and gives up after this many unanswered in a row, with nothing else
/// heard from the exit: a dead link is noticed in about a minute.
pub const IDLE_PING_MISSES: u32 = 3;
/// How often an automatic device rechecks which exit is fastest.
const RERACE_EVERY: Duration = Duration::from_secs(600);
/// The most one attempt (dial and handshake) at one exit may take.
const ATTEMPT: Duration = Duration::from_secs(10);

static ACTIVE: CtxField<Arc<AtomicUsize>> = |_| Arc::new(AtomicUsize::new(NONE));

/// The slot holding the exit in use; each session keeps it to tell whether it
/// is still on that exit.
pub fn active_slot(ctx: &AnyCtx<Config>) -> Arc<AtomicUsize> {
    ctx.get(ACTIVE).clone()
}

/// Whether the latest exit connection went over the disguised address.
static DISGUISED: CtxField<std::sync::atomic::AtomicBool> =
    |_| std::sync::atomic::AtomicBool::new(false);
/// How long direct gets before the disguised address joins in (automatic).
const DISGUISE_AFTER: Duration = Duration::from_secs(4);

/// "direct" or "disguised": how this device reached its exit last.
pub fn link(ctx: &AnyCtx<Config>) -> &'static str {
    if ctx.get(DISGUISED).load(Ordering::SeqCst) {
        "disguised"
    } else {
        "direct"
    }
}

/// The exit list learnt from the exits' reports (empty until one arrives).
static LEARNT: CtxField<RwLock<Vec<KestrelExit>>> = |_| RwLock::new(Vec::new());

/// This device's exits: what it was configured with, plus any learnt since.
fn exit_list(ctx: &AnyCtx<Config>) -> Vec<KestrelExit> {
    let learnt = ctx.get(LEARNT).read().unwrap();
    if !learnt.is_empty() {
        return learnt.clone();
    }
    configured_exits(ctx)
}

fn configured_exits(ctx: &AnyCtx<Config>) -> Vec<KestrelExit> {
    ctx.init()
        .kestrel_device
        .as_ref()
        .map(|d| d.exits.clone())
        .unwrap_or_default()
}

/// Changes the exit list under one lock, so changes made at the same time
/// never undo each other. `change` gets the list as it is now and returns
/// the new one (None leaves it as it is) and what to hand back.
fn update_exit_list<R>(
    ctx: &AnyCtx<Config>,
    change: impl FnOnce(&[KestrelExit]) -> (Option<Vec<KestrelExit>>, R),
) -> R {
    let mut learnt = ctx.get(LEARNT).write().unwrap();
    let current = if learnt.is_empty() {
        configured_exits(ctx)
    } else {
        learnt.clone()
    };
    let (next, out) = change(&current);
    if let Some(next) = next {
        *learnt = next;
    }
    out
}

/// The exits this device may use, with their index in its exit list. None
/// when it has no exit list (it then uses `exit_constraint`, as before).
pub fn candidates(ctx: &AnyCtx<Config>) -> Option<Vec<(usize, KestrelExit)>> {
    let device = ctx.init().kestrel_device.as_ref()?;
    if ctx.init().broker.is_some() {
        return None;
    }
    let list = exit_list(ctx);
    if list.is_empty() {
        return None;
    }
    let all: Vec<(usize, KestrelExit)> = list.into_iter().enumerate().collect();
    let pinned: Vec<(usize, KestrelExit)> = match &device.exit_choice {
        Some(city) => all
            .iter()
            .filter(|(_, e)| e.city.eq_ignore_ascii_case(city))
            .cloned()
            .collect(),
        None => vec![],
    };
    // a pin to a city this device doesn't know means automatic
    Some(if pinned.is_empty() { all } else { pinned })
}

/// Whether an exit list entry is well formed: "host:port", a 32-byte key in
/// hex and a short city name.
fn well_formed(e: &KestrelExit) -> bool {
    e.endpoint.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok())
        && e.pubkey.len() == 64
        && e.pubkey.chars().all(|c| c.is_ascii_hexdigit())
        && !e.city.is_empty()
        && e.city.len() <= 40
}

/// The configured or learnt list with `told`'s new exits appended (by key) and
/// known exits' disguised addresses brought up to date, or None if `told`
/// changes nothing.
fn merged(current: &[KestrelExit], told: &[KestrelExit]) -> Option<Vec<KestrelExit>> {
    let mut next = current.to_vec();
    for e in told.iter().filter(|e| well_formed(e)) {
        // looked-up addresses are this device's own: never take an exit's
        let mut e = e.clone();
        e.disguise_addrs.clear();
        match next.iter_mut().find(|c| c.pubkey.eq_ignore_ascii_case(&e.pubkey)) {
            Some(known) => {
                if e.disguise.is_some() && known.disguise != e.disguise {
                    // a new secret path on the same edge keeps its addresses;
                    // a different edge's name needs its own
                    if !same_edge(known.disguise.as_deref(), e.disguise.as_deref()) {
                        known.disguise_addrs.clear();
                    }
                    known.disguise = e.disguise;
                }
            }
            None => next.push(e),
        }
    }
    (next != current).then_some(next)
}

/// Whether two disguised addresses name the same host and port.
fn same_edge(a: Option<&str>, b: Option<&str>) -> bool {
    let edge = |u: Option<&str>| u.and_then(crate::kestrel_disguise::parse_url).map(|(h, p, _)| (h, p));
    edge(a).is_some() && edge(a) == edge(b)
}

/// Whether the device can use this exit's disguised address (the disguise
/// carries the stealth link only).
fn disguise_usable(device: &geph5_misc_rpc::kestrel::KestrelDevice, exit: &KestrelExit) -> bool {
    exit.disguise.is_some() && device.stealth
}

/// Takes the exit list an exit reported (it came through our own tunnel, so it
/// is ours). A device that had no list moves its sessions onto the list; an
/// automatic device races the exits once and moves if another is faster.
pub fn learn(ctx: &AnyCtx<Config>, told: &serde_json::Value) {
    if ctx.init().kestrel_device.is_none() || ctx.init().broker.is_some() {
        return;
    }
    let Ok(told) = serde_json::from_value::<Vec<KestrelExit>>(told.clone()) else {
        return;
    };
    let (moves, change) = update_exit_list(ctx, |current| {
        let moves = reported_moves(current, &told);
        let next = merged(current, &told);
        let change = next.clone().map(|next| (current.to_vec(), next));
        (next, (moves, change))
    });
    // A known exit (same key) reported at another address: keep it as that
    // exit's other address, dialled when the one we have doesn't answer
    // (and kept once it does). The list came through our own tunnel from
    // one of our exits, and the key still has to answer there.
    for (pubkey, endpoint) in moves {
        let mut alternates = ctx.get(ALTERNATE_ENDPOINT).write().unwrap();
        if alternates.get(&pubkey) != Some(&endpoint) {
            tracing::info!(endpoint = endpoint.as_str(), "an exit reported another address");
            alternates.insert(pubkey, endpoint);
        }
    }
    let Some((current, next)) = change else {
        return;
    };
    let added = next.len() > current.len();
    tracing::info!(
        exits = debug(next.iter().map(|e| e.city.as_str()).collect::<Vec<_>>()),
        "learnt the owner's exits"
    );
    // Always disguised, but on a direct link because no disguised address was
    // known: now that the exit in use has one, start the sessions over so
    // they are dialled through it.
    let device = ctx.init().kestrel_device.as_ref();
    let upgrade = device.is_some_and(|d| {
        d.link.as_deref() == Some("disguised")
            && !ctx.get(DISGUISED).load(Ordering::SeqCst)
            && active(ctx)
                .and_then(|i| next.get(i))
                .is_some_and(|e| disguise_usable(d, e))
    });
    if upgrade {
        tracing::info!("learnt the disguised address: moving onto it");
        crate::session::close_all_sessions(ctx);
    } else if current.is_empty() {
        // sessions from before had no exit list: start over on it
        crate::session::close_sessions_without_exit(ctx);
    } else if added {
        rerace_soon(ctx);
    }
}

/// Replaces the looked-up disguised addresses of the exits named (by city)
/// with `addrs` (the Apple tunnel looks them up outside its own resolver on
/// a network change). Each must be "ip:port"; an empty list clears them.
/// `looked_up`: the disguised address each city's addresses were looked up
/// for (optional). When given, they are taken only while that exit's
/// disguised address is still on the same host and port, so a tunnel
/// holding an older exit list never puts another host's addresses back.
/// Returns the cities set and what was wrong with the rest (unknown cities,
/// stale lookups, addresses that aren't "ip:port", which are left out).
pub fn set_disguise_addrs(
    ctx: &AnyCtx<Config>,
    addrs: &std::collections::BTreeMap<String, Vec<String>>,
    looked_up: &std::collections::BTreeMap<String, String>,
) -> (Vec<String>, Vec<String>) {
    update_exit_list(ctx, |list| {
        let (next, set, errors) = with_disguise_addrs(list, addrs, looked_up);
        if next == list {
            return (None, (set, errors));
        }
        tracing::info!(cities = debug(&set), "took new disguised addresses");
        (Some(next), (set, errors))
    })
}

/// Each exit's disguised address as the engine knows it now (by city), for
/// the tunnel's next lookup.
pub fn disguises(ctx: &AnyCtx<Config>) -> std::collections::BTreeMap<String, String> {
    exit_list(ctx)
        .into_iter()
        .filter_map(|e| Some((e.city, e.disguise?)))
        .collect()
}

fn with_disguise_addrs(
    list: &[KestrelExit],
    addrs: &std::collections::BTreeMap<String, Vec<String>>,
    looked_up: &std::collections::BTreeMap<String, String>,
) -> (Vec<KestrelExit>, Vec<String>, Vec<String>) {
    let mut next = list.to_vec();
    let (mut set, mut errors) = (Vec::new(), Vec::new());
    for (city, given) in addrs {
        let good: Vec<String> = given
            .iter()
            .filter(|a| {
                let ok = a.parse::<std::net::SocketAddr>().is_ok();
                if !ok {
                    errors.push(format!("not an ip:port: {a}"));
                }
                ok
            })
            .take(16)
            .cloned()
            .collect();
        let for_url = looked_up
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case(city))
            .map(|(_, u)| u.as_str());
        let (mut found, mut stale) = (false, false);
        for e in next.iter_mut().filter(|e| e.city.eq_ignore_ascii_case(city)) {
            found = true;
            if for_url.is_some_and(|u| !same_edge(e.disguise.as_deref(), Some(u))) {
                stale = true;
                continue;
            }
            e.disguise_addrs = good.clone();
        }
        if !found {
            errors.push(format!("no exit in {city}"));
        } else if stale {
            errors.push(format!("{city}: looked up for another disguised address"));
        } else {
            set.push(city.clone());
        }
    }
    (next, set, errors)
}

/// When the next re-race is due early (a network change, a new exit).
static RERACE: CtxField<async_event::Event> = |_| async_event::Event::new();
static RERACE_ASKED: CtxField<std::sync::atomic::AtomicBool> =
    |_| std::sync::atomic::AtomicBool::new(false);

/// Asks for a re-race in a few seconds (once the new sessions are up).
pub fn rerace_soon(ctx: &AnyCtx<Config>) {
    ctx.get(RERACE_ASKED).store(true, Ordering::SeqCst);
    ctx.get(RERACE).notify_all();
}

/// Whether a re-race has been asked for and not started yet.
#[cfg(test)]
pub(crate) fn rerace_asked(ctx: &AnyCtx<Config>) -> bool {
    ctx.get(RERACE_ASKED).load(Ordering::SeqCst)
}

/// Kestrel: rechecks which exit is fastest every ~10 minutes, and soon after
/// `rerace_soon`. Does nothing for other devices or a pinned exit.
pub async fn rerace_loop(ctx: AnyCtx<Config>) {
    if ctx.init().kestrel_device.is_none() || ctx.init().broker.is_some() {
        return;
    }
    loop {
        let wait = RERACE_EVERY.mul_f64(rand::random_range(0.9..1.1));
        let asked = ctx
            .get(RERACE)
            .wait_until(|| ctx.get(RERACE_ASKED).swap(false, Ordering::SeqCst).then_some(()));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = asked => {
                // let the network settle and the new sessions come up
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        if let Err(err) = reconsider(&ctx).await {
            tracing::debug!(err = debug(err), "could not compare the exits");
        }
    }
}

/// Whether to leave the exit in use (its handshake took `current`) for one
/// whose handshake took `best`: only when clearly faster, so two close exits
/// don't swap back and forth. A comparison dial to the exit in use that
/// failed proves nothing (its sessions may be fine): a dead exit is left by
/// failover, not here.
fn clearly_faster(current: Option<Duration>, best: Duration) -> bool {
    match current {
        None => false,
        Some(current) => {
            let margin = (current / 4).max(Duration::from_millis(30));
            best + margin < current
        }
    }
}

/// Races every exit (automatic mode) and moves to the fastest if it is
/// clearly faster than the exit in use (see `clearly_faster`).
async fn reconsider(ctx: &AnyCtx<Config>) -> anyhow::Result<()> {
    let exits = candidates(ctx).context("no exits")?;
    if exits.len() < 2 {
        return Ok(());
    }
    let Some(now) = active(ctx) else {
        // nothing chosen yet: the next connection races them anyway
        return Ok(());
    };
    let timed: Vec<(usize, String, Option<Duration>)> = futures_util::future::join_all(
        exits.into_iter().map(|(i, e)| async move {
            let start = std::time::Instant::now();
            let took = attempt(ctx, i, e.clone(), false)
                .await
                .ok()
                .map(|_| start.elapsed());
            (i, e.city, took)
        }),
    )
    .await;
    tracing::debug!(times = debug(&timed), "raced the exits");
    let (best_idx, best_city, best) = timed
        .iter()
        .filter_map(|(i, city, took)| took.map(|t| (*i, city.clone(), t)))
        .min_by_key(|(_, _, t)| *t)
        .context("no exit answered")?;
    let current = timed.iter().find(|(i, _, _)| *i == now).and_then(|(_, _, t)| *t);
    if best_idx == now || !clearly_faster(current, best) {
        return Ok(());
    }
    let slot = ctx.get(ACTIVE);
    if slot
        .compare_exchange(now, best_idx, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        tracing::info!(
            exit = best_city.as_str(),
            best_ms = best.as_millis() as u64,
            current_ms = current.map(|c| c.as_millis() as u64),
            "moving to the faster exit"
        );
        crate::session::exit_switched(ctx);
    }
    Ok(())
}

/// The index of the exit in use, if one has been chosen.
pub fn active(ctx: &AnyCtx<Config>) -> Option<usize> {
    let i = ctx.get(ACTIVE).load(Ordering::SeqCst);
    (i != NONE).then_some(i)
}

type Connected = (Box<dyn Pipe>, ed25519_dalek::VerifyingKey, ExitDescriptor, usize);

/// Dials an exit directly, over its disguised address, or both: in automatic
/// mode the disguised address joins after `DISGUISE_AFTER` (at once if it was
/// what worked last), and the first link up wins.
async fn dial_link(
    ctx: &AnyCtx<Config>,
    exit: &KestrelExit,
    mode: &str,
) -> anyhow::Result<(ed25519_dalek::VerifyingKey, ExitDescriptor, Box<dyn Pipe>, bool)> {
    let device = ctx.init().kestrel_device.as_ref().context("not a Kestrel device")?;
    let (pubkey, descriptor, direct) =
        direct_dialer(ctx, &exit.endpoint, &exit.pubkey, &exit.city).await?;
    let disguise = exit.disguise.as_deref().filter(|_| disguise_usable(device, exit));
    let Some(url) = disguise.filter(|_| mode != "direct") else {
        if mode == "disguised" {
            // Always disguised, but none of the exits this device may use
            // (the pinned one, or all) has a disguised address it can use
            // yet: a device set up from a code made before disguises.
            // Refusing would never connect, so it would never learn them
            // from a report. Go direct until an exit tells it the addresses;
            // `learn` then moves it onto the disguise.
            anyhow::ensure!(
                !candidates(ctx)
                    .unwrap_or_default()
                    .iter()
                    .any(|(_, e)| disguise_usable(device, e)),
                "the {} exit has no disguised address",
                exit.city
            );
            tracing::warn!(
                exit = exit.city.as_str(),
                stealth = device.stealth,
                "always disguised, but no usable disguised address yet: connecting directly"
            );
        }
        let pipe = direct.dial().await.context("could not dial")?;
        return Ok((pubkey, descriptor, pipe, false));
    };
    let disguised = disguised_dialer(url, &exit.disguise_addrs, &pubkey);
    if mode == "disguised" {
        let pipe = disguised.dial().await.context("could not dial the disguised address")?;
        return Ok((pubkey, descriptor, pipe, true));
    }
    let wait = if ctx.get(DISGUISED).load(Ordering::SeqCst) {
        Duration::ZERO
    } else {
        DISGUISE_AFTER
    };
    let direct = async { direct.dial().await.map(|p| (p, false)) };
    let disguised = async {
        tokio::time::sleep(wait).await;
        disguised.dial().await.map(|p| (p, true))
    };
    let (pipe, was_disguised) = futures_util::future::select_ok([
        Box::pin(direct) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>,
        Box::pin(disguised),
    ])
    .await
    .context("could not dial directly or disguised")?
    .0;
    Ok((pubkey, descriptor, pipe, was_disguised))
}

/// How this device is set to reach its exits: "auto", "direct" or "disguised".
fn link_mode(ctx: &AnyCtx<Config>) -> &str {
    ctx.init()
        .kestrel_device
        .as_ref()
        .and_then(|d| d.link.as_deref())
        .unwrap_or("auto")
}

/// Whether this device may reach exit `idx` directly, and disguised.
pub(crate) fn ways(ctx: &AnyCtx<Config>, idx: usize) -> (bool, bool) {
    let mode = link_mode(ctx);
    let disguised = mode != "direct"
        && ctx.init().kestrel_device.as_ref().is_some_and(|d| {
            exit_list(ctx)
                .get(idx)
                .is_some_and(|e| disguise_usable(d, e))
        });
    // always disguised, without a disguised address yet: see `dial_link`
    (mode != "disguised" || !disguised, disguised)
}

/// Dials exit `idx` one way only: another connection for a session it has.
pub(crate) async fn dial_way(
    ctx: &AnyCtx<Config>,
    idx: usize,
    disguised: bool,
) -> anyhow::Result<(ed25519_dalek::VerifyingKey, Box<dyn Pipe>)> {
    let exit = exit_list(ctx).get(idx).cloned().context("no such exit")?;
    let (pubkey, _, pipe, _) = if disguised {
        dial_link(ctx, &exit, "disguised").await?
    } else {
        dial_link_or_alternate(ctx, &exit, "direct").await?
    };
    Ok((pubkey, pipe))
}

/// Notes how the latest connection to the exit in use was made.
pub(crate) fn note_link(ctx: &AnyCtx<Config>, disguised: bool) {
    ctx.get(DISGUISED).store(disguised, Ordering::SeqCst);
}

/// Whether an exit other than `idx` that this device may use answers now.
pub(crate) async fn another_answers(ctx: &AnyCtx<Config>, idx: usize) -> bool {
    let others = candidates(ctx)
        .unwrap_or_default()
        .into_iter()
        .filter(|(i, _)| *i != idx)
        .map(|(i, e)| Box::pin(attempt(ctx, i, e, false)));
    let others: Vec<_> = others.collect();
    !others.is_empty() && futures_util::future::select_ok(others).await.is_ok()
}

/// Another address an exit reported for itself (by key, lowercase).
static ALTERNATE_ENDPOINT: CtxField<RwLock<std::collections::HashMap<String, String>>> =
    |_| RwLock::new(Default::default());

/// How long the address we have gets before an exit's other address joins.
const ALTERNATE_AFTER: Duration = Duration::from_millis(1500);

/// The exits in `told` (well formed, known by key) reported at an address
/// other than the one in `current`: (key in lowercase, that address).
fn reported_moves(current: &[KestrelExit], told: &[KestrelExit]) -> Vec<(String, String)> {
    told.iter()
        .filter(|e| well_formed(e))
        .filter(|e| {
            current
                .iter()
                .any(|c| c.pubkey.eq_ignore_ascii_case(&e.pubkey) && c.endpoint != e.endpoint)
        })
        .map(|e| (e.pubkey.to_ascii_lowercase(), e.endpoint.clone()))
        .collect()
}

/// Dials `exit` at its address; if the exit reported another one, that joins
/// after a head start, and if it wins it becomes the exit's address (the
/// old one is kept as the other).
async fn dial_link_or_alternate(
    ctx: &AnyCtx<Config>,
    exit: &KestrelExit,
    mode: &str,
) -> anyhow::Result<(ed25519_dalek::VerifyingKey, ExitDescriptor, Box<dyn Pipe>, bool)> {
    let key = exit.pubkey.to_ascii_lowercase();
    let alternate = ctx
        .get(ALTERNATE_ENDPOINT)
        .read()
        .unwrap()
        .get(&key)
        .cloned()
        .filter(|a| *a != exit.endpoint);
    let Some(alternate) = alternate else {
        return dial_link(ctx, exit, mode).await;
    };
    let mut moved = exit.clone();
    moved.endpoint = alternate.clone();
    let here = async { dial_link(ctx, exit, mode).await.map(|v| (v, false)) };
    let there = async {
        tokio::time::sleep(ALTERNATE_AFTER).await;
        dial_link(ctx, &moved, mode).await.map(|v| (v, true))
    };
    let (v, used_alternate) = futures_util::future::select_ok([
        Box::pin(here) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>,
        Box::pin(there),
    ])
    .await?
    .0;
    if used_alternate {
        tracing::warn!(
            exit = exit.city.as_str(),
            endpoint = alternate.as_str(),
            "the exit answered at the address it reported: using that"
        );
        update_exit_list(ctx, |list| {
            let mut list = list.to_vec();
            for e in list.iter_mut().filter(|e| e.pubkey.eq_ignore_ascii_case(&key)) {
                e.endpoint = alternate.clone();
            }
            (Some(list), ())
        });
        ctx.get(ALTERNATE_ENDPOINT)
            .write()
            .unwrap()
            .insert(key, exit.endpoint.clone());
    }
    Ok(v)
}

/// One dial and handshake with one exit. `connecting`: for a session (not a
/// comparison), so its link is the one the device now uses.
async fn attempt(
    ctx: &AnyCtx<Config>,
    idx: usize,
    exit: KestrelExit,
    connecting: bool,
) -> anyhow::Result<Connected> {
    async {
        let (pubkey, descriptor, pipe, disguised) = dial_link_or_alternate(ctx, &exit, link_mode(ctx)).await?;
        // a Kestrel device has no broker: its credential is its device key
        let authed = match client_auth(ctx, bytes::Bytes::new(), pipe, pubkey).await {
            Ok(authed) => authed,
            Err(err) => {
                if let Some(refusal) = err.downcast_ref::<Refusal>() {
                    note_refusal(ctx, &exit.city, refusal);
                }
                return Err(err).context("could not client auth");
            }
        };
        ctx.get(LAST_REFUSAL).lock().unwrap().take();
        if connecting {
            ctx.get(DISGUISED).store(disguised, Ordering::SeqCst);
        }
        anyhow::Ok((Box::new(authed) as Box<dyn Pipe>, pubkey, descriptor, idx))
    }
    .timeout(ATTEMPT)
    .await
    .with_context(|| format!("{} did not answer in time", exit.city))?
    .with_context(|| format!("could not reach the {} exit", exit.city))
}

/// Why an exit last refused this device, until a handshake succeeds.
static LAST_REFUSAL: CtxField<std::sync::Mutex<Option<serde_json::Value>>> =
    |_| std::sync::Mutex::new(None);

/// Forgets the last refusal (a handshake succeeded).
pub(crate) fn clear_refusal(ctx: &AnyCtx<Config>) {
    ctx.get(LAST_REFUSAL).lock().unwrap().take();
}

/// Every refusal as it comes, so a connection waiting for a session can
/// stop as soon as an exit refuses this device.
struct Refusals {
    count: AtomicU64,
    last_message: std::sync::Mutex<String>,
    notify: async_event::Event,
}

static REFUSALS: CtxField<Refusals> = |_| Refusals {
    count: AtomicU64::new(0),
    last_message: std::sync::Mutex::new(String::new()),
    notify: async_event::Event::new(),
};

/// Keeps why an exit (`city`, or its address) refused this device.
pub(crate) fn note_refusal(ctx: &AnyCtx<Config>, city: &str, refusal: &Refusal) {
    tracing::warn!(exit = city, reason = refusal.reason.as_str(), "{refusal}");
    *ctx.get(LAST_REFUSAL).lock().unwrap() = Some(serde_json::json!({
        "reason": refusal.reason,
        "exit": city,
        "exit_time": refusal.exit_time,
        "device_time": refusal.device_time,
        "message": refusal.message(),
        "at": geph5_misc_rpc::kestrel::now_secs(),
    }));
    let refusals = ctx.get(REFUSALS);
    *refusals.last_message.lock().unwrap() = refusal.message();
    refusals.count.fetch_add(1, Ordering::SeqCst);
    refusals.notify.notify_all();
}

/// How many refusals there have been so far (for `refused_since`).
pub(crate) fn refusal_count(ctx: &AnyCtx<Config>) -> u64 {
    ctx.get(REFUSALS).count.load(Ordering::SeqCst)
}

/// Waits until an exit refuses this device, counting only refusals after
/// the first `seen`, and answers why, in words for the owner.
pub(crate) async fn refused_since(ctx: &AnyCtx<Config>, seen: u64) -> String {
    let refusals = ctx.get(REFUSALS);
    refusals
        .notify
        .wait_until(|| (refusals.count.load(Ordering::SeqCst) != seen).then_some(()))
        .await;
    refusals.last_message.lock().unwrap().clone()
}

/// The last refusal (for `conn_info`): `{reason, exit, exit_time,
/// device_time, message, at}`, or None.
pub fn last_refusal(ctx: &AnyCtx<Config>) -> Option<serde_json::Value> {
    ctx.get(LAST_REFUSAL).lock().unwrap().clone()
}

/// Connects one session to the exit in use, or (automatic mode) to whichever
/// exit answers first if none is in use or it has stopped answering.
pub async fn connect(
    ctx: &AnyCtx<Config>,
    exits: Vec<(usize, KestrelExit)>,
) -> anyhow::Result<Connected> {
    anyhow::ensure!(!exits.is_empty(), "no exits");
    let current = active(ctx).filter(|a| exits.iter().any(|(i, _)| i == a));
    let (first, rest): (Vec<_>, Vec<_>) = exits
        .into_iter()
        .partition(|(i, _)| current.is_none() || Some(*i) == current);

    let mut racing = FuturesUnordered::new();
    for (i, e) in first {
        racing.push(attempt(ctx, i, e, true));
    }
    let mut waiting = rest;
    let mut errors = Vec::new();
    let head_start = tokio::time::sleep(HEAD_START);
    tokio::pin!(head_start);
    let won = loop {
        tokio::select! {
            r = racing.next(), if !racing.is_empty() => match r {
                Some(Ok(v)) => break v,
                Some(Err(e)) => {
                    errors.push(format!("{e:#}"));
                    // the active exit failed outright: don't wait out its head start
                    if racing.is_empty() {
                        for (i, e) in waiting.drain(..) {
                            racing.push(attempt(ctx, i, e, true));
                        }
                        if racing.is_empty() {
                            anyhow::bail!("no exit answered: {}", errors.join("; "));
                        }
                    }
                }
                None => unreachable!(),
            },
            _ = &mut head_start, if !waiting.is_empty() => {
                for (i, e) in waiting.drain(..) {
                    racing.push(attempt(ctx, i, e, true));
                }
            }
        }
    };

    // all sessions use one exit: the first choice sticks, a failover moves it
    let idx = won.3;
    let slot = ctx.get(ACTIVE);
    let before = current.unwrap_or(NONE);
    match slot.compare_exchange(before, idx, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) if before != idx => {
            tracing::info!(exit = won.2.city.as_str(), "using this exit");
            crate::session::exit_switched(ctx);
        }
        Ok(_) => {}
        Err(now) if now == idx => {}
        Err(_) => anyhow::bail!("another session moved to a different exit"),
    }
    Ok(won)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exit(city: &str, key: char) -> KestrelExit {
        KestrelExit {
            endpoint: format!("{}.example:443", city.to_lowercase()),
            pubkey: key.to_string().repeat(64),
            city: city.into(),
            disguise: None,
            disguise_addrs: vec![],
        }
    }

    #[test]
    fn looked_up_addresses_follow_the_edge_not_the_path() {
        let mut chicago = exit("Chicago", 'b');
        chicago.disguise = Some("wss://edge.example.dev/old".into());
        chicago.disguise_addrs = vec!["104.21.25.78:443".into()];
        let told = |url: &str| {
            let mut e = exit("Chicago", 'b');
            e.disguise = Some(url.into());
            e
        };
        // the same address told again (as an exit's report has it, with no
        // addresses) changes nothing
        assert!(merged(&[chicago.clone()], &[told("wss://edge.example.dev/old")]).is_none());
        // a new secret path on the same edge keeps the addresses
        let next = merged(&[chicago.clone()], &[told("wss://edge.example.dev/new")]).unwrap();
        assert_eq!(next[0].disguise.as_deref(), Some("wss://edge.example.dev/new"));
        assert_eq!(next[0].disguise_addrs, ["104.21.25.78:443"]);
        // a different edge drops them: they were another name's
        let next = merged(&[chicago.clone()], &[told("wss://other-edge.example.dev/old")]).unwrap();
        assert!(next[0].disguise_addrs.is_empty());
        // an exit that says nothing about its disguise leaves it as it was
        assert!(merged(&[chicago.clone()], &[exit("Chicago", 'b')]).is_none());
    }

    #[test]
    fn an_exit_never_supplies_looked_up_addresses() {
        let mut stranger = exit("Paris", 'c');
        stranger.disguise = Some("wss://edge-par.example.dev/x".into());
        stranger.disguise_addrs = vec!["192.0.2.9:443".into()];
        let next = merged(&[exit("Chicago", 'b')], &[stranger]).unwrap();
        assert_eq!(next[1].disguise.as_deref(), Some("wss://edge-par.example.dev/x"));
        assert!(next[1].disguise_addrs.is_empty());
    }

    #[test]
    fn same_edge_compares_host_and_port() {
        assert!(same_edge(Some("wss://a.example.dev/x"), Some("wss://a.example.dev/y")));
        assert!(!same_edge(Some("wss://a.example.dev/x"), Some("wss://a.example.dev:8443/x")));
        assert!(!same_edge(Some("wss://a.example.dev/x"), Some("wss://b.example.dev/x")));
        assert!(!same_edge(None, Some("wss://a.example.dev/x")));
        assert!(!same_edge(None, None));
    }

    #[test]
    fn learnt_exits_are_appended_so_indexes_stay_put() {
        let frankfurt = exit("Frankfurt", 'a');
        let chicago = exit("Chicago", 'b');
        let next = merged(&[frankfurt.clone()], &[chicago.clone(), frankfurt.clone()]).unwrap();
        assert_eq!(next, [frankfurt.clone(), chicago.clone()]);
        // nothing new: nothing to do
        assert!(merged(&next, &[chicago.clone()]).is_none());
        // a device with no list takes the whole list
        assert_eq!(merged(&[], &[chicago.clone()]).unwrap(), [chicago.clone()]);
        // a known exit that gains a disguised address gets it, in place
        let mut disguised = chicago.clone();
        disguised.disguise = Some("wss://edge.example.dev/k/abc".into());
        let next2 = merged(&next, &[disguised.clone()]).unwrap();
        assert_eq!(next2, [frankfurt, disguised]);
    }

    #[test]
    fn a_known_exit_at_another_address_is_noted_not_forced() {
        let frankfurt = exit("Frankfurt", 'a');
        let chicago = exit("Chicago", 'b');
        let mut moved = chicago.clone();
        moved.endpoint = "203.0.113.9:443".into();
        let list = [frankfurt.clone(), chicago.clone()];
        // the address is noted as the exit's other one...
        assert_eq!(
            reported_moves(&list, &[moved.clone(), frankfurt.clone()]),
            [("b".repeat(64), "203.0.113.9:443".to_string())]
        );
        // ...and the list itself keeps the address that works until the
        // other one is seen to answer
        assert!(merged(&list, &[moved]).is_none());
        // a malformed address is ignored
        let mut bad = chicago.clone();
        bad.endpoint = "nowhere".into();
        assert!(reported_moves(&list, &[bad]).is_empty());
    }

    #[test]
    fn a_network_change_brings_new_disguised_addresses() {
        let mut chicago = exit("Chicago", 'b');
        chicago.disguise_addrs = vec!["104.21.25.78:443".into()];
        let list = [exit("Frankfurt", 'a'), chicago];
        let given = |city: &str, addrs: &[&str]| {
            std::collections::BTreeMap::from([(
                city.to_string(),
                addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            )])
        };
        let (next, set, errors) =
            with_disguise_addrs(&list, &given("chicago", &["172.67.1.2:443", "[2606:4700::1]:443"]), &Default::default());
        assert_eq!(next[1].disguise_addrs, ["172.67.1.2:443", "[2606:4700::1]:443"]);
        assert!(next[0].disguise_addrs.is_empty());
        assert_eq!((set, errors), (vec!["chicago".to_string()], vec![]));
        // an empty list clears them
        assert!(with_disguise_addrs(&list, &given("Chicago", &[]), &Default::default()).0[1].disguise_addrs.is_empty());
        // a bad address is left out, the good ones still taken
        let (next, _, errors) =
            with_disguise_addrs(&list, &given("Chicago", &["edge.example:443", "2606:4700::1", "172.67.1.3:443"]), &Default::default());
        assert_eq!(next[1].disguise_addrs, ["172.67.1.3:443"]);
        assert_eq!(errors.len(), 2);
        let (next, set, errors) = with_disguise_addrs(&list, &given("Paris", &["192.0.2.1:443"]), &Default::default());
        assert_eq!(next, list);
        assert!(set.is_empty() && errors.len() == 1);
    }

    #[test]
    fn addresses_looked_up_for_another_edge_are_not_taken() {
        let mut chicago = exit("Chicago", 'b');
        chicago.disguise = Some("wss://edge-new.example.dev/p".into());
        let list = [exit("Frankfurt", 'a'), chicago];
        let addrs = std::collections::BTreeMap::from([("Chicago".to_string(), vec!["172.67.1.2:443".to_string()])]);
        let url = |u: &str| std::collections::BTreeMap::from([("chicago".to_string(), u.to_string())]);
        // looked up for the edge the exit has now (another secret path): taken
        let (next, set, errors) = with_disguise_addrs(&list, &addrs, &url("wss://edge-new.example.dev/q"));
        assert_eq!(next[1].disguise_addrs, ["172.67.1.2:443"]);
        assert_eq!((set.len(), errors.len()), (1, 0));
        // looked up for the edge it had before: left alone, and said why
        let (next, set, errors) = with_disguise_addrs(&list, &addrs, &url("wss://edge-old.example.dev/p"));
        assert_eq!(next, list);
        assert!(set.is_empty() && errors.len() == 1);
    }

    #[test]
    fn only_a_clearly_faster_exit_is_worth_moving_to() {
        let ms = Duration::from_millis;
        // one failed comparison dial to the exit in use is no reason to move
        assert!(!clearly_faster(None, ms(40)));
        // a far exit (180 ms) after a failover, the near one back (40 ms)
        assert!(clearly_faster(Some(ms(180)), ms(40)));
        // two close exits: stay put
        assert!(!clearly_faster(Some(ms(100)), ms(85)));
        assert!(!clearly_faster(Some(ms(40)), ms(25)));
        // never to a slower one
        assert!(!clearly_faster(Some(ms(40)), ms(60)));
    }

    #[test]
    fn malformed_exits_are_ignored() {
        let mut bad_key = exit("Chicago", 'b');
        bad_key.pubkey = "zz".repeat(32);
        let mut no_port = exit("Chicago", 'c');
        no_port.endpoint = "chicago.example".into();
        let mut short_key = exit("Chicago", 'd');
        short_key.pubkey = "ab".into();
        let mut no_city = exit("", 'e');
        no_city.city.clear();
        assert!(merged(&[exit("Frankfurt", 'a')], &[bad_key, no_port, short_key, no_city]).is_none());
    }

    /// A device with these exits and no broker.
    fn device_ctx(exits: Vec<KestrelExit>) -> AnyCtx<Config> {
        let mut cfg: Config = serde_json::from_value(serde_json::json!({
            "exit_constraint": "auto", "dry_run": true, "cache": ":memory:"
        }))
        .unwrap();
        cfg.broker = None;
        cfg.kestrel_device = Some(geph5_misc_rpc::kestrel::KestrelDevice {
            name: "test".into(),
            secret: "11".repeat(32),
            stealth: true,
            vpn_mtu: None,
            single_connection: false,
            classical_handshake: false,
            exits,
            exit_choice: None,
            link: None,
        });
        AnyCtx::new(cfg)
    }

    #[test]
    fn exit_list_changes_at_the_same_time_all_stick() {
        const KEYS: &str = "01234567";
        for round in 0..50 {
            let cities: Vec<String> = (0..4).map(|i| format!("Known{i}")).collect();
            let known: Vec<KestrelExit> = cities
                .iter()
                .zip(KEYS.chars())
                .map(|(c, k)| exit(c, k))
                .collect();
            let ctx = device_ctx(known);
            let start = Arc::new(std::sync::Barrier::new(8));
            let mut threads = vec![];
            // four threads each set one exit's looked-up addresses...
            for (i, city) in cities.iter().enumerate() {
                let (ctx, start, city) = (ctx.clone(), start.clone(), city.clone());
                threads.push(std::thread::spawn(move || {
                    let addrs = std::collections::BTreeMap::from([(
                        city,
                        vec![format!("192.0.2.{}:443", i + 1)],
                    )]);
                    start.wait();
                    set_disguise_addrs(&ctx, &addrs, &Default::default());
                }));
            }
            // ...while four reports each bring a new exit
            for (i, key) in KEYS.chars().skip(4).enumerate() {
                let (ctx, start) = (ctx.clone(), start.clone());
                threads.push(std::thread::spawn(move || {
                    let told = serde_json::to_value(vec![exit(&format!("New{i}"), key)]).unwrap();
                    start.wait();
                    learn(&ctx, &told);
                }));
            }
            for t in threads {
                t.join().unwrap();
            }
            let list = exit_list(&ctx);
            assert_eq!(list.len(), 8, "round {round}: an exit learnt was lost: {list:?}");
            for (i, city) in cities.iter().enumerate() {
                let e = list.iter().find(|e| &e.city == city).unwrap();
                assert_eq!(
                    e.disguise_addrs,
                    [format!("192.0.2.{}:443", i + 1)],
                    "round {round}: {city}'s addresses were lost"
                );
            }
        }
    }
}
