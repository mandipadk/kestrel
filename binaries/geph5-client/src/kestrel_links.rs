//! Kestrel: a session that outlives its connections, on the device's side.
//!
//! The first connection to an exit starts the session; `Links` then keeps it
//! supplied with links for as long as it lasts. A connection that is cut,
//! frozen, or lost with the Wi-Fi it was on is replaced, directly or over the
//! disguised address, and the apps' own connections never notice.
//!
//! An exit from before this existed says so by not answering the greeting;
//! the same pipe then carries an ordinary `picomux` session.

mod keeper;
mod lessons;

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyctx::AnyCtx;
use anyhow::Context;
use futures_util::{StreamExt, stream::FuturesUnordered};
use geph5_misc_rpc::{exit::ClientExitCryptPipe, write_prepend_length};
use geph5_rt::{Task, TimeoutExt};
use kestrel_braid::{
    Config as SessionConfig, Event, LinkOptions, MuxStream, Role, Session,
    greeting::{self, Reply, Rewound, SessionId},
    ticket::{self, Secret},
};
use parking_lot::Mutex;
use sillad::Pipe;
use tokio::{io::AsyncReadExt, sync::Notify};

use crate::{
    client::{Config, CtxField},
    kestrel_exits,
};
use keeper::{Action, Keeper, Kind};
use lessons::{Budget, Lessons};

/// How long adding a link may take.
const JOIN_WITHIN: Duration = Duration::from_secs(8);
/// With no way to this exit for so long, see whether another one answers.
const TRY_OTHERS_AFTER: Duration = Duration::from_secs(5);
/// And if so, how long this one still has: the network may have come back that
/// very moment, and moving to another exit ends the session.
const LAST_CHANCE: Duration = Duration::from_secs(3);
/// Shorter than this without a link, the device still counts as connected.
const CONNECTED_STILL: Duration = Duration::from_secs(4);

/// What this network was found to do to links, for the next session on it.
type Learned = Option<(Instant, Vec<(Kind, Lessons)>)>;
static LEARNED: CtxField<Mutex<Learned>> = |_| Mutex::new(None);
const LEARNED_FOR: Duration = Duration::from_secs(5 * 60);

pub struct Links {
    session: Arc<Session>,
    shared: Arc<Shared>,
    _keeper: Task<()>,
}

/// What the rest of the engine tells the task that keeps the links.
struct Shared {
    poke: Notify,
    used: AtomicBool,
    woken: AtomicBool,
    network_changed: AtomicBool,
    new_addresses: AtomicBool,
    alone_since: Mutex<Option<Instant>>,
    links_made: AtomicU64,
    links_lost: AtomicU64,
    rule: Mutex<Option<serde_json::Value>>,
}

/// The device is on another network, whether or not it has a session.
pub fn forget_network(ctx: &AnyCtx<Config>) {
    ctx.get(LEARNED).lock().take();
}

pub enum Started {
    Links(Links),
    /// The exit is from before links.
    Pico(Rewound<Box<dyn Pipe>>),
}

/// Starts a session on a fresh, authenticated connection to exit `idx`.
pub async fn start(
    ctx: &AnyCtx<Config>,
    mut pipe: Box<dyn Pipe>,
    idx: usize,
    disguised: bool,
) -> anyhow::Result<Started> {
    let id: SessionId = rand::random();
    let secret = Secret::new(pipe.shared_secret().context("no shared secret")?, id);
    let sent = Instant::now();
    let greeted = async {
        greeting::greet(&mut pipe, id).await?;
        greeting::read_reply(pipe).await
    };
    let (reply, pipe) = greeted
        .timeout(JOIN_WITHIN)
        .await
        .context("the exit did not answer the greeting")??;
    if reply == Reply::OnlyPicomux {
        tracing::debug!("this exit has one connection per session");
        return Ok(Started::Pico(pipe));
    }
    let session = Arc::new(Session::new(Role::Client, session_config()));
    let kind = if disguised {
        Kind::Disguised
    } else {
        Kind::Direct
    };
    let link = session.attach(
        pipe,
        LinkOptions {
            kind: kind.name().into(),
            rtt: Some(sent.elapsed()),
            ..Default::default()
        },
    );
    let mut keeper = Keeper::new(allowed(ctx, idx), Instant::now());
    if let Some((at, lessons)) = ctx.get(LEARNED).lock().clone()
        && at.elapsed() < LEARNED_FOR
    {
        keeper.remember(lessons);
    }
    keeper.added(link, kind, Budget::default());
    let shared = Arc::new(Shared {
        poke: Notify::new(),
        used: AtomicBool::new(false),
        woken: AtomicBool::new(false),
        network_changed: AtomicBool::new(false),
        new_addresses: AtomicBool::new(false),
        alone_since: Mutex::new(None),
        links_made: AtomicU64::new(1),
        links_lost: AtomicU64::new(0),
        rule: Mutex::new(None),
    });
    let keep = Keep {
        ctx: ctx.clone(),
        idx,
        id,
        secret,
        session: session.clone(),
        shared: shared.clone(),
    };
    Ok(Started::Links(Links {
        session,
        shared,
        _keeper: geph5_rt::spawn(keep.run(keeper)),
    }))
}

/// iOS gives the whole tunnel 50 MB.
fn session_config() -> SessionConfig {
    if cfg!(target_os = "ios") {
        SessionConfig {
            max_window: 2 << 20,
            window_budget: 12 << 20,
            max_held: 28 << 20,
            max_in_flight: 1 << 20,
            ..Default::default()
        }
    } else {
        SessionConfig::default()
    }
}

/// The ways to exit `idx` that this device may use.
fn allowed(ctx: &AnyCtx<Config>, idx: usize) -> Vec<Kind> {
    let (direct, disguised) = kestrel_exits::ways(ctx, idx);
    let mut kinds = vec![];
    if direct {
        kinds.push(Kind::Direct);
    }
    if disguised {
        kinds.push(Kind::Disguised);
    }
    kinds
}

impl Links {
    pub async fn open(&self, metadata: &[u8]) -> std::io::Result<MuxStream> {
        self.shared.used.store(true, Ordering::Relaxed);
        self.shared.poke.notify_one();
        Ok(self.session.open(metadata).await?.into())
    }

    pub fn is_alive(&self) -> bool {
        self.session.is_alive()
    }

    /// Alive, and not cut off for more than a moment.
    pub fn is_connected(&self) -> bool {
        self.is_alive()
            && self
                .shared
                .alone_since
                .lock()
                .is_none_or(|at| at.elapsed() < CONNECTED_STILL)
    }

    pub fn kill(&self, why: &str) {
        self.session.kill(why);
    }

    pub async fn ended(&self) -> String {
        self.session.ended().await
    }

    /// Makes sure of the links before relying on them.
    pub fn check(&self) {
        self.session.check_links(Duration::from_secs(1));
    }

    /// The device slept: any of the links may be gone.
    pub fn woke(&self) {
        self.session.check_links(Duration::ZERO);
        self.shared.woken.store(true, Ordering::Relaxed);
        self.shared.poke.notify_one();
    }

    /// The device is on another network: the links are probably gone, and
    /// whatever was learned about the last network doesn't hold here.
    pub fn network_changed(&self) {
        self.session.check_links(Duration::ZERO);
        self.shared.network_changed.store(true, Ordering::Relaxed);
        self.shared.poke.notify_one();
    }

    /// Disguised addresses were just looked up: a session that is cut off
    /// tries them now rather than after its next wait. Dials under way go on.
    pub fn new_addresses(&self) {
        self.shared.new_addresses.store(true, Ordering::Relaxed);
        self.shared.poke.notify_one();
    }

    /// For the apps and for diagnosis.
    pub fn report(&self) -> serde_json::Value {
        let (waiting, resent) = self.session.backlog();
        let (sent, received) = self.session.carried();
        serde_json::json!({
            "links": self.session.links().iter().map(|l| serde_json::json!({
                "kind": l.kind,
                "age_s": l.age.as_secs(),
                "sent": l.sent,
                "received": l.received,
                "rtt_ms": l.rtt.map(|r| r.as_millis() as u64),
                "working": !l.suspect,
            })).collect::<Vec<_>>(),
            "streams": self.session.stream_count(),
            "links_made": self.shared.links_made.load(Ordering::Relaxed),
            "links_lost": self.shared.links_lost.load(Ordering::Relaxed),
            "cut_off": self.shared.alone_since.lock().is_some(),
            "waiting_bytes": waiting,
            "resent_bytes": resent,
            "sent_bytes": sent,
            "received_bytes": received,
            "network_rule": *self.shared.rule.lock(),
        })
    }
}

struct Keep {
    ctx: AnyCtx<Config>,
    idx: usize,
    id: SessionId,
    secret: Secret,
    session: Arc<Session>,
    shared: Arc<Shared>,
}

enum Joined {
    Yes(ClientExitCryptPipe, Duration),
    /// The exit has no such session (it restarted).
    Gone,
    /// It took the ticket and hung up without a word.
    HungUp,
}

impl Keep {
    async fn run(self, mut keeper: Keeper) {
        let events = self.session.events();
        let mut dials = FuturesUnordered::new();
        let mut others = FuturesUnordered::new();
        let mut others_at = None::<Instant>;
        let mut leave_at = None::<Instant>;
        // how often each way in was answered by hanging up, since it last worked
        let mut hung_up = HashMap::<Kind, u32>::new();
        let mut number = 0u64;
        loop {
            let now = Instant::now();
            if self.shared.used.swap(false, Ordering::Relaxed) {
                keeper.used(now);
            }
            let woken = self.shared.woken.swap(false, Ordering::Relaxed);
            let changed = self.shared.network_changed.swap(false, Ordering::Relaxed);
            if changed {
                self.ctx.get(LEARNED).lock().take();
            }
            if woken || changed {
                // those were dialed from where the device was before
                dials = FuturesUnordered::new();
                keeper.network_changed(changed, now);
                hung_up.clear();
                leave_at = None;
                others_at = Some(now + TRY_OTHERS_AFTER);
            }
            if self.shared.new_addresses.swap(false, Ordering::Relaxed)
                && keeper.alone_since().is_some()
            {
                keeper.retry_now();
            }
            if woken || changed || keeper.alone_since().is_some() {
                // (the exit may have told of a disguised address in the meantime)
                keeper.allowed = allowed(&self.ctx, self.idx);
            }
            let (sent, received) = self.session.carried();
            let (actions, next) = keeper.plan(&self.session.links(), sent + received, now);
            for action in actions {
                match action {
                    Action::Dial(kind, budget) => {
                        number += 1;
                        dials.push(self.dial(kind, budget, number));
                    }
                    Action::Retire(id) => self.session.retire(id),
                }
            }
            *self.shared.alone_since.lock() = keeper.alone_since();
            *self.shared.rule.lock() = rule(&keeper);
            *self.ctx.get(LEARNED).lock() = Some((now, keeper.lessons()));

            if let Some(since) = keeper.alone_since() {
                if leave_at.is_some_and(|at| now >= at) {
                    // it will be raced against the others next
                    self.session
                        .kill("this exit stopped answering, and another one does");
                    return;
                }
                if !keeper.allowed.is_empty()
                    && keeper
                        .allowed
                        .iter()
                        .all(|k| hung_up.get(k).is_some_and(|n| *n >= 2))
                {
                    // it doesn't know what a ticket is: an exit put back to an
                    // older version
                    self.session.kill("the exit doesn't take links any more");
                    return;
                }
                let due = others_at.unwrap_or(since + TRY_OTHERS_AFTER);
                if now >= due && others.is_empty() {
                    others_at = Some(now + TRY_OTHERS_AFTER);
                    others.push(kestrel_exits::another_answers(&self.ctx, self.idx));
                }
            } else {
                others_at = None;
                leave_at = None;
            }

            tokio::select! {
                event = events.recv() => match event {
                    Ok(Event::LinkEnded(link, ending)) => {
                        tracing::debug!(link = debug(&link), ending = debug(ending), "a link ended");
                        if ending != kestrel_braid::Ending::Retired {
                            self.shared.links_lost.fetch_add(1, Ordering::Relaxed);
                        }
                        keeper.ended(&link, ending, Instant::now());
                    }
                    Ok(Event::Over(_)) | Err(_) => return,
                    Ok(Event::LinkSuspect(link)) => {
                        tracing::debug!(link = debug(&link), "a link stopped answering");
                        keeper.suspected(&link, Instant::now());
                    }
                    Ok(Event::LinkRecovered(link)) => keeper.recovered(&link),
                },
                Some((kind, budget, joined)) = dials.next() => {
                    let now = Instant::now();
                    keeper.dialed(kind, matches!(joined, Ok(Joined::Yes(..))), now);
                    match joined {
                        Ok(Joined::Yes(pipe, rtt)) => {
                            hung_up.clear();
                            let link = self.session.attach(pipe, LinkOptions {
                                kind: kind.name().into(),
                                rtt: Some(rtt),
                                send_limit: budget.sent,
                                receive_limit: None,
                            });
                            keeper.added(link, kind, budget);
                            self.shared.links_made.fetch_add(1, Ordering::Relaxed);
                            kestrel_exits::note_link(&self.ctx, kind == Kind::Disguised);
                        }
                        Ok(Joined::Gone) => {
                            self.session.kill("the exit no longer has this session");
                            return;
                        }
                        Ok(Joined::HungUp) => *hung_up.entry(kind).or_default() += 1,
                        Err(err) => {
                            tracing::debug!(kind = kind.name(), err = %format_args!("{err:#}"), "could not add a link");
                        }
                    }
                }
                Some(found) = others.next(), if !others.is_empty() => {
                    if found && keeper.alone_since().is_some() && leave_at.is_none() {
                        leave_at = Some(Instant::now() + LAST_CHANCE);
                        keeper.retry_now();
                    }
                }
                _ = self.shared.poke.notified() => {}
                _ = tokio::time::sleep(next) => {}
            }
        }
    }

    async fn dial(
        &self,
        kind: Kind,
        budget: Budget,
        number: u64,
    ) -> (Kind, Budget, anyhow::Result<Joined>) {
        let joined = self
            .join(kind, budget, number)
            .timeout(JOIN_WITHIN)
            .await
            .unwrap_or_else(|| Err(anyhow::anyhow!("no answer in time")));
        (kind, budget, joined)
    }

    async fn join(&self, kind: Kind, budget: Budget, number: u64) -> anyhow::Result<Joined> {
        let (exit_key, mut pipe) =
            kestrel_exits::dial_way(&self.ctx, self.idx, kind == Kind::Disguised).await?;
        let ticket = self.secret.ticket(self.id, number, budget.received);
        let sent = Instant::now();
        write_prepend_length(&ticket.sealed(exit_key.as_bytes()), &mut pipe).await?;
        let Ok(answer) = pipe.read_u8().await else {
            return Ok(Joined::HungUp);
        };
        if answer == ticket::GONE {
            let mut signature = [0; 64];
            pipe.read_exact(&mut signature).await?;
            exit_key
                .verify_strict(
                    &ticket::gone_message(&ticket),
                    &ed25519_dalek::Signature::from_bytes(&signature),
                )
                .context("someone else said the session is gone")?;
            return Ok(Joined::Gone);
        }
        let keys = self.secret.link_keys(number);
        let rtt = sent.elapsed();
        Ok(Joined::Yes(
            ClientExitCryptPipe::new(pipe, keys.exit_to_client, keys.client_to_exit),
            rtt,
        ))
    }
}

/// What the network was found to do to links, for the report.
fn rule(keeper: &Keeper) -> Option<serde_json::Value> {
    [Kind::Direct, Kind::Disguised].into_iter().find_map(|k| {
        let b = keeper.budget(k);
        (!b.is_none()).then(|| {
            serde_json::json!({
                "kind": k.name(),
                "received_bytes": b.received,
                "sent_bytes": b.sent,
                "seconds": b.age.map(|a| a.as_secs_f64()),
            })
        })
    })
}
