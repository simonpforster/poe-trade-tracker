//! Request parsing whose failures are problem JSON, not axum's plain text.

use axum::extract::{FromRequestParts, Path, Query};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use poe_trade_tracker_domain::search::PUBLIC_ID_BYTES;

use super::error::{ApiError, Kind};

// The rejections' own text quotes the values that were sent; a problem body must not.
const PATH_PROBLEM: &str = "a path segment is not valid: a search id is 32 lowercase hex characters, a realm is poe1 or poe2; see /api/v1/docs";

/// The query parameters an endpoint takes, for the message when one is wrong.
pub trait Params {
    const NAMES: &'static str;
}

/// A query string deserialised into `T`.
pub struct Q<T>(pub T);

impl<T: DeserializeOwned + Params, S: Send + Sync> FromRequestParts<S> for Q<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(|_| {
                ApiError::param(format!(
                    "a query parameter is not valid or has a value of the wrong kind; this endpoint takes {}; see /api/v1/docs",
                    T::NAMES
                ))
            })
    }
}

/// Path parameters deserialised into `T`.
pub struct P<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for P<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Path::<T>::from_request_parts(parts, state)
            .await
            .map(|Path(value)| Self(value))
            .map_err(|_| ApiError::param(PATH_PROBLEM))
    }
}

/// A search id: 32 lowercase hex characters.
///
/// # Errors
///
/// Returns `invalid-search-id` for anything else.
pub fn parse_id(text: &str) -> Result<[u8; PUBLIC_ID_BYTES], ApiError> {
    let bad = || {
        ApiError::new(
            Kind::InvalidSearchId,
            "a search id is 32 lowercase hexadecimal characters",
        )
    };
    let bytes = text.as_bytes();
    if bytes.len() != PUBLIC_ID_BYTES * 2 {
        return Err(bad());
    }
    let mut id = [0_u8; PUBLIC_ID_BYTES];
    for (out, pair) in id.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let digit = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        };
        *out = digit(pair[0])
            .zip(digit(pair[1]))
            .map(|(h, l)| h << 4 | l)
            .ok_or_else(bad)?;
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_32_lowercase_hex_characters() {
        let id = parse_id("00ff10abcdef0123456789abcdef0123").unwrap();
        assert_eq!(id[0], 0x00);
        assert_eq!(id[1], 0xff);
        for bad in [
            "",
            "00ff",
            "00FF10abcdef0123456789abcdef0123",
            "zz".repeat(16).as_str(),
            &"0".repeat(33),
        ] {
            assert_eq!(
                parse_id(bad).unwrap_err().kind(),
                Kind::InvalidSearchId,
                "{bad}"
            );
        }
    }
}
