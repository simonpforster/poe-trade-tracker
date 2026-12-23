//! Entry points for the cargo-fuzz targets (`fuzz/`), also run by the unit tests on stable.

use std::net::IpAddr;

use poe_trade_tracker_application::port::demand::ClientKey;
use poe_trade_tracker_application::port::search_repo::Cursor;

use axum::http::{HeaderMap, HeaderValue, header};
use sha2::{Digest, Sha256};

use super::batch;
use super::client::ClientResolver;
use super::extract::parse_id;
use super::service::{ServiceTokens, bearer};
use super::views::{MAX_VIEWS, parses};
use crate::config::{ApiConfig, AppConfig, Cidr, ServiceToken};
use crate::outbound::trade::fuzzing::header_lines;

/// The client-IP header of a request from a proxy. Lines: the header's name, the trusted
/// proxies (comma separated), the peer, then `Name: value` header lines.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn client_ip(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.splitn(4, '\n');
    let (Some(name), Some(proxies), Some(peer), headers) = (
        lines.next(),
        lines.next(),
        lines.next(),
        lines.next().unwrap_or(""),
    ) else {
        return;
    };
    let Ok(peer) = peer.trim().parse::<IpAddr>() else {
        return;
    };
    let trusted: Vec<Cidr> = proxies.split(',').filter_map(Cidr::parse).collect();
    let config = ApiConfig {
        client_ip_header: Some(name.trim().to_string()),
        trusted_proxies: trusted.clone(),
        ..AppConfig::default().api
    };
    let headers = header_lines(headers);
    let key = ClientResolver::new(&config).resolve(&headers, peer);

    let peer_key = ClientKey::from_ip(peer.to_canonical());
    if !trusted.iter().any(|net| net.contains(peer.to_canonical())) {
        assert_eq!(key, peer_key, "an untrusted peer chooses its own address");
    } else if key != peer_key {
        let named: Vec<ClientKey> = headers
            .values()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .filter_map(|entry| {
                let entry = entry.trim();
                entry
                    .parse::<IpAddr>()
                    .ok()
                    .or_else(|| entry.parse::<std::net::SocketAddr>().ok().map(|a| a.ip()))
                    .or_else(|| entry.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
            })
            .map(|ip| ClientKey::from_ip(ip.to_canonical()))
            .collect();
        assert!(named.contains(&key), "a key nobody named");
    }
}

/// Browse cursors and search ids from the URL: whatever they hold, they are read or refused,
/// and a cursor the API gave reads back.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn cursor(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    if let Some(cursor) = Cursor::decode(&text) {
        assert_eq!(Cursor::decode(&cursor.encode()), Some(cursor));
    }
    let _ = parse_id(&text);
    if let Some((key, id)) = data.split_first_chunk::<8>().and_then(|(key, rest)| {
        Some((
            i64::from_le_bytes(*key),
            i64::from_le_bytes(*rest.first_chunk::<8>()?),
        ))
    }) {
        let made = Cursor { key, id };
        assert_eq!(Cursor::decode(&made.encode()), Some(made), "{made:?}");
    }
}

/// The bearer header and the views body, untrusted input of the service endpoints: the first
/// line is the `Authorization` value, the rest is the body of `POST /api/v1/views`.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn service_input(data: &[u8]) {
    let (line, body) = data.split_at(data.iter().position(|b| *b == b'\n').unwrap_or(data.len()));
    let secret = "fuzz-secret";
    let tokens = ServiceTokens::new(&ApiConfig {
        service_tokens: vec![ServiceToken {
            name: "fuzz".into(),
            hash: Sha256::digest(secret.as_bytes()).into(),
        }],
        ..AppConfig::default().api
    });
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_bytes(line) {
        headers.insert(header::AUTHORIZATION, value);
        let asked = tokens.check(&headers);
        let text = String::from_utf8_lossy(line);
        // Only the right secret gets in; nothing else is read as anonymous.
        let right = bearer(&text) == Some(secret);
        assert_eq!(asked.as_ref().is_ok_and(Option::is_some), right);
        assert_eq!(asked.is_err(), !right);
    }
    let body = body.strip_prefix(b"\n").unwrap_or(body);
    if let Some(n) = parses(body) {
        assert!(n <= MAX_VIEWS);
    }
    if let Some(n) = batch::parses(body) {
        assert!(n <= batch::MAX_SEARCHES);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn any_bytes_keep_the_invariants(data in prop::collection::vec(any::<u8>(), 0..300)) {
            client_ip(&data);
            cursor(&data);
            service_input(&data);
        }

        #[test]
        fn views_bodies_are_read_or_refused(
            ids in prop::collection::vec("[0-9a-fA-F]{30,34}", 0..4),
            kind in "(view|keepalive|\\PC{0,5})",
        ) {
            let items: Vec<String> = ids
                .iter()
                .map(|id| format!(r#"{{"id":"{id}","client":"{id}","kind":"{kind}"}}"#))
                .collect();
            let mut data = b"Bearer fuzz-secret\n".to_vec();
            data.extend(format!(r#"{{"views":[{}]}}"#, items.join(",")).bytes());
            service_input(&data);
        }

        #[test]
        fn cursors_the_api_gave_read_back(key in any::<i64>(), id in any::<i64>()) {
            let made = Cursor { key, id };
            prop_assert_eq!(Cursor::decode(&made.encode()), Some(made));
        }
    }

    #[test]
    fn the_corpus_passes() {
        for (target, run) in [
            ("client_ip", client_ip as fn(&[u8])),
            ("cursor", cursor),
            ("service_input", service_input),
        ] {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fuzz/corpus")
                .join(target);
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{dir:?}: {e}")) {
                run(&std::fs::read(entry.unwrap().path()).unwrap());
            }
        }
    }
}
