use std::collections::HashMap;

use async_trait::async_trait;

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::{PUBLIC_ID_BYTES, Search};
use poe_trade_tracker_domain::state::SearchState;

use super::RepoError;

/// A search's key inside the database. Never shown to anyone: the public
/// name is [`SearchRecord::public_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SearchId(pub i64);

/// A search as the public may see it. Nothing about sellers is reachable
/// from here.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRecord {
    pub id: SearchId,
    pub public_id: [u8; PUBLIC_ID_BYTES],
    pub realm: Realm,
    pub league: League,
    /// Canonical query JSON.
    pub query: String,
    pub label: String,
    pub state: SearchState,
    pub interval_s: u32,
    pub next_due: i64,
    pub created_at: i64,
    pub last_view: i64,
    pub demand_score: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Registration {
    pub search: SearchRecord,
    /// `false` when the search was already tracked.
    pub created: bool,
}

/// A search the scheduler should refresh now.
#[derive(Debug, Clone, PartialEq)]
pub struct DueSearch {
    pub id: SearchId,
    pub search: Search,
    pub state: SearchState,
    pub interval_s: u32,
    pub next_due: i64,
    pub last_view: i64,
    pub demand_score: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseSort {
    /// Highest demand score first.
    Popular,
    /// Newest first.
    Recent,
}

/// Where the next page starts: the last row's sort key and id. Opaque to
/// callers, who pass it back as [`Cursor::encode`] text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub key: i64,
    pub id: i64,
}

impl Cursor {
    #[must_use]
    pub fn encode(self) -> String {
        let hex = |n: i64| format!("{}{:x}", if n < 0 { "-" } else { "" }, n.unsigned_abs());
        format!("{}.{}", hex(self.key), hex(self.id))
    }

    #[must_use]
    pub fn decode(token: &str) -> Option<Self> {
        let (key, id) = token.split_once('.')?;
        Some(Self {
            key: i64::from_str_radix(key, 16).ok()?,
            id: i64::from_str_radix(id, 16).ok()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// `None` on the last page.
    pub next: Option<Cursor>,
}

/// One day's distinct viewers of a search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Demand {
    pub search: SearchId,
    pub clients: u32,
}

/// A demand tier as the repository needs it: scores from `min_score` up refresh every
/// `interval_s` (stretch included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierBand {
    pub min_score: i64,
    pub interval_s: u32,
}

/// The most rows a browse page returns.
pub const MAX_PAGE: u32 = 100;

#[async_trait]
pub trait SearchRepository: Send + Sync {
    /// Idempotent: a search already tracked is returned unchanged. A new one
    /// is `pending` with `next_due = now`, refreshed every `interval_s`; its
    /// league is created if needed.
    async fn register(
        &self,
        search: &Search,
        interval_s: u32,
        now: i64,
    ) -> Result<Registration, RepoError>;

    /// [`register`](Self::register) for many searches, answered in the order given. Written in
    /// small transactions, so a long list never holds the write lock for long; a failure part
    /// way leaves the earlier ones registered, which a repeat reports as already tracked.
    async fn register_many(
        &self,
        searches: &[Search],
        interval_s: u32,
        now: i64,
    ) -> Result<Vec<Registration>, RepoError>;

    async fn find(
        &self,
        public_id: &[u8; PUBLIC_ID_BYTES],
    ) -> Result<Option<SearchRecord>, RepoError>;

    /// The searches with these public ids, read in chunks; unknown ids are left out.
    async fn find_many(
        &self,
        public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<HashMap<[u8; PUBLIC_ID_BYTES], SearchRecord>, RepoError>;

    /// Pending and active searches due at `now`, the longest overdue first.
    /// A stored search that can't be rebuilt is logged and left out (and moved a day
    /// out), so a page shorter than `limit` doesn't mean nothing else is due.
    async fn next_due(&self, now: i64, limit: u32) -> Result<Vec<DueSearch>, RepoError>;

    /// One league's searches, `limit` (at most [`MAX_PAGE`]) at a time.
    /// Popular paging is best effort: scores move between pages.
    async fn browse(
        &self,
        realm: Realm,
        league: &League,
        sort: BrowseSort,
        after: Option<Cursor>,
        limit: u32,
    ) -> Result<Page<SearchRecord>, RepoError>;

    /// Note a day's viewer counts (`day` is a UTC day number, `now` unix
    /// seconds) in one batch: raises each day's count (never lowers it),
    /// refreshes `last_view` and the 7-day `demand_score` of the searches
    /// named, deletes counts older than 8 days, and wakes a dormant search that was
    /// viewed (active, due now).
    async fn record_demand(&self, day: i64, demand: &[Demand], now: i64) -> Result<(), RepoError>;

    /// A service token vouched for these searches: resets their dormancy clock
    /// (`last_view`) and wakes a dormant one, due at once at the slowest tier, outside the
    /// global wake cap. Adds nothing to a demand score. Batches commit in chunks.
    async fn record_touches(&self, searches: &[SearchId], now: i64) -> Result<(), RepoError>;

    /// Pull these active searches' `next_due` forward to their last snapshot plus the interval
    /// of the tier their score gives now: a search that gained demand needn't wait out its old
    /// interval. `bands` are the tiers faster than the slowest, fastest first. Never moves
    /// a `next_due` later, and leaves a retry backoff alone. Batches commit in chunks.
    async fn pull_forward(
        &self,
        bands: &[TierBand],
        searches: &[SearchId],
    ) -> Result<(), RepoError>;

    /// The keys of the searches with these public ids; unknown ids are left out.
    async fn ids_of(
        &self,
        public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<HashMap<[u8; PUBLIC_ID_BYTES], SearchId>, RepoError>;

    /// The demand score of every pending and active search, for the scheduler's
    /// budget guard.
    async fn active_scores(&self) -> Result<Vec<i64>, RepoError>;

    /// Move a pending or active search's `next_due` (a retry after a failure).
    async fn defer(&self, id: SearchId, next_due: i64) -> Result<(), RepoError>;

    /// Stop refreshing a pending or active search: no view for 14 days.
    async fn set_dormant(&self, id: SearchId) -> Result<(), RepoError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_reads_back_whatever_its_keys() {
        for (key, id) in [
            (0, 0),
            (1, 2),
            (-1, 0),
            (i64::MIN, i64::MAX),
            (i64::MAX, i64::MIN),
        ] {
            let cursor = Cursor { key, id };
            assert_eq!(Cursor::decode(&cursor.encode()), Some(cursor), "{cursor:?}");
        }
        assert_eq!(Cursor { key: 255, id: -255 }.encode(), "ff.-ff");
    }

    #[test]
    fn text_that_is_no_cursor_is_refused() {
        for text in [
            "",
            ".",
            "1",
            "1.",
            ".1",
            "x.1",
            "1.2.3",
            "1.-",
            "8000000000000000.0",
        ] {
            assert_eq!(Cursor::decode(text), None, "{text:?}");
        }
    }
}
