pub mod budget;
pub mod clock;
pub mod demand;
pub mod items;
pub mod league_repo;
pub mod league_source;
pub mod rate_source;
pub mod search_repo;
pub mod snapshot_repo;
pub mod status;
pub mod trade_search;

/// Why a repository call failed. No SQL or driver type crosses the port.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepoError {
    #[error("database error: {0}")]
    Database(String),
    /// A stored value the code can't read back (an unknown outcome, a query
    /// that no longer hashes to its id).
    #[error("stored data is unreadable: {0}")]
    Corrupt(String),
    /// A snapshot of this search at this second is already stored.
    #[error("duplicate: {0}")]
    Duplicate(String),
    /// The call itself is wrong (a batch over its cap).
    #[error("invalid request: {0}")]
    Invalid(String),
}
