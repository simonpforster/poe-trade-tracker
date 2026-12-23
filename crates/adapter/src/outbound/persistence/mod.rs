//! `SQLite` repositories (ADR 0002). No sqlx type leaves this module.

mod league_repo;
mod search_repo;
mod snapshot_repo;

#[cfg(test)]
mod plan_tests;

pub use league_repo::SqliteLeagueRepository;
pub use search_repo::SqliteSearchRepository;
pub use snapshot_repo::SqliteSnapshotRepository;
#[cfg(test)]
pub(crate) use snapshot_repo::{decode_item, encode_item};

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

/// `.db()` turns a driver error into a [`RepoError`].
pub(crate) trait DbResult<T> {
    fn db(self) -> Result<T, RepoError>;
}

impl<T> DbResult<T> for Result<T, sqlx::Error> {
    fn db(self) -> Result<T, RepoError> {
        self.map_err(|e| database_error(&e))
    }
}

pub(crate) fn database_error(e: &sqlx::Error) -> RepoError {
    RepoError::Database(e.to_string())
}

pub(crate) fn corrupt(what: &str, value: impl std::fmt::Display) -> RepoError {
    RepoError::Corrupt(format!("{what}: {value}"))
}

/// A stored realm and league name, as read back from a join with `leagues`.
pub(crate) fn realm_and_league(realm: &str, name: &str) -> Result<(Realm, League), RepoError> {
    Ok((
        Realm::parse(realm).ok_or_else(|| corrupt("realm", realm))?,
        League::new(name).map_err(|_| corrupt("league", name))?,
    ))
}

pub(crate) fn to_u32(what: &str, value: i64) -> Result<u32, RepoError> {
    u32::try_from(value).map_err(|_| corrupt(what, value))
}
