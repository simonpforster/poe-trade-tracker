//! Fills a database with a few tracked searches and a week of prices, for the browser
//! tests and for looking at the pages: `cargo run --example seed -- path/to.db`.

use std::f64::consts::TAU;
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use poe_trade_tracker_adapter::connect_database;
use poe_trade_tracker_adapter::outbound::persistence::{
    SqliteSearchRepository, SqliteSnapshotRepository,
};
use poe_trade_tracker_application::port::search_repo::SearchRepository;
use poe_trade_tracker_application::port::snapshot_repo::{
    ListingToStore, SearchUpdate, SellerAccount, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::state::SearchState;

const HOUR: i64 = 3_600;

/// Name, realm, league, level, trend per week (fraction), swing, hours of "none listed" at the end.
const SEARCHES: [(&str, Realm, &str, f64, f64, f64, i64); 5] = [
    (
        "Mageblood",
        Realm::Poe2,
        "Fate of the Vaal",
        420.0,
        0.18,
        0.06,
        0,
    ),
    (
        "Headhunter",
        Realm::Poe2,
        "Fate of the Vaal",
        260.0,
        -0.12,
        0.09,
        0,
    ),
    (
        "Divine Orb",
        Realm::Poe2,
        "Fate of the Vaal",
        38.0,
        0.0,
        0.03,
        0,
    ),
    (
        "Ancient Jewel",
        Realm::Poe2,
        "Fate of the Vaal",
        12.0,
        0.4,
        0.15,
        30,
    ),
    ("Chaos Orb", Realm::Poe1, "Standard", 0.9, -0.05, 0.04, 0),
];

#[tokio::main]
async fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: seed <database path>");
    let pool = connect_database(&path).await.expect("database");
    let searches = SqliteSearchRepository::new(pool.clone());
    let snapshots = SqliteSnapshotRepository::new(pool);
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();

    for (item, realm, league, level, trend, swing, none_for) in SEARCHES {
        let search = Search::new(
            realm,
            League::new(league).unwrap(),
            json!({"query": {"type": item}}),
        )
        .unwrap();
        let record = searches
            .register(&search, 3_600, now - 8 * 24 * HOUR)
            .await
            .unwrap()
            .search;
        for h in (0..7 * 24_i64).rev() {
            let progress = 1.0 - f64::from(i32::try_from(h).unwrap()) / 168.0;
            let wave =
                (progress * TAU * 3.0).sin() * swing + (progress * TAU * 11.0).sin() * swing / 3.0;
            let median = level * (1.0 + trend * progress + wave);
            let none = h < none_for;
            let listings = if h == 0 && !none {
                (0..10_u32)
                    .map(|n| ListingToStore {
                        listing_id: format!("{n:064x}"),
                        seller: Some(SellerAccount("SeedSeller#0001".into())),
                        listed_at: Some(now - 900),
                        amount: (median * (1.0 + f64::from(n) * 0.03) * 10.0).round() / 10.0,
                        currency: if realm == Realm::Poe2 {
                            "exalted"
                        } else {
                            "chaos"
                        }
                        .into(),
                        rate: Some(1.0),
                        item: None,
                    })
                    .collect()
            } else {
                vec![]
            };
            let snapshot = SnapshotToStore {
                search: record.id,
                taken_at: now - h * HOUR - 120,
                outcome: if none {
                    Outcome::NoListings
                } else {
                    Outcome::Priced
                },
                total: if none {
                    0
                } else {
                    30 + u32::try_from(h % 13).unwrap()
                },
                median: (!none).then_some(median),
                cheapest: (!none).then_some(median * 0.96),
                base_per_divine: Some(if realm == Realm::Poe2 { 120.0 } else { 150.0 }),
                unconverted: 0,
                listings,
            };
            let update = SearchUpdate {
                state: SearchState::Active,
                next_due: now + HOUR,
                interval_s: 10_800,
            };
            snapshots.append(&snapshot, update).await.unwrap();
        }
        let id = record.public_id.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        });
        println!("{item}: /s/{id}");
    }
}
