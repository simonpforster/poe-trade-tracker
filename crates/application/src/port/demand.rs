use std::net::{IpAddr, Ipv6Addr};

use super::search_repo::SearchId;

/// Who asked, for the per-client limits (ADR 0003): an IP, with IPv6 reduced to its /64 so
/// one household can't pose as many clients.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ClientKey {
    Ip(IpAddr),
}

// Written by hand so that `{:?}` never prints a visitor's address or a delegated user.
impl std::fmt::Debug for ClientKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClientKey(<redacted>)")
    }
}

impl ClientKey {
    #[must_use]
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => Self::Ip(ip),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::Ip(IpAddr::V4(v4)),
                None => Self::Ip(IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (!0u128 << 64)))),
            },
        }
    }

    /// The address of the client.
    #[must_use]
    pub fn ip(&self) -> IpAddr {
        let Self::Ip(ip) = self;
        *ip
    }
}

/// Where views are noted. Called on the request path, so it must not block:
/// the implementation batches and writes later (ADR 0002). A view, a delegated view and a
/// keepalive all do the same: they set the search's last-viewed time, bring it back to the
/// 3 hour interval and wake it if it is dormant (ADR 0003).
pub trait DemandRecorder: Send + Sync {
    fn record_view(&self, search: SearchId);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_has_the_address() {
        let key = ClientKey::from_ip("192.0.2.77".parse().unwrap());
        assert!(!format!("{key:?}").contains("192"));
    }

    #[test]
    fn ipv6_keys_on_the_64_and_mapped_v4_on_the_v4() {
        let a = ClientKey::from_ip("2001:db8:1:2:aaaa::1".parse().unwrap());
        let b = ClientKey::from_ip("2001:db8:1:2:bbbb::9".parse().unwrap());
        let c = ClientKey::from_ip("2001:db8:1:3::1".parse().unwrap());
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            ClientKey::from_ip("::ffff:192.0.2.1".parse().unwrap()),
            ClientKey::from_ip("192.0.2.1".parse().unwrap())
        );
    }
}
