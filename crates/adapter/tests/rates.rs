//! The rate source and its cache against a local stub of `PoE2` Scout.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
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
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

struct Stub {
    listings: AtomicUsize,
    histories: AtomicUsize,
    failing: AtomicBool,
    rate_limited: AtomicBool,
    /// Notified (with the time) once a 429 has been sent.
    limited: tokio::sync::Notify,
    limited_at: Mutex<Option<Instant>>,
    null_price_logs: AtomicBool,
    history_null: AtomicBool,
    /// Item ids whose history answers 400.
    history_400: Mutex<Vec<u32>>,
    pages: AtomicU32,
    delay_ms: AtomicU64,
    /// Seconds from the requested time to the history point; negative is before it.
    history_offset: AtomicI64,
    /// Age of the newest price log; `None` serves `null` logs, like an ended league.
    log_age: Mutex<Option<Duration>>,
    history_queries: Mutex<Vec<HashMap<String, String>>>,
    /// Item ids that have history.
    history_for: Mutex<Vec<u32>>,
}

impl Stub {
    fn new() -> Self {
        Self {
            listings: AtomicUsize::new(0),
            histories: AtomicUsize::new(0),
            failing: AtomicBool::new(false),
            rate_limited: AtomicBool::new(false),
            limited: tokio::sync::Notify::new(),
            limited_at: Mutex::new(None),
            null_price_logs: AtomicBool::new(false),
            history_null: AtomicBool::new(false),
            history_400: Mutex::new(Vec::new()),
            pages: AtomicU32::new(1),
            delay_ms: AtomicU64::new(0),
            history_offset: AtomicI64::new(-1800),
            log_age: Mutex::new(Some(Duration::from_hours(1))),
            history_queries: Mutex::new(Vec::new()),
            history_for: Mutex::new(vec![2, 3]),
        }
    }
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
) -> Result<Json<Value>, (StatusCode, HeaderMap)> {
    stub.listings.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(stub.delay_ms.load(Ordering::SeqCst))).await;
    if stub.rate_limited.load(Ordering::SeqCst) {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("1"));
        *stub.limited_at.lock().unwrap() = Some(Instant::now());
        stub.limited.notify_one();
        return Err((StatusCode::TOO_MANY_REQUESTS, headers));
    }
    if stub.failing.load(Ordering::SeqCst) {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, HeaderMap::new()));
    }
    if league == "Nope" {
        return Err((StatusCode::BAD_REQUEST, HeaderMap::new()));
    }
    assert_eq!(q["category"], "currency");
    assert_eq!(q["dataPoints"], "7");
    let log = match *stub.log_age.lock().unwrap() {
        Some(age) => json!([{"Price": 1, "Time": rfc3339(SystemTime::now() - age), "Quantity": 5}]),
        None => json!([null, null, null, null, null, null, null]),
    };
    let old_log = json!([{"Price": 1, "Time": rfc3339(SystemTime::now() - Duration::from_hours(120)), "Quantity": 5}]);
    // PoE1 prices are in chaos, PoE2 in exalted; the stub tells them apart by the realm path.
    let (base, divine, other) = if realm == "pc" {
        ("chaos", 650.0, ("alch", 0.02))
    } else {
        ("exalted", 300.0, ("chaos", 11.5))
    };
    let item = |api_id: &str, item_id: u32, price: Value, logs: &Value| json!({"ApiId": api_id, "ItemId": item_id, "CurrentPrice": price, "PriceLogs": logs});
    let mut divine_item = item("divine", 2, json!(divine), &log);
    if stub.null_price_logs.load(Ordering::SeqCst) {
        divine_item["PriceLogs"] = Value::Null;
    }
    let all = [
        item(base, 1, json!(1), &log),
        divine_item,
        // Numbers may arrive as strings, and a currency may have no price.
        item(other.0, 3, json!(other.1.to_string()), &log),
        item("mirror", 4, Value::Null, &log),
        // Its own prices stopped 5 days ago.
        item("harbingers", 5, json!(7), &old_log),
        // Malformed entries are skipped.
        json!({"ApiId": "bad", "ItemId": null, "CurrentPrice": "n/a"}),
    ];
    let pages = stub.pages.load(Ordering::SeqCst);
    let page: u32 = q["page"].parse().unwrap();
    let items: Vec<_> = all
        .into_iter()
        .enumerate()
        .filter(|(i, _)| u32::try_from(*i).unwrap() % pages == page - 1)
        .map(|(_, v)| v)
        .collect();
    Ok(Json(json!({
        "CurrentPage": page, "Pages": pages, "Total": 6, "Items": items
    })))
}

async fn history(
    State(stub): State<Arc<Stub>>,
    Path((_realm, _league, item_id)): Path<(String, String, u32)>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    stub.histories.fetch_add(1, Ordering::SeqCst);
    stub.history_queries.lock().unwrap().push(q.clone());
    if stub.history_400.lock().unwrap().contains(&item_id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if stub.history_null.load(Ordering::SeqCst) {
        return Ok(Json(json!({"PriceHistory": null, "HasMore": false})));
    }
    if !stub.history_for.lock().unwrap().contains(&item_id) {
        return Ok(Json(json!({"PriceHistory": [], "HasMore": false})));
    }
    let end = OffsetDateTime::parse(&q["endTime"], &Rfc3339).unwrap();
    let point = end + time::Duration::seconds(stub.history_offset.load(Ordering::SeqCst));
    let price = if item_id == 2 { 180.0 } else { 9.5 };
    Ok(Json(json!({
        "PriceHistory": [
            {"Price": "bad", "Time": "bad"},
            {"Price": price, "Time": point.format(&Rfc3339).unwrap(), "Quantity": 1}
        ],
        "HasMore": true
    })))
}

async fn serve() -> (String, Arc<Stub>) {
    let stub = Arc::new(Stub::new());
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
    assert_eq!(
        table.rate(&id("harbingers")),
        None,
        "a currency with stale prices is left out"
    );
    assert_eq!(table.len(), 3);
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
async fn the_freshness_limit_is_72_hours() {
    let (url, stub) = serve().await;
    let scout = client(&url);

    *stub.log_age.lock().unwrap() = Some(Duration::from_hours(71));
    assert!(scout.current(Realm::Poe2, "Standard").await.is_ok());

    *stub.log_age.lock().unwrap() = Some(Duration::from_hours(73));
    assert!(matches!(
        scout.current(Realm::Poe2, "Standard").await,
        Err(RateError::Stale(_))
    ));
}

#[tokio::test]
async fn null_price_logs_are_an_invalid_response() {
    let (url, stub) = serve().await;
    stub.null_price_logs.store(true, Ordering::SeqCst);
    assert!(matches!(
        client(&url).current(Realm::Poe2, "Standard").await,
        Err(RateError::InvalidResponse(_))
    ));
}

#[tokio::test]
async fn reads_every_page_but_not_more_than_ten() {
    let (url, stub) = serve().await;
    let scout = client(&url);

    stub.pages.store(3, Ordering::SeqCst);
    let table = scout.current(Realm::Poe2, "Standard").await.unwrap();
    assert_eq!(stub.listings.load(Ordering::SeqCst), 3);
    assert_eq!(table.len(), 3, "the items of all pages are used");

    stub.pages.store(11, Ordering::SeqCst);
    assert!(matches!(
        scout.current(Realm::Poe2, "Standard").await,
        Err(RateError::InvalidResponse(_))
    ));
}

#[tokio::test]
async fn an_unknown_league_is_told_apart_from_an_outage() {
    let (url, stub) = serve().await;
    let scout = client(&url);
    assert!(matches!(
        scout.current(Realm::Poe2, "Nope").await,
        Err(RateError::UnknownLeague(_))
    ));
    stub.failing.store(true, Ordering::SeqCst);
    assert!(matches!(
        scout.current(Realm::Poe2, "Standard").await,
        Err(RateError::Unavailable(_))
    ));
    assert!(matches!(
        client("http://127.0.0.1:1")
            .current(Realm::Poe2, "Standard")
            .await,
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
async fn requests_are_spaced_apart() {
    let (url, _) = serve().await;
    let scout = Poe2ScoutClient::with_interval(&url, Duration::from_millis(150)).unwrap();
    let started = Instant::now();
    for _ in 0..3 {
        scout.current(Realm::Poe2, "Standard").await.unwrap();
    }
    assert!(started.elapsed() >= Duration::from_millis(300));
}

#[tokio::test]
async fn a_429_pauses_later_requests_for_retry_after() {
    let (url, stub) = serve().await;
    let scout = client(&url);
    stub.rate_limited.store(true, Ordering::SeqCst);
    assert!(matches!(
        scout.current(Realm::Poe2, "Standard").await,
        Err(RateError::Unavailable(_))
    ));
    stub.rate_limited.store(false, Ordering::SeqCst);

    let resumed = Instant::now();
    scout.current(Realm::Poe2, "Standard").await.unwrap();
    assert!(resumed.elapsed() >= Duration::from_millis(900));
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
async fn at_ignores_points_after_the_time_or_too_far_before_it() {
    let (url, stub) = serve().await;
    let scout = client(&url);
    let time = SystemTime::now() - Duration::from_hours(1);
    let ask = || scout.at(Realm::Poe2, "Standard", &[], time);

    stub.history_offset.store(600, Ordering::SeqCst);
    assert_eq!(ask().await, Ok(None), "a point after the time");

    stub.history_offset.store(-(7 * 3600), Ordering::SeqCst);
    assert_eq!(ask().await, Ok(None), "a point 7 hours before");

    stub.history_offset.store(-(5 * 3600), Ordering::SeqCst);
    assert!(
        ask().await.unwrap().is_some(),
        "5 hours before is within the gap"
    );
}

#[tokio::test]
async fn at_is_none_when_there_is_no_history() {
    let (url, stub) = serve().await;
    let scout = client(&url);
    let time = SystemTime::now() - Duration::from_hours(1);

    // Before the league started, the source returns an empty list, or null.
    *stub.history_for.lock().unwrap() = vec![];
    assert_eq!(
        scout
            .at(Realm::Poe2, "Standard", &[id("chaos")], time)
            .await,
        Ok(None)
    );
    stub.history_null.store(true, Ordering::SeqCst);
    assert_eq!(
        scout
            .at(Realm::Poe2, "Standard", &[id("chaos")], time)
            .await,
        Ok(None)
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
async fn at_skips_a_currency_whose_history_answers_400() {
    let (url, stub) = serve().await;
    let time = SystemTime::now() - Duration::from_hours(1);
    *stub.history_400.lock().unwrap() = vec![3];

    let table = client(&url)
        .at(Realm::Poe2, "Standard", &[id("chaos")], time)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(table.rate(&id("chaos")), None);
    assert_eq!(table.base_per_divine(), 180.0);

    *stub.history_400.lock().unwrap() = vec![2];
    assert_eq!(
        client(&url)
            .at(Realm::Poe2, "Standard", &[id("chaos")], time)
            .await,
        Ok(None)
    );
}

#[tokio::test]
async fn at_reuses_the_item_ids_of_the_listing() {
    let (url, stub) = serve().await;
    let scout = client(&url);
    let time = SystemTime::now() - Duration::from_hours(1);

    scout.current(Realm::Poe2, "Standard").await.unwrap();
    for _ in 0..3 {
        scout.at(Realm::Poe2, "Standard", &[], time).await.unwrap();
    }
    assert_eq!(stub.listings.load(Ordering::SeqCst), 1);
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
async fn the_cache_remembers_stale_and_unknown_leagues_for_long_and_outages_briefly() {
    let (url, stub) = serve().await;
    let cache = CachedRateSource::new(Arc::new(client(&url)), Duration::from_hours(1));

    *stub.log_age.lock().unwrap() = None;
    for _ in 0..3 {
        assert!(matches!(
            cache.current(Realm::Poe1, "Allflame").await,
            Err(RateError::Stale(_))
        ));
    }
    for _ in 0..3 {
        assert!(matches!(
            cache.current(Realm::Poe1, "Nope").await,
            Err(RateError::UnknownLeague(_))
        ));
    }
    assert_eq!(stub.listings.load(Ordering::SeqCst), 2, "one fetch each");

    stub.failing.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        assert!(matches!(
            cache.current(Realm::Poe1, "Standard").await,
            Err(RateError::Unavailable(_))
        ));
    }
    assert_eq!(
        stub.listings.load(Ordering::SeqCst),
        3,
        "an outage is shared for a few seconds"
    );
}

#[tokio::test]
async fn concurrent_callers_share_a_failure_too() {
    let (url, stub) = serve().await;
    stub.delay_ms.store(100, Ordering::SeqCst);
    stub.failing.store(true, Ordering::SeqCst);
    let cache = Arc::new(CachedRateSource::new(
        Arc::new(client(&url)),
        Duration::from_hours(1),
    ));

    let calls = (0..5).map(|_| {
        let cache = Arc::clone(&cache);
        tokio::spawn(async move { cache.current(Realm::Poe2, "Standard").await })
    });
    for call in calls {
        assert!(matches!(
            call.await.unwrap(),
            Err(RateError::Unavailable(_))
        ));
    }
    assert_eq!(stub.listings.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_429_pause_applies_to_requests_already_waiting() {
    let (url, stub) = serve().await;
    let scout = Arc::new(Poe2ScoutClient::with_interval(&url, Duration::from_millis(700)).unwrap());
    stub.rate_limited.store(true, Ordering::SeqCst);

    // The first request gets the 429; the second is already waiting for its turn.
    // Its turn (700ms) must come after the client has handled the 429, and before the pause ends (1s).
    let first = tokio::spawn({
        let scout = Arc::clone(&scout);
        async move { scout.current(Realm::Poe2, "Standard").await }
    });
    stub.limited.notified().await;
    let limited_at = stub.limited_at.lock().unwrap().unwrap();
    stub.rate_limited.store(false, Ordering::SeqCst);
    let second = scout.current(Realm::Poe2, "Standard").await;
    assert!(first.await.unwrap().is_err());
    assert!(second.is_ok());
    assert!(
        limited_at.elapsed() >= Duration::from_secs(1),
        "waited out Retry-After"
    );
}

#[tokio::test]
async fn concurrent_misses_share_one_fetch() {
    let (url, stub) = serve().await;
    stub.delay_ms.store(100, Ordering::SeqCst);
    let cache = Arc::new(CachedRateSource::new(
        Arc::new(client(&url)),
        Duration::from_hours(1),
    ));

    let calls = (0..5).map(|_| {
        let cache = Arc::clone(&cache);
        tokio::spawn(async move { cache.current(Realm::Poe2, "Standard").await })
    });
    for call in calls {
        call.await.unwrap().unwrap();
    }
    assert_eq!(stub.listings.load(Ordering::SeqCst), 1);
}

struct Panicking(AtomicUsize);

#[async_trait]
impl RateSource for Panicking {
    async fn current(&self, _: Realm, _: &str) -> Result<RateTable, RateError> {
        // The first call (a cache miss) works, the refreshes panic.
        assert!(self.0.fetch_add(1, Ordering::SeqCst) == 0, "boom");
        Ok(RateTable::new(&CurrencyId::exalted(), [(CurrencyId::divine(), 300.0)]).unwrap())
    }

    async fn at(
        &self,
        _: Realm,
        _: &str,
        _: &[CurrencyId],
        _: SystemTime,
    ) -> Result<Option<RateTable>, RateError> {
        Ok(None)
    }
}

#[tokio::test]
async fn a_panicking_source_does_not_end_the_refresh() {
    let cache = CachedRateSource::new(
        Arc::new(Panicking(AtomicUsize::new(0))),
        Duration::from_hours(1),
    );
    let first = cache.current(Realm::Poe2, "Standard").await.unwrap();

    cache.refresh_all().await;
    cache.refresh_all().await;
    assert_eq!(cache.current(Realm::Poe2, "Standard").await.unwrap(), first);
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
