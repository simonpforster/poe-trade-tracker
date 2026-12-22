use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use tokio::sync::watch;

use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

/// A league nobody asked about for this long stops being refreshed.
const IDLE_EVICTION: Duration = Duration::from_hours(24);

type Key = (Realm, String);

struct Entry {
    table: RateTable,
    fetched: Instant,
    last_used: Instant,
}

/// Holds the current rates of every league that was asked for, in memory only
/// (ADR 0002: no rates table). A miss fetches on the spot; [`Self::run_refresh`]
/// keeps the entries fresh.
pub struct CachedRateSource {
    inner: Arc<dyn RateSource>,
    /// Entries older than this count as missing, so a source that keeps failing
    /// doesn't leave old rates in use.
    max_age: Duration,
    entries: Mutex<HashMap<Key, Entry>>,
}

impl CachedRateSource {
    #[must_use]
    pub fn new(inner: Arc<dyn RateSource>, max_age: Duration) -> Self {
        Self {
            inner,
            max_age,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<Key, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Re-fetches every tracked league. A failure keeps the previous entry.
    pub async fn refresh_all(&self) {
        let keys: Vec<Key> = {
            let mut entries = self.entries();
            entries.retain(|_, e| e.last_used.elapsed() < IDLE_EVICTION);
            entries.keys().cloned().collect()
        };
        for (realm, league) in keys {
            match self.inner.current(realm, &league).await {
                Ok(table) => self.store(realm, &league, table),
                Err(error) => {
                    tracing::warn!(realm = realm.as_str(), league, %error, "rate refresh failed");
                }
            }
        }
    }

    fn store(&self, realm: Realm, league: &str, table: RateTable) {
        let now = Instant::now();
        let mut entries = self.entries();
        let last_used = entries
            .get(&(realm, league.to_string()))
            .map_or(now, |e| e.last_used);
        entries.insert(
            (realm, league.to_string()),
            Entry {
                table,
                fetched: now,
                last_used,
            },
        );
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
        {
            let mut entries = self.entries();
            if let Some(entry) = entries.get_mut(&(realm, league.to_string()))
                && entry.fetched.elapsed() <= self.max_age
            {
                entry.last_used = Instant::now();
                return Ok(entry.table.clone());
            }
        }
        let table = self.inner.current(realm, league).await?;
        self.store(realm, league, table.clone());
        Ok(table)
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
