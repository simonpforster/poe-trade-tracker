//! Leagues, and browsing the searches of one.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};

use poe_trade_tracker_application::port::search_repo::{BrowseSort, Cursor, MAX_PAGE, SearchId};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

use super::ApiState;
use super::cache::{self, Cache};
use super::dto::{self, LeagueList, RealmName, SearchPage, Unit};
use super::error::{ApiError, Kind, Problem};
use super::extract::{P, Params, Q};

const DEFAULT_PAGE: u32 = 50;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LeaguesParams {
    /// Only this realm's leagues.
    realm: Option<RealmName>,
}

impl Params for LeaguesParams {
    const NAMES: &'static str = "realm";
}

/// The leagues of both realms, oldest first.
#[utoipa::path(
    get,
    path = "/api/v1/leagues",
    operation_id = "list_leagues",
    tag = "leagues",
    params(LeaguesParams),
    responses(
        (status = 200, description = "Leagues with their state.", body = LeagueList, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "How long the answer may be reused: a minute for recent data, five for leagues, immutable for closed history ranges."))),
        (status = 400, description = "Bad parameter.", body = Problem, content_type = "application/problem+json"),
        (status = 304, description = "Not modified: If-None-Match matched the ETag. No body."),
        (status = 429, description = "Over the request rate limit of the CDN in front of the service, which sets Retry-After.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn list(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Q(params): Q<LeaguesParams>,
) -> Result<Response, ApiError> {
    let wanted = params.realm.map(Realm::from);
    let leagues = state
        .leagues
        .list()
        .await?
        .iter()
        .filter(|l| wanted.is_none_or(|realm| l.realm == realm))
        .map(dto::League::from)
        .collect();
    cache::json(
        &headers,
        StatusCode::OK,
        &LeagueList { leagues },
        Cache::Medium,
    )
}

#[derive(Debug, Clone, Copy, Default, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    /// Most distinct viewers over the last 7 days first. Best effort: scores move between pages.
    #[default]
    Popular,
    /// Newest first.
    Recent,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BrowseParams {
    /// Default `popular`.
    #[serde(default)]
    sort: Sort,
    /// `next_cursor` of the previous page.
    cursor: Option<String>,
    /// Page size, 1 to 100. Default 50.
    limit: Option<u32>,
    /// The unit of the prices. Default `base`.
    #[serde(default)]
    unit: Unit,
}

impl Params for BrowseParams {
    const NAMES: &'static str = "sort, cursor, limit, unit";
}

/// The searches of one league, a page at a time.
///
/// Does not count as a view of any of them.
#[utoipa::path(
    get,
    path = "/api/v1/leagues/{realm}/{league}/searches",
    operation_id = "browse_league",
    tag = "leagues",
    params(
        ("realm" = RealmName, Path, description = "poe1 or poe2"),
        ("league" = String, Path, description = "The league's name, percent-encoded"),
        BrowseParams,
    ),
    responses(
        (status = 200, description = "A page of searches.", body = SearchPage, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "How long the answer may be reused: a minute for recent data, five for leagues, immutable for closed history ranges."))),
        (status = 400, description = "Bad realm, cursor or parameter.", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such league.", body = Problem, content_type = "application/problem+json"),
        (status = 304, description = "Not modified: If-None-Match matched the ETag. No body."),
        (status = 429, description = "Over the request rate limit of the CDN in front of the service, which sets Retry-After.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn browse(
    State(state): State<ApiState>,
    headers: HeaderMap,
    P((realm, league)): P<(String, String)>,
    Q(params): Q<BrowseParams>,
) -> Result<Response, ApiError> {
    let realm = Realm::parse(&realm).ok_or_else(|| ApiError::param("the realm is poe1 or poe2"))?;
    let league = League::new(&league).map_err(|e| ApiError::param(e.to_string()))?;
    if state.leagues.find(realm, &league).await?.is_none() {
        return Err(ApiError::new(
            Kind::LeagueNotFound,
            "no search was registered in this league",
        ));
    }
    let limit = params.limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(ApiError::param(format!("limit is from 1 to {MAX_PAGE}")));
    }
    let after = params
        .cursor
        .as_deref()
        .map(|c| {
            Cursor::decode(c).ok_or_else(|| ApiError::param("the cursor is not one this API gave"))
        })
        .transpose()?;
    let sort = match params.sort {
        Sort::Popular => BrowseSort::Popular,
        Sort::Recent => BrowseSort::Recent,
    };

    let page = state
        .searches
        .browse(realm, &league, sort, after, limit)
        .await?;
    let keys: Vec<SearchId> = page.items.iter().map(|r| r.id).collect();
    let latest = state.snapshots.latest_many(&keys).await?;
    let body = SearchPage {
        items: page
            .items
            .iter()
            .map(|r| dto::Search::new(r, latest.get(&r.id), params.unit, false))
            .collect(),
        next_cursor: page.next.map(Cursor::encode),
    };
    cache::json(&headers, StatusCode::OK, &body, Cache::Short)
}
