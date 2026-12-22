use async_trait::async_trait;

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

use super::RepoError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeagueRecord {
    pub realm: Realm,
    pub league: League,
    pub first_seen: i64,
    /// `None` while the league runs.
    pub ended_at: Option<i64>,
    pub archived_at: Option<i64>,
    /// Last time the trade site's league list had it.
    pub last_listed: Option<i64>,
}

#[async_trait]
pub trait LeagueRepository: Send + Sync {
    /// The league, created with `first_seen = now` if it is new.
    async fn ensure(
        &self,
        realm: Realm,
        league: &League,
        now: i64,
    ) -> Result<LeagueRecord, RepoError>;

    async fn find(&self, realm: Realm, league: &League) -> Result<Option<LeagueRecord>, RepoError>;

    /// Every league, oldest first.
    async fn list(&self) -> Result<Vec<LeagueRecord>, RepoError>;

    /// Create each league if new and note that the trade site lists it now.
    async fn note_listed(
        &self,
        realm: Realm,
        leagues: &[League],
        now: i64,
    ) -> Result<(), RepoError>;

    /// Record that the league ended and move its searches that are still
    /// refreshed or waiting (pending, active, dormant) to `ended`, in one
    /// transaction. Does nothing to a league already ended.
    async fn mark_ended(&self, realm: Realm, league: &League, at: i64) -> Result<(), RepoError>;
}
