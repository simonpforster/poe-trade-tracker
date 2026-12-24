//! The refresh schedule (ADR 0003): which search is priced next and when it is due
//! again. The adapter runs [`SCHEDULER_INFLIGHT`] loops of [`Scheduler::step`]; each hands the
//! longest overdue search to the trade queue's background lane and waits for it. The queue's
//! rate limiter decides how fast that goes, so nothing here paces.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use poe_trade_tracker_domain::refresh::{DORMANT_AFTER_S, interval_for_idle};

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::search_repo::{DueSearch, SearchId, SearchRepository};
use crate::port::trade_search::{TradeError, TradePriority};
use crate::usecase::pricing::{PriceSearch, PricingError};
use crate::usecase::status::{Observed, SchedulerReport};

/// Share of the sustained search budget kept free of the interactive lane's adaptive
/// allowance: retries, the league list and a second page of listings (ADR 0003).
pub const HEADROOM_SHARE: f64 = 0.15;
/// Searches the scheduler hands the trade queue at once. The queue sends one request at a time,
/// so two keep its worker busy without piling up in the bounded background lane.
pub const SCHEDULER_INFLIGHT: usize = 2;
/// How long a loop waits when nothing is due, or after a storage failure.
pub const IDLE_POLL: Duration = Duration::from_secs(5);
/// Rows read per query. A short or empty page doesn't mean nothing is due: rows that
/// can't be rebuilt are skipped.
const PAGE: u32 = 16;
const MAX_EMPTY_PAGES: u32 = 3;
const BACKOFF_BASE_S: u64 = 60;
const BACKOFF_MAX_S: u64 = 3_600;
const MAX_TRACKED_FAILURES: usize = 10_000;
/// Searches held to the floor that one slot looks past before it gives up and reports one.
const MAX_HELD_PER_SLOT: u32 = 100;

/// What one slot did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing was due.
    Idle,
    Priced(SearchId),
    /// A snapshot at this second already exists; the search was moved out by its interval.
    Duplicate(SearchId),
    /// The trade site couldn't answer; the search was moved `retry_in_s` out.
    Retry {
        id: SearchId,
        retry_in_s: u64,
    },
    /// The last snapshot is under the refresh floor old; the search was moved out to it
    /// and the trade site was not searched.
    Held(SearchId),
    /// Another call was pricing the search; it was left as it was.
    Busy(SearchId),
    /// The site (or the queue's limiter) asked us to wait: nothing was lost, the search keeps
    /// its place and every loop waits `pause`.
    RateLimited {
        pause: Duration,
    },
    /// The trade site's breaker is open: nothing was sent and the search keeps its place.
    /// Every loop waits `pause` for the breaker to reopen.
    BreakerOpen {
        pause: Duration,
    },
    /// A storage failure; nothing was priced.
    Failed,
}

impl Step {
    /// How long every loop waits before the next slot.
    #[must_use]
    pub fn pause(&self) -> Duration {
        match self {
            Self::RateLimited { pause } | Self::BreakerOpen { pause } => *pause,
            _ => Duration::ZERO,
        }
    }
}

/// Marks a search as being priced by one loop, so that another doesn't take it too.
struct Claim<'a> {
    claimed: &'a Mutex<HashMap<SearchId, i64>>,
    id: SearchId,
}

impl<'a> Claim<'a> {
    fn take(claimed: &'a Mutex<HashMap<SearchId, i64>>, id: SearchId) -> Option<Self> {
        // `then_some` would build (and drop) a `Claim` while the lock is held.
        let taken = {
            let mut held = claimed.lock().unwrap_or_else(PoisonError::into_inner);
            let free = !held.contains_key(&id);
            if free {
                held.insert(id, 0);
            }
            free
        };
        taken.then_some(Self { claimed, id })
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

pub struct Scheduler {
    searches: Arc<dyn SearchRepository>,
    pricing: Arc<dyn PriceSearch>,
    clock: Arc<dyn Clock>,
    /// Failures in a row per search, for the backoff. Lost on restart, which is fine.
    failures: Mutex<HashMap<SearchId, u32>>,
    /// Searches a loop is pricing, with how long each had been overdue when it was taken.
    claimed: Mutex<HashMap<SearchId, i64>>,
    /// Unix seconds every loop waits until, after a rate limit or an open breaker.
    held_until: AtomicI64,
    report: Arc<SchedulerReport>,
}

impl Scheduler {
    #[must_use]
    pub fn new(
        searches: Arc<dyn SearchRepository>,
        pricing: Arc<dyn PriceSearch>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            searches,
            pricing,
            clock,
            failures: Mutex::new(HashMap::new()),
            claimed: Mutex::new(HashMap::new()),
            held_until: AtomicI64::new(i64::MIN),
            report: Arc::default(),
        }
    }

    /// Publish each slot's figures to `report`, which the status reads.
    #[must_use]
    pub fn with_report(mut self, report: Arc<SchedulerReport>) -> Self {
        report.attach();
        self.report = report;
        self
    }

    /// Price the longest overdue search no loop has, if one is due.
    pub async fn step(&self) -> Step {
        let wait = self
            .held_until
            .load(Ordering::Relaxed)
            .saturating_sub(self.clock.now());
        if wait > 0 {
            return Step::RateLimited {
                pause: Duration::from_secs(wait.unsigned_abs()),
            };
        }
        match self.step_inner().await {
            Ok(step) => {
                let pause = step.pause();
                if !pause.is_zero() {
                    let until = self
                        .clock
                        .now()
                        .saturating_add(i64::try_from(pause.as_secs().max(1)).unwrap_or(i64::MAX));
                    self.held_until.fetch_max(until, Ordering::Relaxed);
                }
                step
            }
            Err(error) => {
                tracing::error!(%error, "scheduler could not read or write searches");
                Step::Failed
            }
        }
    }

    async fn step_inner(&self) -> Result<Step, RepoError> {
        let mut pages = 0;
        let mut held = 0;
        // Searches another call is pricing: still due, so each page would offer them again.
        let mut busy: Vec<SearchId> = Vec::new();
        loop {
            let due = self.searches.next_due(self.clock.now(), PAGE).await?;
            if due.is_empty() {
                pages += 1;
                if pages >= MAX_EMPTY_PAGES {
                    if busy.is_empty() {
                        self.publish(0, 0);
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
                let Some(claim) = Claim::take(&self.claimed, search.id) else {
                    busy.push(search.id);
                    continue;
                };
                looked_at = true;
                if self.clock.now().saturating_sub(search.last_view) > DORMANT_AFTER_S {
                    self.searches.set_dormant(search.id).await?;
                    tracing::info!(search = search.id.0, "search went dormant");
                    continue;
                }
                let step = self.price(search).await?;
                drop(claim);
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

    /// Publish the schedule's lag: `due` searches are due and the longest has waited
    /// `overdue_s`. A failed count publishes the lag without it.
    fn publish(&self, due: u64, overdue_s: i64) {
        self.report.record(Observed {
            due_now: due,
            overdue_s,
            at: self.clock.now(),
        });
    }

    async fn publish_lag(&self, overdue_s: i64) {
        let due = match self.searches.due_count(self.clock.now()).await {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!(%error, "could not count the due searches");
                0
            }
        };
        // The other loops' searches are still waiting too: the lag is the longest of them.
        let longest = self
            .claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .copied()
            .fold(overdue_s, i64::max);
        self.publish(due, longest);
    }

    async fn price(&self, mut search: DueSearch) -> Result<Step, RepoError> {
        let now = self.clock.now();
        let overdue_s = now.saturating_sub(search.next_due).max(0);
        search.interval_s = interval_for_idle(now.saturating_sub(search.last_view));
        let id = search.id;
        self.claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, overdue_s);
        let priced = self.pricing.price(&search, TradePriority::Background).await;
        // Held, busy and breaker-refused searches never reached the site: nothing to publish.
        if !matches!(
            priced,
            Err(PricingError::TooSoon { .. }
                | PricingError::InFlight
                | PricingError::Trade(
                    TradeError::CircuitOpen { .. } | TradeError::RateLimited { .. }
                ))
        ) {
            self.publish_lag(overdue_s).await;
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
                self.searches.hold(id, earliest).await?;
                Ok(Step::Held(id))
            }
            // The snapshot wasn't stored (the site was searched, or the floor check itself
            // failed): wait, don't try again on the next slot.
            Err(PricingError::Repo(error)) => {
                tracing::error!(search = id.0, %error, "a snapshot couldn't be stored");
                self.retry_later(id, &error.to_string()).await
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
            Err(PricingError::Trade(TradeError::RateLimited { retry_after_secs })) => {
                // The limiter's wait or a 429: not this search's fault, so it keeps its
                // place and the loops wait.
                let pause = Duration::from_secs(retry_after_secs.clamp(1, BACKOFF_MAX_S));
                tracing::debug!(search = id.0, ?pause, "rate limited; holding the schedule");
                Ok(Step::RateLimited { pause })
            }
            Err(PricingError::Trade(error)) => self.retry_later(id, &error.to_string()).await,
        }
    }

    async fn retry_later(&self, id: SearchId, reason: &str) -> Result<Step, RepoError> {
        let attempts = {
            let mut failures = self.failures();
            if failures.len() >= MAX_TRACKED_FAILURES {
                failures.clear();
            }
            let n = failures.entry(id).or_insert(0);
            *n = n.saturating_add(1);
            *n
        };
        let retry_in_s = BACKOFF_BASE_S
            .saturating_mul(1_u64 << (attempts - 1).min(6))
            .min(BACKOFF_MAX_S);
        tracing::warn!(search = id.0, %reason, attempts, retry_in_s, "refresh failed; trying again later");
        let at = self
            .clock
            .now()
            .saturating_add(i64::try_from(retry_in_s).unwrap_or(i64::MAX));
        self.searches.defer(id, at).await?;
        Ok(Step::Retry { id, retry_in_s })
    }

    fn failures(&self) -> std::sync::MutexGuard<'_, HashMap<SearchId, u32>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
