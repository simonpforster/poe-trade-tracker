//! Who is asking: the CDN's client-IP header from a trusted proxy, else the peer.

use std::net::{IpAddr, SocketAddr};
use std::sync::Once;

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName};

use poe_trade_tracker_application::port::demand::ClientKey;

use super::ApiState;
use crate::config::{ApiConfig, Cidr};

static MISSING_CONNECT_INFO: Once = Once::new();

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

    /// The client behind `peer`. From a trusted proxy the header may be a list
    /// (`X-Forwarded-For`): the right-most address that is not itself a trusted proxy
    /// is the client. Anything else, or an unreadable header, keys on the peer.
    #[must_use]
    pub fn resolve(&self, headers: &HeaderMap, peer: IpAddr) -> ClientKey {
        // A dual-stack listener reports an IPv4 peer as `::ffff:a.b.c.d`.
        let peer = peer.to_canonical();
        let Some(name) = self.header.as_ref().filter(|_| self.is_trusted(peer)) else {
            return ClientKey::from_ip(peer);
        };
        // Closest hop first: the last header line, and the right end of each line.
        let lines: Vec<&str> = headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let mut hop = peer;
        let mut entries = lines.iter().rev().flat_map(|line| line.rsplit(','));
        for entry in entries.by_ref() {
            // Anything left of an unreadable entry could be the client's own claim.
            let Some(ip) = parse_addr(entry) else {
                tracing::warn!(header = %name, "unreadable client address; keying on the nearest proxy");
                return ClientKey::from_ip(hop);
            };
            if !self.is_trusted(ip) {
                return ClientKey::from_ip(ip);
            }
            hop = ip.to_canonical();
        }
        tracing::warn!(header = %name, "trusted proxy sent no client address; keying on the proxy");
        ClientKey::from_ip(peer)
    }

    fn is_trusted(&self, ip: IpAddr) -> bool {
        self.trusted
            .iter()
            .any(|net| net.contains(ip.to_canonical()))
    }
}

/// `203.0.113.9`, `203.0.113.9:4711`, `2001:db8::1` or `[2001:db8::1]:4711`.
fn parse_addr(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    text.parse::<IpAddr>()
        .ok()
        .or_else(|| text.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| text.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
}

/// The caller as the API counts them.
pub struct Client(pub ClientKey);

impl FromRequestParts<ApiState> for Client {
    type Rejection = std::convert::Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let peer = if let Some(info) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
            info.0.ip()
        } else {
            // The server must be started with `into_make_service_with_connect_info`;
            // without it every caller would share one key, and one limit.
            MISSING_CONNECT_INFO.call_once(|| {
                tracing::error!("requests carry no peer address: every client is counted as one");
            });
            IpAddr::from([0, 0, 0, 0])
        };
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
    fn a_list_header_gives_the_right_most_address_that_is_not_a_proxy() {
        let r = resolver("10.0.0.0/8");
        let peer: IpAddr = "10.1.1.1".parse().unwrap();
        let key = |ip: &str| ClientKey::from_ip(ip.parse().unwrap());
        // The left entries are whatever the client claimed; the proxies appended the rest.
        assert_eq!(
            r.resolve(&headers("1.1.1.1, 203.0.113.9, 10.0.0.5"), peer),
            key("203.0.113.9")
        );
        assert_eq!(
            r.resolve(&headers("203.0.113.9:4711"), peer),
            key("203.0.113.9")
        );
        assert_eq!(
            r.resolve(&headers("[2001:db8::1]:443"), peer),
            key("2001:db8::1")
        );
        assert_eq!(
            r.resolve(&headers("10.0.0.7, 10.0.0.5"), peer),
            key("10.1.1.1")
        );
    }

    #[test]
    fn several_header_lines_are_read_from_the_last_and_junk_stops_the_search() {
        let r = resolver("10.0.0.0/8");
        let peer: IpAddr = "10.1.1.1".parse().unwrap();
        let key = |ip: &str| ClientKey::from_ip(ip.parse().unwrap());
        let mut lines = HeaderMap::new();
        lines.append("cf-connecting-ip", "1.1.1.1".parse().unwrap());
        lines.append("cf-connecting-ip", "203.0.113.9, 10.0.0.5".parse().unwrap());
        assert_eq!(r.resolve(&lines, peer), key("203.0.113.9"));
        // 1.1.1.1 is left of junk, so it is never believed: the nearest proxy is the key.
        assert_eq!(
            r.resolve(&headers("1.1.1.1, junk, 10.0.0.5"), peer),
            key("10.0.0.5")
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
