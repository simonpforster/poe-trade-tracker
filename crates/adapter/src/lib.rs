pub mod config;
pub mod inbound;
pub mod outbound;

use std::path::Path;
use std::sync::Arc;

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
use outbound::persistence::{
    SqliteLeagueRepository, SqliteSearchRepository, SqliteSnapshotRepository,
};
use outbound::rates::{CachedRateSource, Poe2ScoutClient};
use outbound::trade::{PoeTradeClient, QueuedTradeSearch};
use poe_trade_tracker_application::port::clock::SystemClock;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_application::port::search_repo::SearchRepository;
use poe_trade_tracker_application::port::snapshot_repo::SnapshotRepository;
use poe_trade_tracker_application::port::trade_search::TradeError;
use poe_trade_tracker_application::usecase::pricing::{PriceSearch, PricingService};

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
        // Only takes effect on a new file (ADR 0002); frees pages in steps, not with a blocking VACUUM.
        .auto_vacuum(SqliteAutoVacuum::Incremental);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        // Fails a health check in seconds, not sqlx's default 30.
        .acquire_timeout(std::time::Duration::from_secs(5))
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
    stop: watch::Sender<()>,
    refresher: JoinHandle<()>,
}

impl App {
    pub async fn shutdown(self) {
        self.trade.shutdown();
        drop(self.stop);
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
    let scout = Poe2ScoutClient::new(&config.poe2scout_url)?;
    let trade = Arc::new(QueuedTradeSearch::new(
        PoeTradeClient::new(
            &config.trade.url,
            config.trade.contact.as_deref(),
            config.trade.min_interval,
            config.trade.rate_margin_percent,
        )?,
        config.trade.queue_size,
    ));
    // Four missed refreshes in a row and the rates are treated as unknown.
    let cache = Arc::new(CachedRateSource::new(
        Arc::new(scout),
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
    let pricing = Arc::new(PricingService::new(
        trade.clone(),
        cache.clone(),
        snapshots.clone(),
        Arc::new(SystemClock),
    ));

    let router = inbound::http::router(pool)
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
        stop,
        refresher,
    })
}
