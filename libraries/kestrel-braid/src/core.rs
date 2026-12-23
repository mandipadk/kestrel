//! The session itself, without any I/O: what each link should write next, and
//! what an incoming frame changes. Time is always passed in, so that whole
//! sessions over whole networks can be simulated in tests.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::ErrorKind,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use ahash::AHashMap;
use bytes::{Bytes, BytesMut};
use tokio::sync::Notify;

use crate::{
    closed::ClosedIds,
    frame::{DATA_HEADER, Frame},
    pace::Pace,
};

/// What a stream may be sent before its receiver has said anything.
pub const START_WINDOW: u64 = 256 * 1024;
/// How much of a stream waits in the session for a link to take it.
const UNSENT_MAX: usize = 128 * 1024;
/// A stream that hasn't been read for so long needs no more than that.
const WINDOW_IDLE: Duration = Duration::from_secs(20);
const QUANTUM: i64 = 16 * 1024;
/// A link's first bytes go in small pieces: what's under it seals each write
/// as a whole, and a network that cuts connections early would cost all of a
/// bigger one. This size, with what is added to it on the way down, just
/// fills the 2048 bytes the stealth link pads such a write to.
const YOUNG: u64 = 48 * 1024;
const YOUNG_PIECE: usize = 1900;
/// A piece this small, from a stream that rarely speaks, has someone waiting.
const SMALL: usize = 1200;
const ACK_EVERY: u64 = 32 * 1024;
const ACK_WITHIN: Duration = Duration::from_millis(5);
/// A packet that has waited this long for a link is worth less than nothing.
const PACKET_STALE: Duration = Duration::from_millis(150);
const PACKETS_KEPT: usize = 256;
/// Of one stream's packets, waiting to be read.
const PACKET_BYTES_KEPT: u64 = 1 << 20;
/// How many streams the application may have open.
const MAX_STREAMS: usize = 4 * 1024;
/// How many the peer may bring about: more, because it can be done with some
/// that aren't done yet here.
const MAX_STREAMS_KNOWN: usize = 2 * MAX_STREAMS;
/// What keeping something costs besides its bytes, roughly.
const ENTRY: u64 = 128;
/// With this much waiting to be sent, each stream may add only a little.
const UNSENT_PLENTY: u64 = 32 << 20;
const MAX_METADATA: usize = 8 * 1024;
const RETIRE_WITHIN: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Opens the links, and looks after them.
    Client,
    Server,
}

#[derive(Clone, Debug)]
pub struct Config {
    /// The most one stream may have in flight or waiting to be read.
    pub max_window: u64,
    /// The most the windows of all streams together may be raised by.
    pub window_budget: u64,
    /// The most that may have come in without having been read, all streams
    /// together. An honest peer doesn't get near it.
    pub max_held: u64,
    /// The most one link may carry at once.
    pub max_in_flight: u64,
    /// How long a link may be silent before the client checks on it.
    pub keepalive: Duration,
    /// How long the session waits for a new link when it has none.
    pub linger: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_window: 8 << 20,
            window_budget: 64 << 20,
            max_held: 128 << 20,
            max_in_flight: 8 << 20,
            keepalive: Duration::from_secs(60),
            linger: Duration::from_secs(15 * 60),
        }
    }
}

pub type LinkId = u64;

/// What is known about a link as it is added.
#[derive(Clone, Debug, Default)]
pub struct LinkOptions {
    /// What sort of connection it is, for whoever looks after the links.
    pub kind: String,
    pub rtt: Option<Duration>,
    /// The most it may ever carry, sent and received.
    pub send_limit: Option<u64>,
    pub receive_limit: Option<u64>,
}

/// How a link came to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The connection failed or was closed under us.
    Broken,
    /// It stayed open, but nothing got through any more.
    Stalled,
    /// We were done with it.
    Retired,
    /// The whole session ended.
    SessionOver,
}

#[derive(Clone, Debug)]
pub struct LinkInfo {
    pub id: LinkId,
    pub kind: String,
    pub age: Duration,
    /// Bytes put on the link, and bytes taken off it.
    pub sent: u64,
    pub received: u64,
    /// Of those sent, how many the peer has confirmed.
    pub confirmed: u64,
    pub rtt: Option<Duration>,
    pub silent_for: Duration,
    /// Nothing has got through for longer than it should take.
    pub suspect: bool,
    pub retiring: bool,
}

#[derive(Clone, Debug)]
pub enum Event {
    LinkSuspect(LinkInfo),
    LinkRecovered(LinkInfo),
    LinkEnded(LinkInfo, Ending),
    /// The session is over; nothing more follows.
    Over(String),
}

/// A piece of a stream on its way, perhaps on several links at once.
#[derive(Debug)]
struct Piece {
    stream: u32,
    offset: u64,
    fin: bool,
    body: Bytes,
    arrived: AtomicBool,
    /// Waiting in the resend queue.
    queued: AtomicBool,
}

#[derive(Debug)]
enum Cargo {
    Piece(Arc<Piece>),
    Window(u32),
    Stop(u32),
    /// Only matters to this link, or not worth sending again.
    Other,
}

#[derive(Debug)]
struct Sent {
    end: u64,
    size: u64,
    cargo: Cargo,
    at: Instant,
    /// When it should be there, going by what the link has done so far.
    expected: Instant,
    /// Already handed to another link because this one looked stuck.
    copied: bool,
    // for measuring the delivery rate
    delivered: u64,
    delivered_at: Instant,
    first_sent_at: Instant,
    limited: bool,
}

#[derive(Debug)]
struct Link {
    id: LinkId,
    kind: String,
    opened: Instant,
    pace: Pace,
    notify: Arc<Notify>,
    /// Told when `close` is set or the session is over.
    gone: Arc<Notify>,

    sent_total: u64,
    in_flight: u64,
    sent: VecDeque<Sent>,
    delivered: u64,
    delivered_at: Instant,
    first_sent_at: Instant,
    confirmed: u64,
    /// Everything sent before this point of `delivered` was sent while there
    /// wasn't enough to keep the link full: it says nothing about its speed.
    idle_until: u64,
    /// The writer is busy putting something on the wire.
    writing: bool,

    received_total: u64,
    owed: u64,
    ack_due: Option<Instant>,
    last_heard: Instant,

    last_progress: Instant,
    suspect_since: Option<Instant>,
    /// Data came in lately: once it goes quiet, make sure that's because
    /// there is no more, and not because the link died.
    check_when_quiet: bool,
    want_ping: bool,

    send_limit: Option<u64>,
    tell_limit: Option<u64>,
    retiring: Option<Instant>,
    retire_told: bool,
    retire_heard: bool,
    said_goodbye: bool,
    close: Option<Ending>,
}

impl Link {
    fn usable(&self) -> bool {
        self.suspect_since.is_none() && self.retiring.is_none() && self.close.is_none()
    }

    fn within_limit(&self) -> bool {
        self.send_limit.is_none_or(|limit| self.sent_total < limit)
    }

    /// How big the next piece may be.
    fn piece(&self) -> usize {
        let mut piece = self.pace.piece();
        if self.sent_total < YOUNG {
            piece = piece.min(YOUNG_PIECE);
        }
        match self.send_limit {
            Some(limit) => {
                let left = limit.saturating_sub(self.sent_total) as usize;
                piece.min(left.saturating_sub(DATA_HEADER)).max(64)
            }
            None => piece,
        }
    }

    /// The most of something cut for another link to put on this one. Where
    /// size matters a piece must fit; elsewhere a little more is better than
    /// two pieces.
    fn fits(&self) -> usize {
        if self.sent_total < YOUNG || self.send_limit.is_some() {
            self.piece()
        } else {
            self.piece() * 2
        }
    }

    fn close(&mut self, ending: Ending) {
        self.close.get_or_insert(ending);
        self.notify.notify_one();
        self.gone.notify_one();
    }

    fn has_room(&self) -> bool {
        self.in_flight < self.pace.cap() && self.within_limit()
    }

    fn info(&self, now: Instant) -> LinkInfo {
        LinkInfo {
            id: self.id,
            kind: self.kind.clone(),
            age: now.saturating_duration_since(self.opened),
            sent: self.sent_total,
            received: self.received_total,
            confirmed: self.confirmed,
            rtt: self.pace.srtt(),
            silent_for: now.saturating_duration_since(self.last_heard),
            suspect: self.suspect_since.is_some(),
            retiring: self.retiring.is_some(),
        }
    }

    /// How long an ack takes to come back once something has arrived.
    fn ack_time(&self) -> Duration {
        self.pace.srtt().unwrap_or(Duration::from_millis(200)) / 2 + ACK_WITHIN
    }

    /// How much later than expected still means nothing.
    fn lateness(&self) -> Duration {
        self.pace.jitter().max(Duration::from_millis(30))
    }

    fn put_piece(&mut self, piece: Arc<Piece>, now: Instant, out: &mut BytesMut) {
        let frame = Frame::Data {
            stream: piece.stream,
            offset: piece.offset,
            fin: piece.fin,
            body: piece.body.clone(),
        };
        encode(self, now, frame, Cargo::Piece(piece), out);
    }

    fn record(&mut self, now: Instant, size: u64, cargo: Cargo) {
        if self.sent.is_empty() {
            self.delivered_at = now;
            self.first_sent_at = now;
            self.last_progress = now;
        }
        self.sent_total += size;
        self.in_flight += size;
        let expected = now + self.pace.arrives_in(self.in_flight);
        self.sent.push_back(Sent {
            end: self.sent_total,
            size,
            cargo,
            at: now,
            expected,
            copied: false,
            delivered: self.delivered,
            delivered_at: self.delivered_at,
            first_sent_at: self.first_sent_at,
            limited: self.delivered < self.idle_until,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    None,
    /// Had nothing to send until just now: goes ahead of the bulk.
    Fresh,
    Bulk,
}

#[derive(Debug)]
struct Stream {
    // sending
    unsent: BytesMut,
    /// Pieces to send once more, before anything new.
    again: VecDeque<Arc<Piece>>,
    next_offset: u64,
    peer_max: u64,
    in_flight: usize,
    fin_wanted: bool,
    fin_sent: bool,
    /// The peer doesn't want the rest.
    stopped: bool,
    turn: Turn,
    deficit: i64,
    writer: Option<Waker>,

    // receiving
    ready: VecDeque<Bytes>,
    waiting: BTreeMap<u64, Bytes>,
    /// All of the stream up to here has arrived.
    whole: u64,
    read: u64,
    my_max: u64,
    window: u64,
    window_told_at: Option<Instant>,
    window_queued: bool,
    ends_at: Option<u64>,
    reader: Option<Waker>,
    packets: VecDeque<Bytes>,
    packet_reader: Option<Waker>,
    /// What `ready`, `waiting` and `packets` take up.
    held: u64,

    /// Opened by the peer, and not handed to the application yet.
    unannounced: bool,
    dropped: bool,
}

impl Stream {
    fn new(window: u64) -> Self {
        Self {
            unsent: BytesMut::new(),
            again: VecDeque::new(),
            next_offset: 0,
            peer_max: START_WINDOW,
            in_flight: 0,
            fin_wanted: false,
            fin_sent: false,
            stopped: false,
            turn: Turn::None,
            deficit: 0,
            writer: None,
            ready: VecDeque::new(),
            waiting: BTreeMap::new(),
            whole: 0,
            read: 0,
            my_max: START_WINDOW,
            window,
            window_told_at: None,
            window_queued: false,
            ends_at: None,
            reader: None,
            packets: VecDeque::new(),
            packet_reader: None,
            held: 0,
            unannounced: false,
            dropped: false,
        }
    }

    fn push_ready(&mut self, body: Bytes) {
        self.held += body.len() as u64 + ENTRY;
        self.ready.push_back(body);
    }

    /// Takes up to `most` bytes off the front of what can be read.
    fn take_ready(&mut self, most: usize) -> Option<Bytes> {
        let front = self.ready.front_mut()?;
        let taken = front.split_to(front.len().min(most));
        self.held -= taken.len() as u64;
        if front.is_empty() {
            self.ready.pop_front();
            self.held -= ENTRY;
        }
        Some(taken)
    }

    fn push_packet(&mut self, body: Bytes) {
        self.held += body.len() as u64 + ENTRY;
        self.packets.push_back(body);
        let mut bytes: u64 = self.packets.iter().map(|b| b.len() as u64).sum();
        while self.packets.len() > PACKETS_KEPT || bytes > PACKET_BYTES_KEPT {
            bytes -= self.take_packet().map_or(0, |b| b.len() as u64);
        }
    }

    fn take_packet(&mut self) -> Option<Bytes> {
        let body = self.packets.pop_front()?;
        self.held -= body.len() as u64 + ENTRY;
        Some(body)
    }

    fn sendable(&self) -> usize {
        self.unsent
            .len()
            .min(self.peer_max.saturating_sub(self.next_offset) as usize)
    }

    fn has_turn_to_take(&self) -> bool {
        !self.stopped
            && (!self.again.is_empty()
                || self.sendable() > 0
                || (self.fin_wanted && !self.fin_sent && self.unsent.is_empty()))
    }

    fn sending_done(&self) -> bool {
        self.stopped || (self.fin_sent && self.in_flight == 0)
    }

    fn receiving_done(&self) -> bool {
        self.ends_at.is_some_and(|end| self.whole >= end)
    }
}

/// What a link's writer should do.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// Put the filled buffer on the wire, then ask again.
    Write,
    /// Nothing until notified, or until this moment.
    Wait(Option<Instant>),
    Close,
}

/// The peer broke the rules; there is no going on with it.
#[derive(Debug)]
pub struct Violation(pub &'static str);

pub struct Core {
    role: Role,
    cfg: Config,
    links: Vec<Link>,
    next_link: LinkId,
    streams: AHashMap<u32, Stream>,
    next_stream: u32,
    closed_mine: ClosedIds,
    closed_theirs: ClosedIds,

    /// What all streams have in `again`.
    resend_bytes: u64,
    fresh: VecDeque<u32>,
    bulk: VecDeque<u32>,
    unsent_bytes: u64,
    /// Small, urgent pieces also to go on a second link, and the link each has
    /// already gone on.
    twice: VecDeque<(Arc<Piece>, LinkId)>,
    /// Bytes of those, against what they may cost.
    twice_bytes: u64,
    packets: VecDeque<(Instant, u32, Bytes)>,
    /// What packets may still take before it's the streams' turn.
    packets_share: i64,
    windows: VecDeque<u32>,
    stops: BTreeSet<u32>,
    granted: u64,
    /// What all streams hold (see `Stream::held`).
    held: u64,

    first_accepted: bool,
    early: VecDeque<(u32, Bytes)>,
    /// Streams the peer opened, for the application to take: the first one it
    /// opened comes first, the others as they arrive.
    pub accepted: VecDeque<(u32, Bytes)>,
    pub accept_notify: Arc<Notify>,
    /// Told when the ticker should look again sooner than it planned to.
    pub tick_notify: Arc<Notify>,
    pub over_notify: Arc<Notify>,
    pub events: async_channel::Sender<Event>,
    wakers: Vec<Waker>,
    linkless_since: Option<Instant>,
    started: Instant,
    over: Option<String>,
    /// Bytes sent more than once.
    pub resent: u64,
    /// Bytes on all links there ever were: sent, received.
    pub carried: (u64, u64),
}

impl Core {
    pub fn new(
        role: Role,
        cfg: Config,
        events: async_channel::Sender<Event>,
        now: Instant,
    ) -> Self {
        Self {
            role,
            cfg,
            links: vec![],
            next_link: 1,
            streams: AHashMap::new(),
            next_stream: match role {
                Role::Client => 1,
                Role::Server => 2,
            },
            closed_mine: ClosedIds::default(),
            closed_theirs: ClosedIds::default(),
            resend_bytes: 0,
            fresh: VecDeque::new(),
            bulk: VecDeque::new(),
            unsent_bytes: 0,
            twice: VecDeque::new(),
            twice_bytes: 0,
            packets: VecDeque::new(),
            packets_share: QUANTUM,
            windows: VecDeque::new(),
            stops: BTreeSet::new(),
            granted: 0,
            held: 0,
            first_accepted: false,
            early: VecDeque::new(),
            accepted: VecDeque::new(),
            accept_notify: Arc::new(Notify::new()),
            tick_notify: Arc::new(Notify::new()),
            over_notify: Arc::new(Notify::new()),
            events,
            wakers: vec![],
            linkless_since: Some(now),
            started: now,
            over: None,
            resent: 0,
            carried: (0, 0),
        }
    }

    /// The wakers to call once the session's lock is let go.
    pub fn take_wakers(&mut self) -> Vec<Waker> {
        std::mem::take(&mut self.wakers)
    }

    pub fn over(&self) -> Option<&str> {
        self.over.as_deref()
    }

    /// Whether the stream is open here, and the application has heard of it.
    pub fn knows(&self, id: u32) -> bool {
        self.streams.get(&id).is_some_and(|s| !s.unannounced)
    }

    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    pub fn links(&self, now: Instant) -> Vec<LinkInfo> {
        self.links
            .iter()
            .filter(|l| l.close.is_none())
            .map(|l| l.info(now))
            .collect()
    }

    /// Bytes waiting here because no link will take them yet.
    pub fn backlog(&self) -> u64 {
        self.unsent_bytes + self.resend_bytes
    }

    // ---- links ----

    pub fn attach(&mut self, options: LinkOptions, now: Instant) -> (LinkId, Arc<Notify>) {
        let id = self.next_link;
        self.next_link += 1;
        let notify = Arc::new(Notify::new());
        self.links.push(Link {
            id,
            kind: options.kind,
            opened: now,
            pace: Pace::new(self.cfg.max_in_flight, options.rtt, self.started),
            notify: notify.clone(),
            gone: Arc::new(Notify::new()),
            sent_total: 0,
            in_flight: 0,
            sent: VecDeque::new(),
            delivered: 0,
            delivered_at: now,
            first_sent_at: now,
            confirmed: 0,
            idle_until: 0,
            writing: false,
            received_total: 0,
            owed: 0,
            ack_due: None,
            last_heard: now,
            last_progress: now,
            suspect_since: None,
            check_when_quiet: false,
            // finds out the round trip time before anything depends on it
            want_ping: true,
            send_limit: options.send_limit,
            tell_limit: options.receive_limit,
            retiring: None,
            retire_told: false,
            retire_heard: false,
            said_goodbye: false,
            close: None,
        });
        self.linkless_since = None;
        self.rescue(now);
        self.tick_notify.notify_one();
        (id, notify)
    }

    fn link(&mut self, id: LinkId) -> Option<&mut Link> {
        self.links.iter_mut().find(|l| l.id == id)
    }

    /// The link's connection is gone. Whatever was on it goes on another.
    pub fn detach(&mut self, id: LinkId, ending: Ending, now: Instant) {
        let Some(at) = self.links.iter().position(|l| l.id == id) else {
            return;
        };
        let mut link = self.links.remove(at);
        let ending = match (&self.over, link.close) {
            (Some(_), _) => Ending::SessionOver,
            (_, Some(ours)) => ours,
            // the other end closes a link both agreed to retire
            (_, None) if link.retiring.is_some() => Ending::Retired,
            _ => ending,
        };
        for sent in std::mem::take(&mut link.sent).into_iter().rev() {
            self.send_again(sent);
        }
        self.emit(Event::LinkEnded(link.info(now), ending));
        if self.links.is_empty() {
            self.linkless_since = Some(now);
        }
        self.notify_links();
        self.tick_notify.notify_one();
    }

    /// No new data on this link; it closes once what it carries has arrived.
    pub fn retire(&mut self, id: LinkId, now: Instant) {
        if let Some(link) = self.link(id) {
            link.retiring.get_or_insert(now);
            link.notify.notify_one();
        }
        self.notify_links();
        self.tick_notify.notify_one();
    }

    /// Keeps a link from ever carrying more than this in one direction or the
    /// other, counted from its start.
    pub fn limit(&mut self, id: LinkId, send: Option<u64>, receive: Option<u64>) {
        if let Some(link) = self.link(id) {
            link.send_limit = send;
            link.tell_limit = receive;
            link.notify.notify_one();
        }
    }

    /// Checks every link not heard from for `silent`, rather than waiting for
    /// its turn: after a sleep (zero: all of them), or before relying on it.
    pub fn check_links(&mut self, silent: Duration, now: Instant) {
        for link in &mut self.links {
            if now.saturating_duration_since(link.last_heard) < silent || !link.sent.is_empty() {
                continue;
            }
            link.want_ping = true;
            link.notify.notify_one();
        }
        self.tick_notify.notify_one();
    }

    /// Takes a link for dead without waiting to find out.
    pub fn abandon(&mut self, id: LinkId) {
        if let Some(link) = self.link(id) {
            link.close(Ending::Stalled);
        }
    }

    /// Told once the link's connection should be closed.
    pub fn gone(&self, id: LinkId) -> Option<Arc<Notify>> {
        self.links
            .iter()
            .find(|l| l.id == id)
            .map(|l| l.gone.clone())
    }

    /// Whether the link's connection should be closed by now.
    pub fn closing(&self, id: LinkId) -> bool {
        self.over.is_some()
            || self
                .links
                .iter()
                .find(|l| l.id == id)
                .is_none_or(|l| l.close.is_some())
    }

    pub fn kill(&mut self, why: &str) {
        if self.over.is_some() {
            return;
        }
        self.over = Some(why.to_string());
        for stream in self.streams.values_mut() {
            self.wakers.extend(stream.reader.take());
            self.wakers.extend(stream.writer.take());
            self.wakers.extend(stream.packet_reader.take());
            stream.unsent = BytesMut::new();
            stream.again.clear();
        }
        self.packets.clear();
        self.unsent_bytes = 0;
        self.resend_bytes = 0;
        self.over_notify.notify_waiters();
        self.accept_notify.notify_waiters();
        self.accept_notify.notify_one();
        self.emit(Event::Over(why.to_string()));
        for link in &self.links {
            link.notify.notify_one();
            link.gone.notify_one();
        }
        self.tick_notify.notify_one();
    }

    fn emit(&self, event: Event) {
        // only the client looks after links; nobody would ever take the server's
        if self.role == Role::Server {
            return;
        }
        let _ = self.events.try_send(event);
    }

    /// Puts something a link was carrying back in the queue, ahead of new data.
    fn send_again(&mut self, sent: Sent) {
        match sent.cargo {
            Cargo::Piece(piece) => self.queue_again(piece, true),
            Cargo::Window(id) => {
                if let Some(s) = self.streams.get_mut(&id)
                    && !s.window_queued
                    && !s.receiving_done()
                {
                    s.window_queued = true;
                    self.windows.push_back(id);
                }
            }
            Cargo::Stop(id) => {
                self.stops.insert(id);
            }
            Cargo::Other => {}
        }
    }

    fn queue_again(&mut self, piece: Arc<Piece>, front: bool) {
        if piece.arrived.load(Relaxed) || piece.queued.load(Relaxed) {
            return;
        }
        let id = piece.stream;
        let Some(s) = self.streams.get_mut(&id).filter(|s| !s.stopped) else {
            return;
        };
        piece.queued.store(true, Relaxed);
        self.resend_bytes += piece.body.len() as u64;
        if front {
            s.again.push_front(piece);
        } else {
            s.again.push_back(piece);
        }
        self.give_turn(id);
    }

    /// Takes the next piece a stream has to send once more, if any still
    /// matters.
    fn take_again(&mut self, id: u32) -> Option<Arc<Piece>> {
        let s = self.streams.get_mut(&id)?;
        while let Some(piece) = s.again.pop_front() {
            piece.queued.store(false, Relaxed);
            self.resend_bytes -= piece.body.len() as u64;
            if !piece.arrived.load(Relaxed) {
                return Some(piece);
            }
        }
        None
    }

    /// Whatever is stuck on suspect links is sent on healthy ones too.
    fn rescue(&mut self, now: Instant) {
        if !self.links.iter().any(|l| l.usable() && l.within_limit()) {
            return;
        }
        let mut again = vec![];
        for link in self.links.iter_mut().filter(|l| l.suspect_since.is_some()) {
            for sent in link.sent.iter_mut().filter(|s| !s.copied) {
                sent.copied = true;
                let cargo = match &sent.cargo {
                    Cargo::Piece(p) => Cargo::Piece(p.clone()),
                    Cargo::Window(id) => Cargo::Window(*id),
                    Cargo::Stop(id) => Cargo::Stop(*id),
                    Cargo::Other => continue,
                };
                again.push(Sent {
                    cargo,
                    at: now,
                    ..*sent
                });
            }
        }
        if again.is_empty() {
            return;
        }
        for sent in again.into_iter().rev() {
            self.send_again(sent);
        }
        self.notify_links();
    }

    fn notify_links(&self) {
        for link in self.links.iter().filter(|l| l.usable()) {
            link.notify.notify_one();
        }
    }

    /// Something is ready to send: wakes the link best placed to take it, or
    /// all of them when there's enough for all.
    fn notify_for_data(&self) {
        if self.backlog() > 48 * 1024 {
            for link in self.links.iter().filter(|l| l.usable() && l.has_room()) {
                link.notify.notify_one();
            }
        } else if let Some(best) = self
            .links
            .iter()
            .filter(|l| l.usable() && l.has_room())
            .min_by_key(|l| l.pace.arrives_in(l.in_flight))
        {
            best.notify.notify_one();
        }
    }

    // ---- what to write ----

    pub fn next(&mut self, id: LinkId, now: Instant, out: &mut BytesMut) -> Next {
        out.clear();
        let Some(at) = self.links.iter().position(|l| l.id == id) else {
            return Next::Close;
        };
        self.links[at].writing = false;
        if self.links[at].close.is_some() {
            return Next::Close;
        }
        if self.over.is_some() {
            if self.links[at].said_goodbye {
                return Next::Close;
            }
            self.links[at].said_goodbye = true;
            Frame::Goodbye.encode(out);
            return Next::Write;
        }

        let was_idle = self.links[at].sent.is_empty();
        self.link_business(at, now, out);
        if self.links[at].suspect_since.is_none() {
            self.session_business(at, now, out);
            if self.links[at].usable() && self.links[at].within_limit() {
                self.take_twice(at, now, out);
            }
            let target = self.links[at].piece();
            while out.len() < target && self.links[at].usable() && self.links[at].has_room() {
                // (the end of a stream is something to send, but has no bytes)
                if self.backlog() > 0
                    || !self.packets.is_empty()
                    || !self.fresh.is_empty()
                    || !self.bulk.is_empty()
                {
                    if !self.worth_taking(at) {
                        break;
                    }
                    if self.take_one(at, now, out) {
                        continue;
                    }
                }
                if !self.overtake(at, now, out) {
                    break;
                }
            }
            let link = &mut self.links[at];
            if out.len() < target && link.has_room() {
                link.idle_until = link.delivered + link.in_flight + 1;
            }
        }

        let link = &mut self.links[at];
        if link.usable() && !link.within_limit() {
            // as much as it may ever carry: over to the others
            link.retiring = Some(now);
        }
        if link.retiring.is_some() && !link.retire_told {
            link.retire_told = true;
            encode(link, now, Frame::Retire, Cargo::Other, out);
        }
        if link.owed > 0
            && (!out.is_empty()
                || link.owed >= ACK_EVERY
                || link.ack_due.is_none_or(|due| now >= due))
        {
            let before = out.len();
            Frame::Ack {
                upto: link.received_total,
                delay_us: now
                    .saturating_duration_since(link.last_heard)
                    .as_micros()
                    .min(u32::MAX as u128) as u32,
            }
            .encode(out);
            link.sent_total += (out.len() - before) as u64;
            link.owed = 0;
            link.ack_due = None;
        }
        if out.is_empty() {
            let link = &self.links[at];
            if self.role == Role::Client && link.owed == 0 && self.finished_retiring(link) {
                self.links[at].close(Ending::Retired);
                return Next::Close;
            }
            return Next::Wait(link.ack_due);
        }
        self.links[at].writing = true;
        self.carried.0 += out.len() as u64;
        if was_idle && !self.links[at].sent.is_empty() {
            self.tick_notify.notify_one();
        }
        Next::Write
    }

    fn finished_retiring(&self, link: &Link) -> bool {
        link.retiring.is_some() && link.retire_heard && link.retire_told && link.sent.is_empty()
    }

    fn link_business(&mut self, at: usize, now: Instant, out: &mut BytesMut) {
        let link = &mut self.links[at];
        if let Some(upto) = link.tell_limit.take() {
            encode(link, now, Frame::Limit { upto }, Cargo::Other, out);
        }
        if link.want_ping {
            link.want_ping = false;
            encode(link, now, Frame::Ping, Cargo::Other, out);
        }
    }

    /// Window updates and the like: small, and someone is waiting for them.
    fn session_business(&mut self, at: usize, now: Instant, out: &mut BytesMut) {
        if self.windows.is_empty() && self.stops.is_empty() || !self.links[at].usable() {
            return;
        }
        // not on a link that is much slower than the best one
        let best = self
            .links
            .iter()
            .filter(|l| l.usable())
            .map(|l| l.pace.arrives_in(l.in_flight))
            .min()
            .unwrap_or_default();
        let link = &mut self.links[at];
        if link.pace.arrives_in(link.in_flight) > best * 2 + Duration::from_millis(20) {
            return;
        }
        while out.len() < 4096
            && let Some(id) = self.stops.pop_first()
        {
            encode(link, now, Frame::Stop { stream: id }, Cargo::Stop(id), out);
        }
        while out.len() < 4096
            && let Some(id) = self.windows.pop_front()
        {
            let Some(s) = self.streams.get_mut(&id) else {
                continue;
            };
            s.window_queued = false;
            let frame = Frame::Window {
                stream: id,
                max: s.my_max,
            };
            encode(link, now, frame, Cargo::Window(id), out);
        }
    }

    /// Whether this link should take the next piece, or leave it for another
    /// that would have it there sooner even after a wait.
    fn worth_taking(&self, at: usize) -> bool {
        let link = &self.links[at];
        // (the same size whichever link asks, or two could each leave it to
        // the other)
        let piece = self.backlog().clamp(1200, 16 * 1024);
        let here = link.pace.arrives_in(link.in_flight + piece);
        let backlog = self.backlog();
        for other in &self.links {
            if other.id == link.id || !other.usable() || !other.within_limit() {
                continue;
            }
            if link.pace.srtt().is_none() && (other.pace.srtt().is_some() || other.id < link.id) {
                // nothing is known about this one until its first ping is back
                return false;
            }
            if !other.writing && other.has_room() {
                // equal links would hand it back and forth: some slack
                if other.pace.arrives_in(other.in_flight + piece) + Duration::from_millis(2) < here
                {
                    other.notify.notify_one();
                    return false;
                }
            } else if other
                .pace
                .arrives_in(other.in_flight.saturating_add(backlog))
                + Duration::from_millis(2)
                < here
            {
                return false;
            }
        }
        true
    }

    /// With nothing new to send, repeats a piece that a slower link still has
    /// on its way, if it would be there sooner from here. The end of a
    /// download, or a stream whose window is full, waits for exactly that.
    fn overtake(&mut self, at: usize, now: Instant, out: &mut BytesMut) -> bool {
        let mine = self.links[at].id;
        let size = self.links[at].pace.piece() as u64;
        let link = &self.links[at];
        if link.pace.srtt().is_none() {
            return false;
        }
        let here = now + link.pace.arrives_in(link.in_flight + size) + Duration::from_millis(15);
        let mut found = None;
        'links: for other in &mut self.links {
            if other.id == mine {
                continue;
            }
            let (back, late) = (other.ack_time(), other.lateness());
            for sent in other.sent.iter_mut().filter(|s| !s.copied) {
                let Cargo::Piece(piece) = &sent.cargo else {
                    continue;
                };
                if piece.arrived.load(Relaxed) || piece.queued.load(Relaxed) {
                    continue;
                }
                let slower = sent.expected > here;
                let overdue = now > sent.expected + back + late;
                if slower || overdue {
                    sent.copied = true;
                    found = Some(piece.clone());
                    break 'links;
                }
                // the rest was sent later still, but may be just as slow
                if sent.expected + back + late > now && sent.expected < here {
                    break;
                }
            }
        }
        let Some(piece) = found else {
            return false;
        };
        let piece = self.cut_to_fit(at, piece);
        self.resent += piece.body.len() as u64;
        self.links[at].put_piece(piece, now, out);
        true
    }

    /// A piece was cut to the size of the link it first went on. On one that
    /// takes less it goes in parts, or a network that lets only so much
    /// through per connection might never let it through at all. Returns the
    /// first part; the rest is next in line.
    fn cut_to_fit(&mut self, at: usize, piece: Arc<Piece>) -> Arc<Piece> {
        let most = self.links[at].fits();
        if piece.body.len() <= most {
            return piece;
        }
        let Some(s) = self.streams.get_mut(&piece.stream) else {
            return piece;
        };
        if piece.arrived.swap(true, Relaxed) {
            return piece;
        }
        // The two take the place of the one, wherever that still is.
        s.in_flight += 1;
        let part = |body: Bytes, offset: u64, fin: bool, queued: bool| {
            Arc::new(Piece {
                stream: piece.stream,
                offset,
                fin,
                body,
                arrived: AtomicBool::new(false),
                queued: AtomicBool::new(queued),
            })
        };
        let rest = piece.body.slice(most..);
        self.resend_bytes += rest.len() as u64;
        s.again
            .push_front(part(rest, piece.offset + most as u64, piece.fin, true));
        self.give_turn(piece.stream);
        part(piece.body.slice(..most), piece.offset, false, false)
    }

    /// Moves one piece from the session's queues onto the link.
    fn take_one(&mut self, at: usize, now: Instant, out: &mut BytesMut) -> bool {
        let streams = !self.fresh.is_empty() || !self.bulk.is_empty();
        while (self.packets_share > 0 || !streams)
            && let Some((since, stream, body)) = self.packets.pop_front()
        {
            if now.saturating_duration_since(since) > PACKET_STALE {
                continue;
            }
            self.packets_share = (self.packets_share - body.len() as i64).max(-QUANTUM);
            let frame = Frame::Datagram { stream, body };
            encode(&mut self.links[at], now, frame, Cargo::Other, out);
            return true;
        }
        let most = self.links[at].piece();
        loop {
            let (id, fresh) = match (self.fresh.front(), self.bulk.front()) {
                (Some(id), _) => (*id, true),
                (None, Some(id)) => (*id, false),
                // (what looked like something to send turned out not to be)
                (None, None) if streams && !self.packets.is_empty() => {
                    return self.take_one(at, now, out);
                }
                (None, None) => return false,
            };
            let queue = if fresh {
                &mut self.fresh
            } else {
                &mut self.bulk
            };
            let Some(s) = self.streams.get_mut(&id) else {
                queue.pop_front();
                continue;
            };
            if !s.has_turn_to_take() {
                queue.pop_front();
                if fresh {
                    // one round among the bulk before it may jump the queue
                    // again, or a busy stream could always go first
                    s.turn = Turn::Bulk;
                    self.bulk.push_back(id);
                } else {
                    s.turn = Turn::None;
                }
                continue;
            }
            if s.deficit <= 0 {
                s.deficit += QUANTUM;
                queue.pop_front();
                s.turn = Turn::Bulk;
                self.bulk.push_back(id);
                continue;
            }
            if !s.again.is_empty() {
                if let Some(piece) = self.take_again(id) {
                    let piece = self.cut_to_fit(at, piece);
                    let len = piece.body.len();
                    if let Some(s) = self.streams.get_mut(&id) {
                        s.deficit -= len.max(64) as i64;
                    }
                    self.packets_share = (self.packets_share + len as i64).min(QUANTUM);
                    self.resent += len as u64;
                    self.links[at].put_piece(piece, now, out);
                    return true;
                }
                continue;
            }
            let len = s.sendable().min(most).min(u16::MAX as usize);
            let body = s.unsent.split_to(len).freeze();
            self.unsent_bytes -= len as u64;
            let fin = s.fin_wanted && s.unsent.is_empty();
            let piece = Arc::new(Piece {
                stream: id,
                offset: s.next_offset,
                fin,
                body,
                arrived: AtomicBool::new(false),
                queued: AtomicBool::new(false),
            });
            s.fin_sent |= fin;
            s.next_offset += len as u64;
            s.in_flight += 1;
            s.deficit -= len.max(64) as i64;
            self.packets_share = (self.packets_share + len as i64).min(QUANTUM);
            if s.unsent.len() <= UNSENT_MAX / 2 {
                self.wakers.extend(s.writer.take());
            }
            if fresh && len <= SMALL {
                self.send_twice(at, &piece);
            }
            self.links[at].put_piece(piece, now, out);
            return true;
        }
    }

    /// A link that has to repeat lost packets holds up everything behind them.
    /// Where that is common, a small message someone is waiting for goes on
    /// two links, and the first to arrive counts.
    fn send_twice(&mut self, at: usize, piece: &Arc<Piece>) {
        let link = &self.links[at];
        if !link.pace.unsteady()
            || self.twice_bytes > self.carried.0 / 16 + 64 * 1024
            || self.twice.len() > 64
        {
            return;
        }
        let Some(other) = self
            .links
            .iter()
            .filter(|l| l.id != link.id && l.usable() && l.within_limit())
            .min_by_key(|l| l.pace.arrives_in(l.in_flight))
        else {
            return;
        };
        self.twice.push_back((piece.clone(), link.id));
        other.notify.notify_one();
    }

    /// Puts the copies that are due on this link.
    fn take_twice(&mut self, at: usize, now: Instant, out: &mut BytesMut) {
        let mine = self.links[at].id;
        let mut left = self.twice.len();
        while left > 0
            && let Some((piece, on)) = self.twice.pop_front()
        {
            left -= 1;
            if piece.arrived.load(Relaxed) {
                continue;
            }
            if on == mine {
                self.twice.push_back((piece, on));
                continue;
            }
            let size = piece.body.len() as u64;
            self.twice_bytes += size;
            self.resent += size;
            self.links[at].put_piece(piece, now, out);
        }
    }

    // ---- what came in ----

    pub fn on_frame(
        &mut self,
        id: LinkId,
        frame: Frame,
        size: usize,
        now: Instant,
    ) -> Result<(), Violation> {
        if self.over.is_some() {
            return Ok(());
        }
        let role = self.role;
        let Some(link) = self.link(id) else {
            return Ok(());
        };
        link.received_total += size as u64;
        self.carried.1 += size as u64;
        let Some(link) = self.links.iter_mut().find(|l| l.id == id) else {
            return Ok(());
        };
        link.last_heard = now;
        if frame.wants_ack() {
            link.owed += size as u64;
            if link.owed >= ACK_EVERY || matches!(frame, Frame::Ping | Frame::Retire) {
                link.ack_due = Some(now);
                link.notify.notify_one();
            } else if link.ack_due.is_none() {
                link.ack_due = Some(now + ACK_WITHIN);
                link.notify.notify_one();
            }
        }
        match frame {
            Frame::Data {
                stream,
                offset,
                fin,
                body,
            } => {
                if role == Role::Client && !link.check_when_quiet {
                    link.check_when_quiet = true;
                    self.tick_notify.notify_one();
                }
                self.on_data(stream, offset, fin, body)?
            }
            Frame::Window { stream, max } => {
                if let Some(s) = self.stream_for(stream)?
                    && max > s.peer_max
                {
                    s.peer_max = max;
                    self.give_turn(stream);
                    self.notify_for_data();
                }
            }
            Frame::Stop { stream } => {
                if let Some(s) = self.stream_for(stream)? {
                    s.stopped = true;
                    let dropped = std::mem::take(&mut s.unsent).len() as u64;
                    let writer = s.writer.take();
                    let again: u64 = s.again.drain(..).map(|p| p.body.len() as u64).sum();
                    self.unsent_bytes -= dropped;
                    self.resend_bytes -= again;
                    self.wakers.extend(writer);
                    self.forget_if_done(stream);
                }
            }
            Frame::Ack { upto, delay_us } => self.on_ack(id, upto, delay_us, now)?,
            Frame::Ping => {}
            Frame::Datagram { stream, body } => {
                if let Some(s) = self.stream_for(stream)?
                    && !s.dropped
                {
                    let before = s.held;
                    s.push_packet(body);
                    let after = s.held;
                    let waker = s.packet_reader.take();
                    self.wakers.extend(waker);
                    self.now_held(before, after)?;
                }
            }
            Frame::Limit { upto } => link.send_limit = Some(upto),
            Frame::Retire => {
                link.retire_heard = true;
                link.retiring.get_or_insert(now);
                link.notify.notify_one();
                self.notify_links();
                self.tick_notify.notify_one();
            }
            Frame::Goodbye => self.kill("the other end closed the session"),
            Frame::Unknown => {}
        }
        Ok(())
    }

    fn mine(&self, id: u32) -> bool {
        (id % 2 == 1) == (self.role == Role::Client)
    }

    /// The stream a frame is about. One of the peer's that isn't known yet
    /// starts here: its frames may come in any order. None if it's over.
    fn stream_for(&mut self, id: u32) -> Result<Option<&mut Stream>, Violation> {
        if !self.streams.contains_key(&id) {
            let mine = self.mine(id);
            let closed = if mine {
                &self.closed_mine
            } else {
                &self.closed_theirs
            };
            if closed.contains(id) {
                return Ok(None);
            }
            if mine {
                return Err(Violation("a frame for a stream that was never opened"));
            }
            if self.streams.len() >= MAX_STREAMS_KNOWN {
                // this one can't be had; the others go on
                self.closed_theirs.insert(id);
                self.stops.insert(id);
                self.notify_links();
                return Ok(None);
            }
            let mut s = Stream::new(START_WINDOW);
            s.unannounced = true;
            self.streams.insert(id, s);
        }
        Ok(self.streams.get_mut(&id))
    }

    fn on_data(
        &mut self,
        id: u32,
        offset: u64,
        fin: bool,
        mut body: Bytes,
    ) -> Result<(), Violation> {
        let Some(s) = self.stream_for(id)? else {
            return Ok(());
        };
        let end = offset
            .checked_add(body.len() as u64)
            .ok_or(Violation("a stream too long"))?;
        if end > s.my_max {
            return Err(Violation("more of a stream than was allowed"));
        }
        if fin {
            if s.ends_at.is_some_and(|e| e != end) || end < s.whole {
                return Err(Violation("a stream that ends twice"));
            }
            s.ends_at = Some(end);
        }
        if s.ends_at.is_some_and(|e| end > e) {
            return Err(Violation("bytes past the end of a stream"));
        }
        if s.dropped {
            // nobody will read it; only the end of it matters
            s.whole = s.whole.max(end);
            self.forget_if_done(id);
            return Ok(());
        }
        let before = (s.whole, s.receiving_done());
        let held = s.held;
        let mut wake = (None, None);
        if offset <= s.whole {
            if end > s.whole {
                let _ = body.split_to((s.whole - offset) as usize);
                s.whole = end;
                s.push_ready(body);
                while let Some(entry) = s.waiting.first_entry() {
                    let from = *entry.key();
                    if from > s.whole {
                        break;
                    }
                    let mut body = entry.remove();
                    s.held -= body.len() as u64 + ENTRY;
                    let end = from + body.len() as u64;
                    if end > s.whole {
                        let _ = body.split_to((s.whole - from) as usize);
                        s.whole = end;
                        s.push_ready(body);
                    }
                }
            }
        } else if s.waiting.get(&offset).map_or(0, |b| b.len()) < body.len() {
            s.held += body.len() as u64 + ENTRY;
            if let Some(shorter) = s.waiting.insert(offset, body) {
                s.held -= shorter.len() as u64 + ENTRY;
            }
        }
        if (s.whole, s.receiving_done()) != before || (fin && s.receiving_done()) {
            wake = (s.reader.take(), s.packet_reader.take());
        }
        let metadata = if s.unannounced && (s.whole, s.receiving_done()) != before {
            take_metadata(s)?
        } else {
            None
        };
        let now_held = s.held;
        if let Some(metadata) = metadata {
            s.unannounced = false;
            let first = match self.role {
                Role::Client => 2,
                Role::Server => 1,
            };
            if id == first {
                self.first_accepted = true;
                self.accepted.push_back((id, metadata));
                self.accepted.append(&mut self.early);
                self.accept_notify.notify_one();
            } else if self.first_accepted {
                self.accepted.push_back((id, metadata));
                self.accept_notify.notify_one();
            } else {
                // the first stream says what the session is about
                self.early.push_back((id, metadata));
            }
        }
        self.wakers.extend(wake.0);
        self.wakers.extend(wake.1);
        self.now_held(held, now_held)
    }

    /// A stream holds `after` bytes instead of `before`.
    fn now_held(&mut self, before: u64, after: u64) -> Result<(), Violation> {
        self.held = self.held + after - before;
        if after > before && self.held > self.cfg.max_held {
            return Err(Violation("too much that nobody has read"));
        }
        Ok(())
    }

    fn on_ack(
        &mut self,
        id: LinkId,
        upto: u64,
        delay_us: u32,
        now: Instant,
    ) -> Result<(), Violation> {
        let Some(at) = self.links.iter().position(|l| l.id == id) else {
            return Ok(());
        };
        let link = &mut self.links[at];
        if upto > link.sent_total {
            return Err(Violation("an ack for more than was sent"));
        }
        link.confirmed = link.confirmed.max(upto);
        let mut newest: Option<Sent> = None;
        let mut streams = vec![];
        while link.sent.front().is_some_and(|s| s.end <= upto)
            && let Some(sent) = link.sent.pop_front()
        {
            link.in_flight -= sent.size;
            link.delivered += sent.size;
            if let Cargo::Piece(piece) = &sent.cargo
                && !piece.arrived.swap(true, Relaxed)
                && let Some(s) = self.streams.get_mut(&piece.stream)
            {
                s.in_flight -= 1;
                if s.fin_sent && s.in_flight == 0 {
                    streams.push(piece.stream);
                }
            }
            newest = Some(sent);
        }
        let Some(newest) = newest else {
            return Ok(());
        };
        link.last_progress = now;
        link.delivered_at = now;
        link.first_sent_at = newest.at;
        let rtt = now
            .saturating_duration_since(newest.at)
            .saturating_sub(Duration::from_micros(delay_us as u64))
            .max(Duration::from_micros(50));
        let over = now
            .saturating_duration_since(newest.delivered_at)
            .max(newest.at.saturating_duration_since(newest.first_sent_at));
        let moved = link.delivered - newest.delivered;
        // over less than a round trip, it says more about timing than speed
        let rate = (over >= rtt / 2 && over > Duration::from_micros(200))
            .then(|| moved as f64 / over.as_secs_f64());
        let (delivered, sent) = (link.delivered, link.delivered + link.in_flight);
        link.pace
            .on_ack(now, rtt, rate, newest.limited, delivered, sent);
        if link.suspect_since.take().is_some() {
            let info = link.info(now);
            self.emit(Event::LinkRecovered(info));
        }
        self.links[at].notify.notify_one();
        for stream in streams {
            self.forget_if_done(stream);
        }
        Ok(())
    }

    // ---- time ----

    /// Looks after the links. Returns when to call it again.
    pub fn tick(&mut self, now: Instant) -> Option<Instant> {
        if self.over.is_some() {
            return None;
        }
        if let Some(since) = self.linkless_since {
            let until = since + self.cfg.linger;
            if now >= until {
                self.kill("no way through for too long");
                return None;
            }
            return Some(until);
        }
        let mut next = now + Duration::from_secs(3600);
        let mut events = vec![];
        let mut late = false;
        let several = self.links.len() > 1;
        let progress_elsewhere: Vec<(LinkId, Instant)> = self
            .links
            .iter()
            .filter(|l| l.suspect_since.is_none())
            .map(|l| (l.id, l.last_progress))
            .collect();
        for link in &mut self.links {
            if link.close.is_some() {
                continue;
            }
            if let Some(since) = link.retiring {
                if now >= since + RETIRE_WITHIN {
                    link.close(Ending::Retired);
                    continue;
                }
                next = next.min(since + RETIRE_WITHIN);
            }
            if let Some(oldest) = link.sent.front() {
                let since = link.last_progress.max(oldest.at);
                let stuck_at = since + link.pace.stall_after();
                match link.suspect_since {
                    None if now >= stuck_at => {
                        link.suspect_since = Some(now);
                        events.push(Event::LinkSuspect(link.info(now)));
                        next = next.min(now + Duration::from_millis(250));
                    }
                    None => {
                        next = next.min(stuck_at.max(now + Duration::from_millis(5)));
                        let late_at = oldest.expected + link.ack_time() + link.lateness();
                        if !oldest.copied && several && matches!(oldest.cargo, Cargo::Piece(_)) {
                            late |= now >= late_at;
                            next = next.min(late_at.max(now + Duration::from_millis(20)));
                        }
                    }
                    Some(suspect) => {
                        let better = progress_elsewhere.iter().any(|(_, at)| *at > suspect);
                        let patience = if better {
                            Duration::from_secs(4)
                        } else {
                            Duration::from_secs(20)
                        };
                        if now >= suspect + patience {
                            link.close(Ending::Stalled);
                        }
                        next = next.min(now + Duration::from_millis(250));
                    }
                }
                continue;
            }
            let quiet_since = link.last_heard;
            if self.role == Role::Client {
                if link.check_when_quiet {
                    let check = quiet_since
                        + (link.pace.srtt().unwrap_or_default() * 2)
                            .clamp(Duration::from_millis(300), Duration::from_secs(2));
                    if now >= check {
                        link.check_when_quiet = false;
                        link.want_ping = true;
                        link.notify.notify_one();
                    }
                    next = next.min(check.max(now + Duration::from_millis(20)));
                } else {
                    let check = quiet_since + self.cfg.keepalive;
                    if now >= check && !link.want_ping {
                        link.want_ping = true;
                        link.notify.notify_one();
                    }
                    next = next.min(check.max(now + Duration::from_secs(1)));
                }
            } else {
                // the client would have checked on it by now
                let give_up = quiet_since + self.cfg.keepalive * 5;
                if now >= give_up {
                    link.close(Ending::Stalled);
                }
                next = next.min(give_up.max(now + Duration::from_secs(1)));
            }
        }
        if !events.is_empty() || late {
            // others may have been leaving data for a link that is now stuck
            self.notify_links();
        }
        for event in events {
            self.emit(event);
        }
        self.rescue(now);
        Some(next)
    }

    // ---- streams ----

    pub fn open(&mut self, metadata: &[u8]) -> std::io::Result<u32> {
        if let Some(why) = &self.over {
            return Err(std::io::Error::new(ErrorKind::BrokenPipe, why.clone()));
        }
        if metadata.len() > MAX_METADATA || self.streams.len() >= MAX_STREAMS {
            return Err(ErrorKind::InvalidInput.into());
        }
        let id = self.next_stream;
        self.next_stream = id
            .checked_add(2)
            .ok_or_else(|| std::io::Error::other("out of stream ids"))?;
        let mut s = Stream::new(START_WINDOW);
        s.unsent
            .extend_from_slice(&(metadata.len() as u16).to_le_bytes());
        s.unsent.extend_from_slice(metadata);
        self.unsent_bytes += s.unsent.len() as u64;
        self.streams.insert(id, s);
        self.give_turn(id);
        self.notify_for_data();
        Ok(id)
    }

    fn give_turn(&mut self, id: u32) {
        if let Some(s) = self.streams.get_mut(&id)
            && s.turn == Turn::None
            && s.has_turn_to_take()
        {
            s.turn = Turn::Fresh;
            s.deficit = QUANTUM;
            self.fresh.push_back(id);
        }
    }

    fn ended(&self) -> std::io::Error {
        std::io::Error::new(
            ErrorKind::ConnectionReset,
            self.over.clone().unwrap_or_default(),
        )
    }

    pub fn poll_read(
        &mut self,
        id: u32,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
        now: Instant,
    ) -> Poll<std::io::Result<()>> {
        let rtt = self
            .links
            .iter()
            .filter_map(|l| l.pace.srtt())
            .max()
            .unwrap_or(Duration::from_millis(100));
        let Some(s) = self.streams.get_mut(&id) else {
            return Poll::Ready(Ok(()));
        };
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let mut taken = 0;
        let held = s.held;
        while buf.remaining() > 0
            && let Some(bytes) = s.take_ready(buf.remaining())
        {
            buf.put_slice(&bytes);
            taken += bytes.len();
        }
        self.held -= held - s.held;
        if taken == 0 {
            if s.receiving_done() {
                return Poll::Ready(Ok(()));
            }
            if self.over.is_some() {
                return Poll::Ready(Err(self.ended()));
            }
            s.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        s.read += taken as u64;
        if s.ends_at.is_none() && s.my_max - s.read <= s.window / 2 {
            // used up half a window in under two round trips: it's the
            // window that is holding the stream back
            let quick = s
                .window_told_at
                .is_some_and(|at| now.saturating_duration_since(at) < rtt * 2);
            let more = s.window;
            if quick && more < self.cfg.max_window && self.make_window(more, now) {
                self.granted += more;
                if let Some(s) = self.streams.get_mut(&id) {
                    s.window += more;
                }
            }
            let Some(s) = self.streams.get_mut(&id) else {
                return Poll::Ready(Ok(()));
            };
            s.window_told_at = Some(now);
            s.my_max = s.read + s.window;
            if !s.window_queued {
                s.window_queued = true;
                self.windows.push_back(id);
                self.notify_links();
            }
        }
        Poll::Ready(Ok(()))
    }

    /// Whether a window may grow by `more`: takes back what streams that have
    /// gone quiet had grown to, if need be.
    fn make_window(&mut self, more: u64, now: Instant) -> bool {
        if self.granted + more > self.cfg.window_budget {
            for s in self
                .streams
                .values_mut()
                .filter(|s| s.window > START_WINDOW)
            {
                let quiet = s
                    .window_told_at
                    .is_none_or(|at| now.saturating_duration_since(at) > WINDOW_IDLE);
                if quiet {
                    self.granted -= s.window - START_WINDOW;
                    s.window = START_WINDOW;
                }
            }
        }
        self.granted + more <= self.cfg.window_budget
    }

    pub fn poll_write(
        &mut self,
        id: u32,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.over.is_some() {
            return Poll::Ready(Err(self.ended()));
        }
        let Some(s) = self.streams.get_mut(&id) else {
            return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
        };
        if s.stopped || s.fin_wanted {
            return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let most = if self.unsent_bytes > UNSENT_PLENTY {
            UNSENT_MAX / 16
        } else {
            UNSENT_MAX
        };
        let room = most.saturating_sub(s.unsent.len());
        if room == 0 {
            s.writer = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = room.min(data.len());
        s.unsent.extend_from_slice(&data[..n]);
        self.unsent_bytes += n as u64;
        self.give_turn(id);
        self.notify_for_data();
        Poll::Ready(Ok(n))
    }

    pub fn finish(&mut self, id: u32) {
        if let Some(s) = self.streams.get_mut(&id)
            && !s.fin_wanted
        {
            s.fin_wanted = true;
            self.give_turn(id);
            self.notify_for_data();
        }
    }

    pub fn send_packet(&mut self, id: u32, body: Bytes, now: Instant) -> std::io::Result<()> {
        if self.over.is_some() {
            return Err(self.ended());
        }
        if self
            .streams
            .get(&id)
            .is_none_or(|s| s.stopped || s.fin_wanted)
        {
            return Err(ErrorKind::BrokenPipe.into());
        }
        if self.packets.len() >= PACKETS_KEPT * 4 {
            self.packets.pop_front();
        }
        self.packets.push_back((now, id, body));
        self.notify_for_data();
        Ok(())
    }

    /// None: the stream is over, no more packets will come.
    pub fn poll_packet(&mut self, id: u32, cx: &mut Context<'_>) -> Poll<Option<Bytes>> {
        let Some(s) = self.streams.get_mut(&id) else {
            return Poll::Ready(None);
        };
        let held = s.held;
        if let Some(packet) = s.take_packet() {
            self.held -= held - s.held;
            return Poll::Ready(Some(packet));
        }
        if s.receiving_done() || self.over.is_some() {
            return Poll::Ready(None);
        }
        s.packet_reader = Some(cx.waker().clone());
        Poll::Pending
    }

    /// The application let go of the stream.
    pub fn drop_stream(&mut self, id: u32) {
        self.finish(id);
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        s.dropped = true;
        s.ready.clear();
        s.waiting.clear();
        s.packets.clear();
        self.held -= std::mem::take(&mut s.held);
        if !s.receiving_done() {
            // counts as received: whatever still comes is thrown away
            s.ends_at = None;
            self.stops.insert(id);
            self.notify_links();
        }
        self.forget_if_done(id);
    }

    fn forget_if_done(&mut self, id: u32) {
        let done = self
            .streams
            .get(&id)
            .is_some_and(|s| s.dropped && s.sending_done());
        if done && let Some(s) = self.streams.remove(&id) {
            self.granted -= s.window - START_WINDOW;
            self.held -= s.held;
            self.unsent_bytes -= s.unsent.len() as u64;
            self.resend_bytes -= s.again.iter().map(|p| p.body.len() as u64).sum::<u64>();
            if self.mine(id) {
                self.closed_mine.insert(id);
            } else {
                self.closed_theirs.insert(id);
            }
        }
    }
}

fn encode(link: &mut Link, now: Instant, frame: Frame, cargo: Cargo, out: &mut BytesMut) {
    let before = out.len();
    frame.encode(out);
    link.record(now, (out.len() - before) as u64, cargo);
}

/// A stream starts with what it's for: `[u16 length][metadata]`.
fn take_metadata(s: &mut Stream) -> Result<Option<Bytes>, Violation> {
    // (nothing has been read before this)
    let have = s.whole as usize;
    if have < 2 {
        return if s.receiving_done() {
            Err(Violation("a stream without metadata"))
        } else {
            Ok(None)
        };
    }
    let mut head = s.ready.iter().flat_map(|b| b.iter().copied());
    let len = u16::from_le_bytes([head.next().unwrap_or(0), head.next().unwrap_or(0)]) as usize;
    if len > MAX_METADATA {
        return Err(Violation("too much metadata"));
    }
    if have < len + 2 {
        return if s.receiving_done() {
            Err(Violation("a stream cut off in its metadata"))
        } else {
            Ok(None)
        };
    }
    let mut left = len + 2;
    let mut whole = BytesMut::with_capacity(left);
    while left > 0
        && let Some(bytes) = s.take_ready(left)
    {
        whole.extend_from_slice(&bytes);
        left -= bytes.len();
    }
    s.read += (len + 2) as u64;
    Ok(Some(whole.freeze().slice(2..)))
}
