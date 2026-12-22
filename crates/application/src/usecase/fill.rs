//! Price `no_rates` snapshots from rate history and freeze them (ADR 0002).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use poe_trade_tracker_domain::CurrencyId;
use poe_trade_tracker_domain::snapshot::{HEADLINE_LISTINGS, median};

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::rate_source::{RateError, RateSource};
use crate::port::snapshot_repo::{
    FilledSnapshot, SnapshotId, SnapshotRepository, UnpricedSnapshot,
};

#[derive(Debug, Clone, Copy)]
pub struct FillConfig {
    /// Snapshots older than this stay `no_rates` for good.
    pub deadline_s: i64,
    /// Snapshots tried per run: the source is rate limited and this is low priority.
    pub batch: u32,
    /// Wait before trying a snapshot the source had no rates for again.
    pub retry_after_s: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FillReport {
    pub filled: u32,
    pub skipped: u32,
}

pub struct NoRatesFill {
    snapshots: Arc<dyn SnapshotRepository>,
    rates: Arc<dyn RateSource>,
    clock: Arc<dyn Clock>,
    config: FillConfig,
    /// Snapshots the source couldn't price, and when to try them again.
    retry_at: Mutex<HashMap<SnapshotId, i64>>,
}

impl NoRatesFill {
    #[must_use]
    pub fn new(
        snapshots: Arc<dyn SnapshotRepository>,
        rates: Arc<dyn RateSource>,
        clock: Arc<dyn Clock>,
        config: FillConfig,
    ) -> Self {
        Self {
            snapshots,
            rates,
            clock,
            config,
            retry_at: Mutex::new(HashMap::new()),
        }
    }

    /// One batch. Stops early when the source is unreachable.
    ///
    /// # Errors
    ///
    /// The repository's error.
    pub async fn run(&self) -> Result<FillReport, RepoError> {
        let now = self.clock.now();
        let waiting = {
            let mut retry = self.retry();
            retry.retain(|_, at| *at > now);
            retry.len()
        };
        let limit = self
            .config
            .batch
            .saturating_add(u32::try_from(waiting).unwrap_or(u32::MAX));
        let found = self
            .snapshots
            .unpriced(now.saturating_sub(self.config.deadline_s), limit)
            .await?;
        let mut report = FillReport::default();
        for snapshot in found {
            if report.filled + report.skipped >= self.config.batch {
                break;
            }
            if self.retry().contains_key(&snapshot.id) {
                continue;
            }
            match self.price(&snapshot).await {
                Ok(Some(filled)) => {
                    if self.snapshots.fill(snapshot.id, &filled).await? {
                        report.filled += 1;
                    }
                }
                Ok(None) => {
                    self.retry()
                        .insert(snapshot.id, now.saturating_add(self.config.retry_after_s));
                    report.skipped += 1;
                }
                Err(error) => {
                    tracing::warn!(%error, "rate history unavailable; filling later");
                    break;
                }
            }
        }
        Ok(report)
    }

    /// `Ok(None)` when history can't price every listing.
    async fn price(
        &self,
        snapshot: &UnpricedSnapshot,
    ) -> Result<Option<FilledSnapshot>, RateError> {
        let mut wanted = Vec::new();
        for listing in snapshot.listings.iter().filter(|l| l.rate.is_none()) {
            let Some(currency) = CurrencyId::new(&listing.currency) else {
                return Ok(None);
            };
            if !wanted.contains(&currency) {
                wanted.push(currency);
            }
        }
        let secs = u64::try_from(snapshot.taken_at).unwrap_or(0);
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let table = match self
            .rates
            .at(snapshot.realm, snapshot.league.as_str(), &wanted, time)
            .await
        {
            Ok(Some(table)) => table,
            Ok(None) | Err(RateError::UnknownLeague(_) | RateError::Stale(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        // A listing no history rate covers keeps the snapshot a gap: its place among
        // the site's cheapest is no longer known (ADR 0002).
        let mut converted = Vec::with_capacity(snapshot.listings.len());
        for listing in &snapshot.listings {
            let rate = listing
                .rate
                .or_else(|| CurrencyId::new(&listing.currency).and_then(|c| table.rate(&c)));
            let Some(rate) = rate else {
                return Ok(None);
            };
            converted.push((listing.rank, rate, listing.amount * rate));
        }
        converted.sort_by(|a, b| a.2.total_cmp(&b.2));
        let prices: Vec<f64> = converted.iter().map(|p| p.2).collect();
        let headline = &prices[..prices.len().min(HEADLINE_LISTINGS)];
        let (Some(median), Some(cheapest)) = (median(headline), prices.first().copied()) else {
            return Ok(None);
        };
        Ok(Some(FilledSnapshot {
            median,
            cheapest,
            base_per_divine: table.base_per_divine(),
            listings: converted
                .iter()
                .map(|(rank, rate, _)| (*rank, *rate))
                .collect(),
        }))
    }

    fn retry(&self) -> std::sync::MutexGuard<'_, HashMap<SnapshotId, i64>> {
        self.retry_at.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
