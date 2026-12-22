pub mod config;
pub mod inbound;
pub mod outbound;

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use config::AppConfig;
use outbound::rates::{CachedRateSource, Poe2ScoutClient};
use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};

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
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        // Fails a health check in seconds, not sqlx's default 30.
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with(options)
        .await?;

    sqlx::migrate!("../../migrations").run(&pool).await?;
    Ok(pool)
}

/// The router and the background work behind it. Dropping it stops that work;
/// [`App::shutdown`] also waits for it.
pub struct App {
    pub router: Router,
    /// Current rates from memory, refreshed in the background.
    pub rates: Arc<dyn RateSource>,
    stop: watch::Sender<()>,
    refresher: JoinHandle<()>,
}

impl App {
    pub async fn shutdown(self) {
        drop(self.stop);
        if let Err(error) = self.refresher.await {
            tracing::error!(%error, "the rate refresher ended abnormally");
        }
    }
}

/// The router with its middleware, and the rate refresh task.
///
/// # Errors
///
/// Returns the error when the rate source's client can't be built.
pub fn build_app(pool: SqlitePool, config: &AppConfig) -> Result<App, RateError> {
    let scout = Poe2ScoutClient::new(&config.poe2scout_url)?;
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

    let router = inbound::http::router(pool)
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(CatchPanicLayer::new());
    Ok(App {
        router,
        rates: cache,
        stop,
        refresher,
    })
}
