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
use poe_trade_tracker_application::port::trade_search::{TradeError, TradePriority};
use poe_trade_tracker_application::usecase::pricing::PricingError;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::refresh::MIN_REFRESH_GAP_S;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::state::SearchState;

use super::ApiState;
use super::cache::{self, Cache};
use super::client::Client;
use super::dto::{self, ListingEntry, ListingList, RegisterRequest, Unit};
use super::error::{ApiError, Kind, Problem, json_position};
use super::extract::{P, Params, Q, parse_id};
use super::service::{MaybeService, ServiceName};

/// A new search is refreshed every 3 hours, the fastest there is, until demand sets its tier
/// (ADR 0003).
pub(super) const NEW_SEARCH_INTERVAL_S: u32 = MIN_REFRESH_GAP_S;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SearchParams {
    /// The unit of the prices in `latest`.
    #[serde(default)]
    unit: Unit,
    /// `query` adds the canonical query to the answer.
    include: Option<Include>,
}

impl Params for SearchParams {
    const NAMES: &'static str = "unit, include";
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

impl Params for UnitParam {
    const NAMES: &'static str = "unit";
}

/// Register a search from a link or a query. Idempotent.
///
/// A search that is already tracked answers 200 and counts against no limit; if it is dormant,
/// the registration wakes it (as a view would, so anonymous callers stay under the wake limits).
/// A new one answers 201 and, within the interactive share of the trade budget, is priced before
/// the answer, so `latest` is filled; otherwise it is `pending` and its first snapshot comes with
/// the schedule. The request may therefore wait up to 15 seconds for that first snapshot; if the
/// trade site hasn't answered by then, the answer is still 201, with the search `pending`.
///
/// Unlike `POST /searches/batch`, this wakes a tracked dormant search; the batch never does.
///
/// With a service token the registration is exempt from every registration and wake limit
/// (only the interactive limit for an immediate first snapshot still applies: the cap, or more while the schedule has slack), and `client` may
/// name the user it is a view for. A token that is not known is a 401, never anonymous.
#[utoipa::path(
    post,
    path = "/api/v1/searches",
    operation_id = "register_search",
    tag = "searches",
    request_body = RegisterRequest,
    security((), ("serviceToken" = [])),
    responses(
        (status = 201, description = "A new search.", body = dto::Search,
            headers(("Location" = String, description = "The search's URL"))),
        (status = 200, description = "Already tracked.", body = dto::Search,
            headers(("Content-Location" = String, description = "The search's URL"))),
        (status = 400, description = "Not a trade search, an id that can't be read, an account filter, an oversize or invalid query, or an invalid body. A malformed `Authorization` header (a Bearer token with characters a token can't have, or more than one header) is `malformed-authorization`.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer error=\"invalid_request\"`, only for a malformed `Authorization` header (RFC 6750 section 3.1)."))),
        (status = 413, description = "The body is over 256 KiB.", body = Problem, content_type = "application/problem+json"),
        (status = 415, description = "The Content-Type is not `application/json` (parameters such as a charset are fine).", body = Problem, content_type = "application/problem+json",
            headers(("Accept-Post" = String, description = "`application/json`"))),
        (status = 401, description = "The Authorization header does not carry a known service token (another scheme, or a Bearer token no service has), or `client` was sent without one.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer`, or `Bearer error=\"invalid_token\"` for a token that is not known (RFC 6750 section 3)."))),
        (status = 429),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn register(
    State(state): State<ApiState>,
    Client(client): Client,
    MaybeService(service): MaybeService,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let body = body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            ApiError::new(Kind::BodyTooLarge, "the body is over 256 KiB")
        }
        _ => ApiError::new(Kind::InvalidBody, "the body could not be read"),
    })?;
    let (search, user) = parse_registration(&body, service.as_ref())?;
    let (record, created) = register_search(&state, client, &search, service.is_some())
        .await
        .map_err(|error| match error {
            RegisterError::RateLimited(wait) => ApiError::rate_limited(wait),
            RegisterError::Repo(error) => error.into(),
        })?;
    if let (Some(service), Some(user)) = (&service, user) {
        state
            .demand
            .record_view(record.id, ClientKey::delegated(service, user));
    }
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
/// search is returned as it is (not counted against any limit, but a dormant one is woken); a
/// new one is stored and, within the interactive lane (a fixed cap, or more while the schedule has slack), priced before
/// returning. The flag is whether it is new. A `service` call (a verified token) skips the
/// registration and wake limits; the interactive limit stays.
///
/// # Errors
///
/// Returns the wait when a registration limit is reached, or the storage error.
pub async fn register_search(
    state: &ApiState,
    client: ClientKey,
    search: &Search,
    service: bool,
) -> Result<(SearchRecord, bool), RegisterError> {
    let now = state.clock.now();
    if let Some(record) = state.searches.find(&search.public_id()).await? {
        if service {
            // A service asking again keeps the search alive, dormant or not.
            state.demand.record_keepalive(record.id);
        } else if record.state == SearchState::Dormant {
            state.count_view(&record, client);
        }
        return Ok((record, false));
    }
    if !service {
        state
            .limits
            .reserve_registration(client.clone(), now)
            .map_err(RegisterError::RateLimited)?;
    }
    let registration = match state
        .searches
        .register(search, NEW_SEARCH_INTERVAL_S, now)
        .await
    {
        Ok(r) => r,
        Err(error) => {
            if !service {
                state.limits.refund_registration(&client, now);
            }
            return Err(error.into());
        }
    };
    if !registration.created {
        // Someone registered it between our lookup and now.
        if !service {
            state.limits.refund_registration(&client, now);
        }
        return Ok((registration.search, false));
    }

    let mut record = registration.search;
    // Decided once per new search; reads published figures, never the database.
    let room = if record.state == SearchState::Pending {
        state.status.status().interactive_room(now)
    } else {
        None
    };
    if record.state == SearchState::Pending && state.limits.take_interactive(now, room) {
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
            Ok(Err(PricingError::InFlight | PricingError::TooSoon { .. })) => {
                // Nothing reached the site for this call: the scheduler is on it, or a
                // snapshot is there already.
                state.limits.refund_interactive(now);
                if let Some(fresh) = state.searches.find(&search.public_id()).await? {
                    record = fresh;
                }
            }
            Ok(Err(error)) => {
                // Only a full queue or an open breaker is known never to have reached the site:
                // a rate limit may be a 429 it saw, and a timeout below may still be sent later.
                if matches!(
                    error,
                    PricingError::Trade(TradeError::QueueFull | TradeError::CircuitOpen { .. })
                ) {
                    state.limits.refund_interactive(now);
                }
                if matches!(error, PricingError::Trade(TradeError::CircuitOpen { .. })) {
                    tracing::debug!(%error, "trade breaker open; the search stays pending");
                } else {
                    tracing::warn!(%error, "first snapshot failed; the search stays pending");
                }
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
    // A 201 points at the new resource; a 200 only says where the answer's representation lives
    // (RFC 9110 section 8.7), as Location on a 200 means nothing.
    let name = if status == StatusCode::CREATED {
        header::LOCATION
    } else {
        header::CONTENT_LOCATION
    };
    if let Ok(location) = HeaderValue::from_str(&url) {
        response.headers_mut().insert(name, location);
    }
    Ok(response)
}

/// The search and, for a service, the user it reports the registration as a view for.
fn parse_registration(
    body: &[u8],
    service: Option<&ServiceName>,
) -> Result<(Search, Option<[u8; 16]>), ApiError> {
    let invalid = |detail: String| ApiError::new(Kind::InvalidBody, detail);
    if let Err(error) = serde_json::from_slice::<serde_json::Value>(body) {
        return Err(invalid(format!(
            "the body is not JSON (it stops making sense at {})",
            json_position(&error)
        )));
    }
    let request: RegisterRequest = serde_json::from_slice(body).map_err(|_| {
        invalid(
            "send either {\"link\": …} or {\"realm\": …, \"league\": …, \"query\": …}, and nothing else"
                .into(),
        )
    })?;
    let user = match (request.client(), service) {
        (None, _) => None,
        (Some(_), None) => {
            return Err(ApiError::new(
                Kind::Unauthorized,
                "client is for service tokens: send Authorization: Bearer <token>",
            ));
        }
        (Some(client), Some(_)) => Some(
            parse_id(client)
                .map_err(|_| invalid("client is not 32 lowercase hex characters".into()))?,
        ),
    };
    let search = search_of(request)?;
    Ok((search, user))
}

/// The search a registration names, from its link or its query.
pub(super) fn search_of(request: RegisterRequest) -> Result<Search, ApiError> {
    Ok(match request {
        RegisterRequest::Link(by) => Search::from_link(&by.link)?,
        RegisterRequest::Query(by) => {
            let league = League::new(&by.league)
                .map_err(|e| ApiError::new(Kind::InvalidBody, e.to_string()))?;
            Search::new(by.realm.into(), league, by.query)?
        }
    })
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
        (status = 404),
        (status = 304),
        (status = 429),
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
    state.count_view(&record, client);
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
        (status = 404),
        (status = 304),
        (status = 429),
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
    state.count_view(&record, client);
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
                item: l.item.as_ref().map(dto::Item::from),
            })
            .collect(),
    };
    cache::json(&headers, StatusCode::OK, &body, Cache::Short)
}

pub(super) async fn find(state: &ApiState, id: &str) -> Result<SearchRecord, ApiError> {
    let public = parse_id(id)?;
    state
        .searches
        .find(&public)
        .await?
        .ok_or_else(|| ApiError::new(Kind::SearchNotFound, "no search has this id"))
}
