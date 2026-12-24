use std::collections::HashMap;
use std::fmt::Write as _;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_application::port::search_repo::SearchId;
use poe_trade_tracker_application::port::snapshot_repo::{
    FilledSnapshot, LatestSnapshot, ListingToStore, MAX_BATCH, SearchUpdate, SnapshotId,
    SnapshotRepository, SnapshotToStore, StoredListing, UnpricedSnapshot,
};
use poe_trade_tracker_domain::item::Item;
use poe_trade_tracker_domain::snapshot::{HistoryPoint, Outcome, Resolution, SnapshotPoint, thin};

use super::{DbResult, corrupt, database_error, realm_and_league, to_u32};

pub struct SqliteSnapshotRepository {
    pool: SqlitePool,
}

impl SqliteSnapshotRepository {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

/// One search's snapshots in a time range, oldest first.
pub(super) const HISTORY_SQL: &str = "SELECT id, taken_at, outcome, total, median, cheapest,
    base_per_divine, unconverted FROM snapshots
    WHERE search_id = ? AND taken_at >= ? AND taken_at < ? ORDER BY taken_at";

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// Several searches' snapshots in a time range: `search_id IN (?s)`, so the unique key
/// serves each search as a range seek.
pub(super) fn history_many_sql(count: usize) -> String {
    let marks = placeholders(count);
    format!(
        "SELECT search_id, id, taken_at, outcome, total, median, cheapest,
                base_per_divine, unconverted FROM snapshots
         WHERE search_id IN ({marks}) AND taken_at >= ? AND taken_at < ?
         ORDER BY search_id, taken_at"
    )
}

/// The newest snapshot of each of the searches in `?`s: a seek per search on
/// the unique key, not a scan of its history.
pub(super) fn latest_sql(count: usize) -> String {
    let marks = placeholders(count);
    format!(
        "SELECT sn.search_id, sn.id, sn.taken_at, sn.outcome, sn.total, sn.median, sn.cheapest,
                sn.base_per_divine, sn.unconverted,
                (SELECT li.item FROM snapshot_listings sl JOIN listings li ON li.id = sl.listing_ref
                 WHERE sl.snapshot_id = sn.id AND sl.rank = 1) AS cheapest_item
         FROM searches se
         JOIN snapshots sn ON sn.id = (SELECT id FROM snapshots WHERE search_id = se.id
                                       ORDER BY taken_at DESC LIMIT 1)
         WHERE se.id IN ({marks})"
    )
}

/// An item as stored: short keys, empty fields left out.
#[derive(Serialize, Deserialize)]
struct StoredItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    n: Option<String>,
    t: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    b: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    r: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    i: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    p: Vec<(String, Vec<String>)>,
}

pub(crate) fn encode_item(item: &Item) -> Option<String> {
    let stored = StoredItem {
        n: item.name.clone(),
        t: item.type_line.clone(),
        b: item.base_type.clone(),
        r: item.rarity.clone(),
        i: item.icon.clone(),
        p: item
            .properties
            .iter()
            .map(|p| (p.name.clone(), p.values.clone()))
            .collect(),
    };
    serde_json::to_string(&stored)
        .inspect_err(|error| tracing::warn!(%error, "an item can't be stored"))
        .ok()
}

/// The item a row holds, through the same rules as when it was stored. A row that can't be
/// read has no item; it never fails the read.
pub(crate) fn decode_item(json: Option<&str>) -> Option<Item> {
    let stored: StoredItem = serde_json::from_str(json?).ok()?;
    Item::new(
        stored.n.as_deref(),
        &stored.t,
        stored.b.as_deref(),
        stored.r.as_deref(),
        stored.i.as_deref(),
        stored.p,
    )
}

/// The site's listing ids are 64 lowercase hex characters, stored as the 32 bytes
/// they encode. Any other id is stored as its text bytes, which must not be 32 long:
/// a 32-byte blob always means decoded hex.
fn encode_listing_id(id: &str) -> Result<Vec<u8>, RepoError> {
    let bytes = id.as_bytes();
    if bytes.len() == 64 {
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        let decoded: Option<Vec<u8>> = bytes
            .chunks(2)
            .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
            .collect();
        if let Some(decoded) = decoded {
            return Ok(decoded);
        }
    }
    if bytes.len() == 32 {
        return Err(RepoError::Invalid(
            "a 32-byte listing id that isn't hex can't be stored".into(),
        ));
    }
    Ok(bytes.to_vec())
}

/// Rejects a batch over [`MAX_BATCH`]; `true` when it is empty and there is nothing to read.
fn check_batch(searches: &[SearchId]) -> Result<bool, RepoError> {
    if searches.len() > MAX_BATCH {
        return Err(RepoError::Invalid(format!(
            "at most {MAX_BATCH} searches at a time"
        )));
    }
    Ok(searches.is_empty())
}

fn decode_listing_id(stored: &[u8]) -> Option<String> {
    if stored.len() == 32 {
        return Some(stored.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        }));
    }
    String::from_utf8(stored.to_vec()).ok()
}

async fn seller_row(tx: &mut SqliteConnection, account: &str) -> Result<i64, RepoError> {
    sqlx::query("INSERT OR IGNORE INTO sellers (account) VALUES (?)")
        .bind(account)
        .execute(&mut *tx)
        .await
        .db()?;
    sqlx::query_scalar("SELECT id FROM sellers WHERE account = ?")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .db()
}

/// The listing's row, created if new. A known listing is only written when it fills a seller or
/// time that was missing, or brings a different item (which heals a first bad parse).
async fn listing_row(
    tx: &mut SqliteConnection,
    listing: &ListingToStore,
    key: &[u8],
    seller_id: Option<i64>,
) -> Result<i64, RepoError> {
    sqlx::query(
        "INSERT INTO listings (listing_id, seller_id, listed_at, item) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (listing_id) DO UPDATE SET
             seller_id = COALESCE(listings.seller_id, excluded.seller_id),
             listed_at = COALESCE(listings.listed_at, excluded.listed_at),
             item = COALESCE(excluded.item, listings.item)
         WHERE (listings.seller_id IS NULL AND excluded.seller_id IS NOT NULL)
            OR (listings.listed_at IS NULL AND excluded.listed_at IS NOT NULL)
            OR (excluded.item IS NOT NULL AND listings.item IS NOT excluded.item)",
    )
    .bind(key)
    .bind(seller_id)
    .bind(listing.listed_at)
    .bind(listing.item.as_ref().and_then(encode_item))
    .execute(&mut *tx)
    .await
    .db()?;
    sqlx::query_scalar("SELECT id FROM listings WHERE listing_id = ?")
        .bind(key)
        .fetch_one(&mut *tx)
        .await
        .db()
}

/// One row of `snapshot_listings`, to insert.
struct SnapshotListing<'a> {
    snapshot_id: i64,
    rank: usize,
    listing_ref: i64,
    amount: f64,
    currency: &'a str,
    rate: Option<f64>,
}

impl SnapshotListing<'_> {
    async fn insert(&self, tx: &mut SqliteConnection) -> Result<(), RepoError> {
        sqlx::query(
            "INSERT INTO snapshot_listings (snapshot_id, rank, listing_ref, amount, currency, rate)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(self.snapshot_id)
        .bind(i64::try_from(self.rank).unwrap_or(i64::MAX))
        .bind(self.listing_ref)
        .bind(self.amount)
        .bind(self.currency)
        .bind(self.rate)
        .execute(tx)
        .await
        .db()?;
        Ok(())
    }
}

#[derive(sqlx::FromRow)]
struct PointRow {
    id: i64,
    taken_at: i64,
    outcome: String,
    total: i64,
    median: Option<f64>,
    cheapest: Option<f64>,
    base_per_divine: Option<f64>,
    unconverted: i64,
}

impl PointRow {
    fn point(&self) -> Result<SnapshotPoint, RepoError> {
        Ok(SnapshotPoint {
            taken_at: self.taken_at,
            outcome: Outcome::parse(&self.outcome)
                .ok_or_else(|| corrupt("outcome", &self.outcome))?,
            total: to_u32("total", self.total)?,
            median: self.median,
            cheapest: self.cheapest,
            base_per_divine: self.base_per_divine,
        })
    }
}

#[derive(sqlx::FromRow)]
struct LatestRow {
    search_id: i64,
    #[sqlx(flatten)]
    point: PointRow,
}

#[derive(sqlx::FromRow)]
struct LatestWithItemRow {
    #[sqlx(flatten)]
    latest: LatestRow,
    cheapest_item: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ListingRow {
    rank: i64,
    listing_id: Vec<u8>,
    listed_at: Option<i64>,
    amount: f64,
    currency: String,
    rate: Option<f64>,
    item: Option<String>,
}

impl ListingRow {
    fn stored(self) -> Result<StoredListing, RepoError> {
        Ok(StoredListing {
            rank: to_u32("rank", self.rank)?,
            listing_id: decode_listing_id(&self.listing_id)
                .ok_or_else(|| corrupt("listing id", self.rank))?,
            listed_at: self.listed_at,
            amount: self.amount,
            currency: self.currency,
            rate: self.rate,
            item: decode_item(self.item.as_deref()),
        })
    }
}

/// `no_rates` snapshots by age, with where they were taken.
pub(super) const UNPRICED_SQL: &str = "SELECT sn.id, sn.taken_at, l.realm, l.name
    FROM snapshots sn JOIN searches se ON se.id = sn.search_id JOIN leagues l ON l.id = se.league_id
    WHERE sn.outcome = 'no_rates' AND sn.taken_at >= ? ORDER BY sn.taken_at LIMIT ?";

#[derive(sqlx::FromRow)]
struct UnpricedRow {
    id: i64,
    taken_at: i64,
    realm: String,
    name: String,
}

impl SqliteSnapshotRepository {
    async fn unpriced_one(&self, row: UnpricedRow) -> Result<UnpricedSnapshot, RepoError> {
        let listings = sqlx::query_as::<_, ListingRow>(
            "SELECT sl.rank, li.listing_id, li.listed_at, sl.amount, sl.currency, sl.rate, li.item
                 FROM snapshot_listings sl JOIN listings li ON li.id = sl.listing_ref
                 WHERE sl.snapshot_id = ? ORDER BY sl.rank",
        )
        .bind(row.id)
        .fetch_all(&self.pool)
        .await
        .db()?
        .into_iter()
        .map(ListingRow::stored)
        .collect::<Result<Vec<_>, _>>()?;
        let (realm, league) = realm_and_league(&row.realm, &row.name)?;
        Ok(UnpricedSnapshot {
            id: SnapshotId(row.id),
            realm,
            league,
            taken_at: row.taken_at,
            listings,
        })
    }
}

#[async_trait]
impl SnapshotRepository for SqliteSnapshotRepository {
    async fn append(
        &self,
        snapshot: &SnapshotToStore,
        update: SearchUpdate,
    ) -> Result<SnapshotId, RepoError> {
        // An id that can't be stored drops its row; the snapshot's other rows are kept.
        let kept: Vec<(&ListingToStore, Vec<u8>)> = snapshot
            .listings
            .iter()
            .filter_map(|l| match encode_listing_id(&l.listing_id) {
                Ok(key) => Some((l, key)),
                Err(error) => {
                    tracing::warn!(%error, search = snapshot.search.0, "dropping a listing from a snapshot");
                    None
                }
            })
            .collect();
        let mut tx = self.pool.begin().await.db()?;
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO snapshots
                 (search_id, taken_at, outcome, total, median, cheapest, base_per_divine, unconverted)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(snapshot.search.0)
        .bind(snapshot.taken_at)
        .bind(snapshot.outcome.as_str())
        .bind(i64::from(snapshot.total))
        .bind(snapshot.median)
        .bind(snapshot.cheapest)
        .bind(snapshot.base_per_divine)
        .bind(i64::from(snapshot.unconverted))
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| {
            if e.as_database_error().is_some_and(sqlx::error::DatabaseError::is_unique_violation) {
                RepoError::Duplicate(format!(
                    "search {} at {}",
                    snapshot.search.0, snapshot.taken_at
                ))
            } else {
                database_error(&e)
            }
        })?;

        for (index, (listing, key)) in kept.iter().enumerate() {
            let seller_id = match &listing.seller {
                Some(seller) => Some(seller_row(&mut tx, &seller.0).await?),
                None => None,
            };
            let listing_ref = listing_row(&mut tx, listing, key, seller_id).await?;
            let row = SnapshotListing {
                snapshot_id: id,
                rank: index + 1,
                listing_ref,
                amount: listing.amount,
                currency: &listing.currency,
                rate: listing.rate,
            };
            row.insert(&mut tx).await?;
        }

        // Only pending moves to the given state (and any search to expired). A search
        // that went dormant or ended while its request ran keeps that state.
        let updated = sqlx::query(
            "UPDATE searches SET next_due = ?1, retry_due = 0, interval_s = ?4,
                 state = CASE WHEN state = 'ended' THEN 'ended'
                              WHEN ?2 = 'expired' THEN 'expired'
                              WHEN state = 'pending' THEN ?2
                              ELSE state END
             WHERE id = ?3",
        )
        .bind(update.next_due)
        .bind(update.state.as_str())
        .bind(snapshot.search.0)
        .bind(i64::from(update.interval_s))
        .execute(&mut *tx)
        .await
        .db()?;
        if updated.rows_affected() != 1 {
            return Err(corrupt("no such search", snapshot.search.0));
        }
        tx.commit().await.db()?;
        Ok(SnapshotId(id))
    }

    async fn history(
        &self,
        search: SearchId,
        from: i64,
        to: i64,
        resolution: Resolution,
    ) -> Result<Vec<HistoryPoint>, RepoError> {
        let rows = sqlx::query_as::<_, PointRow>(HISTORY_SQL)
            .bind(search.0)
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await
            .db()?;
        let points = rows
            .iter()
            .map(PointRow::point)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(thin(&points, resolution))
    }

    async fn history_many(
        &self,
        searches: &[SearchId],
        from: i64,
        to: i64,
        resolution: Resolution,
    ) -> Result<HashMap<SearchId, Vec<HistoryPoint>>, RepoError> {
        if check_batch(searches)? {
            return Ok(HashMap::new());
        }
        // Only `?` marks are interpolated; the ids are bound.
        let mut query =
            sqlx::query_as::<_, LatestRow>(sqlx::AssertSqlSafe(history_many_sql(searches.len())));
        for id in searches {
            query = query.bind(id.0);
        }
        let rows = query.bind(from).bind(to).fetch_all(&self.pool).await.db()?;
        let mut grouped: HashMap<SearchId, Vec<SnapshotPoint>> = HashMap::new();
        for row in &rows {
            grouped
                .entry(SearchId(row.search_id))
                .or_default()
                .push(row.point.point()?);
        }
        Ok(grouped
            .into_iter()
            .map(|(id, points)| (id, thin(&points, resolution)))
            .collect())
    }

    async fn latest_many(
        &self,
        searches: &[SearchId],
    ) -> Result<HashMap<SearchId, LatestSnapshot>, RepoError> {
        if check_batch(searches)? {
            return Ok(HashMap::new());
        }
        // Only `?` marks are interpolated; the ids are bound.
        let mut query =
            sqlx::query_as::<_, LatestWithItemRow>(sqlx::AssertSqlSafe(latest_sql(searches.len())));
        for id in searches {
            query = query.bind(id.0);
        }
        query
            .fetch_all(&self.pool)
            .await
            .db()?
            .into_iter()
            .map(|with_item| {
                let row = with_item.latest;
                let point = row.point.point()?;
                let latest = LatestSnapshot {
                    id: SnapshotId(row.point.id),
                    taken_at: point.taken_at,
                    outcome: point.outcome,
                    total: point.total,
                    median: point.median,
                    cheapest: point.cheapest,
                    base_per_divine: point.base_per_divine,
                    unconverted: to_u32("unconverted", row.point.unconverted)?,
                    cheapest_item: decode_item(with_item.cheapest_item.as_deref()),
                };
                Ok((SearchId(row.search_id), latest))
            })
            .collect()
    }

    async fn latest_listings(&self, search: SearchId) -> Result<Vec<StoredListing>, RepoError> {
        // The one read of listings, and it never joins `sellers`.
        sqlx::query_as::<_, ListingRow>(
            "SELECT sl.rank, li.listing_id, li.listed_at, sl.amount, sl.currency, sl.rate, li.item
             FROM snapshot_listings sl JOIN listings li ON li.id = sl.listing_ref
             WHERE sl.snapshot_id = (SELECT id FROM snapshots WHERE search_id = ?
                                     ORDER BY taken_at DESC LIMIT 1)
             ORDER BY sl.rank",
        )
        .bind(search.0)
        .fetch_all(&self.pool)
        .await
        .db()?
        .into_iter()
        .map(ListingRow::stored)
        .collect()
    }

    async fn unpriced(&self, since: i64, limit: u32) -> Result<Vec<UnpricedSnapshot>, RepoError> {
        let rows = sqlx::query_as::<_, UnpricedRow>(UNPRICED_SQL)
            .bind(since)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await
            .db()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            // One unreadable row must not stall the ones behind it.
            match self.unpriced_one(row).await {
                Ok(snapshot) => out.push(snapshot),
                Err(error) => tracing::error!(%error, "a no_rates snapshot can't be read; skipped"),
            }
        }
        Ok(out)
    }

    async fn fill(&self, id: SnapshotId, filled: &FilledSnapshot) -> Result<bool, RepoError> {
        let mut tx = self.pool.begin().await.db()?;
        let updated = sqlx::query(
            "UPDATE snapshots SET outcome = 'priced', median = ?, cheapest = ?,
                 base_per_divine = ?, unconverted = ?
             WHERE id = ? AND outcome = 'no_rates'",
        )
        .bind(filled.median)
        .bind(filled.cheapest)
        .bind(filled.base_per_divine)
        .bind(i64::from(filled.unconverted))
        .bind(id.0)
        .execute(&mut *tx)
        .await
        .db()?;
        if updated.rows_affected() == 0 {
            return Ok(false);
        }
        let old: Vec<(i64, i64, f64, String)> = sqlx::query_as(
            "SELECT rank, listing_ref, amount, currency FROM snapshot_listings WHERE snapshot_id = ?",
        )
        .bind(id.0)
        .fetch_all(&mut *tx)
        .await
        .db()?;
        sqlx::query("DELETE FROM snapshot_listings WHERE snapshot_id = ?")
            .bind(id.0)
            .execute(&mut *tx)
            .await
            .db()?;
        for (index, (old_rank, rate)) in filled.listings.iter().enumerate() {
            let Some((_, listing_ref, amount, currency)) =
                old.iter().find(|(rank, ..)| *rank == i64::from(*old_rank))
            else {
                return Err(corrupt("no such listing rank", old_rank));
            };
            let row = SnapshotListing {
                snapshot_id: id.0,
                rank: index + 1,
                listing_ref: *listing_ref,
                amount: *amount,
                currency,
                rate: *rate,
            };
            row.insert(&mut tx).await?;
        }
        tx.commit().await.db()?;
        Ok(true)
    }
}
