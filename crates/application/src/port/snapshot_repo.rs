use std::collections::HashMap;
use std::fmt;

use async_trait::async_trait;

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::item::Item;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::snapshot::{HistoryPoint, Outcome, Resolution};
use poe_trade_tracker_domain::state::SearchState;

use super::RepoError;
use super::search_repo::SearchId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotId(pub i64);

/// A seller's account name: personal data (ADR 0001). It exists only on the
/// write side, [`ListingToStore`]; no type a read returns has one, and its
/// `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct SellerAccount(pub String);

impl fmt::Debug for SellerAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SellerAccount(<redacted>)")
    }
}

/// A listing a snapshot saw, to be stored. Its rank is its place in the vec.
#[derive(Debug, Clone, PartialEq)]
pub struct ListingToStore {
    /// The site's listing id.
    pub listing_id: String,
    pub seller: Option<SellerAccount>,
    pub listed_at: Option<i64>,
    /// As listed.
    pub amount: f64,
    pub currency: String,
    /// Base currency per unit of `currency` when taken; `None` if it
    /// couldn't be converted.
    pub rate: Option<f64>,
    pub item: Option<Item>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotToStore {
    pub search: SearchId,
    pub taken_at: i64,
    pub outcome: Outcome,
    pub total: u32,
    pub median: Option<f64>,
    pub cheapest: Option<f64>,
    pub base_per_divine: Option<f64>,
    /// Listings with no rate (not in `median`). Priced snapshots only have
    /// them past the site's first five.
    pub unconverted: u32,
    /// In converted-price order, cheapest first, then the unconverted
    /// ones in the site's order. At most 10.
    pub listings: Vec<ListingToStore>,
}

/// What happens to the search in the same transaction as its snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchUpdate {
    pub state: SearchState,
    pub next_due: i64,
    /// The refresh interval the scheduler derived for this snapshot.
    pub interval_s: u32,
}

/// The newest snapshot of a search.
#[derive(Debug, Clone, PartialEq)]
pub struct LatestSnapshot {
    pub id: SnapshotId,
    pub taken_at: i64,
    pub outcome: Outcome,
    pub total: u32,
    pub median: Option<f64>,
    pub cheapest: Option<f64>,
    pub base_per_divine: Option<f64>,
    pub unconverted: u32,
    /// The item of the cheapest listing (rank 1), with its properties. `None` without listings
    /// or for a snapshot taken before items were kept.
    pub cheapest_item: Option<Item>,
}

/// A stored listing as the public may see it: no seller.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredListing {
    pub rank: u32,
    pub listing_id: String,
    pub listed_at: Option<i64>,
    pub amount: f64,
    pub currency: String,
    pub rate: Option<f64>,
    pub item: Option<Item>,
}

/// A `no_rates` snapshot waiting to be priced from rate history.
#[derive(Debug, Clone, PartialEq)]
pub struct UnpricedSnapshot {
    pub id: SnapshotId,
    pub realm: Realm,
    pub league: League,
    pub taken_at: i64,
    /// By rank, as stored.
    pub listings: Vec<StoredListing>,
}

/// The result of pricing an [`UnpricedSnapshot`] later.
#[derive(Debug, Clone, PartialEq)]
pub struct FilledSnapshot {
    pub median: f64,
    pub cheapest: f64,
    pub base_per_divine: f64,
    /// Listings the history couldn't convert (in no median).
    pub unconverted: u32,
    /// `(old rank, rate)` in the new rank order: converted ones cheapest first, then
    /// the unconverted ones (no rate) in their old order.
    pub listings: Vec<(u32, Option<f64>)>,
}

/// The most ids [`SnapshotRepository::latest_many`] takes.
pub const MAX_BATCH: usize = 100;

#[async_trait]
pub trait SnapshotRepository: Send + Sync {
    /// Store the snapshot with its listings (sellers and listings upserted)
    /// and update the search, in one transaction.
    async fn append(
        &self,
        snapshot: &SnapshotToStore,
        update: SearchUpdate,
    ) -> Result<SnapshotId, RepoError>;

    /// Snapshots with `from <= taken_at < to`, thinned to `resolution`
    /// buckets (median of the bucket), oldest first.
    async fn history(
        &self,
        search: SearchId,
        from: i64,
        to: i64,
        resolution: Resolution,
    ) -> Result<Vec<HistoryPoint>, RepoError>;

    /// [`Self::history`] for several searches in one query (at most
    /// [`MAX_BATCH`]), for list sparklines. A search with no snapshot in the range is absent.
    async fn history_many(
        &self,
        searches: &[SearchId],
        from: i64,
        to: i64,
        resolution: Resolution,
    ) -> Result<HashMap<SearchId, Vec<HistoryPoint>>, RepoError>;

    /// The newest snapshot of each search that has one, for at most
    /// [`MAX_BATCH`] searches.
    async fn latest_many(
        &self,
        searches: &[SearchId],
    ) -> Result<HashMap<SearchId, LatestSnapshot>, RepoError>;

    /// The listings of the search's newest snapshot, by rank.
    async fn latest_listings(&self, search: SearchId) -> Result<Vec<StoredListing>, RepoError>;

    /// `no_rates` snapshots taken at or after `since`, oldest first.
    async fn unpriced(&self, since: i64, limit: u32) -> Result<Vec<UnpricedSnapshot>, RepoError>;

    /// Freeze a `no_rates` snapshot as priced, with its listings re-ranked.
    /// `false` when it isn't `no_rates` any more (filled meanwhile).
    async fn fill(&self, id: SnapshotId, filled: &FilledSnapshot) -> Result<bool, RepoError>;
}
