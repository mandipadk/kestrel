//! Whole sessions over simulated networks, in simulated time: links with a
//! speed, a delay and a send buffer, that can be cut, frozen or added while
//! data is moving. The same seed always gives the same run.

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use kestrel_braid::{
    Config, Ending, Event, LinkId, LinkOptions, Role,
    core::{Core, Next},
    frame::Frame,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::{io::ReadBuf, sync::Notify};

const STEP: Duration = Duration::from_micros(500);

/// One direction of a link.
struct Wire {
    rate: f64,
    delay: Duration,
    /// What the sending kernel holds.
    buffer: usize,
    queued: VecDeque<u8>,
    credit: f64,
    flying: VecDeque<(Instant, Vec<u8>)>,
    frozen: bool,
    /// Goes silent for good once this many bytes have gone through.
    curtain: Option<usize>,
    carried: usize,
}

impl Wire {
    fn new(rate: f64, delay: Duration) -> Self {
        Self {
            rate,
            delay,
            buffer: 128 * 1024,
            queued: VecDeque::new(),
            credit: 0.0,
            flying: VecDeque::new(),
            frozen: false,
            curtain: None,
            carried: 0,
        }
    }

    fn fallen(&self) -> bool {
        self.curtain.is_some_and(|c| self.carried >= c)
    }

    fn step(&mut self, now: Instant) -> Vec<Vec<u8>> {
        if self.frozen {
            return vec![];
        }
        if self.fallen() {
            // nothing more gets in; what has passed arrives
            self.queued.clear();
        }
        self.credit = (self.credit + self.rate * STEP.as_secs_f64()).min(self.rate * 0.01 + 3000.0);
        let left = self.curtain.map_or(usize::MAX, |c| c - self.carried.min(c));
        let n = (self.credit as usize).min(self.queued.len()).min(left);
        if n > 0 {
            self.credit -= n as f64;
            self.carried += n;
            self.flying
                .push_back((now + self.delay, self.queued.drain(..n).collect()));
        }
        let mut out = vec![];
        while self.flying.front().is_some_and(|(at, _)| *at <= now) {
            out.push(self.flying.pop_front().unwrap().1);
        }
        out
    }
}

struct End {
    core: Core,
    events: async_channel::Receiver<Event>,
    tick: Option<Instant>,
    tick_notify: Arc<Notify>,
}

struct SimLink {
    ids: [LinkId; 2],
    notify: [Arc<Notify>; 2],
    /// wires[0] carries what end 0 (the client) sends.
    wires: [Wire; 2],
    pending: [BytesMut; 2],
    wait: [Option<Option<Instant>>; 2],
    parsing: [BytesMut; 2],
}

struct Sim {
    now: Instant,
    ends: [End; 2],
    links: Vec<SimLink>,
}

fn poll_notify(notify: &Notify) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    pin!(notify.notified()).poll(&mut cx).is_ready()
}

impl Sim {
    fn new() -> Self {
        let now = Instant::now();
        let end = |role| {
            let (send, events) = async_channel::unbounded();
            let core = Core::new(role, Config::default(), send, now);
            let tick_notify = core.tick_notify.clone();
            End {
                core,
                events,
                tick: Some(now),
                tick_notify,
            }
        };
        Self {
            now,
            ends: [end(Role::Client), end(Role::Server)],
            links: vec![],
        }
    }

    fn add(&mut self, mbit: f64, delay_ms: u64) -> usize {
        let rate = mbit * 1e6 / 8.0;
        let delay = Duration::from_millis(delay_ms);
        let (a, na) = self.ends[0].core.attach(LinkOptions::default(), self.now);
        let (b, nb) = self.ends[1].core.attach(LinkOptions::default(), self.now);
        self.links.push(SimLink {
            ids: [a, b],
            notify: [na, nb],
            wires: [Wire::new(rate, delay), Wire::new(rate, delay)],
            pending: [BytesMut::new(), BytesMut::new()],
            wait: [None, None],
            parsing: [BytesMut::new(), BytesMut::new()],
        });
        self.links.len() - 1
    }

    /// The connection breaks, and both ends see it.
    fn cut(&mut self, at: usize) {
        let link = self.links.remove(at);
        for side in 0..2 {
            self.ends[side]
                .core
                .detach(link.ids[side], Ending::Broken, self.now);
        }
    }

    fn step(&mut self) {
        self.now += STEP;
        let now = self.now;
        for end in &mut self.ends {
            if poll_notify(&end.tick_notify) || end.tick.is_some_and(|t| now >= t) {
                end.tick = end.core.tick(now);
            }
            end.core.take_wakers();
        }
        let mut closed = vec![];
        for (at, link) in self.links.iter_mut().enumerate() {
            for side in 0..2 {
                // deliver
                for chunk in link.wires[side].step(now) {
                    let to = 1 - side;
                    link.parsing[to].extend_from_slice(&chunk);
                    while let Some((frame, size)) = Frame::decode(&mut link.parsing[to]).unwrap() {
                        self.ends[to]
                            .core
                            .on_frame(link.ids[to], frame, size, now)
                            .unwrap();
                    }
                }
                // write
                loop {
                    let wire = &mut link.wires[side];
                    if !link.pending[side].is_empty() {
                        let n = link.pending[side]
                            .len()
                            .min(wire.buffer.saturating_sub(wire.queued.len()));
                        wire.queued.extend(link.pending[side].split_to(n));
                        if !link.pending[side].is_empty() {
                            break;
                        }
                    }
                    if let Some(deadline) = link.wait[side]
                        && !poll_notify(&link.notify[side])
                        && deadline.is_none_or(|d| now < d)
                    {
                        break;
                    }
                    link.wait[side] = None;
                    match self.ends[side]
                        .core
                        .next(link.ids[side], now, &mut link.pending[side])
                    {
                        Next::Write => {}
                        Next::Wait(deadline) => {
                            link.wait[side] = Some(deadline);
                            break;
                        }
                        Next::Close => {
                            closed.push(at);
                            break;
                        }
                    }
                }
            }
        }
        closed.dedup();
        for at in closed.into_iter().rev() {
            self.cut(at);
        }
    }

    fn run_for(&mut self, time: Duration) {
        let until = self.now + time;
        while self.now < until {
            self.step();
        }
    }

    fn write(&mut self, side: usize, id: u32, data: &[u8]) -> usize {
        let mut cx = Context::from_waker(Waker::noop());
        match self.ends[side].core.poll_write(id, &mut cx, data) {
            Poll::Ready(Ok(n)) => n,
            Poll::Ready(Err(e)) => panic!("write failed: {e}"),
            Poll::Pending => 0,
        }
    }

    /// None: nothing now. Some(empty): the end.
    fn read(&mut self, side: usize, id: u32, most: usize) -> Option<Vec<u8>> {
        let mut cx = Context::from_waker(Waker::noop());
        let mut space = vec![0; most];
        let mut buf = ReadBuf::new(&mut space);
        match self.ends[side]
            .core
            .poll_read(id, &mut cx, &mut buf, self.now)
        {
            Poll::Ready(Ok(())) => Some(buf.filled().to_vec()),
            Poll::Ready(Err(e)) => panic!("read failed: {e}"),
            Poll::Pending => None,
        }
    }

    fn accept(&mut self, side: usize) -> Option<(u32, Bytes)> {
        self.ends[side].core.accepted.pop_front()
    }
}

/// What byte `at` of stream `id` going from `side` should be.
fn pattern(id: u32, side: usize, at: u64) -> u8 {
    let x = (at ^ ((id as u64) << 32) ^ ((side as u64) << 60)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (x >> 56) as u8
}

struct Flow {
    left: u64,
    sent: u64,
    got: u64,
    ended: bool,
    finished: bool,
}

/// Downloads `size` bytes from the server; returns how long it took.
fn download(sim: &mut Sim, size: u64, limit: Duration) -> Duration {
    let id = sim.ends[0].core.open(b"dl").unwrap();
    let start = sim.now;
    let mut opened = false;
    let mut sent = 0u64;
    let mut got = 0u64;
    let block = vec![7u8; 16 * 1024];
    while got < size {
        sim.step();
        if !opened && sim.accept(1).is_some() {
            opened = true;
        }
        while opened && sent < size {
            let n = sim.write(1, id, &block[..block.len().min((size - sent) as usize)]);
            sent += n as u64;
            if n == 0 {
                break;
            }
        }
        while let Some(data) = sim.read(0, id, 65536) {
            got += data.len() as u64;
        }
        assert!(
            sim.now - start < limit,
            "only {got} of {size} after {limit:?}"
        );
    }
    let took = sim.now - start;
    sim.ends[1].core.drop_stream(id);
    sim.ends[0].core.drop_stream(id);
    took
}

fn mbit(size: u64, took: Duration) -> f64 {
    size as f64 * 8.0 / 1e6 / took.as_secs_f64()
}

#[test]
fn one_link_is_filled() {
    for (rate, delay) in [(100.0, 10), (100.0, 100), (20.0, 25), (2.0, 50), (500.0, 5)] {
        let mut sim = Sim::new();
        sim.add(rate, delay);
        let size = (rate * 1e6 / 8.0 * 6.0) as u64;
        let took = download(&mut sim, size, Duration::from_secs(60));
        let speed = mbit(size, took);
        println!("{rate} Mbit/s, {delay} ms: {speed:.1}");
        assert!(speed > rate * 0.75, "{speed} of {rate} at {delay} ms");
        assert_eq!(
            sim.ends[1].core.resent, 0,
            "nothing was lost, yet sent again"
        );
    }
}

#[test]
fn links_add_up() {
    let mut sim = Sim::new();
    for _ in 0..4 {
        sim.add(20.0, 40);
    }
    let size = 60_000_000;
    let took = download(&mut sim, size, Duration::from_secs(60));
    let speed = mbit(size, took);
    println!("4 x 20 Mbit/s: {speed:.1}");
    assert!(speed > 60.0, "{speed}");
}

#[test]
fn a_link_that_has_only_been_pinged_is_used_at_once() {
    let mut sim = Sim::new();
    sim.add(2.0, 60);
    download(&mut sim, 300_000, Duration::from_secs(20));
    sim.add(2.0, 60);
    sim.run_for(Duration::from_secs(1));
    // small enough that nothing piles up behind the first link
    let size = 200_000;
    let speed = mbit(size, download(&mut sim, size, Duration::from_secs(20)));
    println!("two links of 2 Mbit/s, one of them new: {speed:.1} Mbit/s");
    assert!(speed > 2.2, "{speed}");
}

#[test]
fn a_slow_link_does_not_hold_back_a_fast_one() {
    let size = 40_000_000;
    let mut alone = Sim::new();
    alone.add(80.0, 20);
    let best = mbit(size, download(&mut alone, size, Duration::from_secs(60)));
    let mut both = Sim::new();
    both.add(80.0, 20);
    both.add(3.0, 250);
    let speed = mbit(size, download(&mut both, size, Duration::from_secs(60)));
    println!("fast alone {best:.1}, with a slow one {speed:.1}");
    assert!(speed > best * 0.93, "{speed} against {best}");
}

/// The time a small message takes there and back while a download fills the
/// session.
fn echo_under_load(sim: &mut Sim) -> Vec<Duration> {
    let bulk = sim.ends[0].core.open(b"bulk").unwrap();
    let echo = sim.ends[0].core.open(b"echo").unwrap();
    let block = vec![1u8; 16 * 1024];
    let mut up = 0;
    let mut times = vec![];
    let mut asked: Option<Instant> = None;
    let mut ask_at = sim.now + Duration::from_secs(2);
    let end = sim.now + Duration::from_secs(12);
    while sim.now < end {
        sim.step();
        while sim.accept(1).is_some() {
            up += 1;
        }
        if up == 2 {
            while sim.write(1, bulk, &block) > 0 {}
            if let Some(ask) = sim.read(1, echo, 100)
                && !ask.is_empty()
            {
                sim.write(1, echo, &ask);
            }
        }
        while sim.read(0, bulk, 65536).is_some() {}
        if asked.is_none() && sim.now >= ask_at {
            sim.write(0, echo, b"?");
            asked = Some(sim.now);
        }
        if let Some(at) = asked
            && sim.read(0, echo, 100).is_some()
        {
            times.push(sim.now - at);
            asked = None;
            ask_at = sim.now + Duration::from_millis(97);
        }
    }
    times.sort();
    times
}

#[test]
fn a_download_does_not_hold_up_a_small_message() {
    let mut sim = Sim::new();
    sim.add(20.0, 25);
    let times = echo_under_load(&mut sim);
    let (median, worst) = (times[times.len() / 2], times[times.len() * 99 / 100]);
    println!(
        "echo during a download: median {median:?}, p99 {worst:?} ({})",
        times.len()
    );
    // 50 ms there and back; twice the round trip is on its way at any time
    assert!(median < Duration::from_millis(130), "{median:?}");
    assert!(worst < Duration::from_millis(200), "{worst:?}");
}

#[test]
fn a_frozen_link_costs_a_pause_not_the_stream() {
    let mut sim = Sim::new();
    sim.add(50.0, 25);
    sim.add(50.0, 25);
    let id = sim.ends[0].core.open(b"").unwrap();
    sim.run_for(Duration::from_millis(200));
    sim.accept(1).unwrap();
    let block = vec![1u8; 16 * 1024];
    let start = sim.now;
    let mut last = sim.now;
    let mut worst = Duration::ZERO;
    let mut frozen = false;
    while sim.now - start < Duration::from_secs(8) {
        sim.step();
        if !frozen && sim.now - start > Duration::from_secs(3) {
            // not closed, not refused: just silence, both ways
            sim.links[0].wires[0].frozen = true;
            sim.links[0].wires[1].frozen = true;
            frozen = true;
        }
        while sim.write(1, id, &block) > 0 {}
        while sim.read(0, id, 65536).is_some() {
            worst = worst.max(sim.now - last);
            last = sim.now;
        }
    }
    println!("longest pause when one of two links froze: {worst:?}");
    assert!(
        sim.now - last < Duration::from_millis(100),
        "it never went on"
    );
    assert!(worst < Duration::from_millis(600), "{worst:?}");
}

#[test]
fn a_client_notices_a_download_that_froze() {
    // the client itself has nothing in flight: only the silence tells it
    let mut sim = Sim::new();
    let link = sim.add(50.0, 25);
    sim.links[link].wires[1].curtain = Some(300_000);
    let id = sim.ends[0].core.open(b"").unwrap();
    let start = sim.now;
    let block = vec![1u8; 16 * 1024];
    let mut noticed = None;
    let mut last = sim.now;
    while noticed.is_none() && sim.now - start < Duration::from_secs(10) {
        sim.step();
        if sim.accept(1).is_some() || sim.now - start > Duration::from_millis(100) {
            while sim.write(1, id, &block) > 0 {}
        }
        while sim.read(0, id, 65536).is_some() {
            last = sim.now;
        }
        while let Ok(event) = sim.ends[0].events.try_recv() {
            if matches!(event, Event::LinkSuspect(_)) {
                noticed = Some(sim.now - last);
            }
        }
    }
    let noticed = noticed.expect("never noticed");
    println!("noticed after {noticed:?} of silence");
    assert!(noticed < Duration::from_millis(1200), "{noticed:?}");
}

#[test]
fn idle_sessions_are_silent() {
    let mut sim = Sim::new();
    sim.add(50.0, 25);
    download(&mut sim, 1_000_000, Duration::from_secs(5));
    sim.run_for(Duration::from_secs(5));
    let before: usize = sim.links[0].wires.iter().map(|w| w.carried).sum();
    sim.run_for(Duration::from_secs(50));
    let after: usize = sim.links[0].wires.iter().map(|w| w.carried).sum();
    assert_eq!(before, after, "an idle session kept talking");
    sim.run_for(Duration::from_secs(20));
    let kept: usize = sim.links[0].wires.iter().map(|w| w.carried).sum();
    assert!(
        kept > after && kept - after < 100,
        "no keepalive, or too much of it"
    );
}

#[test]
fn a_limit_is_kept_and_the_stream_goes_on() {
    let mut sim = Sim::new();
    let id = sim.ends[0].core.open(b"").unwrap();
    let block = vec![1u8; 16 * 1024];
    let mut got = 0usize;
    let mut worst_link = 0usize;
    let limit = 200_000usize;
    let start = sim.now;
    while got < 5_000_000 {
        assert!(sim.now - start < Duration::from_secs(30), "stuck at {got}");
        let fresh = sim
            .links
            .iter()
            .filter(|l| l.wires[1].carried < limit / 2)
            .count();
        if fresh < 2 {
            let at = sim.add(50.0, 25);
            let link = sim.links[at].ids[0];
            sim.ends[0].core.limit(link, None, Some(limit as u64));
            // the network kills whatever goes over
            sim.links[at].wires[1].curtain = Some(limit + 40_000);
        }
        sim.step();
        sim.accept(1);
        if sim.now - start > Duration::from_millis(100) {
            while sim.write(1, id, &block) > 0 {}
        }
        while let Some(d) = sim.read(0, id, 65536) {
            got += d.len();
        }
        for l in &sim.links {
            worst_link = worst_link.max(l.wires[1].carried);
        }
    }
    println!("5 MB through links limited to {limit}: at most {worst_link} on one");
    assert!(worst_link <= limit + 20_000, "{worst_link}");
}

/// A download on a fast link, whose pieces are big; then a network where every
/// connection freezes after 15 KB. What was on its way has to get through too.
#[test]
fn from_a_fast_network_to_one_with_a_curtain() {
    let mut sim = Sim::new();
    sim.add(200.0, 15);
    let id = sim.ends[0].core.open(b"dl").unwrap();
    let block = vec![7u8; 16 * 1024];
    let (mut got, mut moved_at, mut moved_with) = (0usize, None, 0);
    let start = sim.now;
    loop {
        sim.step();
        sim.accept(1);
        if sim.now - start > Duration::from_millis(100) {
            while sim.write(1, id, &block) > 0 {}
        }
        while let Some(d) = sim.read(0, id, 65536) {
            got += d.len();
        }
        if moved_at.is_none() && got > 6_000_000 {
            for wire in &mut sim.links[0].wires {
                wire.frozen = true;
            }
            (moved_at, moved_with) = (Some(sim.now), got);
        }
        let Some(moved) = moved_at else { continue };
        if got > moved_with + 1_000_000 {
            break;
        }
        assert!(
            sim.now - moved < Duration::from_secs(20),
            "only {} KB since",
            (got - moved_with) / 1000
        );
        let fresh = sim
            .links
            .iter()
            .filter(|l| !l.wires[1].frozen && !l.wires[1].fallen())
            .count();
        if fresh < 8 {
            let at = sim.add(50.0, 25);
            sim.links[at].wires[1].curtain = Some(15_000);
        }
    }
}

/// The same leftovers of a big download, now on a slow link: they must not
/// keep everyone else waiting.
#[test]
fn what_is_sent_again_leaves_room_for_the_others() {
    let mut sim = Sim::new();
    sim.add(400.0, 40);
    let bulk = sim.ends[0].core.open(b"bulk").unwrap();
    let block = vec![7u8; 16 * 1024];
    let start = sim.now;
    let mut got = 0;
    while got < 30_000_000 {
        sim.step();
        sim.accept(1);
        if sim.now - start > Duration::from_millis(200) {
            while sim.write(1, bulk, &block) > 0 {}
        }
        while let Some(d) = sim.read(0, bulk, 65536) {
            got += d.len();
        }
    }
    for wire in &mut sim.links[0].wires {
        wire.frozen = true;
    }
    sim.add(2.0, 40);
    // it takes a moment to notice; then someone asks for something small
    sim.run_for(Duration::from_millis(1500));
    assert!(sim.ends[1].core.backlog() > 1_000_000, "nothing left over");
    let ask = sim.ends[0].core.open(b"ask").unwrap();
    let asked = sim.now;
    let mut answered = false;
    loop {
        sim.step();
        while sim.accept(1).is_some() {
            answered = true;
            sim.write(1, ask, b"answer");
        }
        if answered && sim.read(0, ask, 100).is_some() {
            break;
        }
        assert!(sim.now - asked < Duration::from_secs(3), "still waiting");
    }
    println!(
        "an answer past {} KB sent again: {:?}",
        sim.ends[1].core.backlog() / 1000,
        sim.now - asked
    );
}

#[test]
fn nothing_is_lost_whatever_happens_to_the_links() {
    // (more of them: KESTREL_SEEDS=1000)
    let seeds = std::env::var("KESTREL_SEEDS").map_or(60, |n| n.parse().unwrap());
    for seed in 0..seeds {
        chaos(seed);
    }
}

fn chaos(seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut sim = Sim::new();
    let mut flows: BTreeMap<(usize, u32), Flow> = BTreeMap::new();
    let flow = |left| Flow {
        left,
        sent: 0,
        got: 0,
        ended: false,
        finished: false,
    };
    let mut open_left = 25;
    let start = sim.now;
    let mut add_at = sim.now;
    loop {
        let calm = sim.now - start > Duration::from_secs(20);
        assert!(
            sim.now - start < Duration::from_secs(120),
            "seed {seed}: stuck with {} flows, {} links",
            flows.values().filter(|f| !f.finished).count(),
            sim.links.len()
        );
        if sim.links.is_empty() || (sim.links.len() < 4 && rng.random_bool(0.001)) {
            if sim.now >= add_at {
                sim.add(rng.random_range(2.0..100.0), rng.random_range(2..150));
                add_at = sim.now + Duration::from_millis(rng.random_range(10..200));
            }
        }
        if !calm && !sim.links.is_empty() {
            let at = rng.random_range(0..sim.links.len());
            match rng.random_range(0..4000) {
                0..4 => sim.cut(at),
                4 => sim.links[at].wires[rng.random_range(0..2)].frozen = true,
                5 => {
                    sim.links[at].wires[0].frozen = true;
                    sim.links[at].wires[1].frozen = true;
                }
                6 => {
                    let w = &mut sim.links[at].wires[rng.random_range(0..2)];
                    // (once: what has fallen doesn't come back)
                    let more = rng.random_range(0..50_000);
                    w.curtain.get_or_insert(w.carried + more);
                }
                7 => {
                    let link = sim.links[at].ids[0];
                    sim.ends[0].core.retire(link, sim.now);
                }
                8 => {
                    let link = sim.links[at].ids[0];
                    let now = sim.links[at].wires[1].carried as u64;
                    sim.ends[0].core.limit(link, None, Some(now + 30_000));
                }
                9 => {
                    // a brown-out: comes back
                    let w = &mut sim.links[at].wires[rng.random_range(0..2)];
                    w.rate = (w.rate / 20.0).max(20_000.0);
                }
                _ => {}
            }
        }
        // links frozen for good are only given up on by the session itself
        if open_left > 0 && rng.random_bool(0.002) {
            open_left -= 1;
            let side = rng.random_range(0..2);
            let id = sim.ends[side].core.open(&[side as u8; 5]).unwrap();
            for s in 0..2 {
                let size = match rng.random_range(0..3) {
                    0 => rng.random_range(0..200),
                    1 => rng.random_range(0..50_000),
                    _ => rng.random_range(0..1_500_000),
                };
                flows.insert((s, id), flow(size));
            }
        }
        sim.step();
        for side in 0..2 {
            while let Some((_, meta)) = sim.accept(side) {
                assert_eq!(&meta[..], &[1 - side as u8; 5]);
            }
        }
        for (&(side, id), f) in flows.iter_mut() {
            // the far end may not know the stream yet
            let known = |sim: &mut Sim, s: usize| {
                let mine = (id % 2 == 1) == (s == 0);
                mine || f.sent > 0 || sim.ends[s].core.knows(id)
            };
            if !f.ended && known(&mut sim, side) {
                let n = (f.left as usize).min(rng.random_range(1..20_000));
                let data: Vec<u8> = (0..n as u64)
                    .map(|i| pattern(id, side, f.sent + i))
                    .collect();
                let n = if n > 0 { sim.write(side, id, &data) } else { 0 };
                f.sent += n as u64;
                f.left -= n as u64;
                if f.left == 0 {
                    sim.ends[side].core.finish(id);
                    f.ended = true;
                }
            }
            let to = 1 - side;
            let to_knows = (id % 2 == 1) == (to == 0) || sim.ends[to].core.knows(id);
            if !f.finished && to_knows && rng.random_bool(0.3) {
                let most = rng.random_range(1..60_000);
                if let Some(data) = sim.read(to, id, most) {
                    if data.is_empty() {
                        assert!(f.ended && f.got == f.sent, "seed {seed}: ended early");
                        f.finished = true;
                    }
                    for b in data {
                        assert_eq!(b, pattern(id, side, f.got), "seed {seed}: stream {id}");
                        f.got += 1;
                    }
                }
            }
        }
        if open_left == 0 && flows.values().all(|f| f.finished) {
            break;
        }
    }
    let ids: Vec<u32> = flows.keys().map(|(_, id)| *id).collect();
    for id in ids {
        for side in 0..2 {
            sim.ends[side].core.drop_stream(id);
        }
    }
    // every trace of them goes once the last acks are in
    let give_up = sim.now + Duration::from_secs(60);
    while (0..2).any(|s| sim.ends[s].core.stream_count() > 0) {
        assert!(sim.now < give_up, "seed {seed}: streams left behind");
        if sim.links.is_empty() {
            sim.add(50.0, 10);
        }
        sim.step();
    }
    // (repeats of what has arrived since are thrown away by the next link)
    while (0..2).any(|s| sim.ends[s].core.backlog() > 0) {
        assert!(sim.now < give_up, "seed {seed}: bytes left behind");
        if sim.links.is_empty() {
            sim.add(50.0, 10);
        }
        sim.step();
    }
}
