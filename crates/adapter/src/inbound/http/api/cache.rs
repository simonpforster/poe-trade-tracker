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

/// RFC 850 with its year in four digits, and asctime: the obsolete formats a recipient must
/// still accept (RFC 9110 section 5.6.7).
const OBSOLETE_DATES: [&str; 2] = [
    "[weekday repr:long], [day]-[month repr:short]-[year] [hour]:[minute]:[second] GMT",
    "[weekday repr:short] [month repr:short] [day padding:space] [hour]:[minute]:[second] [year]",
];

/// An RFC 850 date's two-digit year written out in full, as 1970 to 2069 (a fixed window, so
/// reading a date never depends on the clock).
fn widen_rfc850_year(text: &str) -> Option<String> {
    let (day_month, rest) = text.rsplit_once('-')?;
    let (year, time) = rest.split_once(' ')?;
    let year: u32 = year
        .parse()
        .ok()
        .filter(|_| rest.starts_with(|c: char| c.is_ascii_digit()))?;
    if rest.find(' ')? != 2 {
        return None;
    }
    let full = if year >= 70 { 1900 + year } else { 2000 + year };
    Some(format!("{day_month}-{full} {time}"))
}

fn parse_http_date(text: &str) -> Option<i64> {
    let text = text.trim();
    let widened = widen_rfc850_year(text);
    let parse = |description: &str, text: &str| {
        let format = time::format_description::parse_borrowed::<2>(description).ok()?;
        time::PrimitiveDateTime::parse(text, &format).ok()
    };
    let date = parse(HTTP_DATE, text)
        .or_else(|| parse(OBSOLETE_DATES[1], text))
        .or_else(|| widened.and_then(|w| parse(OBSOLETE_DATES[0], &w)))?;
    // The weekday is redundant, so a date that contradicts it is damaged: not to be trusted.
    let named = text.split([',', ' ']).next()?.to_ascii_lowercase();
    let actual = date.weekday().to_string().to_ascii_lowercase();
    (named == actual || named == actual[..3]).then(|| date.assume_utc().unix_timestamp())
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
        // The two obsolete formats name the same moment.
        assert_eq!(parse_http_date("Friday, 15-Jan-27 08:00:00 GMT"), Some(t));
        assert_eq!(parse_http_date("Fri Jan 15 08:00:00 2027"), Some(t));
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Fri, 15 Jan 2027 08:00:00 UTC"), None);
        for bad in [
            "Sat, 15 Jan 2027 08:00:00 GMT",
            "Saturday, 15-Jan-27 08:00:00 GMT",
            "Sat Jan 15 08:00:00 2027",
            "Fri, 15 Foo 2027 08:00:00 GMT",
            "Fri, 15 jan 2027 08:00:00 GMT",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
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
