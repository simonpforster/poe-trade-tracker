//! The scheduler's loop under paused time, and the repository methods the jobs use,
//! over a real `SQLite` file. No network.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;
use tokio::time::Instant;

use poe_trade_tracker_adapter::background::{every, run_item_types_sync, run_scheduler, supervise};
use poe_trade_tracker_adapter::connect_database;
use poe_trade_tracker_adapter::outbound::persistence::{
    SqliteLeagueRepository, SqliteSearchRepository, SqliteSnapshotRepository,
};
use poe_trade_tracker_application::port::clock::Clock;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::search_repo::{
    Demand, DueSearch, SearchId, SearchRepository,
};
use poe_trade_tracker_application::port::snapshot_repo::{
    FilledSnapshot, ListingToStore, SearchUpdate, SnapshotId, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_application::port::trade_search::TradeError;
use poe_trade_tracker_application::testing::{
    FixedBudget, MemSearches, RecordingPricing, StubTradeItems,
};
use poe_trade_tracker_application::usecase::items::{ItemCatalog, ItemSync};
use poe_trade_tracker_application::usecase::scheduler::Scheduler;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::items::{ItemCategory, ItemEntry, ItemList};
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::state::SearchState;

const T0: i64 = 1_800_000_000;

/// Unix time that moves with tokio's (paused) clock.
struct TokioClock(Instant);

impl TokioClock {
    fn new() -> Self {
        Self(Instant::now())
    }
}

impl Clock for TokioClock {
    fn now(&self) -> i64 {
        T0 + i64::try_from(self.0.elapsed().as_secs()).unwrap()
    }
}

fn due(n: i64, score: i64) -> DueSearch {
    DueSearch {
        id: SearchId(n),
        search: Search::new(
            Realm::Poe2,
            League::new("Fate").unwrap(),
            json!({"query": {"type": format!("Orb {n}")}}),
        )
        .unwrap(),
        state: SearchState::Active,
        interval_s: 86_400,
        next_due: T0 - 1_000,
        last_view: T0,
        demand_score: score,
    }
}

async fn run_for(per_hour: f64, searches: usize, score: i64, span: Duration) -> Vec<i64> {
    let clock = Arc::new(TokioClock::new());
    let mem = Arc::new(MemSearches::default());
    for n in 1..=i64::try_from(searches).unwrap() {
        mem.add(due(n, score));
    }
    let pricing = Arc::new(RecordingPricing::new(mem.clone(), clock.clone()));
    let scheduler = Arc::new(Scheduler::new(
        mem,
        pricing.clone(),
        Arc::new(FixedBudget::of(per_hour)),
        clock,
    ));
    let (stop, rx) = watch::channel(());
    let task = tokio::spawn(run_scheduler(scheduler, rx));
    tokio::time::sleep(span).await;
    drop(stop);
    task.await.unwrap();
    let calls = pricing.calls.lock().unwrap();
    calls.iter().map(|c| c.3).collect()
}

#[tokio::test(start_paused = true)]
async fn many_due_searches_are_still_spread_evenly_within_the_budget() {
    // 90 an hour sustained: 67.5 for the scheduled share, one every 53 seconds.
    // 500 searches are due at once; none may be paid for in a burst.
    let times = run_for(90.0, 500, 50, Duration::from_hours(2)).await;
    assert!(
        times.len() <= 135,
        "{} searches in 2 hours is over the share",
        times.len()
    );
    assert!(
        times.len() >= 130,
        "the budget should be used: {}",
        times.len()
    );
    for pair in times.windows(2) {
        assert!(pair[1] - pair[0] >= 53, "a burst: {pair:?}");
    }
    // And in any hour, never above the share.
    for start in times.iter().copied() {
        let in_hour = times
            .iter()
            .filter(|t| (start..start + 3_600).contains(t))
            .count();
        assert!(in_hour <= 68, "{in_hour} in the hour from {start}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_pace_follows_the_budget_the_site_reports() {
    let slow = run_for(30.0, 100, 0, Duration::from_hours(1)).await;
    let fast = run_for(120.0, 100, 0, Duration::from_hours(1)).await;
    assert!(slow.len() <= 23 && slow.len() >= 20, "{}", slow.len());
    assert!(fast.len() <= 91 && fast.len() >= 88, "{}", fast.len());
}

#[tokio::test(start_paused = true)]
async fn nothing_due_means_nothing_priced_and_no_catching_up_later() {
    let clock = Arc::new(TokioClock::new());
    let mem = Arc::new(MemSearches::default());
    let mut later = due(1, 0);
    later.next_due = T0 + 3_600;
    mem.add(later);
    mem.add(due(2, 0));
    mem.add(due(3, 0));
    let pricing = Arc::new(RecordingPricing::new(mem.clone(), clock.clone()));
    let scheduler = Arc::new(Scheduler::new(
        mem,
        pricing.clone(),
        Arc::new(FixedBudget::of(90.0)),
        clock,
    ));
    let (stop, rx) = watch::channel(());
    let task = tokio::spawn(run_scheduler(scheduler, rx));
    // Two slots pass: the two due ones are priced; the third isn't due until later.
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(pricing.calls.lock().unwrap().len(), 2);
    drop(stop);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_periodic_job_runs_at_once_then_every_period_and_stops_on_drop() {
    let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let (stop, rx) = watch::channel(());
    let counter = runs.clone();
    let task = tokio::spawn(every(Duration::from_mins(1), rx, move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    tokio::time::sleep(Duration::from_secs(150)).await;
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(stop);
    task.await.unwrap();
}

struct Db {
    searches: SqliteSearchRepository,
    snapshots: SqliteSnapshotRepository,
    leagues: SqliteLeagueRepository,
    _dir: tempfile::TempDir,
}

async fn db() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("jobs.db")).await.unwrap();
    Db {
        searches: SqliteSearchRepository::new(pool.clone()),
        snapshots: SqliteSnapshotRepository::new(pool.clone()),
        leagues: SqliteLeagueRepository::new(pool),
        _dir: dir,
    }
}

fn search(item: &str) -> Search {
    Search::new(
        Realm::Poe2,
        League::new("Fate").unwrap(),
        json!({"query": {"type": item}}),
    )
    .unwrap()
}

#[tokio::test]
async fn defer_dormancy_scores_and_wake() {
    let d = db().await;
    let id = d
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    d.searches.register(&search("B"), 900, T0).await.unwrap();

    d.searches.defer(id, T0 + 600).await.unwrap();
    let due = d.searches.next_due(T0 + 100, 10).await.unwrap();
    assert_eq!(due.len(), 1, "A was deferred");
    assert_eq!((due[0].last_view, due[0].demand_score), (T0, 0));

    d.searches
        .record_demand(
            T0.div_euclid(86_400),
            &[Demand {
                search: id,
                clients: 12,
            }],
            T0,
        )
        .await
        .unwrap();
    let mut scores = d.searches.active_scores().await.unwrap();
    scores.sort_unstable();
    assert_eq!(scores, [0, 12]);

    d.searches.set_dormant(id).await.unwrap();
    assert_eq!(d.searches.active_scores().await.unwrap(), [0]);
    assert!(
        d.searches
            .next_due(T0 + 10_000, 10)
            .await
            .unwrap()
            .iter()
            .all(|s| s.id != id)
    );
    // Not due, not refreshed: a view wakes it, due now at 24 h.
    d.searches
        .record_demand(
            T0.div_euclid(86_400),
            &[Demand {
                search: id,
                clients: 13,
            }],
            T0 + 50_000,
        )
        .await
        .unwrap();
    let woken = d
        .searches
        .next_due(T0 + 50_000, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == id)
        .expect("awake and due");
    assert_eq!(
        (woken.state, woken.interval_s),
        (SearchState::Active, 86_400)
    );
}

#[tokio::test]
async fn a_search_set_to_ended_is_not_woken_by_a_view() {
    let d = db().await;
    let id = d
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    d.leagues
        .mark_ended(Realm::Poe2, &League::new("Fate").unwrap(), T0)
        .await
        .unwrap();
    d.searches
        .record_demand(
            T0.div_euclid(86_400),
            &[Demand {
                search: id,
                clients: 5,
            }],
            T0,
        )
        .await
        .unwrap();
    assert_eq!(d.searches.next_due(T0 + 1, 10).await.unwrap().len(), 0);
}

async fn seed_unpriced(d: &Db, id: SearchId) -> (SnapshotId, SnapshotId) {
    let listing = |n: &str, amount: f64, currency: &str, rate: Option<f64>| ListingToStore {
        listing_id: n.into(),
        seller: None,
        listed_at: Some(T0),
        amount,
        currency: currency.into(),
        rate,
        item: None,
    };
    let stored = |at: i64, outcome: Outcome, listings: Vec<ListingToStore>| SnapshotToStore {
        search: id,
        taken_at: at,
        outcome,
        total: 3,
        median: None,
        cheapest: None,
        base_per_divine: None,
        unconverted: 2,
        listings,
    };
    let update = SearchUpdate {
        state: SearchState::Active,
        next_due: T0 + 900,
    };
    let old = d
        .snapshots
        .append(
            &stored(
                T0 - 9 * 86_400,
                Outcome::NoRates,
                vec![listing("old", 1.0, "chaos", None)],
            ),
            update,
        )
        .await
        .unwrap();
    let new = d
        .snapshots
        .append(
            &stored(
                T0,
                Outcome::NoRates,
                vec![
                    listing("a", 7.0, "exalted", Some(1.0)),
                    listing("b", 2.0, "divine", None),
                    listing("c", 3.0, "chaos", None),
                ],
            ),
            update,
        )
        .await
        .unwrap();
    d.snapshots
        .append(&stored(T0 + 1, Outcome::NoListings, vec![]), update)
        .await
        .unwrap();

    (old, new)
}

#[tokio::test]
async fn unpriced_snapshots_are_filled_once_and_reranked() {
    let d = db().await;
    let id = d
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let (_, new) = seed_unpriced(&d, id).await;

    let found = d.snapshots.unpriced(T0 - 7 * 86_400, 10).await.unwrap();
    assert_eq!(
        found.len(),
        1,
        "the old one is past the deadline, the other is priced"
    );
    assert_eq!(found[0].id, new);
    assert_eq!(
        (found[0].realm, found[0].league.as_str()),
        (Realm::Poe2, "Fate")
    );
    assert_eq!(found[0].listings.len(), 3);
    assert_eq!(found[0].listings[1].rate, None);

    let filled = FilledSnapshot {
        median: 30.0,
        cheapest: 7.0,
        base_per_divine: 300.0,
        unconverted: 0,
        listings: vec![(1, Some(1.0)), (3, Some(10.0)), (2, Some(300.0))],
    };
    assert!(d.snapshots.fill(new, &filled).await.unwrap());
    assert!(
        !d.snapshots.fill(new, &filled).await.unwrap(),
        "frozen after the first fill"
    );
    assert_eq!(
        d.snapshots
            .unpriced(T0 - 7 * 86_400, 10)
            .await
            .unwrap()
            .len(),
        0
    );
    let latest = d.snapshots.latest_many(&[id]).await.unwrap()[&id].clone();
    assert_eq!(latest.outcome, Outcome::NoListings);
    let history = d
        .snapshots
        .history(
            id,
            T0 - 10,
            T0 + 1,
            poe_trade_tracker_domain::snapshot::Resolution::Minutes15,
        )
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].median, Some(30.0));
}

#[tokio::test]
async fn the_league_list_notes_when_a_league_was_last_listed() {
    let d = db().await;
    let fate = League::new("Fate").unwrap();
    let dawn = League::new("Dawn").unwrap();
    d.leagues
        .note_listed(Realm::Poe2, &[fate.clone(), dawn.clone()], T0)
        .await
        .unwrap();
    d.leagues
        .note_listed(Realm::Poe2, std::slice::from_ref(&dawn), T0 + 100)
        .await
        .unwrap();
    let rows = d.leagues.list().await.unwrap();
    let listed = |name: &str| {
        rows.iter()
            .find(|l| l.league.as_str() == name)
            .unwrap()
            .last_listed
    };
    assert_eq!(listed("Fate"), Some(T0));
    assert_eq!(listed("Dawn"), Some(T0 + 100));
}

#[tokio::test]
async fn ending_a_league_sets_its_searches_to_ended() {
    let d = db().await;
    let id = d
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    d.leagues
        .mark_ended(Realm::Poe2, &League::new("Fate").unwrap(), T0 + 5)
        .await
        .unwrap();
    assert_eq!(d.searches.next_due(T0 + 10, 10).await.unwrap().len(), 0);
    assert_eq!(d.searches.active_scores().await.unwrap().len(), 0);
    let record = d
        .searches
        .find(&search("A").public_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((record.id, record.state), (id, SearchState::Ended));
}

#[tokio::test(start_paused = true)]
async fn a_panicking_loop_is_logged_and_started_again() {
    let runs = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let (stop, rx) = watch::channel(());
    let counter = runs.clone();
    let task = supervise("test", rx, move |stop| {
        let counter = counter.clone();
        async move {
            let run = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(run >= 2, "a panic on purpose");
            let mut stop = stop;
            let _ = stop.changed().await;
        }
    });
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 3);
    drop(stop);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_panic_inside_a_scheduler_step_does_not_end_the_scheduler() {
    use async_trait::async_trait;
    use poe_trade_tracker_application::port::trade_search::TradePriority;
    use poe_trade_tracker_application::usecase::pricing::{
        PriceSearch, PricedSnapshot, PricingError,
    };

    struct Panics(std::sync::atomic::AtomicU32);
    #[async_trait]
    impl PriceSearch for Panics {
        async fn price(
            &self,
            _: &DueSearch,
            _: TradePriority,
        ) -> Result<PricedSnapshot, PricingError> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(n > 0, "a panic on purpose");
            Ok(PricedSnapshot {
                id: SnapshotId(1),
                outcome: Outcome::Priced,
                total: 0,
                median: None,
                cheapest: None,
            })
        }
    }
    let clock = Arc::new(TokioClock::new());
    let mem = Arc::new(MemSearches::default());
    mem.add(due(1, 0));
    let pricing = Arc::new(Panics(std::sync::atomic::AtomicU32::new(0)));
    let scheduler = Arc::new(Scheduler::new(
        mem,
        pricing.clone(),
        Arc::new(FixedBudget::of(90.0)),
        clock,
    ));
    let (stop, rx) = watch::channel(());
    let task = supervise("scheduler", rx, move |stop| {
        run_scheduler(scheduler.clone(), stop)
    });
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(
        pricing.0.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "it ran again after the panic"
    );
    drop(stop);
    task.await.unwrap();
}

#[tokio::test]
async fn wakes_are_capped_at_30_an_hour_and_the_rest_wait_for_a_later_flush() {
    let d = db().await;
    let day = T0.div_euclid(86_400);
    let mut ids = Vec::new();
    for n in 0..35 {
        let id = d
            .searches
            .register(&search(&format!("S{n}")), 900, T0)
            .await
            .unwrap()
            .search
            .id;
        d.searches.set_dormant(id).await.unwrap();
        ids.push(id);
    }
    let views: Vec<Demand> = ids
        .iter()
        .map(|id| Demand {
            search: *id,
            clients: 1,
        })
        .collect();
    d.searches
        .record_demand(day, &views, T0 + 10)
        .await
        .unwrap();
    assert_eq!(d.searches.next_due(T0 + 20, 100).await.unwrap().len(), 30);
    // Still inside the hour: no more wakes.
    d.searches
        .record_demand(day, &views, T0 + 1_800)
        .await
        .unwrap();
    assert_eq!(
        d.searches.next_due(T0 + 1_900, 100).await.unwrap().len(),
        30
    );
    // The window has passed: the rest wake.
    d.searches
        .record_demand(day, &views, T0 + 4_000)
        .await
        .unwrap();
    assert_eq!(d.searches.active_scores().await.unwrap().len(), 35);
}

fn names(first: &str) -> ItemList {
    ItemList {
        categories: vec![ItemCategory {
            id: "gem".into(),
            label: "Gems".into(),
            entries: vec![ItemEntry {
                base_type: first.into(),
                name: None,
            }],
        }],
    }
}

fn first_type(catalog: &ItemCatalog) -> String {
    catalog.get(Realm::Poe2).unwrap().list.categories[0].entries[0]
        .base_type
        .clone()
}

#[tokio::test(start_paused = true)]
async fn item_names_are_fetched_at_start_then_daily_and_a_failure_keeps_the_copy() {
    let stub = Arc::new(StubTradeItems::answering([
        Ok(names("Arc")),
        // The day's refresh fails, then the retries: a minute, then two.
        Err(TradeError::Unavailable("down".into())),
        Err(TradeError::Unavailable("down".into())),
        Ok(names("Spark")),
    ]));
    let catalog = Arc::new(ItemCatalog::default());
    let sync = Arc::new(ItemSync::new(
        stub.clone(),
        catalog.clone(),
        Arc::new(TokioClock::new()),
    ));
    let (stop, rx) = watch::channel(());
    let day = Duration::from_hours(24);
    let task = tokio::spawn(run_item_types_sync(
        sync,
        Realm::Poe2,
        Duration::ZERO,
        day,
        rx,
    ));

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(stub.calls.lock().unwrap().len(), 1, "once at start");
    assert_eq!(first_type(&catalog), "Arc");

    tokio::time::sleep(Duration::from_mins(1439)).await;
    assert_eq!(
        stub.calls.lock().unwrap().len(),
        1,
        "nothing before the day is up"
    );

    tokio::time::sleep(Duration::from_secs(70)).await;
    assert_eq!(
        stub.calls.lock().unwrap().len(),
        2,
        "the daily fetch failed"
    );
    assert_eq!(first_type(&catalog), "Arc", "the last good copy stays");

    // Retry after 1 minute fails too; the next waits 2 minutes.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(stub.calls.lock().unwrap().len(), 3);
    tokio::time::sleep(Duration::from_secs(100)).await;
    assert_eq!(stub.calls.lock().unwrap().len(), 3, "the backoff doubled");
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(stub.calls.lock().unwrap().len(), 4);
    assert_eq!(first_type(&catalog), "Spark");

    drop(stop);
    task.await.unwrap();
}
