//! Entry points for the cargo-fuzz targets (`fuzz/`), also run by the unit tests on stable.

use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tokio::time::Instant;

use poe_trade_tracker_domain::item::{Item, MAX_ICON, MAX_PROPERTIES, MAX_TEXT, MAX_VALUES};
use poe_trade_tracker_domain::realm::Realm;

use super::Endpoint;
use super::items::{MAX_CATEGORIES, MAX_ENTRIES, MAX_STRING, MAX_TOTAL_ENTRIES, parse_items};
use super::limits::{MAX_WAIT, RateLimiter, retry_after};
use super::listings::{FetchResult, LeaguesResult, SearchResult, fill};

/// A trade site response body, read as every shape the client expects of it.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn trade_response(data: &[u8]) {
    let Ok(value) = serde_json::from_slice::<Value>(data) else {
        return;
    };
    let text = String::from_utf8_lossy(data);
    assert!(fill(&text, &[Some(&text), None, Some("v")]).len() <= 4 * MAX_TEXT);
    let _ = serde_json::from_value::<SearchResult>(value.clone());
    if let Ok(fetched) = serde_json::from_value::<FetchResult>(value.clone()) {
        let present = fetched.result.iter().flatten().count();
        let listings = fetched.into_listings();
        assert!(listings.len() <= present);
        for listing in listings {
            assert!(listing.amount.is_finite() && listing.amount > 0.0);
            assert_ne!(listing.currency, "");
            assert_ne!(listing.seller.as_deref(), Some(""));
            if let Some(item) = listing.item {
                assert_item_within_allowlist(&item);
            }
        }
    }
    if let Ok(leagues) = serde_json::from_value::<LeaguesResult>(value) {
        let names = leagues.names();
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
    }
}

/// What an [`Item`] may hold whatever the site sent: sound short text, a CDN icon, bounded lists.
pub(super) fn assert_item_within_allowlist(item: &Item) {
    let sound = |s: &str| !s.is_empty() && s.len() <= MAX_TEXT && !s.chars().any(char::is_control);
    assert!(sound(&item.type_line));
    assert!(
        item.name
            .iter()
            .chain(&item.base_type)
            .chain(&item.rarity)
            .all(|s| sound(s))
    );
    assert!(
        item.icon
            .as_deref()
            .is_none_or(|u| u.starts_with("https://web.poecdn.com/") && u.len() <= MAX_ICON)
    );
    assert!(item.properties.len() <= MAX_PROPERTIES);
    for property in &item.properties {
        assert!(sound(&property.name) && property.values.len() <= MAX_VALUES);
        assert!(property.values.iter().all(|v| sound(v)));
    }
}

/// A `data/items` body: whatever it says, the list stays within its caps and holds no odd string.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn items_response(data: &[u8]) {
    let Ok(list) = parse_items(data) else {
        return;
    };
    let sound =
        |s: &str| !s.trim().is_empty() && s.len() <= MAX_STRING && !s.chars().any(char::is_control);
    assert!(!list.categories.is_empty() && list.categories.len() <= MAX_CATEGORIES);
    let mut total = 0;
    for category in &list.categories {
        assert!(sound(&category.id) && sound(&category.label));
        assert!(!category.entries.is_empty() && category.entries.len() <= MAX_ENTRIES);
        total += category.entries.len();
        let mut known = std::collections::HashSet::new();
        for entry in &category.entries {
            assert!(
                known.insert((&entry.base_type, &entry.name)),
                "a repeated row"
            );
            assert!(sound(&entry.base_type));
            assert!(entry.name.as_deref().is_none_or(sound));
        }
    }
    assert!(total <= MAX_TOTAL_ENTRIES);
}

/// `Name: value` lines, the way a response's headers arrive. Lines that aren't headers are
/// skipped.
pub(crate) fn header_lines(text: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(':')
            && let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.trim().as_bytes()),
                HeaderValue::from_str(value.trim()),
            )
        {
            headers.append(name, value);
        }
    }
    headers
}

/// A run of responses to one limiter, separated by `--` lines. Each starts with `status
/// elapsed-ms endpoint`, then its headers. Waits must stay bounded and a 429 must always
/// cost a wait.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn rate_limit_headers(data: &[u8]) {
    let text = String::from_utf8_lossy(data);
    let mut limiter = RateLimiter::new(10);
    let start = Instant::now();
    let mut elapsed = Duration::ZERO;
    for response in text.split("\n--\n").take(16) {
        let (first, rest) = response.split_once('\n').unwrap_or((response, ""));
        let mut words = first.split_whitespace();
        let too_many = words.next() == Some("429");
        let step = words
            .next()
            .and_then(|w| w.parse::<u32>().ok())
            .unwrap_or(0);
        let realm = if words.next() == Some("poe1") {
            Realm::Poe1
        } else {
            Realm::Poe2
        };
        let endpoint = match step % 4 {
            0 => Endpoint::Search(realm),
            1 => Endpoint::Fetch(realm),
            2 => Endpoint::Data(realm),
            _ => Endpoint::Items(realm),
        };
        elapsed += Duration::from_millis(u64::from(step));
        let now = start + elapsed;
        let sent_at = now.checked_sub(Duration::from_millis(50)).unwrap_or(start);
        let headers = header_lines(rest);

        if let Some(wait) = retry_after(&headers) {
            assert!(wait <= MAX_WAIT);
        }
        let pause = limiter.observe(endpoint, sent_at, now, too_many, &headers);
        if too_many {
            let wait = pause.expect("a 429 always pauses");
            assert!(wait >= Duration::from_secs(1), "a 429 paused for {wait:?}");
        }
        if let Some(wait) = pause {
            assert!(wait <= MAX_WAIT);
            assert!(limiter.delay(endpoint, now) >= wait);
        }
        let delay = limiter.delay(endpoint, now);
        assert!(delay <= MAX_WAIT * 2, "a wait of {delay:?}");
        match limiter.reserve(endpoint, now, Duration::from_secs(15)) {
            Ok(at) => assert!(at >= now),
            Err(wait) => assert!(wait > Duration::from_secs(15)),
        }
        if let Some(rate) = limiter.sustained_per_hour(endpoint) {
            assert!(rate.is_finite() && rate > 0.0, "{rate}");
        }
        let _ = limiter.tightest(now);
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn any_bytes_keep_the_invariants(data in prop::collection::vec(any::<u8>(), 0..400)) {
            trade_response(&data);
            rate_limit_headers(&data);
            items_response(&data);
        }

        #[test]
        fn numbers_in_the_limit_headers_never_overflow_a_wait(
            numbers in prop::collection::vec(prop_oneof![Just(0_u64), Just(1), Just(u64::MAX), any::<u64>()], 6),
            too_many in any::<bool>(),
        ) {
            let [a, b, c, d, e, f] = numbers[..] else { unreachable!() };
            let status = if too_many { 429 } else { 200 };
            let text = format!(
                "{status} 0 poe2\nRetry-After: {f}\nX-Rate-Limit-Rules: Ip\n\
                 X-Rate-Limit-Ip: {a}:{b}:{c}\nX-Rate-Limit-Ip-State: {d}:{b}:{e}"
            );
            rate_limit_headers(text.as_bytes());
        }
    }

    mod round_trip {
        use serde_json::{Value, json};

        use super::*;
        use crate::inbound::http::api::dto;
        use crate::outbound::persistence::{decode_item, encode_item};
        use crate::outbound::trade::listings::parse_item;

        const CANARY: &str = "CANARY-77c1";

        fn keys(value: &Value) -> std::collections::BTreeSet<&str> {
            value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect()
        }

        fn property() -> impl Strategy<Value = Value> {
            (
                "[A-Za-z {}0-9]{0,20}",
                prop::collection::vec(("[a-z0-9 ]{0,12}", any::<u8>()), 0..12),
                any::<u8>(),
                any::<bool>(),
            )
                .prop_map(|(name, values, mode, big)| {
                    let mut values: Vec<Value> =
                        values.iter().map(|(v, n)| json!([v, n])).collect();
                    if big {
                        // The canary sits past every cap, in a slot far over the limit.
                        values.push(json!([format!("{}{CANARY}", "y".repeat(300_000)), 0]));
                    }
                    json!({"name": name, "values": values, "displayMode": mode, "type": 5,
                           "progress": 0.5, "suffix": CANARY, "extra": [CANARY], CANARY: 1})
                })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn stored_and_served_items_have_exactly_the_allowlisted_keys(
                props in prop::collection::vec(property(), 0..24),
                frame in prop_oneof![Just(json!(4)), Just(json!(3)), Just(json!("x")), Just(json!(null))],
            ) {
                let raw = json!({
                    "typeLine": "Vaal Grim Feast", "name": "", "baseType": "Grim Feast",
                    "frameType": frame, "icon": "https://web.poecdn.com/a.png",
                    "properties": props, "explicitMods": [CANARY], "note": CANARY,
                    "id": CANARY, "extended": {"hashes": CANARY}, "league": CANARY,
                });
                let item = parse_item(&raw).unwrap();
                assert_item_within_allowlist(&item);
                let stored = encode_item(&item).unwrap();
                let stored_json: Value = serde_json::from_str(&stored).unwrap();
                assert!(keys(&stored_json).is_subset(&["n", "t", "b", "r", "i", "p"].into()));
                for pair in stored_json.get("p").and_then(Value::as_array).into_iter().flatten() {
                    assert_eq!(pair.as_array().unwrap().len(), 2, "[name, values] only");
                }
                let back = decode_item(Some(&stored)).unwrap();
                assert_eq!(back, item);
                let served = serde_json::to_value(dto::Item::from(&back)).unwrap();
                assert_eq!(
                    keys(&served),
                    ["base_type", "icon", "name", "properties", "rarity", "type_line"].into()
                );
                for property in served["properties"].as_array().unwrap() {
                    assert_eq!(keys(property), ["name", "values"].into());
                }
                assert!(!stored.contains(CANARY) && !served.to_string().contains(CANARY));
            }
        }
    }

    #[test]
    fn the_corpus_passes() {
        for (target, run) in [
            ("trade_response", trade_response as fn(&[u8])),
            ("rate_limit_headers", rate_limit_headers),
            ("items_response", items_response),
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
