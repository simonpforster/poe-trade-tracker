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
/// Idle clients are dropped when the map grows past this.
const PURGE_AT: usize = 4_096;

#[derive(Default)]
struct Windows {
    /// New-search registrations by client, within the last day, oldest first.
    per_client: HashMap<ClientKey, VecDeque<i64>>,
    global: VecDeque<i64>,
    interactive: VecDeque<i64>,
    /// Views of dormant searches, which wake them, by client within the last hour.
    wakes: HashMap<ClientKey, VecDeque<i64>>,
}

pub struct Limits {
    per_client_hour: u32,
    per_client_day: u32,
    global_hour: u32,
    interactive_hour: u32,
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
        if w.per_client.len() > PURGE_AT {
            w.per_client
                .retain(|_, t| t.back().is_some_and(|t| *t > now - DAY));
        }
        drop_before(&mut w.global, now - HOUR);
        let own = w.per_client.entry(client).or_default();
        drop_before(own, now - DAY);
        let wait = [
            wait_for(own, self.per_client_hour, HOUR, now),
            wait_for(own, self.per_client_day, DAY, now),
            wait_for(&w.global, self.global_hour, HOUR, now),
        ]
        .into_iter()
        .flatten()
        .max();
        if let Some(wait) = wait {
            return Err(wait);
        }
        w.per_client.entry(client).or_default().push_back(now);
        w.global.push_back(now);
        Ok(())
    }

    /// Whether this client's view of a dormant search may count (and wake it).
    pub fn take_wake(&self, client: ClientKey, now: i64) -> bool {
        let mut w = self.lock();
        if w.wakes.len() > PURGE_AT {
            w.wakes
                .retain(|_, t| t.back().is_some_and(|t| *t > now - HOUR));
        }
        let own = w.wakes.entry(client).or_default();
        drop_before(own, now - HOUR);
        if own.len() >= WAKES_PER_CLIENT_HOUR {
            return false;
        }
        own.push_back(now);
        true
    }

    /// Give the place back: the search turned out to be tracked already.
    pub fn refund_registration(&self, client: ClientKey, now: i64) {
        let mut w = self.lock();
        if let Some(own) = w.per_client.get_mut(&client)
            && let Some(i) = own.iter().rposition(|t| *t == now)
        {
            own.remove(i);
        }
        // Same-second entries are alike; another client's may go, which loosens the breaker by one.
        if let Some(i) = w.global.iter().rposition(|t| *t == now) {
            w.global.remove(i);
        }
    }

    /// Whether a first snapshot may go through the interactive lane now.
    pub fn take_interactive(&self, now: i64) -> bool {
        let mut w = self.lock();
        drop_before(&mut w.interactive, now - HOUR);
        if w.interactive.len() >= self.interactive_hour as usize {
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
    fn a_refund_gives_the_place_back() {
        let l = limits(1, 1, 1, 9);
        assert!(l.reserve_registration(client(1), 5).is_ok());
        l.refund_registration(client(1), 5);
        assert!(l.reserve_registration(client(1), 6).is_ok());
    }

    #[test]
    fn a_client_wakes_ten_dormant_searches_an_hour() {
        let l = limits(1, 1, 1, 1);
        for t in 0..10 {
            assert!(l.take_wake(client(1), t));
        }
        assert!(!l.take_wake(client(1), 11));
        assert!(l.take_wake(client(2), 11));
        assert!(l.take_wake(client(1), HOUR + 1));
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
        assert!(l.take_interactive(0));
        assert!(l.take_interactive(10));
        assert!(!l.take_interactive(20));
        assert!(l.take_interactive(HOUR + 1));
    }
}
