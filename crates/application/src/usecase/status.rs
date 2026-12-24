//! The operational status (ADR 0003): what the scheduler and the trade client know about
//! the budget, read without touching either.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::port::clock::Clock;
use crate::port::status::{BreakerPhase, TradeState, TradeStatus};
use crate::usecase::scheduler::HEADROOM_SHARE;

/// What the scheduler saw on its latest slot that priced a search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Observed {
    /// Every interval's stretch: 1 when the searches fit the public share.
    pub stretch_factor: f64,
    /// Refreshes an hour the active searches ask for at their tiers, unstretched.
    pub demand_per_hour: f64,
    /// Refreshes an hour the public share allows.
    pub share_per_hour: f64,
    /// How long the longest overdue search had waited past its `next_due` at that slot; 0 when none was due.
    pub overdue_s: i64,
    /// Unix seconds.
    pub at: i64,
}

/// The oldest an observation may be and still count as the schedule's state, at least
/// this many seconds (and two slots, when slots are slower than that).
const MIN_FRESH_S: i64 = 120;
/// A search overdue by more than this many slots means the schedule is behind.
const BEHIND_AFTER_SLOTS: i64 = 2;

impl Observed {
    /// The seconds between the scheduler's slots at the share it observed, rounded up.
    fn slot_s(&self) -> i64 {
        let secs = (3_600.0 / self.share_per_hour.max(f64::MIN_POSITIVE)).ceil();
        std::time::Duration::try_from_secs_f64(secs)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(i64::MAX)
    }

    /// Whether the schedule has room to spare at `now`: nothing is stretched, no search
    /// has waited more than about a slot, and the observation is recent. An old one says
    /// nothing, since a held-off or stuck scheduler is not one with room.
    #[must_use]
    pub fn has_slack(&self, now: i64) -> bool {
        let slot = self.slot_s();
        now.saturating_sub(self.at) <= MIN_FRESH_S.max(slot.saturating_mul(2))
            && self.stretch_factor <= 1.0
            && self.overdue_s <= slot.saturating_mul(BEHIND_AFTER_SLOTS)
    }
}

/// Searches sent by slots are remembered for this long, and no more than `MAX_SENT` of them.
const SENT_WINDOW_S: i64 = 3_600;
const MAX_SENT: usize = 10_000;

#[derive(Default)]
struct Reported {
    observed: Option<Observed>,
    /// When slots searched the trade site, oldest first.
    sent: VecDeque<i64>,
    /// The first slot recorded since the report was made: the count of `sent` is only
    /// whole an hour after it. Not persisted, so a restart starts it over.
    first_at: Option<i64>,
}

/// The scheduler's latest figures, shared with whoever serves the status. The scheduler
/// writes it on each slot that prices a search and on each idle one; nothing else does.
#[derive(Default)]
pub struct SchedulerReport {
    attached: AtomicBool,
    reported: Mutex<Reported>,
}

impl SchedulerReport {
    /// Marks a scheduler as the writer, so the status can tell "off" from "not yet run".
    pub(crate) fn attach(&self) {
        self.attached.store(true, Ordering::Relaxed);
    }

    /// `sent`: the slot searched the trade site (it did not find the schedule idle).
    pub(crate) fn record(&self, observed: Observed, sent: bool) {
        let mut r = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        while r
            .sent
            .front()
            .is_some_and(|t| *t <= observed.at - SENT_WINDOW_S)
            || r.sent.len() >= MAX_SENT
        {
            r.sent.pop_front();
        }
        if sent {
            r.sent.push_back(observed.at);
        }
        r.first_at.get_or_insert(observed.at);
        r.observed = Some(observed);
    }

    /// The latest observation, if a slot has recorded one.
    pub(crate) fn latest(&self) -> Option<Observed> {
        self.reported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .observed
    }

    fn read(&self, now: i64) -> (bool, Option<Observed>, u32, Option<i64>) {
        let r = self.reported.lock().unwrap_or_else(PoisonError::into_inner);
        let sent = r.sent.iter().filter(|t| **t > now - SENT_WINDOW_S).count();
        (
            self.attached.load(Ordering::Relaxed),
            r.observed,
            u32::try_from(sent).unwrap_or(u32::MAX),
            r.first_at,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SchedulerState {
    /// A scheduler is configured to run.
    pub running: bool,
    /// 1 when not stretched, and before the scheduler has priced anything.
    pub stretch_factor: f64,
    pub observed: Option<Observed>,
    /// Searches the scheduler's slots sent to the trade site in the last hour.
    pub scheduled_last_hour: u32,
    /// Unix seconds of the first slot recorded since this process started.
    pub watched_since: Option<i64>,
}

impl SchedulerState {
    /// Whether the interactive lane may go past its fixed cap. With no scheduler, or one
    /// that has not published yet, there is no slack to speak of.
    #[must_use]
    pub fn has_slack(&self, now: i64) -> bool {
        self.running && self.observed.is_some_and(|o| o.has_slack(now))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub scheduler: SchedulerState,
    pub trade: TradeState,
    /// Unix seconds the client holds off the site until.
    pub paused_until: Option<i64>,
    /// Unix seconds an open breaker stays open until.
    pub breaker_open_until: Option<i64>,
}

impl Status {
    /// The searches an hour the interactive lane may send now, when the schedule has
    /// slack and the budget is known: what is left of the sustained rate once the
    /// headroom is kept free and the scheduler's own sends are counted. `None` means the
    /// fixed cap alone applies.
    #[must_use]
    pub fn interactive_room(&self, now: i64) -> Option<u32> {
        // A client held off the site has no room: registrations would wait on its queue.
        if self.paused_until.is_some()
            || self.trade.breaker.phase != BreakerPhase::Closed
            || !self.scheduler.has_slack(now)
        {
            return None;
        }
        // The count of the scheduler's sends lives in memory: before a whole hour has been
        // watched, a restart would make the room look larger than it is.
        if (self.scheduler.watched_since).is_none_or(|t| now.saturating_sub(t) < SENT_WINDOW_S) {
            return None;
        }
        let sustained = self
            .trade
            .sustained_per_hour
            .filter(|s| s.is_finite() && *s > 0.0)?;
        let usable = (sustained * (1.0 - HEADROOM_SHARE)).floor();
        let usable = std::time::Duration::try_from_secs_f64(usable)
            .ok()
            .and_then(|d| u32::try_from(d.as_secs()).ok())
            .unwrap_or(u32::MAX);
        Some(usable.saturating_sub(self.scheduler.scheduled_last_hour))
    }
}

/// The inbound port of the status read.
pub trait ReadStatus: Send + Sync {
    fn status(&self) -> Status;
}

pub struct StatusService {
    trade: Arc<dyn TradeStatus>,
    report: Arc<SchedulerReport>,
    clock: Arc<dyn Clock>,
}

impl StatusService {
    #[must_use]
    pub fn new(
        trade: Arc<dyn TradeStatus>,
        report: Arc<SchedulerReport>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            trade,
            report,
            clock,
        }
    }
}

impl ReadStatus for StatusService {
    fn status(&self) -> Status {
        let trade = self.trade.trade_status();
        let (running, observed, scheduled_last_hour, watched_since) =
            self.report.read(self.clock.now());
        let paused_until = trade
            .paused_for
            .map(|d| self.clock.now().saturating_add(ceil_secs(d)));
        Status {
            scheduler: SchedulerState {
                running,
                stretch_factor: observed.map_or(1.0, |o| o.stretch_factor),
                observed,
                scheduled_last_hour,
                watched_since,
            },
            trade,
            paused_until,
            breaker_open_until: trade
                .breaker
                .retry_in
                .map(|d| self.clock.now().saturating_add(ceil_secs(d))),
        }
    }
}

fn ceil_secs(d: std::time::Duration) -> i64 {
    let secs = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    i64::try_from(secs).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::testing::{FixedClock, FixedTradeStatus};

    fn service(trade: TradeState, report: &Arc<SchedulerReport>) -> StatusService {
        StatusService::new(
            Arc::new(FixedTradeStatus(trade)),
            report.clone(),
            Arc::new(FixedClock::at(1_000)),
        )
    }

    #[test]
    fn with_no_scheduler_the_factor_is_one_and_it_says_it_is_off() {
        let status = service(TradeState::default(), &Arc::default()).status();
        assert!(!status.scheduler.running);
        assert!((status.scheduler.stretch_factor - 1.0).abs() < f64::EPSILON);
        assert_eq!(status.paused_until, None);
    }

    #[test]
    fn a_pause_becomes_the_second_it_ends_rounded_up() {
        let trade = TradeState {
            paused_for: Some(Duration::from_millis(41_200)),
            ..TradeState::default()
        };
        let status = service(trade, &Arc::default()).status();
        assert_eq!(status.paused_until, Some(1_042));
    }

    #[test]
    fn the_latest_observation_is_what_is_served() {
        let report = Arc::new(SchedulerReport::default());
        report.attach();
        let observed = Observed {
            stretch_factor: 1.4,
            demand_per_hour: 94.0,
            share_per_hour: 67.0,
            overdue_s: 0,
            at: 990,
        };
        report.record(observed, true);
        let status = service(TradeState::default(), &report).status();
        assert!(status.scheduler.running);
        assert!((status.scheduler.stretch_factor - 1.4).abs() < f64::EPSILON);
        assert_eq!(status.scheduler.observed, Some(observed));
    }

    fn observed(stretch: f64, overdue_s: i64, at: i64) -> Observed {
        Observed {
            stretch_factor: stretch,
            demand_per_hour: 10.0,
            share_per_hour: 90.0, // a 40 s slot
            overdue_s,
            at,
        }
    }

    fn state(running: bool, observed: Option<Observed>) -> SchedulerState {
        SchedulerState {
            running,
            stretch_factor: 1.0,
            observed,
            scheduled_last_hour: 0,
            watched_since: Some(-10_000),
        }
    }

    fn status_of(scheduler: SchedulerState, sustained: Option<f64>) -> Status {
        Status {
            scheduler,
            trade: TradeState {
                sustained_per_hour: sustained,
                ..TradeState::default()
            },
            paused_until: None,
            breaker_open_until: None,
        }
    }

    #[test]
    fn the_room_is_the_sustained_rate_less_headroom_less_the_schedulers_sends() {
        let mut scheduler = state(true, Some(observed(1.0, 0, 1_000)));
        // 90 an hour, 15 percent kept free: 76.
        assert_eq!(
            status_of(scheduler, Some(90.0)).interactive_room(1_000),
            Some(76)
        );
        scheduler.scheduled_last_hour = 67;
        assert_eq!(
            status_of(scheduler, Some(90.0)).interactive_room(1_000),
            Some(9)
        );
        scheduler.scheduled_last_hour = 80;
        assert_eq!(
            status_of(scheduler, Some(90.0)).interactive_room(1_000),
            Some(0)
        );
    }

    #[test]
    fn there_is_no_room_until_a_whole_hour_has_been_watched() {
        let mut scheduler = state(true, Some(observed(1.0, 0, 1_000)));
        scheduler.watched_since = Some(1_000 - 3_599);
        assert_eq!(
            status_of(scheduler, Some(90.0)).interactive_room(1_000),
            None
        );
        scheduler.watched_since = Some(1_000 - 3_600);
        assert_eq!(
            status_of(scheduler, Some(90.0)).interactive_room(1_000),
            Some(76)
        );
        scheduler.watched_since = None;
        assert_eq!(
            status_of(scheduler, Some(90.0)).interactive_room(1_000),
            None
        );
    }

    #[test]
    fn a_held_off_client_has_no_room() {
        let slack = state(true, Some(observed(1.0, 0, 1_000)));
        let mut status = status_of(slack, Some(90.0));
        status.paused_until = Some(1_300);
        assert_eq!(status.interactive_room(1_000), None);
    }

    #[test]
    fn a_client_with_a_tripped_breaker_has_no_room() {
        let slack = state(true, Some(observed(1.0, 0, 1_000)));
        let mut status = status_of(slack, Some(90.0));
        assert!(status.interactive_room(1_000).is_some());
        status.trade.breaker.phase = BreakerPhase::HalfOpen;
        assert_eq!(status.interactive_room(1_000), None);
    }

    #[test]
    fn there_is_no_room_figure_without_slack_or_a_known_budget() {
        let slack = state(true, Some(observed(1.0, 0, 1_000)));
        assert_eq!(status_of(slack, None).interactive_room(1_000), None);
        assert_eq!(
            status_of(slack, Some(f64::NAN)).interactive_room(1_000),
            None
        );
        let behind = state(true, Some(observed(1.0, 500, 1_000)));
        assert_eq!(status_of(behind, Some(90.0)).interactive_room(1_000), None);
        assert_eq!(
            status_of(state(false, None), Some(90.0)).interactive_room(1_000),
            None
        );
    }

    #[test]
    fn the_report_counts_sends_in_the_last_hour_only() {
        let report = SchedulerReport::default();
        report.attach();
        report.record(observed(1.0, 0, 100), true);
        report.record(observed(1.0, 0, 200), false);
        report.record(observed(1.0, 0, 300), true);
        assert_eq!(report.read(300).2, 2);
        assert_eq!(report.read(3_750).2, 1);
        assert_eq!(report.read(3_900).2, 0);
    }

    #[test]
    fn a_schedule_on_time_and_unstretched_has_slack() {
        let s = state(true, Some(observed(1.0, 30, 1_000)));
        assert!(s.has_slack(1_100));
    }

    #[test]
    fn a_stretched_or_backlogged_schedule_has_none() {
        assert!(!state(true, Some(observed(1.2, 0, 1_000))).has_slack(1_000));
        assert!(!state(true, Some(observed(1.0, 81, 1_000))).has_slack(1_000));
        assert!(state(true, Some(observed(1.0, 80, 1_000))).has_slack(1_000));
    }

    #[test]
    fn no_scheduler_and_no_observation_mean_no_slack() {
        assert!(!state(false, None).has_slack(0));
        assert!(!state(true, None).has_slack(0));
        assert!(!state(false, Some(observed(1.0, 0, 0))).has_slack(0));
    }

    #[test]
    fn a_stale_observation_has_none() {
        let s = state(true, Some(observed(1.0, 0, 1_000)));
        assert!(s.has_slack(1_120));
        assert!(!s.has_slack(1_121));
    }
}
