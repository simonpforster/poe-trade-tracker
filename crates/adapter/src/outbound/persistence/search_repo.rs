use std::collections::HashMap;
use std::fmt::Write as _;

use async_trait::async_trait;
use sqlx::SqlitePool;

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_application::port::search_repo::{
    BrowseSort, Cursor, Demand, DueSearch, MAX_PAGE, Page, Registration, SearchId, SearchRecord,
    SearchRepository, TierBand,
};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::refresh::MIN_REFRESH_GAP_S;
use poe_trade_tracker_domain::search::{PUBLIC_ID_BYTES, Search};
use poe_trade_tracker_domain::state::SearchState;

use super::league_repo::ensure;
use super::{DbResult, corrupt, realm_and_league, to_u32};

pub struct SqliteSearchRepository {
    pool: SqlitePool,
}

impl SqliteSearchRepository {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

/// What every search read selects; only ever put in front of fixed text.
pub(super) const COLUMNS: &str = "s.id, s.public_id, s.hash, s.query, s.label, s.state,
    s.interval_s, s.next_due, s.created_at, s.last_view, s.demand_score, l.realm, l.name";

/// The scheduler's query. Its `WHERE` repeats the `searches_due` partial
/// index's predicate exactly, which SQLite needs to use that index.
pub(super) const NEXT_DUE_SQL: &str = "SELECT s.id, s.public_id, s.hash, s.query, s.label, s.state,
    s.interval_s, s.next_due, s.created_at, s.last_view, s.demand_score, l.realm, l.name
    FROM searches s JOIN leagues l ON l.id = s.league_id
    WHERE s.state IN ('pending', 'active') AND s.next_due <= ?
    ORDER BY s.next_due LIMIT ?";

/// Dormant searches woken an hour, over all clients (ADR 0003 §4; the per-IP limit is the
/// view path's).
const MAX_WAKES_PER_HOUR: i64 = 30;
const WAKE_WINDOW_S: i64 = 3_600;

/// Searches written per statement of a batch: each commits on its own, so a big batch never
/// holds the write lock for long.
pub(super) const CHUNK: usize = 200;

/// Searches registered per transaction: each is an insert and a read, so a transaction of this
/// many stays short even on a slow disk.
const REGISTER_CHUNK: usize = 20;

/// `?n, ?n+1, …` for `count` placeholders from `first`.
fn placeholders(first: usize, count: usize) -> String {
    (first..first + count)
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Pull `next_due` forward to the last snapshot plus the tier's interval, for the given
/// active searches. Binds `(min_score, interval)` per band, then the `ids` ids.
pub(super) fn pull_forward_sql(bands: usize, ids: usize) -> String {
    let mut cases = String::new();
    for i in 1..=bands {
        let _ = write!(
            cases,
            " WHEN demand_score >= ?{} THEN ?{}",
            2 * i - 1,
            2 * i
        );
    }
    // A search with no snapshot yet, or under the lowest band, keeps its `next_due`
    // (the NULL falls through to the COALESCE). The snapshot index answers `MAX(taken_at)`.
    let last = LAST_SNAPSHOT;
    // A `next_due` a retry backoff set (`retry_due`) is left alone, or a failing search
    // would be retried at every flush.
    format!(
        "UPDATE searches SET next_due = MIN(next_due, COALESCE(
             MAX({last} + CASE{cases} END, {last} + {MIN_REFRESH_GAP_S}), next_due))
         WHERE id IN ({}) AND state = 'active' AND next_due <> retry_due",
        placeholders(2 * bands + 1, ids)
    )
}

/// A search's newest snapshot time: the snapshot index answers `MAX(taken_at)`.
const LAST_SNAPSHOT: &str = "(SELECT MAX(taken_at) FROM snapshots WHERE search_id = searches.id)";

/// Reset the dormancy clock of the given ids (`now`, then the ids).
pub(super) fn touch_sql(ids: usize) -> String {
    format!(
        "UPDATE searches SET last_view = MAX(last_view, ?1) WHERE id IN ({})",
        placeholders(2, ids)
    )
}

/// Wake the dormant ones of the given ids for a service token: no cap, and not counted
/// against the anonymous one (`now`, then the ids).
pub(super) fn service_wake_sql(ids: usize) -> String {
    format!(
        "UPDATE searches SET state = 'active', interval_s = 86400, retry_due = 0,
             next_due = MAX(?1, COALESCE({LAST_SNAPSHOT} + {MIN_REFRESH_GAP_S}, ?1))
         WHERE id IN ({}) AND state = 'dormant'",
        placeholders(2, ids)
    )
}

/// Searches by public id (the ids bound).
pub(super) fn ids_of_sql(ids: usize) -> String {
    format!(
        "SELECT public_id, id FROM searches WHERE public_id IN ({})",
        placeholders(1, ids)
    )
}

/// Wake one dormant search (`now`, id, window start, cap, refresh floor) unless the cap is spent.
pub(super) const WAKE_SQL: &str =
    "UPDATE searches SET state = 'active', interval_s = 86400, retry_due = 0,
        next_due = MAX(?1, COALESCE((SELECT MAX(taken_at) FROM snapshots
                                     WHERE search_id = searches.id) + ?5, ?1))
    WHERE id = ?2 AND state = 'dormant'
      AND (SELECT COUNT(*) FROM search_wakes WHERE at > ?3) < ?4";

/// The demand score of every pending and active search.
pub(super) const ACTIVE_SCORES_SQL: &str =
    "SELECT demand_score FROM searches WHERE state IN ('pending', 'active')";

/// A browse page's query. Only fixed text is interpolated; every value is bound
/// (realm, league, [key, id], limit, in that order).
pub(super) fn browse_sql(sort: BrowseSort, with_cursor: bool) -> String {
    let column = match sort {
        BrowseSort::Popular => "demand_score",
        BrowseSort::Recent => "created_at",
    };
    let keyset = if with_cursor {
        format!("AND (s.{column}, s.id) < (?, ?)")
    } else {
        String::new()
    };
    format!(
        "SELECT {COLUMNS} FROM searches s JOIN leagues l ON l.id = s.league_id
         WHERE s.league_id = (SELECT id FROM leagues WHERE realm = ? AND name = ?) {keyset}
         ORDER BY s.{column} DESC, s.id DESC LIMIT ?"
    )
}

/// Searches by public id, as a full record (the ids bound).
pub(super) fn find_many_sql(ids: usize) -> String {
    format!(
        "SELECT {COLUMNS} FROM searches s JOIN leagues l ON l.id = s.league_id
         WHERE s.public_id IN ({})",
        placeholders(1, ids)
    )
}

/// Insert one search if it is new and read it back, inside the caller's transaction.
async fn register_in(
    tx: &mut sqlx::SqliteConnection,
    search: &Search,
    interval_s: u32,
    now: i64,
) -> Result<Registration, RepoError> {
    let league = ensure(&mut *tx, search.realm(), search.league(), now)
        .await
        .db()?;
    let state = if league.ended_at.is_some() {
        SearchState::Ended
    } else {
        SearchState::Pending
    };
    let inserted = sqlx::query(
        "INSERT INTO searches
             (public_id, hash, league_id, canon_version, query, label, created_at, state,
              interval_s, next_due, last_view)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (hash) DO NOTHING",
    )
    .bind(search.public_id().as_slice())
    .bind(search.hash().as_slice())
    .bind(league.id)
    .bind(i64::from(search.canon_version()))
    .bind(search.canonical())
    .bind(search.label())
    .bind(now)
    .bind(state.as_str())
    .bind(i64::from(interval_s))
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await
    .db()?;
    let row = sqlx::query_as::<_, SearchRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM searches s JOIN leagues l ON l.id = s.league_id
         WHERE s.hash = ?"
    )))
    .bind(search.hash().as_slice())
    .fetch_one(&mut *tx)
    .await
    .db()?;
    Ok(Registration {
        search: row.record()?,
        created: inserted.rows_affected() == 1,
    })
}

#[derive(sqlx::FromRow)]
struct SearchRow {
    id: i64,
    public_id: Vec<u8>,
    hash: Vec<u8>,
    query: String,
    label: String,
    state: String,
    interval_s: i64,
    next_due: i64,
    created_at: i64,
    last_view: i64,
    demand_score: i64,
    realm: String,
    name: String,
}

impl SearchRow {
    fn record(&self) -> Result<SearchRecord, RepoError> {
        let (realm, league) = realm_and_league(&self.realm, &self.name)?;
        Ok(SearchRecord {
            id: SearchId(self.id),
            public_id: self
                .public_id
                .as_slice()
                .try_into()
                .map_err(|_| corrupt("public id", self.id))?,
            realm,
            league,
            query: self.query.clone(),
            label: self.label.clone(),
            state: SearchState::parse(&self.state).ok_or_else(|| corrupt("state", &self.state))?,
            interval_s: to_u32("interval", self.interval_s)?,
            next_due: self.next_due,
            created_at: self.created_at,
            last_view: self.last_view,
            demand_score: self.demand_score,
        })
    }

    /// The search to run, which must hash to the id it is stored under.
    fn due(&self) -> Result<DueSearch, RepoError> {
        let record = self.record()?;
        let query = serde_json::from_str(&record.query).map_err(|_| corrupt("query", self.id))?;
        let search = Search::new(record.realm, record.league, query)
            .map_err(|e| corrupt("query", e.kind()))?;
        if search.hash().as_slice() != self.hash.as_slice() {
            return Err(corrupt("query no longer hashes to its id", self.id));
        }
        Ok(DueSearch {
            id: record.id,
            search,
            state: record.state,
            interval_s: record.interval_s,
            next_due: record.next_due,
            last_view: record.last_view,
            demand_score: record.demand_score,
        })
    }
}

#[async_trait]
impl SearchRepository for SqliteSearchRepository {
    async fn register(
        &self,
        search: &Search,
        interval_s: u32,
        now: i64,
    ) -> Result<Registration, RepoError> {
        let mut tx = self.pool.begin().await.db()?;
        let registration = register_in(&mut tx, search, interval_s, now).await?;
        tx.commit().await.db()?;
        Ok(registration)
    }

    async fn register_many(
        &self,
        searches: &[Search],
        interval_s: u32,
        now: i64,
    ) -> Result<Vec<Registration>, RepoError> {
        let mut done = Vec::with_capacity(searches.len());
        for chunk in searches.chunks(REGISTER_CHUNK) {
            let mut tx = self.pool.begin().await.db()?;
            for search in chunk {
                done.push(register_in(&mut tx, search, interval_s, now).await?);
            }
            tx.commit().await.db()?;
        }
        Ok(done)
    }

    async fn find(
        &self,
        public_id: &[u8; PUBLIC_ID_BYTES],
    ) -> Result<Option<SearchRecord>, RepoError> {
        sqlx::query_as::<_, SearchRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM searches s JOIN leagues l ON l.id = s.league_id
             WHERE s.public_id = ?"
        )))
        .bind(public_id.as_slice())
        .fetch_optional(&self.pool)
        .await
        .db()?
        .map(|row| row.record())
        .transpose()
    }

    async fn find_many(
        &self,
        public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<HashMap<[u8; PUBLIC_ID_BYTES], SearchRecord>, RepoError> {
        let mut found = HashMap::new();
        for chunk in public_ids.chunks(CHUNK) {
            let mut query =
                sqlx::query_as::<_, SearchRow>(sqlx::AssertSqlSafe(find_many_sql(chunk.len())));
            for id in chunk {
                query = query.bind(id.as_slice());
            }
            for row in query.fetch_all(&self.pool).await.db()? {
                let record = row.record()?;
                found.insert(record.public_id, record);
            }
        }
        Ok(found)
    }

    async fn next_due(&self, now: i64, limit: u32) -> Result<Vec<DueSearch>, RepoError> {
        let rows = sqlx::query_as::<_, SearchRow>(NEXT_DUE_SQL)
            .bind(now)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .db()?;
        let mut due = Vec::with_capacity(rows.len());
        let mut bad = 0_u32;
        for row in &rows {
            match row.due() {
                Ok(search) => due.push(search),
                Err(error) => {
                    // One unreadable row must not stall the rest. Push it a day out so
                    // it doesn't fill every pass; it stays for someone to look at.
                    bad += 1;
                    tracing::error!(search = row.id, %error, "a stored search can't be run");
                    let moved = sqlx::query(
                        "UPDATE searches SET next_due = ?1, retry_due = ?1 WHERE id = ?2",
                    )
                    .bind(now.saturating_add(86_400))
                    .bind(row.id)
                    .execute(&self.pool)
                    .await;
                    if let Err(error) = moved {
                        tracing::error!(search = row.id, %error, "couldn't move a bad search aside");
                    }
                }
            }
        }
        if bad > 0 {
            tracing::error!(bad, good = due.len(), "stored searches skipped this pass");
        }
        Ok(due)
    }

    async fn browse(
        &self,
        realm: Realm,
        league: &League,
        sort: BrowseSort,
        after: Option<Cursor>,
        limit: u32,
    ) -> Result<Page<SearchRecord>, RepoError> {
        let limit = limit.clamp(1, MAX_PAGE);
        let sql = browse_sql(sort, after.is_some());
        let mut query = sqlx::query_as::<_, SearchRow>(sqlx::AssertSqlSafe(sql))
            .bind(realm.as_str())
            .bind(league.as_str());
        if let Some(cursor) = after {
            query = query.bind(cursor.key).bind(cursor.id);
        }
        let mut rows = query
            .bind(i64::from(limit) + 1)
            .fetch_all(&self.pool)
            .await
            .db()?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let items = rows
            .iter()
            .map(SearchRow::record)
            .collect::<Result<Vec<_>, _>>()?;
        let next = match (more, items.last()) {
            (true, Some(last)) => Some(Cursor {
                key: match sort {
                    BrowseSort::Popular => last.demand_score,
                    BrowseSort::Recent => last.created_at,
                },
                id: last.id.0,
            }),
            _ => None,
        };
        Ok(Page { items, next })
    }

    async fn record_demand(&self, day: i64, demand: &[Demand], now: i64) -> Result<(), RepoError> {
        let mut tx = self.pool.begin().await.db()?;
        for d in demand {
            sqlx::query(
                "INSERT INTO search_demand (search_id, day, clients)
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM searches WHERE id = ?1)
                 ON CONFLICT (search_id, day) DO UPDATE SET clients = MAX(clients, excluded.clients)",
            )
            .bind(d.search.0)
            .bind(day)
            .bind(i64::from(d.clients))
            .execute(&mut *tx)
            .await
            .db()?;
            if d.clients > 0 {
                sqlx::query("UPDATE searches SET last_view = MAX(last_view, ?) WHERE id = ?")
                    .bind(now)
                    .bind(d.search.0)
                    .execute(&mut *tx)
                    .await
                    .db()?;
                // A view wakes a dormant search, due at once at the slowest tier, within
                // the global cap; over it the search stays dormant for a later flush.
                let woken = sqlx::query(WAKE_SQL)
                    .bind(now)
                    .bind(d.search.0)
                    .bind(now.saturating_sub(WAKE_WINDOW_S))
                    .bind(MAX_WAKES_PER_HOUR)
                    .bind(i64::from(MIN_REFRESH_GAP_S))
                    .execute(&mut *tx)
                    .await
                    .db()?;
                if woken.rows_affected() > 0 {
                    sqlx::query("INSERT INTO search_wakes (at) VALUES (?)")
                        .bind(now)
                        .execute(&mut *tx)
                        .await
                        .db()?;
                }
            }
        }
        // Also the searches nobody viewed today, whose old days leave the window.
        sqlx::query(
            "UPDATE searches SET demand_score = (SELECT COALESCE(SUM(clients), 0)
                 FROM search_demand WHERE search_id = searches.id AND day > ?1 - 7 AND day <= ?1)
             WHERE demand_score > 0 OR id IN (SELECT search_id FROM search_demand WHERE day = ?1)",
        )
        .bind(day)
        .execute(&mut *tx)
        .await
        .db()?;
        sqlx::query("DELETE FROM search_wakes WHERE at <= ?")
            .bind(now.saturating_sub(WAKE_WINDOW_S))
            .execute(&mut *tx)
            .await
            .db()?;
        sqlx::query("DELETE FROM search_demand WHERE day < ? - 7")
            .bind(day)
            .execute(&mut *tx)
            .await
            .db()?;
        tx.commit().await.db()
    }

    async fn record_touches(&self, searches: &[SearchId], now: i64) -> Result<(), RepoError> {
        for chunk in searches.chunks(CHUNK) {
            let mut tx = self.pool.begin().await.db()?;
            for sql in [touch_sql(chunk.len()), service_wake_sql(chunk.len())] {
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(now);
                for id in chunk {
                    query = query.bind(id.0);
                }
                query.execute(&mut *tx).await.db()?;
            }
            tx.commit().await.db()?;
        }
        Ok(())
    }

    async fn pull_forward(
        &self,
        bands: &[TierBand],
        searches: &[SearchId],
    ) -> Result<(), RepoError> {
        if bands.is_empty() {
            return Ok(());
        }
        for chunk in searches.chunks(CHUNK) {
            let mut query = sqlx::query(sqlx::AssertSqlSafe(pull_forward_sql(
                bands.len(),
                chunk.len(),
            )));
            for band in bands {
                query = query.bind(band.min_score).bind(i64::from(band.interval_s));
            }
            for id in chunk {
                query = query.bind(id.0);
            }
            query.execute(&self.pool).await.db()?;
        }
        Ok(())
    }

    async fn ids_of(
        &self,
        public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<HashMap<[u8; PUBLIC_ID_BYTES], SearchId>, RepoError> {
        let mut found = HashMap::new();
        for chunk in public_ids.chunks(CHUNK) {
            let mut query =
                sqlx::query_as::<_, (Vec<u8>, i64)>(sqlx::AssertSqlSafe(ids_of_sql(chunk.len())));
            for id in chunk {
                query = query.bind(id.as_slice());
            }
            for (public, id) in query.fetch_all(&self.pool).await.db()? {
                if let Ok(public) = <[u8; PUBLIC_ID_BYTES]>::try_from(public) {
                    found.insert(public, SearchId(id));
                }
            }
        }
        Ok(found)
    }

    async fn active_scores(&self) -> Result<Vec<i64>, RepoError> {
        sqlx::query_scalar(ACTIVE_SCORES_SQL)
            .fetch_all(&self.pool)
            .await
            .db()
    }

    async fn defer(&self, id: SearchId, next_due: i64) -> Result<(), RepoError> {
        // Never before the refresh floor: a retry must not land inside it.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE searches SET
                 next_due = MAX(?1, COALESCE({LAST_SNAPSHOT} + {MIN_REFRESH_GAP_S}, ?1)),
                 retry_due = MAX(?1, COALESCE({LAST_SNAPSHOT} + {MIN_REFRESH_GAP_S}, ?1))
             WHERE id = ?2 AND state IN ('pending', 'active')"
        )))
        .bind(next_due)
        .bind(id.0)
        .execute(&self.pool)
        .await
        .db()?;
        Ok(())
    }

    async fn set_dormant(&self, id: SearchId) -> Result<(), RepoError> {
        sqlx::query(
            "UPDATE searches SET state = 'dormant' WHERE id = ? AND state IN ('pending', 'active')",
        )
        .bind(id.0)
        .execute(&self.pool)
        .await
        .db()?;
        Ok(())
    }
}
