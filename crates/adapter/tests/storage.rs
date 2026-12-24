//! The repositories and the pricing use case against a real `SQLite` file, with a stub
//! trade site and stub rates (no network).

use std::sync::Arc;

use serde_json::json;
use sqlx::SqlitePool;

use poe_trade_tracker_adapter::connect_database;
use poe_trade_tracker_adapter::outbound::persistence::{
    SqliteLeagueRepository, SqliteSearchRepository, SqliteSnapshotRepository,
};
use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::search_repo::{
    BrowseSort, Cursor, DueSearch, SearchId, SearchRecord, SearchRepository,
};
use poe_trade_tracker_application::port::snapshot_repo::{
    ListingToStore, MAX_BATCH, SearchUpdate, SellerAccount, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_application::port::trade_search::{
    SearchListings, TradeError, TradePriority,
};
use poe_trade_tracker_application::testing::{
    FixedClock, StubRateSource, StubTradeSearch, listing,
};
use poe_trade_tracker_application::usecase::pricing::{PriceSearch, PricingService};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::item::Item;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::{Outcome, Resolution};
use poe_trade_tracker_domain::state::SearchState;

const T0: i64 = 1_800_000_000;

struct Fixture {
    pool: SqlitePool,
    searches: SqliteSearchRepository,
    snapshots: Arc<SqliteSnapshotRepository>,
    leagues: SqliteLeagueRepository,
    _dir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("storage.db"))
        .await
        .unwrap();
    Fixture {
        searches: SqliteSearchRepository::new(pool.clone()),
        snapshots: Arc::new(SqliteSnapshotRepository::new(pool.clone())),
        leagues: SqliteLeagueRepository::new(pool.clone()),
        pool,
        _dir: dir,
    }
}

fn search_in(league: &str, item: &str) -> Search {
    Search::new(
        Realm::Poe2,
        League::new(league).unwrap(),
        json!({"query": {"type": item}}),
    )
    .unwrap()
}

fn search(item: &str) -> Search {
    search_in("Fate of the Vaal", item)
}

fn pricing(
    f: &Fixture,
    answers: Vec<Result<SearchListings, TradeError>>,
    clock: &Arc<FixedClock>,
) -> PricingService {
    PricingService::new(
        Arc::new(StubTradeSearch::answering(answers)),
        Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)])),
        f.snapshots.clone(),
        clock.clone(),
    )
}

macro_rules! found {
    ($listings:expr) => {
        Ok(SearchListings {
            total: 25,
            listings: $listings,
        })
    };
}

async fn count(pool: &SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn register_is_idempotent_and_starts_pending_and_due() {
    let f = fixture().await;
    let one = search("Divine Orb");
    let first = f.searches.register(&one, 900, T0).await.unwrap();
    assert!(first.created);
    assert_eq!(first.search.state, SearchState::Pending);
    assert_eq!((first.search.next_due, first.search.interval_s), (T0, 900));
    assert_eq!(first.search.public_id, one.public_id());
    assert_eq!(first.search.label, "Divine Orb");

    let again = f.searches.register(&one, 3_600, T0 + 50).await.unwrap();
    assert!(!again.created);
    assert_eq!(
        again.search, first.search,
        "an existing search is returned unchanged"
    );
    assert_eq!(count(&f.pool, "searches").await, 1);
    assert_eq!(count(&f.pool, "leagues").await, 1);

    let found = f.searches.find(&one.public_id()).await.unwrap().unwrap();
    assert_eq!(found, first.search);
    assert_eq!(f.searches.find(&[0; 16]).await.unwrap(), None);
}

#[tokio::test]
async fn registering_in_an_ended_league_starts_ended() {
    let f = fixture().await;
    let league = League::new("Old").unwrap();
    f.leagues.ensure(Realm::Poe2, &league, T0).await.unwrap();
    f.leagues
        .mark_ended(Realm::Poe2, &league, T0 + 1)
        .await
        .unwrap();
    let late = f
        .searches
        .register(&search_in("Old", "Chaos Orb"), 900, T0 + 2)
        .await
        .unwrap();
    assert_eq!(late.search.state, SearchState::Ended);
    assert_eq!(f.searches.next_due(T0 + 99, 10).await.unwrap().len(), 0);
}

#[tokio::test]
async fn pricing_stores_a_snapshot_and_moves_the_search_on() {
    let f = fixture().await;
    let s = search("Divine Orb");
    f.searches.register(&s, 900, T0).await.unwrap();

    let due = f.searches.next_due(T0, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        due[0].search.hash(),
        s.hash(),
        "the stored query rebuilds the same search"
    );

    let clock = Arc::new(FixedClock::at(T0 + 5));
    let service = pricing(
        &f,
        vec![found!(vec![
            listing("b", 2.0, "divine", "SellerB#1"),
            listing("a", 4.0, "exalted", "SellerA#1"),
            listing("c", 1.0, "chaos", "SellerA#1"),
        ])],
        &clock,
    );
    let done = service
        .price(&due[0], TradePriority::Background)
        .await
        .unwrap();
    assert_eq!(
        (done.outcome, done.median, done.cheapest),
        (Outcome::Priced, Some(10.0), Some(4.0))
    );

    // Converted: c=10, a=4, b=600, so a, c, b.
    let id = due[0].id;
    let latest = f.snapshots.latest_many(&[id]).await.unwrap();
    let latest = latest[&id].clone();
    assert_eq!(
        (latest.taken_at, latest.outcome, latest.total),
        (T0 + 5, Outcome::Priced, 25)
    );
    assert_eq!(
        (latest.median, latest.cheapest, latest.base_per_divine),
        (Some(10.0), Some(4.0), Some(300.0))
    );

    let rows = f.snapshots.latest_listings(id).await.unwrap();
    let shown: Vec<_> = rows
        .iter()
        .map(|r| (r.rank, r.listing_id.as_str(), r.rate))
        .collect();
    assert_eq!(
        shown,
        [
            (1, "a", Some(1.0)),
            (2, "c", Some(10.0)),
            (3, "b", Some(300.0))
        ]
    );
    assert_eq!(rows[2].listed_at, Some(1_000));

    // Sellers are stored once, behind the listings, and the read shows none of it.
    assert_eq!(count(&f.pool, "sellers").await, 2);
    assert_eq!(count(&f.pool, "listings").await, 3);
    assert!(!format!("{rows:?} {latest:?}").contains("Seller"));

    let record = f.searches.find(&s.public_id()).await.unwrap().unwrap();
    assert_eq!(record.state, SearchState::Active);
    // The search's own interval is 15 minutes; the floor holds it out to 3 hours.
    assert_eq!(record.next_due, T0 + 5 + 10_800);
    assert_eq!(f.searches.next_due(T0 + 10_804, 10).await.unwrap().len(), 0);
    assert_eq!(f.searches.next_due(T0 + 10_805, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_repeated_listing_is_stored_once_across_snapshots() {
    let f = fixture().await;
    f.searches
        .register(&search("Divine Orb"), 900, T0)
        .await
        .unwrap();
    let due = f.searches.next_due(T0, 10).await.unwrap();
    let clock = Arc::new(FixedClock::at(T0));
    let same = || found!(vec![listing("a", 4.0, "exalted", "SellerA#1")]);
    let service = pricing(&f, vec![same(), same()], &clock);
    service
        .price(&due[0], TradePriority::Background)
        .await
        .unwrap();
    clock.set(T0 + 10_800);
    service
        .price(&due[0], TradePriority::Background)
        .await
        .unwrap();
    assert_eq!(count(&f.pool, "snapshots").await, 2);
    assert_eq!(count(&f.pool, "snapshot_listings").await, 2);
    assert_eq!(count(&f.pool, "listings").await, 1);
    assert_eq!(count(&f.pool, "sellers").await, 1);
}

#[tokio::test]
async fn no_rates_and_no_listings_and_expired_snapshots_round_trip() {
    let f = fixture().await;
    f.searches
        .register(&search("Divine Orb"), 900, T0)
        .await
        .unwrap();
    let due = f.searches.next_due(T0, 10).await.unwrap();
    let id = due[0].id;
    let clock = Arc::new(FixedClock::at(T0));
    let service = pricing(
        &f,
        vec![found!(vec![]), Err(TradeError::SearchExpired)],
        &clock,
    );
    let none = service
        .price(&due[0], TradePriority::Background)
        .await
        .unwrap();
    assert_eq!((none.outcome, none.total), (Outcome::NoListings, 0));
    assert_eq!(f.snapshots.latest_listings(id).await.unwrap().len(), 0);

    clock.set(T0 + 10_800);
    let gone = service
        .price(&due[0], TradePriority::Background)
        .await
        .unwrap();
    assert_eq!(gone.outcome, Outcome::Expired);
    let record = f
        .searches
        .find(&search("Divine Orb").public_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.state, SearchState::Expired);
    assert!(
        f.searches
            .next_due(T0 + 99_999, 10)
            .await
            .unwrap()
            .is_empty(),
        "expired is not refreshed"
    );

    let no_rates = PricingService::new(
        Arc::new(StubTradeSearch::answering([found!(vec![listing(
            "z", 3.0, "mirror", "S#1"
        )])])),
        Arc::new(StubRateSource::with(Realm::Poe2, 300.0, &[])),
        f.snapshots.clone(),
        Arc::new(FixedClock::at(T0 + 21_600)),
    );
    let gap = no_rates
        .price(&due[0], TradePriority::Background)
        .await
        .unwrap();
    assert_eq!((gap.outcome, gap.median), (Outcome::NoRates, None));
    let rows = f.snapshots.latest_listings(id).await.unwrap();
    assert_eq!((rows.len(), rows[0].rate), (1, None));
}

#[tokio::test]
async fn history_is_thinned_at_read_time() {
    let f = fixture().await;
    let reg = f
        .searches
        .register(&search("Divine Orb"), 900, T0)
        .await
        .unwrap();
    let id = reg.search.id;
    let hour = 1_799_996_400; // a whole hour, before T0
    for (n, median) in [(0, 5.0), (1, 9.0), (2, 7.0), (4, 100.0)] {
        let snapshot = SnapshotToStore {
            search: id,
            taken_at: hour + n * 900,
            outcome: Outcome::Priced,
            total: 10 * u32::try_from(n + 1).unwrap(),
            median: Some(median),
            cheapest: Some(median - 1.0),
            base_per_divine: Some(300.0),
            unconverted: 0,
            listings: vec![],
        };
        let next = SearchUpdate {
            state: SearchState::Active,
            next_due: hour,
            interval_s: 10_800,
        };
        f.snapshots.append(&snapshot, next).await.unwrap();
    }
    let points = f
        .snapshots
        .history(id, hour, hour + 7_200, Resolution::Hour1)
        .await
        .unwrap();
    assert_eq!(points.len(), 2);
    assert_eq!(
        (points[0].t, points[0].median, points[0].low, points[0].high),
        (hour, Some(7.0), Some(5.0), Some(9.0))
    );
    assert_eq!(points[0].total, 20);
    assert_eq!(points[1].t, hour + 3_600);

    let range = f
        .snapshots
        .history(id, hour, hour + 3_600, Resolution::Minutes15)
        .await
        .unwrap();
    assert_eq!(range.len(), 3, "the end of the range is exclusive");
    let backwards = f
        .snapshots
        .history(id, hour + 1, hour, Resolution::Day1)
        .await;
    assert_eq!(backwards.unwrap().len(), 0);
}

#[tokio::test]
async fn a_failed_append_leaves_nothing_behind() {
    let f = fixture().await;
    let reg = f
        .searches
        .register(&search("Divine Orb"), 900, T0)
        .await
        .unwrap();
    let mut snapshot = SnapshotToStore {
        search: reg.search.id,
        taken_at: T0,
        outcome: Outcome::Priced,
        total: 1,
        median: Some(1.0),
        cheapest: Some(1.0),
        base_per_divine: Some(300.0),
        unconverted: 0,
        listings: vec![],
    };
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0 + 900,
        interval_s: 10_800,
    };
    f.snapshots.append(&snapshot, next).await.unwrap();

    // Same search and time: the unique key refuses, after the listing rows went in.
    snapshot.listings = vec![listing_to_store("x")];
    assert!(matches!(
        f.snapshots.append(&snapshot, next).await,
        Err(RepoError::Duplicate(_))
    ));
    assert_eq!(
        (
            count(&f.pool, "snapshots").await,
            count(&f.pool, "listings").await
        ),
        (1, 0)
    );

    // A search that doesn't exist rolls the snapshot back too.
    snapshot.search = SearchId(999);
    assert!(f.snapshots.append(&snapshot, next).await.is_err());
    assert_eq!(
        (
            count(&f.pool, "snapshots").await,
            count(&f.pool, "sellers").await
        ),
        (1, 0)
    );
}

fn listing_to_store(id: &str) -> ListingToStore {
    ListingToStore {
        listing_id: id.into(),
        seller: Some(SellerAccount("S#1".into())),
        listed_at: None,
        amount: 1.0,
        currency: "exalted".into(),
        rate: Some(1.0),
        item: None,
    }
}

#[tokio::test]
async fn latest_for_many_returns_each_searchs_newest_and_caps_the_batch() {
    let f = fixture().await;
    let a = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let b = f
        .searches
        .register(&search("B"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let c = f
        .searches
        .register(&search("C"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0,
        interval_s: 10_800,
    };
    for (id, at, median) in [(a, T0, 1.0), (a, T0 + 900, 2.0), (b, T0 + 10, 3.0)] {
        let snapshot = SnapshotToStore {
            search: id,
            taken_at: at,
            outcome: Outcome::Priced,
            total: 1,
            median: Some(median),
            cheapest: Some(median),
            base_per_divine: None,
            unconverted: 0,
            listings: vec![],
        };
        f.snapshots.append(&snapshot, next).await.unwrap();
    }
    let latest = f.snapshots.latest_many(&[a, b, c]).await.unwrap();
    assert_eq!(latest.len(), 2, "c has no snapshot");
    assert_eq!(latest[&a].median, Some(2.0));
    assert_eq!(latest[&b].median, Some(3.0));
    assert_eq!(f.snapshots.latest_many(&[]).await.unwrap().len(), 0);
    let too_many = vec![a; MAX_BATCH + 1];
    assert!(matches!(
        f.snapshots.latest_many(&too_many).await,
        Err(RepoError::Invalid(_))
    ));
}

#[tokio::test]
async fn next_due_is_oldest_first_and_limited() {
    let f = fixture().await;
    for (n, item) in ["A", "B", "C"].into_iter().enumerate() {
        f.searches
            .register(&search(item), 900, T0 + i64::try_from(n).unwrap() * 10)
            .await
            .unwrap();
    }
    let due: Vec<DueSearch> = f.searches.next_due(T0 + 1_000, 2).await.unwrap();
    let labels: Vec<_> = due.iter().map(|d| d.search.label()).collect();
    assert_eq!(labels, ["A", "B"]);
    assert_eq!(
        f.searches.next_due(T0 + 15, 10).await.unwrap().len(),
        2,
        "C isn't due yet"
    );
}

#[tokio::test]
async fn browsing_pages_by_keyset_with_stable_ties() {
    let f = fixture().await;
    let mut ids = Vec::new();
    for (n, item) in ["A", "B", "C", "D", "E"].into_iter().enumerate() {
        let n = i64::try_from(n).unwrap();
        // Created at the same second in pairs, so ties exercise the id tiebreak.
        ids.push(
            f.searches
                .register(&search(item), 900, T0 + n / 2)
                .await
                .unwrap()
                .search,
        );
    }
    f.searches
        .register(&search_in("Other", "Z"), 900, T0)
        .await
        .unwrap();
    let league = League::new("Fate of the Vaal").unwrap();

    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = f
            .searches
            .browse(Realm::Poe2, &league, BrowseSort::Recent, after, 2)
            .await
            .unwrap();
        seen.extend(page.items.iter().map(|s| s.label.clone()));
        let Some(next) = page.next else { break };
        after = Cursor::decode(&next.encode());
        assert_eq!(after, Some(next));
    }
    assert_eq!(seen, ["E", "D", "C", "B", "A"]);

    // Viewed: D and B were viewed together, A later; E and C never were, so they go by
    // when they were registered.
    f.searches
        .record_views(&[ids[3].id, ids[1].id], T0 + 100)
        .await
        .unwrap();
    f.searches
        .record_views(&[ids[0].id], T0 + 200)
        .await
        .unwrap();
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = f
            .searches
            .browse(Realm::Poe2, &league, BrowseSort::Viewed, after, 2)
            .await
            .unwrap();
        seen.extend(page.items.iter().map(|s| (s.label.clone(), s.last_view)));
        let Some(next) = page.next else { break };
        after = Some(next);
    }
    let seen: Vec<_> = seen.iter().map(|(l, v)| (l.as_str(), *v)).collect();
    assert_eq!(
        seen,
        [
            ("A", T0 + 200),
            ("D", T0 + 100),
            ("B", T0 + 100),
            ("E", T0 + 2),
            ("C", T0 + 1)
        ]
    );
}

#[tokio::test]
async fn a_view_sets_last_view_and_never_lowers_it() {
    let f = fixture().await;
    let id = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    f.searches.record_views(&[id], T0 + 50).await.unwrap();
    f.searches.record_views(&[id], T0 + 20).await.unwrap();
    let record = f.searches.find(&search("A").public_id()).await.unwrap();
    assert_eq!(record.unwrap().last_view, T0 + 50);
}

#[tokio::test]
async fn ending_a_league_ends_its_searches_and_stays_ended() {
    let f = fixture().await;
    let a = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search;
    f.searches
        .register(&search_in("Other", "B"), 900, T0)
        .await
        .unwrap();
    let league = League::new("Fate of the Vaal").unwrap();
    f.leagues
        .mark_ended(Realm::Poe2, &league, T0 + 10)
        .await
        .unwrap();
    f.leagues
        .mark_ended(Realm::Poe2, &league, T0 + 20)
        .await
        .unwrap();

    let record = f.leagues.find(Realm::Poe2, &league).await.unwrap().unwrap();
    assert_eq!(
        record.ended_at,
        Some(T0 + 10),
        "ending twice keeps the first time"
    );
    assert_eq!(
        f.searches.find(&a.public_id).await.unwrap().unwrap().state,
        SearchState::Ended
    );
    assert_eq!(
        f.searches.next_due(T0 + 99, 10).await.unwrap().len(),
        1,
        "only Other is refreshed"
    );
    let leagues = f.leagues.list().await.unwrap();
    assert_eq!(leagues.len(), 2);

    // A snapshot taken as the league ended doesn't revive its search.
    let snapshot = SnapshotToStore {
        search: a.id,
        taken_at: T0 + 30,
        outcome: Outcome::NoListings,
        total: 0,
        median: None,
        cheapest: None,
        base_per_divine: None,
        unconverted: 0,
        listings: vec![],
    };
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0 + 900,
        interval_s: 10_800,
    };
    f.snapshots.append(&snapshot, next).await.unwrap();
    assert_eq!(
        f.searches.find(&a.public_id).await.unwrap().unwrap().state,
        SearchState::Ended
    );
}

#[tokio::test]
async fn a_snapshot_does_not_wake_a_dormant_search() {
    let f = fixture().await;
    let a = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search;
    sqlx::query("UPDATE searches SET state = 'dormant'")
        .execute(&f.pool)
        .await
        .unwrap();
    let snapshot = SnapshotToStore {
        search: a.id,
        taken_at: T0,
        outcome: Outcome::NoListings,
        total: 0,
        median: None,
        cheapest: None,
        base_per_divine: None,
        unconverted: 0,
        listings: vec![],
    };
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0 + 900,
        interval_s: 10_800,
    };
    f.snapshots.append(&snapshot, next).await.unwrap();
    assert_eq!(
        f.searches.find(&a.public_id).await.unwrap().unwrap().state,
        SearchState::Dormant
    );
}

async fn priced_at(f: &Fixture, id: SearchId, at: i64, next_due: i64) {
    let snapshot = SnapshotToStore {
        listings: vec![],
        ..stored(id, at, vec![])
    };
    let update = SearchUpdate {
        state: SearchState::Active,
        next_due,
        interval_s: 10_800,
    };
    f.snapshots.append(&snapshot, update).await.unwrap();
}

async fn state_of(f: &Fixture, id: SearchId) -> SearchRecord {
    f.searches
        .find(&f.searches_public(id).await)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn views_reset_the_dormancy_clock_and_wake_a_dormant_search_with_no_cap() {
    let f = fixture().await;
    let idle = f
        .searches
        .register(&search("Idle"), 900, T0 - 99)
        .await
        .unwrap()
        .search;
    let asleep = f
        .searches
        .register(&search("Asleep"), 900, T0 - 99)
        .await
        .unwrap()
        .search;
    let ended = f
        .searches
        .register(&search("Ended"), 900, T0 - 99)
        .await
        .unwrap()
        .search;
    sqlx::query("UPDATE searches SET state = 'dormant' WHERE id IN (?, ?)")
        .bind(asleep.id.0)
        .bind(ended.id.0)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE searches SET state = 'ended' WHERE id = ?")
        .bind(ended.id.0)
        .execute(&f.pool)
        .await
        .unwrap();
    // The dormant one was last snapshotted 1 h ago: it wakes at the floor, not at once.
    priced_at(&f, asleep.id, T0 - 3_600, T0 + 86_400).await;
    sqlx::query("UPDATE searches SET state = 'dormant' WHERE id = ?")
        .bind(asleep.id.0)
        .execute(&f.pool)
        .await
        .unwrap();
    f.searches
        .record_views(&[idle.id, asleep.id, ended.id, SearchId(9_999)], T0)
        .await
        .unwrap();

    assert_eq!(state_of(&f, idle.id).await.last_view, T0);
    let asleep = state_of(&f, asleep.id).await;
    assert_eq!(asleep.state, SearchState::Active);
    assert_eq!(
        (asleep.next_due, asleep.interval_s),
        (T0 - 3_600 + 10_800, 10_800),
        "the floor holds it out, joining the schedule as any search would"
    );
    assert_eq!(
        state_of(&f, ended.id).await.state,
        SearchState::Ended,
        "an ended league never wakes"
    );
}

#[tokio::test]
async fn a_view_brings_a_search_refreshed_less_often_back_to_three_hours_and_never_later() {
    let f = fixture().await;
    let mut ids = Vec::new();
    for item in ["day", "half", "soon", "fast", "fresh", "dormant", "backoff"] {
        let id = f
            .searches
            .register(&search(item), 3_600, T0)
            .await
            .unwrap()
            .search
            .id;
        // Priced at T0 and due a day on, at the 24 h interval.
        priced_at(&f, id, T0, T0 + 86_400).await;
        sqlx::query("UPDATE searches SET interval_s = 86400 WHERE id = ?")
            .bind(id.0)
            .execute(&f.pool)
            .await
            .unwrap();
        ids.push(id);
    }
    let [day, half, soon, fast, fresh, dormant, backoff] = ids[..] else {
        panic!()
    };
    // `half` is on 12 h; `soon` was due sooner than the floor would say; `fast` is on 3 h.
    sqlx::query("UPDATE searches SET interval_s = 43200, next_due = ? WHERE id = ?")
        .bind(T0 + 43_200)
        .bind(half.0)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE searches SET next_due = ? WHERE id = ?")
        .bind(T0 + 300)
        .bind(soon.0)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE searches SET interval_s = 10800, next_due = ? WHERE id = ?")
        .bind(T0 + 10_800)
        .bind(fast.0)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE searches SET state = 'dormant' WHERE id = ?")
        .bind(dormant.0)
        .execute(&f.pool)
        .await
        .unwrap();
    // A retry backoff set `next_due` past the interval: a view leaves it.
    f.searches.defer(backoff, T0 + 90_000).await.unwrap();

    let now = T0 + 2_000;
    f.searches.record_views(&ids, now).await.unwrap();
    // Last snapshot T0, so the floor puts it at T0 + 3 h, though `now` is sooner.
    assert_eq!(f.next_due(day).await, T0 + 10_800);
    assert_eq!(f.next_due(half).await, T0 + 10_800);
    assert_eq!(f.next_due(soon).await, T0 + 300, "never later");
    assert_eq!(f.next_due(fast).await, T0 + 10_800);
    assert_eq!(f.next_due(fresh).await, T0 + 10_800);
    assert_eq!(f.next_due(backoff).await, T0 + 90_000, "the backoff stays");
    for id in [day, half, soon, fresh, backoff] {
        assert_eq!(state_of(&f, id).await.interval_s, 10_800);
    }
    // A search viewed once the floor has passed is due at once, not in the past.
    f.searches.defer(day, T0 + 50_000).await.unwrap();
    sqlx::query("UPDATE searches SET interval_s = 21600, retry_due = 0 WHERE id = ?")
        .bind(day.0)
        .execute(&f.pool)
        .await
        .unwrap();
    f.searches.record_views(&[day], T0 + 20_000).await.unwrap();
    assert_eq!(f.next_due(day).await, T0 + 20_000, "now, the floor is past");
    // A pending search (no snapshot yet) keeps its `next_due`.
    let pending = f
        .searches
        .register(&search("pending"), 3_600, T0 + 5)
        .await
        .unwrap()
        .search
        .id;
    sqlx::query("UPDATE searches SET interval_s = 86400 WHERE id = ?")
        .bind(pending.0)
        .execute(&f.pool)
        .await
        .unwrap();
    f.searches.record_views(&[pending], T0 + 9).await.unwrap();
    assert_eq!(f.next_due(pending).await, T0 + 5);
}

impl Fixture {
    async fn searches_public(&self, id: SearchId) -> [u8; 16] {
        let raw: Vec<u8> = sqlx::query_scalar("SELECT public_id FROM searches WHERE id = ?")
            .bind(id.0)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        raw.try_into().unwrap()
    }

    async fn next_due(&self, id: SearchId) -> i64 {
        sqlx::query_scalar("SELECT next_due FROM searches WHERE id = ?")
            .bind(id.0)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

fn stored(search: SearchId, at: i64, listings: Vec<ListingToStore>) -> SnapshotToStore {
    SnapshotToStore {
        search,
        taken_at: at,
        outcome: Outcome::Priced,
        total: 1,
        median: Some(1.0),
        cheapest: Some(1.0),
        base_per_divine: Some(300.0),
        unconverted: 2,
        listings,
    }
}

#[tokio::test]
async fn hex_listing_ids_are_stored_as_32_bytes_and_read_back() {
    let f = fixture().await;
    let id = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let hex = "00ff10abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123";
    let odd = "not hex, but a listing id the site sent";
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0,
        interval_s: 10_800,
    };
    let rows = vec![listing_to_store(hex), listing_to_store(odd)];
    f.snapshots
        .append(&stored(id, T0, rows), next)
        .await
        .unwrap();

    let blobs: Vec<i64> = sqlx::query_scalar("SELECT length(listing_id) FROM listings ORDER BY id")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(blobs, [32, i64::try_from(odd.len()).unwrap()]);
    let read: Vec<_> = f
        .snapshots
        .latest_listings(id)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.listing_id)
        .collect();
    assert_eq!(read, [hex, odd]);

    // A 32-byte id that isn't hex would read back as decoded hex: its row is dropped, the rest kept.
    let clash = vec![
        listing_to_store("0123456789abcdefghijklmnopqrstuv"),
        listing_to_store("kept"),
    ];
    f.snapshots
        .append(&stored(id, T0 + 1, clash), next)
        .await
        .unwrap();
    let read = f.snapshots.latest_listings(id).await.unwrap();
    let shown: Vec<_> = read
        .iter()
        .map(|l| (l.rank, l.listing_id.as_str()))
        .collect();
    assert_eq!(shown, [(1, "kept")]);
    let uppercase = vec![listing_to_store(&hex.to_uppercase())];
    f.snapshots
        .append(&stored(id, T0 + 2, uppercase), next)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_unconverted_count_is_kept() {
    let f = fixture().await;
    let id = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0,
        interval_s: 10_800,
    };
    f.snapshots
        .append(&stored(id, T0, vec![]), next)
        .await
        .unwrap();
    assert_eq!(
        f.snapshots.latest_many(&[id]).await.unwrap()[&id].unconverted,
        2
    );
}

#[tokio::test]
async fn a_known_listing_only_fills_what_was_missing() {
    let f = fixture().await;
    let id = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0,
        interval_s: 10_800,
    };
    let mut bare = listing_to_store("x");
    bare.seller = None;
    bare.listed_at = None;
    f.snapshots
        .append(&stored(id, T0, vec![bare]), next)
        .await
        .unwrap();
    assert_eq!(count(&f.pool, "sellers").await, 0);

    let mut full = listing_to_store("x");
    full.listed_at = Some(77);
    f.snapshots
        .append(&stored(id, T0 + 1, vec![full]), next)
        .await
        .unwrap();
    let (seller, listed): (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT seller_id, listed_at FROM listings")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(seller.is_some());
    assert_eq!(listed, Some(77));

    // Later sightings change nothing already known.
    let mut other = listing_to_store("x");
    other.seller = Some(SellerAccount("Other#2".into()));
    other.listed_at = Some(99);
    f.snapshots
        .append(&stored(id, T0 + 2, vec![other]), next)
        .await
        .unwrap();
    let again: (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT seller_id, listed_at FROM listings")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(again, (seller, Some(77)));
}

#[tokio::test]
async fn an_unreadable_row_is_skipped_and_does_not_stall_the_scheduler() {
    let f = fixture().await;
    f.searches.register(&search("Bad"), 900, T0).await.unwrap();
    f.searches
        .register(&search("Good"), 900, T0 + 5)
        .await
        .unwrap();
    sqlx::query("UPDATE searches SET query = 'not json' WHERE label = 'Bad'")
        .execute(&f.pool)
        .await
        .unwrap();
    let due = f.searches.next_due(T0 + 10, 1).await.unwrap();
    assert_eq!(due.len(), 0, "the bad row took the only slot of this pass");
    let due = f.searches.next_due(T0 + 10, 1).await.unwrap();
    assert_eq!(due.len(), 1, "and was moved aside for the next");
    assert_eq!(due[0].search.label(), "Good");
}

#[tokio::test]
async fn concurrent_registers_make_one_search() {
    let f = fixture().await;
    let repo = Arc::new(SqliteSearchRepository::new(f.pool.clone()));
    let s = search("Divine Orb");
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let (repo, s) = (repo.clone(), s.clone());
            tokio::spawn(async move { repo.register(&s, 900, T0).await.unwrap() })
        })
        .collect();
    let mut created = 0;
    for task in tasks {
        created += i32::from(task.await.unwrap().created);
    }
    assert_eq!(created, 1);
    assert_eq!(count(&f.pool, "searches").await, 1);
}

/// 10k searches, each with a snapshot, in one league.
async fn populate(f: &Fixture, n: i64) {
    f.searches
        .register(&search("seed"), 3_600, T0)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
         INSERT INTO searches (public_id, hash, league_id, canon_version, query, label,
                               created_at, state, interval_s, next_due, last_view)
         SELECT randomblob(16), randomblob(32), 1, 1, '{}', 'x', ?2, 'active', 86400, ?3, ?2
         FROM n",
    )
    .bind(n)
    .bind(T0)
    .bind(T0 + 86_400)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO snapshots (search_id, taken_at, outcome, total) SELECT id, ?, 'priced', 1 FROM searches",
    )
    .bind(T0)
    .execute(&f.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn big_batches_commit_in_chunks_and_stay_cheap_on_a_populated_file() {
    let f = fixture().await;
    populate(&f, 10_000).await;
    let ids: Vec<SearchId> = (1..=450).map(SearchId).collect();

    let started = std::time::Instant::now();
    f.searches.record_views(&ids, T0 + 5).await.unwrap();
    let took = started.elapsed();
    // A generous bound: the plan tests guard the shape; this catches a scan of the table.
    assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    let touched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches WHERE last_view = ?")
        .bind(T0 + 5)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(touched, 450, "every chunk was written");
    assert_eq!(f.next_due(SearchId(450)).await, T0 + 10_800);
    assert_eq!(
        f.next_due(SearchId(451)).await,
        T0 + 86_400,
        "others untouched"
    );

    let public: Vec<[u8; 16]> = {
        let mut out = Vec::new();
        for id in [1, 300, 450] {
            out.push(f.searches_public(SearchId(id)).await);
        }
        out.push([0; 16]);
        out
    };
    let found = f.searches.ids_of(&public).await.unwrap();
    assert_eq!(found.len(), 3);
    assert_eq!(found[&public[1]], SearchId(300));
}

#[tokio::test]
async fn a_successful_snapshot_and_a_wake_clear_the_retry_marker() {
    let f = fixture().await;
    let a = f
        .searches
        .register(&search("a"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    f.searches.defer(a, T0 + 600).await.unwrap();
    let marker = || async {
        sqlx::query_scalar::<_, i64>("SELECT retry_due FROM searches WHERE id = ?")
            .bind(a.0)
            .fetch_one(&f.pool)
            .await
            .unwrap()
    };
    assert_eq!(marker().await, T0 + 600);
    priced_at(&f, a, T0 + 700, T0 + 4_300).await;
    assert_eq!(marker().await, 0);
    f.searches.defer(a, T0 + 5_000).await.unwrap();
    sqlx::query("UPDATE searches SET state = 'dormant'")
        .execute(&f.pool)
        .await
        .unwrap();
    f.searches.record_views(&[a], T0 + 6_000).await.unwrap();
    assert_eq!(marker().await, 0);
}

#[tokio::test]
async fn an_unreadable_search_pushed_aside_is_not_pulled_back() {
    let f = fixture().await;
    populate(&f, 1).await;
    // Its query doesn't hash to its id, so the scheduler can't run it.
    let bad = SearchId(2);
    let before = f.next_due(bad).await;
    let due = f.searches.next_due(before, 10).await.unwrap();
    assert!(
        due.iter().all(|d| d.id != bad),
        "unreadable, so not offered"
    );
    let pushed = f.next_due(bad).await;
    assert_eq!(pushed, before + 86_400);

    f.searches.record_views(&[bad], pushed).await.unwrap();
    assert_eq!(
        f.next_due(bad).await,
        pushed,
        "the push is a backoff, not a tier"
    );
}

#[tokio::test]
async fn register_many_answers_in_order_and_find_many_reads_only_the_known() {
    let f = fixture().await;
    let existing = search("Existing");
    f.searches.register(&existing, 900, T0).await.unwrap();
    // More than one transaction's worth, with the existing one among them.
    let mut list: Vec<Search> = (0..45).map(|n| search(&format!("Item {n}"))).collect();
    list.insert(7, existing.clone());

    let done = f
        .searches
        .register_many(&list, 3_600, T0 + 5)
        .await
        .unwrap();
    assert_eq!(done.len(), list.len());
    for (search, registration) in list.iter().zip(&done) {
        assert_eq!(registration.search.public_id, search.public_id());
    }
    assert_eq!(done.iter().filter(|r| r.created).count(), 45);
    assert!(!done[7].created);
    assert_eq!(
        (done[7].search.next_due, done[7].search.interval_s),
        (T0, 900)
    );
    assert_eq!(
        (done[0].search.next_due, done[0].search.state),
        (T0 + 5, SearchState::Pending)
    );
    assert_eq!(count(&f.pool, "searches").await, 46);

    let ids: Vec<_> = list
        .iter()
        .map(Search::public_id)
        .chain([[0; 16]])
        .collect();
    let found = f.searches.find_many(&ids).await.unwrap();
    assert_eq!(found.len(), 46);
    assert_eq!(found[&existing.public_id()], done[7].search);
    assert!(f.searches.find_many(&[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn register_many_twice_changes_nothing_the_second_time() {
    let f = fixture().await;
    let list: Vec<Search> = (0..25).map(|n| search(&format!("Twice {n}"))).collect();
    let first = f.searches.register_many(&list, 3_600, T0).await.unwrap();
    let again = f.searches.register_many(&list, 900, T0 + 99).await.unwrap();
    assert!(first.iter().all(|r| r.created));
    assert!(again.iter().all(|r| !r.created));
    let (first, again): (Vec<_>, Vec<_>) = (
        first.into_iter().map(|r| r.search).collect(),
        again.into_iter().map(|r| r.search).collect(),
    );
    assert_eq!(first, again);
    assert_eq!(count(&f.pool, "searches").await, 25);
}

#[tokio::test]
async fn a_listings_item_is_replaced_by_a_different_one_and_kept_without_one() {
    let f = fixture().await;
    let id = f
        .searches
        .register(&search("Gem"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    // Counts the writes that touch the listings table after its first insert.
    sqlx::query("CREATE TABLE listing_updates (n INTEGER)")
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER count_updates AFTER UPDATE ON listings
         BEGIN INSERT INTO listing_updates VALUES (1); END",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let item = |type_line: &str| Item::new(None, type_line, None, None, None, []);
    let mut at = T0;
    let mut store = |item: Option<Item>| {
        at += 60;
        let mut listing = listing_to_store("same");
        listing.item = item;
        let snapshot = SnapshotToStore {
            search: id,
            taken_at: at,
            outcome: Outcome::Priced,
            total: 1,
            median: Some(1.0),
            cheapest: Some(1.0),
            base_per_divine: Some(300.0),
            unconverted: 0,
            listings: vec![listing],
        };
        let next = SearchUpdate {
            state: SearchState::Active,
            next_due: at + 900,
            interval_s: 10_800,
        };
        let snapshots = f.snapshots.clone();
        async move { snapshots.append(&snapshot, next).await.unwrap() }
    };
    let stored = || async {
        sqlx::query_scalar::<_, Option<String>>("SELECT item FROM listings")
            .fetch_one(&f.pool)
            .await
            .unwrap()
    };
    let updates = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM listing_updates")
            .fetch_one(&f.pool)
            .await
            .unwrap()
    };

    store(item("A")).await;
    let first = stored().await.unwrap();
    assert!(first.contains("\"A\""));
    store(item("A")).await;
    assert_eq!(updates().await, 0, "the same item writes nothing");
    store(item("B")).await;
    assert!(stored().await.unwrap().contains("\"B\""));
    assert_eq!(updates().await, 1);
    store(None).await;
    assert!(
        stored().await.unwrap().contains("\"B\""),
        "no item keeps the last good one"
    );
    assert_eq!(updates().await, 1);
}

#[tokio::test]
async fn the_scheduler_stores_the_interval_it_derives_and_a_view_then_pulls_it_back() {
    use poe_trade_tracker_application::usecase::scheduler::{Scheduler, Step};
    let f = fixture().await;
    let s = search("Divine Orb");
    let id = f.searches.register(&s, 10_800, T0).await.unwrap().search.id;

    // Last viewed ten days ago: priced on the 24 h step, and stored as such.
    let now = T0 + 10 * 86_400;
    let clock = Arc::new(FixedClock::at(now));
    let service = Arc::new(pricing(
        &f,
        vec![found!(vec![listing("c", 1.0, "chaos", "S#1")])],
        &clock,
    ));
    let scheduler = Scheduler::new(
        Arc::new(SqliteSearchRepository::new(f.pool.clone())),
        service,
        clock.clone(),
    );
    assert!(matches!(scheduler.step().await, Step::Priced(_)));
    let stored = state_of(&f, id).await;
    assert_eq!(stored.interval_s, 86_400);
    assert_eq!(stored.next_due, now + 86_400);

    // Someone looks at it an hour later: back to 3 h after the snapshot.
    f.searches.record_views(&[id], now + 3_600).await.unwrap();
    let viewed = state_of(&f, id).await;
    assert_eq!(viewed.interval_s, 10_800);
    assert_eq!(viewed.next_due, now + 10_800);
}

#[tokio::test]
async fn migration_008_drops_the_demand_tables_and_keeps_the_searches() {
    use sqlx::migrate::Migrator;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let dir = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(dir.path().join("old.db"))
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .unwrap();
    let migrator = Migrator::new(std::path::Path::new("../../migrations"))
        .await
        .unwrap();
    migrator.run_to(7, &pool).await.unwrap();

    sqlx::query("INSERT INTO leagues (realm, name, first_seen) VALUES ('poe2', 'Fate', 1)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO searches (public_id, hash, league_id, canon_version, query, label, created_at,
                               state, interval_s, next_due, last_view, demand_score)
         VALUES (randomblob(16), randomblob(32), 1, 1, '{}', 'x', 1, 'active', 21600, 100, 1, 42)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO search_demand (search_id, day, clients) VALUES (1, 1, 3)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO search_wakes (at) VALUES (5)")
        .execute(&pool)
        .await
        .unwrap();

    migrator.run(&pool).await.unwrap();

    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches WHERE interval_s = 21600")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 1);
    for gone in ["search_demand", "search_wakes"] {
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = ?")
            .bind(gone)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "{gone}");
    }
    assert!(
        sqlx::query("SELECT demand_score FROM searches")
            .fetch_all(&pool)
            .await
            .is_err()
    );
}
