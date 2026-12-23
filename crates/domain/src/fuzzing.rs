//! Entry points for the cargo-fuzz targets (`fuzz/`), also run by the unit tests on stable:
//! each takes arbitrary bytes, panics only when an invariant breaks, and replays the
//! committed corpus.

use std::io::Write as _;

use base64::Engine as _;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::league::League;
use crate::realm::Realm;
use crate::search::{MAX_QUERY_BYTES, Search, SearchError};
use crate::trade::TradeLink;

const MAX_EXACT: f64 = 9_007_199_254_740_992.0;
/// A bomb grows in units of this many bytes, up to 256 KiB: past the 64 KiB cap, and cheap.
const BOMB_UNIT: usize = 256;

fn standard() -> League {
    League::new("Standard").expect("a valid league")
}

fn realm_of(byte: u8) -> Realm {
    if byte & 1 == 0 {
        Realm::Poe1
    } else {
        Realm::Poe2
    }
}

fn link_for(realm: Realm, id: &str) -> String {
    let path = match realm {
        Realm::Poe1 => "trade/search",
        Realm::Poe2 => "trade2/search/poe2",
    };
    format!("https://www.pathofexile.com/{path}/Standard/{id}")
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(bytes).expect("writing to memory");
    gz.finish().expect("writing to memory")
}

/// Link and id decoding. The first byte picks the form: the rest as link text, as a raw id
/// (so the fuzzer mutates the gzip stream itself), as the gzipped bytes of an id, or as a
/// repeated pattern that inflates far past the size cap.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn trade_link(data: &[u8]) {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let realm = realm_of(mode);
    let url = match mode >> 1 & 3 {
        0 => String::from_utf8_lossy(rest).into_owned(),
        1 => link_for(realm, &b64(rest)),
        2 => link_for(realm, &b64(&gzip(rest))),
        _ => {
            let Some((units, pattern)) = rest.split_first_chunk::<2>() else {
                return;
            };
            let pattern = &pattern[..pattern.len().min(64)];
            if pattern.is_empty() {
                return;
            }
            let total = usize::from(u16::from_le_bytes(*units) & 0x3ff) * BOMB_UNIT;
            let bomb: Vec<u8> = pattern.iter().copied().cycle().take(total).collect();
            link_for(realm, &b64(&gzip(&bomb)))
        }
    };
    check_link(&url);
    check_search(&Search::from_input(&url, Some((realm, standard()))));
}

fn check_link(url: &str) {
    let Ok(link) = TradeLink::parse(url) else {
        return;
    };
    let host = url
        .trim()
        .split_once("//")
        .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
        .map(|authority| authority.rsplit('@').next().unwrap_or(authority))
        .map(|authority| {
            authority
                .split(':')
                .next()
                .unwrap_or(authority)
                .to_lowercase()
        })
        .expect("a parsed link has an authority");
    assert!(
        host == "pathofexile.com" || host.ends_with(".pathofexile.com"),
        "{url}"
    );
    let league = link.league().as_str();
    assert!(!league.contains(char::is_control) && !matches!(league, "." | ".."));
}

/// Canonicalisation of query JSON text: idempotent, order and spelling independent, bounded.
/// The first byte picks the realm.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn canonical(data: &[u8]) {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let realm = realm_of(first);
    let text = String::from_utf8_lossy(rest);
    check_search(&Search::from_input(&text, Some((realm, standard()))));
}

fn check_search(result: &Result<Search, SearchError>) {
    let search = match result {
        Ok(search) => search,
        Err(error) => {
            assert_ne!(error.kind(), "");
            return;
        }
    };
    let canonical = search.canonical();
    assert!(canonical.len() as u64 <= MAX_QUERY_BYTES);
    let query = search.query();
    assert_eq!(query["status"], serde_json::json!({"option": "securable"}));
    assert!(query.get("sort").is_none());
    assert!(!names_an_account(query.get("filters")), "{canonical}");
    assert_numbers_exact(&query);
    assert_eq!(search.public_id_hex().len(), 32);
    assert!(search.label().chars().count() <= 80);

    // A canonical query with a `query` object of its own reads as a request body again, and is
    // refused with its status as an extra key: the one query that isn't a fixed point.
    if matches!(query.get("query"), Some(Value::Object(_))) {
        return;
    }
    let league = search.league().clone();
    let again = Search::new(search.realm(), league.clone(), query.clone())
        .expect("a canonical query canonicalises");
    assert_eq!(&again, search, "not idempotent: {canonical}");

    let spellings = [
        scrambled(&query),
        serde_json::to_string_pretty(&query).expect("JSON"),
        serde_json::to_string(&nfd(&query)).expect("JSON"),
    ];
    for text in spellings {
        let same = Search::from_input(&text, Some((search.realm(), league.clone())))
            .expect("another spelling of a canonical query");
        assert_eq!(&same, search, "{text}");
    }
}

fn names_an_account(filters: Option<&Value>) -> bool {
    match filters {
        Some(Value::Object(map)) => map
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("account") || names_an_account(Some(v))),
        Some(Value::Array(items)) => items.iter().any(|v| names_an_account(Some(v))),
        _ => false,
    }
}

fn assert_numbers_exact(value: &Value) {
    match value {
        Value::Number(n) => {
            let beyond = n.as_f64().is_none_or(|f| f.abs() > MAX_EXACT);
            assert!(!beyond, "{n} is not exact in JCS");
        }
        Value::Array(items) => items.iter().for_each(assert_numbers_exact),
        Value::Object(map) => map.values().for_each(assert_numbers_exact),
        _ => {}
    }
}

/// The same JSON with keys in reverse order and spaces everywhere.
fn scrambled(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(scrambled).collect();
            format!(" [ {} ] ", inner.join(" , "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .rev()
                .map(|(k, v)| format!("{} :\n{}", Value::from(k.as_str()), scrambled(v)))
                .collect();
            format!(" {{ {} }} ", inner.join(" ,\t"))
        }
        other => other.to_string(),
    }
}

/// Every string and key decomposed: the same query, spelled the other Unicode way.
fn nfd(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(s.nfd().collect()),
        Value::Array(items) => Value::Array(items.iter().map(nfd).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.nfd().collect(), nfd(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn any_bytes_keep_the_invariants(data in prop::collection::vec(any::<u8>(), 0..300)) {
            trade_link(&data);
            canonical(&data);
        }

        /// JSON text close to a real query, so the checks reach their invariants.
        #[test]
        fn query_like_json_is_a_fixed_point(
            name in "\\PC{0,12}",
            n in -(1_i64 << 53)..(1_i64 << 53),
            tail in "[ ,:\\[\\]{}\"a-z0-9]{0,24}",
        ) {
            let text = format!("\u{1}{{\"name\":{},\"filters\":{{\"n\":{n}}},\"x\":[{tail}]}}", serde_json::Value::from(name));
            canonical(text.as_bytes());
        }
    }

    /// Replays the committed corpus on stable.
    #[test]
    fn the_corpus_passes() {
        for (target, run) in [
            ("trade_link", trade_link as fn(&[u8])),
            ("canonical", canonical),
        ] {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fuzz/corpus")
                .join(target);
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{dir:?}: {e}")) {
                let path = entry.unwrap().path();
                run(&std::fs::read(&path).unwrap());
            }
        }
    }
}
