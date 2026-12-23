//! `GET /api/trade*/data/items`: `{result: [{id, label, entries: [{type, name?, text?,
//! flags?}]}]}`. The body is untrusted: sizes are capped and odd strings dropped,
//! so a hostile or broken answer can't fill memory or reach a client as a name.

use serde::Deserialize;

use poe_trade_tracker_application::port::trade_search::TradeError;
use poe_trade_tracker_domain::items::{ItemCategory, ItemEntry, ItemList};

/// The most categories kept (the site has a dozen or so).
pub(crate) const MAX_CATEGORIES: usize = 64;
/// The most entries kept in one category.
pub(crate) const MAX_ENTRIES: usize = 20_000;
/// The most entries kept in all.
pub(crate) const MAX_TOTAL_ENTRIES: usize = 60_000;
/// The longest id, label, type or name, in bytes.
pub(crate) const MAX_STRING: usize = 128;

#[derive(Deserialize)]
struct Raw {
    /// Each category is read on its own, so one odd one doesn't lose the rest.
    result: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawCategory {
    id: String,
    #[serde(default)]
    label: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "lenient")]
    entries: Vec<serde_json::Value>,
}

/// A list whose entries are kept as they come; anything but a list is empty.
fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<serde_json::Value>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(items) => items,
        _ => Vec::new(),
    })
}

#[derive(Deserialize)]
struct RawEntry {
    #[serde(rename = "type")]
    item_type: Option<String>,
    name: Option<String>,
}

/// A string worth passing on: not empty, short, no control characters.
fn sound(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_STRING && !s.chars().any(char::is_control)
}

fn category_id(s: &str) -> bool {
    sound(s)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The list in a response body. Entries with an odd type or name are dropped, and so are
/// categories without a sound id or without entries.
///
/// # Errors
///
/// [`TradeError::InvalidResponse`] when the body isn't the expected JSON or leaves nothing
/// (an empty list must not replace a good one).
pub(crate) fn parse_items(body: &[u8]) -> Result<ItemList, TradeError> {
    let raw: Raw =
        serde_json::from_slice(body).map_err(|e| TradeError::InvalidResponse(e.to_string()))?;
    let mut total = 0;
    let mut categories = Vec::new();
    let mut dropped = 0_usize;
    for category in raw.result.into_iter().take(MAX_CATEGORIES) {
        let Ok(category) = serde_json::from_value::<RawCategory>(category) else {
            dropped += 1;
            continue;
        };
        if !category_id(&category.id)
            || categories
                .iter()
                .any(|c: &ItemCategory| c.id == category.id)
        {
            continue;
        }
        let room = MAX_ENTRIES.min(MAX_TOTAL_ENTRIES - total);
        let seen = category.entries.len();
        // The site repeats a row where only a field we don't keep differs.
        let mut known = std::collections::HashSet::new();
        let entries: Vec<ItemEntry> = category
            .entries
            .into_iter()
            .filter_map(|e| serde_json::from_value(e).ok().and_then(entry))
            .filter(|e| known.insert((e.base_type.clone(), e.name.clone())))
            .take(room)
            .collect();
        dropped += seen.saturating_sub(entries.len());
        if entries.is_empty() {
            continue;
        }
        total += entries.len();
        let label = category
            .label
            .and_then(|l| l.as_str().filter(|l| sound(l)).map(String::from))
            .unwrap_or_else(|| category.id.clone());
        categories.push(ItemCategory {
            id: category.id,
            label,
            entries,
        });
    }
    if dropped > 0 {
        tracing::info!(dropped, "item names the parser dropped");
    }
    if categories.is_empty() {
        return Err(TradeError::InvalidResponse("no item names".into()));
    }
    Ok(ItemList { categories })
}

fn entry(raw: RawEntry) -> Option<ItemEntry> {
    let base_type = raw.item_type.filter(|t| sound(t))?;
    // A name that is present but odd drops the entry: it would be a wrong one.
    let name = match raw.name {
        None => None,
        Some(n) if n.is_empty() => None,
        Some(n) if sound(&n) => Some(n),
        Some(_) => return None,
    };
    Some(ItemEntry { base_type, name })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_SHAPE: &str = r#"{"result":[
      {"id":"gem","label":"Gems","entries":[
        {"type":"Arc","text":"Arc"},
        {"type":"Herald of Ice","text":"Herald of Ice","disc":"warfrost"}]},
      {"id":"accessory","label":"Accessories","entries":[
        {"name":"Headhunter","type":"Leather Belt","text":"Headhunter Leather Belt","flags":{"unique":true}},
        {"type":"Leather Belt","text":"Leather Belt"},
        {"type":"Amulet","name":"","text":"Amulet","flags":{"unique":false}}]},
      {"id":"empty","label":"Nothing","entries":[]}]}"#;

    #[test]
    fn reads_the_real_shape() {
        let list = parse_items(REAL_SHAPE.as_bytes()).unwrap();
        let ids: Vec<_> = list.categories.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["gem", "accessory"], "empty categories are dropped");
        assert_eq!(list.categories[0].label, "Gems");
        let arc = &list.categories[0].entries[0];
        assert_eq!((arc.base_type.as_str(), arc.name.as_deref()), ("Arc", None));
        let head = &list.categories[1].entries[0];
        assert_eq!(head.name.as_deref(), Some("Headhunter"));
        assert_eq!(
            list.categories[1].entries[2].name, None,
            "an empty name is no name"
        );
    }

    #[test]
    fn odd_entries_are_dropped() {
        let long = "x".repeat(MAX_STRING + 1);
        let body = format!(
            r#"{{"result":[{{"id":"gem","entries":[{{"type":""}},{{"type":"{long}"}},{{"type":"A\u0007"}},{{"name":"{long}","type":"B"}},{{"name":"N"}},{{"type":"Ok"}}]}},{{"id":"bad id!","entries":[{{"type":"X"}}]}}]}}"#
        );
        let list = parse_items(body.as_bytes()).unwrap();
        assert_eq!(list.categories.len(), 1);
        assert_eq!(list.categories[0].label, "gem", "a missing label is the id");
        assert_eq!(list.categories[0].entries.len(), 1);
        assert_eq!(list.categories[0].entries[0].base_type, "Ok");
    }

    #[test]
    fn sizes_are_capped() {
        let entries = r#"{"type":"A"},"#.repeat(MAX_ENTRIES + 5);
        let categories = (0..MAX_CATEGORIES + 5)
            .map(|i| format!(r#"{{"id":"c{i}","entries":[{entries}{{"type":"Z"}}]}},"#))
            .collect::<Vec<_>>()
            .concat();
        let body =
            format!(r#"{{"result":[{categories}{{"id":"last","entries":[{{"type":"Z"}}]}}]}}"#);
        let list = parse_items(body.as_bytes()).unwrap();
        assert!(list.categories.len() <= MAX_CATEGORIES);
        assert!(
            list.categories
                .iter()
                .all(|c| c.entries.len() <= MAX_ENTRIES)
        );
        assert!(
            list.categories
                .iter()
                .map(|c| c.entries.len())
                .sum::<usize>()
                <= MAX_TOTAL_ENTRIES
        );
    }

    #[test]
    fn a_mistyped_field_loses_only_its_entry() {
        let body = r#"{"result":[{"id":"a","entries":null},{"id":"b","label":5,"entries":[{"type":"X","name":5},{"type":7},{"type":"Y"}]}]}"#;
        let list = parse_items(body.as_bytes()).unwrap();
        assert_eq!(list.categories.len(), 1);
        assert_eq!(list.categories[0].entries.len(), 1);
        assert_eq!(list.categories[0].entries[0].base_type, "Y");
    }

    #[test]
    fn identical_rows_are_kept_once() {
        let body = r#"{"result":[{"id":"gem","entries":[
            {"type":"Herald of Ice"},{"type":"Herald of Ice","disc":"warfrost"},
            {"type":"Belt","name":"A"},{"type":"Belt","name":"B"},{"type":"Belt","name":"A"}]}]}"#;
        let list = parse_items(body.as_bytes()).unwrap();
        assert_eq!(list.categories[0].entries.len(), 3);
    }

    #[test]
    fn nothing_usable_is_an_error() {
        for body in [
            r#"{"result":[]}"#,
            r#"{"result":[{"id":"gem","entries":[]}]}"#,
            "[]",
            "x",
        ] {
            assert!(parse_items(body.as_bytes()).is_err(), "{body}");
        }
    }
}
