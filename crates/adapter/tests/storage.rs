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
    BrowseSort, Cursor, Demand, DueSearch, SearchId, SearchRepository,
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
    let latest = latest[&id];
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
    assert_eq!(record.next_due, T0 + 5 + 900);
    assert_eq!(f.searches.next_due(T0 + 904, 10).await.unwrap().len(), 0);
    assert_eq!(f.searches.next_due(T0 + 905, 10).await.unwrap().len(), 1);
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
    clock.set(T0 + 900);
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

    clock.set(T0 + 900);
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
        Arc::new(FixedClock::at(T0 + 1_800)),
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

    // Demand: D and B tie on 3, A has 1; E and C have none.
    let day = 20_000;
    let demand = [(&ids[3], 3), (&ids[1], 3), (&ids[0], 1)].map(|(s, clients)| Demand {
        search: s.id,
        clients,
    });
    f.searches
        .record_demand(day, &demand, T0 + 100)
        .await
        .unwrap();
    let page = f
        .searches
        .browse(Realm::Poe2, &league, BrowseSort::Popular, None, 100)
        .await
        .unwrap();
    let order: Vec<_> = page
        .items
        .iter()
        .map(|s| (s.label.as_str(), s.demand_score))
        .collect();
    assert_eq!(order, [("D", 3), ("B", 3), ("A", 1), ("E", 0), ("C", 0)]);
    assert_eq!(page.next, None);
    assert_eq!(page.items[0].last_view, T0 + 100);
}

async fn score(f: &Fixture) -> i64 {
    let record = f.searches.find(&search("A").public_id()).await.unwrap();
    record.unwrap().demand_score
}

#[tokio::test]
async fn demand_is_a_seven_day_sum_and_old_days_are_deleted() {
    let f = fixture().await;
    let id = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search
        .id;
    let view = |clients| {
        [Demand {
            search: id,
            clients,
        }]
    };
    for (day, clients) in [(100, 5), (101, 2), (104, 1)] {
        f.searches
            .record_demand(day, &view(clients), T0)
            .await
            .unwrap();
    }
    assert_eq!(score(&f).await, 8);

    // A later flush the same day raises the count, a stale one doesn't lower it.
    f.searches.record_demand(104, &view(4), T0).await.unwrap();
    f.searches.record_demand(104, &view(2), T0).await.unwrap();
    assert_eq!(score(&f).await, 11);

    // Day 107: days 101 to 107 count, day 100 is out of the window but kept (8 days).
    f.searches.record_demand(107, &view(1), T0).await.unwrap();
    assert_eq!(score(&f).await, 7);
    assert_eq!(count(&f.pool, "search_demand").await, 4);
    f.searches.record_demand(108, &view(1), T0).await.unwrap();
    assert_eq!(
        count(&f.pool, "search_demand").await,
        4,
        "day 100 is older than 8 days"
    );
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
    };
    f.snapshots.append(&snapshot, next).await.unwrap();
    assert_eq!(
        f.searches.find(&a.public_id).await.unwrap().unwrap().state,
        SearchState::Ended
    );
}

#[tokio::test]
async fn a_snapshot_does_not_wake_a_dormant_search_and_idle_scores_decay() {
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
    };
    f.snapshots.append(&snapshot, next).await.unwrap();
    assert_eq!(
        f.searches.find(&a.public_id).await.unwrap().unwrap().state,
        SearchState::Dormant
    );

    f.searches
        .record_demand(
            100,
            &[Demand {
                search: a.id,
                clients: 0,
            }],
            T0 + 5,
        )
        .await
        .unwrap();
    let record = f.searches.find(&a.public_id).await.unwrap().unwrap();
    assert_eq!(record.last_view, T0, "no clients is no view");
    f.searches
        .record_demand(
            100,
            &[Demand {
                search: a.id,
                clients: 4,
            }],
            T0 + 5,
        )
        .await
        .unwrap();
    assert_eq!(score(&f).await, 4);
    // Days later nobody viewed it, and another search's flush ages the score out.
    let b = f
        .searches
        .register(&search("B"), 900, T0)
        .await
        .unwrap()
        .search;
    f.searches
        .record_demand(
            110,
            &[Demand {
                search: b.id,
                clients: 1,
            }],
            T0 + 9,
        )
        .await
        .unwrap();
    assert_eq!(score(&f).await, 0);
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
async fn demand_for_an_unknown_search_is_skipped() {
    let f = fixture().await;
    let a = f
        .searches
        .register(&search("A"), 900, T0)
        .await
        .unwrap()
        .search;
    let demand = [
        Demand {
            search: SearchId(9_999),
            clients: 5,
        },
        Demand {
            search: a.id,
            clients: 2,
        },
    ];
    f.searches
        .record_demand(100, &demand, T0 + 1)
        .await
        .unwrap();
    assert_eq!(score(&f).await, 2);
    assert_eq!(count(&f.pool, "search_demand").await, 1);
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
