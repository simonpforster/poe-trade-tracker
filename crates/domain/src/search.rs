//! A search's identity (ADR 0001, decision 5): the query it runs, made
//! canonical, and a hash of it.
//!
//! Two links, or a link and a pasted query, that mean the same search give the
//! same [`Search`], however the query was spelled or ordered.

use std::io::Read;

use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::league::League;
use crate::realm::Realm;
use crate::trade::{LinkQuery, TradeLink};

/// The version of the rules in this module, hashed with the query. If the
/// rules change, bump it: old hashes stay valid and new searches use the new
/// rules.
pub const CANON_VERSION: u32 = 1;

/// The longest label; the query it comes from can be 64 KiB.
const MAX_LABEL_CHARS: usize = 80;

/// A decoded query, or a pasted one, larger than this is refused rather than
/// inflated.
pub const MAX_QUERY_BYTES: u64 = 64 * 1024;

/// JCS can only write integers exactly up to 2^53.
const MAX_EXACT: u64 = 1 << 53;
const MAX_EXACT_F64: f64 = 9_007_199_254_740_992.0;
/// Nested deeper than this is no real query (and `serde_json` stops at 128).
const MAX_DEPTH: usize = 128;
/// The hash's public prefix, in bytes.
pub const PUBLIC_ID_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    #[error("not a Path of Exile trade site search link")]
    NotATradeLink,
    #[error(
        "the search id can't be read; old short ids can't be looked up, paste the query JSON instead"
    )]
    UndecodableId,
    #[error("the query is not valid: {0}")]
    InvalidQuery(String),
    #[error("the query is larger than 64 KiB")]
    TooLarge,
    #[error("the query filters on a seller account, which a public search can't")]
    AccountFilter,
    #[error("the query has a number outside ±2^53")]
    NumberOutOfRange,
    #[error("a pasted query needs a realm and a league")]
    MissingRealmOrLeague,
}

impl SearchError {
    /// A stable name for the API's problem types.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NotATradeLink => "not-a-trade-link",
            Self::UndecodableId => "undecodable-id",
            Self::InvalidQuery(_) => "invalid-query",
            Self::TooLarge => "query-too-large",
            Self::AccountFilter => "account-filter",
            Self::NumberOutOfRange => "number-out-of-range",
            Self::MissingRealmOrLeague => "missing-realm-or-league",
        }
    }
}

/// A search on the trade site, by what it asks for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Search {
    realm: Realm,
    league: League,
    canonical: String,
    hash: [u8; 32],
}

impl Search {
    /// Canonicalise `query`: the query object itself, or the request body
    /// that wraps it as `{"query": …, "sort": …}`.
    ///
    /// # Errors
    ///
    /// Returns why the query can't be a public search.
    pub fn new(realm: Realm, league: League, query: Value) -> Result<Self, SearchError> {
        let query = canonical_query(query)?;
        let canonical = serde_json_canonicalizer::to_string(&query)
            .map_err(|_| SearchError::InvalidQuery("it has no canonical form".into()))?;
        if canonical.len() as u64 > MAX_QUERY_BYTES {
            return Err(SearchError::TooLarge);
        }
        let mut hasher = Sha256::new();
        for part in [realm.as_str(), league.as_str(), &CANON_VERSION.to_string()] {
            hasher.update(part.as_bytes());
            hasher.update([0]);
        }
        hasher.update(canonical.as_bytes());
        Ok(Self {
            realm,
            league,
            canonical,
            hash: hasher.finalize().into(),
        })
    }

    /// From a trade site link.
    ///
    /// # Errors
    ///
    /// Returns why the link can't be a public search.
    pub fn from_link(url: &str) -> Result<Self, SearchError> {
        let link = TradeLink::parse(url).map_err(|_| SearchError::NotATradeLink)?;
        let query = match link.query() {
            LinkQuery::Id(id) => decode_search_id(id)?,
            LinkQuery::Json(json) => parse_json(json)?,
        };
        Self::new(link.realm(), link.league().clone(), query)
    }

    /// From what a person pasted: a link, or the query as JSON text. JSON
    /// needs the `realm_and_league` to put it in; a link names its own, and
    /// they are ignored.
    ///
    /// # Errors
    ///
    /// Returns why the input can't be a public search.
    pub fn from_input(
        input: &str,
        realm_and_league: Option<(Realm, League)>,
    ) -> Result<Self, SearchError> {
        let input = input.trim();
        if !input.starts_with('{') {
            return Self::from_link(input);
        }
        let (realm, league) = realm_and_league.ok_or(SearchError::MissingRealmOrLeague)?;
        Self::new(realm, league, parse_json(input)?)
    }

    #[must_use]
    pub fn realm(&self) -> Realm {
        self.realm
    }

    #[must_use]
    pub fn league(&self) -> &League {
        &self.league
    }

    /// The query as stored and shown: canonical JSON, with `securable` status
    /// and no `sort`.
    #[must_use]
    pub fn canonical(&self) -> &str {
        &self.canonical
    }

    /// The canonical query as a JSON value, for sending.
    ///
    /// # Panics
    ///
    /// Never: the canonical query was written as JSON.
    #[must_use]
    pub fn query(&self) -> Value {
        serde_json::from_str(&self.canonical).expect("the canonical query is JSON")
    }

    #[must_use]
    pub fn canon_version(&self) -> u32 {
        CANON_VERSION
    }

    /// The whole hash, stored but not exposed.
    #[must_use]
    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }

    /// A public name for the search, derived from its query (never typed by
    /// a caller): the item's name and base type, or the search text.
    #[must_use]
    pub fn label(&self) -> String {
        let query = self.query();
        let named: Vec<&str> = ["name", "type", "term"]
            .iter()
            .filter_map(|key| query.get(key)?.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if named.is_empty() {
            return format!("Search {}", &self.public_id_hex()[..8]);
        }
        named.join(" ").chars().take(MAX_LABEL_CHARS).collect()
    }

    /// The first 16 bytes of the hash, which name the search publicly.
    #[must_use]
    pub fn public_id(&self) -> [u8; PUBLIC_ID_BYTES] {
        std::array::from_fn(|i| self.hash[i])
    }

    /// [`Self::public_id`] in lowercase hex.
    #[must_use]
    pub fn public_id_hex(&self) -> String {
        use std::fmt::Write as _;
        self.public_id().iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }
}

fn parse_json(text: &str) -> Result<Value, SearchError> {
    if text.len() as u64 > MAX_QUERY_BYTES {
        return Err(SearchError::TooLarge);
    }
    // Not the parser's text: it can quote the input.
    serde_json::from_str(text).map_err(|e| {
        SearchError::InvalidQuery(format!(
            "not valid JSON (line {}, column {})",
            e.line(),
            e.column()
        ))
    })
}

/// The query a search id holds: the query JSON, gzipped and base64url-encoded
/// (`H4sI…`).
fn decode_search_id(id: &str) -> Result<Value, SearchError> {
    let gzipped = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(id.trim_end_matches('='))
        .map_err(|_| SearchError::UndecodableId)?;
    let mut json = Vec::new();
    flate2::read::GzDecoder::new(gzipped.as_slice())
        .take(MAX_QUERY_BYTES + 1)
        .read_to_end(&mut json)
        .map_err(|_| SearchError::UndecodableId)?;
    if json.len() as u64 > MAX_QUERY_BYTES {
        return Err(SearchError::TooLarge);
    }
    serde_json::from_slice(&json).map_err(|_| SearchError::UndecodableId)
}

/// The rules of ADR 0001, decision 5, applied to a query object.
fn canonical_query(value: Value) -> Result<Value, SearchError> {
    let Value::Object(mut object) = value else {
        return Err(SearchError::InvalidQuery("not a JSON object".into()));
    };
    // The request body wraps the query with a sort; ids hold the query alone.
    // A canonical query always has a status, so one that was unwrapped once
    // is never mistaken for a body again.
    if matches!(object.get("query"), Some(Value::Object(_))) {
        if object.keys().any(|k| k != "query" && k != "sort") {
            return Err(SearchError::InvalidQuery(
                "only `query` and `sort` are allowed beside `query` in a search request".into(),
            ));
        }
        let Some(Value::Object(inner)) = object.remove("query") else {
            unreachable!("checked above");
        };
        object = inner;
    }
    object.remove("sort");
    object.insert("status".into(), json!({ "option": "securable" }));
    let query = normalise(Value::Object(object), 0)?;
    if query.get("filters").is_some_and(names_an_account) {
        return Err(SearchError::AccountFilter);
    }
    Ok(query)
}

/// Every string and key in Unicode NFC (RFC 8785 doesn't), and every number
/// one JCS can write exactly.
fn normalise(value: Value, depth: usize) -> Result<Value, SearchError> {
    if depth > MAX_DEPTH {
        return Err(SearchError::InvalidQuery("nested too deeply".into()));
    }
    Ok(match value {
        Value::String(s) => Value::String(s.nfc().collect()),
        Value::Number(n) => {
            let exact = n.as_u64().map_or_else(
                || {
                    n.as_i64().map_or_else(
                        || n.as_f64().is_some_and(|f| f.abs() <= MAX_EXACT_F64),
                        |i| i.unsigned_abs() <= MAX_EXACT,
                    )
                },
                |u| u <= MAX_EXACT,
            );
            if !exact {
                return Err(SearchError::NumberOutOfRange);
            }
            Value::Number(n)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| normalise(v, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(object) => {
            let mut out = Map::new();
            for (key, v) in object {
                let key: String = key.nfc().collect();
                if out.insert(key, normalise(v, depth + 1)?).is_some() {
                    return Err(SearchError::InvalidQuery(
                        "two keys are the same once normalised".into(),
                    ));
                }
            }
            Value::Object(out)
        }
        other => other,
    })
}

/// Whether the filters hold an `account` filter anywhere. The site's own is
/// `trade_filters.filters.account` (its exact path is unverified, ADR 0001),
/// so any key of that name is refused.
fn names_an_account(filters: &Value) -> bool {
    match filters {
        Value::Object(object) => object
            .iter()
            .any(|(key, v)| key.eq_ignore_ascii_case("account") || names_an_account(v)),
        Value::Array(items) => items.iter().any(names_an_account),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id the site gave in December 2026 for
    /// `{"query":{"status":{"option":"online"},"type":"Divine Orb"}}`.
    const DIVINE_ORB_SEARCH: &str = "H4sIAAAAAAAAA6tWKi5JLCktVrKqVsovKMnMz1OyUsrPy8nMS1Wq1VEqqSxIBQq4ZJYBBRT8i5KUagEn-4_fMgAAAA";
    const CANONICAL: &str = r#"{"status":{"option":"securable"},"type":"Divine Orb"}"#;

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }

    fn league() -> League {
        League::new("Standard").unwrap()
    }

    fn search(realm: Realm, query: &Value) -> Result<Search, SearchError> {
        Search::new(realm, league(), query.clone())
    }

    fn canonical_of(query: &Value) -> String {
        search(Realm::Poe2, query).unwrap().canonical().to_string()
    }

    #[test]
    fn the_label_comes_from_the_query_and_is_bounded() {
        let named = search(
            Realm::Poe2,
            &json!({"query": {"name": "Headhunter", "type": "Leather Belt"}}),
        )
        .unwrap();
        assert_eq!(named.label(), "Headhunter Leather Belt");
        let bare = search(Realm::Poe2, &json!({"query": {"stats": []}})).unwrap();
        assert_eq!(
            bare.label(),
            format!("Search {}", &bare.public_id_hex()[..8])
        );
        let long = search(Realm::Poe2, &json!({"query": {"term": "x".repeat(500)}})).unwrap();
        assert_eq!(long.label().chars().count(), 80);
    }

    #[test]
    fn a_stored_search_rebuilds_to_the_same_identity() {
        let one = search(
            Realm::Poe1,
            &json!({"query": {"type": "Divine Orb", "stats": [{"type": "and", "filters": []}]}}),
        )
        .unwrap();
        let again = Search::new(
            one.realm(),
            one.league().clone(),
            serde_json::from_str(one.canonical()).unwrap(),
        )
        .unwrap();
        assert_eq!(again.hash(), one.hash());
        assert_eq!(again.canonical(), one.canonical());
    }

    #[test]
    fn a_link_gives_the_canonical_query() {
        let url =
            format!("https://www.pathofexile.com/trade2/search/poe2/Standard/{DIVINE_ORB_SEARCH}");
        let found = Search::from_link(&url).unwrap();
        assert_eq!(found.canonical(), CANONICAL);
        assert_eq!(found.realm(), Realm::Poe2);
        assert_eq!(found.league().as_str(), "Standard");
    }

    #[test]
    fn the_hash_is_sha256_of_nul_separated_fields() {
        // printf 'poe2\0Standard\0001\0%s' '{"status":…}' | sha256sum
        let found = search(
            Realm::Poe2,
            &json!({"status": {"option": "online"}, "type": "Divine Orb"}),
        )
        .unwrap();
        assert_eq!(
            hex(found.hash()),
            "1e78fd4b61b6b51320a9c4d1aa774b540b5da07e49f5cd32fad4a47a97fd9cd3"
        );
        assert_eq!(found.public_id_hex(), "1e78fd4b61b6b51320a9c4d1aa774b54");
    }

    #[test]
    fn different_links_for_one_search_collapse() {
        let wrapped = json!({
            "query": {"type": "Divine Orb", "status": {"option": "online"}},
            "sort": {"price": "asc"}
        });
        let plain = json!({"status": {"option": "any"}, "type": "Divine Orb", "sort": {"x": 1}});
        let id_link = Search::from_link(&format!(
            "https://www.pathofexile.com/trade2/search/poe2/Standard/{DIVINE_ORB_SEARCH}/live"
        ))
        .unwrap();
        let q_link = Search::from_link(
            "https://www.pathofexile.com/trade2/search/poe2/Standard?q=%7B%22type%22%3A%22Divine%20Orb%22%7D",
        )
        .unwrap();
        for other in [
            search(Realm::Poe2, &wrapped).unwrap(),
            search(Realm::Poe2, &plain).unwrap(),
            q_link,
        ] {
            assert_eq!(other, id_link);
            assert_eq!(other.public_id(), id_link.public_id());
        }
    }

    #[test]
    fn a_pasted_query_stands_in_for_a_link() {
        let text = r#" {"query": {"type": "Divine Orb"}, "sort": {"price": "asc"}} "#;
        let found = Search::from_input(text, Some((Realm::Poe2, league()))).unwrap();
        assert_eq!(found.canonical(), CANONICAL);
        assert_eq!(
            Search::from_input(text, None),
            Err(SearchError::MissingRealmOrLeague)
        );
        let url = "https://www.pathofexile.com/trade/search/Standard?q=%7B%7D";
        let linked = Search::from_input(url, Some((Realm::Poe2, League::new("Other").unwrap())));
        assert_eq!(
            linked.unwrap().realm(),
            Realm::Poe1,
            "a link names its own realm"
        );
    }

    #[test]
    fn realm_and_league_are_part_of_the_identity() {
        let q = json!({"type": "Divine Orb"});
        let base = search(Realm::Poe2, &q).unwrap();
        assert_ne!(base.hash(), search(Realm::Poe1, &q).unwrap().hash());
        let other = Search::new(Realm::Poe2, League::new("Hardcore").unwrap(), q).unwrap();
        assert_ne!(base.hash(), other.hash());
        assert_eq!(base.canonical(), other.canonical());
    }

    #[test]
    fn status_is_forced_and_sort_dropped() {
        for status in [
            json!({"option": "online"}),
            json!("x"),
            json!(null),
            json!(3),
        ] {
            let q = json!({"status": status, "type": "A", "sort": {"price": "desc"}});
            assert_eq!(
                canonical_of(&q),
                r#"{"status":{"option":"securable"},"type":"A"}"#
            );
        }
        assert_eq!(
            canonical_of(&json!({"type": "A"})),
            r#"{"status":{"option":"securable"},"type":"A"}"#
        );
    }

    #[test]
    fn keys_are_sorted_and_arrays_keep_their_order() {
        let a = canonical_of(&json!({"stats": [{"b": 1, "a": 2}, {"z": 0}], "type": "A"}));
        assert_eq!(
            a,
            r#"{"stats":[{"a":2,"b":1},{"z":0}],"status":{"option":"securable"},"type":"A"}"#
        );
        let swapped = canonical_of(&json!({"stats": [{"z": 0}, {"b": 1, "a": 2}], "type": "A"}));
        assert_ne!(a, swapped);
    }

    #[test]
    fn text_is_normalised_to_nfc() {
        let composed = canonical_of(&json!({"name": "Café", "Café": "x"}));
        let decomposed = canonical_of(&json!({"name": "Cafe\u{301}", "Cafe\u{301}": "x"}));
        assert_eq!(composed, decomposed);
        let clash = json!({"\u{e9}": 1, "e\u{301}": 2});
        assert!(matches!(
            search(Realm::Poe2, &clash),
            Err(SearchError::InvalidQuery(_))
        ));
    }

    #[test]
    fn numbers_are_in_their_shortest_form_and_bounded() {
        let text = r#"{"filters": {"a": {"min": 1.50, "max": 1e2, "n": -0.0}}}"#;
        let found = Search::from_input(text, Some((Realm::Poe2, league()))).unwrap();
        assert!(
            found.canonical().contains(r#""max":100"#),
            "{}",
            found.canonical()
        );
        assert!(
            found.canonical().contains(r#""min":1.5"#),
            "{}",
            found.canonical()
        );
        let limit: i64 = 1 << 53;
        for ok in [limit, -limit, 0] {
            assert!(search(Realm::Poe2, &json!({"n": ok})).is_ok(), "{ok}");
        }
        for text in [
            "9007199254740993",
            "-9007199254740993",
            "18446744073709551615",
            "1e300",
            "-1e300",
        ] {
            let query = format!(r#"{{"filters": {{"n": {text}}}}}"#);
            assert_eq!(
                Search::from_input(&query, Some((Realm::Poe2, league()))),
                Err(SearchError::NumberOutOfRange),
                "{text}"
            );
        }
    }

    #[test]
    fn account_filters_are_rejected_not_stripped() {
        for q in [
            json!({"filters": {"trade_filters": {"filters": {"account": {"input": "Someone"}}}}}),
            json!({"filters": {"trade_filters": {"filters": {"Account": {"input": ""}}}}}),
            json!({"filters": [{"nested": {"account": 1}}]}),
        ] {
            assert_eq!(
                search(Realm::Poe1, &q),
                Err(SearchError::AccountFilter),
                "{q}"
            );
        }
        let price = json!({"filters": {"trade_filters": {"filters": {"price": {"max": 5}}}}});
        assert!(search(Realm::Poe1, &price).is_ok());
        assert!(
            search(Realm::Poe1, &json!({"term": "account"})).is_ok(),
            "only filters name an account"
        );
    }

    #[test]
    fn unreadable_input_says_why() {
        let link = |id: &str| format!("https://www.pathofexile.com/trade/search/Standard/{id}");
        for short in ["Ab3LSL5Fq", "H4sI", "AAAA"] {
            let err = Search::from_link(&link(short)).unwrap_err();
            assert_eq!(err, SearchError::UndecodableId, "{short}");
        }
        assert_eq!(
            Search::from_link("https://example.com"),
            Err(SearchError::NotATradeLink)
        );
        let not_object = |text: &str| Search::from_input(text, Some((Realm::Poe2, league())));
        assert!(matches!(not_object("{"), Err(SearchError::InvalidQuery(_))));
        let extra = r#"{"query": {"type": "A"}, "league": "x"}"#;
        assert!(matches!(
            not_object(extra),
            Err(SearchError::InvalidQuery(_))
        ));
        assert!(
            not_object(r#"{"query": 3}"#).is_ok(),
            "a `query` that isn't an object is just a key"
        );
        let huge = format!(r#"{{"term": "{}"}}"#, "a".repeat(70_000));
        assert_eq!(not_object(&huge), Err(SearchError::TooLarge));
    }

    #[test]
    fn error_kinds_are_stable_names() {
        assert_eq!(SearchError::AccountFilter.kind(), "account-filter");
        assert_eq!(SearchError::UndecodableId.kind(), "undecodable-id");
    }

    /// Pinned bytes: if these change, every stored hash is wrong, and
    /// `CANON_VERSION` must be bumped instead. The hashes are SHA-256 of
    /// `poe2 NUL Standard NUL 1 NUL canonical`, computed outside this code.
    #[test]
    fn canonical_strings_and_hashes_are_pinned() {
        let cases: [(&str, String, &str); 4] = [
            (
                r#"{"name":"Cafe\u0301"}"#,
                "{\"name\":\"Caf\u{e9}\",\"status\":{\"option\":\"securable\"}}".into(),
                "e4ae7f7c98badc59cf66d4c1d56e33409aed9166bd8c86d2a4529f47ed816107",
            ),
            (
                // U+10000 is D800 DC00 in UTF-16, which sorts before U+E000;
                // in UTF-8 it would sort after.
                r#"{"\ue000":2,"\ud800\udc00":1}"#,
                "{\"status\":{\"option\":\"securable\"},\"\u{10000}\":1,\"\u{e000}\":2}".into(),
                "d9e07a0292ac1c459e6e58a1883744b5606436ea7b281bef0df239e403276759",
            ),
            (
                r#"{"term":"a\"b\\c\n\u0001\u007f\u00e9/\t"}"#,
                "{\"status\":{\"option\":\"securable\"},\"term\":\"a\\\"b\\\\c\\n\\u0001\u{7f}\u{e9}/\\t\"}".into(),
                "2bcf2aa5bdbeffe8775b54eb25de796cdd1575ca07046f25f784c170aeda5ad2",
            ),
            (
                r#"{"filters":{"n":[1e-7,0.1,-0.0,1E2,0.000001,4.5e-5,1.50,9007199254740992]}}"#,
                "{\"filters\":{\"n\":[1e-7,0.1,0,100,0.000001,0.000045,1.5,9007199254740992]},\"status\":{\"option\":\"securable\"}}".into(),
                "b504b0489d8e196057146a6c78f2b89d6e1b562842931469022da625ac11f247",
            ),
        ];
        for (input, canonical, hash) in cases {
            let found = Search::from_input(input, Some((Realm::Poe2, league()))).unwrap();
            assert_eq!(found.canonical(), canonical, "{input}");
            assert_eq!(hex(found.hash()), hash, "{input}");
        }
    }

    #[test]
    fn the_canonical_version_and_size_limit_are_pinned() {
        assert_eq!(
            search(Realm::Poe2, &json!({"type": "A"}))
                .unwrap()
                .canon_version(),
            CANON_VERSION
        );
        assert_eq!(MAX_QUERY_BYTES, 65_536);
    }

    fn padded_query(total_len: usize) -> String {
        let overhead = r#"{"term": ""}"#.len();
        format!(r#"{{"term": "{}"}}"#, "a".repeat(total_len - overhead))
    }

    #[test]
    fn a_pasted_query_is_bounded_at_exactly_the_limit() {
        let input = |len| parse_json(&padded_query(len));
        let limit = usize::try_from(MAX_QUERY_BYTES).unwrap();
        assert!(input(limit).is_ok());
        assert_eq!(input(limit + 1), Err(SearchError::TooLarge));
    }

    #[test]
    fn a_search_id_is_bounded_at_exactly_the_limit() {
        use base64::Engine as _;
        use std::io::Write as _;
        let id = |len| {
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gz.write_all(padded_query(len).as_bytes()).unwrap();
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(gz.finish().unwrap())
        };
        let limit = usize::try_from(MAX_QUERY_BYTES).unwrap();
        assert!(decode_search_id(&id(limit)).is_ok());
        assert_eq!(decode_search_id(&id(limit + 1)), Err(SearchError::TooLarge));
    }

    #[test]
    fn nesting_is_bounded_at_exactly_the_depth_limit() {
        let nested = |levels: usize| {
            let mut inner = json!([]);
            for _ in 1..levels {
                inner = Value::Array(vec![inner]);
            }
            json!({"filters": inner})
        };
        assert!(search(Realm::Poe2, &nested(MAX_DEPTH)).is_ok());
        assert!(matches!(
            search(Realm::Poe2, &nested(MAX_DEPTH + 1)),
            Err(SearchError::InvalidQuery(_))
        ));
    }
}
