use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;

use super::search_repo::SearchId;

/// Who asked, for counting distinct viewers (ADR 0003): an IP, with IPv6
/// reduced to its /64 so one household can't pose as many clients, or a user a service
/// token vouches for. The two kinds never compare equal, and a delegated key is only
/// distinct within its token.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ClientKey {
    Ip(IpAddr),
    Delegated(Arc<str>, [u8; 16]),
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

    /// A user of the service `token` (its name), as that service names them.
    #[must_use]
    pub fn delegated(token: &Arc<str>, key: [u8; 16]) -> Self {
        Self::Delegated(Arc::clone(token), key)
    }

    /// The address of an IP client; `None` for a delegated one.
    #[must_use]
    pub fn ip(&self) -> Option<IpAddr> {
        match self {
            Self::Ip(ip) => Some(*ip),
            Self::Delegated(..) => None,
        }
    }

    /// Vouched for by a service token, so exempt from the per-client limits.
    #[must_use]
    pub fn is_delegated(&self) -> bool {
        matches!(self, Self::Delegated(..))
    }
}

/// Where views are noted. Called on the request path, so it must not block:
/// the implementation batches and writes later (ADR 0002).
pub trait DemandRecorder: Send + Sync {
    /// A client looked at a search. A delegated client's view also wakes a dormant search
    /// outside the global wake cap.
    fn record_view(&self, search: SearchId, client: ClientKey);

    /// A service keeps a search alive: it resets the dormancy clock and wakes a dormant
    /// search (outside the global wake cap), and adds nothing to the demand score.
    fn record_keepalive(&self, search: SearchId);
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
    fn a_delegated_key_never_equals_an_ip_and_stays_redacted() {
        let name: Arc<str> = Arc::from("queue");
        let key = ClientKey::delegated(&name, [7; 16]);
        assert_ne!(key, ClientKey::from_ip("7.7.7.7".parse().unwrap()));
        assert_ne!(key, ClientKey::delegated(&Arc::from("other"), [7; 16]));
        assert_ne!(key, ClientKey::delegated(&name, [8; 16]));
        assert_eq!(key, ClientKey::delegated(&name, [7; 16]));
        let shown = format!("{key:?}");
        assert!(!shown.contains("queue") && !shown.contains('7'));
        assert!(key.is_delegated() && key.ip().is_none());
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
