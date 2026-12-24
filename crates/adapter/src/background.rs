//! The background jobs' loops: the clocks around the use cases. Each stops when the
//! sender of its `stop` channel is dropped.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{MissedTickBehavior, interval, sleep};

use poe_trade_tracker_application::port::trade_search::TradeError;
use poe_trade_tracker_application::usecase::demand::DemandFlush;
use poe_trade_tracker_application::usecase::fill::NoRatesFill;
use poe_trade_tracker_application::usecase::items::ItemSync;
use poe_trade_tracker_application::usecase::league_sync::LeagueSync;
use poe_trade_tracker_application::usecase::scheduler::{
    IDLE_POLL, SCHEDULER_INFLIGHT, Scheduler, Step,
};
use poe_trade_tracker_domain::Realm;

/// How long a loop that panicked waits before it starts again.
const RESTART_DELAY: Duration = Duration::from_secs(5);

/// Run `make(stop)` as a task, and again after [`RESTART_DELAY`] if it panics, so one bad
/// run doesn't silence a job for good. Ends when the loop does (on stop).
pub fn supervise<F, Fut>(
    name: &'static str,
    mut stop: watch::Receiver<()>,
    make: F,
) -> JoinHandle<()>
where
    F: Fn(watch::Receiver<()>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        loop {
            // Ended, or cancelled (the runtime is stopping): either way it is over.
            let Err(error) = tokio::spawn(make(stop.clone())).await else {
                return;
            };
            if !error.is_panic() {
                return;
            }
            tracing::error!(job = name, %error, "background job panicked; restarting");
            tokio::select! {
                () = sleep(RESTART_DELAY) => {}
                _ = stop.changed() => return,
            }
        }
    })
}

/// [`SCHEDULER_INFLIGHT`] loops hand the longest overdue searches to the trade queue and
/// wait for it. The queue's rate limiter sets the pace, so nothing sleeps between slots, but
/// for an idle schedule and a pause the site or the breaker asked for.
pub async fn run_scheduler(scheduler: Arc<Scheduler>, stop: watch::Receiver<()>) {
    // Dropping the set (a panic below, or this task being cancelled) aborts the other loops.
    let mut loops = JoinSet::new();
    for _ in 0..SCHEDULER_INFLIGHT {
        loops.spawn(scheduler_loop(scheduler.clone(), stop.clone()));
    }
    while let Some(done) = loops.join_next().await {
        // A panic ends the whole job, which `supervise` restarts.
        if let Err(error) = done
            && error.is_panic()
        {
            std::panic::resume_unwind(error.into_panic());
        }
    }
}

async fn scheduler_loop(scheduler: Arc<Scheduler>, mut quit: watch::Receiver<()>) {
    loop {
        let step = tokio::select! {
            step = scheduler.step() => step,
            _ = quit.changed() => return,
        };
        let wait = match step {
            Step::Idle | Step::Busy(_) | Step::Failed => IDLE_POLL,
            step => step.pause(),
        };
        if !wait.is_zero() {
            tokio::select! {
                () = sleep(wait) => {}
                _ = quit.changed() => return,
            }
        }
    }
}

/// Run `job` now and then every `period`. A slow run delays the next, it doesn't pile up.
pub async fn every<F, Fut>(period: Duration, mut stop: watch::Receiver<()>, mut job: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut ticks = interval(period);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            _ = stop.changed() => return,
        }
        job().await;
    }
}

/// Like [`every`], then one last run when stopped (the flush must not lose counts).
async fn every_then_once<F, Fut>(period: Duration, stop: watch::Receiver<()>, mut job: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    every(period, stop, &mut job).await;
    job().await;
}

pub async fn run_demand_flush(
    flush: Arc<DemandFlush>,
    period: Duration,
    stop: watch::Receiver<()>,
) {
    every_then_once(period, stop, || async {
        if let Err(error) = flush.flush().await {
            tracing::warn!(%error, "demand flush failed; the counts stay for the next one");
        }
    })
    .await;
}

pub async fn run_fill(fill: Arc<NoRatesFill>, period: Duration, stop: watch::Receiver<()>) {
    every(period, stop, || async {
        match fill.run().await {
            Ok(report) if report.filled + report.skipped > 0 => {
                tracing::info!(
                    filled = report.filled,
                    skipped = report.skipped,
                    "no_rates fill"
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "no_rates fill failed"),
        }
    })
    .await;
}

pub async fn run_league_sync(sync: Arc<LeagueSync>, period: Duration, stop: watch::Receiver<()>) {
    every(period, stop, || async {
        if let Err(error) = sync.run().await {
            tracing::warn!(%error, "league sync failed");
        }
    })
    .await;
}

/// The first wait after a failed fetch, doubled for each one after, up to [`ITEMS_RETRY_MAX`].
const ITEMS_RETRY_FIRST: Duration = Duration::from_mins(1);
const ITEMS_RETRY_MAX: Duration = Duration::from_hours(1);
/// Failures in a row that are a warning; the next ones are errors.
const ITEMS_WARN_FAILURES: u32 = 3;

/// A realm's item names: fetched now, then every `period`; a failed fetch is tried again
/// sooner with backoff, and the last good copy stays in the catalog meanwhile.
pub async fn run_item_types_sync(
    sync: Arc<ItemSync>,
    realm: Realm,
    delay: Duration,
    period: Duration,
    mut stop: watch::Receiver<()>,
) {
    tokio::select! {
        () = sleep(delay) => {}
        _ = stop.changed() => return,
    }
    let mut failures = 0_u32;
    loop {
        let result = tokio::select! {
            result = sync.run(realm) => result,
            _ = stop.changed() => return,
        };
        let wait = match result {
            Ok(entries) => {
                failures = 0;
                tracing::info!(realm = realm.as_str(), entries, "item names fetched");
                period
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                let mut backoff = ITEMS_RETRY_FIRST
                    .saturating_mul(1_u32 << (failures - 1).min(16))
                    .min(ITEMS_RETRY_MAX);
                if let TradeError::RateLimited { retry_after_secs }
                | TradeError::CircuitOpen { retry_after_secs } = error
                {
                    backoff = backoff.max(Duration::from_secs(retry_after_secs));
                }
                let retry_in_s = backoff.as_secs();
                let realm = realm.as_str();
                if failures <= ITEMS_WARN_FAILURES {
                    tracing::warn!(realm, %error, failures, retry_in_s, "item names fetch failed; keeping the last copy");
                } else {
                    tracing::error!(realm, %error, failures, retry_in_s, "item names fetch keeps failing; serving the last copy");
                }
                backoff.min(period)
            }
        };
        tokio::select! {
            () = sleep(wait) => {}
            _ = stop.changed() => return,
        }
    }
}
