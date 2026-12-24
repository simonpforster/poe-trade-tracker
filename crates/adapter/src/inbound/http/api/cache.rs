//! Cache headers and `ETag`s (ADR 0002): every JSON answer carries an `ETag`, and
//! `If-None-Match` is answered 304 without a body.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::error::{ApiError, Kind};
use crate::inbound::http::chart::fnv;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cache {
    /// A closed range that can no longer change.
    Immutable,
    /// Live figures: seconds, and never served stale, so a CDN holds one at most that long.
    Brief,
    /// Recent data: a minute, then served stale while it is fetched again.
    Short,
    /// Leagues change rarely.
    Medium,
    /// Never stored: registration.
    Never,
}

impl Cache {
    #[must_use]
    pub fn header(self) -> &'static str {
        match self {
            Self::Immutable => "public, max-age=31536000, immutable",
            Self::Brief => "public, max-age=15",
            Self::Short => "public, max-age=60, stale-while-revalidate=60",
            Self::Medium => "public, max-age=300, stale-while-revalidate=300",
            Self::Never => "no-store",
        }
    }
}

/// Weak: a response may be served gzip-compressed or not, and a strong tag would name two
/// different byte sequences (RFC 9110 section 8.8.1).
pub fn etag(body: &[u8]) -> String {
    format!("W/\"{:016x}\"", fnv(body))
}

/// Weak comparison: `W/` on either side is ignored.
pub fn matches(request: &HeaderMap, etag: &str) -> bool {
    request
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|candidate| {
            candidate == "*" || candidate.trim_start_matches("W/") == etag.trim_start_matches("W/")
        })
}

/// `value` as JSON with `status`, the cache policy and an `ETag`.
///
/// # Errors
///
/// Fails only if `value` can't be serialised, which is a bug.
pub fn json<T: Serialize>(
    request: &HeaderMap,
    status: StatusCode,
    value: &T,
    cache: Cache,
) -> Result<Response, ApiError> {
    let body = serde_json::to_vec(value).map_err(|e| {
        tracing::error!(error = %e, "response serialisation failed");
        ApiError::new(Kind::Internal, "the response could not be written")
    })?;
    Ok(respond(request, status, body, cache))
}

/// A 200 for a rendered document of any type, with the cache policy, an `ETag` and 304.
#[must_use]
pub fn document(
    request: &HeaderMap,
    body: String,
    content_type: &'static str,
    cache: Cache,
) -> Response {
    let mut response = respond(request, StatusCode::OK, body.into_bytes(), cache);
    if response.status() == StatusCode::OK {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    response
}

fn respond(request: &HeaderMap, status: StatusCode, body: Vec<u8>, cache: Cache) -> Response {
    let tag = etag(&body);
    let revalidated = status == StatusCode::OK && cache != Cache::Never && matches(request, &tag);
    let mut response = if revalidated {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (status, body).into_response()
    };
    let headers = response.headers_mut();
    if !revalidated {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache.header()),
    );
    if cache != Cache::Never
        && let Ok(value) = HeaderValue::from_str(&tag)
    {
        headers.insert(header::ETAG, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_gives_304_for_the_same_body_only() {
        let mut request = HeaderMap::new();
        let first = respond(&request, StatusCode::OK, b"{}".to_vec(), Cache::Short);
        let tag = first.headers()[header::ETAG].to_str().unwrap().to_string();
        request.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&tag).unwrap());
        assert_eq!(
            respond(&request, StatusCode::OK, b"{}".to_vec(), Cache::Short).status(),
            StatusCode::NOT_MODIFIED
        );
        assert_eq!(
            respond(
                &request,
                StatusCode::OK,
                b"{\"a\":1}".to_vec(),
                Cache::Short
            )
            .status(),
            StatusCode::OK
        );
    }

    #[test]
    fn registration_is_never_cached_or_revalidated() {
        let mut request = HeaderMap::new();
        request.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        let r = respond(&request, StatusCode::CREATED, b"{}".to_vec(), Cache::Never);
        assert_eq!(r.status(), StatusCode::CREATED);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert!(r.headers().get(header::ETAG).is_none());
    }
}
