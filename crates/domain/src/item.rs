//! What the tracker keeps about the item of a listing: an allowlist, built only through
//! [`Item::new`], so whatever the trade site sends beyond these fields never gets this far.

/// Longest text kept, in bytes. Longer text is cut at a character boundary.
pub const MAX_TEXT: usize = 128;
/// Icon URLs are longer than other text: the site's gem and item icons run to 200 bytes or more.
pub const MAX_ICON: usize = 512;
pub const MAX_PROPERTIES: usize = 16;
pub const MAX_VALUES: usize = 8;

const ICON_PREFIX: &str = "https://web.poecdn.com/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Property {
    pub name: String,
    /// Display strings, as the site shows them.
    pub values: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: Option<String>,
    pub type_line: String,
    pub base_type: Option<String>,
    /// An open set (`normal`, `magic`, `rare`, `unique`, `gem`, `currency`, ...).
    pub rarity: Option<String>,
    /// An https URL on `web.poecdn.com`, else `None`.
    pub icon: Option<String>,
    pub properties: Vec<Property>,
}

/// `text` cut to `max` bytes on a character boundary.
#[must_use]
pub fn cut(text: &str, max: usize) -> &str {
    let end = (0..=max.min(text.len()))
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    &text[..end]
}

/// Invisible format characters: zero-width, bidi marks and overrides, the byte order mark.
fn is_format(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// `text` without format characters, line breaks and tabs as spaces, trimmed and cut to `max`
/// bytes; `None` when nothing is left or the kept text holds another control character.
fn clean(text: &str, max: usize) -> Option<String> {
    // Reads a window past `max` so stripped characters don't shorten the result.
    let spaced: String = cut(text, max.saturating_mul(4))
        .chars()
        .filter(|&c| !is_format(c))
        .map(|c| {
            if matches!(c, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let kept = cut(spaced.trim(), max).trim_end();
    (!kept.is_empty() && !kept.chars().any(char::is_control)).then(|| kept.to_string())
}

fn icon(url: &str) -> Option<String> {
    let rest = url.strip_prefix(ICON_PREFIX)?;
    let plain = |c: char| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | '\\');
    (url.len() <= MAX_ICON && !rest.is_empty() && url.chars().all(plain)).then(|| url.to_string())
}

impl Item {
    /// The item with every rule applied, or `None` without a type line. Bad optional fields
    /// become `None` and bad properties are dropped: they never cost the item.
    #[must_use]
    pub fn new(
        name: Option<&str>,
        type_line: &str,
        base_type: Option<&str>,
        rarity: Option<&str>,
        icon_url: Option<&str>,
        properties: impl IntoIterator<Item = (String, Vec<String>)>,
    ) -> Option<Self> {
        let optional = |text: Option<&str>| text.and_then(|t| clean(t, MAX_TEXT));
        Some(Self {
            name: optional(name),
            type_line: clean(type_line, MAX_TEXT)?,
            base_type: optional(base_type),
            rarity: optional(rarity),
            icon: icon_url.and_then(icon),
            properties: properties
                .into_iter()
                .filter_map(|(name, values)| {
                    Some(Property {
                        name: clean(&name, MAX_TEXT)?,
                        values: values
                            .iter()
                            .filter_map(|v| clean(v, MAX_TEXT))
                            .take(MAX_VALUES)
                            .collect(),
                    })
                })
                .take(MAX_PROPERTIES)
                .collect(),
        })
    }

    /// The same item without its properties.
    #[must_use]
    pub fn without_properties(mut self) -> Self {
        self.properties.clear();
        self
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn item(icon: Option<&str>) -> Option<Item> {
        Item::new(None, "Vaal Grim Feast", None, None, icon, [])
    }

    #[test]
    fn an_icon_is_kept_only_on_the_cdn_over_https() {
        let ok = "https://web.poecdn.com/gen/image/abc/def.png";
        assert_eq!(item(Some(ok)).unwrap().icon.as_deref(), Some(ok));
        for bad in [
            "http://web.poecdn.com/a.png",
            "https://evil.example/web.poecdn.com/a.png",
            "https://web.poecdn.com.evil.example/a.png",
            "https://web.poecdn.com@evil.example/a.png",
            "https://web.poecdn.com/",
            "https://web.poecdn.com/a b.png",
            "https://web.poecdn.com/a\"onload=1",
            "https://web.poecdn.com/a\\b",
            "javascript:alert(1)",
            "",
        ] {
            assert_eq!(item(Some(bad)).unwrap().icon, None, "{bad}");
        }
        let long = format!("{ICON_PREFIX}{}", "a".repeat(MAX_ICON));
        assert_eq!(item(Some(&long)).unwrap().icon, None);
    }

    #[test]
    fn text_is_trimmed_cut_on_a_boundary_and_blank_means_none() {
        let long = "é".repeat(100);
        let made = Item::new(
            Some("  "),
            &long,
            Some("Base\u{7}"),
            Some(" gem "),
            None,
            [],
        )
        .unwrap();
        assert_eq!(made.name, None);
        assert_eq!(made.base_type, None, "a control character drops the field");
        assert_eq!(made.rarity.as_deref(), Some("gem"));
        assert_eq!(made.type_line.len(), MAX_TEXT);
        assert!(Item::new(None, "  ", None, None, None, []).is_none());
    }

    #[test]
    fn line_breaks_are_spaces_and_other_control_characters_drop_the_field() {
        let value = |text: &str| {
            let made = Item::new(
                None,
                "X",
                None,
                None,
                None,
                [("P".into(), vec![text.into()])],
            );
            made.unwrap().properties[0].values.first().cloned()
        };
        assert_eq!(value("a\nb\r\tc").as_deref(), Some("a b  c"));
        for spaced in ["a\u{2028}b", "a\u{2029}b"] {
            assert_eq!(value(spaced).as_deref(), Some("a b"));
        }
        for bad in ["a\u{b}b", "a\u{c}b", "a\u{85}b", "a\u{0}b", "a\u{7f}b"] {
            assert_eq!(value(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn format_characters_are_stripped_and_controls_only_count_in_the_kept_text() {
        let value = |text: &str| {
            let made = Item::new(
                None,
                "X",
                None,
                None,
                None,
                [("P".into(), vec![text.into()])],
            );
            made.unwrap().properties[0].values.first().cloned()
        };
        assert_eq!(
            value("a\u{202E}b\u{200B}c\u{FEFF}\u{2066}d").as_deref(),
            Some("abcd")
        );
        assert_eq!(value("\u{202E}\u{200D}"), None, "nothing left");
        let tail = format!("{}\u{7}", "a".repeat(MAX_TEXT));
        assert_eq!(value(&tail).as_deref(), Some("a".repeat(MAX_TEXT).as_str()));
        let early = format!("a\u{7}{}", "a".repeat(MAX_TEXT));
        assert_eq!(value(&early), None);
    }

    #[test]
    fn properties_are_capped() {
        let props = (0..40).map(|i| (format!("P{i}"), (0..20).map(|v| v.to_string()).collect()));
        let made = Item::new(None, "X", None, None, None, props).unwrap();
        assert_eq!(made.properties.len(), MAX_PROPERTIES);
        assert!(made.properties.iter().all(|p| p.values.len() == MAX_VALUES));
    }

    proptest! {
        #[test]
        fn whatever_goes_in_the_limits_hold(
            texts in prop::collection::vec(".{0,300}", 1..40),
            url in ".{0,700}",
        ) {
            let props = texts.chunks(3).map(|c| (c[0].clone(), c.to_vec()));
            if let Some(i) = Item::new(Some(&texts[0]), &texts[0], Some(&texts[0]), Some(&texts[0]), Some(&url), props) {
                let sound = |s: &str| !s.is_empty() && s.len() <= MAX_TEXT && !s.chars().any(char::is_control);
                assert!(sound(&i.type_line));
                assert!(i.name.iter().chain(&i.base_type).chain(&i.rarity).all(|s| sound(s)));
                assert!(i.icon.as_deref().is_none_or(|u| u.starts_with(ICON_PREFIX) && u.len() <= MAX_ICON));
                assert!(i.properties.len() <= MAX_PROPERTIES);
                for p in &i.properties {
                    assert!(sound(&p.name) && p.values.len() <= MAX_VALUES && p.values.iter().all(|v| sound(v)));
                }
            }
        }
    }
}
