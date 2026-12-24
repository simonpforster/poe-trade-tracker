//! No path yields two snapshots of one search less than 3 hours apart (ADR 0003): random
//! mixes of demand, wakes, keepalives, pull-forwards, retries and direct pricing over a
//! real `SQLite` file, with the scheduler and the pricing service as in production.

use std::net::IpAddr;
use std::sync::Arc;

use proptest::prelude::*;
use serde_json::json;

use poe_trade_tracker_adapter::connect_database;
use poe_trade_tracker_adapter::outbound::persistence::{
    SqliteSearchRepository, SqliteSnapshotRepository,
};
use poe_trade_tracker_application::port::clock::Clock;
use poe_trade_tracker_application::port::demand::{ClientKey, DemandRecorder};
use poe_trade_tracker_application::port::search_repo::{DueSearch, SearchRecord, SearchRepository};
use poe_trade_tracker_application::port::snapshot_repo::{
    SearchUpdate, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_application::port::trade_search::{
    SearchListings, TradeError, TradePriority,
};
use poe_trade_tracker_application::testing::{
    FixedBudget, FixedClock, StubRateSource, StubTradeSearch,
};
use poe_trade_tracker_application::usecase::demand::{DemandCounter, DemandFlush};
use poe_trade_tracker_application::usecase::pricing::{PriceSearch, PricingService};
use poe_trade_tracker_application::usecase::scheduler::Scheduler;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::refresh::MIN_REFRESH_GAP_S;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::state::SearchState;

const T0: i64 = 1_800_000_000;
const SEARCHES: usize = 4;

#[derive(Debug, Clone, Copy)]
enum Op {
    Advance(i64),
    View(usize, u8),
    Keepalive(usize),
    Flush,
    Step,
    GoDormant(usize),
    /// A direct call of the pricing service, as the first-snapshot path makes.
    PriceNow(usize),
    /// Registering a search that is tracked already.
    Register(usize),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0_i64..30_000).prop_map(Op::Advance),
        3 => (0..SEARCHES, 0_u8..30).prop_map(|(s, c)| Op::View(s, c)),
        2 => (0..SEARCHES).prop_map(Op::Keepalive),
        3 => Just(Op::Flush),
        6 => Just(Op::Step),
        1 => (0..SEARCHES).prop_map(Op::GoDormant),
        1 => (0..SEARCHES).prop_map(Op::PriceNow),
        1 => (0..SEARCHES).prop_map(Op::Register),
    ]
}

fn search(n: usize) -> Search {
    Search::new(
        Realm::Poe2,
        League::new("Fate").unwrap(),
        json!({"query": {"type": format!("Orb {n}")}}),
    )
    .unwrap()
}

/// A snapshot a moment ago, due again at its old 15 minute interval.
async fn seed_legacy_snapshots(snapshots: &SqliteSnapshotRepository, records: &[SearchRecord]) {
    for record in records {
        let first = SnapshotToStore {
            search: record.id,
            taken_at: T0 - 60,
            outcome: Outcome::NoListings,
            total: 0,
            median: None,
            cheapest: None,
            base_per_divine: None,
            unconverted: 0,
            listings: Vec::new(),
        };
        let update = SearchUpdate {
            state: SearchState::Active,
            next_due: T0 + 840,
        };
        snapshots.append(&first, update).await.unwrap();
    }
}

async fn run(ops: Vec<Op>, answers: &[bool], legacy: bool) -> Vec<(i64, i64)> {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("floor.db")).await.unwrap();
    let searches = Arc::new(SqliteSearchRepository::new(pool.clone()));
    let snapshots = Arc::new(SqliteSnapshotRepository::new(pool.clone()));
    let clock = Arc::new(FixedClock::at(T0));
    let trade = Arc::new(StubTradeSearch::answering(answers.iter().map(|ok| {
        if *ok {
            Ok(SearchListings {
                total: 0,
                listings: Vec::new(),
            })
        } else {
            Err(TradeError::Unavailable("down".into()))
        }
    })));
    let pricing = Arc::new(PricingService::new(
        trade,
        Arc::new(StubRateSource::with(Realm::Poe2, 100.0, &[])),
        snapshots.clone(),
        clock.clone(),
    ));
    let scheduler = Scheduler::new(
        searches.clone(),
        pricing.clone(),
        Arc::new(FixedBudget::of(90.0)),
        clock.clone(),
    );
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let flush = DemandFlush::new(
        counter.clone(),
        searches.clone(),
        clock.clone(),
        Arc::new(FixedBudget::of(90.0)),
    );

    let mut records = Vec::new();
    for n in 0..SEARCHES {
        // The sub-floor intervals a database written before the floor holds.
        let interval = if legacy { 900 } else { 10_800 };
        records.push(
            searches
                .register(&search(n), interval, T0)
                .await
                .unwrap()
                .search,
        );
    }
    if legacy {
        seed_legacy_snapshots(&snapshots, &records).await;
    }

    for op in ops {
        let now = clock.now();
        match op {
            Op::Advance(secs) => clock.set(now + secs),
            Op::View(s, c) => counter.record_view(
                records[s].id,
                ClientKey::from_ip(IpAddr::from([192, 0, 2, c])),
            ),
            Op::Keepalive(s) => counter.record_keepalive(records[s].id),
            Op::Flush => {
                let _ = flush.flush().await;
            }
            Op::Step => {
                scheduler.step().await;
            }
            Op::GoDormant(s) => searches.set_dormant(records[s].id).await.unwrap(),
            Op::PriceNow(s) => {
                let r = &records[s];
                let target = DueSearch {
                    id: r.id,
                    search: search(s),
                    state: r.state,
                    interval_s: r.interval_s,
                    next_due: r.next_due,
                    last_view: r.last_view,
                    demand_score: r.demand_score,
                };
                let _ = pricing.price(&target, TradePriority::Interactive).await;
            }
            Op::Register(s) => {
                searches.register(&search(s), 900, now).await.unwrap();
            }
        }
    }

    sqlx::query_as::<_, (i64, i64)>(
        "SELECT search_id, taken_at FROM snapshots ORDER BY search_id, taken_at",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
}

fn assert_floor(taken: &[(i64, i64)]) {
    for pair in taken.windows(2) {
        if pair[0].0 == pair[1].0 {
            assert!(
                pair[1].1 - pair[0].1 >= i64::from(MIN_REFRESH_GAP_S),
                "two snapshots of search {} {} s apart",
                pair[0].0,
                pair[1].1 - pair[0].1
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn no_sequence_refreshes_a_search_within_the_floor(
        ops in prop::collection::vec(op(), 1..120),
        answers in prop::collection::vec(any::<bool>(), 200),
        legacy in any::<bool>(),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let taken = runtime.block_on(run(ops, &answers, legacy));
        assert_floor(&taken);
    }
}

#[tokio::test]
async fn the_floor_test_does_price_something() {
    // Guards the property against passing for lack of snapshots.
    let ops = [
        Op::Step,
        Op::Step,
        Op::Step,
        Op::Step,
        // Unviewed searches are on the 24 h tier.
        Op::Advance(87_000),
    ]
    .repeat(4);
    let taken = run(ops, &[true; 200], false).await;
    assert_eq!(taken.len(), 16, "{taken:?}");
    assert_floor(&taken);
}

#[tokio::test]
async fn a_search_due_under_the_floor_is_held_not_priced() {
    let ops = vec![
        Op::Step,
        Op::Step,
        Op::Step,
        Op::Step,
        Op::Advance(9_000),
        Op::Step,
    ];
    let taken = run(ops, &[true; 200], true).await;
    // Four legacy snapshots a minute before the start; nothing more within 3 hours of them.
    assert_eq!(taken.len(), SEARCHES, "{taken:?}");
}
