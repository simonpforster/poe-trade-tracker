//! Cache headers and `ETag`s (ADR 0002): every JSON answer carries an `ETag`, and
//! `If-None-Match` is answered 304 without a body.

use axum::body::Bytes;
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
    /// Item names change with a patch: an hour.
    Hourly,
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
            Self::Hourly => "public, max-age=3600, stale-while-revalidate=600",
            Self::Never => "no-store",
        }
    }
}

pub fn etag(body: &[u8]) -> String {
    format!("\"{:016x}\"", fnv(body))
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

/// A 200 for a body that was serialised, and its `ETag` computed, earlier: a 304 costs no
/// work on the body.
#[must_use]
pub fn prepared(
    request: &HeaderMap,
    body: &Bytes,
    tag: &str,
    cache: Cache,
    modified: i64,
) -> Response {
    respond_with(
        request,
        StatusCode::OK,
        body.clone(),
        tag,
        cache,
        Some(modified),
    )
}

const HTTP_DATE: &str =
    "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT";

/// An IMF-fixdate (RFC 9110 section 5.6.7).
fn http_date(unix: i64) -> Option<String> {
    let format = time::format_description::parse_borrowed::<2>(HTTP_DATE).ok()?;
    time::OffsetDateTime::from_unix_timestamp(unix)
        .ok()?
        .format(&format)
        .ok()
}

fn parse_http_date(text: &str) -> Option<i64> {
    let format = time::format_description::parse_borrowed::<2>(HTTP_DATE).ok()?;
    time::PrimitiveDateTime::parse(text.trim(), &format)
        .ok()
        .map(|t| t.assume_utc().unix_timestamp())
}

fn respond(request: &HeaderMap, status: StatusCode, body: Vec<u8>, cache: Cache) -> Response {
    let tag = etag(&body);
    respond_with(request, status, Bytes::from(body), &tag, cache, None)
}

fn respond_with(
    request: &HeaderMap,
    status: StatusCode,
    body: Bytes,
    tag: &str,
    cache: Cache,
    modified: Option<i64>,
) -> Response {
    let unchanged = if request.contains_key(header::IF_NONE_MATCH) {
        matches(request, tag)
    } else {
        // Only a valid date counts; anything else is ignored (RFC 9110 section 13.1.3).
        modified
            .zip(
                request
                    .get(header::IF_MODIFIED_SINCE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_http_date),
            )
            .is_some_and(|(modified, since)| modified <= since)
    };
    let revalidated = status == StatusCode::OK && cache != Cache::Never && unchanged;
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
        && let Ok(value) = HeaderValue::from_str(tag)
    {
        headers.insert(header::ETAG, value);
    }
    if let Some(date) = modified
        .and_then(http_date)
        .and_then(|d| HeaderValue::from_str(&d).ok())
    {
        headers.insert(header::LAST_MODIFIED, date);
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
    fn last_modified_is_an_http_date_and_if_modified_since_is_read_back() {
        let t = 1_800_000_000;
        let date = http_date(t).unwrap();
        assert_eq!(date, "Fri, 15 Jan 2027 08:00:00 GMT");
        assert_eq!(parse_http_date(&date), Some(t));
        let mut request = HeaderMap::new();
        let status = |request: &HeaderMap| {
            respond_with(
                request,
                StatusCode::OK,
                Bytes::from_static(b"{}"),
                "\"t\"",
                Cache::Hourly,
                Some(t),
            )
            .status()
        };
        assert_eq!(status(&request), StatusCode::OK);
        request.insert(
            header::IF_MODIFIED_SINCE,
            HeaderValue::from_str(&date).unwrap(),
        );
        assert_eq!(status(&request), StatusCode::NOT_MODIFIED);
        request.insert(
            header::IF_MODIFIED_SINCE,
            HeaderValue::from_str(&http_date(t - 1).unwrap()).unwrap(),
        );
        assert_eq!(status(&request), StatusCode::OK);
        request.insert(header::IF_MODIFIED_SINCE, HeaderValue::from_static("soon"));
        assert_eq!(
            status(&request),
            StatusCode::OK,
            "an invalid date is ignored"
        );
        // If-None-Match wins over a date that would match.
        request.insert(
            header::IF_MODIFIED_SINCE,
            HeaderValue::from_str(&date).unwrap(),
        );
        request.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"other\""));
        assert_eq!(status(&request), StatusCode::OK);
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
