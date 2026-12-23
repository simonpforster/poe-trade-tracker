//! Registration limits per client and overall, and the interactive lane's cap
//! (ADR 0003). In memory: a restart forgets them, which only loosens them briefly.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use poe_trade_tracker_application::port::demand::ClientKey;

use crate::config::ApiConfig;

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
/// Views of dormant searches one client may have counted an hour (ADR 0003).
const WAKES_PER_CLIENT_HOUR: usize = 10;
/// Clients tracked at once. A flood of distinct addresses evicts the oldest, so memory
/// and the work under the lock stay bounded.
const MAX_CLIENTS: usize = 10_000;
/// Idle clients are swept this often, not on every call.
const SWEEP_EVERY: i64 = 60;

/// Timestamps per client within a window, bounded in clients and in work per call.
struct PerClient {
    window: i64,
    times: HashMap<ClientKey, VecDeque<i64>>,
    /// Clients in the order they were first seen; may hold swept ones.
    order: VecDeque<ClientKey>,
    next_sweep: i64,
}

impl PerClient {
    fn new(window: i64) -> Self {
        Self {
            window,
            times: HashMap::new(),
            order: VecDeque::new(),
            next_sweep: 0,
        }
    }

    /// The client's timestamps, dropping the ones that left the window.
    fn of(&mut self, client: ClientKey, now: i64) -> &mut VecDeque<i64> {
        if now >= self.next_sweep {
            let cutoff = now - self.window;
            self.times
                .retain(|_, t| t.back().is_some_and(|last| *last > cutoff));
            let times = &self.times;
            self.order.retain(|c| times.contains_key(c));
            self.next_sweep = now + SWEEP_EVERY;
        }
        if !self.times.contains_key(&client) {
            while self.times.len() >= MAX_CLIENTS {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.times.remove(&oldest);
            }
            self.order.push_back(client.clone());
        }
        let own = self.times.entry(client).or_default();
        drop_before(own, now - self.window);
        own
    }
}

struct Windows {
    /// New-search registrations by client, within the last day.
    per_client: PerClient,
    global: VecDeque<i64>,
    interactive: VecDeque<i64>,
    /// Views of dormant searches, which wake them, within the last hour.
    wakes: PerClient,
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            per_client: PerClient::new(DAY),
            global: VecDeque::new(),
            interactive: VecDeque::new(),
            wakes: PerClient::new(HOUR),
        }
    }
}

/// The interactive lane's use in the last hour against its two limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractiveUse {
    pub used: u32,
    pub cap: u32,
    pub burst: u32,
}

pub struct Limits {
    per_client_hour: u32,
    per_client_day: u32,
    global_hour: u32,
    interactive_hour: u32,
    interactive_burst_hour: u32,
    windows: Mutex<Windows>,
}

/// When the limit that refused will have room, in seconds.
fn wait_for(times: &VecDeque<i64>, limit: u32, window: i64, now: i64) -> Option<u64> {
    // A limit of 0 would index past the end; treat it as 1.
    let limit = (limit as usize).max(1);
    let in_window = times.iter().filter(|t| **t > now - window).count();
    if in_window < limit {
        return None;
    }
    // The (limit)th newest entry leaving the window frees one place.
    let blocking = times[times.len() - limit];
    Some(u64::try_from((blocking + window - now).max(1)).unwrap_or(1))
}

fn drop_before(times: &mut VecDeque<i64>, cutoff: i64) {
    while times.front().is_some_and(|t| *t <= cutoff) {
        times.pop_front();
    }
}

impl Limits {
    #[must_use]
    pub fn new(config: &ApiConfig) -> Self {
        Self {
            per_client_hour: config.register_per_ip_hour,
            per_client_day: config.register_per_ip_day,
            global_hour: config.register_global_hour,
            interactive_hour: config.interactive_per_hour,
            interactive_burst_hour: config
                .interactive_burst_per_hour
                .max(config.interactive_per_hour),
            windows: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Windows> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take a place for a new search, or say how many seconds until there is one.
    ///
    /// # Errors
    ///
    /// Returns the seconds to wait when a limit is reached.
    pub fn reserve_registration(&self, client: ClientKey, now: i64) -> Result<(), u64> {
        let mut w = self.lock();
        drop_before(&mut w.global, now - HOUR);
        let own = w.per_client.of(client.clone(), now);
        let wait = [
            wait_for(own, self.per_client_hour, HOUR, now),
            wait_for(own, self.per_client_day, DAY, now),
        ]
        .into_iter()
        .flatten()
        .chain(wait_for(&w.global, self.global_hour, HOUR, now))
        .max();
        if let Some(wait) = wait {
            return Err(wait);
        }
        w.per_client.of(client, now).push_back(now);
        w.global.push_back(now);
        Ok(())
    }

    /// Whether this client's view of a dormant search may count (and wake it).
    pub fn take_wake(&self, client: &ClientKey, now: i64) -> bool {
        let mut w = self.lock();
        let own = w.wakes.of(client.clone(), now);
        if own.len() >= WAKES_PER_CLIENT_HOUR {
            return false;
        }
        own.push_back(now);
        true
    }

    /// Give the place back: the search turned out to be tracked already.
    pub fn refund_registration(&self, client: &ClientKey, now: i64) {
        let mut w = self.lock();
        if let Some(own) = w.per_client.times.get_mut(client)
            && let Some(i) = own.iter().rposition(|t| *t == now)
        {
            own.remove(i);
        }
        // Same-second entries are alike; another client's may go, which loosens the breaker by one.
        if let Some(i) = w.global.iter().rposition(|t| *t == now) {
            w.global.remove(i);
        }
    }

    /// First snapshots taken in the last hour, the cap an hour, and the burst ceiling.
    pub fn interactive_use(&self, now: i64) -> InteractiveUse {
        let mut w = self.lock();
        drop_before(&mut w.interactive, now - HOUR);
        InteractiveUse {
            used: u32::try_from(w.interactive.len()).unwrap_or(u32::MAX),
            cap: self.interactive_hour,
            burst: self.interactive_burst_hour,
        }
    }

    /// Whether a first snapshot may go through the interactive lane now. The fixed cap
    /// holds unless the schedule has `slack`, which lifts it to the burst ceiling: the
    /// ceiling keeps a burst from spending the 6 hour window, whatever the slack says.
    pub fn take_interactive(&self, now: i64, slack: bool) -> bool {
        let mut w = self.lock();
        drop_before(&mut w.interactive, now - HOUR);
        let limit = if slack {
            self.interactive_burst_hour
        } else {
            self.interactive_hour
        };
        if w.interactive.len() >= limit as usize {
            return false;
        }
        w.interactive.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(hour: u32, day: u32, global: u32, interactive: u32) -> Limits {
        Limits {
            per_client_hour: hour,
            per_client_day: day,
            global_hour: global,
            interactive_hour: interactive,
            interactive_burst_hour: interactive * 2,
            windows: Mutex::default(),
        }
    }

    fn client(n: u8) -> ClientKey {
        ClientKey::from_ip([192, 0, 2, n].into())
    }

    #[test]
    fn the_hourly_limit_refuses_with_a_wait_and_then_frees() {
        let l = limits(2, 100, 100, 9);
        assert!(l.reserve_registration(client(1), 1_000).is_ok());
        assert!(l.reserve_registration(client(1), 1_100).is_ok());
        assert_eq!(l.reserve_registration(client(1), 1_200), Err(3_400));
        assert!(l.reserve_registration(client(2), 1_200).is_ok());
        assert!(l.reserve_registration(client(1), 1_000 + HOUR).is_ok());
    }

    #[test]
    fn the_daily_limit_outlasts_the_hourly_one() {
        let l = limits(10, 3, 100, 9);
        for t in 0..3 {
            assert!(l.reserve_registration(client(1), t * HOUR).is_ok());
        }
        assert_eq!(
            l.reserve_registration(client(1), 3 * HOUR),
            Err(DAY as u64 - 3 * HOUR as u64)
        );
    }

    #[test]
    fn the_global_breaker_counts_every_client() {
        let l = limits(10, 10, 2, 9);
        assert!(l.reserve_registration(client(1), 0).is_ok());
        assert!(l.reserve_registration(client(2), 1).is_ok());
        assert!(l.reserve_registration(client(3), 2).is_err());
    }

    #[test]
    fn interactive_use_counts_the_last_hour_only() {
        let l = limits(1, 1, 1, 2);
        let use_at = |l: &Limits, t| {
            let u = l.interactive_use(t);
            (u.used, u.cap, u.burst)
        };
        assert_eq!(use_at(&l, 0), (0, 2, 4));
        assert!(l.take_interactive(10, false));
        assert!(l.take_interactive(20, false));
        assert!(!l.take_interactive(30, false));
        assert_eq!(use_at(&l, 30), (2, 2, 4));
        assert_eq!(use_at(&l, HOUR + 15), (1, 2, 4));
    }

    #[test]
    fn a_refund_gives_the_place_back() {
        let l = limits(1, 1, 1, 9);
        assert!(l.reserve_registration(client(1), 5).is_ok());
        l.refund_registration(&client(1), 5);
        assert!(l.reserve_registration(client(1), 6).is_ok());
    }

    #[test]
    fn a_client_wakes_ten_dormant_searches_an_hour() {
        let l = limits(1, 1, 1, 1);
        for t in 0..10 {
            assert!(l.take_wake(&client(1), t));
        }
        assert!(!l.take_wake(&client(1), 11));
        assert!(l.take_wake(&client(2), 11));
        assert!(l.take_wake(&client(1), HOUR + 1));
    }

    #[test]
    fn a_flood_of_distinct_clients_stays_bounded() {
        let l = limits(1_000, 1_000, u32::MAX, 9);
        for n in 0..(3 * u32::try_from(MAX_CLIENTS).unwrap()) {
            let key = ClientKey::from_ip(std::net::Ipv4Addr::from(n).into());
            let _ = l.reserve_registration(key.clone(), i64::from(n % 50));
            l.take_wake(&key, i64::from(n % 50));
        }
        let w = l.lock();
        assert!(w.per_client.times.len() <= MAX_CLIENTS);
        assert!(w.wakes.times.len() <= MAX_CLIENTS);
        assert!(w.per_client.order.len() <= MAX_CLIENTS + 1);
    }

    #[test]
    fn idle_clients_are_swept() {
        let l = limits(10, 10, 100, 9);
        for n in 0..100 {
            assert!(l.reserve_registration(client(n), 0).is_ok());
        }
        assert!(l.reserve_registration(client(200), 2 * DAY).is_ok());
        assert_eq!(l.lock().per_client.times.len(), 1);
    }

    #[test]
    fn a_zero_limit_refuses_instead_of_panicking() {
        let l = limits(0, 0, 0, 0);
        assert!(l.reserve_registration(client(1), 0).is_ok());
        assert!(l.reserve_registration(client(1), 1).is_err());
    }

    #[test]
    fn the_interactive_lane_has_a_cap_an_hour() {
        let l = limits(1, 1, 1, 2);
        assert!(l.take_interactive(0, false));
        assert!(l.take_interactive(10, false));
        assert!(!l.take_interactive(20, false));
        assert!(l.take_interactive(HOUR + 1, false));
    }

    #[test]
    fn slack_lifts_the_cap_to_the_burst_ceiling_and_no_further() {
        let l = limits(1, 1, 1, 2); // cap 2, ceiling 4
        for t in 0..4 {
            assert!(l.take_interactive(t, true), "{t}");
        }
        assert!(!l.take_interactive(5, true), "the ceiling holds with slack");
        assert!(!l.take_interactive(6, false));
    }

    #[test]
    fn once_behind_the_cap_applies_to_what_a_burst_already_took() {
        let l = limits(1, 1, 1, 2);
        for t in 0..3 {
            assert!(l.take_interactive(t, true));
        }
        assert!(!l.take_interactive(10, false), "3 taken is over a cap of 2");
        assert!(l.take_interactive(HOUR + 2, false), "the burst aged out");
    }

    #[test]
    fn a_ceiling_under_the_cap_is_raised_to_it() {
        let config = ApiConfig {
            interactive_per_hour: 9,
            interactive_burst_per_hour: 3,
            ..crate::config::AppConfig::default().api
        };
        assert_eq!(Limits::new(&config).interactive_use(0).burst, 9);
    }
}
