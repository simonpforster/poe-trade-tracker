//! The `OpenAPI` 3.1 document, generated from the handlers' annotations and the DTOs.

use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use utoipa::openapi::OpenApi as Spec;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};

use super::{batch, dto, error, history, item_types, leagues, searches, status, views};

/// The API contract version, bumped by hand when the contract changes: minor for an
/// additive change, major for a breaking one (which also needs a new path prefix).
/// Not the crate version: release PRs would otherwise fail the drift check.
pub const API_VERSION: &str = "1.5.0";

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
    )),
    modifiers(&ServiceToken),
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

pub async fn serve() -> Response {
    let mut response = spec_json().into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    response
}
