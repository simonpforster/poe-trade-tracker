//! The REST API over HTTP: a real server and `SQLite` file per test, a stub trade site and stub
//! rates. Every body is checked for a seller as it arrives.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use poe_trade_tracker_adapter::config::{ApiConfig, AppConfig, Cidr, ServiceToken};
use poe_trade_tracker_adapter::inbound::http::api::{API_VERSION, router, spec_json};
use poe_trade_tracker_adapter::outbound::persistence::SqliteSnapshotRepository;
use poe_trade_tracker_application::port::demand::ClientKey;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::search_repo::{
    DueSearch, SearchId, SearchRecord, SearchRepository,
};
use poe_trade_tracker_application::port::snapshot_repo::{
    ListingToStore, SearchUpdate, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_application::port::trade_search::{
    SearchListings, TradeError, TradePriority,
};
use poe_trade_tracker_application::testing::FixedBudget;
use poe_trade_tracker_application::testing::{FixedClock, StubRateSource, StubTradeItems, listing};
use poe_trade_tracker_application::usecase::demand::{DemandCounter, DemandFlush};
use poe_trade_tracker_application::usecase::items::ItemSync;
use poe_trade_tracker_application::usecase::pricing::{PriceSearch, PricedSnapshot, PricingError};
use poe_trade_tracker_application::usecase::scheduler::{Scheduler, Step};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::item::Item;
use poe_trade_tracker_domain::items::{ItemCategory, ItemEntry, ItemList};
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::state::SearchState;

/// A whole hour.
const T0: i64 = 1_800_000_000;
const HOUR: i64 = 3_600;
const DAY: i64 = 86_400;
const SELLER: &str = "SecretSeller#4242";

#[path = "support/stack.rs"]
mod stack;
use stack::{Stack, public_hex};

struct Api {
    base: String,
    http: reqwest::Client,
    stack: Stack,
}

impl std::ops::Deref for Api {
    type Target = Stack;

    fn deref(&self) -> &Stack {
        &self.stack
    }
}

fn found(
    listings: Vec<poe_trade_tracker_application::port::trade_search::TradeListing>,
) -> SearchListings {
    SearchListings {
        total: 25,
        listings,
    }
}

/// Three listings that convert to 500, 600 and 700 exalted: median 600, or 2 divine.
fn three() -> SearchListings {
    found(vec![
        listing("a", 2.0, "divine", SELLER),
        listing("b", 50.0, "chaos", SELLER),
        listing("c", 700.0, "exalted", SELLER),
    ])
}

async fn start(answers: Vec<Result<SearchListings, TradeError>>) -> Api {
    start_with(answers, |_| {}).await
}

async fn start_with(
    answers: Vec<Result<SearchListings, TradeError>>,
    tune: impl FnOnce(&mut ApiConfig),
) -> Api {
    build(answers, tune, false).await
}

/// Pricing that never answers, and a registration that gives up on it quickly.
struct Hang;

#[async_trait]
impl PriceSearch for Hang {
    async fn price(
        &self,
        _target: &DueSearch,
        _priority: TradePriority,
    ) -> Result<PricedSnapshot, PricingError> {
        std::future::pending().await
    }
}

/// Pricing that is refused because the scheduler is on the search: it stores that snapshot
/// meanwhile, as the scheduler would, and answers `InFlight`.
struct SchedulerGotThere {
    snapshots: Arc<SqliteSnapshotRepository>,
    calls: std::sync::atomic::AtomicU32,
}

#[async_trait]
impl PriceSearch for SchedulerGotThere {
    async fn price(
        &self,
        target: &DueSearch,
        _priority: TradePriority,
    ) -> Result<PricedSnapshot, PricingError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let snapshot = SnapshotToStore {
            search: target.id,
            taken_at: T0,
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
            next_due: T0 + 10_800,
        };
        self.snapshots.append(&snapshot, update).await?;
        Err(PricingError::InFlight)
    }
}

#[tokio::test]
async fn a_registration_refused_as_in_flight_returns_the_fresh_record_and_its_interactive_slot() {
    let stack = Stack::open(vec![]).await;
    let clock = Arc::new(FixedClock::at(T0));
    let pricing = Arc::new(SchedulerGotThere {
        snapshots: stack.snapshots.clone(),
        calls: std::sync::atomic::AtomicU32::new(0),
    });
    let mut config = AppConfig::default().api;
    config.interactive_per_hour = 1;
    let state = stack.api_state(pricing.clone(), clock, &config);
    let api = Api {
        base: stack::serve(router(state)).await,
        http: reqwest::Client::new(),
        stack,
    };
    let first = api.register_query("One").await;
    assert_eq!(first.status, StatusCode::CREATED);
    assert_eq!(first.json()["state"], "active", "the record is read again");
    // With a cap of one, a second registration reaches pricing only if the first gave its
    // slot back.
    api.register_query("Two").await;
    assert_eq!(pricing.calls.load(std::sync::atomic::Ordering::Relaxed), 2);
}

async fn build(
    answers: Vec<Result<SearchListings, TradeError>>,
    tune: impl FnOnce(&mut ApiConfig),
    hang: bool,
) -> Api {
    build_with(answers, tune, hang, None).await
}

async fn build_with(
    answers: Vec<Result<SearchListings, TradeError>>,
    tune: impl FnOnce(&mut ApiConfig),
    hang: bool,
    counter: Option<Arc<DemandCounter>>,
) -> Api {
    let stack = Stack::open(answers).await;
    let clock = Arc::new(FixedClock::at(T0));
    let pricing: Arc<dyn PriceSearch> = if hang {
        Arc::new(Hang)
    } else {
        let rates = StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)]);
        Arc::new(stack.pricing(rates, clock.clone()))
    };
    let mut config = AppConfig::default().api;
    tune(&mut config);
    let mut state = stack.api_state(pricing, clock, &config);
    if let Some(counter) = counter {
        state.demand = counter;
    }
    if hang {
        state.first_snapshot_wait = Duration::from_millis(200);
    }
    Api {
        base: stack::serve(router(state)).await,
        http: reqwest::Client::new(),
        stack,
    }
}

struct Reply {
    status: StatusCode,
    headers: reqwest::header::HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }

    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
}

impl Api {
    async fn send(&self, request: reqwest::RequestBuilder) -> Reply {
        let response = request.send().await.unwrap();
        let reply = Reply {
            status: response.status(),
            headers: response.headers().clone(),
            body: response.text().await.unwrap(),
        };
        assert!(
            !reply.body.contains("SecretSeller") && !reply.body.contains("4242"),
            "a seller leaked: {}",
            reply.body
        );
        reply
    }

    async fn get(&self, path: &str) -> Reply {
        self.send(self.http.get(format!("{}{path}", self.base)))
            .await
    }

    async fn post(&self, body: &str) -> Reply {
        self.send(
            self.http
                .post(format!("{}/api/v1/searches", self.base))
                .header("content-type", "application/json")
                .body(body.to_string()),
        )
        .await
    }

    async fn register_query(&self, item: &str) -> Reply {
        self.post(
            &json!({"realm": "poe2", "league": "Standard", "query": {"type": item}}).to_string(),
        )
        .await
    }

    /// A search stored directly, without a snapshot.
    async fn seed(&self, realm: Realm, league: &str, item: &str, at: i64) -> SearchRecord {
        let search =
            Search::new(realm, League::new(league).unwrap(), json!({"type": item})).unwrap();
        self.searches
            .register(&search, 3_600, at)
            .await
            .unwrap()
            .search
    }

    async fn snapshot(&self, id: SearchId, at: i64, outcome: Outcome, median: Option<f64>) {
        let snapshot = SnapshotToStore {
            search: id,
            taken_at: at,
            outcome,
            total: 10,
            median,
            cheapest: median.map(|m| m - 1.0),
            base_per_divine: median.map(|_| 300.0),
            unconverted: 0,
            listings: vec![],
        };
        let next = SearchUpdate {
            state: SearchState::Active,
            next_due: at + HOUR,
        };
        self.snapshots.append(&snapshot, next).await.unwrap();
    }
}

fn id_of(reply: &Reply) -> String {
    reply.json()["id"].as_str().unwrap().to_string()
}

fn problem_type(reply: &Reply) -> String {
    assert_eq!(reply.header("content-type"), "application/problem+json");
    let body = reply.json();
    assert_eq!(body["status"], reply.status.as_u16());
    body["type"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn registering_creates_then_finds_and_prices_through_the_interactive_lane() {
    let api = start(vec![Ok(three())]).await;
    let link = "https://www.pathofexile.com/trade2/search/poe2/Standard?q=%7B%22type%22%3A%22Divine%20Orb%22%7D";

    let created = api.post(&json!({ "link": link }).to_string()).await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.header("cache-control"), "no-store");
    let body = created.json();
    let id = id_of(&created);
    assert_eq!(id.len(), 32);
    assert_eq!(created.header("location"), format!("/api/v1/searches/{id}"));
    assert_eq!(body["realm"], "poe2");
    assert_eq!(body["league"], "Standard");
    assert_eq!(body["label"], "Divine Orb");
    assert_eq!(body["state"], "active");
    assert_eq!(body["tier"], "3h");
    assert_eq!(body["latest"]["outcome"], "priced");
    assert_eq!(body["latest"]["median"], 600.0);
    assert_eq!(body["latest"]["cheapest"], 500.0);
    assert_eq!(body["latest"]["currency"], "exalted");
    assert!(body.get("query").is_none());
    assert_eq!(
        *api.trade.priorities.lock().unwrap(),
        [TradePriority::Interactive]
    );

    // The same search by its query, in the other form: the same id, and no new snapshot.
    let again = api
        .post(
            &json!({"realm": "poe2", "league": "Standard", "query": {"type": "Divine Orb"}})
                .to_string(),
        )
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(id_of(&again), id);
    assert_eq!(
        again.header("content-location"),
        format!("/api/v1/searches/{id}")
    );
    assert_eq!(again.header("location"), "", "a 200 has no Location");
    assert_eq!(created.header("content-location"), "");
    assert_eq!(api.trade.priorities.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn registering_refuses_what_is_not_a_public_search() {
    let api = start(vec![]).await;
    let account = json!({"realm": "poe2", "league": "Standard", "query": {
        "filters": {"trade_filters": {"filters": {"account": {"input": "Someone"}}}}}});
    let huge =
        json!({"realm": "poe2", "league": "Standard", "query": {"term": "x".repeat(70_000)}});
    let cases: Vec<(String, &str)> = vec![
        (account.to_string(), "account-filter"),
        (huge.to_string(), "query-too-large"),
        (
            json!({"link": "https://www.pathofexile.com/trade/search/Standard/Ab3LSL5Fq"})
                .to_string(),
            "undecodable-id",
        ),
        (
            json!({"link": "https://example.com/x"}).to_string(),
            "not-a-trade-link",
        ),
        (
            json!({"realm": "poe2", "league": "Standard", "query": 5}).to_string(),
            "invalid-query",
        ),
        (
            json!({"link": "https://www.pathofexile.com/trade2/search/poe2/Standard?q=%7B%7D",
                   "query": {}, "realm": "poe2", "league": "Standard"})
            .to_string(),
            "invalid-body",
        ),
        (
            json!({"realm": "poe2", "league": "Standard"}).to_string(),
            "invalid-body",
        ),
        (
            json!({"realm": "pc", "league": "Standard", "query": {}}).to_string(),
            "invalid-body",
        ),
        (json!({"link": "x", "extra": 1}).to_string(), "invalid-body"),
        ("not json".to_string(), "invalid-body"),
        (
            json!({"realm": "poe2", "league": "", "query": {}}).to_string(),
            "invalid-body",
        ),
    ];
    for (body, kind) in cases {
        let reply = api.post(&body).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{kind}: {}",
            reply.body
        );
        assert_eq!(
            problem_type(&reply),
            format!("/api/v1/docs#problem-{kind}"),
            "{}",
            reply.body
        );
        assert_eq!(reply.header("cache-control"), "no-store");
    }
    assert!(api.trade.priorities.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_interactive_cap_and_trade_failures_leave_a_pending_search() {
    let api = start_with(vec![Ok(three()), Err(TradeError::QueueFull)], |c| {
        c.interactive_per_hour = 1;
    })
    .await;
    assert_eq!(api.register_query("One").await.json()["state"], "active");

    let capped = api.register_query("Two").await;
    assert_eq!(capped.status, StatusCode::CREATED);
    let body = capped.json();
    assert_eq!(body["state"], "pending");
    assert!(body["latest"].is_null());
    assert_eq!(body["tier"], "3h");
    assert_eq!(body["next_refresh_at"], T0);
    assert_eq!(
        api.trade.priorities.lock().unwrap().len(),
        1,
        "no second interactive search"
    );

    let failing = start(vec![Err(TradeError::QueueFull)]).await;
    let reply = failing.register_query("Three").await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(reply.json()["state"], "pending");
}

fn sustain(api: &Api, per_hour: f64) {
    api.trade_status.0.lock().unwrap().sustained_per_hour = Some(per_hour);
}

/// A real scheduler, publishing to the status the API reads, with the clock at `at`.
fn scheduler_at(api: &Api, at: i64) -> Scheduler {
    let clock = Arc::new(FixedClock::at(at));
    let rates = StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)]);
    Scheduler::new(
        api.searches.clone(),
        Arc::new(api.pricing(rates, clock.clone())),
        Arc::new(FixedBudget::of(90.0)),
        clock,
    )
    .with_report(api.report.clone())
}

/// A scheduler that has been watched for a whole hour (the status trusts its count of sends
/// only then): one idle slot an hour and a bit ago.
async fn scheduler_for(api: &Api) -> Scheduler {
    scheduler_at(api, T0 - HOUR - 100).step().await;
    scheduler_at(api, T0)
}

#[tokio::test]
async fn the_interactive_lane_uses_what_the_scheduler_leaves_of_the_budget() {
    let answers = (0..9).map(|_| Ok(three())).collect();
    let api = start_with(answers, |c| c.interactive_per_hour = 2).await;
    // 10 an hour sustained leaves 8 once 15 percent is kept free.
    sustain(&api, 10.0);
    // No scheduler published yet: the fixed cap.
    let before = api.get("/api/v1/status").await.json();
    assert_eq!(before["budget"]["interactive"]["adaptive"], false);
    assert_eq!(before["budget"]["interactive"]["allowance_per_hour"], 2);

    // Nothing is due, so the scheduler publishes an idle, unstretched slot.
    assert_eq!(scheduler_for(&api).await.step().await, Step::Idle);
    for n in 0..8 {
        let item = format!("Item{n}");
        assert_eq!(
            api.register_query(&item).await.json()["state"],
            "active",
            "{item}"
        );
    }
    assert_eq!(api.register_query("Nine").await.json()["state"], "pending");
    assert_eq!(api.trade.priorities.lock().unwrap().len(), 8);

    let status = api.get("/api/v1/status").await.json();
    assert_eq!(status["budget"]["interactive"]["adaptive"], true);
    assert_eq!(status["budget"]["interactive"]["used_last_hour"], 8);
    assert_eq!(status["budget"]["interactive"]["allowance_per_hour"], 8);
    assert_eq!(status["budget"]["interactive"]["limit_per_hour"], 2);
}

#[tokio::test]
async fn the_schedulers_own_sends_come_out_of_the_interactive_allowance() {
    let answers = (0..8).map(|_| Ok(three())).collect();
    let api = start_with(answers, |c| c.interactive_per_hour = 2).await;
    sustain(&api, 10.0);
    // Half a slot overdue: the schedule is on time, and its one send is counted.
    api.seed(Realm::Poe2, "Standard", "Old", T0 - 30).await;
    assert!(matches!(
        scheduler_for(&api).await.step().await,
        Step::Priced(_)
    ));
    let status = api.get("/api/v1/status").await.json();
    assert_eq!(status["budget"]["interactive"]["allowance_per_hour"], 7);

    for n in 0..7 {
        let item = format!("Item{n}");
        assert_eq!(api.register_query(&item).await.json()["state"], "active");
    }
    assert_eq!(api.register_query("Eight").await.json()["state"], "pending");
}

#[tokio::test]
async fn the_interactive_cap_holds_once_the_schedule_is_behind() {
    let answers = (0..4).map(|_| Ok(three())).collect();
    let api = start_with(answers, |c| c.interactive_per_hour = 1).await;
    sustain(&api, 90.0);
    // A search ten minutes overdue, which the scheduler prices: a backlog of many slots.
    api.seed(Realm::Poe2, "Standard", "Old", T0 - 600).await;
    assert!(matches!(
        scheduler_for(&api).await.step().await,
        Step::Priced(_)
    ));
    let status = api.get("/api/v1/status").await.json();
    assert_eq!(status["budget"]["interactive"]["adaptive"], false);
    assert_eq!(status["budget"]["interactive"]["allowance_per_hour"], 1);

    assert_eq!(api.register_query("One").await.json()["state"], "active");
    assert_eq!(api.register_query("Two").await.json()["state"], "pending");
}

#[tokio::test]
async fn the_cap_holds_in_the_first_hour_after_a_restart() {
    let api = start_with(vec![Ok(three())], |c| c.interactive_per_hour = 1).await;
    sustain(&api, 90.0);
    // The scheduler's count of its sends starts over with the process.
    assert_eq!(scheduler_at(&api, T0).step().await, Step::Idle);
    assert_eq!(api.register_query("One").await.json()["state"], "active");
    assert_eq!(api.register_query("Two").await.json()["state"], "pending");
}

#[tokio::test]
async fn a_first_snapshot_refused_before_the_site_gives_the_place_back() {
    let api = start_with(vec![Err(TradeError::QueueFull), Ok(three())], |c| {
        c.interactive_per_hour = 1;
    })
    .await;
    assert_eq!(api.register_query("One").await.json()["state"], "pending");
    assert_eq!(api.register_query("Two").await.json()["state"], "active");
}

#[tokio::test]
async fn the_cap_holds_when_the_budget_is_unknown_even_with_slack() {
    let api = start_with(vec![Ok(three())], |c| c.interactive_per_hour = 1).await;
    assert_eq!(scheduler_for(&api).await.step().await, Step::Idle);
    assert_eq!(api.register_query("One").await.json()["state"], "active");
    assert_eq!(api.register_query("Two").await.json()["state"], "pending");
}

#[tokio::test]
async fn registration_limits_count_new_searches_only() {
    let api = start_with(vec![], |c| c.register_per_ip_hour = 2).await;
    assert_eq!(api.register_query("One").await.status, StatusCode::CREATED);
    assert_eq!(api.register_query("Two").await.status, StatusCode::CREATED);
    // Already tracked: a plain read, allowed at the limit.
    assert_eq!(api.register_query("Two").await.status, StatusCode::OK);

    let refused = api.register_query("Three").await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(problem_type(&refused), "/api/v1/docs#problem-rate-limited");
    assert_eq!(refused.header("retry-after"), "3600");
    assert_eq!(refused.json()["retry_after_s"], 3600);
    // The refused search was not stored.
    let id = Search::new(
        Realm::Poe2,
        League::new("Standard").unwrap(),
        json!({"type": "Three"}),
    )
    .unwrap()
    .public_id();
    assert!(api.searches.find(&id).await.unwrap().is_none());

    let global = start_with(vec![], |c| c.register_global_hour = 1).await;
    assert_eq!(
        global.register_query("One").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        global.register_query("Two").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn a_search_is_read_by_id_in_a_unit_and_counts_as_a_view() {
    let api = start(vec![Ok(three())]).await;
    let id = id_of(&api.register_query("Divine Orb").await);

    let read = api.get(&format!("/api/v1/searches/{id}")).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(
        read.header("cache-control"),
        "public, max-age=60, stale-while-revalidate=60"
    );
    assert_eq!(read.json()["latest"]["median"], 600.0);

    let divine = api
        .get(&format!("/api/v1/searches/{id}?unit=divine&include=query"))
        .await
        .json();
    assert_eq!(divine["latest"]["median"], 2.0);
    assert_eq!(divine["latest"]["currency"], "divine");
    assert_eq!(divine["query"]["type"], "Divine Orb");

    let views = api.demand.views.lock().unwrap().clone();
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].1, ClientKey::from_ip("127.0.0.1".parse().unwrap()));

    let missing = api
        .get(&format!("/api/v1/searches/{}", "0".repeat(32)))
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(
        problem_type(&missing),
        "/api/v1/docs#problem-search-not-found"
    );
    let bad = api.get("/api/v1/searches/not-an-id").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(problem_type(&bad), "/api/v1/docs#problem-invalid-search-id");
    let upper = api
        .get(&format!("/api/v1/searches/{}", id.to_uppercase()))
        .await;
    assert_eq!(upper.status, StatusCode::BAD_REQUEST);
    let param = api.get(&format!("/api/v1/searches/{id}?unit=yen")).await;
    assert_eq!(param.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_type(&param),
        "/api/v1/docs#problem-invalid-parameter"
    );
    assert_eq!(
        api.demand.views.lock().unwrap().len(),
        2,
        "errors are not views"
    );
}

#[tokio::test]
async fn answers_revalidate_with_their_etag() {
    let api = start(vec![Ok(three())]).await;
    let id = id_of(&api.register_query("Divine Orb").await);
    let path = format!("/api/v1/searches/{id}");

    let first = api.get(&path).await;
    let etag = first.header("etag").to_string();
    assert!(etag.starts_with("W/\""));
    let revalidated = api
        .send(
            api.http
                .get(format!("{}{path}", api.base))
                .header("if-none-match", &etag),
        )
        .await;
    assert_eq!(revalidated.status, StatusCode::NOT_MODIFIED);
    assert_eq!(revalidated.header("etag"), etag);
    assert_eq!(revalidated.body, "");
    assert_eq!(
        api.demand.views.lock().unwrap().len(),
        2,
        "a revalidation is a view too"
    );
    let stale = api
        .send(
            api.http
                .get(format!("{}{path}", api.base))
                .header("if-none-match", "\"other\""),
        )
        .await;
    assert_eq!(stale.status, StatusCode::OK);
}

#[tokio::test]
async fn listings_show_both_prices_in_rank_order_and_never_the_seller() {
    let api = start(vec![Ok(three())]).await;
    let id = id_of(&api.register_query("Divine Orb").await);

    let reply = api.get(&format!("/api/v1/searches/{id}/listings")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["currency"], "exalted");
    assert_eq!(body["taken_at"], T0);
    let rows = body["listings"].as_array().unwrap();
    let summary: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r["rank"].as_u64().unwrap(),
                r["listed_amount"].as_f64().unwrap(),
                r["listed_currency"].as_str().unwrap(),
                r["amount"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (1, 50.0, "chaos", 500.0),
            (2, 2.0, "divine", 600.0),
            (3, 700.0, "exalted", 700.0)
        ]
    );
    assert_eq!(rows[0]["listing_id"], "b");
    assert_eq!(rows[0]["listed_at"], 1_000);
    for row in rows {
        let keys: Vec<_> = row.as_object().unwrap().keys().cloned().collect();
        assert!(
            keys.iter()
                .all(|k| !k.contains("seller") && !k.contains("account")),
            "{keys:?}"
        );
    }

    let divine = api
        .get(&format!("/api/v1/searches/{id}/listings?unit=divine"))
        .await
        .json();
    assert_eq!(divine["currency"], "divine");
    assert_eq!(divine["listings"][1]["amount"], 2.0);
    assert_eq!(divine["listings"][1]["listed_amount"], 2.0);
    assert_eq!(api.demand.views.lock().unwrap().len(), 2);

    let empty = api.register_query("Nothing").await; // no answer queued: stays pending
    let none = api
        .get(&format!("/api/v1/searches/{}/listings", id_of(&empty)))
        .await
        .json();
    assert!(none["taken_at"].is_null());
    assert_eq!(none["listings"], json!([]));
    assert_eq!(
        api.get(&format!("/api/v1/searches/{}/listings", "1".repeat(32)))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<_> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

const ITEM_KEYS: [&str; 6] = [
    "base_type",
    "icon",
    "name",
    "properties",
    "rarity",
    "type_line",
];
const SUMMARY_KEYS: [&str; 5] = ["base_type", "icon", "name", "rarity", "type_line"];

fn gem() -> Item {
    Item::new(
        None,
        "Vaal Grim Feast",
        Some("Grim Feast"),
        Some("gem"),
        Some("https://web.poecdn.com/gen/image/grim.png"),
        [("Reservation".to_string(), vec!["35 Spirit".to_string()])],
    )
    .unwrap()
}

/// Fields the API leaves out when empty, so they can't be required.
const SKIPPED_WHEN_EMPTY: [&str; 3] = ["Search.query", "LatestItem.spark", "Problem.retry_after_s"];

#[test]
fn every_field_a_response_always_sends_is_required_in_the_spec() {
    let spec: Value = serde_json::from_str(&spec_json()).unwrap();
    let schemas = spec["components"]["schemas"].as_object().unwrap();
    let mut missing = Vec::new();
    for (name, schema) in schemas {
        // Request bodies may leave fields out.
        if name.ends_with("Request")
            || name.starts_with("RegisterBy")
            || name.starts_with("Batch")
            || name == "ViewItem"
        {
            continue;
        }
        let Some(properties) = schema["properties"].as_object() else {
            continue;
        };
        let required: Vec<&str> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for property in properties.keys() {
            let field = format!("{name}.{property}");
            if !required.contains(&property.as_str())
                && !SKIPPED_WHEN_EMPTY.contains(&field.as_str())
            {
                missing.push(field);
            }
        }
    }
    assert!(missing.is_empty(), "not required: {missing:?}");
}

#[tokio::test]
async fn the_cheapest_item_is_on_the_detail_and_each_listing_has_its_item() {
    let mut cheap = listing("b", 50.0, "chaos", SELLER);
    cheap.item = Some(gem());
    let mut middle = listing("a", 2.0, "divine", SELLER);
    middle.item = Item::new(Some("Unique Name"), "Ring", None, Some("unique"), None, []);
    let api = start(vec![Ok(found(vec![
        middle,
        cheap,
        listing("c", 700.0, "exalted", SELLER),
    ]))])
    .await;
    let id = id_of(&api.register_query("Gem").await);

    let detail = api.get(&format!("/api/v1/searches/{id}")).await.json();
    let item = &detail["latest"]["cheapest_item"];
    assert_eq!(keys(item), ITEM_KEYS);
    assert_eq!(
        item,
        &json!({"name": null, "type_line": "Vaal Grim Feast", "base_type": "Grim Feast",
                "rarity": "gem", "icon": "https://web.poecdn.com/gen/image/grim.png",
                "properties": [{"name": "Reservation", "values": ["35 Spirit"]}]})
    );

    let listings = api
        .get(&format!("/api/v1/searches/{id}/listings"))
        .await
        .json();
    let rows = listings["listings"].as_array().unwrap();
    assert_eq!(rows[0]["item"], *item, "rank 1 is the cheapest");
    assert_eq!(keys(&rows[0]["item"]), ITEM_KEYS);
    assert_eq!(rows[1]["item"]["name"], "Unique Name");
    assert_eq!(rows[1]["item"]["properties"], json!([]));
    assert_eq!(rows[1]["item"]["icon"], Value::Null);
    assert!(
        rows[2]["item"].is_null(),
        "no item stays null, the key stays"
    );
    assert!(rows[2].as_object().unwrap().contains_key("item"));
}

#[tokio::test]
async fn latest_and_browse_carry_the_cheapest_item_without_properties() {
    let mut cheap = listing("b", 50.0, "chaos", SELLER);
    cheap.item = Some(gem());
    let api = start(vec![Ok(found(vec![cheap]))]).await;
    let id = id_of(&api.register_query("Gem").await);
    let old = api.seed(Realm::Poe2, "Standard", "Old", T0 - 1).await;
    api.snapshot(old.id, T0 - 10, Outcome::Priced, Some(150.0))
        .await;
    let old = public_hex(&old);

    let latest = api
        .get(&format!("/api/v1/latest?ids={id},{old}"))
        .await
        .json();
    let item = &latest["items"][0]["latest"]["cheapest_item"];
    assert_eq!(keys(item), SUMMARY_KEYS);
    assert_eq!(item["type_line"], "Vaal Grim Feast");
    assert_eq!(
        keys(&latest["items"][1]["latest"]),
        keys(&latest["items"][0]["latest"])
    );
    assert!(
        latest["items"][1]["latest"]["cheapest_item"].is_null(),
        "no listings stored"
    );

    let page = api
        .get("/api/v1/leagues/poe2/Standard/searches")
        .await
        .json();
    let rows = page["items"].as_array().unwrap();
    let ours = rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(keys(&ours["latest"]["cheapest_item"]), SUMMARY_KEYS);
    let older = rows.iter().find(|r| r["id"] == old).unwrap();
    assert!(older["latest"]["cheapest_item"].is_null());
}

#[tokio::test]
async fn a_listing_stored_without_an_item_gets_it_from_a_later_snapshot() {
    let api = start(vec![]).await;
    let record = api
        .seed(Realm::Poe2, "Standard", "Gem", T0 - 2 * HOUR)
        .await;
    let stored = |at: i64, item: Option<Item>| SnapshotToStore {
        search: record.id,
        taken_at: at,
        outcome: Outcome::Priced,
        total: 1,
        median: Some(100.0),
        cheapest: Some(100.0),
        base_per_divine: Some(300.0),
        unconverted: 0,
        listings: vec![ListingToStore {
            listing_id: "same".into(),
            seller: None,
            listed_at: None,
            amount: 100.0,
            currency: "exalted".into(),
            rate: Some(1.0),
            item,
        }],
    };
    let next = SearchUpdate {
        state: SearchState::Active,
        next_due: T0,
    };
    api.snapshots
        .append(&stored(T0 - 2 * HOUR, None), next)
        .await
        .unwrap();
    let id = public_hex(&record);
    let before = api.get(&format!("/api/v1/searches/{id}")).await.json();
    assert!(before["latest"]["cheapest_item"].is_null());

    api.snapshots
        .append(&stored(T0 - HOUR, Some(gem())), next)
        .await
        .unwrap();
    let after = api.get(&format!("/api/v1/searches/{id}")).await.json();
    assert_eq!(
        after["latest"]["cheapest_item"]["type_line"],
        "Vaal Grim Feast"
    );
}

#[tokio::test]
async fn history_buckets_in_a_unit_and_reports_its_currency() {
    let api = start(vec![]).await;
    let record = api.seed(Realm::Poe2, "Standard", "Divine Orb", T0).await;
    let id = public_hex(&record);
    let from = T0 - 6 * HOUR;
    for (n, median) in [(0, 300.0), (1, 600.0), (2, 900.0)] {
        api.snapshot(record.id, from + n * HOUR, Outcome::Priced, Some(median))
            .await;
    }
    api.snapshot(record.id, from + 3 * HOUR, Outcome::NoListings, None)
        .await;

    let reply = api
        .get(&format!(
            "/api/v1/searches/{id}/history?from={from}&to={}&resolution=1h",
            from + 6 * HOUR
        ))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["currency"], "exalted");
    assert_eq!(body["unit"], "base");
    assert_eq!(body["resolution"], "1h");
    assert_eq!(body["from"], from);
    let points = body["points"].as_array().unwrap();
    assert_eq!(points.len(), 4);
    assert_eq!(points[0]["t"], from);
    assert_eq!(points[1]["median"], 600.0);
    assert_eq!(points[3]["outcome"], "no_listings");
    assert!(points[3]["median"].is_null());
    assert_eq!(points[3]["total"], 10);

    let divine = api
        .get(&format!(
            "/api/v1/searches/{id}/history?from={from}&to={}&unit=divine",
            from + 6 * HOUR
        ))
        .await
        .json();
    assert_eq!(divine["currency"], "divine");
    assert_eq!(divine["points"][2]["median"], 3.0);

    // Without a range: the buckets up to now, so a chart can ask for "latest".
    let default = api.get(&format!("/api/v1/searches/{id}/history")).await;
    assert_eq!(default.status, StatusCode::OK);
    assert_eq!(default.json()["to"], T0 + HOUR);
    assert_eq!(default.json()["points"].as_array().unwrap().len(), 4);
    assert!(
        api.demand.views.lock().unwrap().is_empty(),
        "history is not a view"
    );

    // A poe1 search reports chaos.
    let poe1 = api.seed(Realm::Poe1, "Standard", "Chaos Orb", T0).await;
    let chaos = api
        .get(&format!("/api/v1/searches/{}/history", public_hex(&poe1)))
        .await
        .json();
    assert_eq!(chaos["currency"], "chaos");
}

#[tokio::test]
async fn history_rejects_ranges_that_would_not_cache_or_would_not_fit() {
    let api = start(vec![]).await;
    let id = public_hex(&api.seed(Realm::Poe2, "Standard", "Divine Orb", T0).await);
    let base = format!("/api/v1/searches/{id}/history");
    for query in [
        format!("?from={}&to={}", T0 - 1, T0), // not on a bucket boundary
        format!("?from={}&to={}", T0, T0 - HOUR), // backwards
        format!("?from={T0}&to={T0}"),         // empty
        format!("?from={}&to={}", T0 - 2_000 * HOUR, T0), // too many buckets
        format!("?from={}&to={}", i64::MIN, i64::MAX - (i64::MAX % HOUR)), // overflowing span
        "?resolution=2h".to_string(),
        "?from=yesterday".to_string(),
        "?unit=gold".to_string(),
    ] {
        let reply = api.get(&format!("{base}{query}")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(
            problem_type(&reply),
            "/api/v1/docs#problem-invalid-parameter",
            "{query}"
        );
    }
    // 15 minute buckets align to 900, not 3600.
    let quarter = api
        .get(&format!(
            "{base}?resolution=15m&from={}&to={}",
            T0 - 900,
            T0
        ))
        .await;
    assert_eq!(quarter.status, StatusCode::OK);
}

#[tokio::test]
async fn only_closed_ranges_that_can_no_longer_change_are_immutable() {
    let api = start(vec![]).await;
    let record = api.seed(Realm::Poe2, "Standard", "Divine Orb", T0).await;
    let id = public_hex(&record);
    let range = |to: i64| {
        format!(
            "/api/v1/searches/{id}/history?from={}&to={to}",
            to - 6 * HOUR
        )
    };
    let immutable = "public, max-age=31536000, immutable";
    let short = "public, max-age=60, stale-while-revalidate=60";

    // A no_rates snapshot in each range: the old one is final, the recent one could be filled.
    api.snapshot(record.id, T0 - 8 * DAY - 3 * HOUR, Outcome::NoRates, None)
        .await;
    api.snapshot(record.id, T0 - DAY - 3 * HOUR, Outcome::NoRates, None)
        .await;

    // Over 7 days old: a no_rates snapshot in it is final.
    let old = api.get(&range(T0 - 8 * DAY)).await;
    assert_eq!(old.json()["points"][0]["outcome"], "no_rates");
    assert_eq!(old.header("cache-control"), immutable);
    assert!(old.header("etag").starts_with("W/\""));
    // Closed, but a no_rates snapshot in it could still be filled.
    assert_eq!(
        api.get(&range(T0 - DAY)).await.header("cache-control"),
        short
    );
    // Includes the current bucket, or the future.
    assert_eq!(api.get(&range(T0)).await.header("cache-control"), short);
    assert_eq!(
        api.get(&range(T0 + HOUR)).await.header("cache-control"),
        short
    );
    // Not explicit: never immutable, however old the data is.
    let implicit = api
        .get(&format!(
            "/api/v1/searches/{id}/history?to={}",
            T0 - 8 * DAY
        ))
        .await;
    assert_eq!(implicit.header("cache-control"), short);

    // An archived league has nothing left to fill.
    let ended = api
        .leagues
        .find(Realm::Poe2, &League::new("Standard").unwrap())
        .await
        .unwrap();
    assert!(ended.is_some());
    sqlx::query("UPDATE leagues SET archived_at = ?")
        .bind(T0 - DAY)
        .execute(&api.pool)
        .await
        .unwrap();
    assert_eq!(
        api.get(&range(T0 - DAY)).await.header("cache-control"),
        immutable
    );
    assert_eq!(
        api.get(&range(T0 + HOUR)).await.header("cache-control"),
        short
    );
}

#[tokio::test]
async fn latest_answers_many_ids_without_counting_views() {
    let api = start(vec![Ok(three())]).await;
    let first = id_of(&api.register_query("Divine Orb").await);
    let pending = public_hex(&api.seed(Realm::Poe2, "Standard", "Other", T0).await);
    let poe1 = api.seed(Realm::Poe1, "Standard", "Chaos Orb", T0).await;
    api.snapshot(poe1.id, T0 - 10, Outcome::Priced, Some(150.0))
        .await;
    let poe1 = public_hex(&poe1);
    let unknown = "f".repeat(32);

    let reply = api
        .get(&format!(
            "/api/v1/latest?ids={first},{pending},{poe1},{unknown},{first}&unit=divine&spark=3"
        ))
        .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("cache-control"),
        "public, max-age=60, stale-while-revalidate=60"
    );
    let body = reply.json();
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "repeats are dropped");
    assert_eq!(items[0]["id"], first);
    assert_eq!(items[0]["currency"], "divine");
    assert_eq!(items[0]["latest"]["median"], 2.0);
    assert_eq!(items[0]["spark"][0]["median"], 2.0);
    assert!(items[1]["latest"].is_null());
    assert_eq!(items[1]["state"], "pending");
    assert_eq!(items[2]["latest"]["median"], 0.5);
    assert_eq!(body["not_found"], json!([unknown]));
    assert!(api.demand.views.lock().unwrap().is_empty());

    let plain = api.get(&format!("/api/v1/latest?ids={first}")).await.json();
    assert!(plain["items"][0].get("spark").is_none());
    assert_eq!(plain["items"][0]["currency"], "exalted");

    let many = (0..26)
        .map(|n| format!("{n:032x}"))
        .collect::<Vec<_>>()
        .join(",");
    let too_many = vec![first.clone(); 1]
        .into_iter()
        .chain((0..100).map(|n| format!("{n:032x}")))
        .collect::<Vec<_>>()
        .join(",");
    for bad in [
        "/api/v1/latest".to_string(),
        "/api/v1/latest?ids=".to_string(),
        "/api/v1/latest?ids=zzz".to_string(),
        format!("/api/v1/latest?ids={first},"),
        format!("/api/v1/latest?ids={first}&spark=49"),
        format!("/api/v1/latest?ids={many}&spark=48"),
        format!("/api/v1/latest?ids={too_many}"),
    ] {
        let reply = api.get(&bad).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        problem_type(&reply);
    }
}

#[tokio::test]
async fn browsing_pages_with_a_cursor_and_does_not_count_views() {
    let api = start(vec![]).await;
    let league = "Fate of the Vaal";
    let mut ids = Vec::new();
    for (n, item) in ["One", "Two", "Three", "Four", "Five"]
        .into_iter()
        .enumerate()
    {
        let record = api
            .seed(Realm::Poe2, league, item, T0 + i64::try_from(n).unwrap())
            .await;
        ids.push(public_hex(&record));
    }
    api.snapshot(SearchId(1), T0, Outcome::Priced, Some(300.0))
        .await;
    let path = "/api/v1/leagues/poe2/Fate%20of%20the%20Vaal/searches";

    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..3 {
        let url = match &cursor {
            Some(c) => format!("{path}?sort=recent&limit=2&cursor={c}"),
            None => format!("{path}?sort=recent&limit=2"),
        };
        let reply = api.get(&url).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply.header("cache-control"),
            "public, max-age=60, stale-while-revalidate=60"
        );
        let body = reply.json();
        for item in body["items"].as_array().unwrap() {
            assert_eq!(item["league"], league);
            seen.push(item["id"].as_str().unwrap().to_string());
        }
        cursor = body["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    assert!(cursor.is_none());
    ids.reverse();
    assert_eq!(seen, ids, "newest first, every search once");

    let popular = api.get(&format!("{path}?unit=divine")).await.json();
    assert_eq!(popular["items"].as_array().unwrap().len(), 5);
    let priced = popular["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| !i["latest"].is_null())
        .unwrap();
    assert_eq!(priced["latest"]["median"], 1.0);
    assert!(priced.get("query").is_none());
    assert!(api.demand.views.lock().unwrap().is_empty());

    for (bad, status, kind) in [
        (
            "/api/v1/leagues/poe2/Nowhere/searches".to_string(),
            404,
            "league-not-found",
        ),
        (
            "/api/v1/leagues/pc/Standard/searches".to_string(),
            400,
            "invalid-parameter",
        ),
        (format!("{path}?cursor=garbage"), 400, "invalid-parameter"),
        (format!("{path}?limit=0"), 400, "invalid-parameter"),
        (format!("{path}?limit=101"), 400, "invalid-parameter"),
        (format!("{path}?sort=best"), 400, "invalid-parameter"),
    ] {
        let reply = api.get(&bad).await;
        assert_eq!(reply.status.as_u16(), status, "{bad}");
        assert_eq!(problem_type(&reply), format!("/api/v1/docs#problem-{kind}"));
    }
    let nowhere = api.get("/api/v1/leagues/poe2/Nowhere/searches").await;
    assert_eq!(nowhere.json()["detail"], "no such league");
}

#[tokio::test]
async fn leagues_list_both_realms_with_their_state() {
    let api = start(vec![]).await;
    api.seed(Realm::Poe2, "Fate of the Vaal", "A", T0).await;
    api.seed(Realm::Poe1, "Mirage", "B", T0).await;
    api.leagues
        .mark_ended(Realm::Poe1, &League::new("Mirage").unwrap(), T0 + 5)
        .await
        .unwrap();

    let reply = api.get("/api/v1/leagues").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.header("cache-control"),
        "public, max-age=300, stale-while-revalidate=300"
    );
    let all = reply.json();
    let leagues = all["leagues"].as_array().unwrap();
    assert_eq!(leagues.len(), 2);
    let state_of =
        |name: &str| leagues.iter().find(|l| l["name"] == name).unwrap()["state"].clone();
    assert_eq!(state_of("Fate of the Vaal"), "running");
    assert_eq!(state_of("Mirage"), "ended");
    let only = api.get("/api/v1/leagues?realm=poe1").await.json();
    assert_eq!(only["leagues"].as_array().unwrap().len(), 1);
    assert_eq!(only["leagues"][0]["realm"], "poe1");
    assert_eq!(
        api.get("/api/v1/leagues?realm=pc").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn status_reports_an_idle_service_and_the_interactive_use_without_counting_views() {
    let api = start(vec![Ok(three())]).await;
    let first = api.get("/api/v1/status").await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.header("cache-control"), "public, max-age=15");
    let idle = first.json();
    // Jobs are off: no scheduler, nothing stretched, nothing queued or held.
    assert_eq!(idle["scheduler"]["running"], false);
    assert_eq!(idle["scheduler"]["stretch_factor"], 1.0);
    assert!(idle["scheduler"]["observed_at"].is_null());
    assert!(idle["budget"]["sustained_per_hour"].is_null());
    assert!(idle["budget"]["scheduled"]["demand_per_hour"].is_null());
    assert_eq!(idle["budget"]["interactive"]["used_last_hour"], 0);
    assert_eq!(idle["budget"]["interactive"]["adaptive"], false);
    assert!(
        idle["budget"]["interactive"]["allowance_per_hour"]
            .as_u64()
            .unwrap()
            >= idle["budget"]["interactive"]["limit_per_hour"]
                .as_u64()
                .unwrap()
    );
    assert!(
        idle["budget"]["interactive"]["limit_per_hour"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(idle["queue"], json!({ "interactive": 0, "background": 0 }));
    assert_eq!(idle["paused"], false);
    assert!(
        idle.as_object().unwrap().contains_key("paused_until"),
        "always present"
    );
    assert!(idle["paused_until"].is_null());

    let link = "https://www.pathofexile.com/trade2/search/poe2/Standard?q=%7B%22type%22%3A%22Divine%20Orb%22%7D";
    assert_eq!(
        api.post(&json!({ "link": link }).to_string()).await.status,
        StatusCode::CREATED
    );
    let used = api.get("/api/v1/status").await;
    assert_eq!(used.json()["budget"]["interactive"]["used_last_hour"], 1);

    let tag = used.header("etag").to_string();
    let again = api
        .send(
            api.http
                .get(format!("{}/api/v1/status", api.base))
                .header("if-none-match", tag),
        )
        .await;
    assert_eq!(again.status, StatusCode::NOT_MODIFIED);

    assert!(
        api.demand.views.lock().unwrap().is_empty(),
        "status is not a view"
    );
}

#[tokio::test]
async fn clients_are_keyed_by_the_cdn_header_only_from_a_trusted_peer() {
    let trusted = start_with(vec![], |c| {
        c.client_ip_header = Some("CF-Connecting-IP".into());
        c.trusted_proxies = vec![Cidr::parse("127.0.0.0/8").unwrap()];
    })
    .await;
    let id = public_hex(&trusted.seed(Realm::Poe2, "Standard", "A", T0).await);
    let url = format!("{}/api/v1/searches/{id}", trusted.base);
    trusted
        .send(
            trusted
                .http
                .get(&url)
                .header("cf-connecting-ip", "2001:db8:1:2:aaaa::1"),
        )
        .await;
    trusted
        .send(
            trusted
                .http
                .get(&url)
                .header("cf-connecting-ip", "2001:db8:1:2:bbbb::7"),
        )
        .await;
    let views = trusted.demand.views.lock().unwrap().clone();
    assert_eq!(
        views[0].1,
        ClientKey::from_ip("2001:db8:1:2::".parse().unwrap())
    );
    assert_eq!(views[0].1, views[1].1, "an IPv6 client is its /64");

    let untrusted = start_with(vec![], |c| {
        c.client_ip_header = Some("CF-Connecting-IP".into());
        c.trusted_proxies = vec![Cidr::parse("10.0.0.0/8").unwrap()];
    })
    .await;
    let id = public_hex(&untrusted.seed(Realm::Poe2, "Standard", "A", T0).await);
    untrusted
        .send(
            untrusted
                .http
                .get(format!("{}/api/v1/searches/{id}", untrusted.base))
                .header("cf-connecting-ip", "203.0.113.9"),
        )
        .await;
    assert_eq!(
        untrusted.demand.views.lock().unwrap()[0].1,
        ClientKey::from_ip("127.0.0.1".parse().unwrap()),
        "a spoofed header from anyone else is ignored"
    );
}

#[tokio::test]
async fn the_spec_is_served_and_the_docs_page_describes_every_operation() {
    let api = start(vec![]).await;
    let served = api.get("/api/v1/openapi.json").await;
    assert_eq!(served.status, StatusCode::OK);
    assert_eq!(served.header("content-type"), "application/json");
    assert_eq!(served.body, spec_json());
    let spec = served.json();
    assert_eq!(spec["openapi"], "3.1.0");
    assert_eq!(spec["info"]["version"], API_VERSION);
    assert!(
        spec["paths"]
            .as_object()
            .unwrap()
            .keys()
            .all(|p| p.starts_with("/api/v1/"))
    );

    let docs = api.get("/api/v1/docs").await;
    assert_eq!(docs.status, StatusCode::OK);
    assert!(docs.header("content-type").starts_with("text/html"));
    for path in spec["paths"].as_object().unwrap().keys() {
        assert!(
            docs.body.contains(path.as_str()),
            "{path} is not documented"
        );
    }
    assert!(docs.body.contains("id=\"problem-account-filter\""));
    assert!(docs.body.contains("id=\"schema-Search\""));
    // The page's one inline script is the theme toggle; nothing is loaded from anywhere.
    assert!(!docs.body.contains("src=") && !docs.body.contains("<link"));
}

/// Every documented operation exists, with the method and the success status it claims.
#[tokio::test]
async fn every_operation_in_the_spec_is_served() {
    let api = start(vec![]).await;
    let id = public_hex(&api.seed(Realm::Poe2, "Standard", "Divine Orb", T0).await);
    let spec: Value = serde_json::from_str(&spec_json()).unwrap();
    let mut operations = 0;
    for (path, item) in spec["paths"].as_object().unwrap() {
        let url = path
            .replace("{id}", &id)
            .replace("{realm}", "poe2")
            .replace("{league}", "Standard");
        for (method, op) in item.as_object().unwrap() {
            operations += 1;
            let request = match method.as_str() {
                "get" => api.http.request(Method::GET, format!("{}{url}", api.base)),
                "post" => api
                    .http
                    .post(format!("{}{url}", api.base))
                    .header("content-type", "application/json")
                    .body(
                        json!({"realm": "poe2", "league": "Standard", "query": {"type": "Spec"}})
                            .to_string(),
                    ),
                other => panic!("{other}"),
            };
            let reply = api.send(request).await;
            let documented: Vec<&str> = op["responses"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert!(
                documented.contains(&reply.status.as_str()),
                "{method} {path} answered {} but documents {documented:?}",
                reply.status
            );
        }
    }
    assert_eq!(operations, 11);
}

#[test]
fn the_committed_spec_matches_the_code() {
    let committed =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../openapi.json"))
            .expect("openapi.json at the repository root");
    assert!(
        committed == spec_json(),
        "openapi.json is out of date: run scripts/gen-openapi.sh and commit the result"
    );
}

#[test]
fn the_spec_is_deterministic_with_sorted_keys_and_a_constant_version() {
    assert_eq!(spec_json(), spec_json());
    let value: Value = serde_json::from_str(&spec_json()).unwrap();
    assert_eq!(value["info"]["version"], API_VERSION);
    assert_ne!(value["info"]["version"], env!("CARGO_PKG_VERSION"));
    // Re-serialising sorted keys changes nothing.
    assert_eq!(
        serde_json::to_string_pretty(&value).unwrap() + "\n",
        spec_json()
    );
}

#[tokio::test]
async fn a_client_wakes_at_most_ten_dormant_searches_an_hour() {
    let api = start(vec![]).await;
    let dormant = api.seed(Realm::Poe2, "Standard", "Old", T0).await;
    let active = api.seed(Realm::Poe2, "Standard", "New", T0).await;
    sqlx::query("UPDATE searches SET state = 'dormant' WHERE id = ?")
        .bind(dormant.id.0)
        .execute(&api.pool)
        .await
        .unwrap();
    for _ in 0..12 {
        api.get(&format!("/api/v1/searches/{}", public_hex(&dormant)))
            .await;
    }
    for _ in 0..12 {
        api.get(&format!(
            "/api/v1/searches/{}/listings",
            public_hex(&active)
        ))
        .await;
    }
    let views = api.demand.views.lock().unwrap().clone();
    let of = |id: SearchId| views.iter().filter(|(s, _)| *s == id).count();
    assert_eq!(of(dormant.id), 10, "the wake cap stops the rest");
    assert_eq!(of(active.id), 12, "an active search's views are not capped");
}

#[tokio::test]
async fn racing_registrations_create_one_search_and_one_snapshot() {
    let api = start(vec![Ok(three())]).await;
    let body =
        json!({"realm": "poe2", "league": "Standard", "query": {"type": "Race"}}).to_string();
    let replies = futures_util::future::join_all((0..8).map(|_| api.post(&body))).await;
    let created = replies
        .iter()
        .filter(|r| r.status == StatusCode::CREATED)
        .count();
    let found = replies
        .iter()
        .filter(|r| r.status == StatusCode::OK)
        .count();
    assert_eq!(
        (created, found),
        (1, 7),
        "{:?}",
        replies.iter().map(|r| r.status).collect::<Vec<_>>()
    );
    assert_eq!(
        api.trade.priorities.lock().unwrap().len(),
        1,
        "one first snapshot"
    );
    let ids: std::collections::HashSet<_> = replies.iter().map(id_of).collect();
    assert_eq!(ids.len(), 1);
}

#[tokio::test]
async fn a_first_snapshot_that_takes_too_long_leaves_the_search_pending() {
    let api = build(vec![], |_| {}, true).await;
    let reply = api.register_query("Slow").await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(reply.json()["state"], "pending");
    assert!(reply.json()["latest"].is_null());
    assert_eq!(api.register_query("Slow").await.status, StatusCode::OK);
}

#[tokio::test]
async fn problems_come_as_problem_json_for_every_failure() {
    let api = start(vec![]).await;
    let too_big = format!(r#"{{"link": "{}"}}"#, "x".repeat(300 * 1024));
    let reply = api.post(&too_big).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(problem_type(&reply), "/api/v1/docs#problem-body-too-large");

    let unknown = api.get("/api/v1/nowhere").await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(
        problem_type(&unknown),
        "/api/v1/docs#problem-route-not-found"
    );

    let wrong = api
        .send(api.http.delete(format!("{}/api/v1/searches", api.base)))
        .await;
    assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong.header("allow"), "POST");
    assert_eq!(
        problem_type(&wrong),
        "/api/v1/docs#problem-method-not-allowed"
    );
    let post = api
        .send(api.http.post(format!("{}/api/v1/leagues", api.base)))
        .await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post.header("allow"), "GET, HEAD");
    assert_eq!(
        problem_type(&post),
        "/api/v1/docs#problem-method-not-allowed"
    );
    assert!(
        post.json()["detail"]
            .as_str()
            .unwrap()
            .contains("GET, HEAD")
    );

    // A path that isn't valid UTF-8 once decoded.
    let bytes = api.get("/api/v1/searches/%ff").await;
    assert_eq!(bytes.status, StatusCode::BAD_REQUEST);
    problem_type(&bytes);
    let league = api.get("/api/v1/leagues/poe2/%ff/searches").await;
    assert_eq!(league.status, StatusCode::BAD_REQUEST);
    problem_type(&league);
}

#[tokio::test]
async fn the_client_header_may_be_a_list_with_ports() {
    let api = start_with(vec![], |c| {
        c.client_ip_header = Some("X-Forwarded-For".into());
        c.trusted_proxies = vec![
            Cidr::parse("127.0.0.0/8").unwrap(),
            Cidr::parse("10.0.0.0/8").unwrap(),
        ];
    })
    .await;
    let id = public_hex(&api.seed(Realm::Poe2, "Standard", "A", T0).await);
    let url = format!("{}/api/v1/searches/{id}", api.base);
    // The connection is from 127.0.0.1 (a mapped address on a dual-stack listener).
    for header in ["198.51.100.1, 203.0.113.9:4711, 10.0.0.5", "203.0.113.9"] {
        api.send(api.http.get(&url).header("x-forwarded-for", header))
            .await;
    }
    let views = api.demand.views.lock().unwrap().clone();
    let expected = ClientKey::from_ip("203.0.113.9".parse().unwrap());
    assert_eq!(
        views.iter().map(|v| v.1.clone()).collect::<Vec<_>>(),
        [expected.clone(), expected]
    );
}

// --- Service tokens: views, keepalives and registration without limits ---

const SECRET: &str = "queue-secret-1";
const USER_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const USER_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn token_config(config: &mut ApiConfig) {
    use sha2::Digest as _;
    let hash: [u8; 32] = sha2::Sha256::digest(SECRET.as_bytes()).into();
    config.service_tokens = vec![ServiceToken {
        name: "queue".into(),
        hash,
    }];
}

impl Api {
    async fn views(&self, auth: Option<&str>, body: &Value) -> Reply {
        let mut request = self
            .http
            .post(format!("{}/api/v1/views", self.base))
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        self.send(request).await
    }

    async fn post_as_service(&self, body: &Value) -> Reply {
        self.send(
            self.http
                .post(format!("{}/api/v1/searches", self.base))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {SECRET}"))
                .body(body.to_string()),
        )
        .await
    }

    async fn record(&self, id: SearchId) -> SearchRecord {
        let raw: Vec<u8> = sqlx::query_scalar("SELECT public_id FROM searches WHERE id = ?")
            .bind(id.0)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let public = <[u8; 16]>::try_from(raw).unwrap();
        self.searches.find(&public).await.unwrap().unwrap()
    }

    async fn make_dormant(&self, id: SearchId) {
        sqlx::query("UPDATE searches SET state = 'dormant', last_view = ? WHERE id = ?")
            .bind(T0 - 20 * DAY)
            .bind(id.0)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn bearer() -> String {
    format!("Bearer {SECRET}")
}

#[tokio::test]
async fn a_token_is_needed_for_views_and_a_bad_one_is_never_anonymous() {
    let api = start_with(vec![], token_config).await;
    let id = public_hex(&api.seed(Realm::Poe2, "Standard", "Orb", T0).await);
    let body = json!({"views": [{"id": id, "client": USER_A}]});
    let wrong = format!("Bearer {SECRET}x");
    let cases: Vec<Option<&str>> = vec![
        None,
        Some(&wrong),
        Some("Bearer"),
        Some("Basic dXNlcjpwdw=="),
        Some(SECRET),
    ];
    for auth in cases {
        let reply = api.views(auth, &body).await;
        // A Bearer credential that isn't well formed is a 400 `invalid_request`; only a
        // well-formed unknown token is `invalid_token` (RFC 6750 section 3.1).
        let (status, kind, challenge) = match auth {
            Some("Bearer") => (
                StatusCode::BAD_REQUEST,
                "malformed-authorization",
                r#"Bearer error="invalid_request""#,
            ),
            Some(token) if token == wrong => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                r#"Bearer error="invalid_token""#,
            ),
            _ => (StatusCode::UNAUTHORIZED, "unauthorized", "Bearer"),
        };
        assert_eq!(reply.status, status, "{auth:?}");
        assert_eq!(problem_type(&reply), format!("/api/v1/docs#problem-{kind}"));
        assert_eq!(reply.header("www-authenticate"), challenge, "{auth:?}");
    }
    // Registering with a bad token is a 401 too, not an anonymous registration.
    let register = api
        .send(
            api.http
                .post(format!("{}/api/v1/searches", api.base))
                .header("content-type", "application/json")
                .header("authorization", wrong.as_str())
                .body(
                    json!({"realm": "poe2", "league": "Standard", "query": {"type": "X"}})
                        .to_string(),
                ),
        )
        .await;
    assert_eq!(register.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        register.header("www-authenticate"),
        r#"Bearer error="invalid_token""#
    );
    // And `client` without a token is refused rather than ignored.
    let anonymous = api
        .post(
            &json!({"realm": "poe2", "league": "Standard", "query": {"type": "X"}, "client": USER_A})
                .to_string(),
        )
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    assert!(api.demand.views.lock().unwrap().is_empty());

    // With no tokens configured, every token is unknown.
    let none = start(vec![]).await;
    let reply = none.views(Some(&bearer()), &body).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    // Reads need no token.
    assert_eq!(none.get("/api/v1/leagues").await.status, StatusCode::OK);
}

#[tokio::test]
async fn views_are_counted_per_delegated_key_and_unknown_ids_are_reported() {
    let api = start_with(vec![], token_config).await;
    let known = api.seed(Realm::Poe2, "Standard", "Orb", T0).await;
    let id = public_hex(&known);
    let missing = "0".repeat(32);
    let reply = api
        .views(
            Some(&bearer()),
            &json!({"views": [
                {"id": id, "client": USER_A},
                {"id": id, "client": USER_B, "kind": "view"},
                {"id": missing, "client": USER_A},
                {"id": missing, "client": USER_B},
                {"id": id, "kind": "keepalive"},
            ]}),
        )
        .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    assert_eq!(
        reply.json(),
        json!({"accepted": 3, "unknown": 2, "not_found": [missing]})
    );

    let views = api.demand.views.lock().unwrap().clone();
    let name: Arc<str> = "queue".into();
    let key = |user: &str| {
        let mut raw = [0_u8; 16];
        raw.fill(u8::from_str_radix(&user[..2], 16).unwrap());
        ClientKey::delegated(&name, raw)
    };
    assert_eq!(views, [(known.id, key(USER_A)), (known.id, key(USER_B))]);
    assert_eq!(*api.demand.keepalives.lock().unwrap(), [known.id]);
    // A delegated key is not the IP of whoever connects.
    assert!(
        views
            .iter()
            .all(|(_, c)| *c != ClientKey::from_ip("127.0.0.1".parse().unwrap()))
    );
}

#[tokio::test]
async fn a_bad_views_batch_is_refused_whole() {
    let api = start_with(vec![], token_config).await;
    let id = public_hex(&api.seed(Realm::Poe2, "Standard", "Orb", T0).await);
    let item = json!({"id": id, "client": USER_A});
    let big: Vec<Value> = vec![item.clone(); 501];
    let cases = [
        json!({"views": [item.clone(), {"id": "nope", "client": USER_A}]}),
        json!({"views": [item.clone(), {"id": id}]}),
        json!({"views": [{"id": id, "client": "short"}]}),
        json!({"views": [{"id": id, "client": USER_A, "kind": "like"}]}),
        json!({"views": [item.clone()], "extra": true}),
        json!({"views": big}),
        json!([]),
    ];
    for body in cases {
        let reply = api.views(Some(&bearer()), &body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(problem_type(&reply), "/api/v1/docs#problem-invalid-body");
    }
    let limit = vec![item; 500];
    let ok = api.views(Some(&bearer()), &json!({"views": limit})).await;
    assert_eq!(ok.status, StatusCode::ACCEPTED);
    assert_eq!(ok.json()["accepted"], 500);
    // Nothing from the refused batches was counted.
    assert_eq!(api.demand.views.lock().unwrap().len(), 500);
    let huge = api
        .send(
            api.http
                .post(format!("{}/api/v1/views", api.base))
                .header("authorization", bearer())
                .header("content-type", "application/json")
                .body("x".repeat(200 * 1024)),
        )
        .await;
    assert_eq!(huge.status, StatusCode::PAYLOAD_TOO_LARGE);
    let get = api.get("/api/v1/views").await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(get.header("allow"), "POST");
    assert_eq!(
        problem_type(&get),
        "/api/v1/docs#problem-method-not-allowed"
    );
}

/// Real counting and flushing: what a keepalive and a delegated view do to the stored search.
async fn start_flushing() -> (Api, DemandFlush) {
    let clock = Arc::new(FixedClock::at(T0));
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let api = build_with(vec![], token_config, false, Some(counter.clone())).await;
    let flush = DemandFlush::new(
        counter,
        api.searches.clone(),
        clock,
        Arc::new(FixedBudget::of(90.0)),
    );
    (api, flush)
}

#[tokio::test]
async fn a_keepalive_moves_the_dormancy_clock_and_wakes_without_a_score() {
    let (api, flush) = start_flushing().await;
    let idle = api
        .seed(Realm::Poe2, "Standard", "Idle", T0 - 30 * DAY)
        .await;
    let dormant = api
        .seed(Realm::Poe2, "Standard", "Asleep", T0 - 30 * DAY)
        .await;
    api.make_dormant(dormant.id).await;
    assert_eq!(api.record(idle.id).await.last_view, T0 - 30 * DAY);

    let reply = api
        .views(
            Some(&bearer()),
            &json!({"views": [
                {"id": public_hex(&idle), "kind": "keepalive"},
                {"id": public_hex(&dormant), "kind": "keepalive"},
            ]}),
        )
        .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    // The read path doesn't write: nothing changed before the flush.
    assert_eq!(api.record(dormant.id).await.state, SearchState::Dormant);
    flush.flush().await.unwrap();

    let idle = api.record(idle.id).await;
    assert_eq!(idle.last_view, T0, "the dormancy clock moved");
    assert_eq!(idle.demand_score, 0, "no score for a keepalive");
    let woken = api.record(dormant.id).await;
    assert_eq!(woken.state, SearchState::Active);
    assert_eq!(woken.next_due, T0);
    assert_eq!(woken.demand_score, 0);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_demand")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no visitor was counted");
}

#[tokio::test]
async fn delegated_views_count_once_a_day_per_user_and_wake_past_the_global_cap() {
    let (api, flush) = start_flushing().await;
    let search = api
        .seed(Realm::Poe2, "Standard", "Orb", T0 - 30 * DAY)
        .await;
    let id = public_hex(&search);
    // Fill the anonymous wake cap (30 an hour), so an anonymous wake would have to wait.
    sqlx::query("INSERT INTO search_wakes (at) VALUES (?)")
        .bind(T0 - 10)
        .execute(&api.pool)
        .await
        .unwrap();
    for _ in 1..30 {
        sqlx::query("INSERT INTO search_wakes (at) VALUES (?)")
            .bind(T0 - 10)
            .execute(&api.pool)
            .await
            .unwrap();
    }
    api.make_dormant(search.id).await;
    let views = |users: &[&str]| json!({"views": users.iter().map(|u| json!({"id": id, "client": u})).collect::<Vec<_>>()});
    // The same user three times, and another once: two visitors.
    let reply = api
        .views(Some(&bearer()), &views(&[USER_A, USER_A, USER_A, USER_B]))
        .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    flush.flush().await.unwrap();
    let after = api.record(search.id).await;
    assert_eq!(after.demand_score, 2);
    assert_eq!(
        after.state,
        SearchState::Active,
        "a service wake ignores the cap"
    );
    // The next batch repeats a user and adds a third.
    api.views(
        Some(&bearer()),
        &views(&[USER_A, "cccccccccccccccccccccccccccccccc"]),
    )
    .await;
    flush.flush().await.unwrap();
    assert_eq!(api.record(search.id).await.demand_score, 3);
}

#[tokio::test]
async fn a_service_registers_past_every_limit_and_reports_its_user() {
    let api = start_with(vec![], |c| {
        token_config(c);
        c.register_per_ip_hour = 1;
        c.register_per_ip_day = 1;
        c.register_global_hour = 1;
        c.interactive_per_hour = 1;
    })
    .await;
    let mut ids = Vec::new();
    for item in ["One", "Two", "Three", "Four"] {
        let reply = api
            .post_as_service(&json!({
                "realm": "poe2", "league": "Standard", "query": {"type": item}, "client": USER_A
            }))
            .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
        ids.push(id_of(&reply));
    }
    // Registering what is tracked also counts as the user's view.
    let again = api
        .post_as_service(&json!({
            "realm": "poe2", "league": "Standard", "query": {"type": "One"}, "client": USER_B
        }))
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(api.demand.views.lock().unwrap().len(), 5);
    assert!(
        api.demand
            .views
            .lock()
            .unwrap()
            .iter()
            .all(|(_, c)| c.is_delegated())
    );

    // The interactive cap still holds: one snapshot at once, the rest pending.
    let states: Vec<String> = {
        let mut out = Vec::new();
        for id in &ids {
            out.push(
                api.get(&format!("/api/v1/searches/{id}")).await.json()["state"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        out
    };
    assert!(
        states.iter().all(|s| s == "pending"),
        "the stub answers nothing: {states:?}"
    );

    // An anonymous caller from the same address is still limited.
    assert_eq!(api.register_query("Five").await.status, StatusCode::CREATED);
    assert_eq!(
        api.register_query("Six").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // A malformed client is a 400.
    let bad = api
        .post_as_service(&json!({
            "realm": "poe2", "league": "Standard", "query": {"type": "Seven"}, "client": "x"
        }))
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_interactive_cap_still_binds_a_service_registration() {
    let api = start_with(vec![Ok(three())], |c| {
        token_config(c);
        c.interactive_per_hour = 1;
    })
    .await;
    let first = api
        .post_as_service(&json!({"realm": "poe2", "league": "Standard", "query": {"type": "A"}}))
        .await;
    assert_eq!(first.json()["state"], "active");
    let second = api
        .post_as_service(&json!({"realm": "poe2", "league": "Standard", "query": {"type": "B"}}))
        .await;
    assert_eq!(second.status, StatusCode::CREATED);
    assert_eq!(second.json()["state"], "pending");
}

#[tokio::test]
async fn registering_a_dormant_search_wakes_it_and_anonymous_wakes_stay_limited() {
    let (api, flush) = start_flushing().await;
    let dormant = api
        .seed(Realm::Poe2, "Standard", "Asleep", T0 - 30 * DAY)
        .await;
    api.make_dormant(dormant.id).await;
    let reply = api.register_query("Asleep").await;
    assert_eq!(reply.status, StatusCode::OK);
    flush.flush().await.unwrap();
    let woken = api.record(dormant.id).await;
    assert_eq!(woken.state, SearchState::Active);
    assert_eq!(woken.next_due, T0);
    assert_eq!(woken.last_view, T0);

    // Over the per-client wake limit, the registration still answers but wakes nothing.
    let many = start_with(vec![], |_| {}).await;
    let mut dormant_ids = Vec::new();
    for n in 0..12 {
        let record = many
            .seed(Realm::Poe2, "Standard", &format!("D{n}"), T0)
            .await;
        many.make_dormant(record.id).await;
        dormant_ids.push(record.id);
    }
    for n in 0..12 {
        assert_eq!(
            many.register_query(&format!("D{n}")).await.status,
            StatusCode::OK
        );
    }
    let counted: Vec<SearchId> = many
        .demand
        .views
        .lock()
        .unwrap()
        .iter()
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(counted.len(), 10, "the same cap as a view");

    // A service wakes without any cap.
    let service = start_with(vec![], token_config).await;
    for n in 0..12 {
        let record = service
            .seed(Realm::Poe2, "Standard", &format!("D{n}"), T0)
            .await;
        service.make_dormant(record.id).await;
        let reply = service
            .post_as_service(
                &json!({"realm": "poe2", "league": "Standard", "query": {"type": format!("D{n}")}}),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK);
    }
    assert_eq!(service.demand.keepalives.lock().unwrap().len(), 12);
}

/// A problem body says where and what kind, never what the caller sent (serde's own text
/// quotes field names and values).
#[tokio::test]
async fn problem_details_do_not_repeat_the_request() {
    const MARKER: &str = "EchoMarker";
    let api = start_with(vec![], token_config).await;
    let id = public_hex(&api.seed(Realm::Poe2, "Standard", "Orb", T0).await);
    let replies = vec![
        api.views(
            Some(&bearer()),
            &json!({"views": [{"id": id, "client": USER_A, MARKER: 1}]}),
        )
        .await,
        api.views(
            Some(&bearer()),
            &json!({"views": [{"id": id, "client": USER_A, "kind": MARKER}]}),
        )
        .await,
        api.views(Some(&bearer()), &json!({MARKER: []})).await,
        api.post(&json!({"link": "x", MARKER: 1}).to_string()).await,
        api.post(&json!({"realm": MARKER, "league": "Standard", "query": {}}).to_string())
            .await,
        api.post(
            &json!({"realm": "poe2", "league": "Standard", "query": {"query": {}, MARKER: 1}})
                .to_string(),
        )
        .await,
        api.get(&format!("/api/v1/searches/{id}?unit={MARKER}"))
            .await,
        api.get(&format!("/api/v1/latest?ids={id}&spark={MARKER}"))
            .await,
        api.get(&format!("/api/v1/searches/{id}/history?from={MARKER}"))
            .await,
    ];
    for reply in replies {
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
        assert!(!reply.body.contains(MARKER), "echoed: {}", reply.body);
    }
}

// --- Batch registration (service token) ---

impl Api {
    async fn batch(&self, auth: Option<&str>, body: &Value) -> Reply {
        let mut request = self
            .http
            .post(format!("{}/api/v1/searches/batch", self.base))
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(auth) = auth {
            request = request.header("authorization", auth);
        }
        self.send(request).await
    }
}

fn item(name: &str) -> Value {
    json!({"realm": "poe2", "league": "Standard", "query": {"type": name}})
}

#[tokio::test]
async fn a_batch_needs_a_known_token() {
    let api = start_with(vec![], token_config).await;
    let body = json!({"searches": [item("A")]});
    for auth in [
        None,
        Some("Bearer nope"),
        Some("Basic abc"),
        Some("Bearer two words"),
    ] {
        let reply = api.batch(auth, &body).await;
        if auth == Some("Bearer two words") {
            assert_eq!(reply.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                reply.header("www-authenticate"),
                r#"Bearer error="invalid_request""#
            );
            continue;
        }
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{auth:?}");
        assert!(problem_type(&reply).ends_with("#problem-unauthorized"));
        let challenge = if auth == Some("Bearer nope") {
            r#"Bearer error="invalid_token""#
        } else {
            "Bearer"
        };
        assert_eq!(reply.header("www-authenticate"), challenge, "{auth:?}");
    }
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

#[tokio::test]
async fn a_batch_reports_each_item_and_repeating_it_only_finds_them() {
    let api = start_with(vec![], token_config).await;
    let dormant = api
        .seed(Realm::Poe2, "Standard", "Asleep", T0 - 30 * DAY)
        .await;
    api.make_dormant(dormant.id).await;
    let body = json!({"searches": [
        item("A"),
        item("A"),
        item("Asleep"),
        {"link": "https://example.com/nope"},
        {"realm": "poe2", "league": "Standard", "query": {"type": "B"}, "client": USER_A},
        {"bogus": true},
        item("B"),
        {"link": "https://example.com/ECHOMARK-link"},
        {"ECHOMARK-key": 1},
        {"realm": "poe2", "league": "ECHOMARK#league\u{0}", "query": {"type": "X"}},
        {"realm": "poe2", "league": "Standard", "query": "ECHOMARK-query"},
        "ECHOMARK-scalar",
    ]});
    let reply = api.batch(Some(&bearer()), &body).await;
    assert_eq!(reply.status, StatusCode::OK);
    let results = reply.json()["results"].as_array().unwrap().clone();
    assert_eq!(results.len(), 12);
    assert!(
        !reply.body.contains("ECHOMARK"),
        "never echoes the request: {}",
        reply.body
    );
    assert_eq!(reply.header("cache-control"), "no-store");
    for (n, r) in results.iter().enumerate() {
        assert_eq!(r["index"], n);
    }
    let status: Vec<_> = results
        .iter()
        .map(|r| r["result"].as_str().unwrap())
        .collect();
    assert_eq!(
        status,
        [
            "created", "existing", "existing", "invalid", "invalid", "invalid", "created",
            "invalid", "invalid", "invalid", "invalid", "invalid"
        ]
    );
    assert_eq!(results[0]["id"], results[1]["id"], "duplicates share an id");
    assert_eq!(results[0]["state"], "pending");
    assert_eq!(results[2]["id"], public_hex(&dormant));
    assert_eq!(results[2]["state"], "dormant");
    for n in [3, 4, 5, 7, 8, 9, 10, 11] {
        assert!(results[n]["id"].is_null() && results[n]["state"].is_null());
        let problem = &results[n]["problem"];
        assert_eq!(problem["status"], 400);
        assert!(problem.get("instance").is_none());
        assert!(
            problem["type"]
                .as_str()
                .unwrap()
                .starts_with("/api/v1/docs#problem-")
        );
        assert!(problem["title"].is_string() && problem["detail"].is_string());
        assert!(
            !problem.to_string().contains(USER_A),
            "never echoes the request"
        );
    }
    assert_eq!(
        results[3]["problem"]["type"],
        "/api/v1/docs#problem-not-a-trade-link"
    );

    // A batch wakes nothing and takes no snapshot.
    assert_eq!(api.record(dormant.id).await.state, SearchState::Dormant);
    let snapshots: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM snapshots")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(snapshots, 0);

    let again = api.batch(Some(&bearer()), &body).await.json();
    let status: Vec<_> = again["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["result"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        status,
        [
            "existing", "existing", "existing", "invalid", "invalid", "invalid", "existing",
            "invalid", "invalid", "invalid", "invalid", "invalid"
        ]
    );
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(stored, 3, "Asleep, A and B");
}

#[tokio::test]
async fn new_searches_are_pending_and_due_now_and_use_no_interactive_allowance() {
    let api = start_with(vec![Ok(three())], |c| {
        token_config(c);
        c.interactive_per_hour = 1;
    })
    .await;
    let reply = api
        .batch(
            Some(&bearer()),
            &json!({"searches": [item("A"), item("B"), item("C")]}),
        )
        .await;
    for r in reply.json()["results"].as_array().unwrap() {
        assert_eq!(
            (r["result"].as_str(), r["state"].as_str()),
            (Some("created"), Some("pending"))
        );
        let id = SearchId(
            sqlx::query_scalar("SELECT id FROM searches WHERE public_id = ?")
                .bind(hex_bytes(r["id"].as_str().unwrap()))
                .fetch_one(&api.pool)
                .await
                .unwrap(),
        );
        let record = api.record(id).await;
        assert_eq!((record.state, record.next_due), (SearchState::Pending, T0));
    }
    assert!(
        api.trade.priorities.lock().unwrap().is_empty(),
        "no trade request"
    );

    // The single interactive place is still free.
    let single = api.register_query("D").await;
    assert_eq!(single.json()["state"], "active");
    assert_eq!(api.trade.priorities.lock().unwrap().len(), 1);
}

fn hex_bytes(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[tokio::test]
async fn a_batch_has_at_most_200_items_and_must_be_well_formed() {
    let api = start_with(vec![], token_config).await;
    let many =
        |n: usize| json!({"searches": (0..n).map(|i| item(&format!("S{i}"))).collect::<Vec<_>>()});
    let reply = api.batch(Some(&bearer()), &many(201)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(problem_type(&reply), "/api/v1/docs#problem-invalid-body");
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "nothing is registered from a refused batch");

    let reply = api.batch(Some(&bearer()), &many(200)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["results"].as_array().unwrap().len(), 200);

    for body in [
        json!([]),
        json!({}),
        json!({"searches": {}}),
        json!({"searches": [], "x": 1}),
    ] {
        let reply = api.batch(Some(&bearer()), &body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(problem_type(&reply), "/api/v1/docs#problem-invalid-body");
    }
    let reply = api
        .send(
            api.http
                .post(format!("{}/api/v1/searches/batch", api.base))
                .header("authorization", bearer())
                .header("content-type", "application/json")
                .body("{not json"),
        )
        .await;
    assert_eq!(problem_type(&reply), "/api/v1/docs#problem-invalid-body");

    let big = "x".repeat(3 * 1024 * 1024);
    let reply = api
        .send(
            api.http
                .post(format!("{}/api/v1/searches/batch", api.base))
                .header("authorization", bearer())
                .header("content-type", "application/json")
                .body(big),
        )
        .await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.header("content-type"), "application/problem+json");
    assert_eq!(problem_type(&reply), "/api/v1/docs#problem-body-too-large");
}

#[tokio::test]
async fn overlapping_batches_agree_on_ids_and_create_each_search_once() {
    let api = start_with(vec![], token_config).await;
    let names: Vec<String> = (0..60).map(|n| format!("Race {n}")).collect();
    let body = json!({"searches": names.iter().map(|n| item(n)).collect::<Vec<_>>()});
    let auth = bearer();
    let (a, b) = tokio::join!(api.batch(Some(&auth), &body), api.batch(Some(&auth), &body));
    let (a, b) = (a.json(), b.json());
    let (a, b) = (
        a["results"].as_array().unwrap(),
        b["results"].as_array().unwrap(),
    );
    let mut created = 0;
    for (x, y) in a.iter().zip(b) {
        assert_eq!(x["id"], y["id"]);
        let count = [x, y].iter().filter(|r| r["result"] == "created").count();
        assert_eq!(count, 1, "exactly one batch created {}", x["id"]);
        created += count;
    }
    assert_eq!(created, 60);
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(stored, 60);
}

fn item_list() -> ItemList {
    let entry = |base_type: &str, name: Option<&str>| ItemEntry {
        base_type: base_type.into(),
        name: name.map(Into::into),
    };
    ItemList {
        categories: vec![
            ItemCategory {
                id: "gem".into(),
                label: "Gems".into(),
                entries: vec![entry("Arc", None)],
            },
            ItemCategory {
                id: "accessory".into(),
                label: "Accessories".into(),
                entries: vec![
                    entry("Leather Belt", Some("Headhunter")),
                    entry("Leather Belt", None),
                ],
            },
        ],
    }
}

/// Fetch poe2's names into the API's catalog, as the job does.
async fn fetch_items(
    api: &Api,
    answers: Vec<Result<ItemList, TradeError>>,
) -> Result<usize, TradeError> {
    fetch_items_at(api, answers, T0).await
}

async fn fetch_items_at(
    api: &Api,
    answers: Vec<Result<ItemList, TradeError>>,
    at: i64,
) -> Result<usize, TradeError> {
    let sync = ItemSync::new(
        Arc::new(StubTradeItems::answering(answers)),
        api.items.clone(),
        Arc::new(FixedClock::at(at)),
    );
    sync.run(Realm::Poe2).await
}

#[tokio::test]
async fn item_types_are_503_with_retry_after_until_the_first_fetch() {
    let api = start(vec![]).await;
    let reply = api.get("/api/v1/item-types?realm=poe2").await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.header("content-type"), "application/problem+json");
    assert!(reply.header("retry-after").parse::<u64>().unwrap() > 0);
    assert_eq!(
        reply.json()["type"],
        "/api/v1/docs#problem-item-types-not-ready"
    );
    assert_eq!(reply.header("cache-control"), "no-store");
}

#[tokio::test]
async fn item_types_are_served_by_category_with_null_names() {
    let api = start(vec![]).await;
    fetch_items(&api, vec![Ok(item_list())]).await.unwrap();
    let reply = api.get("/api/v1/item-types?realm=poe2").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply
            .header("cache-control")
            .starts_with("public, max-age=3600")
    );
    assert_eq!(
        reply.header("last-modified"),
        "Fri, 15 Jan 2027 08:00:00 GMT"
    );
    let body = reply.json();
    assert_eq!(body["realm"], "poe2");
    assert!(body.get("fetched_at").is_none(), "the date is a header");
    assert_eq!(body["categories"].as_array().unwrap().len(), 2);
    assert_eq!(
        body["categories"][0],
        json!({"id": "gem", "label": "Gems", "entries": [{"base_type": "Arc", "name": null}]})
    );
    let belts = &body["categories"][1]["entries"];
    assert_eq!(
        belts[0],
        json!({"base_type": "Leather Belt", "name": "Headhunter"})
    );
    assert_eq!(belts[1], json!({"base_type": "Leather Belt", "name": null}));

    let gems = api
        .get("/api/v1/item-types?realm=poe2&category=gem")
        .await
        .json();
    assert_eq!(gems["categories"].as_array().unwrap().len(), 1);

    for bad in [
        "/api/v1/item-types",
        "/api/v1/item-types?realm=poe3",
        "/api/v1/item-types?realm=poe2&category=nope",
    ] {
        let reply = api.get(bad).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(
            reply.json()["type"],
            "/api/v1/docs#problem-invalid-parameter"
        );
    }
    assert_eq!(
        api.get("/api/v1/item-types?realm=poe1").await.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "each realm has its own first fetch"
    );
}

#[tokio::test]
async fn item_types_revalidate_and_a_failed_refetch_keeps_the_copy() {
    let api = start(vec![]).await;
    fetch_items(&api, vec![Ok(item_list())]).await.unwrap();
    let url = format!("{}/api/v1/item-types?realm=poe2", api.base);
    let first = api.get("/api/v1/item-types?realm=poe2").await;
    let etag = first.header("etag").to_string();
    let modified = first.header("last-modified").to_string();
    let send =
        |header: &'static str, value: String| api.send(api.http.get(&url).header(header, value));
    let same = send("if-none-match", etag.clone()).await;
    assert_eq!(same.status, StatusCode::NOT_MODIFIED);
    assert_eq!(same.body, "");
    assert_eq!(
        (same.header("etag"), same.header("last-modified")),
        (etag.as_str(), modified.as_str())
    );
    assert!(
        same.header("cache-control")
            .starts_with("public, max-age=3600")
    );
    assert_eq!(
        send("if-modified-since", modified.clone()).await.status,
        StatusCode::NOT_MODIFIED
    );

    let failed = fetch_items(&api, vec![Err(TradeError::Unavailable("down".into()))]).await;
    assert!(failed.is_err());
    assert_eq!(
        send("if-none-match", etag.clone()).await.status,
        StatusCode::NOT_MODIFIED,
        "the old copy is still served"
    );

    // The same names fetched a day later change nothing, the date included.
    fetch_items_at(&api, vec![Ok(item_list())], T0 + DAY)
        .await
        .unwrap();
    let later = api.get("/api/v1/item-types?realm=poe2").await;
    assert_eq!(later.header("etag"), etag);
    assert_eq!(later.header("last-modified"), modified);
    assert_eq!(
        send("if-modified-since", modified.clone()).await.status,
        StatusCode::NOT_MODIFIED
    );

    // Different names, fetched in the same second: a new body, and the date moves.
    let mut changed = item_list();
    changed.categories.remove(0);
    fetch_items_at(&api, vec![Ok(changed)], T0 + 2 * DAY)
        .await
        .unwrap();
    let fresh = send("if-none-match", etag).await;
    assert_eq!(fresh.status, StatusCode::OK);
    assert_ne!(fresh.header("last-modified"), modified);
    assert_eq!(fresh.json()["categories"].as_array().unwrap().len(), 1);
    assert_eq!(
        send("if-modified-since", modified).await.status,
        StatusCode::OK,
        "changed since the date"
    );
}

#[tokio::test]
async fn item_types_say_so_when_the_sync_is_switched_off() {
    let stack = Stack::open(vec![]).await;
    let clock = Arc::new(FixedClock::at(T0));
    let pricing =
        Arc::new(stack.pricing(StubRateSource::with(Realm::Poe2, 300.0, &[]), clock.clone()));
    let mut state = stack.api_state(pricing, clock, &AppConfig::default().api);
    state.items =
        Arc::new(poe_trade_tracker_application::usecase::items::ItemCatalog::switched_off());
    let api = Api {
        base: stack::serve(router(state)).await,
        http: reqwest::Client::new(),
        stack,
    };
    let reply = api.get("/api/v1/item-types?realm=poe2").await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.header("retry-after"), "", "retrying won't help");
    assert_eq!(
        reply.json()["type"],
        "/api/v1/docs#problem-item-types-not-ready"
    );
    assert!(
        reply.json()["detail"]
            .as_str()
            .unwrap()
            .contains("switched off")
    );
}

#[tokio::test]
async fn a_post_body_must_be_json_or_it_is_a_415_that_spends_nothing() {
    let api = start_with(vec![], token_config).await;
    let body = json!({"realm": "poe2", "league": "Standard", "query": {"type": "X"}}).to_string();
    for path in ["searches", "searches/batch", "views"] {
        for content_type in [
            Some("text/plain"),
            Some("application/x-www-form-urlencoded"),
            Some("multipart/form-data; boundary=x"),
            Some("application/jsonx"),
            Some("application/problem+json"),
            None,
        ] {
            let mut request = api
                .http
                .post(format!("{}/api/v1/{path}", api.base))
                .header("authorization", bearer())
                .body(body.clone());
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let reply = api.send(request).await;
            assert_eq!(
                reply.status,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "{path} {content_type:?}"
            );
            assert_eq!(
                problem_type(&reply),
                "/api/v1/docs#problem-unsupported-media-type"
            );
            assert_eq!(reply.header("accept-post"), "application/json");
        }
    }
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM searches")
        .fetch_one(&api.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0, "nothing was registered");

    // Parameters and case are fine.
    for content_type in ["application/json; charset=utf-8", "Application/JSON"] {
        let reply = api
            .send(
                api.http
                    .post(format!("{}/api/v1/searches", api.base))
                    .header("content-type", content_type)
                    .body(body.clone()),
            )
            .await;
        assert!(reply.status.is_success(), "{content_type}: {}", reply.body);
    }
    // A GET to a POST route is still a 405, not a 415.
    let get = api.get("/api/v1/views").await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn the_spec_and_the_docs_page_revalidate_with_their_etag() {
    let api = start(vec![]).await;
    for (path, content_type) in [
        ("/api/v1/openapi.json", "application/json"),
        ("/api/v1/docs", "text/html; charset=utf-8"),
    ] {
        let first = api.get(path).await;
        assert_eq!(first.status, StatusCode::OK, "{path}");
        assert_eq!(first.header("content-type"), content_type);
        let etag = first.header("etag").to_string();
        assert!(!etag.is_empty(), "{path} has an ETag");
        let cache_control = first.header("cache-control").to_string();
        assert!(cache_control.starts_with("public, max-age=300"));

        let revalidate = |tag: &str| {
            api.send(
                api.http
                    .get(format!("{}{path}", api.base))
                    .header("if-none-match", tag.to_string()),
            )
        };
        let same = revalidate(&etag).await;
        assert_eq!(same.status, StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(same.body, "");
        assert_eq!(same.header("etag"), etag);
        assert_eq!(same.header("cache-control"), cache_control);
        assert_eq!(
            revalidate("\"other\"").await.status,
            StatusCode::OK,
            "{path}"
        );
    }
}

#[tokio::test]
async fn every_route_names_its_methods_when_another_is_used() {
    let api = start(vec![]).await;
    let spec: Value = serde_json::from_str(&spec_json()).unwrap();
    for (path, item) in spec["paths"].as_object().unwrap() {
        let url = path
            .replace("{id}", &"0".repeat(32))
            .replace("{realm}", "poe2")
            .replace("{league}", "Standard");
        let reads = item.get("get").is_some();
        let (method, allow) = if reads {
            (Method::DELETE, "GET, HEAD")
        } else {
            (Method::GET, "POST")
        };
        let reply = api
            .send(api.http.request(method, format!("{}{url}", api.base)))
            .await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_eq!(reply.header("allow"), allow, "{path}");
        assert_eq!(
            problem_type(&reply),
            "/api/v1/docs#problem-method-not-allowed",
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_spec_shares_its_common_responses_and_states_the_limits_the_handlers_enforce() {
    let api = start(vec![]).await;
    let spec: Value = serde_json::from_str(&spec_json()).unwrap();
    for name in [
        "NotModified",
        "NotFound",
        "MethodNotAllowed",
        "TooManyRequests",
    ] {
        assert!(spec["components"]["responses"][name].is_object(), "{name}");
    }
    for name in ["ETag", "Cache-Control", "Vary", "Retry-After", "Allow"] {
        assert!(spec["components"]["headers"][name].is_object(), "{name}");
    }
    // A 429 may come from a CDN, so no body is promised.
    assert!(spec["components"]["responses"]["TooManyRequests"]["content"].is_null());
    assert_eq!(
        spec["components"]["responses"]["TooManyRequests"]["headers"]["Retry-After"]["$ref"],
        "#/components/headers/Retry-After"
    );
    assert!(spec["components"]["responses"]["MethodNotAllowed"]["headers"]["Allow"].is_object());

    let mut read_ops = 0;
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            let responses = &op["responses"];
            for (status, shared) in [
                ("304", "NotModified"),
                ("404", "NotFound"),
                ("429", "TooManyRequests"),
            ] {
                if !responses[status].is_null() {
                    assert_eq!(
                        responses[status]["$ref"],
                        format!("#/components/responses/{shared}"),
                        "{method} {path} {status}"
                    );
                }
            }
            if let Some(ok) = responses["200"]["headers"].as_object()
                && ok.contains_key("ETag")
            {
                read_ops += 1;
                assert!(responses["304"].is_object(), "{path} can answer 304");
                for name in ["ETag", "Cache-Control", "Vary"] {
                    assert_eq!(
                        ok[name]["$ref"],
                        format!("#/components/headers/{name}"),
                        "{path}"
                    );
                }
            }
        }
    }
    assert!(read_ops >= 8, "every cached read shares its headers");
    // Every reference resolves.
    let text = spec_json();
    for reference in text.split("\"$ref\": \"#/").skip(1) {
        let pointer = reference.split('"').next().unwrap();
        assert!(spec.pointer(&format!("/{pointer}")).is_some(), "{pointer}");
    }
    let docs = api.get("/api/v1/docs").await;
    assert!(docs.body.contains("Too many requests; wait"), "refs show");

    let parameter = |path: &str, name: &str| -> Value {
        spec["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("{path} {name}"))["schema"]
            .clone()
    };
    for path in [
        "/api/v1/searches/{id}",
        "/api/v1/searches/{id}/history",
        "/api/v1/searches/{id}/listings",
    ] {
        assert_eq!(parameter(path, "id")["pattern"], "^[0-9a-f]{32}$", "{path}");
    }
    let ids = parameter("/api/v1/latest", "ids");
    assert_eq!(ids["maxItems"], 100);
    assert_eq!(ids["items"]["pattern"], "^[0-9a-f]{32}$");
    let spark = parameter("/api/v1/latest", "spark");
    assert_eq!(spark["maximum"], 48);
    let limit = parameter("/api/v1/leagues/{realm}/{league}/searches", "limit");
    assert_eq!(
        (limit["minimum"].clone(), limit["maximum"].clone()),
        (json!(1), json!(100))
    );

    // The handlers hold exactly those limits.
    let id = "0".repeat(32);
    let spark_48 = api.get(&format!("/api/v1/latest?ids={id}&spark=48")).await;
    assert_eq!(spark_48.status, StatusCode::OK);
    let spark_49 = api.get(&format!("/api/v1/latest?ids={id}&spark=49")).await;
    assert_eq!(spark_49.status, StatusCode::BAD_REQUEST);
    let hundred: Vec<String> = (0..100).map(|n| format!("{n:032x}")).collect();
    let ok = api
        .get(&format!("/api/v1/latest?ids={}", hundred.join(",")))
        .await;
    assert_eq!(ok.status, StatusCode::OK);
    let many: Vec<String> = (0..101).map(|n| format!("{n:032x}")).collect();
    let over = api
        .get(&format!("/api/v1/latest?ids={}", many.join(",")))
        .await;
    assert_eq!(over.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn two_authorization_headers_are_a_400_invalid_request() {
    let api = start_with(vec![], token_config).await;
    let reply = api
        .send(
            api.http
                .post(format!("{}/api/v1/views", api.base))
                .header("content-type", "application/json")
                .header("authorization", bearer())
                .header("authorization", bearer())
                .body(json!({"views": []}).to_string()),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_type(&reply),
        "/api/v1/docs#problem-malformed-authorization"
    );
    assert_eq!(
        reply.header("www-authenticate"),
        r#"Bearer error="invalid_request""#
    );
}
