//! In-memory stand-ins for the outbound ports, for tests here and in the adapter crate.
//! Nothing here touches the network.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;

use poe_trade_tracker_domain::items::ItemList;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::{PUBLIC_ID_BYTES, Search};
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::snapshot::{HistoryPoint, Resolution};
use poe_trade_tracker_domain::state::SearchState;
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

use crate::port::RepoError;
use crate::port::budget::TradeBudget;
use crate::port::clock::Clock;
use crate::port::demand::{ClientKey, DemandRecorder};
use crate::port::items::TradeItems;
use crate::port::league_repo::{LeagueRecord, LeagueRepository};
use crate::port::league_source::{CurrentLeagues, TradeLeagues};
use crate::port::rate_source::{RateError, RateSource};
use crate::port::search_repo::{
    BrowseSort, Cursor, Demand, DueSearch, Page, Registration, SearchId, SearchRecord,
    SearchRepository, TierBand,
};
use crate::port::snapshot_repo::{
    FilledSnapshot, LatestSnapshot, SearchUpdate, SnapshotId, SnapshotRepository, SnapshotToStore,
    StoredListing, UnpricedSnapshot,
};
use crate::port::status::{TradeState, TradeStatus};
use crate::port::trade_search::{
    SearchListings, TradeError, TradeListing, TradePriority, TradeSearch,
};
use crate::usecase::pricing::{PriceSearch, PricedSnapshot, PricingError};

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

/// Answers each call with the next queued result (an error once none is left), and counts
/// the calls.
#[derive(Default)]
pub struct StubTradeItems {
    answers: Mutex<VecDeque<Result<ItemList, TradeError>>>,
    pub calls: Mutex<Vec<Realm>>,
}

impl StubTradeItems {
    #[must_use]
    pub fn answering(answers: impl IntoIterator<Item = Result<ItemList, TradeError>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            calls: Mutex::default(),
        }
    }
}

#[async_trait]
impl TradeItems for StubTradeItems {
    async fn items(&self, realm: Realm) -> Result<Arc<ItemList>, TradeError> {
        lock(&self.calls).push(realm);
        lock(&self.answers)
            .pop_front()
            .unwrap_or_else(|| Err(TradeError::Unavailable("no answer queued".into())))
            .map(Arc::new)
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

/// Remembers what was appended; only `latest_many` reads it back.
#[derive(Default)]
pub struct MemSnapshots {
    pub appended: Mutex<Vec<(SnapshotToStore, SearchUpdate)>>,
    /// What `unpriced` returns.
    pub unpriced: Mutex<Vec<UnpricedSnapshot>>,
    pub filled: Mutex<Vec<(SnapshotId, FilledSnapshot)>>,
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

    async fn history_many(
        &self,
        _searches: &[SearchId],
        _from: i64,
        _to: i64,
        _resolution: Resolution,
    ) -> Result<HashMap<SearchId, Vec<HistoryPoint>>, RepoError> {
        Ok(HashMap::new())
    }

    /// Only what was appended, and only the time and outcome of it.
    async fn latest_many(
        &self,
        searches: &[SearchId],
    ) -> Result<HashMap<SearchId, LatestSnapshot>, RepoError> {
        let mut latest: HashMap<SearchId, LatestSnapshot> = HashMap::new();
        for (snapshot, _) in lock(&self.appended).iter() {
            if !searches.contains(&snapshot.search) {
                continue;
            }
            if latest
                .get(&snapshot.search)
                .is_none_or(|l| l.taken_at < snapshot.taken_at)
            {
                latest.insert(
                    snapshot.search,
                    LatestSnapshot {
                        id: SnapshotId(0),
                        taken_at: snapshot.taken_at,
                        outcome: snapshot.outcome,
                        total: snapshot.total,
                        median: snapshot.median,
                        cheapest: snapshot.cheapest,
                        base_per_divine: snapshot.base_per_divine,
                        unconverted: snapshot.unconverted,
                        cheapest_item: None,
                    },
                );
            }
        }
        Ok(latest)
    }

    async fn latest_listings(&self, _search: SearchId) -> Result<Vec<StoredListing>, RepoError> {
        Ok(Vec::new())
    }

    async fn unpriced(&self, since: i64, limit: u32) -> Result<Vec<UnpricedSnapshot>, RepoError> {
        let filled = lock(&self.filled);
        Ok(lock(&self.unpriced)
            .iter()
            .filter(|s| s.taken_at >= since && !filled.iter().any(|(id, _)| *id == s.id))
            .take(limit as usize)
            .cloned()
            .collect())
    }

    async fn fill(&self, id: SnapshotId, filled: &FilledSnapshot) -> Result<bool, RepoError> {
        lock(&self.filled).push((id, filled.clone()));
        Ok(true)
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
        item: None,
    }
}

/// Remembers the views it was told about.
#[derive(Default)]
pub struct RecordingDemand {
    pub views: Mutex<Vec<(SearchId, ClientKey)>>,
    pub keepalives: Mutex<Vec<SearchId>>,
}

impl DemandRecorder for RecordingDemand {
    fn record_view(&self, search: SearchId, client: ClientKey) {
        lock(&self.views).push((search, client));
    }

    fn record_keepalive(&self, search: SearchId) {
        lock(&self.keepalives).push(search);
    }
}

/// A budget that says what it is told.
pub struct FixedBudget(pub Mutex<Option<f64>>);

impl FixedBudget {
    #[must_use]
    pub fn of(per_hour: f64) -> Self {
        Self(Mutex::new(Some(per_hour)))
    }
}

impl TradeBudget for FixedBudget {
    fn sustained_searches_per_hour(&self) -> Option<f64> {
        *lock(&self.0)
    }
}

/// A trade client that reports what it is given.
pub struct FixedTradeStatus(pub TradeState);

impl TradeStatus for FixedTradeStatus {
    fn trade_status(&self) -> TradeState {
        self.0
    }
}

/// Searches in memory, for the scheduler: only what it reads and writes is modelled.
#[derive(Default)]
pub struct MemSearches {
    pub rows: Mutex<Vec<DueSearch>>,
    pub dormant: Mutex<Vec<SearchId>>,
    /// Rows `next_due` skipped as unreadable, to test short pages: the first `n`
    /// calls return nothing and move one row on.
    pub hidden_pages: Mutex<usize>,
    /// What `record_demand` was given: the day and each search's count.
    pub demand: Mutex<Vec<DemandCall>>,
    /// What `record_touches` was given, one call per entry.
    pub touches: Mutex<Vec<Vec<SearchId>>>,
    /// The bands and searches each `pull_forward` was given.
    pub pulls: Mutex<Vec<(Vec<TierBand>, Vec<SearchId>)>>,
    /// Makes `record_touches` fail.
    pub fail_touches: Mutex<bool>,
    /// The next `n` calls of `pull_forward` fail.
    pub fail_pulls: Mutex<usize>,
    /// Makes `record_demand` fail.
    pub fail_demand: Mutex<bool>,
}

pub type DemandCall = (i64, Vec<(i64, u32)>);

impl MemSearches {
    pub fn add(&self, search: DueSearch) {
        lock(&self.rows).push(search);
    }

    #[must_use]
    pub fn get(&self, id: SearchId) -> Option<DueSearch> {
        lock(&self.rows).iter().find(|r| r.id == id).cloned()
    }
}

#[async_trait]
impl SearchRepository for MemSearches {
    async fn register(
        &self,
        _search: &Search,
        _interval_s: u32,
        _now: i64,
    ) -> Result<Registration, RepoError> {
        Err(RepoError::Invalid("not modelled".into()))
    }

    async fn register_many(
        &self,
        _searches: &[Search],
        _interval_s: u32,
        _now: i64,
    ) -> Result<Vec<Registration>, RepoError> {
        Err(RepoError::Invalid("not modelled".into()))
    }

    async fn find(
        &self,
        _public_id: &[u8; PUBLIC_ID_BYTES],
    ) -> Result<Option<SearchRecord>, RepoError> {
        Ok(None)
    }

    async fn find_many(
        &self,
        _public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<std::collections::HashMap<[u8; PUBLIC_ID_BYTES], SearchRecord>, RepoError> {
        Ok(std::collections::HashMap::new())
    }

    async fn next_due(&self, now: i64, limit: u32) -> Result<Vec<DueSearch>, RepoError> {
        {
            let mut hidden = lock(&self.hidden_pages);
            if *hidden > 0 {
                *hidden -= 1;
                return Ok(Vec::new());
            }
        }
        let mut due: Vec<DueSearch> = lock(&self.rows)
            .iter()
            .filter(|r| {
                matches!(r.state, SearchState::Pending | SearchState::Active) && r.next_due <= now
            })
            .cloned()
            .collect();
        due.sort_by_key(|r| r.next_due);
        due.truncate(limit as usize);
        Ok(due)
    }

    async fn browse(
        &self,
        _realm: Realm,
        _league: &League,
        _sort: BrowseSort,
        _after: Option<Cursor>,
        _limit: u32,
    ) -> Result<Page<SearchRecord>, RepoError> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }

    async fn record_demand(&self, day: i64, demand: &[Demand], _now: i64) -> Result<(), RepoError> {
        if *lock(&self.fail_demand) {
            return Err(RepoError::Database("locked".into()));
        }
        lock(&self.demand).push((
            day,
            demand.iter().map(|d| (d.search.0, d.clients)).collect(),
        ));
        Ok(())
    }

    async fn record_touches(&self, searches: &[SearchId], _now: i64) -> Result<(), RepoError> {
        if *lock(&self.fail_touches) {
            return Err(RepoError::Database("locked".into()));
        }
        lock(&self.touches).push(searches.to_vec());
        Ok(())
    }

    async fn pull_forward(
        &self,
        bands: &[TierBand],
        searches: &[SearchId],
    ) -> Result<(), RepoError> {
        {
            let mut failures = lock(&self.fail_pulls);
            if *failures > 0 {
                *failures -= 1;
                return Err(RepoError::Database("busy".into()));
            }
        }
        lock(&self.pulls).push((bands.to_vec(), searches.to_vec()));
        Ok(())
    }

    async fn ids_of(
        &self,
        public_ids: &[[u8; PUBLIC_ID_BYTES]],
    ) -> Result<std::collections::HashMap<[u8; PUBLIC_ID_BYTES], SearchId>, RepoError> {
        Ok(lock(&self.rows)
            .iter()
            .map(|r| (r.search.public_id(), r.id))
            .filter(|(public, _)| public_ids.contains(public))
            .collect())
    }

    async fn active_scores(&self) -> Result<Vec<i64>, RepoError> {
        Ok(lock(&self.rows)
            .iter()
            .filter(|r| matches!(r.state, SearchState::Pending | SearchState::Active))
            .map(|r| r.demand_score)
            .collect())
    }

    async fn defer(&self, id: SearchId, next_due: i64) -> Result<(), RepoError> {
        if let Some(r) = lock(&self.rows).iter_mut().find(|r| r.id == id) {
            r.next_due = next_due;
        }
        Ok(())
    }

    async fn set_dormant(&self, id: SearchId) -> Result<(), RepoError> {
        if let Some(r) = lock(&self.rows).iter_mut().find(|r| r.id == id) {
            r.state = SearchState::Dormant;
        }
        lock(&self.dormant).push(id);
        Ok(())
    }
}

/// A [`PriceSearch`] that moves the search's `next_due` like the real one, and notes
/// each call's interval, priority and time. Answers from a script first.
pub struct RecordingPricing {
    pub searches: Arc<MemSearches>,
    pub clock: Arc<dyn Clock>,
    pub script: Mutex<VecDeque<Result<(), PricingError>>>,
    pub calls: Mutex<Vec<(SearchId, u32, TradePriority, i64)>>,
}

impl RecordingPricing {
    #[must_use]
    pub fn new(searches: Arc<MemSearches>, clock: Arc<dyn Clock>) -> Self {
        Self {
            searches,
            clock,
            script: Mutex::default(),
            calls: Mutex::default(),
        }
    }
}

#[async_trait]
impl PriceSearch for RecordingPricing {
    async fn price(
        &self,
        target: &DueSearch,
        priority: TradePriority,
    ) -> Result<PricedSnapshot, PricingError> {
        let now = self.clock.now();
        lock(&self.calls).push((target.id, target.interval_s, priority, now));
        if let Some(Err(error)) = lock(&self.script).pop_front() {
            return Err(error);
        }
        let _ = self
            .searches
            .defer(target.id, now + i64::from(target.interval_s))
            .await;
        Ok(PricedSnapshot {
            id: SnapshotId(1),
            outcome: Outcome::Priced,
            total: 1,
            median: Some(1.0),
            cheapest: Some(1.0),
        })
    }
}

/// League lists from fixed answers.
#[derive(Default)]
pub struct StubLeagues {
    pub trade: Mutex<HashMap<Realm, Result<Vec<String>, TradeError>>>,
    pub scout: Mutex<HashMap<Realm, Vec<String>>>,
    /// Makes the rate source's list fail.
    pub scout_down: Mutex<bool>,
}

impl StubLeagues {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl TradeLeagues for StubLeagues {
    async fn leagues(&self, realm: Realm) -> Result<Vec<String>, TradeError> {
        lock(&self.trade)
            .get(&realm)
            .cloned()
            .unwrap_or_else(|| Err(TradeError::Unavailable("no list".into())))
    }
}

#[async_trait]
impl CurrentLeagues for StubLeagues {
    async fn current_leagues(&self, realm: Realm) -> Result<Vec<String>, RateError> {
        if *lock(&self.scout_down) {
            return Err(RateError::Unavailable("down".into()));
        }
        Ok(lock(&self.scout).get(&realm).cloned().unwrap_or_default())
    }
}

/// Leagues in memory, with what `mark_ended` was told.
#[derive(Default)]
pub struct MemLeagues {
    pub rows: Mutex<Vec<LeagueRecord>>,
}

#[async_trait]
impl LeagueRepository for MemLeagues {
    async fn ensure(
        &self,
        realm: Realm,
        league: &League,
        now: i64,
    ) -> Result<LeagueRecord, RepoError> {
        let mut rows = lock(&self.rows);
        if let Some(r) = rows
            .iter()
            .find(|r| r.realm == realm && r.league == *league)
        {
            return Ok(r.clone());
        }
        let record = LeagueRecord {
            realm,
            league: league.clone(),
            first_seen: now,
            ended_at: None,
            archived_at: None,
            last_listed: None,
        };
        rows.push(record.clone());
        Ok(record)
    }

    async fn find(&self, realm: Realm, league: &League) -> Result<Option<LeagueRecord>, RepoError> {
        Ok(lock(&self.rows)
            .iter()
            .find(|r| r.realm == realm && r.league == *league)
            .cloned())
    }

    async fn list(&self) -> Result<Vec<LeagueRecord>, RepoError> {
        Ok(lock(&self.rows).clone())
    }

    async fn note_listed(
        &self,
        realm: Realm,
        leagues: &[League],
        now: i64,
    ) -> Result<(), RepoError> {
        for league in leagues {
            self.ensure(realm, league, now).await?;
            if let Some(r) = lock(&self.rows)
                .iter_mut()
                .find(|r| r.realm == realm && r.league == *league)
            {
                r.last_listed = Some(now);
            }
        }
        Ok(())
    }

    async fn mark_ended(&self, realm: Realm, league: &League, at: i64) -> Result<(), RepoError> {
        if let Some(r) = lock(&self.rows)
            .iter_mut()
            .find(|r| r.realm == realm && r.league == *league && r.ended_at.is_none())
        {
            r.ended_at = Some(at);
        }
        Ok(())
    }
}
