//! The operational status (ADR 0003): what the scheduler and the trade client know about
//! the budget, read without touching either.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::port::clock::Clock;
use crate::port::status::{TradeState, TradeStatus};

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
/// this many seconds (and three slots, when slots are slower than that).
const MIN_FRESH_S: i64 = 300;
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
        now.saturating_sub(self.at) <= MIN_FRESH_S.max(slot.saturating_mul(3))
            && self.stretch_factor <= 1.0
            && self.overdue_s <= slot.saturating_mul(BEHIND_AFTER_SLOTS)
    }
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SchedulerState {
    /// A scheduler is configured to run.
    pub running: bool,
    /// 1 when not stretched, and before the scheduler has priced anything.
    pub stretch_factor: f64,
    pub observed: Option<Observed>,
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
            scheduler: SchedulerState {
                running,
                stretch_factor: observed.map_or(1.0, |o| o.stretch_factor),
                observed,
            },
            trade,
            paused_until,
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
        report.record(observed);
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
        }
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
        assert!(s.has_slack(1_300));
        assert!(!s.has_slack(1_301));
    }
}
