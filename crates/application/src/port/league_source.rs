use async_trait::async_trait;

use poe_trade_tracker_domain::Realm;

use super::rate_source::RateError;
use super::trade_search::TradeError;

/// The trade site's league list. Goes through the trade queue's background lane.
#[async_trait]
pub trait TradeLeagues: Send + Sync {
    /// League names as the site lists them; may repeat entries.
    async fn leagues(&self, realm: Realm) -> Result<Vec<String>, TradeError>;
}

/// The rate source's own view of which leagues are running.
#[async_trait]
pub trait CurrentLeagues: Send + Sync {
    /// Names of the leagues the source marks current.
    async fn current_leagues(&self, realm: Realm) -> Result<Vec<String>, RateError>;
}
