//! Register a search, read one, read its listings.

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use utoipa::IntoParams;

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_application::port::demand::ClientKey;
use poe_trade_tracker_application::port::search_repo::{DueSearch, SearchRecord};
use poe_trade_tracker_application::port::trade_search::TradePriority;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::state::SearchState;

use super::ApiState;
use super::cache::{self, Cache};
use super::client::Client;
use super::dto::{self, ListingEntry, ListingList, RegisterRequest, Unit};
use super::error::{ApiError, Kind, Problem};
use super::extract::{P, Q, parse_id};

/// A new search is refreshed hourly until demand sets its tier (ADR 0003).
const NEW_SEARCH_INTERVAL_S: u32 = 3_600;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchParams {
    /// The unit of the prices in `latest`.
    #[serde(default)]
    unit: Unit,
    /// `query` adds the canonical query to the answer.
    include: Option<Include>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Include {
    Query,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct UnitParam {
    /// The unit of the prices.
    #[serde(default)]
    unit: Unit,
}

/// Register a search from a link or a query. Idempotent.
///
/// A search that is already tracked answers 200 and counts against no limit. A new one answers
/// 201 and, within the interactive share of the trade budget, is priced before the answer, so
/// `latest` is filled; otherwise it is `pending` and its first snapshot comes with the schedule.
#[utoipa::path(
    post,
    path = "/api/v1/searches",
    operation_id = "register_search",
    tag = "searches",
    request_body = RegisterRequest,
    responses(
        (status = 201, description = "A new search.", body = dto::Search,
            headers(("Location" = String, description = "The search's URL"))),
        (status = 200, description = "Already tracked.", body = dto::Search,
            headers(("Location" = String, description = "The search's URL"))),
        (status = 400, description = "Not a trade search, an id that can't be read, an account filter, an oversize or invalid query, or an invalid body.", body = Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 256 KiB.", body = Problem, content_type = "application/problem+json"),
        (status = 429, description = "This client registered too many new searches.", body = Problem, content_type = "application/problem+json",
            headers(("Retry-After" = u64, description = "Seconds until a place frees"))),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn register(
    State(state): State<ApiState>,
    Client(client): Client,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let body = body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            ApiError::new(Kind::BodyTooLarge, "the body is over 256 KiB")
        }
        _ => ApiError::new(Kind::InvalidBody, "the body could not be read"),
    })?;
    let search = parse_registration(&body)?;
    let (record, created) = register_search(&state, client, &search)
        .await
        .map_err(|error| match error {
            RegisterError::RateLimited(wait) => ApiError::rate_limited(wait),
            RegisterError::Repo(error) => error.into(),
        })?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    answer(&state, &headers, status, &record).await
}

/// Why a registration was refused.
pub enum RegisterError {
    /// This client or the service registered too many; seconds until there is room.
    RateLimited(u64),
    Repo(RepoError),
}

impl From<RepoError> for RegisterError {
    fn from(error: RepoError) -> Self {
        Self::Repo(error)
    }
}

/// Register `search` for `client`, the one way in for the API and the pages: a tracked
/// search is returned as it is (not counted against any limit); a new one is stored and,
/// within the interactive share of the trade budget, priced before returning. The flag is
/// whether it is new.
///
/// # Errors
///
/// Returns the wait when a registration limit is reached, or the storage error.
pub async fn register_search(
    state: &ApiState,
    client: ClientKey,
    search: &Search,
) -> Result<(SearchRecord, bool), RegisterError> {
    let now = state.clock.now();
    if let Some(record) = state.searches.find(&search.public_id()).await? {
        return Ok((record, false));
    }
    state
        .limits
        .reserve_registration(client, now)
        .map_err(RegisterError::RateLimited)?;
    let registration = match state
        .searches
        .register(search, NEW_SEARCH_INTERVAL_S, now)
        .await
    {
        Ok(r) => r,
        Err(error) => {
            state.limits.refund_registration(client, now);
            return Err(error.into());
        }
    };
    if !registration.created {
        // Someone registered it between our lookup and now.
        state.limits.refund_registration(client, now);
        return Ok((registration.search, false));
    }

    let mut record = registration.search;
    if record.state == SearchState::Pending && state.limits.take_interactive(now) {
        let due = DueSearch {
            id: record.id,
            search: search.clone(),
            state: record.state,
            interval_s: record.interval_s,
            next_due: record.next_due,
            last_view: record.last_view,
            demand_score: record.demand_score,
        };
        match tokio::time::timeout(
            state.first_snapshot_wait,
            state.pricing.price(&due, TradePriority::Interactive),
        )
        .await
        {
            Ok(Ok(_)) => {
                if let Some(fresh) = state.searches.find(&search.public_id()).await? {
                    record = fresh;
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "first snapshot failed; the search stays pending");
            }
            Err(_) => tracing::warn!("first snapshot took too long; the search stays pending"),
        }
    }
    Ok((record, true))
}

async fn answer(
    state: &ApiState,
    headers: &HeaderMap,
    status: StatusCode,
    record: &SearchRecord,
) -> Result<Response, ApiError> {
    let latest = state.snapshots.latest_many(&[record.id]).await?;
    let body = dto::Search::new(record, latest.get(&record.id), Unit::Base, false);
    let mut response = cache::json(headers, status, &body, Cache::Never)?;
    let url = format!("/api/v1/searches/{}", dto::hex(&record.public_id));
    if let Ok(location) = HeaderValue::from_str(&url) {
        response.headers_mut().insert(header::LOCATION, location);
    }
    Ok(response)
}

fn parse_registration(body: &[u8]) -> Result<Search, ApiError> {
    let invalid = |detail: String| ApiError::new(Kind::InvalidBody, detail);
    if let Err(error) = serde_json::from_slice::<serde_json::Value>(body) {
        return Err(invalid(format!("the body is not JSON: {error}")));
    }
    let request: RegisterRequest = serde_json::from_slice(body).map_err(|_| {
        invalid(
            "send either {\"link\": …} or {\"realm\": …, \"league\": …, \"query\": …}, and nothing else"
                .into(),
        )
    })?;
    match request {
        RegisterRequest::Link(by) => Ok(Search::from_link(&by.link)?),
        RegisterRequest::Query(by) => {
            let league = League::new(&by.league).map_err(|e| invalid(e.to_string()))?;
            Ok(Search::new(by.realm.into(), league, by.query)?)
        }
    }
}

/// A search, its state and its latest price.
///
/// Counts as a view of the search (it keeps the search fresh).
#[utoipa::path(
    get,
    path = "/api/v1/searches/{id}",
    operation_id = "get_search",
    tag = "searches",
    params(("id" = String, Path, description = "32 lowercase hex characters"), SearchParams),
    responses(
        (status = 200, description = "The search.", body = dto::Search, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "How long the answer may be reused: a minute for recent data, five for leagues, immutable for closed history ranges."))),
        (status = 400, description = "Not a search id, or a bad parameter.", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not tracked.", body = Problem, content_type = "application/problem+json"),
        (status = 304, description = "Not modified: If-None-Match matched the ETag. No body."),
        (status = 429, description = "Over the request rate limit of the CDN in front of the service, which sets Retry-After.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn get(
    State(state): State<ApiState>,
    Client(client): Client,
    headers: HeaderMap,
    P(id): P<String>,
    Q(params): Q<SearchParams>,
) -> Result<Response, ApiError> {
    let record = find(&state, &id).await?;
    count_view(&state, &record, client);
    let latest = state.snapshots.latest_many(&[record.id]).await?;
    let body = dto::Search::new(
        &record,
        latest.get(&record.id),
        params.unit,
        params.include.is_some(),
    );
    cache::json(&headers, StatusCode::OK, &body, Cache::Short)
}

/// The listings of a search's latest snapshot, without sellers.
///
/// Counts as a view of the search.
#[utoipa::path(
    get,
    path = "/api/v1/searches/{id}/listings",
    operation_id = "get_listings",
    tag = "searches",
    params(("id" = String, Path, description = "32 lowercase hex characters"), UnitParam),
    responses(
        (status = 200, description = "The listings, cheapest first.", body = ListingList, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "How long the answer may be reused: a minute for recent data, five for leagues, immutable for closed history ranges."))),
        (status = 400, description = "Not a search id, or a bad parameter.", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not tracked.", body = Problem, content_type = "application/problem+json"),
        (status = 304, description = "Not modified: If-None-Match matched the ETag. No body."),
        (status = 429, description = "Over the request rate limit of the CDN in front of the service, which sets Retry-After.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn listings(
    State(state): State<ApiState>,
    Client(client): Client,
    headers: HeaderMap,
    P(id): P<String>,
    Q(params): Q<UnitParam>,
) -> Result<Response, ApiError> {
    let record = find(&state, &id).await?;
    count_view(&state, &record, client);
    let snapshot = state
        .snapshots
        .latest_many(&[record.id])
        .await?
        .remove(&record.id);
    let stored = state.snapshots.latest_listings(record.id).await?;
    let per_divine = snapshot.as_ref().and_then(|s| s.base_per_divine);
    let body = ListingList {
        id: dto::hex(&record.public_id),
        currency: params.unit.currency(record.realm),
        taken_at: snapshot.map(|s| s.taken_at),
        listings: stored
            .into_iter()
            .map(|l| ListingEntry {
                rank: l.rank,
                amount: params
                    .unit
                    .convert(l.rate.map(|rate| l.amount * rate), per_divine),
                listed_amount: l.amount,
                listed_currency: l.currency,
                listed_at: l.listed_at,
                listing_id: l.listing_id,
            })
            .collect(),
    };
    cache::json(&headers, StatusCode::OK, &body, Cache::Short)
}

/// A view feeds demand, except that a client may only wake so many dormant searches an hour.
fn count_view(state: &ApiState, record: &SearchRecord, client: ClientKey) {
    if record.state == SearchState::Dormant && !state.limits.take_wake(client, state.clock.now()) {
        return;
    }
    state.demand.record_view(record.id, client);
}

pub(super) async fn find(state: &ApiState, id: &str) -> Result<SearchRecord, ApiError> {
    let public = parse_id(id)?;
    state
        .searches
        .find(&public)
        .await?
        .ok_or_else(|| ApiError::new(Kind::SearchNotFound, "no search has this id"))
}
