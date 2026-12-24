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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseSort {
    /// Most recently viewed first.
    Viewed,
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
    /// Viewed paging is best effort: views move searches between pages.
    async fn browse(
        &self,
        realm: Realm,
        league: &League,
        sort: BrowseSort,
        after: Option<Cursor>,
        limit: u32,
    ) -> Result<Page<SearchRecord>, RepoError>;

    /// These searches were viewed (a view, a delegated view or a keepalive): sets `last_view`;
    /// a search refreshed less often than every 3 hours comes back to it, `next_due` moving to
    /// `MAX(now, last snapshot + 3 h)` (never later than it was, and a retry backoff stays);
    /// a dormant search wakes the same way. Batches commit in chunks.
    async fn record_views(&self, searches: &[SearchId], now: i64) -> Result<(), RepoError>;

    /// The keys of the searches with these public ids; unknown ids are left out.
    async fn ids_of(
        &self,
        public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<HashMap<[u8; PUBLIC_ID_BYTES], SearchId>, RepoError>;

    /// How many pending and active searches are due at `now`.
    async fn due_count(&self, now: i64) -> Result<u64, RepoError>;

    /// Move a pending or active search's `next_due` (a retry after a failure).
    async fn defer(&self, id: SearchId, next_due: i64) -> Result<(), RepoError>;

    /// Hold a search that was offered inside the refresh floor until `earliest`, never moving
    /// its `next_due` earlier (another loop may have priced it since the page was read).
    async fn hold(&self, id: SearchId, earliest: i64) -> Result<(), RepoError>;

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
