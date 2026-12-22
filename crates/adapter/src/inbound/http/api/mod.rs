//! REST API v1: JSON under `/api/v1`, its `OpenAPI` 3.1 spec and a docs page (ADR 0003).

mod cache;
mod client;
mod docs;
mod dto;
mod error;
mod extract;
mod history;
mod leagues;
mod limits;
mod openapi;
mod searches;

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};

use poe_trade_tracker_application::port::clock::Clock;
use poe_trade_tracker_application::port::demand::DemandRecorder;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::search_repo::SearchRepository;
use poe_trade_tracker_application::port::snapshot_repo::SnapshotRepository;
use poe_trade_tracker_application::usecase::pricing::PriceSearch;

use crate::config::ApiConfig;

pub use openapi::{API_VERSION, spec_json};

/// The registration body is a link or a query of at most 64 KiB; this leaves room for escaping.
const REGISTER_BODY_LIMIT: usize = 256 * 1024;

/// What the handlers need. Cheap to clone.
#[derive(Clone)]
pub struct ApiState {
    pub searches: Arc<dyn SearchRepository>,
    pub snapshots: Arc<dyn SnapshotRepository>,
    pub leagues: Arc<dyn LeagueRepository>,
    /// Prices a new search's first snapshot.
    pub pricing: Arc<dyn PriceSearch>,
    pub demand: Arc<dyn DemandRecorder>,
    pub clock: Arc<dyn Clock>,
    limits: Arc<limits::Limits>,
    clients: Arc<client::ClientResolver>,
}

/// The ports the API stands on.
pub struct ApiPorts {
    pub searches: Arc<dyn SearchRepository>,
    pub snapshots: Arc<dyn SnapshotRepository>,
    pub leagues: Arc<dyn LeagueRepository>,
    pub pricing: Arc<dyn PriceSearch>,
    pub demand: Arc<dyn DemandRecorder>,
    pub clock: Arc<dyn Clock>,
}

impl ApiState {
    #[must_use]
    pub fn new(ports: ApiPorts, config: &ApiConfig) -> Self {
        Self {
            searches: ports.searches,
            snapshots: ports.snapshots,
            leagues: ports.leagues,
            pricing: ports.pricing,
            demand: ports.demand,
            clock: ports.clock,
            limits: Arc::new(limits::Limits::new(config)),
            clients: Arc::new(client::ClientResolver::new(config)),
        }
    }
}

pub fn router(state: ApiState) -> Router {
    Router::new()
        .route(
            "/api/v1/searches",
            post(searches::register).layer(DefaultBodyLimit::max(REGISTER_BODY_LIMIT)),
        )
        .route("/api/v1/searches/{id}", get(searches::get))
        .route("/api/v1/searches/{id}/history", get(history::history))
        .route("/api/v1/searches/{id}/listings", get(searches::listings))
        .route("/api/v1/latest", get(history::latest))
        .route("/api/v1/leagues", get(leagues::list))
        .route(
            "/api/v1/leagues/{realm}/{league}/searches",
            get(leagues::browse),
        )
        .route("/api/v1/openapi.json", get(openapi::serve))
        .route("/api/v1/docs", get(docs::page))
        .with_state(state)
}
