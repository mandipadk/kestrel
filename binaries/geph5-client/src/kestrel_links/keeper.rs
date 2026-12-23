//! Decides when a session's links are added, replaced and given up. No I/O
//! here: it is told what happened and says what to do.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use kestrel_braid::{Ending, LinkId, LinkInfo};

use super::lessons::{Budget, Lessons, Life};

/// Links while the device is in use. The second is there so that when one
/// stops, what it carried is on its way again before anyone has to notice.
const IN_USE: usize = 2;
/// The most links when more of them make things faster.
const MOST: usize = 8;
/// The most on a network that cuts links after a while, where some are always
/// about to be replaced.
const MOST_SHORT_LIVED: usize = 20;
const MOST_DIALING: usize = 5;
const MOST_DIALING_SHORT_LIVED: usize = 14;
/// A link good for less than this is short-lived.
const SHORT: u64 = 1 << 20;
/// How long after the last traffic the device counts as in use.
const LINGER: Duration = Duration::from_secs(15);
/// Moving data this fast (bytes/s) makes it worth trying one more link.
const BUSY: f64 = 20_000.0;
/// How long one more link gets to show it helps, once it has got going. The
/// speed of a link that loses packets jumps about: less would be a coin toss.
const TRIAL: Duration = Duration::from_secs(4);
const GETS_GOING: Duration = Duration::from_secs(1);
/// After one that didn't help; doubles each time in a row.
const NO_MORE_FOR: Duration = Duration::from_secs(15);
/// On the disguised address only: how often to see if direct works again.
const TRY_DIRECT: Duration = Duration::from_secs(60);
/// New connections per second, and in a burst: a network that kills links
/// quickly must not turn the device into a flood.
const DIALS_PER_SEC: f64 = 4.0;
const DIAL_BURST: f64 = 24.0;
/// The same once links are known to be short-lived: each brings only a few
/// kilobytes, so their number is the speed.
const DIALS_PER_SEC_SHORT_LIVED: f64 = 30.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Direct,
    Disguised,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Direct => "direct",
            Kind::Disguised => "disguised",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Dial(Kind, Budget),
    Retire(LinkId),
}

struct Known {
    kind: Kind,
    budget: Budget,
    /// Replaced at this age when it is convenient, so that no connection
    /// stays long enough to stand out.
    lifetime: Duration,
}

#[derive(Default)]
struct PerKind {
    dialing: usize,
    failures: u32,
    next_dial: Option<Instant>,
    lessons: Lessons,
}

pub struct Keeper {
    /// Which kinds the device may use here.
    pub allowed: Vec<Kind>,
    /// The kind to make links of, as things stand.
    main: Kind,
    kinds: HashMap<Kind, PerKind>,
    known: HashMap<LinkId, Known>,
    active_until: Instant,
    measured_at: Instant,
    carried: u64,
    rate: f64,
    /// What had been carried at each moment of the last few seconds.
    history: VecDeque<(Instant, u64)>,
    extra: usize,
    busy_since: Option<Instant>,
    /// One more link is on trial since then; the rate before it.
    trial: Option<(Instant, f64)>,
    no_more_until: Instant,
    failed_trials: u32,
    surplus_since: Option<Instant>,
    try_direct_at: Instant,
    alone_since: Option<Instant>,
    network_changed_at: Option<Instant>,
    tokens: f64,
    tokens_at: Instant,
}

impl Keeper {
    pub fn new(allowed: Vec<Kind>, now: Instant) -> Self {
        Self {
            main: allowed.first().copied().unwrap_or(Kind::Direct),
            allowed,
            kinds: HashMap::new(),
            known: HashMap::new(),
            active_until: now + LINGER,
            measured_at: now,
            carried: 0,
            rate: 0.0,
            history: VecDeque::new(),
            extra: 0,
            busy_since: None,
            trial: None,
            no_more_until: now,
            failed_trials: 0,
            surplus_since: None,
            try_direct_at: now + TRY_DIRECT,
            alone_since: None,
            network_changed_at: None,
            tokens: DIAL_BURST,
            tokens_at: now,
        }
    }

    fn kind(&mut self, kind: Kind) -> &mut PerKind {
        self.kinds.entry(kind).or_default()
    }

    /// Since when no link has been working, if none is.
    pub fn alone_since(&self) -> Option<Instant> {
        self.alone_since
    }

    pub fn budget(&self, kind: Kind) -> Budget {
        self.kinds
            .get(&kind)
            .map(|k| k.lessons.budget())
            .unwrap_or_default()
    }

    // ---- what happened ----

    pub fn added(&mut self, id: LinkId, kind: Kind, budget: Budget) {
        self.known.insert(
            id,
            Known {
                kind,
                budget,
                lifetime: Duration::from_secs_f64(rand::random_range(600.0..1500.0)),
            },
        );
    }

    pub fn dialed(&mut self, kind: Kind, ok: bool, now: Instant) {
        let k = self.kind(kind);
        k.dialing = k.dialing.saturating_sub(1);
        if ok {
            k.failures = 0;
            k.next_dial = None;
        } else {
            k.failures += 1;
            let wait = (0.25 * 2f64.powi(k.failures.min(6) as i32 - 1)).min(8.0);
            k.next_dial = Some(now + Duration::from_secs_f64(wait * rand::random_range(0.8..1.2)));
        }
    }

    pub fn ended(&mut self, link: &LinkInfo, ending: Ending, now: Instant) {
        let Some(known) = self.known.remove(&link.id) else {
            return;
        };
        let left_behind = self.left_behind(link, now);
        let lessons = &mut self.kind(known.kind).lessons;
        match ending {
            Ending::Retired => lessons.survived(life(link)),
            Ending::Broken | Ending::Stalled if !left_behind => {
                if let Some((at, life)) = death(link, now) {
                    lessons.died(link.id, at, now, life);
                }
            }
            _ => {}
        }
    }

    /// Whether a link is from before the device moved or slept: then that is
    /// what ended it.
    fn left_behind(&self, link: &LinkInfo, now: Instant) -> bool {
        self.network_changed_at
            .is_some_and(|at| now.saturating_duration_since(at) < link.age)
    }

    /// A link has gone quiet when it shouldn't have. Most often it's dead, and
    /// waiting to be sure would only make the lesson late.
    pub fn suspected(&mut self, link: &LinkInfo, now: Instant) {
        if let Some(kind) = self.known.get(&link.id).map(|k| k.kind)
            && !self.left_behind(link, now)
            && let Some((at, life)) = death(link, now)
        {
            self.kind(kind).lessons.died(link.id, at, now, life);
        }
    }

    pub fn recovered(&mut self, link: &LinkInfo) {
        if let Some(kind) = self.known.get(&link.id).map(|k| k.kind) {
            self.kind(kind).lessons.recovered(link.id);
        }
    }

    /// What was learned about this network, for the next session on it.
    pub fn lessons(&self) -> Vec<(Kind, Lessons)> {
        self.kinds
            .iter()
            .map(|(kind, k)| (*kind, k.lessons.clone()))
            .collect()
    }

    pub fn remember(&mut self, lessons: Vec<(Kind, Lessons)>) {
        for (kind, lessons) in lessons {
            self.kind(kind).lessons = lessons.for_another_session();
        }
    }

    /// Whether links of this kind are cut before they have carried much here.
    fn crippled(&self, kind: Kind) -> bool {
        self.budget(kind).received.is_some_and(|b| b < SHORT)
    }

    fn short_lived(&self) -> bool {
        self.crippled(self.main)
    }

    /// Direct is faster, so it's direct, unless it doesn't get through or is
    /// cut short and the disguised address isn't.
    fn choose_main(&mut self, working: &[&LinkInfo], now: Instant) {
        let disguised = self.allowed.contains(&Kind::Disguised);
        let any_direct = working
            .iter()
            .any(|l| self.known.get(&l.id).is_none_or(|k| k.kind == Kind::Direct));
        let better_disguised = self.crippled(Kind::Direct)
            && !self.crippled(Kind::Disguised)
            && self.kind(Kind::Disguised).failures < 2
            && self.kind(Kind::Disguised).lessons.deaths_lately(now) < 2;
        self.main = match self.allowed.first() {
            Some(only) if self.allowed.len() == 1 => *only,
            _ if disguised && (!any_direct || better_disguised) => Kind::Disguised,
            _ => Kind::Direct,
        };
    }

    /// Something suggests the way is open again: no more waiting.
    pub fn retry_now(&mut self) {
        for k in self.kinds.values_mut() {
            k.failures = 0;
            k.next_dial = None;
        }
    }

    /// The device is on another network, or woke up: what was learned about
    /// failures no longer counts, and whatever was being dialed was dialed from
    /// there (the caller drops it).
    pub fn network_changed(&mut self, other_network: bool, now: Instant) {
        self.network_changed_at = Some(now);
        for k in self.kinds.values_mut() {
            k.dialing = 0;
            k.failures = 0;
            k.next_dial = None;
            if other_network {
                k.lessons.forget();
            }
        }
        self.tokens = DIAL_BURST;
        self.try_direct_at = now;
        self.used(now);
    }

    /// Someone is using the device.
    pub fn used(&mut self, now: Instant) {
        self.active_until = self.active_until.max(now + LINGER);
    }

    // ---- what to do ----

    /// `carried`: bytes on all links so far. Returns what to do, and when to
    /// ask again if nothing happens before.
    pub fn plan(
        &mut self,
        links: &[LinkInfo],
        carried: u64,
        now: Instant,
    ) -> (Vec<Action>, Duration) {
        self.measure(carried, now);
        let mut actions = vec![];
        let active = now < self.active_until;

        for link in links.iter().filter(|l| !l.suspect) {
            if let Some(known) = self.known.get(&link.id) {
                let kind = known.kind;
                self.kind(kind).lessons.survived(life(link));
            }
        }
        let working: Vec<&LinkInfo> = links.iter().filter(|l| !l.suspect && !l.retiring).collect();
        self.choose_main(&working, now);
        // those that will still be there in a while
        let lasting: Vec<&LinkInfo> = working
            .iter()
            .copied()
            .filter(|l| {
                self.known.get(&l.id).is_none_or(|k| {
                    k.budget.used(&life(l)) < 0.6 && !(active && l.age > k.lifetime)
                })
            })
            .collect();
        let want = self.wanted(active, lasting.len(), now);

        if working.is_empty() {
            self.alone_since.get_or_insert(now);
            // whatever works
            for kind in self.allowed.clone() {
                if self.kind(kind).dialing == 0 {
                    self.dial(kind, now, &mut actions);
                }
            }
        } else {
            self.alone_since = None;
            self.replace(&lasting, active, want, now, &mut actions);
        }

        // links on their way out go once there are enough others
        if lasting.len() >= want.min(IN_USE) && !lasting.is_empty() {
            for link in &working {
                if !lasting.iter().any(|l| l.id == link.id)
                    && self.known.get(&link.id).is_some_and(|k| {
                        k.budget.received.is_none() || k.budget.used(&life(link)) > 0.95
                    })
                {
                    actions.push(Action::Retire(link.id));
                }
            }
        }
        self.drop_surplus(&lasting, want, now, &mut actions);

        // (a dial that ends, or a link that does, is told of at once)
        let next = if self.alone_since.is_some() {
            let due = self
                .allowed
                .iter()
                .filter_map(|k| self.kinds.get(k))
                .filter(|k| k.dialing == 0)
                .map(|k| k.next_dial.unwrap_or(now))
                .min();
            due.map_or(Duration::from_secs(1), |at| {
                at.saturating_duration_since(now)
            })
            .clamp(Duration::from_millis(100), Duration::from_secs(1))
        } else if active && self.short_lived() {
            Duration::from_millis(100)
        } else if active {
            Duration::from_millis(250)
        } else if self.surplus_since.is_some() {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(30)
        };
        (actions, next)
    }

    fn dialing(&self) -> usize {
        self.kinds.values().map(|k| k.dialing).sum()
    }

    fn measure(&mut self, carried: u64, now: Instant) {
        let since = now.saturating_duration_since(self.measured_at);
        if since < Duration::from_millis(200) {
            return;
        }
        let moved = carried.saturating_sub(self.carried);
        self.measured_at = now;
        self.carried = carried;
        let rate = moved as f64 / since.as_secs_f64();
        let weight = (since.as_secs_f64() / 1.0).min(1.0);
        self.rate += (rate - self.rate) * weight;
        self.history.push_back((now, carried));
        while self.history.len() > 2
            && self
                .history
                .get(1)
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > TRIAL)
        {
            self.history.pop_front();
        }
        if self.rate < BUSY {
            self.busy_since = None;
        } else {
            self.busy_since.get_or_insert(now);
        }
        if moved > 2000 {
            self.used(now);
        }
    }

    /// Bytes a second over the last few.
    fn recent_rate(&self) -> f64 {
        match (self.history.front(), self.history.back()) {
            (Some((from, before)), Some((to, after))) if to > from => {
                (after - before) as f64 / (*to - *from).as_secs_f64()
            }
            _ => self.rate,
        }
    }

    fn wanted(&mut self, active: bool, have: usize, now: Instant) -> usize {
        if !active {
            self.extra = 0;
            self.trial = None;
            return 1;
        }
        if self.short_lived() {
            // each carries so little that only many of them carry much
            return if self.rate > 1000.0 {
                MOST_SHORT_LIVED
            } else {
                3
            };
        }
        match self.trial {
            Some((since, before)) if now >= since + GETS_GOING + TRIAL => {
                self.trial = None;
                let after = self.recent_rate();
                // half of its fair share, at least
                let links = (IN_USE + self.extra) as f64;
                if after < before * (1.0 + 0.5 / links) {
                    self.no_more_until = now + NO_MORE_FOR * 2u32.pow(self.failed_trials.min(4));
                    self.failed_trials += 1;
                    self.extra -= 1;
                } else {
                    self.failed_trials = 0;
                }
            }
            None if self.busy_since.is_some_and(|at| now >= at + TRIAL)
                && now >= self.no_more_until
                && have >= IN_USE + self.extra
                && IN_USE + self.extra < MOST =>
            {
                self.extra += 1;
                self.trial = Some((now, self.recent_rate()));
            }
            _ => {}
        }
        if self.rate < BUSY / 4.0 && self.trial.is_none() {
            self.extra = 0;
        }
        IN_USE + self.extra
    }

    fn replace(
        &mut self,
        lasting: &[&LinkInfo],
        active: bool,
        want: usize,
        now: Instant,
        actions: &mut Vec<Action>,
    ) {
        let main = self.main;
        let lasting = lasting
            .iter()
            .filter(|l| self.known.get(&l.id).is_none_or(|k| k.kind == main))
            .count();
        let most = if self.short_lived() {
            MOST_DIALING_SHORT_LIVED
        } else {
            MOST_DIALING
        };
        while lasting + self.dialing() < want && self.dialing() < most {
            if !self.dial(main, now, actions) {
                break;
            }
        }
        // direct is faster: go back to it once it works, and look now and then
        // (but not from a phone in a pocket)
        let cut_short = self.crippled(Kind::Direct);
        if main == Kind::Disguised
            && active
            && (!cut_short || self.kind(Kind::Direct).lessons.should_try(now))
            && self.allowed.contains(&Kind::Direct)
            && now >= self.try_direct_at
            && self.kind(Kind::Direct).dialing == 0
        {
            self.try_direct_at = now + TRY_DIRECT;
            self.kind(Kind::Direct).next_dial = None;
            self.dial(Kind::Direct, now, actions);
        }
    }

    fn dial(&mut self, kind: Kind, now: Instant, actions: &mut Vec<Action>) -> bool {
        let rate = if self.short_lived() {
            DIALS_PER_SEC_SHORT_LIVED
        } else {
            DIALS_PER_SEC
        };
        let refill = now.saturating_duration_since(self.tokens_at).as_secs_f64() * rate;
        self.tokens = (self.tokens + refill).min(DIAL_BURST);
        self.tokens_at = now;
        let k = self.kinds.entry(kind).or_default();
        if self.tokens < 1.0 || k.next_dial.is_some_and(|at| now < at) {
            return false;
        }
        self.tokens -= 1.0;
        k.dialing += 1;
        let mut budget = k.lessons.budget();
        if !budget.is_none() && k.lessons.should_try(now) {
            k.lessons.trying(now);
            budget = Budget::default();
        }
        actions.push(Action::Dial(kind, budget));
        true
    }

    /// Gives up links there are too many of, once that has been so a while.
    fn drop_surplus(
        &mut self,
        lasting: &[&LinkInfo],
        want: usize,
        now: Instant,
        actions: &mut Vec<Action>,
    ) {
        let kind_of = |l: &LinkInfo| self.known.get(&l.id).map(|k| k.kind);
        let direct = lasting
            .iter()
            .filter(|l| kind_of(l) == Some(Kind::Direct))
            .count();
        let disguised = lasting
            .iter()
            .find(|l| kind_of(l) == Some(Kind::Disguised))
            .filter(|_| direct >= 1 && self.main == Kind::Direct);
        if lasting.len() <= want && (disguised.is_none() || direct < want.min(IN_USE)) {
            self.surplus_since = None;
            return;
        }
        let since = *self.surplus_since.get_or_insert(now);
        if now.saturating_duration_since(since) < Duration::from_secs(6) {
            return;
        }
        let worst = disguised
            .copied()
            .or_else(|| lasting.iter().copied().max_by_key(|l| (l.rtt, l.age)));
        if let Some(link) = worst {
            actions.push(Action::Retire(link.id));
        }
    }
}

/// A link that stopped did so when it was last heard, not when that was
/// noticed. None if it had been quiet for long: then there's no telling.
fn death(link: &LinkInfo, now: Instant) -> Option<(Instant, Life)> {
    if link.silent_for > Duration::from_secs(4) {
        return None;
    }
    let life = life(link);
    let at = now.checked_sub(link.silent_for).unwrap_or(now);
    let age = life.age.saturating_sub(link.silent_for);
    Some((at, Life { age, ..life }))
}

fn life(link: &LinkInfo) -> Life {
    Life {
        received: link.received,
        sent: link.confirmed,
        age: link.age,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(id: LinkId) -> LinkInfo {
        LinkInfo {
            id,
            kind: String::new(),
            age: Duration::from_secs(5),
            sent: 1000,
            received: 5000,
            confirmed: 1000,
            rtt: Some(Duration::from_millis(40)),
            silent_for: Duration::from_millis(10),
            suspect: false,
            retiring: false,
        }
    }

    const BOTH: [Kind; 2] = [Kind::Direct, Kind::Disguised];

    fn dials(actions: &[Action]) -> Vec<Kind> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Dial(k, _) => Some(*k),
                _ => None,
            })
            .collect()
    }

    fn keeper(now: Instant, links: &[(LinkId, Kind)]) -> Keeper {
        let mut k = Keeper::new(BOTH.to_vec(), now);
        for (id, kind) in links {
            k.added(*id, *kind, Budget::default());
        }
        k
    }

    #[test]
    fn a_second_link_stands_by_while_in_use_and_goes_when_not() {
        let now = Instant::now();
        let mut k = keeper(now, &[(1, Kind::Direct)]);
        let (a, _) = k.plan(&[link(1)], 0, now);
        assert_eq!(dials(&a), [Kind::Direct]);
        k.dialed(Kind::Direct, true, now);
        k.added(2, Kind::Direct, Budget::default());
        let (a, _) = k.plan(&[link(1), link(2)], 0, now);
        assert!(a.is_empty(), "{a:?}");
        // nothing moves for a while
        let mut retired = 0;
        for s in 16..60 {
            let (a, _) = k.plan(&[link(1), link(2)], 0, now + Duration::from_secs(s));
            retired += a.iter().filter(|a| matches!(a, Action::Retire(_))).count();
            if retired > 0 {
                break;
            }
        }
        assert_eq!(retired, 1);
    }

    #[test]
    fn with_no_link_working_every_way_is_tried_at_once() {
        let now = Instant::now();
        let mut k = keeper(now, &[(1, Kind::Direct)]);
        let mut dead = link(1);
        dead.suspect = true;
        let (a, _) = k.plan(&[dead.clone()], 0, now);
        assert_eq!(dials(&a), BOTH);
        assert!(k.alone_since().is_some());
        // and not again while they are being tried
        assert!(dials(&k.plan(&[dead.clone()], 0, now).0).is_empty());
        k.dialed(Kind::Direct, false, now);
        k.dialed(Kind::Disguised, false, now);
        // a failure is tried again soon, then less and less often
        let mut t = now;
        let mut tries = 0;
        while t < now + Duration::from_secs(60) {
            for kind in dials(&k.plan(&[dead.clone()], 0, t).0) {
                tries += (kind == Kind::Direct) as u32;
                k.dialed(kind, false, t);
            }
            t += Duration::from_millis(50);
        }
        assert!((8..16).contains(&tries), "{tries}");
        // a new network: at once
        k.network_changed(true, t);
        assert!(!dials(&k.plan(&[dead], 0, t).0).is_empty());
    }

    #[test]
    fn more_links_only_while_they_help() {
        let run = |helps: bool| {
            let start = Instant::now();
            let mut k = keeper(start, &[(1, Kind::Direct)]);
            let mut links = vec![link(1)];
            let mut carried = 0.0;
            let mut most = 1;
            for step in 1..200 {
                let now = start + Duration::from_millis(250 * step);
                let speed = if helps { links.len() as f64 } else { 1.0 } * 1e6;
                carried += speed * 0.25;
                for kind in dials(&k.plan(&links, carried as u64, now).0) {
                    k.dialed(kind, true, now);
                    let id = links.len() as u64 + 1;
                    k.added(id, kind, Budget::default());
                    links.push(link(id));
                }
                most = most.max(links.len());
            }
            most
        };
        assert_eq!(run(true), MOST);
        assert_eq!(run(false), IN_USE + 1);
    }

    #[test]
    fn a_short_life_is_learned_and_planned_around() {
        let start = Instant::now();
        let mut k = Keeper::new(vec![Kind::Direct], start);
        for i in 0..3 {
            let id = i + 1;
            k.added(id, Kind::Direct, Budget::default());
            let mut l = link(id);
            l.received = 13_000 + i * 100;
            l.age = Duration::from_secs(1 + i * 3);
            k.ended(&l, Ending::Stalled, start + Duration::from_secs(i * 5));
        }
        let now = start + Duration::from_secs(12);
        let budget = k.budget(Kind::Direct);
        assert_eq!(budget.received, Some(11_050));
        k.added(10, Kind::Direct, budget);
        let mut l = link(10);
        l.received = 8000;
        k.used(now);
        // nearly used up: replacements come before it is
        let (a, _) = k.plan(&[l], 0, now);
        assert!(dials(&a).len() >= 3, "{a:?}");
        assert!(
            a.iter()
                .all(|a| !matches!(a, Action::Dial(_, b) if b.is_none()))
        );
    }

    #[test]
    fn where_only_direct_links_are_cut_it_uses_the_others() {
        let start = Instant::now();
        let mut k = keeper(start, &[]);
        let mut l = link(1);
        for i in 0..3 {
            l.id = i + 1;
            k.added(l.id, Kind::Direct, Budget::default());
            l.received = 13_000 + i * 100;
            k.ended(&l, Ending::Stalled, start + Duration::from_secs(i * 5));
        }
        let mut now = start + Duration::from_secs(12);
        k.used(now);
        k.added(10, Kind::Direct, k.budget(Kind::Direct));
        // a direct link works for the moment, and still
        let (a, _) = k.plan(&[link(10)], 0, now);
        assert_eq!(dials(&a), [Kind::Disguised, Kind::Disguised]);
        for id in [11, 12] {
            k.dialed(Kind::Disguised, true, now);
            k.added(id, Kind::Disguised, Budget::default());
        }
        // and there it stays, without a flood
        let mut more = vec![];
        for _ in 0..80 {
            now += Duration::from_millis(250);
            k.used(now);
            let (a, _) = k.plan(&[link(11), link(12)], 0, now);
            assert!(!a.contains(&Action::Retire(11)) && !a.contains(&Action::Retire(12)));
            more.extend(dials(&a));
            for kind in dials(&a) {
                k.dialed(kind, false, now);
            }
        }
        assert!(more.len() <= 2, "{more:?}");
    }

    #[test]
    fn a_dial_from_the_last_network_does_not_hold_up_the_next() {
        let now = Instant::now();
        let mut k = keeper(now, &[]);
        let (a, _) = k.plan(&[], 0, now);
        assert_eq!(dials(&a), BOTH);
        let (a, _) = k.plan(&[], 0, now + Duration::from_secs(1));
        assert!(dials(&a).is_empty(), "they are being dialed");
        let now = now + Duration::from_secs(2);
        k.network_changed(true, now);
        let (a, _) = k.plan(&[], 0, now);
        assert_eq!(dials(&a), BOTH);
    }

    #[test]
    fn direct_is_preferred_once_it_works_again() {
        let start = Instant::now();
        let mut k = keeper(start, &[(1, Kind::Disguised), (2, Kind::Disguised)]);
        let mut carried = 0;
        let mut tried = None;
        for s in 1..80 {
            carried += 5000;
            let now = start + Duration::from_secs(s);
            let (a, _) = k.plan(&[link(1), link(2)], carried, now);
            if dials(&a) == [Kind::Direct] {
                tried = Some(s);
                break;
            }
            assert!(dials(&a).is_empty(), "{a:?}");
        }
        let tried = tried.expect("never tried direct again");
        assert!((59..=62).contains(&tried), "{tried}");
        let now = start + Duration::from_secs(tried);
        k.dialed(Kind::Direct, true, now);
        k.added(3, Kind::Direct, Budget::default());
        // then the rest are direct, and the disguised ones go one by one
        let mut links = vec![link(1), link(2), link(3)];
        for s in 1..120 {
            carried += 5000;
            let now = now + Duration::from_secs(s);
            for action in k.plan(&links, carried, now).0 {
                match action {
                    Action::Dial(kind, _) => {
                        assert_eq!(kind, Kind::Direct);
                        k.dialed(kind, true, now);
                        k.added(4 + s, kind, Budget::default());
                        links.push(link(4 + s));
                    }
                    Action::Retire(id) => links.retain(|l| l.id != id),
                }
            }
        }
        assert!(links.iter().all(|l| l.id >= 3), "a disguised link was kept");
        assert_eq!(links.len(), 2);
    }

    #[test]
    fn a_long_lived_link_is_replaced_before_it_goes() {
        let start = Instant::now();
        let mut k = keeper(start, &[(1, Kind::Direct), (2, Kind::Direct)]);
        k.used(start);
        let mut old = link(1);
        old.age = Duration::from_secs(1600);
        let (a, _) = k.plan(&[old.clone(), link(2)], 0, start);
        assert_eq!(a, [Action::Dial(Kind::Direct, Budget::default())]);
        k.dialed(Kind::Direct, true, start);
        k.added(3, Kind::Direct, Budget::default());
        let (a, _) = k.plan(&[old, link(2), link(3)], 0, start);
        assert_eq!(a, [Action::Retire(1)]);
    }
}
