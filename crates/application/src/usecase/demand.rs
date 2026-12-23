//! Views, counted per client-day in memory and flushed in batches (ADR 0002, 0003).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, PoisonError};

use crate::port::RepoError;
use crate::port::budget::TradeBudget;
use crate::port::clock::Clock;
use crate::port::demand::{ClientKey, DemandRecorder};
use crate::port::search_repo::{Demand, SearchId, SearchRepository, TierBand};
use crate::usecase::scheduler::{
    FASTER_TIERS, scheduled_per_hour, stretch_factor, stretched_interval_s,
};

/// Distinct clients remembered per search and day. A restart loses them: undercounting
/// is acceptable.
pub const MAX_CLIENTS_PER_SEARCH: usize = 1_000;
const DAY_S: i64 = 86_400;

#[derive(Default)]
struct Entry {
    /// Truncated hashes: the addresses themselves aren't kept.
    clients: HashSet<u64>,
    flushed: usize,
    /// A service token vouched for the search since the last flush (a delegated view or a
    /// keepalive).
    touched: bool,
}

/// The [`DemandRecorder`]: counts distinct clients per search and UTC day.
pub struct DemandCounter {
    clock: Arc<dyn Clock>,
    hasher: RandomState,
    days: Mutex<BTreeMap<i64, HashMap<SearchId, Entry>>>,
}

impl DemandCounter {
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            hasher: RandomState::new(),
            days: Mutex::new(BTreeMap::new()),
        }
    }

    fn days(&self) -> std::sync::MutexGuard<'_, BTreeMap<i64, HashMap<SearchId, Entry>>> {
        self.days.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts that grew since the last call, per day, marked as flushed. Give them back
    /// with [`Self::restore`] if writing them failed.
    pub fn take_changes(&self) -> Vec<(i64, Vec<Demand>)> {
        let mut out = Vec::new();
        for (day, searches) in self.days().iter_mut() {
            let changed: Vec<Demand> = searches
                .iter_mut()
                .filter(|(_, e)| e.clients.len() > e.flushed)
                .map(|(id, e)| {
                    e.flushed = e.clients.len();
                    Demand {
                        search: *id,
                        clients: u32::try_from(e.clients.len()).unwrap_or(u32::MAX),
                    }
                })
                .collect();
            if !changed.is_empty() {
                out.push((*day, changed));
            }
        }
        out
    }

    /// The searches a service token vouched for since the last call, to be written with
    /// [`SearchRepository::record_touches`]; [`Self::restore_touches`] gives them back.
    pub fn take_touches(&self) -> Vec<(i64, SearchId)> {
        let mut out = Vec::new();
        for (day, searches) in self.days().iter_mut() {
            for (id, entry) in searches.iter_mut().filter(|(_, e)| e.touched) {
                entry.touched = false;
                out.push((*day, *id));
            }
        }
        out
    }

    pub fn restore_touches(&self, touches: &[(i64, SearchId)]) {
        let mut days = self.days();
        for (day, id) in touches {
            if let Some(entry) = days.get_mut(day).and_then(|s| s.get_mut(id)) {
                entry.touched = true;
            }
        }
    }

    pub fn restore(&self, day: i64, demand: &[Demand]) {
        if let Some(searches) = self.days().get_mut(&day) {
            for d in demand {
                if let Some(entry) = searches.get_mut(&d.search) {
                    entry.flushed = 0;
                }
            }
        }
    }

    /// Forget days before `today` once everything is flushed (call after a clean flush).
    pub fn prune(&self, today: i64) {
        self.days().retain(|day, _| *day >= today);
    }
}

impl DemandRecorder for DemandCounter {
    fn record_view(&self, search: SearchId, client: ClientKey) {
        let day = self.clock.now().div_euclid(DAY_S);
        let delegated = client.is_delegated();
        let hash = self.hasher.hash_one(client);
        let mut days = self.days();
        let entry = days.entry(day).or_default().entry(search).or_default();
        if entry.clients.len() < MAX_CLIENTS_PER_SEARCH {
            entry.clients.insert(hash);
        }
        entry.touched |= delegated;
    }

    fn record_keepalive(&self, search: SearchId) {
        let day = self.clock.now().div_euclid(DAY_S);
        self.days()
            .entry(day)
            .or_default()
            .entry(search)
            .or_default()
            .touched = true;
    }
}

/// Writes the counter's growth to the repository.
pub struct DemandFlush {
    counter: Arc<DemandCounter>,
    searches: Arc<dyn SearchRepository>,
    clock: Arc<dyn Clock>,
    /// For the stretch factor when searches move to a faster tier.
    budget: Arc<dyn TradeBudget>,
    /// Searches that grew but whose pull-forward failed, to try again on the next flush.
    pull_later: Mutex<HashSet<SearchId>>,
}

impl DemandFlush {
    #[must_use]
    pub fn new(
        counter: Arc<DemandCounter>,
        searches: Arc<dyn SearchRepository>,
        clock: Arc<dyn Clock>,
        budget: Arc<dyn TradeBudget>,
    ) -> Self {
        Self {
            counter,
            searches,
            clock,
            budget,
            pull_later: Mutex::new(HashSet::new()),
        }
    }

    /// Also runs with nothing new: it refreshes the 7-day scores, so that old days
    /// leave the window.
    ///
    /// # Errors
    ///
    /// The repository's error; the counts stay to be written next time.
    pub async fn flush(&self) -> Result<(), RepoError> {
        let now = self.clock.now();
        let today = now.div_euclid(DAY_S);
        // Touches first: a dormant search woken by a service must not be left to the
        // global wake cap by the views of the same flush.
        let touches = self.counter.take_touches();
        let mut result = Ok(());
        if !touches.is_empty() {
            let ids: Vec<SearchId> = touches.iter().map(|(_, id)| *id).collect();
            if let Err(error) = self.searches.record_touches(&ids, now).await {
                self.counter.restore_touches(&touches);
                result = Err(error);
            }
        }
        let mut changes = self.counter.take_changes();
        if !changes.iter().any(|(day, _)| *day == today) {
            changes.push((today, Vec::new()));
        }
        let mut grown: Vec<SearchId> = Vec::new();
        for (day, demand) in &changes {
            if let Err(error) = self.searches.record_demand(*day, demand, now).await {
                self.counter.restore(*day, demand);
                result = result.and(Err(error));
            } else {
                // Any day written: the SQL looks at the score, which is what counts.
                grown.extend(demand.iter().filter(|d| d.clients > 0).map(|d| d.search));
            }
        }
        if result.is_ok() {
            self.counter.prune(today);
        }
        // Only a search whose count grew can have earned a faster tier. The demand is
        // stored by now: a failure here keeps the searches for the next flush.
        let mut pull: HashSet<SearchId> = std::mem::take(&mut *self.pull_later());
        pull.extend(grown);
        if !pull.is_empty() {
            let ids: Vec<SearchId> = pull.iter().copied().collect();
            if let Err(error) = self.pull_forward(&ids).await {
                tracing::warn!(%error, "couldn't move searches to a faster tier; will retry");
                self.pull_later().extend(pull);
            }
        }
        result
    }

    fn pull_later(&self) -> std::sync::MutexGuard<'_, HashSet<SearchId>> {
        self.pull_later
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Searches whose score now earns a faster tier needn't wait out the old interval.
    async fn pull_forward(&self, searches: &[SearchId]) -> Result<(), RepoError> {
        let scores = self.searches.active_scores().await?;
        let stretch = stretch_factor(&scores, scheduled_per_hour(self.budget.as_ref()));
        let bands: Vec<TierBand> = FASTER_TIERS
            .iter()
            .map(|(min_score, tier)| TierBand {
                min_score: *min_score,
                interval_s: stretched_interval_s(*tier, stretch),
            })
            .collect();
        self.searches.pull_forward(&bands, searches).await
    }
}
