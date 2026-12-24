pub mod background;
pub mod config;
#[cfg(any(test, feature = "fuzzing"))]
pub mod fuzzing;
pub mod inbound;
pub mod outbound;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use sqlx::SqlitePool;
use sqlx::sqlite::{
    SqliteAutoVacuum, SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use config::AppConfig;
use inbound::http::api::{ApiPorts, ApiState};
use outbound::persistence::{
    SqliteLeagueRepository, SqliteSearchRepository, SqliteSnapshotRepository,
};
use outbound::rates::{CachedRateSource, Poe2ScoutClient};
use outbound::trade::{PoeTradeClient, QueuedTradeSearch};
use poe_trade_tracker_application::port::clock::{Clock, SystemClock};
use poe_trade_tracker_application::port::demand::DemandRecorder;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_application::port::search_repo::SearchRepository;
use poe_trade_tracker_application::port::snapshot_repo::SnapshotRepository;
use poe_trade_tracker_application::port::trade_search::TradeError;
use poe_trade_tracker_application::usecase::demand::{DemandCounter, DemandFlush};
use poe_trade_tracker_application::usecase::fill::{FillConfig, NoRatesFill};
use poe_trade_tracker_application::usecase::items::{ItemCatalog, ItemSync};
use poe_trade_tracker_application::usecase::league_sync::LeagueSync;
use poe_trade_tracker_application::usecase::pricing::{PriceSearch, PricingService};
use poe_trade_tracker_application::usecase::scheduler::Scheduler;
use poe_trade_tracker_application::usecase::status::{ReadStatus, SchedulerReport, StatusService};
use poe_trade_tracker_domain::Realm;

/// Host IO stalls can hold every connection for several seconds, and a shorter wait failed whole
/// scheduler slots with `PoolTimedOut`. sqlx still logs acquires slower than 2 s, so a stall stays visible.
const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// Open the `SQLite` database (creating it if missing) and run migrations.
///
/// # Errors
///
/// Returns the database error when the connection or a migration fails.
pub async fn connect_database(path: impl AsRef<Path>) -> Result<SqlitePool, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5))
        // Only takes effect on a new file (ADR 0002); frees pages in steps, not with a blocking VACUUM.
        .auto_vacuum(SqliteAutoVacuum::Incremental);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
        .connect_with(options)
        .await?;

    sqlx::migrate!("../../migrations").run(&pool).await?;
    // auto_vacuum can't change on an existing file without a VACUUM, so a database
    // made before the option was set (a scaffold-era one) has to be recreated.
    let (mode,): (i64,) = sqlx::query_as("PRAGMA auto_vacuum")
        .fetch_one(&pool)
        .await?;
    if mode == 2 {
        tracing::info!("database auto_vacuum is incremental");
    } else {
        tracing::warn!(
            mode,
            "database auto_vacuum is not incremental (2): recreate the file"
        );
    }
    Ok(pool)
}

/// The router and the background work behind it. Dropping it stops that work;
/// [`App::shutdown`] also waits for it.
pub struct App {
    pub router: Router,
    /// Current rates from memory, refreshed in the background.
    pub rates: Arc<dyn RateSource>,
    /// The queue in front of the trade site.
    pub trade: Arc<QueuedTradeSearch>,
    pub searches: Arc<dyn SearchRepository>,
    pub snapshots: Arc<dyn SnapshotRepository>,
    pub leagues: Arc<dyn LeagueRepository>,
    /// Price one search and store the snapshot; the scheduler's entry point.
    pub pricing: Arc<dyn PriceSearch>,
    /// Where views are noted; the demand flush job writes them out in batches.
    pub demand: Arc<dyn DemandRecorder>,
    /// The trade site's item names, filled by the items job.
    pub items: Arc<ItemCatalog>,
    stop: watch::Sender<()>,
    refresher: JoinHandle<()>,
    jobs: Vec<JoinHandle<()>>,
}

impl App {
    pub async fn shutdown(self) {
        // The loops go first, so none is left waiting on a queue that is gone.
        drop(self.stop);
        for job in self.jobs {
            if let Err(error) = job.await {
                tracing::error!(%error, "a background job ended abnormally");
            }
        }
        self.trade.shutdown();
        if let Err(error) = self.refresher.await {
            tracing::error!(%error, "the rate refresher ended abnormally");
        }
    }
}

/// Why the app can't start.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("rate source: {0}")]
    Rates(#[from] RateError),
    #[error("trade client: {0}")]
    Trade(#[from] TradeError),
}

/// The router with its middleware, the rate refresh task and the trade queue.
/// Needs a running tokio runtime.
///
/// # Errors
///
/// Returns the error when the rate source's or the trade site's client can't
/// be built.
pub fn build_app(pool: SqlitePool, config: &AppConfig) -> Result<App, BuildError> {
    let scout = Arc::new(Poe2ScoutClient::new(&config.poe2scout_url)?);
    let trade = Arc::new(QueuedTradeSearch::new(
        PoeTradeClient::new(
            &config.trade.url,
            config.trade.contact.as_deref(),
            config.trade.min_interval,
            config.trade.rate_margin_percent,
        )?
        .with_breaker(config.trade.breaker),
        config.trade.queue_size,
    ));
    // Four missed refreshes in a row and the rates are treated as unknown.
    let cache = Arc::new(CachedRateSource::new(
        scout.clone(),
        config.rates_refresh.saturating_mul(4),
    ));
    let (stop, stop_rx) = watch::channel(());
    let refresher = tokio::spawn({
        let cache = Arc::clone(&cache);
        let interval = config.rates_refresh;
        async move { cache.run_refresh(interval, stop_rx).await }
    });

    let searches = Arc::new(SqliteSearchRepository::new(pool.clone()));
    let snapshots = Arc::new(SqliteSnapshotRepository::new(pool.clone()));
    let leagues = Arc::new(SqliteLeagueRepository::new(pool.clone()));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let items = Arc::new(if config.jobs.item_types_sync.is_some() {
        ItemCatalog::default()
    } else {
        ItemCatalog::switched_off()
    });
    let pricing = Arc::new(PricingService::new(
        trade.clone(),
        cache.clone(),
        snapshots.clone(),
        clock.clone(),
    ));
    let demand = Arc::new(DemandCounter::new(clock.clone()));
    let report = Arc::new(SchedulerReport::default());
    let status: Arc<dyn ReadStatus> = Arc::new(StatusService::new(
        trade.clone(),
        report.clone(),
        clock.clone(),
    ));
    let jobs = spawn_jobs(
        config,
        &Services {
            searches: searches.clone(),
            snapshots: snapshots.clone(),
            leagues: leagues.clone(),
            pricing: pricing.clone(),
            trade: trade.clone(),
            rates: cache.clone(),
            scout,
            demand: demand.clone(),
            clock: clock.clone(),
            report,
            items: items.clone(),
        },
        &stop,
    );

    let api = ApiState::new(
        ApiPorts {
            searches: searches.clone(),
            snapshots: snapshots.clone(),
            leagues: leagues.clone(),
            pricing: pricing.clone(),
            demand: demand.clone(),
            status,
            items: items.clone(),
            clock,
        },
        &config.api,
    );
    let pages = inbound::http::pages::PagesState::new(api.clone());
    let router = inbound::http::router(pool, api, pages)
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(CatchPanicLayer::new());
    Ok(App {
        router,
        rates: cache,
        trade,
        searches,
        snapshots,
        leagues,
        pricing,
        demand,
        items,
        stop,
        refresher,
        jobs,
    })
}

struct Services {
    searches: Arc<dyn SearchRepository>,
    snapshots: Arc<dyn SnapshotRepository>,
    leagues: Arc<dyn LeagueRepository>,
    pricing: Arc<dyn PriceSearch>,
    trade: Arc<QueuedTradeSearch>,
    rates: Arc<dyn RateSource>,
    scout: Arc<Poe2ScoutClient>,
    demand: Arc<DemandCounter>,
    clock: Arc<dyn Clock>,
    report: Arc<SchedulerReport>,
    items: Arc<ItemCatalog>,
}

/// How much later each realm's first item types fetch starts than the one before.
const ITEM_TYPES_STAGGER: Duration = Duration::from_mins(3);

fn seconds(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

/// Start the jobs the configuration enables; they stop when `stop` is dropped.
fn spawn_jobs(config: &AppConfig, s: &Services, stop: &watch::Sender<()>) -> Vec<JoinHandle<()>> {
    let jobs = &config.jobs;
    let mut handles = Vec::new();
    if jobs.scheduler {
        let scheduler = Arc::new(
            Scheduler::new(
                s.searches.clone(),
                s.pricing.clone(),
                s.trade.clone(),
                s.clock.clone(),
            )
            .with_report(s.report.clone()),
        );
        handles.push(background::supervise(
            "scheduler",
            stop.subscribe(),
            move |stop| background::run_scheduler(scheduler.clone(), stop),
        ));
    }
    if let Some(every) = jobs.demand_flush {
        let flush = Arc::new(DemandFlush::new(
            s.demand.clone(),
            s.searches.clone(),
            s.clock.clone(),
            s.trade.clone(),
        ));
        handles.push(background::supervise(
            "demand flush",
            stop.subscribe(),
            move |stop| background::run_demand_flush(flush.clone(), every, stop),
        ));
    }
    if let Some(job) = jobs.no_rates_fill {
        let fill = Arc::new(NoRatesFill::new(
            s.snapshots.clone(),
            s.rates.clone(),
            s.clock.clone(),
            FillConfig {
                deadline_s: seconds(job.deadline),
                batch: job.batch,
                retry_after_s: seconds(job.retry),
            },
        ));
        handles.push(background::supervise(
            "no_rates fill",
            stop.subscribe(),
            move |stop| background::run_fill(fill.clone(), job.every, stop),
        ));
    }
    if let Some(job) = jobs.league_sync {
        let sync = Arc::new(LeagueSync::new(
            s.trade.clone(),
            s.scout.clone(),
            s.leagues.clone(),
            s.clock.clone(),
            seconds(job.end_after),
        ));
        handles.push(background::supervise(
            "league sync",
            stop.subscribe(),
            move |stop| background::run_league_sync(sync.clone(), job.every, stop),
        ));
    }
    if let Some(job) = jobs.item_types_sync {
        let sync = Arc::new(ItemSync::new(
            s.trade.clone(),
            s.items.clone(),
            s.clock.clone(),
        ));
        // The second realm starts a few minutes after the first, so the two requests don't
        // meet at the trade site's limits together.
        for (n, realm) in (0_u32..).zip(Realm::ALL) {
            let sync = sync.clone();
            let delay = ITEM_TYPES_STAGGER * n;
            handles.push(background::supervise(
                match realm {
                    Realm::Poe1 => "item types sync poe1",
                    Realm::Poe2 => "item types sync poe2",
                },
                stop.subscribe(),
                move |stop| {
                    background::run_item_types_sync(sync.clone(), realm, delay, job.every, stop)
                },
            ));
        }
    }
    handles
}
