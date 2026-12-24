//! Price one search: ask the trade site, convert with the current rates, freeze the
//! result on a snapshot (ADR 0002).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use poe_trade_tracker_domain::CurrencyId;
use poe_trade_tracker_domain::refresh::{MIN_REFRESH_GAP_S, earliest_refresh};
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::{HEADLINE_LISTINGS, Outcome, median};
use poe_trade_tracker_domain::state::SearchState;

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::rate_source::RateSource;
use crate::port::search_repo::{DueSearch, SearchId};
use crate::port::snapshot_repo::{
    ListingToStore, SearchUpdate, SellerAccount, SnapshotId, SnapshotRepository, SnapshotToStore,
};
use crate::port::trade_search::{TradeError, TradeListing, TradePriority, TradeSearch};

/// What a pricing run stored.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PricedSnapshot {
    pub id: SnapshotId,
    pub outcome: Outcome,
    pub total: u32,
    pub median: Option<f64>,
    pub cheapest: Option<f64>,
}

#[derive(Debug, Clone, thiserror::Error, PartialEq)]
pub enum PricingError {
    /// The trade site couldn't answer for now (rate limited, queue full,
    /// down). Nothing was stored and the search stays due, so the caller
    /// decides when to try again.
    #[error("{0}")]
    Trade(TradeError),
    #[error("{0}")]
    Repo(#[from] RepoError),
    /// The search's last snapshot is under the refresh floor old (ADR 0003). Nothing was
    /// searched; it may be priced again from `earliest`.
    #[error("refreshed less than 3 hours ago; not before {earliest}")]
    TooSoon { earliest: i64 },
}

/// The entry point the scheduler and the first-snapshot path call.
#[async_trait]
pub trait PriceSearch: Send + Sync {
    /// Search once and store one snapshot, which moves the search's
    /// `next_due` to now plus its interval.
    async fn price(
        &self,
        target: &DueSearch,
        priority: TradePriority,
    ) -> Result<PricedSnapshot, PricingError>;
}

pub struct PricingService {
    trade: Arc<dyn TradeSearch>,
    rates: Arc<dyn RateSource>,
    snapshots: Arc<dyn SnapshotRepository>,
    clock: Arc<dyn Clock>,
    /// Searches being priced now: the floor check and the store are not one step, so a second
    /// call for the same search (a first snapshot and the scheduler) must wait out the first.
    in_flight: Mutex<HashSet<SearchId>>,
}

/// Releases a search's claim when its pricing ends, however it ends.
struct Claim<'a>(&'a Mutex<HashSet<SearchId>>, SearchId);

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.1);
    }
}

/// How long a refused call for a search already being priced waits before trying again.
const IN_FLIGHT_RETRY_S: i64 = 60;

impl PricingService {
    #[must_use]
    pub fn new(
        trade: Arc<dyn TradeSearch>,
        rates: Arc<dyn RateSource>,
        snapshots: Arc<dyn SnapshotRepository>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            trade,
            rates,
            snapshots,
            clock,
            in_flight: Mutex::default(),
        }
    }

    /// The listings with the frozen rate of each, cheapest converted price
    /// first. A listing in a currency with no rate follows them, unpriced.
    async fn convert(
        &self,
        search: &Search,
        listings: Vec<TradeListing>,
    ) -> (Vec<Converted>, Option<f64>) {
        let table = self
            .rates
            .current(search.realm(), search.league().as_str())
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "no rates for a snapshot; it is stored as no_rates");
            })
            .ok();
        let mut converted: Vec<Converted> = listings
            .into_iter()
            .enumerate()
            .map(|(site_rank, listing)| {
                let rate = table
                    .as_ref()
                    .zip(CurrencyId::new(&listing.currency))
                    .and_then(|(table, currency)| table.rate(&currency));
                Converted {
                    listing,
                    rate,
                    site_rank,
                }
            })
            .collect();
        // The site sorts by its own idea of price; ours is the converted one. Without
        // rates nothing compares, and the stable sort keeps the site's order.
        converted.sort_by(|a, b| match (a.price(), b.price()) {
            (Some(x), Some(y)) => x.total_cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        (converted, table.map(|t| t.base_per_divine()))
    }
}

struct Converted {
    listing: TradeListing,
    rate: Option<f64>,
    /// Place in the site's own order, which is the tie-breaker for what
    /// an unconvertible listing could have been.
    site_rank: usize,
}

impl Converted {
    fn price(&self) -> Option<f64> {
        self.rate.map(|rate| self.listing.amount * rate)
    }
}

/// What a run found, before it is stored.
struct Computed {
    outcome: Outcome,
    total: u32,
    listings: Vec<ListingToStore>,
    median: Option<f64>,
    cheapest: Option<f64>,
    base_per_divine: Option<f64>,
    unconverted: u32,
}

impl Computed {
    fn without_listings(outcome: Outcome, base_per_divine: Option<f64>) -> Self {
        Self {
            outcome,
            total: 0,
            listings: Vec::new(),
            median: None,
            cheapest: None,
            base_per_divine,
            unconverted: 0,
        }
    }
}

#[async_trait]
impl PriceSearch for PricingService {
    async fn price(
        &self,
        target: &DueSearch,
        priority: TradePriority,
    ) -> Result<PricedSnapshot, PricingError> {
        // The one place every refresh passes (scheduler and first snapshot alike), so the
        // floor holds whatever moved `next_due`. Checked before the site is searched.
        let claimed = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(target.id);
        if !claimed {
            return Err(PricingError::TooSoon {
                earliest: self.clock.now().saturating_add(IN_FLIGHT_RETRY_S),
            });
        }
        let _claim = Claim(&self.in_flight, target.id);
        let last = self
            .snapshots
            .latest_many(&[target.id])
            .await?
            .get(&target.id)
            .map(|latest| latest.taken_at);
        let earliest = earliest_refresh(last);
        if self.clock.now() < earliest {
            return Err(PricingError::TooSoon { earliest });
        }
        let computed = match self.trade.listings(&target.search, priority).await {
            Ok(found) => {
                self.compute(&target.search, found.total, found.listings)
                    .await
            }
            Err(TradeError::SearchExpired) => Computed::without_listings(Outcome::Expired, None),
            Err(error) => return Err(PricingError::Trade(error)),
        };
        self.store(target, computed).await
    }
}

impl PricingService {
    async fn compute(&self, search: &Search, total: u32, listings: Vec<TradeListing>) -> Computed {
        let (converted, base_per_divine) = self.convert(search, listings).await;
        if converted.is_empty() {
            return Computed::without_listings(Outcome::NoListings, base_per_divine);
        }
        let prices: Vec<f64> = converted.iter().filter_map(Converted::price).collect();
        let headline = &prices[..prices.len().min(HEADLINE_LISTINGS)];
        let unconverted = converted.len() - prices.len();
        // The site sorts by its own conversion: an unconvertible listing among its
        // first five may be among the true cheapest, so a median would be a guess.
        let blocked = converted
            .iter()
            .any(|c| c.rate.is_none() && c.site_rank < HEADLINE_LISTINGS);
        let median = if blocked { None } else { median(headline) };
        let listings = converted
            .into_iter()
            .map(|c| ListingToStore {
                listing_id: c.listing.listing_id,
                seller: c.listing.seller.map(SellerAccount),
                listed_at: c.listing.indexed_at,
                amount: c.listing.amount,
                currency: c.listing.currency,
                rate: c.rate,
                item: c.listing.item,
            })
            .collect();
        Computed {
            outcome: if median.is_some() {
                Outcome::Priced
            } else {
                // Rows kept, so the snapshot can be priced later from rate history.
                Outcome::NoRates
            },
            total,
            listings,
            median,
            cheapest: prices.first().copied().filter(|_| median.is_some()),
            base_per_divine: base_per_divine.filter(|_| median.is_some()),
            unconverted: u32::try_from(unconverted).unwrap_or(u32::MAX),
        }
    }

    async fn store(
        &self,
        target: &DueSearch,
        computed: Computed,
    ) -> Result<PricedSnapshot, PricingError> {
        let taken_at = self.clock.now();
        let state = if computed.outcome == Outcome::Expired {
            SearchState::Expired
        } else {
            SearchState::Active
        };
        let id = self
            .snapshots
            .append(
                &SnapshotToStore {
                    search: target.id,
                    taken_at,
                    outcome: computed.outcome,
                    total: computed.total,
                    median: computed.median,
                    cheapest: computed.cheapest,
                    base_per_divine: computed.base_per_divine,
                    unconverted: computed.unconverted,
                    listings: computed.listings,
                },
                SearchUpdate {
                    state,
                    next_due: taken_at
                        .saturating_add(i64::from(target.interval_s.max(MIN_REFRESH_GAP_S))),
                },
            )
            .await?;
        Ok(PricedSnapshot {
            id,
            outcome: computed.outcome,
            total: computed.total,
            median: computed.median,
            cheapest: computed.cheapest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port::rate_source::RateError;
    use crate::port::search_repo::SearchId;
    use crate::port::trade_search::SearchListings;
    use crate::testing::{FixedClock, MemSnapshots, StubRateSource, StubTradeSearch, listing};
    use poe_trade_tracker_domain::Realm;
    use poe_trade_tracker_domain::league::League;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn target() -> DueSearch {
        let search = Search::new(
            Realm::Poe2,
            League::new("Fate of the Vaal").unwrap(),
            json!({"query": {"type": "Divine Orb"}}),
        )
        .unwrap();
        DueSearch {
            id: SearchId(7),
            search,
            state: SearchState::Pending,
            interval_s: 900,
            next_due: NOW,
            last_view: NOW,
            demand_score: 0,
        }
    }

    fn service(
        trade: Vec<Result<SearchListings, TradeError>>,
        rates: StubRateSource,
    ) -> (PricingService, Arc<MemSnapshots>, Arc<StubTradeSearch>) {
        let trade = Arc::new(StubTradeSearch::answering(trade));
        let snapshots = Arc::new(MemSnapshots::default());
        let service = PricingService::new(
            trade.clone(),
            Arc::new(rates),
            snapshots.clone(),
            Arc::new(FixedClock::at(NOW)),
        );
        (service, snapshots, trade)
    }

    macro_rules! found {
        ($total:expr, $listings:expr) => {
            Ok(SearchListings {
                total: $total,
                listings: $listings,
            })
        };
    }

    fn rates() -> StubRateSource {
        StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)])
    }

    #[tokio::test]
    async fn prices_the_median_of_the_five_cheapest_after_conversion() {
        // The site's order puts the 2 divine (600 exalted) before the 7 exalted.
        let listings = vec![
            listing("a", 1.0, "exalted", "s1"),
            listing("b", 2.0, "divine", "s2"),
            listing("c", 7.0, "exalted", "s3"),
            listing("d", 1.0, "chaos", "s4"),
            listing("e", 3.0, "exalted", "s5"),
            listing("f", 4.0, "exalted", "s6"),
            listing("g", 9.0, "exalted", "s7"),
        ];
        let (service, snapshots, trade) = service(vec![found!(42, listings)], rates());
        let done = service
            .price(&target(), TradePriority::Interactive)
            .await
            .unwrap();

        // Converted: a=1, e=3, f=4, c=7, g=9, d=10, b=600. Five cheapest: 1,3,4,7,9.
        assert_eq!(done.outcome, Outcome::Priced);
        assert_eq!(
            (done.median, done.cheapest, done.total),
            (Some(4.0), Some(1.0), 42)
        );
        assert_eq!(
            *trade.priorities.lock().unwrap(),
            [TradePriority::Interactive]
        );

        let appended = snapshots.appended.lock().unwrap();
        let (stored, update) = &appended[0];
        let ids: Vec<_> = stored
            .listings
            .iter()
            .map(|l| l.listing_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "e", "f", "c", "g", "d", "b"]);
        assert_eq!(stored.listings[5].rate, Some(10.0));
        assert_eq!(stored.base_per_divine, Some(300.0));
        assert_eq!(stored.taken_at, NOW);
        assert_eq!(update.state, SearchState::Active);
        // The target's 15 minute interval is under the floor.
        assert_eq!(update.next_due, NOW + 10_800);
    }

    #[tokio::test]
    async fn an_even_count_takes_the_mean_of_the_middle_two() {
        let (service, _, _) = service(
            vec![found!(
                2,
                vec![
                    listing("a", 2.0, "exalted", "s"),
                    listing("b", 4.0, "exalted", "s")
                ]
            )],
            rates(),
        );
        let done = service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert_eq!(done.median, Some(3.0));
    }

    #[tokio::test]
    async fn an_unrated_listing_among_the_sites_first_five_makes_it_no_rates() {
        let (service, snapshots, _) = service(
            vec![found!(
                2,
                vec![
                    listing("a", 1.0, "mirror", "s"),
                    listing("b", 5.0, "exalted", "s")
                ]
            )],
            rates(),
        );
        let done = service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert_eq!(
            (done.outcome, done.median, done.cheapest),
            (Outcome::NoRates, None, None)
        );
        let appended = snapshots.appended.lock().unwrap();
        let stored = &appended[0].0;
        assert_eq!((stored.unconverted, stored.base_per_divine), (1, None));
        assert_eq!(stored.listings.len(), 2, "rows are kept for the fill job");
    }

    #[tokio::test]
    async fn unrated_listings_past_the_first_five_are_counted_not_priced() {
        let mut listings: Vec<_> = (1..=5)
            .map(|n| listing(&format!("e{n}"), f64::from(n), "exalted", "s"))
            .collect();
        listings.push(listing("m1", 1.0, "mirror", "s"));
        listings.push(listing("m2", 1.0, "mirror", "s"));
        listings.push(listing("c", 2.0, "chaos", "s"));
        let (service, snapshots, _) = service(vec![found!(8, listings)], rates());
        let done = service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert_eq!(
            (done.outcome, done.median, done.cheapest),
            (Outcome::Priced, Some(3.0), Some(1.0))
        );
        let appended = snapshots.appended.lock().unwrap();
        let stored = &appended[0].0;
        assert_eq!(stored.unconverted, 2);
        let rates: Vec<_> = stored.listings.iter().map(|l| l.rate.is_some()).collect();
        assert_eq!(rates, [true, true, true, true, true, true, false, false]);
    }

    #[tokio::test]
    async fn no_rates_keeps_the_rows_and_has_no_prices() {
        let (service, snapshots, _) = service(
            vec![found!(9, vec![listing("a", 1.0, "divine", "s")])],
            StubRateSource(Err(RateError::Unavailable("down".into()))),
        );
        let done = service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert_eq!(
            (done.outcome, done.median, done.total),
            (Outcome::NoRates, None, 9)
        );
        let appended = snapshots.appended.lock().unwrap();
        let stored = &appended[0].0;
        assert_eq!(stored.listings.len(), 1);
        assert_eq!(
            (
                stored.listings[0].rate,
                stored.base_per_divine,
                stored.cheapest
            ),
            (None, None, None)
        );
        assert_eq!(appended[0].1.state, SearchState::Active);
    }

    #[tokio::test]
    async fn no_listings_has_no_rows_and_zero_total() {
        let (service, snapshots, _) = service(vec![found!(0, vec![])], rates());
        let done = service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert_eq!(
            (done.outcome, done.total, done.median),
            (Outcome::NoListings, 0, None)
        );
        let appended = snapshots.appended.lock().unwrap();
        assert_eq!(appended[0].0.listings.len(), 0);
        assert_eq!(appended[0].0.base_per_divine, Some(300.0));
    }

    #[tokio::test]
    async fn an_expired_search_stores_the_marker_and_stops() {
        let (service, snapshots, _) = service(vec![Err(TradeError::SearchExpired)], rates());
        let done = service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert_eq!(done.outcome, Outcome::Expired);
        let appended = snapshots.appended.lock().unwrap();
        assert_eq!(appended[0].1.state, SearchState::Expired);
        assert_eq!(appended[0].0.base_per_divine, None);
    }

    fn stored_at(taken_at: i64) -> SnapshotToStore {
        SnapshotToStore {
            search: target().id,
            taken_at,
            outcome: Outcome::NoListings,
            total: 0,
            median: None,
            cheapest: None,
            base_per_divine: None,
            unconverted: 0,
            listings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_search_refreshed_under_3_hours_ago_is_refused_before_the_site_is_searched() {
        let update = SearchUpdate {
            state: SearchState::Active,
            next_due: NOW,
        };
        for (age, allowed) in [(0, false), (1, false), (10_799, false), (10_800, true)] {
            let (service, snapshots, trade) = service(vec![found!(0, vec![])], rates());
            snapshots
                .append(&stored_at(NOW - age), update)
                .await
                .unwrap();
            let result = service.price(&target(), TradePriority::Background).await;
            if allowed {
                assert!(result.is_ok(), "{age}: {result:?}");
            } else {
                assert_eq!(
                    result,
                    Err(PricingError::TooSoon {
                        earliest: NOW - age + 10_800
                    }),
                    "{age}"
                );
                assert!(
                    trade.priorities.lock().unwrap().is_empty(),
                    "no search sent"
                );
                assert_eq!(snapshots.appended.lock().unwrap().len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn a_search_already_being_priced_is_refused_and_the_claim_is_released() {
        let (service, snapshots, trade) = service(vec![found!(0, vec![])], rates());
        service.in_flight.lock().unwrap().insert(target().id);
        let result = service.price(&target(), TradePriority::Background).await;
        assert_eq!(
            result,
            Err(PricingError::TooSoon {
                earliest: NOW + IN_FLIGHT_RETRY_S
            })
        );
        assert!(trade.priorities.lock().unwrap().is_empty());
        // The refused call leaves the first one's claim alone; a finished call frees its own.
        service.in_flight.lock().unwrap().clear();
        service
            .price(&target(), TradePriority::Background)
            .await
            .unwrap();
        assert!(service.in_flight.lock().unwrap().is_empty());
        assert_eq!(snapshots.appended.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_floor_is_per_search() {
        let (service, snapshots, _) = service(vec![found!(0, vec![])], rates());
        let mut other = stored_at(NOW - 60);
        other.search = SearchId(99);
        let update = SearchUpdate {
            state: SearchState::Active,
            next_due: NOW,
        };
        snapshots.append(&other, update).await.unwrap();
        assert!(
            service
                .price(&target(), TradePriority::Background)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn trade_site_failures_store_nothing() {
        for error in [
            TradeError::RateLimited {
                retry_after_secs: 60,
            },
            TradeError::QueueFull,
            TradeError::Unavailable("503".into()),
            TradeError::InvalidResponse("junk".into()),
        ] {
            let (service, snapshots, _) = service(vec![Err(error.clone())], rates());
            let failed = service.price(&target(), TradePriority::Background).await;
            assert_eq!(failed, Err(PricingError::Trade(error)));
            assert!(snapshots.appended.lock().unwrap().is_empty());
        }
    }
}
