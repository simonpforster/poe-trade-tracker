//! Registration limits per client and overall, and the interactive lane's cap
//! (ADR 0003). In memory: a restart forgets them, which only loosens them briefly.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use poe_trade_tracker_application::port::demand::ClientKey;

use crate::config::ApiConfig;

const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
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
}

impl Default for Windows {
    fn default() -> Self {
        Self {
            per_client: PerClient::new(DAY),
            global: VecDeque::new(),
            interactive: VecDeque::new(),
        }
    }
}

/// The interactive lane's use in the last hour against its fixed cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractiveUse {
    pub used: u32,
    pub cap: u32,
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

    /// First snapshots taken in the last hour and the fixed cap.
    pub fn interactive_use(&self, now: i64) -> InteractiveUse {
        let mut w = self.lock();
        drop_before(&mut w.interactive, now - HOUR);
        InteractiveUse {
            used: u32::try_from(w.interactive.len()).unwrap_or(u32::MAX),
            cap: self.interactive_hour,
        }
    }

    /// Give the place back: the first snapshot was never sent to the trade site.
    pub fn refund_interactive(&self, now: i64) {
        let mut w = self.lock();
        if let Some(i) = w.interactive.iter().rposition(|t| *t == now) {
            w.interactive.remove(i);
        }
    }

    /// Whether a first snapshot may go through the interactive lane now. The fixed cap
    /// always holds; `room`, when the schedule has slack, is the most the lane may send an
    /// hour (what the scheduler leaves of the budget, with the headroom kept) and lifts
    /// the limit if it is higher.
    pub fn take_interactive(&self, now: i64, room: Option<u32>) -> bool {
        let mut w = self.lock();
        drop_before(&mut w.interactive, now - HOUR);
        let limit = self.interactive_hour.max(room.unwrap_or(0));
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
            (u.used, u.cap)
        };
        assert_eq!(use_at(&l, 0), (0, 2));
        assert!(l.take_interactive(10, None));
        assert!(l.take_interactive(20, None));
        assert!(!l.take_interactive(30, None));
        assert_eq!(use_at(&l, 30), (2, 2));
        assert_eq!(use_at(&l, HOUR + 15), (1, 2));
    }

    #[test]
    fn a_refund_gives_the_place_back() {
        let l = limits(1, 1, 1, 9);
        assert!(l.reserve_registration(client(1), 5).is_ok());
        l.refund_registration(&client(1), 5);
        assert!(l.reserve_registration(client(1), 6).is_ok());
    }

    #[test]
    fn a_flood_of_distinct_clients_stays_bounded() {
        let l = limits(1_000, 1_000, u32::MAX, 9);
        for n in 0..(3 * u32::try_from(MAX_CLIENTS).unwrap()) {
            let key = ClientKey::from_ip(std::net::Ipv4Addr::from(n).into());
            let _ = l.reserve_registration(key.clone(), i64::from(n % 50));
        }
        let w = l.lock();
        assert!(w.per_client.times.len() <= MAX_CLIENTS);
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
        assert!(l.take_interactive(0, None));
        assert!(l.take_interactive(10, None));
        assert!(!l.take_interactive(20, None));
        assert!(l.take_interactive(HOUR + 1, None));
    }

    #[test]
    fn a_refunded_place_can_be_taken_again() {
        let l = limits(1, 1, 1, 1);
        assert!(l.take_interactive(5, None));
        assert!(!l.take_interactive(6, None));
        l.refund_interactive(5);
        assert!(l.take_interactive(6, None));
    }

    #[test]
    fn room_lifts_the_cap_and_no_further() {
        let l = limits(1, 1, 1, 2);
        for t in 0..4 {
            assert!(l.take_interactive(t, Some(4)), "{t}");
        }
        assert!(!l.take_interactive(5, Some(4)), "the room is spent");
        assert!(!l.take_interactive(6, None), "no slack: the cap");
    }

    #[test]
    fn room_under_the_cap_does_not_lower_it() {
        let l = limits(1, 1, 1, 2);
        assert!(l.take_interactive(0, Some(0)));
        assert!(l.take_interactive(1, Some(0)));
        assert!(!l.take_interactive(2, Some(0)));
    }

    #[test]
    fn once_behind_the_cap_applies_to_what_a_burst_already_took() {
        let l = limits(1, 1, 1, 2);
        for t in 0..3 {
            assert!(l.take_interactive(t, Some(10)));
        }
        assert!(!l.take_interactive(10, None), "3 taken is over a cap of 2");
        assert!(l.take_interactive(HOUR + 2, None), "the burst aged out");
    }

    fn client_n(n: usize) -> ClientKey {
        ClientKey::from_ip(std::net::Ipv4Addr::from(u32::try_from(n).unwrap()).into())
    }

    #[test]
    fn a_client_whose_last_time_is_a_whole_window_old_is_swept() {
        let mut p = PerClient::new(100);
        p.of(client(1), 0).push_back(0);
        p.of(client(2), 100).push_back(100);
        assert_eq!(p.times.len(), 1);
    }

    #[test]
    fn idle_clients_are_swept_every_sweep_interval_not_every_call() {
        let mut p = PerClient::new(5);
        p.of(client(1), 0).push_back(0);
        p.of(client(2), 10).push_back(10);
        assert_eq!(p.times.len(), 2, "no sweep yet");
        p.of(client(3), 10 + SWEEP_EVERY)
            .push_back(10 + SWEEP_EVERY);
        assert_eq!(p.times.len(), 1, "swept");
    }

    #[test]
    fn a_flood_of_new_clients_evicts_the_oldest() {
        let mut p = PerClient::new(DAY);
        for n in 0..MAX_CLIENTS {
            p.of(client_n(n), 0).push_back(0);
        }
        assert_eq!(p.times.len(), MAX_CLIENTS);
        p.of(client_n(MAX_CLIENTS), 1).push_back(1);
        assert_eq!(p.times.len(), MAX_CLIENTS);
        assert!(!p.times.contains_key(&client_n(0)), "the oldest went");
        assert!(p.times.contains_key(&client_n(MAX_CLIENTS)));
        p.of(client_n(1), 2);
        assert_eq!(p.times.len(), MAX_CLIENTS, "a known client evicts nobody");
    }
}
