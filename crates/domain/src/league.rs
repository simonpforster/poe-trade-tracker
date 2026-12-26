//! A league, spelled as the trade site spells it (matched case-sensitively, ADR 0001).

use std::fmt;

pub const MAX_LEAGUE_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct League(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("league name must be 1-64 characters, without control characters")]
pub struct InvalidLeague;

impl League {
    /// # Errors
    ///
    /// Returns [`InvalidLeague`] when the trimmed name is empty, over 64
    /// characters or has a control character. The hash separates its fields
    /// with NUL, so a league must never contain one.
    pub fn new(name: &str) -> Result<Self, InvalidLeague> {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > MAX_LEAGUE_LEN
            || name.contains(char::is_control)
        {
            return Err(InvalidLeague);
        }
        Ok(Self(name.to_string()))
    }

    /// Standard, Hardcore, Ruthless and their SSF variants never end (ADR 0001): every
    /// word of the name is one of those, and at least one is not just `ssf`.
    #[must_use]
    pub fn is_permanent(&self) -> bool {
        let name = self.0.to_lowercase();
        let mut words = name.split_whitespace().peekable();
        let mut core = false;
        let known = words.peek().is_some()
            && words.all(|w| match w {
                "standard" | "hardcore" | "hc" | "ruthless" => {
                    core = true;
                    true
                }
                "ssf" => true,
                _ => false,
            });
        known && core
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for League {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_leagues_are_only_made_of_permanent_words() {
        for name in [
            "Standard",
            "Hardcore",
            "SSF Standard",
            "Hardcore SSF",
            "Ruthless",
            "Hardcore Ruthless",
            "HC SSF Ruthless",
        ] {
            assert!(League::new(name).unwrap().is_permanent(), "{name}");
        }
        for name in [
            "Fate of the Vaal",
            "Hardcore Fate of the Vaal",
            "HC Conquerors of Wraeclast",
            "Conquerors of Wraeclast",
            "SSF",
        ] {
            assert!(!League::new(name).unwrap().is_permanent(), "{name}");
        }
    }

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(League::new("  Standard ").unwrap().as_str(), "Standard");
        assert_eq!(League::new(""), Err(InvalidLeague));
        assert_eq!(League::new(&"x".repeat(65)), Err(InvalidLeague));
        assert_eq!(League::new("a\0b"), Err(InvalidLeague));
        assert_eq!(League::new("a\nb"), Err(InvalidLeague));
    }

    #[test]
    fn a_league_displays_as_its_name() {
        assert_eq!(League::new("Standard").unwrap().to_string(), "Standard");
    }
}
