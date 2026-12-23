//! How much one link should be carrying.
//!
//! A link is a reliable byte pipe with its own congestion control under it,
//! and anything handed to it is stuck there, in order. So data is handed over
//! as late as possible: a link gets about one and a half round trips' worth of what it
//! has been measured to deliver, and the rest waits in the session, where it
//! can still go to another link or be overtaken by something urgent.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// What a link may carry before anything is known about it.
pub const START_CAP: u64 = 64 * 1024;
const MIN_CAP: u64 = 8 * 1024;
/// Every so often all links of a session let their queues empty at the same
/// moment, to see the real round trip time: links to the same place often
/// share the slowest hop, and one alone would only see the others' queues.
const DRAIN_EVERY: Duration = Duration::from_secs(10);
/// The best round trip is forgotten if two drains in a row didn't match it.
const RTT_WINDOW: Duration = Duration::from_secs(15);

/// Letting the queue empty to see the real round trip time again.
#[derive(Debug, Default)]
struct Drain {
    empty_since: Option<Instant>,
}

#[derive(Debug)]
pub struct Pace {
    max_cap: u64,
    /// Delivery rate samples (bytes/s), decreasing: the front is the best of
    /// the last few round trips.
    rates: VecDeque<(Instant, f64)>,
    min_rtt: Option<(Instant, Duration)>,
    srtt: Option<Duration>,
    rttvar: Duration,
    /// Still finding out how fast the link is.
    ramping: bool,
    full_rate: f64,
    flat_rounds: u32,
    round_ends_at: u64,
    epoch: Instant,
    /// How many drains had been due since then when last looked.
    drains: Option<u64>,
    drain: Option<Drain>,
}

impl Pace {
    pub fn new(max_cap: u64, rtt_hint: Option<Duration>, epoch: Instant) -> Self {
        Self {
            max_cap,
            rates: VecDeque::new(),
            min_rtt: None,
            srtt: rtt_hint,
            rttvar: rtt_hint.unwrap_or_default() / 2,
            ramping: true,
            full_rate: 0.0,
            flat_rounds: 0,
            round_ends_at: 0,
            epoch,
            drains: None,
            drain: None,
        }
    }

    /// With no more than this on its way, there's no queue.
    fn drained(bdp: f64) -> u64 {
        ((bdp * 0.6) as u64).max(3000)
    }

    /// Goes through a drain: begins it when it's due, and ends it once
    /// something sent into the empty link has come back.
    fn go_on_draining(&mut self, now: Instant, rtt: Duration, in_flight: u64) {
        let since = now.saturating_duration_since(self.epoch);
        let due = (since.as_nanos() / DRAIN_EVERY.as_nanos()) as u64;
        // (a link still finding its speed has nothing to empty)
        if self.drains.replace(due).is_some_and(|before| due > before) && !self.ramping {
            self.drain = Some(Drain::default());
        }
        let Some((best_at, best)) = self.min_rtt else {
            return;
        };
        let bdp = self.rate().unwrap_or(0.0) * best.as_secs_f64();
        let Some(drain) = &mut self.drain else {
            return;
        };
        if drain.empty_since.is_none() && in_flight <= Self::drained(bdp) {
            drain.empty_since = Some(now);
        }
        if drain.empty_since.is_some_and(|at| now >= at + rtt) {
            self.drain = None;
            if rtt <= best || now.saturating_duration_since(best_at) > RTT_WINDOW {
                // whatever it is now, it is the new truth
                self.min_rtt = Some((now, rtt));
            }
        }
    }

    /// Whether round trips vary so much that a message may well be held up:
    /// lost packets, or a radio that comes and goes.
    pub fn unsteady(&self) -> bool {
        self.min_rtt
            .is_some_and(|(_, best)| self.rttvar * 4 > (best / 2).max(Duration::from_millis(20)))
    }

    pub fn srtt(&self) -> Option<Duration> {
        self.srtt
    }

    /// How far off an ordinary round trip may be.
    pub fn jitter(&self) -> Duration {
        self.rttvar * 4
    }

    pub fn rate(&self) -> Option<f64> {
        self.rates.front().map(|(_, r)| *r)
    }

    /// The rate to plan with. A link that hasn't been filled yet (all it has
    /// carried may be one ping) is taken to do what any link may start with.
    fn believed_rate(&self, rtt: Duration) -> f64 {
        let start = START_CAP as f64 / rtt.as_secs_f64().max(0.001);
        match self.rate() {
            Some(rate) if self.ramping => rate.max(start),
            Some(rate) => rate,
            None => start,
        }
    }

    /// How long until something handed over now, behind `ahead` bytes that
    /// aren't acked yet, is at the other end.
    pub fn arrives_in(&self, ahead: u64) -> Duration {
        let rtt = self
            .min_rtt
            .map(|(_, rtt)| rtt)
            .or(self.srtt)
            .unwrap_or(Duration::from_millis(100));
        let rate = self.believed_rate(rtt).max(1.0);
        let queued = (ahead as f64 - rate * rtt.as_secs_f64()).max(0.0);
        rtt / 2 + Duration::from_secs_f64((queued / rate).min(3600.0))
    }

    /// The most that should be on its way over this link at once.
    pub fn cap(&self) -> u64 {
        let (Some(rate), Some((_, min_rtt))) = (self.rate(), self.min_rtt) else {
            return START_CAP.min(self.max_cap);
        };
        let bdp = rate * min_rtt.as_secs_f64();
        if self.drain.is_some() {
            return Self::drained(bdp);
        }
        let gain = if self.ramping { 2.9 } else { 1.6 };
        // a little more than the product, or a very short round trip would
        // leave the link idle between acks
        let slack = (rate * 0.004) as u64;
        let floor = if self.ramping { START_CAP } else { MIN_CAP };
        ((bdp * gain) as u64 + slack).clamp(floor, self.max_cap.max(floor))
    }

    /// The size of piece to hand this link: at most ~10 ms of it, so an urgent
    /// piece never waits long behind one already handed over.
    pub fn piece(&self) -> usize {
        match self.rate() {
            Some(rate) if !self.ramping => ((rate * 0.010) as usize).clamp(1200, 16 * 1024),
            Some(rate) => ((rate * 0.010) as usize).clamp(4 * 1024, 16 * 1024),
            None => 8 * 1024,
        }
    }

    /// How long without progress before the link looks stuck.
    pub fn stall_after(&self) -> Duration {
        match self.srtt {
            Some(srtt) => (srtt * 2 + self.rttvar * 4 + Duration::from_millis(60))
                .max(Duration::from_millis(250)),
            None => Duration::from_millis(1500),
        }
    }

    /// Takes in an ack: a round trip of `rtt`, and `rate` bytes/s delivered
    /// over it. `limited`: the link wasn't kept full, so `rate` is only a
    /// lower bound. `delivered`/`sent`: running totals, to tell rounds apart.
    pub fn on_ack(
        &mut self,
        now: Instant,
        rtt: Duration,
        rate: Option<f64>,
        limited: bool,
        delivered: u64,
        sent: u64,
    ) {
        match self.srtt {
            Some(srtt) if self.min_rtt.is_some() => {
                self.rttvar = (self.rttvar * 3 + srtt.abs_diff(rtt)) / 4;
                self.srtt = Some((srtt * 7 + rtt) / 8);
            }
            _ => {
                self.srtt = Some(rtt);
                self.rttvar = rtt / 2;
            }
        }
        match self.min_rtt {
            Some((_, best)) if rtt > best => {}
            _ => self.min_rtt = Some((now, rtt)),
        }
        self.go_on_draining(now, rtt, sent.saturating_sub(delivered));
        if let Some(rate) = rate {
            // (not the smoothed round trip: a queue makes that longer, and an
            // old, higher rate would then keep the queue)
            let way = self.min_rtt.map(|(_, rtt)| rtt).unwrap_or_default();
            let keep = (way * 10).max(Duration::from_secs(1));
            while self
                .rates
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > keep)
                && (self.rates.len() > 1 || !limited)
            {
                self.rates.pop_front();
            }
            if !limited || self.rate().is_none_or(|best| rate > best) {
                while self.rates.back().is_some_and(|(_, r)| *r <= rate) {
                    self.rates.pop_back();
                }
                self.rates.push_back((now, rate));
            }
        }
        if self.ramping && delivered >= self.round_ends_at {
            self.round_ends_at = sent;
            let best = self.rate().unwrap_or(0.0);
            if best > self.full_rate * 1.25 {
                self.full_rate = best;
                self.flat_rounds = 0;
            } else if !limited {
                self.flat_rounds += 1;
                if self.flat_rounds >= 3 {
                    self.ramping = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link that delivers `rate` over `way`, kept as full as the cap says;
    /// what doesn't fit queues. Returns the cap it comes to.
    fn settle(rate: f64, way: Duration) -> (Pace, u64) {
        let start = Instant::now();
        let mut p = Pace::new(8 << 20, None, start);
        let mut now = start;
        let mut delivered = 0;
        for step in 0.. {
            if step > 400 && p.drain.is_none() {
                break;
            }
            let on_its_way = p.cap();
            let rtt = way.max(Duration::from_secs_f64(on_its_way as f64 / rate));
            now += rtt / 4;
            delivered += on_its_way / 4;
            let got = (on_its_way as f64 / rtt.as_secs_f64()).min(rate);
            p.on_ack(
                now,
                rtt,
                Some(got),
                false,
                delivered,
                delivered + on_its_way,
            );
        }
        let cap = p.cap();
        (p, cap)
    }

    #[test]
    fn the_cap_settles_a_little_above_what_the_link_holds() {
        for (rate, ms) in [(1e6, 100), (12e6, 40), (200e3, 150), (60e6, 10)] {
            let (p, cap) = settle(rate, Duration::from_millis(ms));
            let holds = rate * ms as f64 / 1000.0;
            let over = cap as f64 / holds;
            assert!((1.2..2.4).contains(&over), "{rate} {ms}: {over}");
            assert!(p.rate().unwrap() > rate * 0.99);
        }
    }

    #[test]
    fn a_slow_link_gets_small_pieces_and_a_small_cap() {
        let (p, cap) = settle(30_000.0, Duration::from_millis(80));
        assert_eq!(cap, MIN_CAP);
        assert_eq!(p.piece(), 1200);
    }

    #[test]
    fn a_longer_way_becomes_the_new_round_trip_after_a_while() {
        let start = Instant::now();
        let mut p = Pace::new(8 << 20, None, start);
        let ack = |p: &mut Pace, ms: u64, rtt: u64| {
            let now = start + Duration::from_millis(ms);
            p.on_ack(now, Duration::from_millis(rtt), Some(1e6), false, ms, ms);
            p.drain.is_some()
        };
        ack(&mut p, 0, 20);
        // a queue: gone in each drain, so it's never taken for the way itself
        let mut draining = false;
        for ms in (100..35_000).step_by(50) {
            draining = ack(&mut p, ms, if draining { 21 } else { 60 });
        }
        assert!(p.min_rtt.unwrap().1 <= Duration::from_millis(21));
        // the way itself is longer now
        for ms in (35_000..65_000).step_by(50) {
            ack(&mut p, ms, 60);
        }
        assert_eq!(p.min_rtt.unwrap().1, Duration::from_millis(60));
    }
}
