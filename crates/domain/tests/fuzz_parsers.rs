//! Properties of the parsers that take untrusted text. Run longer with
//! `PROPTEST_CASES=1000000 cargo test -p poe-trade-tracker-domain --release --test fuzz_parsers`.

use std::fmt::Write as _;
use std::io::Write as _;

use base64::Engine;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::realm::Realm;
use poe_trade_tracker_domain::search::{Search, SearchError};
use poe_trade_tracker_domain::trade::TradeLink;
use proptest::prelude::*;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

/// Text likely to upset a parser: case-folding oddities, combining marks,
/// controls, percent escapes, HTML.
fn nasty() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        any::<char>().prop_map(String::from),
        "[a-zA-Z0-9 ]{1,8}",
        prop::sample::select(vec![
            "İ", "ß", "ﬁ", "\u{301}", "\u{0}", "\u{202e}", "\u{200b}", "\u{a0}", "\n", "%", "%2F",
            "%00", "%+1", "%E2%82", "..", "/", "\\", "?", "#", "@", ":", "\"", "'", "<", ">", "&",
            "q=", "{", "}", "’",
        ])
        .prop_map(String::from),
    ];
    prop::collection::vec(piece, 0..12).prop_map(|v| v.concat())
}

fn linkish() -> impl Strategy<Value = String> {
    (
        prop::sample::select(vec!["https://", "http://", "HTTPS://", "javascript:", ""]),
        prop_oneof![
            4 => Just("www.pathofexile.com".to_string()),
            1 => Just("pathofexile.com".to_string()),
            1 => nasty(),
        ],
        prop_oneof![
            3 => Just("/trade2/search/poe2/".to_string()),
            3 => Just("/trade/search/".to_string()),
            1 => nasty(),
        ],
        prop_oneof![1 => Just("Standard".to_string()), 3 => nasty()],
        prop_oneof![1 => "[A-Za-z0-9_-]{1,20}", 1 => nasty()],
        prop::sample::select(vec![
            "",
            "/",
            "/live",
            "/live/",
            "?q=1",
            "?q=%7B%7D",
            "#x",
            "/x",
        ]),
    )
        .prop_map(|(s, h, p, l, id, t)| format!("{s}{h}{p}{l}/{id}{t}"))
}

/// Escape as a URL path segment, the inverse of the parser's decoding.
fn encode(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        let _ = write!(out, "%{b:02X}");
        out
    })
}

fn gzip_id(bytes: &[u8]) -> String {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gz.write_all(bytes).unwrap();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(gz.finish().unwrap())
}

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        nasty().prop_map(Value::from),
    ];
    let key = prop_oneof![
        prop::sample::select(vec![
            "filters",
            "type_filters",
            "category",
            "option",
            "type",
            "status",
            "sort",
            "query",
            "stats",
            "account",
            "name",
            "min",
            "max",
        ])
        .prop_map(String::from),
        nasty(),
    ];
    leaf.prop_recursive(5, 40, 6, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::hash_map(key.clone(), inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// A query object that can be a public search: nothing the rules reject.
fn plain_query() -> impl Strategy<Value = Value> {
    (nasty(), -1000i64..1000, prop::collection::vec(nasty(), 0..4)).prop_map(|(name, n, stats)| {
        json!({
            "type": name,
            "stats": [{"type": "and", "filters": stats.iter().map(|s| json!({"id": s})).collect::<Vec<_>>()}],
            "filters": {"trade_filters": {"filters": {"price": {"min": n}}}},
        })
    })
}

fn standard(realm: Realm, query: Value) -> Result<Search, SearchError> {
    Search::new(realm, League::new("Standard").unwrap(), query)
}

proptest! {
    #[test]
    fn trade_links_parse_only_trade_site_searches(url in linkish()) {
        if let Ok(link) = TradeLink::parse(&url) {
            let host = url.trim().split("//").nth(1).unwrap().split('/').next().unwrap().to_lowercase();
            prop_assert!(host == "pathofexile.com" || host.ends_with(".pathofexile.com"));
            prop_assert!(!link.league().as_str().contains(char::is_control));
        }
    }

    #[test]
    fn id_links_survive_a_round_trip(
        league in nasty(),
        id in "[A-Za-z0-9_-]{1,40}",
        poe2 in any::<bool>(),
    ) {
        if let Ok(league) = League::new(&league) {
            let path = if poe2 { "trade2/search/poe2" } else { "trade/search" };
            let url = format!("https://www.pathofexile.com/{path}/{}/{id}", encode(league.as_str()));
            let link = TradeLink::parse(&url);
            prop_assert!(link.is_ok() || matches!(league.as_str(), "." | ".."), "{url}");
            if let Ok(link) = link {
                prop_assert_eq!(link.league(), &league);
                prop_assert_eq!(link.realm() == Realm::Poe2, poe2);
            }
        }
    }

    #[test]
    fn links_never_panic_whatever_they_hold(url in linkish(), text in nasty()) {
        let _ = Search::from_link(&url);
        let _ = Search::from_input(&text, Some((Realm::Poe1, League::new("Standard").unwrap())));
        let _ = Search::from_input(&format!("{{{text}"), None);
    }

    #[test]
    fn any_json_is_a_search_or_a_named_refusal(q in json_value()) {
        match standard(Realm::Poe2, q) {
            Ok(search) => {
                let query = search.query();
                prop_assert_eq!(&query["status"], &json!({"option": "securable"}));
                prop_assert!(query.get("sort").is_none());
                prop_assert_eq!(serde_json::to_string(&query).is_ok(), true);
                prop_assert_eq!(search.public_id_hex().len(), 32);
            }
            Err(e) => prop_assert!(!e.kind().is_empty()),
        }
    }

    #[test]
    fn canonicalising_twice_changes_nothing(q in json_value()) {
        if let Ok(first) = standard(Realm::Poe2, q) {
            // A query that itself holds an object named `query` is a request
            // body once its status is there, and is refused as one.
            match standard(Realm::Poe2, first.query()) {
                Ok(again) => prop_assert_eq!(again, first),
                Err(e) => prop_assert!(first.query()["query"].is_object(), "{e}"),
            }
        }
    }

    #[test]
    fn spelling_and_order_do_not_change_the_identity(q in plain_query()) {
        let compact = Search::from_input(&q.to_string(), Some((Realm::Poe1, League::new("Standard").unwrap()))).unwrap();
        let pretty = Search::from_input(
            &serde_json::to_string_pretty(&q).unwrap(),
            Some((Realm::Poe1, League::new("Standard").unwrap())),
        )
        .unwrap();
        let wrapped = standard(Realm::Poe1, json!({"query": q, "sort": {"price": "desc"}})).unwrap();
        let by_id = Search::from_link(&format!(
            "https://www.pathofexile.com/trade/search/Standard/{}",
            gzip_id(compact.query().to_string().as_bytes())
        ))
        .unwrap();
        prop_assert_eq!(&pretty, &compact);
        prop_assert_eq!(&wrapped, &compact);
        prop_assert_eq!(&by_id, &compact);
    }

    #[test]
    fn unicode_forms_do_not_change_the_identity(name in nasty()) {
        let nfc = standard(Realm::Poe2, json!({"name": name.nfc().collect::<String>()}));
        let nfd = standard(Realm::Poe2, json!({"name": name.nfd().collect::<String>()}));
        prop_assert_eq!(nfc, nfd);
    }

    #[test]
    fn realm_and_league_separate_identities(
        q in plain_query(),
        a in nasty(),
        b in nasty(),
    ) {
        let one = standard(Realm::Poe1, q.clone()).unwrap();
        let two = standard(Realm::Poe2, q.clone()).unwrap();
        prop_assert_ne!(one.hash(), two.hash());
        if let (Ok(a), Ok(b)) = (League::new(&a), League::new(&b)) {
            let in_a = Search::new(Realm::Poe2, a.clone(), q.clone()).unwrap();
            let in_b = Search::new(Realm::Poe2, b.clone(), q).unwrap();
            prop_assert_eq!(in_a.hash() == in_b.hash(), a == b);
        }
    }

    #[test]
    fn numbers_past_2_pow_53_are_refused(n in any::<i64>(), f in any::<f64>()) {
        let limit = 1_i64 << 53;
        let limit_f = 9_007_199_254_740_992.0_f64;
        let result = standard(Realm::Poe2, json!({"filters": {"n": n}}));
        if n.unsigned_abs() > limit.unsigned_abs() {
            prop_assert_eq!(result, Err(SearchError::NumberOutOfRange));
        } else {
            prop_assert!(result.is_ok());
        }
        if f.is_finite() {
            let result = standard(Realm::Poe2, json!({"filters": {"n": f}}));
            prop_assert_eq!(result.is_ok(), f.abs() <= limit_f);
        }
    }

    #[test]
    fn corrupted_gzip_is_refused_quietly(q in json_value(), at in any::<prop::sample::Index>(), b in any::<u8>()) {
        let mut raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(gzip_id(q.to_string().as_bytes()))
            .unwrap();
        let i = at.index(raw.len());
        raw[i] = b;
        let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let _ = Search::from_link(&format!("https://www.pathofexile.com/trade/search/Standard/{id}"));
    }

    #[test]
    fn arbitrary_ids_never_panic(id in "(H4sI)?[A-Za-z0-9_=-]{0,480}") {
        let _ = Search::from_link(&format!("https://www.pathofexile.com/trade2/search/poe2/Standard/{id}"));
    }
}

#[test]
fn decompression_bombs_are_refused() {
    for size in [64 * 1024 + 1, 1 << 20, 64 << 20] {
        let mut json = b"{\"a\":\"".to_vec();
        json.resize(size, b'x');
        json.extend(b"\"}");
        let url = format!(
            "https://www.pathofexile.com/trade/search/Standard/{}",
            gzip_id(&json)
        );
        // The biggest bomb's id is already past the length cap for ids.
        let refused = Search::from_link(&url).unwrap_err();
        assert!(
            refused == SearchError::TooLarge
                || (size > 1 << 20 && refused == SearchError::NotATradeLink),
            "{size}: {refused:?}"
        );
    }
    let deep = format!("{{\"a\":{}{}}}", "[".repeat(5000), "]".repeat(5000));
    let url = format!(
        "https://www.pathofexile.com/trade/search/Standard/{}",
        gzip_id(deep.as_bytes())
    );
    assert!(Search::from_link(&url).is_err());
}
