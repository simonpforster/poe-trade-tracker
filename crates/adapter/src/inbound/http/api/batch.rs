//! Register many searches at once, for a service that tracks a board of them.

use std::collections::HashMap;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use poe_trade_tracker_application::port::search_repo::SearchRecord;
use poe_trade_tracker_domain::search::{PUBLIC_ID_BYTES, Search};

use super::ApiState;
use super::dto::{RegisterRequest, hex};
use super::error::{ApiError, ItemProblem, Kind, Problem, json_position};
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
    #[schema(value_type = Vec<RegisterRequest>)]
    pub searches: Vec<serde_json::Value>,
}

/// What became of one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    /// Newly tracked by this batch.
    Created,
    /// Already tracked, or repeated earlier in this batch.
    Existing,
    /// Not registered; see `problem`.
    Invalid,
}

/// The answer for the item at `index` of the request.
#[derive(Debug, Serialize, ToSchema)]
pub struct BatchItemResult {
    pub index: usize,
    pub status: ItemStatus,
    /// 32 lowercase hex characters; absent for an invalid item.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "00112233445566778899aabbccddeeff")]
    pub id: Option<String>,
    /// `pending`, `active`, `dormant` or `ended`; absent for an invalid item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<ItemProblem>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BatchResponse {
    /// One per item, in request order.
    pub results: Vec<BatchItemResult>,
}

/// Register up to 200 searches in one call.
///
/// Needs a service token. Idempotent by content: a search already tracked, or repeated in the
/// batch, is `existing`. A new search is `pending` and due now, behind anything already
/// overdue; it never takes an immediate snapshot and never uses the interactive allowance. A
/// dormant search is reported as it is and is **not** woken (views, keepalives and
/// single registrations wake). One bad item doesn't refuse the others.
#[utoipa::path(
    post,
    path = "/api/v1/searches/batch",
    operation_id = "register_searches",
    tag = "searches",
    request_body = BatchRequest,
    security(("serviceToken" = [])),
    responses(
        (status = 200, description = "One result per item, in request order.", body = BatchResponse),
        (status = 400, description = "Not the shape above (`invalid-body`), or more than 200 items (`too-many-items`).", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No token, or one that is not known.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer`"))),
        (status = 413, description = "The body is over 16 MiB.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn register(
    State(state): State<ApiState>,
    Service(_service): Service,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let body = body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            ApiError::new(Kind::BodyTooLarge, "the body is over 16 MiB")
        }
        _ => ApiError::new(Kind::InvalidBody, "the body could not be read"),
    })?;
    let items = parse(&body)?;
    let results = run(&state, items).await?;
    Ok((StatusCode::OK, Json(BatchResponse { results })).into_response())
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
            Kind::TooManyItems,
            format!("send at most {MAX_SEARCHES} searches at a time"),
        ));
    }
    Ok(request.searches.into_iter().map(parse_item).collect())
}

fn parse_item(value: serde_json::Value) -> Result<Search, ApiError> {
    let invalid = |detail: &str| ApiError::new(Kind::InvalidBody, detail);
    let request: RegisterRequest = serde_json::from_value(value).map_err(|_| {
        invalid("send either {\"link\": …} or {\"realm\": …, \"league\": …, \"query\": …}, and nothing else")
    })?;
    if request.client().is_some() {
        return Err(invalid("client is not taken in a batch"));
    }
    search_of(request)
}

async fn run(
    state: &ApiState,
    items: Vec<Result<Search, ApiError>>,
) -> Result<Vec<BatchItemResult>, ApiError> {
    let now = state.clock.now();
    let mut unique: Vec<&Search> = Vec::new();
    let mut seen: HashMap<[u8; PUBLIC_ID_BYTES], usize> = HashMap::new();
    for search in items.iter().flatten() {
        seen.entry(search.public_id()).or_insert_with(|| {
            unique.push(search);
            unique.len() - 1
        });
    }
    let public: Vec<_> = unique.iter().map(|s| s.public_id()).collect();
    let mut records: HashMap<[u8; PUBLIC_ID_BYTES], SearchRecord> =
        state.searches.find_many(&public).await?;
    let missing: Vec<Search> = unique
        .iter()
        .filter(|s| !records.contains_key(&s.public_id()))
        .map(|s| (*s).clone())
        .collect();
    let mut created: Vec<[u8; PUBLIC_ID_BYTES]> = Vec::new();
    if !missing.is_empty() {
        let done = state
            .searches
            .register_many(&missing, NEW_SEARCH_INTERVAL_S, now)
            .await?;
        for registration in done {
            // Someone else may have registered it since the lookup: then it is existing.
            if registration.created {
                created.push(registration.search.public_id);
            }
            records.insert(registration.search.public_id, registration.search);
        }
    }

    let mut reported = std::collections::HashSet::new();
    Ok(items
        .into_iter()
        .enumerate()
        .map(|(index, item)| match item {
            Err(error) => BatchItemResult {
                index,
                status: ItemStatus::Invalid,
                id: None,
                state: None,
                problem: Some(error.into_item_problem()),
            },
            Ok(search) => {
                let public = search.public_id();
                let first = reported.insert(public);
                let status = if first && created.contains(&public) {
                    ItemStatus::Created
                } else {
                    ItemStatus::Existing
                };
                BatchItemResult {
                    index,
                    status,
                    id: Some(hex(&public)),
                    state: records.get(&public).map(|r| r.state.as_str().to_string()),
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
        assert_eq!(kind_of(&batch(MAX_SEARCHES + 1)), Kind::TooManyItems);
    }

    #[test]
    fn a_bad_item_is_its_own_problem_and_spares_the_others() {
        let body = format!(
            r#"{{"searches":[{{"link":"{LINK}","client":"00112233445566778899aabbccddeeff"}},{{"nope":1}},7]}}"#
        );
        let items = parse(body.as_bytes()).unwrap();
        assert_eq!(items.len(), 3);
        assert!(
            items
                .iter()
                .all(|i| i.as_ref().is_err_and(|e| e.kind() == Kind::InvalidBody))
        );
    }
}
