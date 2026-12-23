use std::sync::Arc;

use async_trait::async_trait;

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::items::ItemList;

use super::trade_search::TradeError;

/// The trade site's item names. Goes through the trade queue's background lane.
#[async_trait]
pub trait TradeItems: Send + Sync {
    async fn items(&self, realm: Realm) -> Result<Arc<ItemList>, TradeError>;
}
