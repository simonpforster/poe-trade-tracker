//! In-memory stand-ins for the outbound ports, for tests here and in the adapter crate.
//! Nothing here touches the network.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;

use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::{HistoryPoint, Resolution};
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::demand::{ClientKey, DemandRecorder};
use crate::port::rate_source::{RateError, RateSource};
use crate::port::search_repo::SearchId;
use crate::port::snapshot_repo::{
    LatestSnapshot, SearchUpdate, SnapshotId, SnapshotRepository, SnapshotToStore, StoredListing,
};
use crate::port::trade_search::{
    SearchListings, TradeError, TradeListing, TradePriority, TradeSearch,
};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct FixedClock(AtomicI64);

impl FixedClock {
    #[must_use]
    pub fn at(now: i64) -> Self {
        Self(AtomicI64::new(now))
    }

    pub fn set(&self, now: i64) {
        self.0.store(now, Ordering::Relaxed);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Answers each call with the next queued result, and remembers the priorities it saw.
#[derive(Default)]
pub struct StubTradeSearch {
    answers: Mutex<VecDeque<Result<SearchListings, TradeError>>>,
    pub priorities: Mutex<Vec<TradePriority>>,
}

impl StubTradeSearch {
    #[must_use]
    pub fn answering(
        answers: impl IntoIterator<Item = Result<SearchListings, TradeError>>,
    ) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            priorities: Mutex::default(),
        }
    }
}

#[async_trait]
impl TradeSearch for StubTradeSearch {
    async fn listings(
        &self,
        _search: &Search,
        priority: TradePriority,
    ) -> Result<SearchListings, TradeError> {
        lock(&self.priorities).push(priority);
        lock(&self.answers)
            .pop_front()
            .unwrap_or_else(|| Err(TradeError::Unavailable("no answer queued".into())))
    }
}

/// One fixed answer for every league.
pub struct StubRateSource(pub Result<RateTable, RateError>);

impl StubRateSource {
    /// Divine at `per_divine` of the base currency, plus `others`.
    ///
    /// # Panics
    ///
    /// Never for valid rates: a divine rate is always given.
    #[must_use]
    pub fn with(realm: Realm, per_divine: f64, others: &[(&str, f64)]) -> Self {
        let rates = others
            .iter()
            .filter_map(|(id, rate)| Some((CurrencyId::new(id)?, *rate)))
            .chain([(CurrencyId::divine(), per_divine)]);
        Self(Ok(
            RateTable::new(&realm.base_currency(), rates).expect("a divine rate is given")
        ))
    }
}

#[async_trait]
impl RateSource for StubRateSource {
    async fn current(&self, _realm: Realm, _league: &str) -> Result<RateTable, RateError> {
        self.0.clone()
    }

    async fn at(
        &self,
        _realm: Realm,
        _league: &str,
        _currencies: &[CurrencyId],
        _time: SystemTime,
    ) -> Result<Option<RateTable>, RateError> {
        self.0.clone().map(Some)
    }
}

/// Remembers what was appended; reads are not modelled.
#[derive(Default)]
pub struct MemSnapshots {
    pub appended: Mutex<Vec<(SnapshotToStore, SearchUpdate)>>,
}

#[async_trait]
impl SnapshotRepository for MemSnapshots {
    async fn append(
        &self,
        snapshot: &SnapshotToStore,
        update: SearchUpdate,
    ) -> Result<SnapshotId, RepoError> {
        let mut appended = lock(&self.appended);
        appended.push((snapshot.clone(), update));
        Ok(SnapshotId(
            i64::try_from(appended.len()).unwrap_or(i64::MAX),
        ))
    }

    async fn history(
        &self,
        _search: SearchId,
        _from: i64,
        _to: i64,
        _resolution: Resolution,
    ) -> Result<Vec<HistoryPoint>, RepoError> {
        Ok(Vec::new())
    }

    async fn latest_many(
        &self,
        _searches: &[SearchId],
    ) -> Result<HashMap<SearchId, LatestSnapshot>, RepoError> {
        Ok(HashMap::new())
    }

    async fn latest_listings(&self, _search: SearchId) -> Result<Vec<StoredListing>, RepoError> {
        Ok(Vec::new())
    }
}

/// A listing at `amount` of `currency`, from seller `seller`.
#[must_use]
pub fn listing(id: &str, amount: f64, currency: &str, seller: &str) -> TradeListing {
    TradeListing {
        listing_id: id.into(),
        amount,
        currency: currency.into(),
        indexed_at: Some(1_000),
        seller: Some(seller.into()),
    }
}

/// Remembers the views it was told about.
#[derive(Default)]
pub struct RecordingDemand {
    pub views: Mutex<Vec<(SearchId, ClientKey)>>,
}

impl DemandRecorder for RecordingDemand {
    fn record_view(&self, search: SearchId, client: ClientKey) {
        lock(&self.views).push((search, client));
    }
}
