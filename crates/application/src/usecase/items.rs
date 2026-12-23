//! The item names the trade site lists, kept in memory: fetched once a day per realm,
//! the last good copy served until the next one arrives.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::items::ItemList;

use crate::port::clock::Clock;
use crate::port::items::TradeItems;
use crate::port::trade_search::TradeError;

/// A fetched list and when it was fetched.
#[derive(Debug, Clone)]
pub struct FetchedItems {
    /// Unix seconds.
    pub fetched_at: i64,
    pub list: Arc<ItemList>,
}

/// The latest list per realm. Empty until a first fetch succeeds.
#[derive(Default)]
pub struct ItemCatalog {
    lists: RwLock<HashMap<Realm, FetchedItems>>,
    /// No job fills it: a reader should not wait for a list.
    switched_off: bool,
}

impl ItemCatalog {
    /// A catalogue nothing will fill, because the sync job is off.
    #[must_use]
    pub fn switched_off() -> Self {
        Self {
            switched_off: true,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn is_switched_off(&self) -> bool {
        self.switched_off
    }

    #[must_use]
    pub fn get(&self, realm: Realm) -> Option<FetchedItems> {
        self.lists
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&realm)
            .cloned()
    }

    pub fn put(&self, realm: Realm, items: FetchedItems) {
        self.lists
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(realm, items);
    }
}

pub struct ItemSync {
    trade: Arc<dyn TradeItems>,
    catalog: Arc<ItemCatalog>,
    clock: Arc<dyn Clock>,
}

impl ItemSync {
    #[must_use]
    pub fn new(
        trade: Arc<dyn TradeItems>,
        catalog: Arc<ItemCatalog>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            trade,
            catalog,
            clock,
        }
    }

    /// Fetch a realm's list and keep it. On an error the previous copy stays.
    ///
    /// # Errors
    ///
    /// Whatever the trade site or its queue answered.
    pub async fn run(&self, realm: Realm) -> Result<usize, TradeError> {
        let list = self.trade.items(realm).await?;
        let entries = list.categories.iter().map(|c| c.entries.len()).sum();
        // The same names again change nothing, `fetched_at` included: it is the
        // `Last-Modified` of the catalogue, which only moves when the catalogue does.
        if self
            .catalog
            .get(realm)
            .is_some_and(|old| *old.list == *list)
        {
            return Ok(entries);
        }
        self.catalog.put(
            realm,
            FetchedItems {
                fetched_at: self.clock.now(),
                list,
            },
        );
        Ok(entries)
    }
}
