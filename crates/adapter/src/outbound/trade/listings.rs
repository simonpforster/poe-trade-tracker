//! The trade site's responses, as far as listings need them.

use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use poe_trade_tracker_application::port::trade_search::TradeListing;
use poe_trade_tracker_domain::item::{Item, MAX_TEXT, cut};

#[derive(Deserialize)]
pub(super) struct SearchResult {
    pub(super) id: String,
    #[serde(default)]
    pub(super) total: u32,
    #[serde(default)]
    pub(super) result: Vec<String>,
}

/// `GET /api/trade*/data/leagues`: `{result: [{id, realm, text}]}`, with `PoE1`'s entries
/// repeated once per platform.
#[derive(Deserialize)]
pub(super) struct LeaguesResult {
    #[serde(default)]
    result: Vec<LeagueEntry>,
}

#[derive(Deserialize)]
struct LeagueEntry {
    id: String,
    realm: Option<String>,
}

impl LeaguesResult {
    /// League ids once each, in the site's order, for the PC platform: the console
    /// copies of a league carry the same name.
    pub(super) fn names(self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.result
            .into_iter()
            .filter(|l| !matches!(l.realm.as_deref(), Some("xbox" | "sony")))
            .map(|l| l.id)
            .filter(|id| seen.insert(id.clone()))
            .collect()
    }
}

#[derive(Deserialize)]
pub(super) struct FetchResult {
    /// `null` for listings removed since the search. Each is parsed on its
    /// own, so a malformed one doesn't lose the rest.
    pub(super) result: Vec<Option<serde_json::Value>>,
}

#[derive(Deserialize)]
struct Fetched {
    /// The listing's id.
    id: String,
    listing: Listing,
    /// Read apart from the listing: an item that doesn't parse loses only itself.
    #[serde(default)]
    item: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Listing {
    /// RFC 3339, e.g. `2026-12-22T10:11:12Z`.
    indexed: Option<String>,
    account: Option<Account>,
    price: Option<ListingPrice>,
}

#[derive(Deserialize)]
struct Account {
    name: String,
}

#[derive(Deserialize)]
struct ListingPrice {
    amount: f64,
    currency: String,
}

impl Fetched {
    /// `None` for a listing without a price: it can't be compared.
    fn into_listing(self) -> Option<TradeListing> {
        let price = self.listing.price?;
        if !price.amount.is_finite() || price.amount <= 0.0 || price.currency.is_empty() {
            return None;
        }
        Some(TradeListing {
            item: self.item.as_ref().and_then(parse_item),
            listing_id: self.id,
            amount: price.amount,
            currency: price.currency,
            indexed_at: self
                .listing
                .indexed
                .and_then(|t| OffsetDateTime::parse(&t, &Rfc3339).ok())
                .map(OffsetDateTime::unix_timestamp),
            seller: self
                .listing
                .account
                .map(|a| a.name)
                .filter(|name| !name.is_empty()),
        })
    }
}

/// How much of an item's property list is read before the domain's caps apply.
const SCAN_PROPERTIES: usize = 64;
const SCAN_VALUES: usize = 16;

/// The allowlisted fields of the site's item, and nothing else. `None` when there is no type
/// line to show. Every other field (mods, notes, ids, ...) is never looked at.
pub(super) fn parse_item(item: &serde_json::Value) -> Option<Item> {
    let text = |key: &str| item.get(key).and_then(serde_json::Value::as_str);
    let properties = item
        .get("properties")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .take(SCAN_PROPERTIES)
        .filter_map(parse_property);
    Item::new(
        text("name"),
        text("typeLine")?,
        text("baseType"),
        rarity(item.get("frameType")),
        text("icon"),
        properties,
    )
}

/// The site's frame type as a word. Unknown numbers have none.
fn rarity(frame_type: Option<&serde_json::Value>) -> Option<&'static str> {
    Some(match frame_type?.as_u64()? {
        0 => "normal",
        1 => "magic",
        2 => "rare",
        3 => "unique",
        4 => "gem",
        5 => "currency",
        6 => "divination",
        7 => "quest",
        8 => "prophecy",
        9 => "relic",
        _ => return None,
    })
}

/// A property as display strings: a value is `["20", 0]` or plain text, and `{n}` in the name
/// or a value stands for the n-th one.
pub(super) fn parse_property(property: &serde_json::Value) -> Option<(String, Vec<String>)> {
    // Positions are kept, so `{n}` still means the n-th value when one isn't text.
    let slots: Vec<Option<&str>> = property
        .get("values")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .take(SCAN_VALUES)
        .map(|v| {
            v.as_str()
                .or_else(|| v.get(0)?.as_str())
                .map(|t| cut(t, MAX_TEXT))
        })
        .collect();
    let name = property.get("name")?.as_str()?;
    Some((
        fill(name, &slots),
        slots
            .iter()
            .flatten()
            .map(|value| fill(value, &slots))
            .collect(),
    ))
}

/// `text` with each `{n}` (up to three digits) replaced by the n-th value; other braces stay.
/// One pass over at most `MAX_TEXT` bytes, and it stops once the output has passed that.
pub(super) fn fill(text: &str, values: &[Option<&str>]) -> String {
    let mut rest = cut(text, MAX_TEXT);
    let mut out = String::new();
    while out.len() <= MAX_TEXT {
        let Some(open) = rest.find('{') else { break };
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        let digits = tail.bytes().take(3).take_while(u8::is_ascii_digit).count();
        let value = (digits > 0 && tail.as_bytes().get(digits) == Some(&b'}'))
            .then(|| tail[..digits].parse::<usize>().ok())
            .flatten()
            .and_then(|n| *values.get(n)?);
        if let Some(value) = value {
            out.push_str(cut(value, MAX_TEXT));
            rest = &tail[digits + 1..];
        } else {
            out.push('{');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

impl FetchResult {
    /// Listings come cheapest first, and stay in that order.
    pub(super) fn into_listings(self) -> Vec<TradeListing> {
        let returned: Vec<_> = self.result.into_iter().flatten().collect();
        let count = returned.len();
        let parsed: Vec<Fetched> = returned
            .into_iter()
            .filter_map(|v| serde_json::from_value(v).ok())
            .collect();
        let listings: Vec<_> = parsed
            .into_iter()
            .filter_map(Fetched::into_listing)
            .collect();
        if listings.len() < count {
            tracing::warn!(
                skipped = count - listings.len(),
                of = count,
                "skipped malformed trade listings"
            );
        }
        listings
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn fetched_listings_carry_what_storage_keeps() {
        let fetched: FetchResult = serde_json::from_str(
            r#"{"result":[
              {"id":"a1","listing":{"method":"psapi","indexed":"2026-12-22T10:11:12Z",
                "account":{"name":"Seller#1234","online":null},
                "price":{"type":"~b/o","amount":220,"currency":"chaos"}},
               "item":{"typeLine":"Herald of Ice"}},
              null,
              {"id":"b2","listing":{"indexed":"2026-12-22T11:00:00+01:00",
                "price":{"type":"~b/o","amount":1.5,"currency":"divine"}},
               "item":{}},
              {"id":"c3","listing":{},"item":{}}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            fetched.into_listings(),
            [
                TradeListing {
                    listing_id: "a1".into(),
                    amount: 220.0,
                    currency: "chaos".into(),
                    indexed_at: Some(1_797_934_272),
                    seller: Some("Seller#1234".into()),
                    item: Item::new(None, "Herald of Ice", None, None, None, []),
                },
                TradeListing {
                    listing_id: "b2".into(),
                    amount: 1.5,
                    currency: "divine".into(),
                    indexed_at: Some(1_797_933_600),
                    seller: None,
                    item: None,
                },
            ],
            "the unpriced listing and the removed one are left out"
        );
    }

    #[test]
    fn malformed_listings_are_skipped() {
        let good = json!({"id": "g", "listing": {"price": {"amount": 1, "currency": "divine"}}, "item": {}});
        for bad in [
            json!({"id": "x", "listing": {"price": {"amount": 1, "currency": null}}, "item": {}}),
            json!({"id": "x", "listing": {"price": {"amount": -1, "currency": "chaos"}}, "item": {}}),
            json!({"id": "x", "listing": {"price": {"amount": 0, "currency": "chaos"}}, "item": {}}),
            json!({"id": "x", "listing": {"price": {"amount": 1, "currency": ""}}, "item": {}}),
            json!({"id": "x", "listing": {"account": null, "indexed": 3}, "item": {}}),
            json!({"listing": {}, "item": {}}),
            json!({"id": "x", "listing": {}}),
            json!("gone"),
        ] {
            let body = json!({ "result": [bad, good] });
            let fetched: FetchResult = serde_json::from_value(body).unwrap();
            let listings = fetched.into_listings();
            assert_eq!(listings.len(), 1, "{bad}");
            assert_eq!(listings[0].listing_id, "g");
        }
    }

    #[test]
    fn an_unreadable_time_or_blank_names_are_left_unset() {
        let fetched: FetchResult = serde_json::from_value(json!({"result": [{
            "id": "a",
            "listing": {"indexed": "yesterday", "account": {"name": ""},
                        "price": {"amount": 2, "currency": "chaos"}},
            "item": {}
        }]}))
        .unwrap();
        let [listing] = fetched.into_listings().try_into().unwrap();
        assert_eq!((listing.indexed_at, listing.seller), (None, None));
    }

    fn fetched_item(item: &serde_json::Value) -> Option<Item> {
        let body = json!({"result": [{"id": "a", "listing": {"price": {"amount": 1, "currency": "divine"}}, "item": item}]});
        let fetched: FetchResult = serde_json::from_value(body).unwrap();
        let [listing] = fetched.into_listings().try_into().unwrap();
        listing.item
    }

    #[test]
    fn an_item_keeps_the_allowlisted_fields_only() {
        let item = fetched_item(&json!({
            "name": "", "typeLine": "Vaal Grim Feast", "baseType": "Grim Feast", "frameType": 4,
            "icon": "https://web.poecdn.com/gen/image/x.png",
            "properties": [
                {"name": "Reservation", "values": [["35 Spirit", 0]], "displayMode": 0},
                {"name": "Costs {0} and {1} {2}", "values": [["5", 0], ["Mana", 0]], "displayMode": 3},
                {"name": "Tags, Spirit", "values": []},
                {"values": [["no name", 0]]}
            ],
            "explicitMods": ["secret mod"], "note": "~price 1 divine", "id": "abc",
            "extended": {"hashes": {}}, "identified": true
        }))
        .unwrap();
        let shown = format!("{item:?}");
        for leaked in ["secret", "price", "abc", "hashes", "identified"] {
            assert!(!shown.contains(leaked), "{leaked}: {shown}");
        }
        assert_eq!(item.name, None);
        assert_eq!(item.base_type.as_deref(), Some("Grim Feast"));
        assert_eq!(item.rarity.as_deref(), Some("gem"));
        let props: Vec<_> = item
            .properties
            .iter()
            .map(|p| (p.name.as_str(), p.values.clone()))
            .collect();
        assert_eq!(
            props,
            [
                ("Reservation", vec!["35 Spirit".to_string()]),
                ("Costs 5 and Mana {2}", vec!["5".into(), "Mana".into()]),
                ("Tags, Spirit", vec![]),
            ]
        );
    }

    #[test]
    fn a_bad_item_loses_only_the_item() {
        for bad in [
            json!(null),
            json!("text"),
            json!(7),
            json!([]),
            json!({}),
            json!({"typeLine": 5}),
            json!({"typeLine": ""}),
        ] {
            assert_eq!(fetched_item(&bad), None, "{bad}");
        }
        let item = fetched_item(&json!({
            "typeLine": "Chaos Orb", "name": 3, "frameType": "x", "icon": ["a"],
            "properties": [1, null, {"name": 4}, {"name": "Stack", "values": [7, [8], "ok"]}]
        }))
        .unwrap();
        assert_eq!((item.name, item.rarity, item.icon), (None, None, None));
        assert_eq!(item.properties.len(), 1);
        assert_eq!(item.properties[0].values, ["ok"]);
    }

    mod hostile {
        use proptest::prelude::*;

        use super::*;
        use crate::outbound::trade::fuzzing::assert_item_within_allowlist;

        const CANARY: &str = "CANARY-9f3b";

        fn anything() -> impl Strategy<Value = serde_json::Value> {
            let leaf = prop_oneof![
                Just(json!(null)),
                any::<bool>().prop_map(|b| json!(b)),
                any::<i64>().prop_map(|n| json!(n)),
                ".{0,40}".prop_map(|s| json!(s)),
            ];
            leaf.prop_recursive(3, 24, 4, |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::from),
                    prop::collection::hash_map("[a-zA-Z]{1,8}", inner, 0..4).prop_map(|m| json!(m)),
                ]
            })
        }

        proptest! {
            #[test]
            fn nothing_outside_the_allowlist_passes_through(
                extra in prop::collection::hash_map("[a-zA-Z]{1,10}", anything(), 0..6),
                modifiers in prop::collection::vec(".{0,20}", 0..4),
                props in prop::collection::vec(anything(), 0..30),
                icon in ".{0,200}",
            ) {
                let mut item = serde_json::Map::new();
                for (k, v) in extra {
                    item.insert(k, v);
                }
                let secrets = json!(modifiers.iter().map(|m| format!("{CANARY}{m}")).collect::<Vec<_>>());
                for key in ["explicitMods", "implicitMods", "note", "id", "extended", "seller", "account", "league", "descrText", "flavourText"] {
                    item.insert(key.into(), secrets.clone());
                }
                item.insert("typeLine".into(), json!("Type"));
                item.insert("icon".into(), json!(icon));
                item.insert("properties".into(), json!(props));
                let parsed = parse_item(&serde_json::Value::Object(item));
                if let Some(parsed) = parsed {
                    assert_item_within_allowlist(&parsed);
                    assert!(!format!("{parsed:?}").contains(CANARY));
                }
            }
        }
    }

    #[test]
    fn placeholders_keep_their_positions_and_line_breaks_become_spaces() {
        let item = fetched_item(&json!({"typeLine": "X", "properties": [
            {"name": "{0} to {1}", "values": [[null, 0], ["9", 0]]},
            {"name": "Level", "values": ["20\n(Max)"]}
        ]}))
        .unwrap();
        assert_eq!(item.properties[0].name, "{0} to 9");
        assert_eq!(item.properties[1].values, ["20 (Max)"]);
    }

    #[test]
    fn filling_is_bounded_whatever_the_text() {
        let started = std::time::Instant::now();
        let braces = "{".repeat(1_000_000);
        assert!(fill(&braces, &[]).len() <= MAX_TEXT + 1);
        let big = "x".repeat(500_000);
        let slots = [Some(big.as_str())];
        let repeated = "{0}".repeat(100_000);
        let filled = fill(&repeated, &slots);
        assert!(filled.len() <= 4 * MAX_TEXT, "{}", filled.len());
        let property = json!({"name": repeated, "values": [big.clone(), repeated.clone()]});
        let (name, values) = parse_property(&property).unwrap();
        assert!(name.len() <= 4 * MAX_TEXT && values.iter().all(|v| v.len() <= 4 * MAX_TEXT));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn a_foreign_icon_is_dropped() {
        let item = fetched_item(&json!({"typeLine": "X", "icon": "https://evil.example/a.png"}));
        assert_eq!(item.unwrap().icon, None);
    }

    #[test]
    fn a_search_result_keeps_the_ids_in_order() {
        let found: SearchResult =
            serde_json::from_str(r#"{"id":"q1","total":3,"result":["x","y","z"],"inexact":true}"#)
                .unwrap();
        assert_eq!((found.id.as_str(), found.total), ("q1", 3));
        assert_eq!(found.result, ["x", "y", "z"]);
        let empty: SearchResult = serde_json::from_str(r#"{"id":"q2"}"#).unwrap();
        assert_eq!((empty.total, empty.result.len()), (0, 0));
    }
}
