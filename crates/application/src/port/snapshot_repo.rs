use std::collections::HashMap;
use std::fmt;

use async_trait::async_trait;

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
}

/// The newest snapshot of a search.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatestSnapshot {
    pub id: SnapshotId,
    pub taken_at: i64,
    pub outcome: Outcome,
    pub total: u32,
    pub median: Option<f64>,
    pub cheapest: Option<f64>,
    pub base_per_divine: Option<f64>,
    pub unconverted: u32,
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

    /// The newest snapshot of each search that has one, for at most
    /// [`MAX_BATCH`] searches.
    async fn latest_many(
        &self,
        searches: &[SearchId],
    ) -> Result<HashMap<SearchId, LatestSnapshot>, RepoError>;

    /// The listings of the search's newest snapshot, by rank.
    async fn latest_listings(&self, search: SearchId) -> Result<Vec<StoredListing>, RepoError>;
}
