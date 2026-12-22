//! Who is asking: the CDN's client-IP header from a trusted proxy, else the peer.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName};

use poe_trade_tracker_application::port::demand::ClientKey;

use super::ApiState;
use crate::config::{ApiConfig, Cidr};

pub struct ClientResolver {
    header: Option<HeaderName>,
    trusted: Vec<Cidr>,
}

impl ClientResolver {
    #[must_use]
    pub fn new(config: &ApiConfig) -> Self {
        Self {
            header: config
                .client_ip_header
                .as_deref()
                .and_then(|h| HeaderName::from_bytes(h.as_bytes()).ok()),
            trusted: config.trusted_proxies.clone(),
        }
    }

    #[must_use]
    pub fn resolve(&self, headers: &HeaderMap, peer: IpAddr) -> ClientKey {
        // A dual-stack listener reports an IPv4 peer as `::ffff:a.b.c.d`.
        let peer = peer.to_canonical();
        let Some(name) = self
            .header
            .as_ref()
            .filter(|_| self.trusted.iter().any(|net| net.contains(peer)))
        else {
            return ClientKey::from_ip(peer);
        };
        let forwarded = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<IpAddr>().ok());
        if forwarded.is_none() {
            tracing::warn!(header = %name, "trusted proxy sent no usable client address; keying on the proxy");
        }
        ClientKey::from_ip(forwarded.unwrap_or(peer))
    }
}

/// The caller as the API counts them.
pub struct Client(pub ClientKey);

impl FromRequestParts<ApiState> for Client {
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        // Missing only when the server wasn't started with connect info (some tests).
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map_or(IpAddr::from([0, 0, 0, 0]), |c| c.0.ip());
        std::future::ready(Ok(Self(state.clients.resolve(&parts.headers, peer))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver(trusted: &str) -> ClientResolver {
        ClientResolver {
            header: Some(HeaderName::from_static("cf-connecting-ip")),
            trusted: vec![Cidr::parse(trusted).unwrap()],
        }
    }

    fn headers(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", value.parse().unwrap());
        h
    }

    #[test]
    fn the_header_counts_only_from_a_trusted_peer() {
        let r = resolver("10.0.0.0/8");
        let peer: IpAddr = "10.1.1.1".parse().unwrap();
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(
            r.resolve(&headers("203.0.113.9"), peer),
            ClientKey::from_ip(ip)
        );
        let stranger: IpAddr = "198.51.100.7".parse().unwrap();
        assert_eq!(
            r.resolve(&headers("203.0.113.9"), stranger),
            ClientKey::from_ip(stranger)
        );
    }

    #[test]
    fn a_mapped_ipv4_peer_is_matched_against_ipv4_proxies() {
        let r = resolver("10.0.0.0/8");
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(
            r.resolve(&headers("203.0.113.9"), "::ffff:10.1.1.1".parse().unwrap()),
            ClientKey::from_ip(ip)
        );
    }

    #[test]
    fn a_garbled_header_falls_back_to_the_peer() {
        let r = resolver("10.0.0.0/8");
        let peer: IpAddr = "10.1.1.1".parse().unwrap();
        assert_eq!(
            r.resolve(&headers("not an ip"), peer),
            ClientKey::from_ip(peer)
        );
        assert_eq!(r.resolve(&HeaderMap::new(), peer), ClientKey::from_ip(peer));
    }
}
