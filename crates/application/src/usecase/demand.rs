//! Views, counted per client-day in memory and flushed in batches (ADR 0002, 0003).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, PoisonError};

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::demand::{ClientKey, DemandRecorder};
use crate::port::search_repo::{Demand, SearchId, SearchRepository};

/// Distinct clients remembered per search and day. A restart loses them: undercounting
/// is acceptable.
pub const MAX_CLIENTS_PER_SEARCH: usize = 1_000;
const DAY_S: i64 = 86_400;

#[derive(Default)]
struct Entry {
    /// Truncated hashes: the addresses themselves aren't kept.
    clients: HashSet<u64>,
    flushed: usize,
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
        let hash = self.hasher.hash_one(client);
        let mut days = self.days();
        let entry = days.entry(day).or_default().entry(search).or_default();
        if entry.clients.len() < MAX_CLIENTS_PER_SEARCH {
            entry.clients.insert(hash);
        }
    }
}

/// Writes the counter's growth to the repository.
pub struct DemandFlush {
    counter: Arc<DemandCounter>,
    searches: Arc<dyn SearchRepository>,
    clock: Arc<dyn Clock>,
}

impl DemandFlush {
    #[must_use]
    pub fn new(
        counter: Arc<DemandCounter>,
        searches: Arc<dyn SearchRepository>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            counter,
            searches,
            clock,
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
        let mut changes = self.counter.take_changes();
        if !changes.iter().any(|(day, _)| *day == today) {
            changes.push((today, Vec::new()));
        }
        let mut result = Ok(());
        for (day, demand) in &changes {
            if let Err(error) = self.searches.record_demand(*day, demand, now).await {
                self.counter.restore(*day, demand);
                result = Err(error);
            }
        }
        if result.is_ok() {
            self.counter.prune(today);
        }
        result
    }
}
