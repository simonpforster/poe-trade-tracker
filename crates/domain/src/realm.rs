use crate::currency::CurrencyId;

/// A game. Part of every key (search, league, rate lookup).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Realm {
    Poe1,
    Poe2,
}

impl Realm {
    pub const ALL: [Self; 2] = [Self::Poe1, Self::Poe2];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poe1 => "poe1",
            Self::Poe2 => "poe2",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// The currency prices are converted into: exalted on `PoE2`, chaos on `PoE1`.
    #[must_use]
    pub fn base_currency(self) -> CurrencyId {
        match self {
            Self::Poe1 => CurrencyId::chaos(),
            Self::Poe2 => CurrencyId::exalted(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_it_prints() {
        for realm in Realm::ALL {
            assert_eq!(Realm::parse(realm.as_str()), Some(realm));
        }
        assert_eq!(Realm::parse("pc"), None);
    }

    #[test]
    fn base_currency_per_realm() {
        assert_eq!(Realm::Poe1.base_currency().as_str(), "chaos");
        assert_eq!(Realm::Poe2.base_currency().as_str(), "exalted");
    }
}
