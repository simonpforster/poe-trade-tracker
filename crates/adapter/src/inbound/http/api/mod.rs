//! REST API v1: JSON under `/api/v1`, its `OpenAPI` 3.1 spec and a docs page (ADR 0003).

mod batch;
mod cache;
mod client;
mod docs;
pub(crate) mod dto;
mod error;
mod extract;
#[cfg(any(test, feature = "fuzzing"))]
pub mod fuzzing;
mod history;
mod item_types;
mod leagues;
mod limits;
mod openapi;
mod searches;
mod service;
mod status;
mod views;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, any, get, post};

use poe_trade_tracker_application::port::clock::Clock;
use poe_trade_tracker_application::port::demand::{ClientKey, DemandRecorder};
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::search_repo::{SearchRecord, SearchRepository};
use poe_trade_tracker_application::port::snapshot_repo::SnapshotRepository;
use poe_trade_tracker_application::usecase::items::ItemCatalog;
use poe_trade_tracker_application::usecase::pricing::PriceSearch;
use poe_trade_tracker_application::usecase::status::ReadStatus;
use poe_trade_tracker_domain::state::SearchState;

use crate::config::ApiConfig;
use error::{ApiError, Kind};

pub(crate) use cache::matches as etag_matches;
pub(crate) use client::Client;
pub(crate) use dto::{Unit, hex};
pub(crate) use extract::parse_id;
pub use openapi::{API_VERSION, spec_json};
pub use searches::{RegisterError, register_search};

/// A views batch is at most 500 items of about 100 bytes; this leaves room for escaping.
const VIEWS_BODY_LIMIT: usize = 128 * 1024;

/// The registration body is a link or a query of at most 64 KiB; this leaves room for escaping.
const REGISTER_BODY_LIMIT: usize = 256 * 1024;
/// A batch is 200 registrations; most are links or small queries.
const BATCH_BODY_LIMIT: usize = 2 * 1024 * 1024;
/// The registration answers without its first snapshot after this long.
const FIRST_SNAPSHOT_WAIT: Duration = Duration::from_secs(15);

/// What the handlers need. Cheap to clone.
#[derive(Clone)]
pub struct ApiState {
    pub searches: Arc<dyn SearchRepository>,
    pub snapshots: Arc<dyn SnapshotRepository>,
    pub leagues: Arc<dyn LeagueRepository>,
    /// Prices a new search's first snapshot.
    pub pricing: Arc<dyn PriceSearch>,
    pub demand: Arc<dyn DemandRecorder>,
    pub status: Arc<dyn ReadStatus>,
    pub items: Arc<ItemCatalog>,
    pub clock: Arc<dyn Clock>,
    /// How long a registration waits for the first snapshot before answering `pending`.
    pub first_snapshot_wait: Duration,
    pub(crate) limits: Arc<limits::Limits>,
    pub(crate) item_types: Arc<item_types::Rendered>,
    pub(crate) clients: Arc<client::ClientResolver>,
    pub(crate) service_tokens: Arc<service::ServiceTokens>,
}

/// The ports the API stands on.
pub struct ApiPorts {
    pub searches: Arc<dyn SearchRepository>,
    pub snapshots: Arc<dyn SnapshotRepository>,
    pub leagues: Arc<dyn LeagueRepository>,
    pub pricing: Arc<dyn PriceSearch>,
    pub demand: Arc<dyn DemandRecorder>,
    pub status: Arc<dyn ReadStatus>,
    pub items: Arc<ItemCatalog>,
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
            status: ports.status,
            items: ports.items,
            clock: ports.clock,
            first_snapshot_wait: FIRST_SNAPSHOT_WAIT,
            limits: Arc::new(limits::Limits::new(config)),
            item_types: Arc::default(),
            clients: Arc::new(client::ClientResolver::new(config)),
            service_tokens: Arc::new(service::ServiceTokens::new(config)),
        }
    }

    /// A view feeds demand, except that a client may only wake so many dormant searches an hour.
    pub(crate) fn count_view(&self, record: &SearchRecord, client: ClientKey) {
        if record.state == SearchState::Dormant && !self.limits.take_wake(&client, self.clock.now())
        {
            return;
        }
        self.demand.record_view(record.id, client);
    }
}

pub fn router(state: ApiState) -> Router {
    Router::new()
        .route(
            "/api/v1/searches",
            post(searches::register)
                .layer(DefaultBodyLimit::max(REGISTER_BODY_LIMIT))
                .layer(middleware::from_fn(json_only))
                .fallback(only("POST")),
        )
        .route(
            "/api/v1/searches/batch",
            post(batch::register)
                .layer(DefaultBodyLimit::max(BATCH_BODY_LIMIT))
                .layer(middleware::from_fn(json_only))
                .fallback(only("POST")),
        )
        .route(
            "/api/v1/views",
            post(views::report)
                .layer(DefaultBodyLimit::max(VIEWS_BODY_LIMIT))
                .layer(middleware::from_fn(json_only))
                .fallback(only("POST")),
        )
        .route("/api/v1/searches/{id}", read(searches::get))
        .route("/api/v1/searches/{id}/history", read(history::history))
        .route("/api/v1/searches/{id}/listings", read(searches::listings))
        .route("/api/v1/latest", read(history::latest))
        .route("/api/v1/leagues", read(leagues::list))
        .route(
            "/api/v1/leagues/{realm}/{league}/searches",
            read(leagues::browse),
        )
        .route("/api/v1/item-types", read(item_types::get))
        .route("/api/v1/status", read(status::get))
        .route("/api/v1/openapi.json", read(openapi::serve))
        .route("/api/v1/docs", read(docs::page))
        .route("/api/v1/{*path}", any(unknown_route))
        .with_state(state)
}

/// A POST body must be `application/json` (parameters such as a charset are fine), which also
/// keeps a cross-site HTML form post from spending a client's budget: a form can't send it.
async fn json_only(request: Request, next: Next) -> Response {
    let json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    if request.method() == Method::POST && !json {
        return ApiError::new(
            Kind::UnsupportedMediaType,
            "send the body as Content-Type: application/json",
        )
        .into_response();
    }
    next.run(request).await
}

/// A read-only endpoint: other methods get problem JSON, not axum's empty 405.
fn read<H, T>(handler: H) -> MethodRouter<ApiState>
where
    H: axum::handler::Handler<T, ApiState>,
    T: 'static,
{
    get(handler).fallback(only("GET, HEAD"))
}

fn only(allowed: &'static str) -> impl Fn() -> std::future::Ready<Response> + Clone {
    move || {
        let mut response = ApiError::new(
            Kind::MethodNotAllowed,
            format!("this endpoint allows {allowed}"),
        )
        .into_response();
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static(allowed));
        std::future::ready(response)
    }
}

async fn unknown_route() -> ApiError {
    ApiError::new(
        Kind::RouteNotFound,
        "there is no such endpoint; see /api/v1/docs",
    )
}
