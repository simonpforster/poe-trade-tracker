//! The rate source and its cache against a local stub of `PoE2` Scout.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::net::TcpListener;

use poe_trade_tracker_adapter::config::AppConfig;
use poe_trade_tracker_adapter::outbound::rates::{CachedRateSource, Poe2ScoutClient};
use poe_trade_tracker_adapter::{build_app, connect_database};
use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_domain::{CurrencyId, Realm};

#[derive(Default)]
struct Stub {
    listings: AtomicUsize,
    failing: AtomicBool,
    /// Age of the newest price log; `None` serves `null` logs, like an ended league.
    log_age: Mutex<Option<Duration>>,
    history_queries: Mutex<Vec<HashMap<String, String>>>,
    /// Item ids that have history.
    history_for: Mutex<Vec<u32>>,
}

fn rfc3339(t: SystemTime) -> String {
    OffsetDateTime::from(t).format(&Rfc3339).unwrap()
}

fn id(s: &str) -> CurrencyId {
    CurrencyId::new(s).unwrap()
}

async fn by_category(
    State(stub): State<Arc<Stub>>,
    Path((realm, league)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    stub.listings.fetch_add(1, Ordering::SeqCst);
    if stub.failing.load(Ordering::SeqCst) || league == "Nope" {
        return Err(StatusCode::BAD_REQUEST);
    }
    assert_eq!(q["category"], "currency");
    assert_eq!(q["dataPoints"], "7");
    let log = match *stub.log_age.lock().unwrap() {
        Some(age) => json!([{"Price": 1, "Time": rfc3339(SystemTime::now() - age), "Quantity": 5}]),
        None => json!([null, null]),
    };
    // PoE1 prices are in chaos, PoE2 in exalted; the stub tells them apart by the realm path.
    let (base, divine, other) = if realm == "pc" {
        ("chaos", 650.0, ("alch", 0.02))
    } else {
        ("exalted", 300.0, ("chaos", 11.5))
    };
    let item = |api_id: &str, item_id: u32, price: Value| json!({"ApiId": api_id, "ItemId": item_id, "CurrentPrice": price, "PriceLogs": log});
    Ok(Json(json!({
        "CurrentPage": 1, "Pages": 1, "Total": 4,
        "Items": [
            item(base, 1, json!(1)),
            item("divine", 2, json!(divine)),
            // Numbers may arrive as strings, and a currency may have no price.
            item(other.0, 3, json!(other.1.to_string())),
            item("mirror", 4, Value::Null),
            // Malformed entries are skipped.
            json!({"ApiId": "bad", "ItemId": null, "CurrentPrice": "n/a"}),
        ]
    })))
}

async fn history(
    State(stub): State<Arc<Stub>>,
    Path((_realm, _league, item_id)): Path<(String, String, u32)>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<Value> {
    stub.history_queries.lock().unwrap().push(q.clone());
    if !stub.history_for.lock().unwrap().contains(&item_id) {
        return Json(json!({"PriceHistory": [], "HasMore": false}));
    }
    let end = OffsetDateTime::parse(&q["endTime"], &Rfc3339).unwrap();
    let point = end - Duration::from_mins(30);
    let price = if item_id == 2 { 180.0 } else { 9.5 };
    Json(json!({
        "PriceHistory": [{"Price": price, "Time": point.format(&Rfc3339).unwrap(), "Quantity": 1}],
        "HasMore": true
    }))
}

async fn serve() -> (String, Arc<Stub>) {
    let stub = Arc::new(Stub {
        log_age: Mutex::new(Some(Duration::from_hours(1))),
        history_for: Mutex::new(vec![2, 3]),
        ..Stub::default()
    });
    let app = Router::new()
        .route(
            "/{realm}/Leagues/{league}/Currencies/ByCategory",
            get(by_category),
        )
        .route(
            "/{realm}/Leagues/{league}/Items/{item}/History",
            get(history),
        )
        .with_state(Arc::clone(&stub));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, stub)
}

fn client(url: &str) -> Poe2ScoutClient {
    Poe2ScoutClient::with_interval(url, Duration::ZERO).unwrap()
}

#[tokio::test]
async fn poe2_current_rates_are_in_exalted() {
    let (url, _) = serve().await;
    let table = client(&url)
        .current(Realm::Poe2, "Conquerors of Wraeclast")
        .await
        .unwrap();
    assert_eq!(table.base_per_divine(), 300.0);
    assert_eq!(table.rate(&id("exalted")), Some(1.0));
    assert_eq!(table.rate(&id("chaos")), Some(11.5));
    assert_eq!(
        table.rate(&id("mirror")),
        None,
        "unpriced currencies are left out"
    );
}

#[tokio::test]
async fn poe1_current_rates_are_in_chaos() {
    let (url, _) = serve().await;
    let table = client(&url).current(Realm::Poe1, "Standard").await.unwrap();
    assert_eq!(table.base_per_divine(), 650.0);
    assert_eq!(table.rate(&id("chaos")), Some(1.0));
    assert_eq!(table.rate(&id("alch")), Some(0.02));
    assert_eq!(table.rate(&id("exalted")), None);
}

#[tokio::test]
async fn refuses_leagues_the_source_stopped_updating() {
    let (url, stub) = serve().await;
    let scout = client(&url);

    *stub.log_age.lock().unwrap() = None;
    assert!(matches!(
        scout.current(Realm::Poe1, "Allflame").await,
        Err(RateError::Stale(_))
    ));

    *stub.log_age.lock().unwrap() = Some(Duration::from_hours(96));
    assert!(matches!(
        scout.current(Realm::Poe1, "Allflame").await,
        Err(RateError::Stale(_))
    ));
}

#[tokio::test]
async fn an_unknown_league_is_unavailable() {
    let (url, _) = serve().await;
    assert!(matches!(
        client(&url).current(Realm::Poe2, "Nope").await,
        Err(RateError::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_dot_segment_league_is_refused_before_any_request() {
    let (url, stub) = serve().await;
    assert!(client(&url).current(Realm::Poe2, "..").await.is_err());
    assert_eq!(stub.listings.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unreachable_source_is_unavailable() {
    let scout = client("http://127.0.0.1:1");
    assert!(matches!(
        scout.current(Realm::Poe2, "Standard").await,
        Err(RateError::Unavailable(_))
    ));
}

#[tokio::test]
async fn at_reads_the_hourly_point_before_the_time() {
    let (url, stub) = serve().await;
    let time = SystemTime::now() - Duration::from_hours(48);

    let table = client(&url)
        .at(
            Realm::Poe2,
            "Standard",
            &[id("chaos"), id("chaos"), id("exalted")],
            time,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(table.base_per_divine(), 180.0);
    assert_eq!(table.rate(&id("chaos")), Some(9.5));

    let queries = stub.history_queries.lock().unwrap();
    assert_eq!(
        queries.len(),
        2,
        "divine and chaos once each, never the base"
    );
    assert_eq!(queries[0]["referenceCurrency"], "exalted");
    assert_eq!(queries[0]["logCount"], "1");
    let end = OffsetDateTime::parse(&queries[0]["endTime"], &Rfc3339).unwrap();
    assert_eq!(
        end.unix_timestamp(),
        OffsetDateTime::from(time).unix_timestamp()
    );
}

#[tokio::test]
async fn at_skips_currencies_without_history_and_is_none_without_divine() {
    let (url, stub) = serve().await;
    let scout = client(&url);
    let time = SystemTime::now() - Duration::from_hours(1);

    *stub.history_for.lock().unwrap() = vec![2];
    let table = scout
        .at(Realm::Poe1, "Standard", &[id("alch")], time)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(table.rate(&id("alch")), None);
    assert_eq!(table.base_per_divine(), 180.0);

    *stub.history_for.lock().unwrap() = vec![3];
    assert_eq!(
        scout.at(Realm::Poe1, "Standard", &[id("alch")], time).await,
        Ok(None)
    );
}

#[tokio::test]
async fn the_cache_serves_from_memory_until_refreshed() {
    let (url, stub) = serve().await;
    let cache = CachedRateSource::new(Arc::new(client(&url)), Duration::from_hours(1));

    let first = cache.current(Realm::Poe2, "Standard").await.unwrap();
    let second = cache.current(Realm::Poe2, "Standard").await.unwrap();
    assert_eq!(first, second);
    assert_eq!(stub.listings.load(Ordering::SeqCst), 1);

    cache.refresh_all().await;
    assert_eq!(stub.listings.load(Ordering::SeqCst), 2);

    // A failed refresh keeps the last rates.
    stub.failing.store(true, Ordering::SeqCst);
    cache.refresh_all().await;
    assert_eq!(cache.current(Realm::Poe2, "Standard").await.unwrap(), first);
}

#[tokio::test]
async fn the_cache_drops_entries_older_than_max_age() {
    let (url, stub) = serve().await;
    let cache = CachedRateSource::new(Arc::new(client(&url)), Duration::ZERO);

    cache.current(Realm::Poe2, "Standard").await.unwrap();
    stub.failing.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(cache.current(Realm::Poe2, "Standard").await.is_err());
}

#[tokio::test]
async fn the_app_refreshes_in_the_background_until_shut_down() {
    let (url, stub) = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let config = AppConfig {
        poe2scout_url: url,
        rates_refresh: Duration::from_millis(20),
        ..AppConfig::default()
    };
    let app = build_app(pool, &config).unwrap();

    app.rates.current(Realm::Poe2, "Standard").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while stub.listings.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the background task refreshes the tracked league");

    app.shutdown().await;
    let after = stub.listings.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(stub.listings.load(Ordering::SeqCst), after);
}
