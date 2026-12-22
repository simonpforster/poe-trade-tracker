//! The background jobs' loops: the clocks around the use cases. Each stops when the
//! sender of its `stop` channel is dropped.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval, sleep};

use poe_trade_tracker_application::usecase::demand::DemandFlush;
use poe_trade_tracker_application::usecase::fill::NoRatesFill;
use poe_trade_tracker_application::usecase::league_sync::LeagueSync;
use poe_trade_tracker_application::usecase::scheduler::Scheduler;

/// One search per slot, a slot every `pace` (the budget's pace, re-read each time),
/// longer after a rate limit. Never more than one in a row to catch up on idle time.
pub async fn run_scheduler(scheduler: Arc<Scheduler>, mut stop: watch::Receiver<()>) {
    let mut extra = Duration::ZERO;
    loop {
        tokio::select! {
            () = sleep(scheduler.pace().max(extra)) => {}
            _ = stop.changed() => return,
        }
        extra = scheduler.step().await.pause();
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
