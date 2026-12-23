//! Service tokens: `Authorization: Bearer <secret>`, checked against the configured hashes.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use sha2::{Digest, Sha256};

use super::ApiState;
use super::error::{ApiError, Kind};
use crate::config::{ApiConfig, ServiceToken};

/// The service whose token the request carried: the name from the configuration.
pub type ServiceName = Arc<str>;

pub struct ServiceTokens {
    tokens: Vec<ServiceToken>,
}

impl ServiceTokens {
    #[must_use]
    pub fn new(config: &ApiConfig) -> Self {
        Self {
            tokens: config.service_tokens.clone(),
        }
    }

    /// The service a request speaks for. No `Authorization` header is anonymous (`None`);
    /// one that doesn't carry a known token is refused, never read as anonymous.
    ///
    /// # Errors
    ///
    /// `unauthorized` for a malformed, repeated or unknown credential.
    pub fn check(&self, headers: &HeaderMap) -> Result<Option<ServiceName>, ApiError> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let Some(value) = values.next() else {
            return Ok(None);
        };
        if values.next().is_some() {
            return Err(ApiError::malformed_authorization(
                "send one Authorization header",
            ));
        }
        let Some(text) = value.to_str().ok() else {
            return Err(refused("send Authorization: Bearer <token>"));
        };
        // Another scheme is only unauthenticated; a Bearer one that isn't well formed is a
        // malformed request (RFC 6750 section 3.1).
        let scheme = text.split(' ').next().unwrap_or_default();
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(refused("send Authorization: Bearer <token>"));
        }
        let secret = bearer(text).ok_or_else(|| {
            ApiError::malformed_authorization(
                "the Bearer token is empty or has characters a token can't have; send Authorization: Bearer <token>",
            )
        })?;
        let given: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
        // Every hash is compared, so the time doesn't say which one was close.
        let mut found = None;
        for token in &self.tokens {
            if equal(&given, &token.hash) {
                found = Some(Arc::clone(&token.name));
            }
        }
        found.map(Some).ok_or_else(ApiError::invalid_token)
    }
}

fn refused(detail: &str) -> ApiError {
    ApiError::new(Kind::Unauthorized, detail)
}

/// The token of `Bearer <token>`: the scheme is case-insensitive, the token is the
/// characters RFC 6750 allows.
pub(super) fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b);
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() && token.bytes().all(allowed))
        .then_some(token)
}

/// Compares without stopping at the first difference.
fn equal(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0_u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// A request that may carry a service token: `None` is an anonymous caller.
pub struct MaybeService(pub Option<ServiceName>);

impl FromRequestParts<ApiState> for MaybeService {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(state.service_tokens.check(&parts.headers).map(Self))
    }
}

/// A request that must carry a service token.
pub struct Service(pub ServiceName);

impl FromRequestParts<ApiState> for Service {
    type Rejection = ApiError;

    fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(state.service_tokens.check(&parts.headers).and_then(|name| {
            name.map(Self)
                .ok_or_else(|| refused("this endpoint needs a service token"))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens() -> ServiceTokens {
        let hash: [u8; 32] = Sha256::digest(b"s3cret-Token").into();
        ServiceTokens {
            tokens: vec![ServiceToken {
                name: "queue".into(),
                hash,
            }],
        }
    }

    fn with(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, value.parse().unwrap());
        h
    }

    #[test]
    fn no_header_is_anonymous_and_a_known_token_names_its_service() {
        assert!(tokens().check(&HeaderMap::new()).unwrap().is_none());
        for value in [
            "Bearer s3cret-Token",
            "bearer s3cret-Token",
            "BEARER s3cret-Token",
        ] {
            let name = tokens().check(&with(value)).unwrap().unwrap();
            assert_eq!(&*name, "queue");
        }
    }

    #[test]
    fn another_scheme_or_an_unknown_token_is_a_401_and_never_anonymous() {
        for value in ["s3cret-Token", "Basic czNjcmV0LVRva2Vu"] {
            let error = tokens().check(&with(value)).err().unwrap();
            assert_eq!(error.kind(), Kind::Unauthorized, "{value:?}");
        }
        let error = tokens().check(&with("Bearer wrong")).err().unwrap();
        assert_eq!(error.kind(), Kind::Unauthorized);
        let mut raw = HeaderMap::new();
        raw.insert(
            header::AUTHORIZATION,
            b"Bearer \xff".as_slice().try_into().unwrap(),
        );
        assert!(tokens().check(&raw).is_err());
    }

    #[test]
    fn a_malformed_bearer_credential_is_a_400() {
        for value in [
            "Bearer s3cret-Token ",
            "Bearer  s3cret-Token",
            "Bearer",
            "Bearer ",
            "Bearer s3cret Token",
            "bearer a,b",
        ] {
            let error = tokens().check(&with(value)).err().unwrap();
            assert_eq!(error.kind(), Kind::MalformedAuthorization, "{value:?}");
        }
        let mut twice = with("Bearer s3cret-Token");
        twice.append(
            header::AUTHORIZATION,
            "Bearer s3cret-Token".parse().unwrap(),
        );
        assert_eq!(
            tokens().check(&twice).err().unwrap().kind(),
            Kind::MalformedAuthorization
        );
    }

    #[test]
    fn an_empty_configuration_refuses_every_token() {
        let none = ServiceTokens { tokens: Vec::new() };
        assert!(none.check(&with("Bearer s3cret-Token")).is_err());
    }

    #[test]
    fn debug_never_has_a_hash() {
        assert_eq!(
            format!("{:?}", tokens().tokens[0]),
            "ServiceToken(queue, <hash>)"
        );
    }
}
