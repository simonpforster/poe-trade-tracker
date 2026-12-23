//! Writing the trade site's requests.

use serde_json::json;

use poe_trade_tracker_domain::realm::Realm;
use poe_trade_tracker_domain::search::Search;

/// The search request body: the canonical query (instant buyout only, no
/// sort), with the sort restored so the listings fetched are the cheapest
/// (ADR 0001, decision 5).
pub(super) fn search_body(search: &Search) -> serde_json::Value {
    json!({ "query": search.query(), "sort": { "price": "asc" } })
}

/// Where a realm's search goes.
pub(super) fn search_path(realm: Realm, league: &str) -> String {
    let league = encode_component(league);
    match realm {
        Realm::Poe1 => format!("/api/trade/search/{league}"),
        Realm::Poe2 => format!("/api/trade2/search/poe2/{league}"),
    }
}

/// Where a realm's league list is read.
pub(super) fn leagues_path(realm: Realm) -> &'static str {
    match realm {
        Realm::Poe1 => "/api/trade/data/leagues",
        Realm::Poe2 => "/api/trade2/data/leagues",
    }
}

/// Where a realm's item names are read.
pub(super) fn items_path(realm: Realm) -> &'static str {
    match realm {
        Realm::Poe1 => "/api/trade/data/items",
        Realm::Poe2 => "/api/trade2/data/items",
    }
}

/// Where a realm's listings are read.
pub(super) fn fetch_path(realm: Realm) -> &'static str {
    match realm {
        Realm::Poe1 => "/api/trade/fetch",
        Realm::Poe2 => "/api/trade2/fetch",
    }
}

/// Percent-encode everything but the unreserved characters of RFC 3986, for
/// one path segment or query value.
pub(super) fn encode_component(s: &str) -> String {
    use std::fmt::Write as _;
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use poe_trade_tracker_domain::league::League;

    use super::*;

    #[test]
    fn searches_are_instant_buyout_cheapest_first() {
        let query = json!({
            "status": { "option": "any" },
            "type": "Sapphire Ring",
            "filters": { "trade_filters": { "filters": { "price": { "max": 5 } } } },
            "sort": { "price": "desc" }
        });
        let search = Search::new(Realm::Poe2, League::new("Standard").unwrap(), query).unwrap();
        let body = search_body(&search);
        assert_eq!(body["query"]["status"]["option"], "securable");
        assert_eq!(body["query"]["type"], "Sapphire Ring");
        assert_eq!(
            body["query"]["filters"]["trade_filters"]["filters"]["price"]["max"], 5,
            "the saved filters are kept"
        );
        assert!(body["query"].get("sort").is_none());
        assert_eq!(body["sort"]["price"], "asc");
    }

    #[test]
    fn each_realm_has_its_own_endpoints() {
        assert_eq!(
            search_path(Realm::Poe2, "HC Rise of the Abyssal"),
            "/api/trade2/search/poe2/HC%20Rise%20of%20the%20Abyssal"
        );
        assert_eq!(
            search_path(Realm::Poe1, "Standard"),
            "/api/trade/search/Standard"
        );
        assert_eq!(fetch_path(Realm::Poe1), "/api/trade/fetch");
        assert_eq!(fetch_path(Realm::Poe2), "/api/trade2/fetch");
    }

    #[test]
    fn components_are_escaped() {
        assert_eq!(encode_component("a/b?c d%é"), "a%2Fb%3Fc%20d%25%C3%A9");
        assert_eq!(encode_component("Az09-._~"), "Az09-._~");
    }
}
