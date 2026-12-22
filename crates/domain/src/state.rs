//! Where a search is in its life (ADR 0002, ADR 0003).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchState {
    /// Registered, no snapshot yet.
    Pending,
    Active,
    /// No view for 14 days: history kept, no refresh.
    Dormant,
    /// The site rejects the query; never refreshed again.
    Expired,
    /// Its league ended.
    Ended,
}

impl SearchState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Dormant => "dormant",
            Self::Expired => "expired",
            Self::Ended => "ended",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        [
            Self::Pending,
            Self::Active,
            Self::Dormant,
            Self::Expired,
            Self::Ended,
        ]
        .into_iter()
        .find(|state| state.as_str() == s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_it_prints() {
        for s in ["pending", "active", "dormant", "expired", "ended"] {
            assert_eq!(SearchState::parse(s).unwrap().as_str(), s);
        }
        assert_eq!(SearchState::parse("paused"), None);
    }
}
