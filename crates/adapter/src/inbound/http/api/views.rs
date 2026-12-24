//! A service reports its users' views and keeps searches alive.

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use poe_trade_tracker_application::port::demand::ClientKey;

use super::ApiState;
use super::dto::{ViewItem, ViewKind, ViewsAccepted, ViewsRequest, hex};
use super::error::{ApiError, Kind, Problem, json_position};
use super::extract::parse_id;
use super::service::Service;

/// The most items in one batch.
pub const MAX_VIEWS: usize = 500;

/// Report views and keepalives for a batch of searches.
///
/// Needs a service token. A `view` counts the user (`client`) as a visitor of the search that
/// day, as a direct visit would: once a day per user and search. A `keepalive` resets the
/// search's dormancy clock and wakes a dormant search, and adds nothing to its demand score.
/// Neither is limited per user or per hour. The effects are written in the next batch flush,
/// not before the answer. A bad item refuses the whole batch.
///
/// `not_found` names the ids that are not tracked, once each, so a client can register them.
#[utoipa::path(
    post,
    path = "/api/v1/views",
    operation_id = "report_views",
    tag = "searches",
    request_body = ViewsRequest,
    security(("serviceToken" = [])),
    responses(
        (status = 202, description = "Taken, to be written with the next flush.", body = ViewsAccepted),
        (status = 400, description = "Not the shape above, an id or client that is not 32 lowercase hex characters, a view without a client, or more than 500 items. A malformed `Authorization` header (a Bearer token with characters a token can't have, or more than one header) is `malformed-authorization`.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer error=\"invalid_request\"`, only for a malformed `Authorization` header (RFC 6750 section 3.1)."))),
        (status = 401, description = "No token, another scheme, or a Bearer token that is not known.", body = Problem, content_type = "application/problem+json",
            headers(("WWW-Authenticate" = String, description = "`Bearer`, or `Bearer error=\"invalid_token\"` for a token that is not known (RFC 6750 section 3)."))),
        (status = 413, description = "The body is over 128 KiB.", body = Problem, content_type = "application/problem+json"),
        (status = 415, description = "The Content-Type is not `application/json` (parameters such as a charset are fine).", body = Problem, content_type = "application/problem+json",
            headers(("Accept-Post" = String, description = "`application/json`"))),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn report(
    State(state): State<ApiState>,
    Service(service): Service,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let body = body.map_err(|rejection| match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => {
            ApiError::new(Kind::BodyTooLarge, "the body is over 128 KiB")
        }
        _ => ApiError::new(Kind::InvalidBody, "the body could not be read"),
    })?;
    let items = parse(&body)?;

    // One query per chunk of distinct searches: a batch is mostly a few searches seen by
    // many users.
    let mut distinct: Vec<[u8; 16]> = items.iter().map(|item| item.search).collect();
    distinct.sort_unstable();
    distinct.dedup();
    let known = state.searches.ids_of(&distinct).await?;
    let mut accepted = 0_u32;
    let mut unknown = 0_u32;
    for item in &items {
        let Some(id) = known.get(&item.search).copied() else {
            unknown += 1;
            continue;
        };
        accepted += 1;
        match item.what {
            What::View(client) => state
                .demand
                .record_view(id, ClientKey::delegated(&service, client)),
            What::Keepalive => state.demand.record_keepalive(id),
        }
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(ViewsAccepted {
            accepted,
            unknown,
            not_found: distinct
                .iter()
                .filter(|search| !known.contains_key(*search))
                .map(|search| hex(search))
                .collect(),
        }),
    )
        .into_response())
}

struct Parsed {
    search: [u8; 16],
    what: What,
}

enum What {
    View([u8; 16]),
    Keepalive,
}

/// The whole batch, or the first thing wrong with it.
fn parse(body: &[u8]) -> Result<Vec<Parsed>, ApiError> {
    let invalid = |detail: String| ApiError::new(Kind::InvalidBody, detail);
    let request: ViewsRequest = serde_json::from_slice(body).map_err(|error| {
        let what = match error.classify() {
            serde_json::error::Category::Data => {
                "an item takes only id, client and kind (view or keepalive), the batch only views, and every value must be text"
            }
            _ => "the body is not complete JSON",
        };
        invalid(format!(
            "send {{\"views\": [{{\"id\": …, \"client\": …, \"kind\": \"view\" or \"keepalive\"}}]}}: {what} (at {})",
            json_position(&error)
        ))
    })?;
    if request.views.len() > MAX_VIEWS {
        return Err(invalid(format!("send at most {MAX_VIEWS} items at a time")));
    }
    request
        .views
        .iter()
        .enumerate()
        .map(|(n, item)| parse_item(item).map_err(|why| invalid(format!("item {n}: {why}"))))
        .collect()
}

fn parse_item(item: &ViewItem) -> Result<Parsed, &'static str> {
    let search = parse_id(&item.id).map_err(|_| "id is not 32 lowercase hex characters")?;
    let what = match (item.kind, &item.client) {
        (ViewKind::Keepalive, _) => What::Keepalive,
        (ViewKind::View, Some(client)) => {
            What::View(parse_id(client).map_err(|_| "client is not 32 lowercase hex characters")?)
        }
        (ViewKind::View, None) => return Err("a view needs a client"),
    };
    Ok(Parsed { search, what })
}

#[cfg(any(test, feature = "fuzzing"))]
pub(super) fn parses(body: &[u8]) -> Option<usize> {
    parse(body).ok().map(|items| items.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "00112233445566778899aabbccddeeff";
    const USER: &str = "ffeeddccbbaa99887766554433221100";

    fn kind_of(body: &str) -> Kind {
        parse(body.as_bytes()).err().unwrap().kind()
    }

    #[test]
    fn kind_defaults_to_view_and_a_keepalive_needs_no_client() {
        let body = format!(
            r#"{{"views":[{{"id":"{ID}","client":"{USER}"}},{{"id":"{ID}","kind":"keepalive"}}]}}"#
        );
        let items = parse(body.as_bytes()).unwrap();
        assert!(matches!(items[0].what, What::View(_)));
        assert!(matches!(items[1].what, What::Keepalive));
        assert!(parse(br#"{"views":[]}"#).unwrap().is_empty());
    }

    #[test]
    fn bad_shapes_are_invalid_body() {
        for body in [
            "",
            "[]",
            "{}",
            r#"{"views":{}}"#,
            r#"{"views":[],"extra":1}"#,
            r#"{"views":[{}]}"#,
            &format!(r#"{{"views":[{{"id":"{ID}"}}]}}"#),
            &format!(r#"{{"views":[{{"id":"{ID}","client":"{USER}","kind":"other"}}]}}"#),
            &format!(r#"{{"views":[{{"id":"{ID}","client":"{USER}","x":1}}]}}"#),
            &format!(
                r#"{{"views":[{{"id":"{}","client":"{USER}"}}]}}"#,
                ID.to_uppercase()
            ),
            &format!(r#"{{"views":[{{"id":"{ID}","client":"short"}}]}}"#),
            r#"{"views":[{"id":"abc","kind":"keepalive"}]}"#,
        ] {
            assert_eq!(kind_of(body), Kind::InvalidBody, "{body}");
        }
    }

    #[test]
    fn the_batch_is_bounded() {
        let item = format!(r#"{{"id":"{ID}","kind":"keepalive"}}"#);
        let batch = |n: usize| format!(r#"{{"views":[{}]}}"#, vec![item.as_str(); n].join(","));
        assert_eq!(parse(batch(MAX_VIEWS).as_bytes()).unwrap().len(), MAX_VIEWS);
        assert_eq!(kind_of(&batch(MAX_VIEWS + 1)), Kind::InvalidBody);
    }
}
