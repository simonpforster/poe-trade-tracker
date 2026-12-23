use poe_trade_tracker_domain::Realm;

/// Percent-encode everything but RFC 3986's unreserved characters.
pub fn encode(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}

/// The browse page of a league.
pub fn league_href(realm: Realm, league: &str) -> String {
    format!("/leagues/{}/{}", realm.as_str(), encode(league))
}

/// The search on the trade site, with its query in the link. `None` when that
/// would be an unreasonably long URL.
pub fn trade_url(realm: Realm, league: &str, canonical_query: &str) -> Option<String> {
    const MAX_URL: usize = 8_000;
    let base = match realm {
        Realm::Poe1 => "https://www.pathofexile.com/trade/search",
        Realm::Poe2 => "https://www.pathofexile.com/trade2/search/poe2",
    };
    let body = format!(r#"{{"query":{canonical_query}}}"#);
    let url = format!("{base}/{}?q={}", encode(league), encode(&body));
    (url.len() <= MAX_URL).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_reserved_and_non_ascii() {
        assert_eq!(encode("Fate of the Vaal"), "Fate%20of%20the%20Vaal");
        assert_eq!(encode("é/?"), "%C3%A9%2F%3F");
    }

    #[test]
    fn the_link_round_trips_through_the_parser() {
        let url = trade_url(Realm::Poe2, "Fate of the Vaal", r#"{"term":"a&b"}"#).unwrap();
        let search = poe_trade_tracker_domain::search::Search::from_link(&url).unwrap();
        assert_eq!(search.realm(), Realm::Poe2);
        assert_eq!(search.league().as_str(), "Fate of the Vaal");
        assert!(search.canonical().contains("a&b"));
    }

    #[test]
    fn a_huge_query_gets_no_link() {
        let query = format!(r#"{{"term":"{}"}}"#, "x".repeat(9_000));
        assert_eq!(trade_url(Realm::Poe1, "Standard", &query), None);
    }
}
