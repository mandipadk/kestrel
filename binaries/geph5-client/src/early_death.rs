use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use rand::Rng;

use crate::client::CtxField;

pub(crate) static EARLY_DEATHS: CtxField<EarlyDeathTracker> = |_| EarlyDeathTracker::default();

const HEALTHY_LIFETIME: Duration = Duration::from_secs(5 * 60);
const COALESCE_WINDOW: Duration = Duration::from_secs(10);
const DECAY_WINDOW: Duration = Duration::from_secs(15 * 60);

struct EndpointHistory {
    count: u8,
    last_recorded: Instant,
}

#[derive(Default)]
pub(crate) struct EarlyDeathTracker {
    entries: Mutex<HashMap<SocketAddr, EndpointHistory>>,
}

impl EarlyDeathTracker {
    pub(crate) fn record(&self, addr: SocketAddr, lifetime: Duration) {
        self.record_at(addr, lifetime, Instant::now());
    }

    /// Forgets every penalty (the network changed: old deaths say nothing).
    pub(crate) fn clear(&self) {
        self.entries.lock().clear();
    }

    pub(crate) fn record_healthy(&self, addr: SocketAddr) {
        self.entries.lock().remove(&addr);
    }

    pub(crate) fn record_at(&self, addr: SocketAddr, lifetime: Duration, now: Instant) {
        if lifetime >= HEALTHY_LIFETIME {
            self.entries.lock().remove(&addr);
            return;
        }
        let mut entries = self.entries.lock();
        match entries.get_mut(&addr) {
            Some(history) => {
                let since_last = now.saturating_duration_since(history.last_recorded);
                if since_last < COALESCE_WINDOW {
                    tracing::debug!(
                        %addr,
                        ?lifetime,
                        count = history.count,
                        "coalesced simultaneous early connection death"
                    );
                    return;
                }
                if since_last >= DECAY_WINDOW {
                    history.count = 1;
                } else {
                    history.count = history.count.saturating_add(1);
                }
                history.last_recorded = now;
                tracing::debug!(
                    %addr,
                    ?lifetime,
                    count = history.count,
                    "recorded early connection death"
                );
            }
            None => {
                entries.insert(
                    addr,
                    EndpointHistory {
                        count: 1,
                        last_recorded: now,
                    },
                );
                tracing::debug!(%addr, ?lifetime, count = 1, "recorded early connection death");
            }
        }
    }

    pub(crate) fn is_penalized(&self, addr: SocketAddr) -> bool {
        self.is_penalized_at(addr, Instant::now())
    }

    fn is_penalized_at(&self, addr: SocketAddr, now: Instant) -> bool {
        self.entries.lock().get(&addr).is_some_and(|history| {
            history.count > 2 && now.saturating_duration_since(history.last_recorded) < DECAY_WINDOW
        })
    }

    pub(crate) fn delay(&self, addr: SocketAddr) -> Option<Duration> {
        self.is_penalized(addr)
            .then(|| Duration::from_millis(rand::rng().random_range(1000..=2000)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_third_short_lived_connection_penalizes_its_endpoint() {
        let tracker = EarlyDeathTracker::default();
        let addr = SocketAddr::from(([127, 0, 0, 1], 443));
        let t0 = Instant::now();
        tracker.record_at(addr, Duration::from_secs(300), t0);
        for i in 0..2 {
            let now = t0 + Duration::from_secs(30 * (i + 1));
            tracker.record_at(addr, Duration::from_millis(299_999), now);
            assert!(!tracker.is_penalized_at(addr, now));
        }
        let t3 = t0 + Duration::from_secs(90);
        tracker.record_at(addr, Duration::ZERO, t3);
        assert!(tracker.is_penalized_at(addr, t3));
        assert!((1000..=2000).contains(&tracker.delay(addr).unwrap().as_millis()));
        assert!(tracker.delay(SocketAddr::new(addr.ip(), 444)).is_none());
    }

    #[test]
    fn simultaneous_deaths_coalesce_into_single_strike() {
        let tracker = EarlyDeathTracker::default();
        let addr = SocketAddr::from(([127, 0, 0, 1], 443));
        let t0 = Instant::now();
        for ms in [0, 50, 200, 1_000, 5_000] {
            tracker.record_at(addr, Duration::from_secs(5), t0 + Duration::from_millis(ms));
        }
        assert!(!tracker.is_penalized_at(addr, t0 + Duration::from_secs(6)));
    }

    #[test]
    fn healthy_connection_and_decay_clear_penalty() {
        let tracker = EarlyDeathTracker::default();
        let addr = SocketAddr::from(([127, 0, 0, 1], 443));
        let t0 = Instant::now();
        for i in 0..3 {
            tracker.record_at(addr, Duration::from_secs(1), t0 + Duration::from_secs(20 * i));
        }
        assert!(tracker.is_penalized_at(addr, t0 + Duration::from_secs(50)));
        // Decays after DECAY_WINDOW
        assert!(!tracker.is_penalized_at(addr, t0 + Duration::from_secs(40) + DECAY_WINDOW));
        // Healthy lifetime clears immediately
        tracker.record_at(addr, HEALTHY_LIFETIME, t0 + Duration::from_secs(55));
        assert!(!tracker.is_penalized_at(addr, t0 + Duration::from_secs(55)));
    }
}
