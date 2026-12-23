//! Learning how a network kills connections.
//!
//! Some networks let every connection start and then freeze it: after so many
//! kilobytes, or after so many seconds. From inside one connection that looks
//! like bad luck. Seen across the many a session goes through, it's a rule,
//! and a rule can be kept: each link is replaced shortly before it would die.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use kestrel_braid::LinkId;

/// How many deaths that look alike make a rule.
const ENOUGH: usize = 3;
/// And how many if they died early on, where connections also fail for all
/// sorts of ordinary reasons and are alike because they had hardly begun.
const ENOUGH_EARLY: usize = 5;
const EARLY_BYTES: f64 = 8000.0;
const EARLY_SECS: f64 = 3.0;
/// Deaths this close together are one event, whatever caused it.
const SAME_EVENT: Duration = Duration::from_millis(300);
const FORGET_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long a rule is kept before one link is let loose to see if it holds:
/// at first, and at most, after doubling every time it did.
const TRY_AGAIN: Duration = Duration::from_secs(20);
const TRY_AGAIN_MOST: Duration = Duration::from_secs(3 * 60);
/// Links that carried or lasted more than this died of something ordinary.
const MOST_BYTES: u64 = 64 << 20;
const LONGEST: Duration = Duration::from_secs(15 * 60);

/// How far a link had come when it died, or was given up without harm.
#[derive(Clone, Copy, Debug)]
pub struct Life {
    pub received: u64,
    pub sent: u64,
    pub age: Duration,
}

/// What a link may do here before it is likely to be killed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Budget {
    pub received: Option<u64>,
    pub sent: Option<u64>,
    pub age: Option<Duration>,
}

impl Budget {
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// How much of it is used up: 1 is all.
    pub fn used(&self, life: &Life) -> f64 {
        let part = |used: f64, of: Option<f64>| of.map_or(0.0, |of| used / of.max(1.0));
        part(life.received as f64, self.received.map(|b| b as f64))
            .max(part(life.sent as f64, self.sent.map(|b| b as f64)))
            .max(part(
                life.age.as_secs_f64(),
                self.age.map(|a| a.as_secs_f64()),
            ))
    }
}

#[derive(Clone)]
struct Death {
    /// None: one of an earlier session's.
    link: Option<LinkId>,
    at: Instant,
    noticed: Instant,
    life: Life,
}

/// What the deaths of one kind of link have taught so far.
#[derive(Clone, Default)]
pub struct Lessons {
    deaths: VecDeque<Death>,
    /// The most any link has survived since the first of `deaths`.
    survived: Option<Life>,
    rule: Budget,
    try_at: Option<Instant>,
    tries: u32,
}

impl Lessons {
    pub fn budget(&self) -> Budget {
        self.rule
    }

    /// How many links died in the last minute.
    pub fn deaths_lately(&self, now: Instant) -> usize {
        self.deaths
            .iter()
            .filter(|d| now.saturating_duration_since(d.noticed) < Duration::from_secs(60))
            .count()
    }

    /// Whether the rule is old enough to see if it still holds.
    pub fn should_try(&self, now: Instant) -> bool {
        self.try_at.is_some_and(|at| now >= at)
    }

    /// A link has been let loose: the next one to be isn't due for a while.
    pub fn trying(&mut self, now: Instant) {
        self.tries += 1;
        self.try_at = Some(now + self.try_after());
    }

    fn try_after(&self) -> Duration {
        (TRY_AGAIN * 2u32.pow(self.tries.min(5))).min(TRY_AGAIN_MOST)
    }

    /// The same for a session to come, which numbers its links afresh.
    pub fn for_another_session(mut self) -> Self {
        for death in &mut self.deaths {
            death.link = None;
        }
        self
    }

    pub fn forget(&mut self) {
        *self = Self::default();
    }

    /// A link got this far and is fine.
    pub fn survived(&mut self, life: Life) {
        // well past a rule means there is no such rule any more
        if self.rule.used(&life) > 2.0 {
            tracing::info!(
                rule = debug(self.rule),
                "the network has stopped cutting links there"
            );
            self.forget();
            return;
        }
        if self.deaths.is_empty() {
            return;
        }
        let best = self.survived.get_or_insert(life);
        best.received = best.received.max(life.received);
        best.sent = best.sent.max(life.sent);
        best.age = best.age.max(life.age);
    }

    /// It was only slow: it says nothing about how links die.
    pub fn recovered(&mut self, link: LinkId) {
        let before = self.deaths.len();
        self.deaths.retain(|d| d.link != Some(link));
        if self.deaths.len() < before && self.deaths.len() < ENOUGH {
            self.rule = Budget::default();
            self.try_at = None;
            self.tries = 0;
        }
    }

    /// A link stopped at `at` without anyone wanting it to, which was `noticed`
    /// later. May be said again about the same link.
    pub fn died(&mut self, link: LinkId, at: Instant, noticed: Instant, life: Life) {
        while self
            .deaths
            .front()
            .is_some_and(|d| at.saturating_duration_since(d.at) > FORGET_AFTER)
        {
            self.deaths.pop_front();
        }
        let together = |a: Instant, b: Instant| {
            a.saturating_duration_since(b)
                .max(b.saturating_duration_since(a))
                < SAME_EVENT
        };
        let same =
            |d: &Death| d.link == Some(link) || together(d.at, at) || together(d.noticed, noticed);
        if self.deaths.iter().any(same) {
            return;
        }
        self.deaths.push_back(Death {
            link: Some(link),
            at,
            noticed,
            life,
        });
        while self.deaths.len() > ENOUGH_EARLY {
            self.deaths.pop_front();
        }
        if self.deaths.len() < ENOUGH {
            return;
        }
        let found = Budget {
            received: self
                .pattern(
                    |l| l.received as f64,
                    2000.0,
                    EARLY_BYTES,
                    MOST_BYTES as f64,
                )
                .map(|b| b as u64),
            sent: self
                .pattern(|l| l.sent as f64, 2000.0, EARLY_BYTES, MOST_BYTES as f64)
                .map(|b| b as u64),
            age: self
                .pattern(
                    |l| l.age.as_secs_f64(),
                    0.7,
                    EARLY_SECS,
                    LONGEST.as_secs_f64(),
                )
                .map(Duration::from_secs_f64),
        };
        if found.is_none() {
            return;
        }
        // Links that all did about the same before dying match on every count.
        // Keep them all: whichever is the real one, it is kept to.
        if found != self.rule {
            tracing::info!(
                rule = debug(found),
                "this network cuts links: replacing them before it does"
            );
        }
        self.rule = found;
        self.try_at = Some(at + self.try_after());
    }

    /// A little short of where the latest links died, if they died in the same
    /// place (give or take `slack`), and none got much further alive.
    fn pattern(&self, of: impl Fn(&Life) -> f64, slack: f64, early: f64, most: f64) -> Option<f64> {
        let mut values: Vec<f64> = self.deaths.iter().rev().map(|d| of(&d.life)).collect();
        if values.iter().take(ENOUGH).all(|v| *v >= early) {
            values.truncate(ENOUGH);
        } else if values.len() < ENOUGH_EARLY {
            return None;
        }
        let least = values.iter().copied().fold(f64::MAX, f64::min);
        let greatest = values.iter().copied().fold(0.0, f64::max);
        let survived = self.survived.as_ref().map_or(0.0, of);
        (least > slack
            && greatest <= least * 1.35 + slack
            && greatest < most
            && survived < greatest * 1.25)
            .then_some(least * 0.85)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATER: Duration = Duration::from_millis(400);

    fn life(received: u64, sent: u64, secs: f64) -> Life {
        Life {
            received,
            sent,
            age: Duration::from_secs_f64(secs),
        }
    }

    #[test]
    fn a_byte_curtain_is_learned() {
        let mut l = Lessons::default();
        let t = Instant::now();
        for (i, r) in [13_000, 14_200, 12_500].into_iter().enumerate() {
            assert!(l.budget().is_none());
            l.died(
                i as u64,
                t + Duration::from_secs(i as u64),
                t + Duration::from_secs(i as u64) + LATER,
                life(r, 700, 0.6 * (i + 1) as f64),
            );
        }
        let b = l.budget();
        assert_eq!(b.received, Some(10_625));
        assert_eq!((b.sent, b.age), (None, None));
    }

    #[test]
    fn a_time_limit_is_learned() {
        let mut l = Lessons::default();
        let t = Instant::now();
        for (i, (r, a)) in [(5_000_000, 8.1), (200_000, 8.0), (40_000, 8.3)]
            .into_iter()
            .enumerate()
        {
            l.died(
                i as u64,
                t + Duration::from_secs(i as u64 * 9),
                t + Duration::from_secs(i as u64 * 9) + LATER,
                life(r, r / 10, a),
            );
        }
        let b = l.budget();
        assert_eq!(b.received, None);
        assert_eq!(b.age.unwrap().as_millis(), 6800);
    }

    #[test]
    fn one_outage_is_not_a_rule() {
        // four links opened together die together
        let mut l = Lessons::default();
        let t = Instant::now();
        for i in 0..4 {
            l.died(
                i,
                t + Duration::from_millis(i * 20),
                t + Duration::from_millis(i * 20) + LATER,
                life(50_000, 5_000, 30.0),
            );
        }
        assert!(l.budget().is_none());
    }

    #[test]
    fn a_link_that_was_only_slow_takes_its_lesson_back() {
        let mut l = Lessons::default();
        let t = Instant::now();
        for i in 0..3 {
            l.died(
                i,
                t + Duration::from_secs(i),
                t + Duration::from_secs(i) + LATER,
                life(13_000, 500, 1.0),
            );
            l.died(
                i,
                t + Duration::from_secs(i + 4),
                t + Duration::from_secs(i + 4) + LATER,
                life(13_000, 500, 1.0),
            );
        }
        assert!(!l.budget().is_none());
        l.recovered(7);
        assert!(!l.budget().is_none());
        l.recovered(1);
        assert!(l.budget().is_none());
    }

    #[test]
    fn ordinary_deaths_teach_nothing() {
        let mut l = Lessons::default();
        let t = Instant::now();
        for (i, r) in [900_000, 20_000, 6_000_000, 100_000, 3_000_000]
            .into_iter()
            .enumerate()
        {
            l.died(
                i as u64,
                t + Duration::from_secs(20 * i as u64),
                t + Duration::from_secs(20 * i as u64) + LATER,
                life(r, r / 7, 3.0 * (i * i + 1) as f64),
            );
            assert!(l.budget().is_none(), "after {}", i + 1);
        }
    }

    #[test]
    fn a_survivor_disproves_a_rule() {
        let mut l = Lessons::default();
        let t = Instant::now();
        l.died(1, t, t + LATER, life(13_000, 500, 1.0));
        l.survived(life(900_000, 60_000, 40.0));
        l.died(
            2,
            t + Duration::from_secs(1),
            t + Duration::from_secs(1) + LATER,
            life(13_100, 500, 1.0),
        );
        l.died(
            3,
            t + Duration::from_secs(2),
            t + Duration::from_secs(2) + LATER,
            life(13_300, 500, 1.0),
        );
        assert!(l.budget().is_none(), "a link got far past that and lived");
    }

    #[test]
    fn a_rule_is_tried_and_dropped_when_it_no_longer_holds() {
        let mut l = Lessons::default();
        let t = Instant::now();
        for i in 0..3 {
            l.died(
                i,
                t + Duration::from_secs(i),
                t + Duration::from_secs(i) + LATER,
                life(13_000 + 100 * i, 500, 1.0),
            );
        }
        assert!(!l.budget().is_none());
        assert!(!l.should_try(t + Duration::from_secs(15)));
        let later = t + Duration::from_secs(200);
        assert!(l.should_try(later));
        l.trying(later);
        assert!(!l.should_try(later));
        l.survived(life(14_000, 500, 1.0));
        assert!(!l.budget().is_none(), "not far enough to tell");
        l.survived(life(60_000, 500, 1.0));
        assert!(l.budget().is_none());
    }

    #[test]
    fn a_few_that_hardly_began_are_no_rule() {
        let mut l = Lessons::default();
        let t = Instant::now();
        let early = [
            (2500, 1.2),
            (3500, 1.5),
            (5000, 2.0),
            (4000, 1.4),
            (4500, 1.6),
        ];
        for (i, (received, secs)) in early.into_iter().enumerate() {
            assert!(l.budget().is_none(), "after {i}");
            let at = t + Duration::from_secs(2 * i as u64);
            l.died(i as u64, at, at + LATER, life(received, 900, secs));
        }
        // but five in a row are
        assert!(!l.budget().is_none());
    }

    #[test]
    fn links_found_dead_together_are_one_event() {
        // last heard at different times, all gone in the same outage
        let mut l = Lessons::default();
        let t = Instant::now();
        for i in 0..5 {
            let at = t + Duration::from_millis(700 * i);
            l.died(i, at, t + Duration::from_secs(4), life(50_000, 5_000, 30.0));
        }
        assert!(l.budget().is_none());
    }

    #[test]
    fn a_rule_that_holds_is_tried_less_and_less() {
        let mut l = Lessons::default();
        let mut t = Instant::now();
        let mut waits = vec![];
        for i in 0..9 {
            l.died(i, t, t + LATER, life(13_000, 500, 1.0));
            let since = t;
            t += Duration::from_secs(1);
            while !l.budget().is_none() && !l.should_try(t) {
                t += Duration::from_secs(1);
            }
            if !l.budget().is_none() {
                waits.push((t - since).as_secs());
                l.trying(t);
            }
        }
        assert_eq!(waits[..4], [20, 40, 80, 160]);
        assert_eq!(waits.last(), Some(&180));
    }
}
