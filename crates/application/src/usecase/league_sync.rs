//! The league list (ADR 0001's lifecycle, simple version): leagues the trade site
//! lists are known; one it stops listing for long enough has ended.

use std::collections::HashSet;
use std::sync::Arc;

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::league_repo::LeagueRepository;
use crate::port::league_source::{CurrentLeagues, TradeLeagues};

pub struct LeagueSync {
    trade: Arc<dyn TradeLeagues>,
    scout: Arc<dyn CurrentLeagues>,
    leagues: Arc<dyn LeagueRepository>,
    clock: Arc<dyn Clock>,
    /// Seconds a league may be missing from the trade list before it counts as ended.
    end_after_s: i64,
}

impl LeagueSync {
    #[must_use]
    pub fn new(
        trade: Arc<dyn TradeLeagues>,
        scout: Arc<dyn CurrentLeagues>,
        leagues: Arc<dyn LeagueRepository>,
        clock: Arc<dyn Clock>,
        end_after_s: i64,
    ) -> Self {
        Self {
            trade,
            scout,
            leagues,
            clock,
            end_after_s,
        }
    }

    /// Both realms. A realm whose list can't be read is left alone.
    ///
    /// # Errors
    ///
    /// The first repository error.
    pub async fn run(&self) -> Result<Vec<(Realm, League)>, RepoError> {
        let mut ended = Vec::new();
        for realm in Realm::ALL {
            ended.extend(self.sync(realm).await?.into_iter().map(|l| (realm, l)));
        }
        Ok(ended)
    }

    async fn sync(&self, realm: Realm) -> Result<Vec<League>, RepoError> {
        let names = match self.trade.leagues(realm).await {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(realm = realm.as_str(), %error, "league list unavailable");
                return Ok(Vec::new());
            }
        };
        let mut seen = HashSet::new();
        let listed: Vec<League> = names
            .iter()
            .filter_map(|n| League::new(n).ok())
            .filter(|l| seen.insert(l.clone()))
            .collect();
        // A list with nothing in it is a failure, not every league ending at once.
        if listed.is_empty() {
            tracing::warn!(realm = realm.as_str(), "the trade site listed no leagues");
            return Ok(Vec::new());
        }
        let now = self.clock.now();
        self.leagues.note_listed(realm, &listed, now).await?;

        let current: HashSet<String> = match self.scout.current_leagues(realm).await {
            Ok(names) => names.into_iter().collect(),
            // Without the cross-check a league isn't ended: it is only a missing entry.
            Err(error) => {
                tracing::warn!(realm = realm.as_str(), %error, "rate source league list unavailable; ending nothing");
                return Ok(Vec::new());
            }
        };
        let mut ended = Vec::new();
        for record in self.leagues.list().await? {
            if record.realm != realm
                || record.ended_at.is_some()
                || record.league.is_permanent()
                || seen.contains(&record.league)
            {
                continue;
            }
            let last = record.last_listed.unwrap_or(record.first_seen);
            if now.saturating_sub(last) < self.end_after_s {
                continue;
            }
            if current.contains(record.league.as_str()) {
                tracing::warn!(league = %record.league, "not listed by the trade site but current at the rate source; keeping it");
                continue;
            }
            self.leagues.mark_ended(realm, &record.league, now).await?;
            tracing::info!(realm = realm.as_str(), league = %record.league, "league ended");
            ended.push(record.league);
        }
        Ok(ended)
    }
}
