//! Links to searches on the official trade site (ADR 0001), for both realms:
//!
//! - `PoE2`: `https://www.pathofexile.com/trade2/search/poe2/{league}/{id}`
//! - `PoE1`: `https://www.pathofexile.com/trade/search/{league}/{id}`
//! - either realm, the old form with the query in the URL: `…/{league}?q={json}`
//!
//! A link only names a search. [`crate::search::Search`] decodes and
//! canonicalises it.

use crate::league::League;
use crate::realm::Realm;

/// Longest search id accepted. Ids encode the whole query, gzipped, so they
/// can be long.
const MAX_SEARCH_ID_LEN: usize = 16 * 1024;
/// Longest link accepted: a 64 KiB query, percent-encoded, in the `q` form.
const MAX_LINK_LEN: usize = 200_000;

/// Where a link keeps its query.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LinkQuery {
    /// The query, gzipped and base64url-encoded.
    Id(String),
    /// The query as JSON text, from the `q` parameter.
    Json(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TradeLink {
    realm: Realm,
    league: League,
    query: LinkQuery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a Path of Exile trade site search link")]
pub struct NotATradeSearch;

impl TradeLink {
    /// Parse a trade site search link, with an optional `/live` suffix or
    /// fragment. The league is percent-decoded. When a link has both an id
    /// and a `q` parameter, the id is used.
    ///
    /// # Errors
    ///
    /// Returns [`NotATradeSearch`] for any other URL.
    pub fn parse(url: &str) -> Result<Self, NotATradeSearch> {
        let url = url.trim();
        if url.len() > MAX_LINK_LEN {
            return Err(NotATradeSearch);
        }
        let (https, rest) = strip_prefix_ignore_case(url, "https://")
            .map(|r| (true, r))
            .or_else(|| strip_prefix_ignore_case(url, "http://").map(|r| (false, r)))
            .ok_or(NotATradeSearch)?;
        let authority_end = rest.find(['/', '?', '#']).ok_or(NotATradeSearch)?;
        let (authority, path_and_query) = rest.split_at(authority_end);
        let path_and_query = path_and_query.strip_prefix('/').ok_or(NotATradeSearch)?;
        // Anything before an `@` is userinfo, not the host.
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = match host_port.rsplit_once(':') {
            Some((host, port)) if port == if https { "443" } else { "80" } => host,
            Some(_) => return Err(NotATradeSearch),
            None => host_port,
        };
        let host = host.to_ascii_lowercase();
        if host != "pathofexile.com" && !host.ends_with(".pathofexile.com") {
            return Err(NotATradeSearch);
        }
        let without_fragment = path_and_query.split('#').next().unwrap_or_default();
        let (path, query_string) = without_fragment
            .split_once('?')
            .unwrap_or((without_fragment, ""));
        let mut segments = path.split('/');
        let realm = match (segments.next(), segments.next()) {
            (Some("trade2"), Some("search")) => {
                segments
                    .next()
                    .filter(|s| *s == "poe2")
                    .ok_or(NotATradeSearch)?;
                Realm::Poe2
            }
            (Some("trade"), Some("search")) => Realm::Poe1,
            _ => return Err(NotATradeSearch),
        };
        let league = segments
            .next()
            .and_then(|s| percent_decode(s, false))
            .and_then(|l| League::new(&l).ok())
            // As a path segment these would climb out of the search endpoint.
            .filter(|l| !matches!(l.as_str(), "." | ".."))
            .ok_or(NotATradeSearch)?;
        let tail: Vec<&str> = segments.collect();
        // `live` is a view of the search, never its id.
        let id = tail
            .first()
            .copied()
            .filter(|s| !s.is_empty() && *s != "live");
        let after = &tail[usize::from(id.is_some())..];
        if !matches!(after, [] | ["" | "live"] | ["live", ""]) {
            return Err(NotATradeSearch);
        }
        let query = if let Some(id) = id {
            let valid = id.len() <= MAX_SEARCH_ID_LEN
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !valid {
                return Err(NotATradeSearch);
            }
            LinkQuery::Id(id.to_string())
        } else {
            LinkQuery::Json(query_parameter(query_string, "q").ok_or(NotATradeSearch)?)
        };
        Ok(Self {
            realm,
            league,
            query,
        })
    }

    #[must_use]
    pub fn realm(&self) -> Realm {
        self.realm
    }

    #[must_use]
    pub fn league(&self) -> &League {
        &self.league
    }

    #[must_use]
    pub fn query(&self) -> &LinkQuery {
        &self.query
    }
}

/// The decoded value of query-string parameter `name`, if present.
fn query_parameter(query_string: &str, name: &str) -> Option<String> {
    query_string
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .and_then(|(_, value)| percent_decode(value, true))
        .filter(|v| !v.trim().is_empty())
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Decode `%XX` escapes (and `+` as a space in a query string); `None` for a
/// malformed escape or invalid UTF-8.
fn percent_decode(s: &str, plus_is_space: bool) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = s
                    .get(i + 1..i + 3)
                    .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(url: &str) -> Result<(Realm, String, LinkQuery), NotATradeSearch> {
        TradeLink::parse(url).map(|l| {
            (
                l.realm(),
                l.league().as_str().to_string(),
                l.query().clone(),
            )
        })
    }

    fn id(s: &str) -> LinkQuery {
        LinkQuery::Id(s.into())
    }

    #[test]
    fn reads_realm_league_and_search_id() {
        assert_eq!(
            parse("https://www.pathofexile.com/trade2/search/poe2/Standard/H4sIAAAA_b-9"),
            Ok((Realm::Poe2, "Standard".into(), id("H4sIAAAA_b-9")))
        );
        assert_eq!(
            parse(
                "https://www.pathofexile.com/trade/search/HC%20Rise%20of%20the%20Abyssal/H4sIAAAA_b-9"
            ),
            Ok((
                Realm::Poe1,
                "HC Rise of the Abyssal".into(),
                id("H4sIAAAA_b-9")
            )),
            "the league is percent-decoded"
        );
    }

    #[test]
    fn accepts_live_searches_fragments_and_other_hosts() {
        for url in [
            "https://www.pathofexile.com/trade2/search/poe2/Standard/abc/live",
            "https://www.pathofexile.com:443/trade2/search/poe2/Standard/abc",
            "http://www.pathofexile.com:80/trade2/search/poe2/Standard/abc",
            "https://someone:pw@www.pathofexile.com/trade2/search/poe2/Standard/abc",
            "https://www.pathofexile.com/trade2/search/poe2/Standard/abc/",
            "https://www.pathofexile.com/trade2/search/poe2/Standard/abc/live/",
            "https://www.pathofexile.com/trade2/search/poe2/Standard/abc#x",
            "HTTPS://WWW.PATHOFEXILE.COM/trade2/search/poe2/Standard/abc",
            "http://pathofexile.com/trade2/search/poe2/Standard/abc",
            "https://jp.pathofexile.com/trade2/search/poe2/Standard/abc",
            "  https://www.pathofexile.com/trade2/search/poe2/Standard/abc  ",
        ] {
            assert_eq!(
                parse(url),
                Ok((Realm::Poe2, "Standard".into(), id("abc"))),
                "{url}"
            );
        }
    }

    #[test]
    fn reads_the_query_in_the_url() {
        let json = r#"{"query":{"type":"Divine Orb"}}"#;
        let encoded = "%7B%22query%22%3A%7B%22type%22%3A%22Divine+Orb%22%7D%7D";
        for (path, realm) in [
            ("trade/search/Standard", Realm::Poe1),
            ("trade2/search/poe2/Standard", Realm::Poe2),
            ("trade/search/Standard/", Realm::Poe1),
        ] {
            let url = format!("https://www.pathofexile.com/{path}?q={encoded}");
            assert_eq!(
                parse(&url),
                Ok((realm, "Standard".into(), LinkQuery::Json(json.into()))),
                "{url}"
            );
        }
        assert_eq!(
            parse("https://www.pathofexile.com/trade/search/Standard?x=1&q=%7B%7D#frag"),
            Ok((Realm::Poe1, "Standard".into(), LinkQuery::Json("{}".into())))
        );
    }

    #[test]
    fn live_is_not_an_id() {
        let url = "https://www.pathofexile.com/trade/search/Standard/live?q=%7B%7D";
        assert_eq!(
            parse(url),
            Ok((Realm::Poe1, "Standard".into(), LinkQuery::Json("{}".into())))
        );
    }

    #[test]
    fn an_id_wins_over_a_query() {
        assert_eq!(
            parse("https://www.pathofexile.com/trade/search/Standard/abc?q=%7B%7D"),
            Ok((Realm::Poe1, "Standard".into(), id("abc")))
        );
    }

    #[test]
    fn rejects_links_that_are_not_trade_searches() {
        for url in [
            "",
            "pathofexile.com/trade2/search/poe2/Standard/abc",
            "https://poe.ninja/poe2/economy",
            "https://evilpathofexile.com/trade2/search/poe2/Standard/abc",
            "https://www.pathofexile.com.evil.test/trade2/search/poe2/Standard/abc",
            "https://www.pathofexile.com@evil.test/trade2/search/poe2/Standard/abc",
            "https://www.pathofexile.com:8443/trade2/search/poe2/Standard/abc",
            "http://www.pathofexile.com:443/trade2/search/poe2/Standard/abc",
            "https://www.pathofexile.com?x=/trade2/search/poe2/Standard/abc",
            "https://www.pathofexile.com/trade/search/Standard/live",
            "https://www.pathofexile.com/trade/search/Standard/live/live",
            "https://www.pathofexile.com/trade2/search/Standard/abc",
            "https://www.pathofexile.com/trade2/search/poe1/Standard/abc",
            "https://www.pathofexile.com/trade/exchange/Standard/abc",
            "https://www.pathofexile.com/trade2/exchange/poe2/Standard/abc",
            "https://www.pathofexile.com/trade2/search/poe2/Standard",
            "https://www.pathofexile.com/trade2/search/poe2/Standard/",
            "https://www.pathofexile.com/trade/search/Standard",
            "https://www.pathofexile.com/trade/search/Standard?q=",
            "https://www.pathofexile.com/trade/search/Standard?x=%7B%7D",
            "https://www.pathofexile.com/trade/search/Standard?q=%ZZ",
            "https://www.pathofexile.com/trade/search/Standard?q=%FF",
            "https://www.pathofexile.com/trade2/search/poe2//abc",
            "https://www.pathofexile.com/trade2/search/poe2/Standard/a%20b",
            "https://www.pathofexile.com/trade2/search/poe2/Bad%ZZ/abc",
            "https://www.pathofexile.com/trade2/search/poe2/Standard/abc/extra",
            "https://www.pathofexile.com/trade2/search/poe2/x%+1/abc",
            "https://www.pathofexile.com/trade2/search/poe2/./abc",
            "https://www.pathofexile.com/trade2/search/poe2/../abc",
            "https://www.pathofexile.com/trade2/search/poe2/%2E%2e/abc",
            "https://www.pathofexile.com/trade2/search/poe2/%20../abc",
            "https://www.pathofexile.com/trade/search/a%00b/abc",
        ] {
            assert_eq!(parse(url), Err(NotATradeSearch), "{url}");
        }
    }

    #[test]
    fn a_link_is_bounded_at_exactly_the_limit() {
        let prefix = "https://www.pathofexile.com/trade/search/Standard/abc#";
        let link = |len: usize| format!("{prefix}{}", "a".repeat(len - prefix.len()));
        assert!(TradeLink::parse(&link(MAX_LINK_LEN)).is_ok());
        assert_eq!(
            TradeLink::parse(&link(MAX_LINK_LEN + 1)),
            Err(NotATradeSearch)
        );
    }

    #[test]
    fn a_plus_is_a_space_only_where_asked() {
        assert_eq!(percent_decode("a+b%20c", true), Some("a b c".into()));
        assert_eq!(percent_decode("a+b%20c", false), Some("a+b c".into()));
    }
}
