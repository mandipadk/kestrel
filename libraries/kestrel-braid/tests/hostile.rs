//! A peer that has a valid key and means no good: whatever it sends, a
//! session holds a bounded amount of it, does a bounded amount of work, and
//! at worst ends.

use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use kestrel_braid::{
    Config, LinkOptions, Role,
    core::{Core, Next, Violation},
    frame::Frame,
};

const HELD: u64 = 4 << 20;

struct Exit {
    core: Core,
    link: u64,
    now: Instant,
    events: async_channel::Receiver<kestrel_braid::Event>,
}

impl Exit {
    fn new() -> Self {
        let now = Instant::now();
        let (send, events) = async_channel::unbounded();
        let cfg = Config {
            max_held: HELD,
            ..Default::default()
        };
        let mut core = Core::new(Role::Server, cfg, send, now);
        let (link, _) = core.attach(LinkOptions::default(), now);
        Self {
            core,
            link,
            now,
            events,
        }
    }

    fn send(&mut self, frame: Frame) -> Result<(), Violation> {
        self.core.on_frame(self.link, frame, 20, self.now)
    }

    fn data(&mut self, stream: u32, offset: u64, body: &[u8]) -> Result<(), Violation> {
        self.send(Frame::Data {
            stream,
            offset,
            fin: false,
            body: Bytes::copy_from_slice(body),
        })
    }
}

/// How many of these it takes before the session has had enough.
fn until_refused(most: usize, mut send: impl FnMut(usize) -> Result<(), Violation>) -> usize {
    (0..most).find(|i| send(*i).is_err()).unwrap_or(most)
}

#[test]
fn streams_that_never_begin_are_only_held_so_long() {
    let mut exit = Exit::new();
    let kb = [7; 1024];
    // everything but the first byte, so none is ever handed over
    let sent = until_refused(100_000, |i| {
        exit.data(1 + 2 * (i / 200) as u32, 1 + 1024 * (i % 200) as u64, &kb)
    });
    assert!((3000..4096).contains(&sent), "{sent} KB");
}

#[test]
fn tiny_pieces_out_of_order_count_for_what_they_cost() {
    let mut exit = Exit::new();
    let sent = until_refused(1_000_000, |i| {
        exit.data(
            1 + 2 * (i / 100_000) as u32,
            2 + 2 * (i % 100_000) as u64,
            b"x",
        )
    });
    assert!((20_000..40_000).contains(&sent), "{sent} pieces");
}

#[test]
fn empty_pieces_leave_nothing_behind() {
    let mut exit = Exit::new();
    exit.data(1, 0, &8192u16.to_le_bytes()).unwrap();
    for i in 0..8191u64 {
        exit.data(1, 2 + i, b"m").unwrap();
    }
    let began = Instant::now();
    for i in 0..200_000u64 {
        exit.data(1, 9000 + i % 200_000, b"").unwrap();
    }
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
}

#[test]
fn packets_nobody_reads_push_each_other_out() {
    let mut exit = Exit::new();
    let body = Bytes::from(vec![1; 60_000]);
    for _ in 0..10_000 {
        exit.send(Frame::Datagram {
            stream: 1,
            body: body.clone(),
        })
        .unwrap();
    }
    // but not across any number of streams
    let streams = until_refused(10_000, |i| {
        exit.send(Frame::Datagram {
            stream: 3 + 2 * i as u32,
            body: body.clone(),
        })
    });
    assert!(streams < 70, "{streams}");
}

#[test]
fn an_exit_keeps_no_list_of_what_happened_to_links() {
    let mut exit = Exit::new();
    for _ in 0..1000 {
        let (id, _) = exit.core.attach(LinkOptions::default(), exit.now);
        exit.core
            .detach(id, kestrel_braid::Ending::Broken, exit.now);
    }
    assert!(exit.events.is_empty());
}

#[test]
fn links_that_die_do_not_multiply_what_is_sent_again() {
    let mut exit = Exit::new();
    for i in 0..200u32 {
        exit.data(1 + 2 * i, 0, &[0, 0]).unwrap();
        exit.core.drop_stream(1 + 2 * i);
    }
    let mut most = 0;
    for _ in 0..12 {
        exit.now += Duration::from_secs(3);
        exit.core.tick(exit.now);
        let (new, _) = exit.core.attach(LinkOptions::default(), exit.now);
        let mut wrote = 0;
        for link in [exit.link, new] {
            let mut out = BytesMut::new();
            while matches!(exit.core.next(link, exit.now, &mut out), Next::Write) {
                wrote += out.len();
                out.clear();
            }
        }
        most = most.max(wrote);
        let old = std::mem::replace(&mut exit.link, new);
        exit.core
            .detach(old, kestrel_braid::Ending::Broken, exit.now);
    }
    // 200 streams, a few bytes each for the end of it and the stop
    assert!(most < 20_000, "{most}");
}
