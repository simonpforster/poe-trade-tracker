use std::fmt;
use std::time::SystemTime;

use async_trait::async_trait;

use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateError {
    /// The source couldn't be reached, or answered with an error status.
    Unavailable(String),
    /// The source answered with something we can't read.
    InvalidResponse(String),
    /// The source doesn't know the league (HTTP 400 or 404), which retrying won't fix.
    UnknownLeague(String),
    /// The source answered, but its newest data is too old to freeze onto a snapshot.
    Stale(String),
}

impl fmt::Display for RateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(m) => write!(f, "rate source unavailable: {m}"),
            Self::InvalidResponse(m) => write!(f, "rate source sent an unreadable response: {m}"),
            Self::UnknownLeague(m) => write!(f, "rate source doesn't know the league: {m}"),
            Self::Stale(m) => write!(f, "rate source data is stale: {m}"),
        }
    }
}

impl std::error::Error for RateError {}

/// Currency rates in the realm's base currency (`Realm::base_currency`).
#[async_trait]
pub trait RateSource: Send + Sync {
    /// The rates now.
    async fn current(&self, realm: Realm, league: &str) -> Result<RateTable, RateError>;

    /// The rates of `currencies` (and divine) at `time`, for filling `no_rates` snapshots.
    /// `Ok(None)` when the source has no data for that time.
    async fn at(
        &self,
        realm: Realm,
        league: &str,
        currencies: &[CurrencyId],
        time: SystemTime,
    ) -> Result<Option<RateTable>, RateError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_error_says_what_went_wrong() {
        let says = |e: RateError, word: &str| assert!(e.to_string().contains(word), "{e}");
        says(RateError::Unavailable("down".into()), "unavailable");
        says(RateError::Unavailable("down".into()), "down");
        says(RateError::InvalidResponse("x".into()), "unreadable");
        says(RateError::UnknownLeague("x".into()), "league");
        says(RateError::Stale("old".into()), "stale");
    }
}
