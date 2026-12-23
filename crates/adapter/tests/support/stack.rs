//! The wiring the HTTP test files share: repositories over a fresh `SQLite` file, the stub trade
//! site and demand recorder, and a server on a local port.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use sqlx::SqlitePool;
use tokio::net::TcpListener;

use poe_trade_tracker_adapter::config::ApiConfig;
use poe_trade_tracker_adapter::connect_database;
use poe_trade_tracker_adapter::inbound::http::api::{ApiPorts, ApiState};
use poe_trade_tracker_adapter::outbound::persistence::{
    SqliteLeagueRepository, SqliteSearchRepository, SqliteSnapshotRepository,
};
use poe_trade_tracker_application::port::clock::Clock;
use poe_trade_tracker_application::port::search_repo::SearchRecord;
use poe_trade_tracker_application::port::status::{TradeState, TradeStatus};
use poe_trade_tracker_application::port::trade_search::{SearchListings, TradeError};
use poe_trade_tracker_application::testing::{RecordingDemand, StubRateSource, StubTradeSearch};
use poe_trade_tracker_application::usecase::items::ItemCatalog;
use poe_trade_tracker_application::usecase::pricing::{PriceSearch, PricingService};
use poe_trade_tracker_application::usecase::status::{SchedulerReport, StatusService};

/// A trade status a test can change after the app is built.
#[derive(Default)]
pub struct SettableTradeStatus(pub std::sync::Mutex<TradeState>);

impl TradeStatus for SettableTradeStatus {
    fn trade_status(&self) -> TradeState {
        *self.0.lock().unwrap()
    }
}

pub struct Stack {
    pub pool: SqlitePool,
    pub searches: Arc<SqliteSearchRepository>,
    pub snapshots: Arc<SqliteSnapshotRepository>,
    pub leagues: Arc<SqliteLeagueRepository>,
    pub trade: Arc<StubTradeSearch>,
    pub demand: Arc<RecordingDemand>,
    /// What the status reads; a test attaches a scheduler to it with `with_report`.
    pub report: Arc<SchedulerReport>,
    pub trade_status: Arc<SettableTradeStatus>,
    pub items: Arc<ItemCatalog>,
    _dir: tempfile::TempDir,
}

impl Stack {
    /// `answers` are what the stub trade site says to searches, in order.
    pub async fn open(answers: Vec<Result<SearchListings, TradeError>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pool = connect_database(dir.path().join("test.db")).await.unwrap();
        Self {
            searches: Arc::new(SqliteSearchRepository::new(pool.clone())),
            snapshots: Arc::new(SqliteSnapshotRepository::new(pool.clone())),
            leagues: Arc::new(SqliteLeagueRepository::new(pool.clone())),
            trade: Arc::new(StubTradeSearch::answering(answers)),
            demand: Arc::new(RecordingDemand::default()),
            report: Arc::default(),
            trade_status: Arc::default(),
            items: Arc::default(),
            pool,
            _dir: dir,
        }
    }

    pub fn pricing(&self, rates: StubRateSource, clock: Arc<dyn Clock>) -> PricingService {
        PricingService::new(
            self.trade.clone(),
            Arc::new(rates),
            self.snapshots.clone(),
            clock,
        )
    }

    pub fn api_state(
        &self,
        pricing: Arc<dyn PriceSearch>,
        clock: Arc<dyn Clock>,
        config: &ApiConfig,
    ) -> ApiState {
        ApiState::new(
            ApiPorts {
                searches: self.searches.clone(),
                snapshots: self.snapshots.clone(),
                leagues: self.leagues.clone(),
                pricing,
                demand: self.demand.clone(),
                status: Arc::new(StatusService::new(
                    self.trade_status.clone(),
                    self.report.clone(),
                    clock.clone(),
                )),
                items: self.items.clone(),
                clock,
            },
            config,
        )
    }
}

/// Serves `app` on a local port and returns its base URL. Dual-stack where the machine has
/// IPv6, so IPv4 peers arrive as mapped addresses.
pub async fn serve(app: Router) -> String {
    let listener = match TcpListener::bind("[::]:0").await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind("127.0.0.1:0").await.unwrap(),
    };
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The id a search has in URLs: its public id in lowercase hex.
pub fn public_hex(record: &SearchRecord) -> String {
    use std::fmt::Write as _;
    record.public_id.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}
