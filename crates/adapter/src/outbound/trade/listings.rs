//! The trade site's responses, as far as listings need them.

use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use poe_trade_tracker_application::port::trade_search::TradeListing;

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
                },
                TradeListing {
                    listing_id: "b2".into(),
                    amount: 1.5,
                    currency: "divine".into(),
                    indexed_at: Some(1_797_933_600),
                    seller: None,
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
