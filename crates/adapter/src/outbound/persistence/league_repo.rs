use async_trait::async_trait;
use sqlx::{SqliteConnection, SqlitePool};

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_application::port::league_repo::{LeagueRecord, LeagueRepository};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

use super::{corrupt, db_err};

pub struct SqliteLeagueRepository {
    pool: SqlitePool,
}

impl SqliteLeagueRepository {
    #[must_use]
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct LeagueRow {
    pub id: i64,
    pub realm: String,
    pub name: String,
    pub first_seen: i64,
    pub ended_at: Option<i64>,
    pub archived_at: Option<i64>,
    pub last_listed: Option<i64>,
}

impl LeagueRow {
    fn into_record(self) -> Result<LeagueRecord, RepoError> {
        Ok(LeagueRecord {
            realm: Realm::parse(&self.realm).ok_or_else(|| corrupt("realm", &self.realm))?,
            league: League::new(&self.name).map_err(|_| corrupt("league", &self.name))?,
            first_seen: self.first_seen,
            ended_at: self.ended_at,
            archived_at: self.archived_at,
            last_listed: self.last_listed,
        })
    }
}

/// Create the league if it is new, and read it back.
pub(super) async fn ensure(
    conn: &mut SqliteConnection,
    realm: Realm,
    league: &League,
    now: i64,
) -> Result<LeagueRow, sqlx::Error> {
    sqlx::query(
        "INSERT INTO leagues (realm, name, first_seen) VALUES (?, ?, ?)
         ON CONFLICT (realm, name) DO NOTHING",
    )
    .bind(realm.as_str())
    .bind(league.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    sqlx::query_as("SELECT id, realm, name, first_seen, ended_at, archived_at, last_listed FROM leagues WHERE realm = ? AND name = ?")
        .bind(realm.as_str())
        .bind(league.as_str())
        .fetch_one(&mut *conn)
        .await
}

#[async_trait]
impl LeagueRepository for SqliteLeagueRepository {
    async fn ensure(
        &self,
        realm: Realm,
        league: &League,
        now: i64,
    ) -> Result<LeagueRecord, RepoError> {
        let mut conn = self.pool.acquire().await.map_err(|e| db_err(&e))?;
        ensure(&mut conn, realm, league, now)
            .await
            .map_err(|e| db_err(&e))?
            .into_record()
    }

    async fn find(&self, realm: Realm, league: &League) -> Result<Option<LeagueRecord>, RepoError> {
        sqlx::query_as::<_, LeagueRow>(
            "SELECT id, realm, name, first_seen, ended_at, archived_at, last_listed
             FROM leagues WHERE realm = ? AND name = ?",
        )
        .bind(realm.as_str())
        .bind(league.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| db_err(&e))?
        .map(LeagueRow::into_record)
        .transpose()
    }

    async fn list(&self) -> Result<Vec<LeagueRecord>, RepoError> {
        sqlx::query_as::<_, LeagueRow>(
            "SELECT id, realm, name, first_seen, ended_at, archived_at, last_listed
             FROM leagues ORDER BY first_seen, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| db_err(&e))?
        .into_iter()
        .map(LeagueRow::into_record)
        .collect()
    }

    async fn note_listed(
        &self,
        realm: Realm,
        leagues: &[League],
        now: i64,
    ) -> Result<(), RepoError> {
        let mut tx = self.pool.begin().await.map_err(|e| db_err(&e))?;
        for league in leagues {
            ensure(&mut tx, realm, league, now)
                .await
                .map_err(|e| db_err(&e))?;
            sqlx::query("UPDATE leagues SET last_listed = ? WHERE realm = ? AND name = ?")
                .bind(now)
                .bind(realm.as_str())
                .bind(league.as_str())
                .execute(&mut *tx)
                .await
                .map_err(|e| db_err(&e))?;
        }
        tx.commit().await.map_err(|e| db_err(&e))
    }

    async fn mark_ended(&self, realm: Realm, league: &League, at: i64) -> Result<(), RepoError> {
        let mut tx = self.pool.begin().await.map_err(|e| db_err(&e))?;
        let ended = sqlx::query(
            "UPDATE leagues SET ended_at = ? WHERE realm = ? AND name = ? AND ended_at IS NULL",
        )
        .bind(at)
        .bind(realm.as_str())
        .bind(league.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| db_err(&e))?;
        if ended.rows_affected() > 0 {
            sqlx::query(
                "UPDATE searches SET state = 'ended'
                 WHERE state IN ('pending', 'active', 'dormant')
                   AND league_id = (SELECT id FROM leagues WHERE realm = ? AND name = ?)",
            )
            .bind(realm.as_str())
            .bind(league.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|e| db_err(&e))?;
        }
        tx.commit().await.map_err(|e| db_err(&e))
    }
}
