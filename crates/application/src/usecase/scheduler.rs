//! The refresh schedule (ADR 0003): which search is priced next and when it is due
//! again. The adapter owns the clock tick; [`Scheduler::step`] is one slot of it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use poe_trade_tracker_domain::refresh::MIN_REFRESH_GAP_S;

use crate::port::RepoError;
use crate::port::budget::TradeBudget;
use crate::port::clock::Clock;
use crate::port::search_repo::{DueSearch, SearchId, SearchRepository};
use crate::port::trade_search::{TradeError, TradePriority};
use crate::usecase::pricing::{PriceSearch, PricingError};
use crate::usecase::status::{Observed, SchedulerReport};

/// Share of the sustained search budget the scheduled refreshes may use. The rest is
/// the interactive lane (the fixed cap `INTERACTIVE_PER_HOUR`, more while the schedule has slack) and
/// headroom (15), ADR 0003.
pub const SCHEDULED_SHARE: f64 = 0.75;
/// Share kept free for retries, the league list and a second page; the interactive lane never uses it.
pub const HEADROOM_SHARE: f64 = 0.15;
/// No view for this long and a search goes dormant.
pub const DORMANT_AFTER_S: i64 = 14 * 86_400;
/// Searches an hour assumed until a response has shown the site's limits: under any
/// limit seen so far.
const FALLBACK_PER_HOUR: f64 = 60.0;
const MIN_PER_HOUR: f64 = 1.0;
/// Rows read per query. A short or empty page doesn't mean nothing is due: rows that
/// can't be rebuilt are skipped.
const PAGE: u32 = 16;
const MAX_EMPTY_PAGES: u32 = 3;
const BACKOFF_BASE_S: u64 = 60;
const BACKOFF_MAX_S: u64 = 3_600;
/// An idle schedule reads its scores again on every this many slots.
const IDLE_REREAD_EVERY: u64 = 10;
const MAX_TRACKED_FAILURES: usize = 10_000;
/// Searches held to the floor that one slot looks past before it gives up and reports one.
const MAX_HELD_PER_SLOT: u32 = 100;

/// How often a search is refreshed, from its demand score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Hours3,
    Hours6,
    Hours24,
}

impl Tier {
    #[must_use]
    pub fn interval_s(self) -> u32 {
        match self {
            Self::Hours3 => 10_800,
            Self::Hours6 => 21_600,
            Self::Hours24 => 86_400,
        }
    }

    /// Thresholds are untuned starting points (ADR 0003). A score of 0 is still 24 h:
    /// dormancy, not the tier, ends refreshing. 3 h is the fastest tier there is.
    #[must_use]
    pub fn for_score(score: i64) -> Self {
        FASTER_TIERS
            .iter()
            .find(|(min, _)| score >= *min)
            .map_or(Self::Hours24, |(_, tier)| *tier)
    }
}

/// Refreshes an hour the searches ask for at their tiers, before any stretch.
#[must_use]
pub fn demand_per_hour(scores: &[i64]) -> f64 {
    scores
        .iter()
        .map(|s| 3_600.0 / f64::from(Tier::for_score(*s).interval_s()))
        .sum()
}

/// The tiers above the slowest, fastest first, with the lowest score that earns each.
pub const FASTER_TIERS: [(i64, Tier); 2] = [(20, Tier::Hours3), (8, Tier::Hours6)];

/// Scheduled refreshes an hour the budget allows right now.
#[must_use]
pub fn scheduled_per_hour(budget: &dyn TradeBudget) -> f64 {
    let sustained = budget
        .sustained_searches_per_hour()
        .filter(|s| s.is_finite())
        .unwrap_or(FALLBACK_PER_HOUR);
    (sustained * SCHEDULED_SHARE).max(MIN_PER_HOUR)
}

/// How much every interval is stretched so that the searches' refreshes fit in
/// `per_hour`: 1 when they do.
#[must_use]
pub fn stretch_factor(scores: &[i64], per_hour: f64) -> f64 {
    (demand_per_hour(scores) / per_hour.max(MIN_PER_HOUR)).max(1.0)
}

/// A tier's interval in seconds under `stretch`.
#[must_use]
pub fn stretched_interval_s(tier: Tier, stretch: f64) -> u32 {
    let secs = (f64::from(tier.interval_s()) * stretch).ceil();
    let secs = Duration::try_from_secs_f64(secs)
        .ok()
        .and_then(|d| u32::try_from(d.as_secs()).ok())
        .unwrap_or(u32::MAX);
    secs.max(MIN_REFRESH_GAP_S)
}

/// The budget figures one slot works from, read once per slot.
#[derive(Debug, Clone, Copy)]
struct SlotFigures {
    stretch: f64,
    demand_per_hour: f64,
    share_per_hour: f64,
}

/// What one slot did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing was due.
    Idle,
    Priced(SearchId),
    /// A snapshot at this second already exists; the search was moved out by its interval.
    Duplicate(SearchId),
    /// The trade site couldn't answer; the search was moved `retry_in_s` out.
    /// `pause` holds the whole loop when the site asked us to stop.
    Retry {
        id: SearchId,
        retry_in_s: u64,
        pause: Option<Duration>,
    },
    /// The last snapshot is under the refresh floor old; the search was moved out to it
    /// and the trade site was not searched.
    Held(SearchId),
    /// Another call was pricing the search; it was left as it was.
    Busy(SearchId),
    /// The trade site's breaker is open: nothing was sent and the search keeps its place.
    /// The loop waits `pause` for the breaker to reopen.
    BreakerOpen {
        pause: Duration,
    },
    /// A storage failure; nothing was priced.
    Failed,
}

impl Step {
    /// How much longer than usual the loop waits before the next slot.
    #[must_use]
    pub fn pause(&self) -> Duration {
        match self {
            Self::Retry { pause: Some(p), .. } | Self::BreakerOpen { pause: p } => *p,
            _ => Duration::ZERO,
        }
    }
}

pub struct Scheduler {
    searches: Arc<dyn SearchRepository>,
    pricing: Arc<dyn PriceSearch>,
    budget: Arc<dyn TradeBudget>,
    clock: Arc<dyn Clock>,
    /// Failures in a row per search, for the backoff. Lost on restart, which is fine.
    failures: Mutex<HashMap<SearchId, u32>>,
    /// The last stretch factor logged, as bits, so a change is logged once.
    stretch_logged: AtomicU64,
    report: Arc<SchedulerReport>,
    /// Idle slots seen, to read the scores on every tenth.
    idle_slots: AtomicU64,
}

impl Scheduler {
    #[must_use]
    pub fn new(
        searches: Arc<dyn SearchRepository>,
        pricing: Arc<dyn PriceSearch>,
        budget: Arc<dyn TradeBudget>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            searches,
            pricing,
            budget,
            clock,
            failures: Mutex::new(HashMap::new()),
            stretch_logged: AtomicU64::new(1.0_f64.to_bits()),
            report: Arc::default(),
            idle_slots: AtomicU64::new(0),
        }
    }

    /// Publish each slot's figures to `report`, which the status reads.
    #[must_use]
    pub fn with_report(mut self, report: Arc<SchedulerReport>) -> Self {
        report.attach();
        self.report = report;
        self
    }

    /// Scheduled refreshes an hour the budget allows right now.
    #[must_use]
    pub fn scheduled_per_hour(&self) -> f64 {
        scheduled_per_hour(self.budget.as_ref())
    }

    /// The time between slots: one search per slot, evenly, never a burst to catch up.
    #[must_use]
    pub fn pace(&self) -> Duration {
        Duration::from_secs_f64(3_600.0 / self.scheduled_per_hour())
    }

    /// Price the longest overdue search, if one is due.
    pub async fn step(&self) -> Step {
        match self.step_inner().await {
            Ok(step) => step,
            Err(error) => {
                tracing::error!(%error, "scheduler could not read or write searches");
                Step::Failed
            }
        }
    }

    async fn step_inner(&self) -> Result<Step, RepoError> {
        let mut pages = 0;
        let mut held = 0;
        let mut figures = None;
        // Searches another call is pricing: still due, so each page would offer them again.
        let mut busy: Vec<SearchId> = Vec::new();
        loop {
            let due = self.searches.next_due(self.clock.now(), PAGE).await?;
            if due.is_empty() {
                pages += 1;
                if pages >= MAX_EMPTY_PAGES {
                    // Idle is the most slack there is, and the status should say so.
                    if let Err(error) = self.observe_idle().await {
                        tracing::warn!(%error, "could not publish the idle slot");
                    }
                    return Ok(busy.first().map_or(Step::Idle, |id| Step::Busy(*id)));
                }
                continue;
            }
            let mut looked_at = false;
            for search in due {
                if busy.contains(&search.id) {
                    continue;
                }
                looked_at = true;
                if self.clock.now().saturating_sub(search.last_view) > DORMANT_AFTER_S {
                    self.searches.set_dormant(search.id).await?;
                    tracing::info!(search = search.id.0, "search went dormant");
                    continue;
                }
                let step = self.price(search, &mut figures).await?;
                // A held or busy search searched nothing: the slot goes on to the next one.
                match step {
                    Step::Held(_) if held < MAX_HELD_PER_SLOT => held += 1,
                    Step::Busy(id) if held < MAX_HELD_PER_SLOT => {
                        held += 1;
                        busy.push(id);
                    }
                    step => return Ok(step),
                }
            }
            // Dormant and held searches left the due set, so look again; a page of nothing
            // but busy ones counts as empty.
            pages = if looked_at { 0 } else { pages + 1 };
            if pages >= MAX_EMPTY_PAGES {
                return Ok(busy.first().map_or(Step::Idle, |id| Step::Busy(*id)));
            }
        }
    }

    /// Publish an idle slot: the last figures with nothing overdue, so an idle schedule
    /// reads the scores only on every tenth slot (and the first).
    async fn observe_idle(&self) -> Result<(), RepoError> {
        let idle = self.idle_slots.fetch_add(1, Ordering::Relaxed);
        let last = self
            .report
            .latest()
            .filter(|_| !idle.is_multiple_of(IDLE_REREAD_EVERY));
        let Some(last) = last else {
            let figures = self.figures().await?;
            self.publish(figures, 0, false);
            return Ok(());
        };
        self.report.record(
            Observed {
                share_per_hour: self.scheduled_per_hour(),
                overdue_s: 0,
                at: self.clock.now(),
                ..last
            },
            false,
        );
        Ok(())
    }

    async fn figures(&self) -> Result<SlotFigures, RepoError> {
        let scores = self.searches.active_scores().await?;
        let share = self.scheduled_per_hour();
        Ok(SlotFigures {
            stretch: stretch_factor(&scores, share),
            demand_per_hour: demand_per_hour(&scores),
            share_per_hour: share,
        })
    }

    /// Publish a slot's figures; `sent`: the slot searched the trade site.
    fn publish(&self, figures: SlotFigures, overdue_s: i64, sent: bool) {
        self.report.record(
            Observed {
                stretch_factor: figures.stretch,
                demand_per_hour: figures.demand_per_hour,
                share_per_hour: figures.share_per_hour,
                overdue_s,
                at: self.clock.now(),
            },
            sent,
        );
        self.note_stretch(figures.stretch);
    }

    /// `figures` is read on the slot's first search and reused for the ones it looks past.
    async fn price(
        &self,
        mut search: DueSearch,
        figures: &mut Option<SlotFigures>,
    ) -> Result<Step, RepoError> {
        let overdue_s = self.clock.now().saturating_sub(search.next_due).max(0);
        let slot = if let Some(slot) = *figures {
            slot
        } else {
            let slot = self.figures().await?;
            *figures = Some(slot);
            slot
        };
        search.interval_s =
            stretched_interval_s(Tier::for_score(search.demand_score), slot.stretch);
        let id = search.id;
        let priced = self.pricing.price(&search, TradePriority::Background).await;
        // Held, busy and breaker-refused searches never reached the site: no send, nothing to
        // publish.
        if !matches!(
            priced,
            Err(PricingError::TooSoon { .. }
                | PricingError::InFlight
                | PricingError::Trade(TradeError::CircuitOpen { .. }))
        ) {
            self.publish(slot, overdue_s, true);
        }
        match priced {
            Ok(_) => {
                self.failures().remove(&id);
                Ok(Step::Priced(id))
            }
            Err(PricingError::Repo(RepoError::Duplicate(why))) => {
                tracing::debug!(search = id.0, %why, "snapshot already stored");
                // The rolled back insert took the new `next_due` with it.
                let at = self
                    .clock
                    .now()
                    .saturating_add(i64::from(search.interval_s));
                self.searches.defer(id, at).await?;
                Ok(Step::Duplicate(id))
            }
            Err(PricingError::InFlight) => Ok(Step::Busy(id)),
            Err(PricingError::TooSoon { earliest }) => {
                tracing::debug!(search = id.0, earliest, "held to the refresh floor");
                self.searches.defer(id, earliest).await?;
                Ok(Step::Held(id))
            }
            // The snapshot wasn't stored (the site was searched, or the floor check itself
            // failed): wait, don't try again on the next slot.
            Err(PricingError::Repo(error)) => {
                tracing::error!(search = id.0, %error, "a snapshot couldn't be stored");
                self.retry_later(id, &error.to_string(), None).await
            }
            Err(PricingError::Trade(TradeError::CircuitOpen { retry_after_secs })) => {
                // Not a send and not this search's failure: it never left the process.
                let pause = Duration::from_secs(retry_after_secs.clamp(1, BACKOFF_MAX_S));
                tracing::debug!(
                    search = id.0,
                    ?pause,
                    "trade breaker open; holding the schedule"
                );
                Ok(Step::BreakerOpen { pause })
            }
            Err(PricingError::Trade(error)) => {
                let limited = match error {
                    TradeError::RateLimited { retry_after_secs } => Some(retry_after_secs),
                    _ => None,
                };
                self.retry_later(id, &error.to_string(), limited).await
            }
        }
    }

    async fn retry_later(
        &self,
        id: SearchId,
        reason: &str,
        rate_limited_for: Option<u64>,
    ) -> Result<Step, RepoError> {
        let attempts = {
            let mut failures = self.failures();
            if failures.len() >= MAX_TRACKED_FAILURES {
                failures.clear();
            }
            let n = failures.entry(id).or_insert(0);
            *n = n.saturating_add(1);
            *n
        };
        let backoff = BACKOFF_BASE_S
            .saturating_mul(1_u64 << (attempts - 1).min(6))
            .min(BACKOFF_MAX_S);
        let (retry_in_s, pause) = match rate_limited_for {
            Some(secs) => {
                let wait = secs.min(BACKOFF_MAX_S);
                (backoff.max(wait), Some(Duration::from_secs(wait)))
            }
            None => (backoff, None),
        };
        tracing::warn!(search = id.0, %reason, attempts, retry_in_s, "refresh failed; trying again later");
        let at = self
            .clock
            .now()
            .saturating_add(i64::try_from(retry_in_s).unwrap_or(i64::MAX));
        self.searches.defer(id, at).await?;
        Ok(Step::Retry {
            id,
            retry_in_s,
            pause,
        })
    }

    /// Log the stretch factor when it moved noticeably from the last one logged, not on
    /// every slot. Returns whether it logged.
    fn note_stretch(&self, stretch: f64) -> bool {
        let logged = f64::from_bits(self.stretch_logged.load(Ordering::Relaxed));
        if (stretch - logged).abs() <= 0.01 * logged {
            return false;
        }
        self.stretch_logged
            .store(stretch.to_bits(), Ordering::Relaxed);
        if stretch > 1.0 {
            tracing::warn!(
                stretch,
                "demand exceeds the budget: every interval is stretched"
            );
        } else {
            tracing::info!("demand fits the budget again: intervals are not stretched");
        }
        true
    }

    fn failures(&self) -> std::sync::MutexGuard<'_, HashMap<SearchId, u32>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FixedBudget, FixedClock, MemSearches, RecordingPricing};

    #[test]
    fn a_slow_drift_in_the_stretch_is_logged_once_it_passes_one_percent() {
        let clock = Arc::new(FixedClock::at(0));
        let searches = Arc::new(MemSearches::default());
        let scheduler = Scheduler::new(
            searches.clone(),
            Arc::new(RecordingPricing::new(searches, clock.clone())),
            Arc::new(FixedBudget::of(60.0)),
            clock,
        );
        assert!(!scheduler.note_stretch(1.0));
        assert!(scheduler.note_stretch(2.0), "a jump is logged");
        let mut logged = 0;
        // Each step moves 0.5 percent, under the threshold, but the drift adds up.
        let mut stretch = 2.0;
        for _ in 0..3 {
            stretch *= 1.005;
            logged += u32::from(scheduler.note_stretch(stretch));
        }
        assert_eq!(logged, 1);
    }
}
