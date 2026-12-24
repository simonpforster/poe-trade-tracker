//! Register many searches at once, for a service that tracks a board of them.

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use poe_trade_tracker_application::port::search_repo::SearchRecord;
use poe_trade_tracker_domain::search::{PUBLIC_ID_BYTES, Search};

use super::ApiState;
use super::cache::{self, Cache};
use super::dto::{RealmName, RegisterByLink, RegisterByQuery, RegisterRequest, StateName, hex};
use super::error::{ApiError, Kind, Problem, json_position};
use super::searches::{NEW_SEARCH_INTERVAL_S, search_of};
use super::service::Service;

/// The most searches in one batch.
pub const MAX_SEARCHES: usize = 200;

/// A batch of registrations.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchRequest {
    /// At most 200 items, each a link or a query as for `POST /searches`, but without
    /// `client`: a batch is no user's view.
    #[schema(value_type = Vec<BatchItem>)]
    pub searches: Vec<serde_json::Value>,
}

/// One search to register: a link or a query. `client` is not accepted.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum BatchItem {
    Link(BatchByLink),
    Query(BatchByQuery),
}

/// Register by a trade site link.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchByLink {
    /// A `pathofexile.com/trade` or `/trade2` search link.
    #[schema(example = "https://www.pathofexile.com/trade2/search/poe2/Standard/abc123")]
    pub link: String,
}

/// Register by the query itself.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchByQuery {
    pub realm: RealmName,
    pub league: String,
    /// The trade site's query object, or the request body that wraps it as `{"query": …}`.
    #[schema(value_type = Object)]
    pub query: serde_json::Value,
}

impl From<BatchItem> for RegisterRequest {
    fn from(item: BatchItem) -> Self {
        match item {
            BatchItem::Link(by) => Self::Link(RegisterByLink {
                link: by.link,
                client: None,
            }),
            BatchItem::Query(by) => Self::Query(RegisterByQuery {
                realm: by.realm,
                league: by.league,
                query: by.query,
                client: None,
            }),
        }
    }
}

/// What became of one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ItemResult {
    /// Newly tracked by this batch. A success.
    Created,
    /// Already tracked, or repeated earlier in this batch. A success.
    Existing,
    /// Not registered; see `problem`.
    Invalid,
}

/// The answer for the item at `index` of the request. Every field is always present.
#[derive(Debug, Serialize, ToSchema)]
pub struct BatchItemResult {
    /// Position of the item in the request, from 0.
    pub index: usize,
    pub result: ItemResult,
    /// 32 lowercase hex characters; null for an invalid item.
    #[schema(
        required = true,
        nullable = true,
        example = "00112233445566778899aabbccddeeff"
    )]
    pub id: Option<String>,
    /// The search's state as it is; null for an invalid item.
    #[schema(required = true, nullable = true)]
    pub state: Option<StateName>,
    /// Why the item is invalid, as the single `POST /searches` would answer it (same
    /// `type` and `status`, never the request's text); null for a valid item.
    #[schema(required = true, nullable = true)]
    pub problem: Option<Problem>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BatchResponse {
    /// One per item, in request order.
    pub results: Vec<BatchItemResult>,
}

/// Register up to 200 searches in one call.
///
/// Needs a service token. Safe to retry: it is idempotent by content, and `created` and
/// `existing` both mean the search is tracked. A repeat inside the batch is `existing` with
/// the same id. A new search is `pending` and due now, behind anything already overdue; it
/// never takes an immediate snapshot and never uses the interactive allowance.
///
/// Unlike `POST /searches` (with or without a token), which wakes a tracked dormant search, a
/// batch does **not**: it is reported `existing` with `state: dormant`. Pre-registering in
/// bulk is not interest in the prices; to revive a search, send a `keepalive` to
/// `POST /views`.
///
/// The answer is 200 whatever the items: an item that is not an object, has both a link and a
/// query, carries `client`, or is not a valid search is `invalid` with its `problem`, and
/// the others are still registered. A body that is not JSON, has no `searches` array, or has
/// more than 200 items is a 400 `invalid-body`.
///
/// On a 500 the items in earlier chunks stay registered (the write is split to keep the
/// database lock short); retrying the whole batch is safe, and they come back `existing`.
#[utoipa::path(
    post,
    path = "/api/v1/searches/batch",
    operation_id = "register_searches",
    tag = "searches",
    request_body = BatchRequest,
    security(("serviceToken" = [])),
    responses(
        (status = 200, description = "One result per item, in request order.", body = BatchResponse,
            headers(("Cache-Control" = String, description = "`no-store`"))),
        (status = 400, description = "`invalid-body`: not JSON, no `searches` array, or more than 200 items. A malformed `Authorization` header (a Bearer token with characters a token can't have, or more than one header) is `malformed-authorization`.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer error=\"invalid_request\"`, only for a malformed `Authorization` header (RFC 6750 section 3.1)."))),
        (status = 401, description = "No token, another scheme, or a Bearer token that is not known.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer`, or `Bearer error=\"invalid_token\"` for a token that is not known (RFC 6750 section 3)."))),
        (status = 413, description = "The body is over 2 MiB (`body-too-large`).", body = Problem, content_type = "application/problem+json"),
        (status = 415, description = "The Content-Type is not `application/json` (parameters such as a charset are fine).", body = Problem, content_type = "application/problem+json",
            headers(("Accept-Post" = String, description = "`application/json`"))),
        (status = 500, description = "Storage failed. Items in earlier chunks of the batch stay registered; retry the whole batch, and they come back `existing`.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn register(
    State(state): State<ApiState>,
    Service(_service): Service,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let body = body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            ApiError::new(Kind::BodyTooLarge, "the body is over 2 MiB")
        }
        _ => ApiError::new(Kind::InvalidBody, "the body could not be read"),
    })?;
    let items = parse(&body)?;
    let results = run(&state, items).await?;
    cache::json(
        &headers,
        StatusCode::OK,
        &BatchResponse { results },
        Cache::Never,
    )
}

/// The batch's items, each a search or the reason it is none.
fn parse(body: &[u8]) -> Result<Vec<Result<Search, ApiError>>, ApiError> {
    let request: BatchRequest = serde_json::from_slice(body).map_err(|error| {
        ApiError::new(
            Kind::InvalidBody,
            format!(
                "send {{\"searches\": [ … ]}}, each item a link or a query (at {})",
                json_position(&error)
            ),
        )
    })?;
    if request.searches.len() > MAX_SEARCHES {
        return Err(ApiError::new(
            Kind::InvalidBody,
            format!("send at most {MAX_SEARCHES} searches at a time"),
        ));
    }
    Ok(request.searches.into_iter().map(parse_item).collect())
}

fn parse_item(value: serde_json::Value) -> Result<Search, ApiError> {
    let invalid = |detail: &str| ApiError::new(Kind::InvalidBody, detail);
    if value.get("client").is_some() {
        return Err(invalid("client is not taken in a batch"));
    }
    let item: BatchItem = serde_json::from_value(value).map_err(|_| {
        invalid("send either {\"link\": …} or {\"realm\": …, \"league\": …, \"query\": …}, and nothing else")
    })?;
    search_of(item.into())
}

async fn run(
    state: &ApiState,
    items: Vec<Result<Search, ApiError>>,
) -> Result<Vec<BatchItemResult>, ApiError> {
    let now = state.clock.now();
    let mut unique: Vec<&Search> = Vec::new();
    let mut seen = HashSet::new();
    for search in items.iter().flatten() {
        if seen.insert(search.public_id()) {
            unique.push(search);
        }
    }
    let public: Vec<_> = unique.iter().map(|s| s.public_id()).collect();
    let mut records: HashMap<[u8; PUBLIC_ID_BYTES], SearchRecord> =
        state.searches.find_many(&public).await?;
    let missing: Vec<Search> = unique
        .iter()
        .filter(|s| !records.contains_key(&s.public_id()))
        .map(|s| (*s).clone())
        .collect();
    let mut created = HashSet::new();
    if !missing.is_empty() {
        let done = state
            .searches
            .register_many(&missing, NEW_SEARCH_INTERVAL_S, now)
            .await?;
        for registration in done {
            // Someone else may have registered it since the lookup: then it is existing.
            if registration.created {
                created.insert(registration.search.public_id);
            }
            records.insert(registration.search.public_id, registration.search);
        }
    }

    let mut reported = HashSet::new();
    Ok(items
        .into_iter()
        .enumerate()
        .map(|(index, item)| match item {
            Err(error) => BatchItemResult {
                index,
                result: ItemResult::Invalid,
                id: None,
                state: None,
                problem: Some(error.into_problem()),
            },
            Ok(search) => {
                let public = search.public_id();
                let first = reported.insert(public);
                let result = if first && created.contains(&public) {
                    ItemResult::Created
                } else {
                    ItemResult::Existing
                };
                BatchItemResult {
                    index,
                    result,
                    id: Some(hex(&public)),
                    state: records.get(&public).map(|r| r.state.into()),
                    problem: None,
                }
            }
        })
        .collect())
}

#[cfg(any(test, feature = "fuzzing"))]
pub(super) fn parses(body: &[u8]) -> Option<usize> {
    parse(body).ok().map(|items| items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "https://www.pathofexile.com/trade2/search/poe2/Standard/abc123";

    fn kind_of(body: &str) -> Kind {
        parse(body.as_bytes()).err().unwrap().kind()
    }

    #[test]
    fn a_bad_shape_is_invalid_body() {
        for body in [
            "",
            "[]",
            "{}",
            r#"{"searches":{}}"#,
            r#"{"searches":[],"x":1}"#,
        ] {
            assert_eq!(kind_of(body), Kind::InvalidBody, "{body}");
        }
    }

    #[test]
    fn the_batch_is_bounded() {
        let batch = |n: usize| format!(r#"{{"searches":[{}]}}"#, vec!["1"; n].join(","));
        assert_eq!(
            parse(batch(MAX_SEARCHES).as_bytes()).unwrap().len(),
            MAX_SEARCHES
        );
        assert_eq!(kind_of(&batch(MAX_SEARCHES + 1)), Kind::InvalidBody);
    }

    #[test]
    fn a_bad_item_is_its_own_problem_and_spares_the_others() {
        let body = format!(
            r#"{{"searches":[{{"link":"{LINK}","client":"00112233445566778899aabbccddeeff"}},{{"nope":1}},7,{{"link":"{LINK}","realm":"poe2","league":"L","query":{{}}}}]}}"#
        );
        let items = parse(body.as_bytes()).unwrap();
        assert_eq!(items.len(), 4);
        assert!(
            items
                .iter()
                .all(|i| i.as_ref().is_err_and(|e| e.kind() == Kind::InvalidBody))
        );
    }
}
