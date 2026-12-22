use std::net::{IpAddr, Ipv6Addr};

use super::search_repo::SearchId;

/// Who asked, for counting distinct viewers (ADR 0003): an IP, with IPv6
/// reduced to its /64 so one household can't pose as many clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientKey(IpAddr);

impl ClientKey {
    #[must_use]
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => Self(ip),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self(IpAddr::V4(v4)),
                None => Self(IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (!0u128 << 64)))),
            },
        }
    }

    #[must_use]
    pub fn ip(self) -> IpAddr {
        self.0
    }
}

/// Where views are noted. Called on the request path, so it must not block:
/// the implementation batches and writes later (ADR 0002).
pub trait DemandRecorder: Send + Sync {
    fn record_view(&self, search: SearchId, client: ClientKey);
}

#[cfg(test)]
mod tests {
    use super::*;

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
