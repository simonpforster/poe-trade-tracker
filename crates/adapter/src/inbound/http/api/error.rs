//! RFC 9457 problem JSON with a stable `type` per case, so clients can switch on it.

use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_domain::search::SearchError;

/// Every problem the API can answer with. The `type` URI is
/// `/api/v1/docs#problem-<name>`, which the docs page describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    NotATradeLink,
    UndecodableId,
    InvalidQuery,
    QueryTooLarge,
    AccountFilter,
    NumberOutOfRange,
    MissingRealmOrLeague,
    InvalidBody,
    Unauthorized,
    MalformedAuthorization,
    InvalidSearchId,
    InvalidParameter,
    SearchNotFound,
    LeagueNotFound,
    RateLimited,
    ItemTypesNotReady,
    BodyTooLarge,
    UnsupportedMediaType,
    RouteNotFound,
    MethodNotAllowed,
    Internal,
}

impl Kind {
    pub const ALL: [Self; 21] = [
        Self::NotATradeLink,
        Self::UndecodableId,
        Self::InvalidQuery,
        Self::QueryTooLarge,
        Self::AccountFilter,
        Self::NumberOutOfRange,
        Self::MissingRealmOrLeague,
        Self::InvalidBody,
        Self::Unauthorized,
        Self::MalformedAuthorization,
        Self::InvalidSearchId,
        Self::InvalidParameter,
        Self::SearchNotFound,
        Self::LeagueNotFound,
        Self::RateLimited,
        Self::ItemTypesNotReady,
        Self::BodyTooLarge,
        Self::UnsupportedMediaType,
        Self::RouteNotFound,
        Self::MethodNotAllowed,
        Self::Internal,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::NotATradeLink => "not-a-trade-link",
            Self::UndecodableId => "undecodable-id",
            Self::InvalidQuery => "invalid-query",
            Self::QueryTooLarge => "query-too-large",
            Self::AccountFilter => "account-filter",
            Self::NumberOutOfRange => "number-out-of-range",
            Self::MissingRealmOrLeague => "missing-realm-or-league",
            Self::InvalidBody => "invalid-body",
            Self::Unauthorized => "unauthorized",
            Self::MalformedAuthorization => "malformed-authorization",
            Self::InvalidSearchId => "invalid-search-id",
            Self::InvalidParameter => "invalid-parameter",
            Self::SearchNotFound => "search-not-found",
            Self::LeagueNotFound => "league-not-found",
            Self::RateLimited => "rate-limited",
            Self::ItemTypesNotReady => "item-types-not-ready",
            Self::BodyTooLarge => "body-too-large",
            Self::UnsupportedMediaType => "unsupported-media-type",
            Self::RouteNotFound => "route-not-found",
            Self::MethodNotAllowed => "method-not-allowed",
            Self::Internal => "internal",
        }
    }

    #[must_use]
    pub fn status(self) -> StatusCode {
        match self {
            Self::SearchNotFound | Self::LeagueNotFound | Self::RouteNotFound => {
                StatusCode::NOT_FOUND
            }
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::BodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::ItemTypesNotReady => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            _ => StatusCode::BAD_REQUEST,
        }
    }

    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::NotATradeLink => "Not a trade search link",
            Self::UndecodableId => "The search id in the link can't be read",
            Self::InvalidQuery => "The query is not valid",
            Self::QueryTooLarge => "The query is too large",
            Self::AccountFilter => "The query filters on a seller account",
            Self::NumberOutOfRange => "A number in the query is out of range",
            Self::MissingRealmOrLeague => "A pasted query needs a realm and a league",
            Self::InvalidBody => "The request body is not valid",
            Self::Unauthorized => "A valid service token is needed",
            Self::MalformedAuthorization => "The Authorization header is malformed",
            Self::InvalidSearchId => "Not a search id",
            Self::InvalidParameter => "A parameter is not valid",
            Self::SearchNotFound => "No such search",
            Self::LeagueNotFound => "No such league",
            Self::RateLimited => "Too many registrations",
            Self::ItemTypesNotReady => "The item types are not loaded yet",
            Self::BodyTooLarge => "The request body is too large",
            Self::UnsupportedMediaType => "The request body is not application/json",
            Self::RouteNotFound => "No such endpoint",
            Self::MethodNotAllowed => "Method not allowed here",
            Self::Internal => "Something went wrong",
        }
    }

    fn of(error: &SearchError) -> Self {
        match error {
            SearchError::NotATradeLink => Self::NotATradeLink,
            SearchError::UndecodableId => Self::UndecodableId,
            SearchError::InvalidQuery(_) => Self::InvalidQuery,
            SearchError::TooLarge => Self::QueryTooLarge,
            SearchError::AccountFilter => Self::AccountFilter,
            SearchError::NumberOutOfRange => Self::NumberOutOfRange,
            SearchError::MissingRealmOrLeague => Self::MissingRealmOrLeague,
        }
    }
}

/// The body of every error response.
#[derive(Debug, Serialize, ToSchema)]
pub struct Problem {
    /// A stable URI naming the case, `/api/v1/docs#problem-<name>`.
    #[serde(rename = "type")]
    #[schema(example = "/api/v1/docs#problem-account-filter")]
    pub kind: String,
    pub title: String,
    pub status: u16,
    /// What was wrong this time.
    pub detail: String,
    /// Seconds until the request may be tried again (429 and 503).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
}

#[derive(Debug)]
pub struct ApiError {
    kind: Kind,
    detail: String,
    retry_after_s: Option<u64>,
    /// The `WWW-Authenticate` challenge of a 401; plain `Bearer` when none is given.
    challenge: Option<&'static str>,
}

impl ApiError {
    pub fn new(kind: Kind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            retry_after_s: None,
            challenge: None,
        }
    }

    /// A Bearer credential that is not well formed (RFC 6750 section 3.1: a 400, not a 401).
    #[must_use]
    pub fn malformed_authorization(detail: &str) -> Self {
        Self {
            challenge: Some(r#"Bearer error="invalid_request""#),
            ..Self::new(Kind::MalformedAuthorization, detail)
        }
    }

    /// A well-formed bearer token that no service has (RFC 6750 section 3.1).
    #[must_use]
    pub fn invalid_token() -> Self {
        Self {
            challenge: Some(r#"Bearer error="invalid_token""#),
            ..Self::new(Kind::Unauthorized, "this token is not known")
        }
    }

    pub fn param(detail: impl Into<String>) -> Self {
        Self::new(Kind::InvalidParameter, detail)
    }

    #[must_use]
    pub fn rate_limited(retry_after_s: u64) -> Self {
        Self {
            kind: Kind::RateLimited,
            detail: format!(
                "too many new searches from this client; try again in {retry_after_s}s"
            ),
            retry_after_s: Some(retry_after_s),
            challenge: None,
        }
    }

    /// The body of the response this error would be, for a problem inside a 200 answer.
    #[must_use]
    pub fn into_problem(self) -> Problem {
        Problem {
            kind: format!("/api/v1/docs#problem-{}", self.kind.name()),
            title: self.kind.title().to_string(),
            status: self.kind.status().as_u16(),
            detail: self.detail,
            retry_after_s: self.retry_after_s,
        }
    }

    /// The item types haven't been fetched since the service started.
    #[must_use]
    pub fn item_types_not_ready(retry_after_s: u64) -> Self {
        Self {
            kind: Kind::ItemTypesNotReady,
            detail: format!("the item types are fetched at start; try again in {retry_after_s}s"),
            retry_after_s: Some(retry_after_s),
            challenge: None,
        }
    }

    /// The sync job that fills the item types is off, so no fetch will come.
    #[must_use]
    pub fn item_types_off() -> Self {
        Self::new(
            Kind::ItemTypesNotReady,
            "the item-types sync is switched off in this deployment",
        )
    }

    #[cfg(test)]
    pub fn kind(&self) -> Kind {
        self.kind
    }
}

/// Where a JSON parser stopped. Its own message can quote the request (an unknown field's
/// name, a value), and a problem body must not repeat what the caller sent.
#[must_use]
pub fn json_position(error: &serde_json::Error) -> String {
    format!("line {}, column {}", error.line(), error.column())
}

impl From<SearchError> for ApiError {
    fn from(error: SearchError) -> Self {
        Self::new(Kind::of(&error), error.to_string())
    }
}

impl From<RepoError> for ApiError {
    fn from(error: RepoError) -> Self {
        // Details stay in the log: they can name tables and rows.
        tracing::error!(%error, "repository error");
        Self::new(
            Kind::Internal,
            "the service could not read or write its data",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.kind.status();
        let retry_after_s = self.retry_after_s;
        let kind = self.kind;
        let challenge = self.challenge.unwrap_or("Bearer");
        let problem = self.into_problem();
        let body = serde_json::to_vec(&problem).unwrap_or_default();
        let mut response = (status, body).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if kind == Kind::Unauthorized || kind == Kind::MalformedAuthorization {
            headers.insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static(challenge),
            );
        }
        if kind == Kind::UnsupportedMediaType {
            headers.insert(
                HeaderName::from_static("accept-post"),
                HeaderValue::from_static("application/json"),
            );
        }
        if let Some(secs) = retry_after_s
            && let Ok(value) = HeaderValue::from_str(&secs.to_string())
        {
            headers.insert(header::RETRY_AFTER, value);
        }
        response
    }
}
