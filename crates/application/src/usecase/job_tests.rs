//! The scheduler, view flush, fill and league sync against in-memory stand-ins.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::refresh::DORMANT_AFTER_S;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::state::SearchState;
use serde_json::json;

use super::demand::{DemandCounter, DemandFlush};
use super::fill::{FillConfig, NoRatesFill};
use super::league_sync::LeagueSync;
use super::pricing::{PriceSearch, PricedSnapshot};
use super::scheduler::{Scheduler, Step};
use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::demand::DemandRecorder;
use crate::port::search_repo::{DueSearch, SearchId, SearchRepository};
use crate::port::snapshot_repo::{SnapshotId, StoredListing, UnpricedSnapshot};
use crate::port::status::TradeState;
use crate::port::trade_search::{TradeError, TradePriority};
use crate::testing::{
    FixedClock, FixedTradeStatus, MemLeagues, MemSearches, MemSnapshots, RecordingPricing,
    StubLeagues, StubRateSource,
};
use crate::usecase::pricing::PricingError;
use crate::usecase::status::{ReadStatus, SchedulerReport, StatusService};

const NOW: i64 = 1_800_000_000;
const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;

/// A search viewed `idle_s` seconds ago.
fn search(n: i64, idle_s: i64) -> DueSearch {
    let query = json!({"query": {"type": format!("Orb {n}")}});
    DueSearch {
        id: SearchId(n),
        search: Search::new(Realm::Poe2, League::new("Fate").unwrap(), query).unwrap(),
        state: SearchState::Active,
        interval_s: 10_800,
        next_due: NOW - 10 * n,
        last_view: NOW - idle_s,
    }
}

struct Rig {
    searches: Arc<MemSearches>,
    pricing: Arc<RecordingPricing>,
    clock: Arc<FixedClock>,
    scheduler: Scheduler,
}

fn rig() -> Rig {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let pricing = Arc::new(RecordingPricing::new(searches.clone(), clock.clone()));
    let scheduler = Scheduler::new(searches.clone(), pricing.clone(), clock.clone());
    Rig {
        searches,
        pricing,
        clock,
        scheduler,
    }
}

#[tokio::test]
async fn prices_the_longest_overdue_in_the_background_lane_at_the_interval_its_last_view_earns() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    r.searches.add(search(2, 2 * DAY));
    r.searches.add(search(3, 13 * DAY));
    // Longest overdue is the one with the highest id here (next_due = NOW - 10n).
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(3)));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(2)));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    let calls = r.pricing.calls.lock().unwrap().clone();
    let hours: Vec<_> = calls.iter().map(|c| c.1 / 3_600).collect();
    assert_eq!(hours, [24, 6, 3]);
    assert!(calls.iter().all(|c| c.2 == TradePriority::Background));
    assert_eq!(r.searches.get(SearchId(2)).unwrap().next_due, NOW + 21_600);
}

#[tokio::test]
async fn idle_when_nothing_is_due() {
    let r = rig();
    let mut later = search(1, HOUR);
    later.next_due = NOW + 5;
    r.searches.add(later);
    assert_eq!(r.scheduler.step().await, Step::Idle);
    assert!(r.pricing.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_short_page_does_not_mean_nothing_is_due() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    // The repository skipped bad rows and returned nothing for two pages.
    *r.searches.hidden_pages.lock().unwrap() = 2;
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
}

#[tokio::test]
async fn a_search_unviewed_for_14_days_goes_dormant_and_costs_no_slot() {
    let r = rig();
    let mut old = search(1, DORMANT_AFTER_S + 1);
    old.next_due = NOW - 1_000;
    r.searches.add(old);
    r.searches.add(search(2, HOUR));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(2)));
    assert_eq!(
        r.searches.get(SearchId(1)).unwrap().state,
        SearchState::Dormant
    );
    let calls = r.pricing.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "the dormant search wasn't priced");
}

#[tokio::test]
async fn viewed_13_days_ago_is_still_refreshed_daily() {
    let r = rig();
    r.searches.add(search(1, 13 * DAY));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    assert_eq!(r.pricing.calls.lock().unwrap()[0].1, 86_400);
}

#[tokio::test]
async fn an_open_breaker_holds_every_loop_without_a_send_or_a_failure() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    let due = r.searches.get(SearchId(1)).unwrap().next_due;
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Trade(TradeError::CircuitOpen {
            retry_after_secs: 42,
        })));
    assert_eq!(
        r.scheduler.step().await,
        Step::BreakerOpen {
            pause: Duration::from_secs(42)
        }
    );
    // Another loop asking now waits, and the search was not touched.
    let Step::RateLimited { pause } = r.scheduler.step().await else {
        panic!("expected the hold");
    };
    assert_eq!(pause, Duration::from_secs(42));
    assert_eq!(r.pricing.calls.lock().unwrap().len(), 1);
    assert_eq!(r.searches.get(SearchId(1)).unwrap().next_due, due);
    // No failure was counted: the first real failure backs off by the base.
    r.clock.set(NOW + 42);
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Trade(TradeError::Unavailable(
            "down".into(),
        ))));
    let Step::Retry { retry_in_s, .. } = r.scheduler.step().await else {
        panic!("expected a retry");
    };
    assert_eq!(retry_in_s, 60);
}

#[tokio::test]
async fn a_rate_limit_holds_the_loops_and_is_not_the_searchs_failure() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    let due = r.searches.get(SearchId(1)).unwrap().next_due;
    for _ in 0..3 {
        r.pricing
            .script
            .lock()
            .unwrap()
            .push_back(Err(PricingError::Trade(TradeError::RateLimited {
                retry_after_secs: 900,
            })));
        let step = r.scheduler.step().await;
        assert_eq!(
            step,
            Step::RateLimited {
                pause: Duration::from_mins(15)
            }
        );
        r.clock.set(r.clock.now() + 900);
    }
    assert_eq!(
        r.searches.get(SearchId(1)).unwrap().next_due,
        due,
        "kept its place"
    );
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Trade(TradeError::Unavailable(
            "x".into(),
        ))));
    let Step::Retry { retry_in_s, .. } = r.scheduler.step().await else {
        panic!("expected a retry");
    };
    assert_eq!(retry_in_s, 60, "no failures were counted for the limits");
}

#[tokio::test]
async fn a_trade_failure_defers_with_a_growing_backoff() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    let down = || Err(PricingError::Trade(TradeError::Unavailable("down".into())));
    r.pricing
        .script
        .lock()
        .unwrap()
        .extend([down(), down(), down()]);
    let mut waits = Vec::new();
    for _ in 0..3 {
        let Step::Retry { retry_in_s, .. } = r.scheduler.step().await else {
            panic!("expected a retry");
        };
        let due = r.searches.get(SearchId(1)).unwrap().next_due;
        assert_eq!(due, r.clock.now() + i64::try_from(retry_in_s).unwrap());
        waits.push(retry_in_s);
        r.clock.set(due);
    }
    assert_eq!(waits, [60, 120, 240]);
    // Not due again until the backoff has passed.
    r.clock.set(NOW);
    assert_eq!(r.scheduler.step().await, Step::Idle);
    // Success resets the count.
    r.clock.set(NOW + 10_000);
    assert!(matches!(r.scheduler.step().await, Step::Priced(_)));
    r.pricing.script.lock().unwrap().push_back(down());
    r.clock.set(NOW + 100_000);
    let Step::Retry { retry_in_s, .. } = r.scheduler.step().await else {
        panic!("expected a retry");
    };
    assert_eq!(retry_in_s, 60);
}

#[tokio::test]
async fn a_duplicate_snapshot_is_ignored() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Repo(RepoError::Duplicate("x".into()))));
    assert_eq!(r.scheduler.step().await, Step::Duplicate(SearchId(1)));
    assert_eq!(r.searches.get(SearchId(1)).unwrap().next_due, NOW + 10_800);
}

#[tokio::test]
async fn a_search_under_the_floor_is_held_out_and_the_slot_goes_on_to_the_next() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    r.searches.add(search(2, HOUR));
    let earliest = NOW + 5_000;
    // Search 2 is the longest overdue, so it is tried first.
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::TooSoon { earliest }));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    assert_eq!(r.searches.get(SearchId(2)).unwrap().next_due, earliest);
    assert_eq!(r.scheduler.step().await, Step::Idle);
}

#[tokio::test]
async fn a_slot_looks_past_a_busy_search_and_gives_up_after_many_held_ones() {
    let r = rig();
    r.searches.add(search(1, HOUR));
    r.searches.add(search(2, HOUR));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::InFlight));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    let busy = r.searches.get(SearchId(2)).unwrap();
    assert_eq!(busy.next_due, NOW - 20, "left as it was");

    let r = rig();
    for n in 1..=105 {
        r.searches.add(search(n, HOUR));
        r.pricing
            .script
            .lock()
            .unwrap()
            .push_back(Err(PricingError::TooSoon { earliest: NOW + 99 }));
    }
    assert!(matches!(r.scheduler.step().await, Step::Held(_)));
    assert_eq!(
        r.pricing.calls.lock().unwrap().len(),
        101,
        "100 looked past, then one"
    );
}

/// Pricing that lets other tasks run mid-call, like a request waiting in the trade queue.
struct Slow(Arc<RecordingPricing>);

#[async_trait]
impl PriceSearch for Slow {
    async fn price(
        &self,
        target: &DueSearch,
        priority: TradePriority,
    ) -> Result<PricedSnapshot, PricingError> {
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        self.0.price(target, priority).await
    }
}

#[tokio::test]
async fn two_loops_never_price_the_same_search_at_once() {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let recording = Arc::new(RecordingPricing::new(searches.clone(), clock.clone()));
    let scheduler = Scheduler::new(searches.clone(), Arc::new(Slow(recording.clone())), clock);
    for n in 1..=3 {
        searches.add(search(n, HOUR));
    }
    let (a, b) = tokio::join!(scheduler.step(), scheduler.step());
    let mut priced = [a, b].map(|s| match s {
        Step::Priced(id) => id.0,
        other => panic!("{other:?}"),
    });
    priced.sort_unstable();
    assert_eq!(priced, [2, 3], "the two longest overdue, once each");
}

#[tokio::test]
async fn a_slot_publishes_how_far_behind_the_schedule_is() {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let report = Arc::new(SchedulerReport::default());
    let scheduler = Scheduler::new(
        searches.clone(),
        Arc::new(RecordingPricing::new(searches.clone(), clock.clone())),
        clock,
    )
    .with_report(report.clone());
    for n in 1..=4 {
        searches.add(search(n, HOUR));
    }
    scheduler.step().await;
    let status = StatusService::new(
        Arc::new(FixedTradeStatus(TradeState::default())),
        report,
        Arc::new(FixedClock::at(NOW)),
    )
    .status();
    let seen = status.scheduler.observed.unwrap();
    assert!(status.scheduler.running);
    // Search 4 was taken (40 s overdue); it is no longer due, three still are.
    assert_eq!((seen.due_now, seen.overdue_s, seen.at), (3, 40, NOW));
}

#[tokio::test]
async fn a_held_or_busy_search_publishes_nothing() {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let report = Arc::new(SchedulerReport::default());
    let pricing = Arc::new(RecordingPricing::new(searches.clone(), clock.clone()));
    let scheduler =
        Scheduler::new(searches.clone(), pricing.clone(), clock).with_report(report.clone());
    searches.add(search(1, HOUR));
    pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::TooSoon { earliest: NOW + 99 }));
    // The held search left the due set, so the slot found nothing and published the idle slot.
    assert_eq!(scheduler.step().await, Step::Idle);
    let seen = |r: &Arc<SchedulerReport>| {
        StatusService::new(
            Arc::new(FixedTradeStatus(TradeState::default())),
            r.clone(),
            Arc::new(FixedClock::at(NOW)),
        )
        .status()
        .scheduler
        .observed
        .unwrap()
    };
    assert_eq!((seen(&report).due_now, seen(&report).overdue_s), (0, 0));
}

#[tokio::test]
async fn views_are_noted_once_and_flushed_in_one_write() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new());
    let repo = Arc::new(MemSearches::default());
    let flush = DemandFlush::new(counter.clone(), repo.clone(), clock);
    for _ in 0..5 {
        counter.record_view(SearchId(1));
    }
    counter.record_view(SearchId(2));
    flush.flush().await.unwrap();
    let mut written = repo.views.lock().unwrap().clone();
    written[0].sort();
    assert_eq!(written, [vec![SearchId(1), SearchId(2)]]);
    // Nothing new: nothing written.
    flush.flush().await.unwrap();
    assert_eq!(repo.views.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_flush_gives_the_views_back() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new());
    let repo = Arc::new(MemSearches::default());
    let flush = DemandFlush::new(counter.clone(), repo.clone(), clock);
    counter.record_view(SearchId(4));
    *repo.fail_views.lock().unwrap() = true;
    assert!(flush.flush().await.is_err());
    counter.record_view(SearchId(5));
    *repo.fail_views.lock().unwrap() = false;
    flush.flush().await.unwrap();
    let mut written = repo.views.lock().unwrap().clone();
    written[0].sort();
    assert_eq!(
        written,
        [vec![SearchId(4), SearchId(5)]],
        "once, after the retry"
    );
    flush.flush().await.unwrap();
    assert_eq!(repo.views.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ids_of_resolves_against_the_rows() {
    let repo = MemSearches::default();
    repo.add(search(1, HOUR));
    let known = search(1, HOUR).search.public_id();
    let found = repo.ids_of(&[known, [0; 16]]).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[&known], SearchId(1));
}

fn unpriced(listings: &[(f64, &str, Option<f64>)]) -> UnpricedSnapshot {
    UnpricedSnapshot {
        id: SnapshotId(1),
        realm: Realm::Poe2,
        league: League::new("Fate").unwrap(),
        taken_at: NOW - 3_600,
        listings: listings
            .iter()
            .enumerate()
            .map(|(i, (amount, currency, rate))| StoredListing {
                rank: u32::try_from(i).unwrap() + 1,
                listing_id: format!("id{i}"),
                listed_at: None,
                amount: *amount,
                currency: (*currency).into(),
                rate: *rate,
                item: None,
            })
            .collect(),
    }
}

fn filler(rates: StubRateSource, snap: UnpricedSnapshot) -> (NoRatesFill, Arc<MemSnapshots>) {
    let snapshots = Arc::new(MemSnapshots::default());
    snapshots.unpriced.lock().unwrap().push(snap);
    let fill = NoRatesFill::new(
        snapshots.clone(),
        Arc::new(rates),
        Arc::new(FixedClock::at(NOW)),
        FillConfig {
            deadline_s: 7 * 86_400,
            batch: 5,
            retry_after_s: 3_600,
        },
    );
    (fill, snapshots)
}

#[tokio::test]
async fn the_fill_prices_from_history_and_reranks() {
    // 2 divine = 600, 7 exalted, 3 chaos = 30: cheapest first after conversion.
    let snap = unpriced(&[
        (2.0, "divine", None),
        (7.0, "exalted", Some(1.0)),
        (3.0, "chaos", None),
    ]);
    let (fill, snapshots) = filler(
        StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)]),
        snap,
    );
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (1, 0));
    let (id, f) = snapshots.filled.lock().unwrap()[0].clone();
    assert_eq!(id, SnapshotId(1));
    assert_eq!(f.median, 30.0);
    assert_eq!(f.cheapest, 7.0);
    assert_eq!(f.base_per_divine, 300.0);
    assert_eq!(
        f.listings,
        [(2, Some(1.0)), (3, Some(10.0)), (1, Some(300.0))]
    );
    assert_eq!(f.unconverted, 0);
    // Frozen: not offered again.
    assert_eq!(fill.run().await.unwrap().filled, 0);
}

#[tokio::test]
async fn a_listing_history_cannot_price_leaves_the_snapshot_a_gap_and_waits_to_retry() {
    let snap = unpriced(&[(1.0, "mirror", None), (7.0, "exalted", Some(1.0))]);
    let (fill, snapshots) = filler(StubRateSource::with(Realm::Poe2, 300.0, &[]), snap);
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (0, 1));
    assert!(snapshots.filled.lock().unwrap().is_empty());
    // Not asked again straight away.
    assert_eq!(fill.run().await.unwrap().skipped, 0);
}

#[tokio::test]
async fn the_fill_skips_snapshots_past_the_deadline() {
    let mut snap = unpriced(&[(7.0, "exalted", None)]);
    snap.taken_at = NOW - 8 * 86_400;
    let (fill, _) = filler(StubRateSource::with(Realm::Poe2, 300.0, &[]), snap);
    assert_eq!(fill.run().await.unwrap().filled, 0);
}

#[tokio::test]
async fn an_unreachable_source_stops_the_batch_without_giving_up() {
    let snap = unpriced(&[(7.0, "chaos", None)]);
    let down = StubRateSource(Err(crate::port::rate_source::RateError::Unavailable(
        "x".into(),
    )));
    let (fill, snapshots) = filler(down, snap);
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (0, 0));
    assert!(snapshots.filled.lock().unwrap().is_empty());
}

struct LeagueRig {
    sync: LeagueSync,
    leagues: Arc<MemLeagues>,
    lists: Arc<StubLeagues>,
    clock: Arc<FixedClock>,
}

fn league_rig() -> LeagueRig {
    let lists = Arc::new(StubLeagues::new());
    let leagues = Arc::new(MemLeagues::default());
    let clock = Arc::new(FixedClock::at(NOW));
    let sync = LeagueSync::new(
        lists.clone(),
        lists.clone(),
        leagues.clone(),
        clock.clone(),
        3 * 86_400,
    );
    LeagueRig {
        sync,
        leagues,
        lists,
        clock,
    }
}

fn list(r: &LeagueRig, realm: Realm, names: &[&str]) {
    r.lists
        .trade
        .lock()
        .unwrap()
        .insert(realm, Ok(names.iter().map(|n| (*n).to_string()).collect()));
}

fn ended(r: &LeagueRig, name: &str) -> bool {
    r.leagues
        .rows
        .lock()
        .unwrap()
        .iter()
        .find(|l| l.league.as_str() == name)
        .unwrap()
        .ended_at
        .is_some()
}

#[tokio::test]
async fn leagues_listed_are_noted_with_duplicates_folded() {
    let r = league_rig();
    list(&r, Realm::Poe1, &["Standard", "Mirage", "Mirage", "Mirage"]);
    list(&r, Realm::Poe2, &["Fate"]);
    r.sync.run().await.unwrap();
    let rows = r.leagues.rows.lock().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|l| l.last_listed == Some(NOW)));
}

#[tokio::test]
async fn a_league_missing_for_the_grace_period_ends() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Standard"]);
    list(&r, Realm::Poe1, &["Mirage"]);
    r.sync.run().await.unwrap();

    r.clock.set(NOW + 2 * 86_400);
    list(&r, Realm::Poe2, &["Standard", "Dawn"]);
    assert!(
        r.sync.run().await.unwrap().is_empty(),
        "two days isn't enough"
    );

    r.clock.set(NOW + 3 * 86_400);
    let done = r.sync.run().await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].1.as_str(), "Fate");
    assert!(ended(&r, "Fate"));
    assert!(!ended(&r, "Dawn"));
    assert!(!ended(&r, "Standard"));
    assert!(
        !ended(&r, "Mirage"),
        "a failing realm list leaves its leagues alone"
    );
}

#[tokio::test]
async fn nothing_ends_on_an_empty_list_or_one_the_rate_source_still_calls_current() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Dawn"]);
    r.sync.run().await.unwrap();
    r.clock.set(NOW + 10 * 86_400);
    list(&r, Realm::Poe2, &[]);
    let none = r.sync.run().await.unwrap();
    assert_eq!(none.len(), 0);
    list(&r, Realm::Poe2, &["Dawn"]);
    r.lists
        .scout
        .lock()
        .unwrap()
        .insert(Realm::Poe2, vec!["Fate".into()]);
    r.sync.run().await.unwrap();
    assert!(!ended(&r, "Fate"));
    r.lists.scout.lock().unwrap().clear();
    r.sync.run().await.unwrap();
    assert!(ended(&r, "Fate"));
}

#[tokio::test]
async fn with_no_stored_rates_the_site_order_rule_applies_exactly() {
    // Site order: 7 chaos, 8 chaos, 9 chaos, 1 exalted, 2 exalted, then a mirror (6th).
    let mut rows: Vec<_> = (0..5)
        .map(|n| {
            (
                if n < 3 {
                    7.0 + f64::from(n)
                } else {
                    f64::from(n - 2)
                },
                if n < 3 { "chaos" } else { "exalted" },
                None,
            )
        })
        .collect();
    rows.push((1.0, "mirror", None));
    let (fill, snapshots) = filler(
        StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)]),
        unpriced(&rows),
    );
    assert_eq!(fill.run().await.unwrap().filled, 1);
    let (_, f) = snapshots.filled.lock().unwrap()[0].clone();
    assert_eq!(f.unconverted, 1);
    assert_eq!(
        f.listings.last(),
        Some(&(6, None)),
        "unconverted listings go last"
    );
    assert_eq!(f.median, 70.0, "5 cheapest: 1, 2, 70, 80, 90");
}

#[tokio::test]
async fn an_unrated_listing_among_the_sites_first_five_keeps_the_gap() {
    let snap = unpriced(&[
        (1.0, "exalted", None),
        (1.0, "mirror", None),
        (2.0, "exalted", None),
    ]);
    let (fill, snapshots) = filler(StubRateSource::with(Realm::Poe2, 300.0, &[]), snap);
    assert_eq!(fill.run().await.unwrap().skipped, 1);
    assert_eq!(snapshots.filled.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn a_storage_failure_after_the_search_defers_it_too() {
    let r = rig();
    r.searches.add(search(1, 0));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Repo(RepoError::Database("busy".into()))));
    let step = r.scheduler.step().await;
    assert!(
        matches!(step, Step::Retry { retry_in_s: 60, .. }),
        "{step:?}"
    );
    assert_eq!(r.scheduler.step().await, Step::Idle);
}

#[tokio::test]
async fn nothing_ends_while_the_rate_source_list_is_down() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Dawn"]);
    r.sync.run().await.unwrap();
    r.clock.set(NOW + 10 * 86_400);
    list(&r, Realm::Poe2, &["Dawn"]);
    *r.lists.scout_down.lock().unwrap() = true;
    let none = r.sync.run().await.unwrap();
    assert_eq!(none.len(), 0);
    assert!(!ended(&r, "Fate"));
}

#[tokio::test]
async fn a_search_viewed_exactly_14_days_ago_is_still_refreshed() {
    let r = rig();
    r.searches.add(search(1, DORMANT_AFTER_S));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    assert_eq!(
        r.searches.get(SearchId(1)).unwrap().state,
        SearchState::Active
    );
}

#[tokio::test]
async fn a_page_of_only_busy_searches_ends_the_slot_as_busy() {
    let r = rig();
    for n in 1..=3 {
        r.searches.add(search(n, HOUR));
        r.pricing
            .script
            .lock()
            .unwrap()
            .push_back(Err(PricingError::InFlight));
    }
    assert!(matches!(r.scheduler.step().await, Step::Busy(_)));
    assert_eq!(
        r.pricing.calls.lock().unwrap().len(),
        3,
        "each looked at once"
    );
}

/// A rate source that remembers what it was asked.
struct RecordingRates {
    table: poe_trade_tracker_domain::RateTable,
    asked: std::sync::Mutex<
        Vec<(
            Vec<poe_trade_tracker_domain::CurrencyId>,
            std::time::SystemTime,
        )>,
    >,
}

#[async_trait]
impl crate::port::rate_source::RateSource for RecordingRates {
    async fn current(
        &self,
        _realm: Realm,
        _league: &str,
    ) -> Result<poe_trade_tracker_domain::RateTable, crate::port::rate_source::RateError> {
        Ok(self.table.clone())
    }

    async fn at(
        &self,
        _realm: Realm,
        _league: &str,
        currencies: &[poe_trade_tracker_domain::CurrencyId],
        time: std::time::SystemTime,
    ) -> Result<Option<poe_trade_tracker_domain::RateTable>, crate::port::rate_source::RateError>
    {
        self.asked.lock().unwrap().push((currencies.to_vec(), time));
        Ok(Some(self.table.clone()))
    }
}

fn filler_of(
    rates: Arc<dyn crate::port::rate_source::RateSource>,
    snaps: Vec<UnpricedSnapshot>,
    batch: u32,
) -> (NoRatesFill, Arc<MemSnapshots>, Arc<FixedClock>) {
    let snapshots = Arc::new(MemSnapshots::default());
    *snapshots.unpriced.lock().unwrap() = snaps;
    let clock = Arc::new(FixedClock::at(NOW));
    let fill = NoRatesFill::new(
        snapshots.clone(),
        rates,
        clock.clone(),
        FillConfig {
            deadline_s: 7 * 86_400,
            batch,
            retry_after_s: 3_600,
        },
    );
    (fill, snapshots, clock)
}

fn snapshot_no(id: i64, listings: &[(f64, &str, Option<f64>)]) -> UnpricedSnapshot {
    UnpricedSnapshot {
        id: SnapshotId(id),
        ..unpriced(listings)
    }
}

#[tokio::test]
async fn the_fill_asks_history_once_per_currency_at_the_snapshots_time() {
    let StubRateSource(Ok(table)) = StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)])
    else {
        unreachable!()
    };
    let rates = Arc::new(RecordingRates {
        table,
        asked: std::sync::Mutex::default(),
    });
    let snap = unpriced(&[
        (1.0, "chaos", None),
        (2.0, "chaos", None),
        (1.0, "divine", None),
    ]);
    let (fill, _, _) = filler_of(rates.clone(), vec![snap.clone()], 5);
    assert_eq!(fill.run().await.unwrap().filled, 1);
    let asked = rates.asked.lock().unwrap();
    let names: Vec<_> = asked[0].0.iter().map(|c| c.as_str().to_string()).collect();
    assert_eq!(names, ["chaos", "divine"]);
    let secs = u64::try_from(snap.taken_at).unwrap();
    assert_eq!(
        asked[0].1,
        std::time::UNIX_EPOCH + Duration::from_secs(secs)
    );
}

#[tokio::test]
async fn a_batch_ends_when_filled_and_skipped_reach_its_size() {
    let rates = Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[]));
    let gap = snapshot_no(1, &[(1.0, "mirror", None), (1.0, "exalted", Some(1.0))]);
    let ok = |id| snapshot_no(id, &[(1.0, "exalted", None)]);
    let (fill, snapshots, _) = filler_of(rates, vec![gap, ok(2), ok(3)], 2);
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (1, 1));
    assert_eq!(snapshots.filled.lock().unwrap().len(), 1, "the third waits");

    let rates = Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[]));
    let (fill, snapshots, _) = filler_of(rates, vec![ok(1), ok(2)], 1);
    assert_eq!(fill.run().await.unwrap().filled, 1);
    assert_eq!(snapshots.filled.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_skipped_snapshot_is_asked_again_once_its_wait_is_over() {
    let rates = Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[]));
    let gap = snapshot_no(1, &[(1.0, "mirror", None), (1.0, "exalted", Some(1.0))]);
    let (fill, _, clock) = filler_of(rates, vec![gap], 5);
    assert_eq!(fill.run().await.unwrap().skipped, 1);
    clock.set(NOW + 3_599);
    assert_eq!(fill.run().await.unwrap().skipped, 0, "still waiting");
    clock.set(NOW + 3_600);
    assert_eq!(fill.run().await.unwrap().skipped, 1, "the wait is over");
}

#[tokio::test]
async fn with_some_stored_rates_an_unpriceable_listing_leaves_a_gap_even_past_the_fifth() {
    let mut rows = vec![(1.0, "exalted", Some(1.0)); 5];
    rows.push((1.0, "mirror", None));
    let rates = Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[]));
    let (fill, snapshots, _) = filler_of(rates, vec![unpriced(&rows)], 5);
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (0, 1));
    assert!(snapshots.filled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_leagues_that_can_end_end() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Standard", "Dawn"]);
    r.sync.run().await.unwrap();
    r.clock.set(NOW + 10 * 86_400);
    list(&r, Realm::Poe2, &["Dawn"]);
    let done = r.sync.run().await.unwrap();
    assert_eq!(done.len(), 1, "Standard is permanent");
    assert!(!ended(&r, "Standard"));
    r.clock.set(NOW + 20 * 86_400);
    list(&r, Realm::Poe2, &["Dawn"]);
    assert!(r.sync.run().await.unwrap().is_empty(), "Fate ended once");
}

#[tokio::test]
async fn a_waiting_snapshot_that_left_the_list_does_not_widen_the_batch() {
    let rates = Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[]));
    let gap = snapshot_no(1, &[(1.0, "mirror", None), (1.0, "exalted", Some(1.0))]);
    let ok = |id| snapshot_no(id, &[(1.0, "exalted", None)]);
    let (fill, snapshots, _) = filler_of(rates, vec![gap], 1);
    assert_eq!(fill.run().await.unwrap().skipped, 1);
    // The waiting one is gone, so the query's limit (batch + 1) hands back two fresh rows.
    *snapshots.unpriced.lock().unwrap() = vec![ok(2), ok(3)];
    assert_eq!(fill.run().await.unwrap().filled, 1);
    assert_eq!(snapshots.filled.lock().unwrap().len(), 1);
}

fn script_all(r: &Rig, steps: Vec<Result<(), PricingError>>) {
    r.pricing.script.lock().unwrap().extend(steps);
}

fn too_soon() -> Result<(), PricingError> {
    Err(PricingError::TooSoon { earliest: NOW + 99 })
}

#[tokio::test]
async fn a_busy_search_after_the_held_cap_ends_the_slot() {
    let r = rig();
    for n in 1..=102 {
        r.searches.add(search(n, HOUR));
    }
    let mut steps: Vec<_> = (0..100).map(|_| too_soon()).collect();
    steps.push(Err(PricingError::InFlight));
    script_all(&r, steps);
    assert!(matches!(r.scheduler.step().await, Step::Busy(_)));
    assert_eq!(r.pricing.calls.lock().unwrap().len(), 101);
}

#[tokio::test]
async fn busy_searches_count_towards_the_held_cap() {
    let r = rig();
    for n in 1..=102 {
        r.searches.add(search(n, HOUR));
    }
    let mut steps: Vec<_> = (0..99).map(|_| too_soon()).collect();
    steps.push(Err(PricingError::InFlight));
    steps.push(too_soon());
    script_all(&r, steps);
    assert!(matches!(r.scheduler.step().await, Step::Held(_)));
    assert_eq!(r.pricing.calls.lock().unwrap().len(), 101);
}
