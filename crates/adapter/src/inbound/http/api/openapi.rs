//! The `OpenAPI` 3.1 document, generated from the handlers' annotations and the DTOs.

use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::json;
use utoipa::openapi::OpenApi as Spec;
use utoipa::openapi::header::HeaderBuilder;
use utoipa::openapi::path::{Operation, Parameter};
use utoipa::openapi::response::ResponseBuilder;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{ContentBuilder, Object, Ref, RefOr, Type};
use utoipa::{Modify, OpenApi};

use super::cache::{self, Cache};
use super::{batch, dto, error, history, item_types, leagues, searches, status, views};
use poe_trade_tracker_application::port::search_repo::MAX_PAGE;
use poe_trade_tracker_application::port::snapshot_repo::MAX_BATCH;

/// The API contract version, bumped by hand when the contract changes: minor for an
/// additive change, major for a breaking one (which also needs a new path prefix).
/// Not the crate version: release PRs would otherwise fail the drift check.
pub const API_VERSION: &str = "1.11.0";

#[derive(OpenApi)]
#[openapi(
    info(
        title = "poe-trade-tracker",
        description = "Price history of Path of Exile (PoE1 and PoE2) trade searches. \
Public and read-only except registration. Seller names never appear.\n\n\
Every JSON read of data carries an ETag and answers If-None-Match with 304. Closed history ranges are \
`immutable`; other reads are cached for a minute (leagues for five, status for fifteen seconds, never stale). Errors are RFC 9457 problem JSON \
(`application/problem+json`) whose `type` is stable: switch on it.",
    ),
    paths(
        searches::register,
        batch::register,
        searches::get,
        searches::listings,
        views::report,
        history::history,
        history::latest,
        leagues::list,
        leagues::browse,
        item_types::get,
        status::get,
    ),
    components(schemas(
        dto::Search,
        dto::Latest,
        dto::LatestSummary,
        dto::SearchSummary,
        dto::Item,
        dto::ItemSummary,
        dto::ItemProperty,
        dto::History,
        dto::HistoryPoint,
        dto::LatestMany,
        dto::LatestItem,
        dto::SparkPoint,
        dto::ListingList,
        dto::ListingEntry,
        dto::SearchPage,
        dto::LeagueList,
        dto::League,
        dto::ItemTypeList,
        dto::ItemTypeCategory,
        dto::ItemTypeEntry,
        dto::Status,
        dto::SchedulerStatus,
        dto::BudgetStatus,
        dto::InteractiveBudget,
        dto::ScheduledBudget,
        dto::QueueStatus,
        dto::RegisterRequest,
        dto::RegisterByLink,
        dto::RegisterByQuery,
        batch::BatchRequest,
        batch::BatchItem,
        batch::BatchByLink,
        batch::BatchByQuery,
        batch::BatchResponse,
        batch::BatchItemResult,
        batch::ItemResult,
        dto::ViewsRequest,
        dto::ViewItem,
        dto::ViewKind,
        dto::ViewsAccepted,
        error::Problem,
        dto::Unit,
        searches::Include,
        leagues::Sort,
    )),
    modifiers(&ServiceToken, &Shared),
    tags(
        (name = "searches", description = "Register searches and read their prices."),
        (name = "leagues", description = "Leagues and the searches in them."),
        (name = "item-types", description = "The base types, uniques and gems the trade site knows."),
        (name = "status", description = "How the trade budget is spent and whether the service is held back."),
    )
)]
struct ApiDoc;

/// The `serviceToken` scheme: a static secret a service sends as a bearer token.
struct ServiceToken;

impl Modify for ServiceToken {
    fn modify(&self, openapi: &mut Spec) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "serviceToken",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "A static token for a trusted service such as poe-queue; the service \
stores only its SHA-256. Not for browsers.",
                    ))
                    .build(),
            ),
        );
    }
}

/// What every endpoint answers the same way, written once: the 304, 404 and 429 responses
/// (and the 405 of any route), the headers they and the 200s carry, and the limits of the
/// parameters that name a search or bound a list.
struct Shared;

const PROBLEM_JSON: &str = "application/problem+json";

fn text_header(description: &str) -> utoipa::openapi::header::Header {
    HeaderBuilder::new().description(Some(description)).build()
}

fn problem_response(description: &str) -> ResponseBuilder {
    ResponseBuilder::new().description(description).content(
        PROBLEM_JSON,
        ContentBuilder::new()
            .schema(Some(Ref::from_schema_name("Problem")))
            .build(),
    )
}

impl Modify for Shared {
    fn modify(&self, openapi: &mut Spec) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.headers.extend([
            (
                "ETag".to_string(),
                text_header(
                    "A weak validator of the body, the same for every content coding: send it \
back as `If-None-Match`.",
                )
                .into(),
            ),
            (
                "Cache-Control".to_string(),
                text_header(
                    "How long the answer may be reused: a minute for recent data (then served \
stale while it is fetched again), five for leagues and the spec, an hour for item types, `immutable` for closed history ranges, \
`public, max-age=15` for the status, `no-store` for registration.",
                )
                .into(),
            ),
            (
                "Vary".to_string(),
                text_header(
                    "`accept-encoding`: the body is gzip-compressed when the request accepts it. \
A 304 carries the `Vary` its 200 would.",
                )
                .into(),
            ),
            (
                "Retry-After".to_string(),
                HeaderBuilder::new()
                    .schema(Some(Object::with_type(Type::Integer)))
                    .description(Some("Seconds to wait before trying again."))
                    .build()
                    .into(),
            ),
            (
                "Allow".to_string(),
                text_header("The methods this route takes: `GET, HEAD`, or `POST`.").into(),
            ),
        ]);
        let header = |name: &str| Ref::new(format!("#/components/headers/{name}"));
        components.responses.extend([
            (
                "NotModified".to_string(),
                ResponseBuilder::new()
                    .description(
                        "Not modified: `If-None-Match` matched the ETag. No body; the headers \
are those of the 200.",
                    )
                    .header_ref("ETag", header("ETag"))
                    .header_ref("Cache-Control", header("Cache-Control"))
                    .header_ref("Vary", header("Vary"))
                    .build()
                    .into(),
            ),
            (
                "NotFound".to_string(),
                problem_response(
                    "Not found. The problem `type` says what: `search-not-found`, \
`league-not-found` or `route-not-found`.",
                )
                .build()
                .into(),
            ),
            (
                "MethodNotAllowed".to_string(),
                problem_response(
                    "The route does not take this method. Any route can answer it; `Allow` lists \
the methods it takes.",
                )
                .header_ref("Allow", header("Allow"))
                .build()
                .into(),
            ),
            (
                "TooManyRequests".to_string(),
                ResponseBuilder::new()
                    .description(
                        "Too many requests; wait `Retry-After` seconds. The origin sends this only for \
registration (`POST /searches`), as problem JSON (`rate-limited`); read endpoints are limited at \
the CDN edge in front of the service, whose answer may be in any format, so rely on the status \
and the header, not on a body.",
                    )
                    .header_ref("Retry-After", header("Retry-After"))
                    .build()
                    .into(),
            ),
        ]);

        for item in openapi.paths.paths.values_mut() {
            for operation in [&mut item.get, &mut item.post].into_iter().flatten() {
                share(operation);
            }
        }
    }
}

/// The handlers' annotations only say which of these statuses an operation can answer.
fn share(operation: &mut Operation) {
    let responses = &mut operation.responses.responses;
    for (status, name) in [
        ("304", "NotModified"),
        ("404", "NotFound"),
        ("429", "TooManyRequests"),
    ] {
        if responses.contains_key(status) {
            responses.insert(
                status.to_string(),
                RefOr::Ref(Ref::from_response_name(name)),
            );
        }
    }
    if let Some(RefOr::T(ok)) = responses.get_mut("200")
        && ok.headers.contains_key("ETag")
    {
        for name in ["ETag", "Cache-Control", "Vary"] {
            ok.headers.insert(
                name.to_string(),
                RefOr::Ref(Ref::new(format!("#/components/headers/{name}"))),
            );
        }
    }
    let id = operation.operation_id.clone().unwrap_or_default();
    for parameter in operation.parameters.iter_mut().flatten() {
        if let RefOr::T(parameter) = parameter {
            constrain(&id, parameter);
        }
    }
}

/// Adds the checks the handlers make to the parameter's schema, by operation and name.
fn constrain(operation: &str, parameter: &mut Parameter) {
    let id = json!({"type": "string", "pattern": "^[0-9a-f]{32}$"});
    let schema = match (operation, parameter.name.as_str()) {
        ("get_search" | "get_history" | "get_listings", "id") => id,
        // A comma separated list on the wire.
        ("get_latest", "ids") => {
            json!({"type": "array", "items": id, "minItems": 1, "maxItems": MAX_BATCH})
        }
        ("get_latest", "spark") => {
            json!({"type": "integer", "format": "int32", "minimum": 0, "maximum": history::MAX_SPARK})
        }
        ("browse_league", "limit") => {
            json!({"type": "integer", "format": "int32", "minimum": 1, "maximum": MAX_PAGE})
        }
        _ => return,
    };
    parameter.schema = serde_json::from_value::<RefOr<utoipa::openapi::Schema>>(schema).ok();
    if parameter.name == "ids" {
        parameter.style = Some(utoipa::openapi::path::ParameterStyle::Form);
        parameter.explode = Some(false);
    }
}

#[must_use]
pub fn spec() -> Spec {
    let mut spec = ApiDoc::openapi();
    spec.info.version = API_VERSION.to_string();
    spec
}

/// The spec as committed in `openapi.json`: sorted keys, indented, a final newline.
///
/// # Panics
///
/// Never: the spec is plain data.
#[must_use]
pub fn spec_json() -> String {
    // Through `Value` so keys are sorted whatever the generator's own order.
    let value = serde_json::to_value(spec()).expect("the spec serialises");
    let mut text = serde_json::to_string_pretty(&value).expect("the spec serialises");
    text.push('\n');
    text
}

pub async fn serve(headers: HeaderMap) -> Response {
    cache::document(&headers, spec_json(), "application/json", Cache::Medium)
}
