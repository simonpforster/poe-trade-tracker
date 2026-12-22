use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use tokio::sync::watch;

use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

/// A league nobody asked about for this long stops being refreshed.
const IDLE_EVICTION: Duration = Duration::from_hours(24);
/// How long "stale" and "unknown league" answers are reused, so a league the source
/// doesn't cover (the newest `PoE1` one, say) isn't fetched on every call.
const FAILURE_TTL: Duration = Duration::from_mins(10);
/// Other errors are shared with the callers already waiting, and briefly with new ones,
/// so a source that is down or limiting us isn't hit once per caller.
const TRANSIENT_FAILURE_TTL: Duration = Duration::from_secs(5);
/// Leagues are free text, so remembered failures are bounded.
const MAX_FAILURES: usize = 256;

type Key = (Realm, String);
type Gate = Arc<tokio::sync::Mutex<()>>;

fn failure_ttl(error: &RateError) -> Duration {
    match error {
        RateError::Stale(_) | RateError::UnknownLeague(_) => FAILURE_TTL,
        RateError::Unavailable(_) | RateError::InvalidResponse(_) => TRANSIENT_FAILURE_TTL,
    }
}

/// Aborts the task when dropped, so a cancelled refresh doesn't leave its fetch running.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Entry {
    table: RateTable,
    fetched: Instant,
    last_used: Instant,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    failures: HashMap<Key, (RateError, Instant)>,
    /// One per key being fetched, so concurrent misses share a single fetch.
    gates: HashMap<Key, Gate>,
}

/// Holds the current rates of every league that was asked for, in memory only
/// (ADR 0002: no rates table). A miss fetches on the spot; [`Self::run_refresh`]
/// keeps the entries fresh.
pub struct CachedRateSource {
    inner: Arc<dyn RateSource>,
    /// Entries older than this count as missing, so a source that keeps failing
    /// doesn't leave old rates in use.
    max_age: Duration,
    state: Mutex<State>,
}

impl CachedRateSource {
    #[must_use]
    pub fn new(inner: Arc<dyn RateSource>, max_age: Duration) -> Self {
        Self {
            inner,
            max_age,
            state: Mutex::new(State::default()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lookup(&self, key: &Key) -> Option<Result<RateTable, RateError>> {
        let mut state = self.state();
        if let Some(entry) = state.entries.get_mut(key)
            && entry.fetched.elapsed() <= self.max_age
        {
            entry.last_used = Instant::now();
            return Some(Ok(entry.table.clone()));
        }
        match state.failures.get(key) {
            Some((error, at)) if at.elapsed() < failure_ttl(error) => Some(Err(error.clone())),
            _ => None,
        }
    }

    fn gate(&self, key: &Key) -> Gate {
        Arc::clone(self.state().gates.entry(key.clone()).or_default())
    }

    fn store(&self, key: &Key, table: RateTable) {
        let now = Instant::now();
        let mut state = self.state();
        state.failures.remove(key);
        let last_used = state.entries.get(key).map_or(now, |e| e.last_used);
        state.entries.insert(
            key.clone(),
            Entry {
                table,
                fetched: now,
                last_used,
            },
        );
    }

    fn remember_failure(&self, key: &Key, error: &RateError) {
        let mut state = self.state();
        state
            .failures
            .retain(|_, (e, at)| at.elapsed() < failure_ttl(e));
        if state.failures.len() < MAX_FAILURES || state.failures.contains_key(key) {
            state
                .failures
                .insert(key.clone(), (error.clone(), Instant::now()));
        }
    }

    /// Re-fetches every tracked league. A failure, or a panic in the source,
    /// keeps the previous entry.
    pub async fn refresh_all(&self) {
        let keys: Vec<Key> = {
            let mut state = self.state();
            state
                .entries
                .retain(|_, e| e.last_used.elapsed() < IDLE_EVICTION);
            state
                .failures
                .retain(|_, (e, at)| at.elapsed() < failure_ttl(e));
            state.gates.retain(|_, gate| Arc::strong_count(gate) > 1);
            state.entries.keys().cloned().collect()
        };
        for key in keys {
            let gate = self.gate(&key);
            let _held = gate.lock().await;
            let inner = Arc::clone(&self.inner);
            let (realm, league) = key.clone();
            // Spawned, so a panic comes back as an error instead of ending the refresher.
            let mut fetch =
                AbortOnDrop(tokio::spawn(
                    async move { inner.current(realm, &league).await },
                ));
            let fetched = (&mut fetch.0).await;
            match fetched {
                Ok(Ok(table)) => self.store(&key, table),
                Ok(Err(error)) => {
                    tracing::warn!(realm = realm.as_str(), league = key.1, %error, "rate refresh failed");
                }
                Err(error) => {
                    tracing::error!(realm = realm.as_str(), league = key.1, %error, "rate refresh panicked");
                }
            }
        }
    }

    /// Refreshes every `interval` until `stop` changes or its sender is dropped.
    pub async fn run_refresh(&self, interval: Duration, mut stop: watch::Receiver<()>) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // the first tick is immediate and nothing is tracked yet
        loop {
            tokio::select! {
                _ = stop.changed() => return,
                _ = ticker.tick() => {}
            }
            tokio::select! {
                _ = stop.changed() => return,
                () = self.refresh_all() => {}
            }
        }
    }
}

#[async_trait]
impl RateSource for CachedRateSource {
    async fn current(&self, realm: Realm, league: &str) -> Result<RateTable, RateError> {
        let key = (realm, league.to_string());
        if let Some(cached) = self.lookup(&key) {
            return cached;
        }
        let gate = self.gate(&key);
        let _held = gate.lock().await;
        // Whoever held the gate before us may have fetched it.
        if let Some(cached) = self.lookup(&key) {
            return cached;
        }
        match self.inner.current(realm, league).await {
            Ok(table) => {
                self.store(&key, table.clone());
                Ok(table)
            }
            Err(error) => {
                self.remember_failure(&key, &error);
                Err(error)
            }
        }
    }

    /// History isn't cached: it is read once per snapshot that needs filling.
    async fn at(
        &self,
        realm: Realm,
        league: &str,
        currencies: &[CurrencyId],
        time: SystemTime,
    ) -> Result<Option<RateTable>, RateError> {
        self.inner.at(realm, league, currencies, time).await
    }
}
