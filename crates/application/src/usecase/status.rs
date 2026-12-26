//! The operational status (ADR 0003): what the scheduler and the trade client know about
//! the schedule's lag and the budget, read without touching either.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::port::clock::Clock;
use crate::port::status::{BreakerPhase, TradeState, TradeStatus};
use crate::usecase::scheduler::HEADROOM_SHARE;

/// What the scheduler saw on its latest slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    /// Searches due at that slot.
    pub due_now: u64,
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
    /// Whether the schedule has room to spare at `now`, with the trade client's slot (the
    /// seconds between sends at its sustained rate): no search has waited more than about a
    /// slot, and the observation is recent. An old one says nothing, since a held-off or
    /// stuck scheduler is not one with room.
    #[must_use]
    pub fn has_slack(&self, now: i64, slot_s: i64) -> bool {
        now.saturating_sub(self.at) <= MIN_FRESH_S.max(slot_s.saturating_mul(2))
            && self.overdue_s <= slot_s.saturating_mul(BEHIND_AFTER_SLOTS)
    }
}

/// The seconds between sends at `sustained` searches an hour, rounded up.
fn slot_s(sustained: f64) -> i64 {
    let secs = (3_600.0 / sustained).ceil();
    std::time::Duration::try_from_secs_f64(secs)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(i64::MAX)
}

/// The scheduler's latest figures, shared with whoever serves the status. The scheduler
/// writes it on each slot that prices a search and on each idle one; nothing else does.
#[derive(Default)]
pub struct SchedulerReport {
    attached: AtomicBool,
    observed: Mutex<Option<Observed>>,
}

impl SchedulerReport {
    /// Marks a scheduler as the writer, so the status can tell "off" from "not yet run".
    pub(crate) fn attach(&self) {
        self.attached.store(true, Ordering::Relaxed);
    }

    pub(crate) fn record(&self, observed: Observed) {
        *self.observed.lock().unwrap_or_else(PoisonError::into_inner) = Some(observed);
    }

    fn read(&self) -> (bool, Option<Observed>) {
        (
            self.attached.load(Ordering::Relaxed),
            *self.observed.lock().unwrap_or_else(PoisonError::into_inner),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerState {
    /// A scheduler is configured to run.
    pub running: bool,
    pub observed: Option<Observed>,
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
    /// headroom is kept free and the background sends are counted. `None` means the
    /// fixed cap alone applies.
    #[must_use]
    pub fn interactive_room(&self, now: i64) -> Option<u32> {
        // A client held off the site has no room: registrations would wait on its queue.
        if self.paused_until.is_some() || self.trade.breaker.phase != BreakerPhase::Closed {
            return None;
        }
        let sustained = self
            .trade
            .sustained_per_hour
            .filter(|s| s.is_finite() && *s > 0.0)?;
        let slack = self.scheduler.running
            && self
                .scheduler
                .observed
                .is_some_and(|o| o.has_slack(now, slot_s(sustained)));
        // The count of background sends lives in memory: before a whole hour has been
        // watched, a restart would make the room look larger than it is.
        if !slack || !self.trade.sent_history_complete {
            return None;
        }
        let usable = (sustained * (1.0 - HEADROOM_SHARE)).floor();
        let usable = std::time::Duration::try_from_secs_f64(usable)
            .ok()
            .and_then(|d| u32::try_from(d.as_secs()).ok())
            .unwrap_or(u32::MAX);
        Some(usable.saturating_sub(self.trade.background_sent_last_hour))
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
        let (running, observed) = self.report.read();
        let paused_until = trade
            .paused_for
            .map(|d| self.clock.now().saturating_add(ceil_secs(d)));
        Status {
            scheduler: SchedulerState { running, observed },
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
    fn with_no_scheduler_it_says_it_is_off() {
        let status = service(TradeState::default(), &Arc::default()).status();
        assert!(!status.scheduler.running);
        assert_eq!(status.scheduler.observed, None);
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
        let seen = observed(3, 990);
        report.record(Observed { due_now: 1, ..seen });
        report.record(seen);
        let status = service(TradeState::default(), &report).status();
        assert!(status.scheduler.running);
        assert_eq!(status.scheduler.observed, Some(seen));
    }

    fn observed(overdue_s: i64, at: i64) -> Observed {
        Observed {
            due_now: 2,
            overdue_s,
            at,
        }
    }

    fn state(running: bool, observed: Option<Observed>) -> SchedulerState {
        SchedulerState { running, observed }
    }

    /// 90 an hour is a 40 s slot.
    fn status_of(scheduler: SchedulerState, sustained: Option<f64>, sent: u32) -> Status {
        Status {
            scheduler,
            trade: TradeState {
                sustained_per_hour: sustained,
                background_sent_last_hour: sent,
                sent_history_complete: true,
                ..TradeState::default()
            },
            paused_until: None,
            breaker_open_until: None,
        }
    }

    #[test]
    fn the_room_is_the_sustained_rate_less_headroom_less_the_background_sends() {
        let scheduler = state(true, Some(observed(0, 1_000)));
        // 90 an hour, 15 percent kept free: 76.
        let room = |sent| status_of(scheduler, Some(90.0), sent).interactive_room(1_000);
        assert_eq!(room(0), Some(76));
        assert_eq!(room(67), Some(9));
        assert_eq!(room(80), Some(0));
    }

    #[test]
    fn there_is_no_room_until_a_whole_hour_has_been_watched() {
        let scheduler = state(true, Some(observed(0, 1_000)));
        let mut status = status_of(scheduler, Some(90.0), 0);
        status.trade.sent_history_complete = false;
        assert_eq!(status.interactive_room(1_000), None);
    }

    #[test]
    fn a_held_off_client_has_no_room() {
        let slack = state(true, Some(observed(0, 1_000)));
        let mut status = status_of(slack, Some(90.0), 0);
        status.paused_until = Some(1_300);
        assert_eq!(status.interactive_room(1_000), None);
    }

    #[test]
    fn a_client_with_a_tripped_breaker_has_no_room() {
        let slack = state(true, Some(observed(0, 1_000)));
        let mut status = status_of(slack, Some(90.0), 0);
        assert!(status.interactive_room(1_000).is_some());
        status.trade.breaker.phase = BreakerPhase::HalfOpen;
        assert_eq!(status.interactive_room(1_000), None);
    }

    #[test]
    fn there_is_no_room_figure_without_slack_or_a_known_budget() {
        let slack = state(true, Some(observed(0, 1_000)));
        assert_eq!(status_of(slack, None, 0).interactive_room(1_000), None);
        assert_eq!(
            status_of(slack, Some(f64::NAN), 0).interactive_room(1_000),
            None
        );
        let behind = state(true, Some(observed(500, 1_000)));
        assert_eq!(
            status_of(behind, Some(90.0), 0).interactive_room(1_000),
            None
        );
        assert_eq!(
            status_of(state(false, None), Some(90.0), 0).interactive_room(1_000),
            None
        );
    }

    #[test]
    fn a_schedule_on_time_has_slack_and_one_behind_by_over_two_slots_has_none() {
        assert!(observed(30, 1_000).has_slack(1_100, 40));
        assert!(observed(80, 1_000).has_slack(1_000, 40));
        assert!(!observed(81, 1_000).has_slack(1_000, 40));
    }

    #[test]
    fn a_stale_observation_has_none() {
        let o = observed(0, 1_000);
        assert!(o.has_slack(1_120, 40));
        assert!(!o.has_slack(1_121, 40));
    }

    #[test]
    fn a_scheduler_that_is_off_leaves_no_room_whatever_it_last_saw() {
        let off = state(false, Some(observed(0, 1_000)));
        assert_eq!(status_of(off, Some(90.0), 0).interactive_room(1_000), None);
    }

    #[test]
    fn a_budget_of_zero_has_no_room() {
        let slack = state(true, Some(observed(0, 1_000)));
        assert_eq!(status_of(slack, Some(0.0), 0).interactive_room(1_000), None);
    }

    #[test]
    fn a_slot_is_the_hour_over_the_rate_rounded_up() {
        assert_eq!(slot_s(2.0), 1_800);
        assert_eq!(slot_s(90.0), 40);
        assert_eq!(slot_s(1_500.0), 3, "2.4 s rounds up");
        assert_eq!(slot_s(7_200.0), 1, "0.5 s rounds up");
    }

    #[test]
    fn a_duration_rounds_up_to_whole_seconds() {
        assert_eq!(ceil_secs(Duration::from_secs(2)), 2);
        assert_eq!(ceil_secs(Duration::from_millis(1_500)), 2);
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);
    }
}
