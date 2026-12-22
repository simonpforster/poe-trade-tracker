//! Hostile trade site responses and rate-limit headers.

use proptest::prelude::*;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;

use super::codec::{search_body, search_path};
use super::limits::retry_after;
use super::*;

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        ".{0,12}".prop_map(Value::from),
        prop::sample::select(vec!["2026-12-22T10:00:00Z", "divine", ".", ""]).prop_map(Value::from),
    ];
    let key = prop_oneof![
        prop::sample::select(vec![
            "result", "listing", "item", "price", "amount", "currency", "account", "name",
            "indexed", "id", "total",
        ])
        .prop_map(String::from),
        ".{0,4}",
    ];
    leaf.prop_recursive(5, 40, 6, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::hash_map(key.clone(), inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// A fetch response with some fields replaced by arbitrary JSON.
fn fetch_response() -> impl Strategy<Value = Value> {
    prop::collection::vec((0usize..9, json_value()), 0..3).prop_map(|swaps| {
        let mut v = json!({"result": [{
            "id": "abc",
            "listing": {"indexed": "2026-12-22T10:00:00Z", "account": {"name": "Seller"},
                        "price": {"amount": 1.5, "currency": "divine"}},
            "item": {"id": "item"}
        }]});
        for (at, x) in swaps {
            let path = [
                "/result",
                "/result/0",
                "/result/0/id",
                "/result/0/listing",
                "/result/0/listing/price",
                "/result/0/listing/price/amount",
                "/result/0/listing/account",
                "/result/0/listing/indexed",
                "/result/0/item",
            ][at];
            if let Some(slot) = v.pointer_mut(path) {
                *slot = x;
            }
        }
        v
    })
}

proptest! {
    #[test]
    fn responses_never_panic(found in json_value(), fetched in fetch_response()) {
        let _ = serde_json::from_value::<SearchResult>(found);
        if let Ok(f) = serde_json::from_value::<FetchResult>(fetched) {
            for listing in f.into_listings() {
                prop_assert!(listing.amount.is_finite() && listing.amount >= 0.0);
                prop_assert!(!listing.currency.is_empty());
            }
        }
    }

    #[test]
    fn any_search_is_sent_as_instant_buyout_cheapest_first(
        league in ".{1,20}",
        text in ".{0,20}",
        poe1 in any::<bool>(),
    ) {
        if let Ok(league) = League::new(&league) {
            let realm = if poe1 { Realm::Poe1 } else { Realm::Poe2 };
            let search = Search::new(realm, league.clone(), json!({"term": text})).unwrap();
            let body = search_body(&search);
            prop_assert_eq!(&body["query"]["status"]["option"], "securable");
            prop_assert_eq!(&body["sort"]["price"], "asc");
            let path = search_path(realm, league.as_str());
            prop_assert!(path.starts_with("/api/trade"));
        }
    }

    #[test]
    fn rate_limit_headers_never_panic(rules in "[ -~]{0,20}", limits in "[0-9:, x-]{0,40}", state in "[0-9:, x-]{0,40}") {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-rate-limit-rules", format!("Ip,{rules}")),
            ("x-rate-limit-ip", limits.clone()),
            ("x-rate-limit-ip-state", state),
            ("retry-after", limits),
        ] {
            h.insert(k, v.parse().unwrap());
        }
        let now = Instant::now();
        let mut limiter = RateLimiter::new(10);
        let endpoint = Endpoint::Search(Realm::Poe1);
        let _ = (limiter.observe(endpoint, now, now, false, &h), retry_after(&h));
        let _ = limiter.delay(endpoint, now);
    }

    #[test]
    fn waits_can_be_added_to_now(secs in any::<u64>()) {
        let mut h = HeaderMap::new();
        h.insert("retry-after", secs.to_string().parse().unwrap());
        let wait = retry_after(&h).unwrap();
        prop_assert!(Instant::now().checked_add(wait).is_some(), "{secs}s");
    }
}
