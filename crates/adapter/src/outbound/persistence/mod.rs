//! `SQLite` repositories (ADR 0002). No sqlx type leaves this module.

mod league_repo;
mod search_repo;
mod snapshot_repo;

#[cfg(test)]
mod plan_tests;

pub use league_repo::SqliteLeagueRepository;
pub use search_repo::SqliteSearchRepository;
pub use snapshot_repo::SqliteSnapshotRepository;

use poe_trade_tracker_application::port::RepoError;

pub(crate) fn db_err(e: &sqlx::Error) -> RepoError {
    RepoError::Database(e.to_string())
}

pub(crate) fn corrupt(what: &str, value: impl std::fmt::Display) -> RepoError {
    RepoError::Corrupt(format!("{what}: {value}"))
}

pub(crate) fn to_u32(what: &str, value: i64) -> Result<u32, RepoError> {
    u32::try_from(value).map_err(|_| corrupt(what, value))
}
