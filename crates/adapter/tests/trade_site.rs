//! The trade client and its queue against a stub site that enforces its
//! rate limits: a test passes only if the stub never had to answer 429.

mod support;

use poe_trade_tracker_adapter::config::AppConfig;
use poe_trade_tracker_adapter::{App, build_app, connect_database};
use std::time::Duration;

use axum::http::StatusCode;
use poe_trade_tracker_adapter::outbound::trade::{
    BreakerConfig, PoeTradeClient, QueuedTradeSearch,
};
use poe_trade_tracker_application::port::items::TradeItems;
use poe_trade_tracker_application::port::league_source::TradeLeagues;
use poe_trade_tracker_application::port::status::{BreakerPhase, TradeStatus};
use poe_trade_tracker_application::port::trade_search::{TradeError, TradePriority, TradeSearch};
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::realm::Realm;
use poe_trade_tracker_domain::search::Search;
use serde_json::json;
use support::{Policies, Policy, StubSite};

const SEARCH_RULES: &[(u64, u64, u64)] = &[(3, 2, 2), (6, 6, 6)];
const FETCH_RULES: &[(u64, u64, u64)] = &[(4, 2, 2)];
/// No hit is allowed: every request to `data/*` is a 429.
const DATA_RULES: &[(u64, u64, u64)] = &[(0, 60, 60)];

fn policy(name: &'static str, rules: &'static [(u64, u64, u64)]) -> Policy {
    Policy { name, rules }
}

/// One search policy and one fetch policy, for both realms.
fn shared() -> Policies {
    let (search, fetch) = (policy("search", SEARCH_RULES), policy("fetch", FETCH_RULES));
    Policies {
        search_poe1: search.clone(),
        search_poe2: search,
        fetch_poe1: fetch.clone(),
        fetch_poe2: fetch,
        data: policy("data", DATA_RULES),
    }
}

/// Each realm has its own policies.
fn separate() -> Policies {
    Policies {
        search_poe1: policy("search-poe1", SEARCH_RULES),
        search_poe2: policy("search-poe2", SEARCH_RULES),
        fetch_poe1: policy("fetch-poe1", FETCH_RULES),
        fetch_poe2: policy("fetch-poe2", FETCH_RULES),
        data: policy("data", DATA_RULES),
    }
}

/// The search id of `{"type": "Divine Orb"}`, the way the site writes it.
const POE2_LINK: &str = "https://www.pathofexile.com/trade2/search/poe2/Standard/H4sIAAAAAAAAA6tWKi5JLCktVrKqVsovKMnMz1OyUsrPy8nMS1Wq1VEqqSxIBQq4ZJYBBRT8i5KUagEn-4_fMgAAAA";

fn poe1_link(n: usize) -> String {
    format!(
        "https://www.pathofexile.com/trade/search/Conquerors%20of%20Wraeclast?q=%7B%22query%22%3A%7B%22term%22%3A%22item{n}%22%7D%7D"
    )
}

async fn app_for(site: &StubSite) -> (App, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let mut config = AppConfig::default();
    config.trade.url.clone_from(&site.url);
    config.trade.min_interval = std::time::Duration::ZERO;
    (build_app(pool, &config).unwrap(), dir)
}

/// Eight different searches, half per realm, all asked for at once.
async fn ask_for_eight(app: &App) {
    let mut tasks = Vec::new();
    for n in 0..8 {
        let search = if n % 2 == 0 {
            Search::from_link(&poe1_link(n)).unwrap()
        } else {
            let league = League::new("Standard").unwrap();
            Search::new(Realm::Poe2, league, json!({"term": format!("item{n}")})).unwrap()
        };
        let trade = app.trade.clone();
        tasks.push(tokio::spawn(async move {
            trade.listings(&search, TradePriority::Background).await
        }));
    }
    for task in tasks {
        let found = task.await.unwrap().unwrap();
        assert_eq!(found.total, 345);
        assert_eq!(found.listings.len(), 10, "one page of the cheapest");
    }
}

#[tokio::test]
async fn realms_sharing_policies_stay_inside_their_windows() {
    let site = StubSite::start(shared()).await;
    let (app, _dir) = app_for(&site).await;
    ask_for_eight(&app).await;
    assert_eq!(site.over_limit(), 0, "the stub never had to answer 429");
    assert_eq!(site.served().len(), 16, "a search and a fetch each");
}

#[tokio::test]
async fn realms_with_their_own_policies_stay_inside_their_windows() {
    let site = StubSite::start(separate()).await;
    let (app, _dir) = app_for(&site).await;
    ask_for_eight(&app).await;
    assert_eq!(site.over_limit(), 0, "the stub never had to answer 429");
}

#[tokio::test]
async fn hits_from_another_client_are_respected() {
    // One of three hits in the shortest window is somebody else's. A realm's
    // first search goes out before its policy is known, and takes the margin.
    let site = StubSite::start_with(shared(), 1).await;
    let (app, _dir) = app_for(&site).await;
    ask_for_eight(&app).await;
    assert_eq!(site.over_limit(), 0, "the stub never had to answer 429");
}

#[tokio::test]
async fn each_realm_uses_its_own_endpoints_and_sends_the_canonical_query() {
    let site = StubSite::start(shared()).await;
    let (app, _dir) = app_for(&site).await;
    let poe1 = Search::from_link(&poe1_link(0)).unwrap();
    let poe2 = Search::from_link(POE2_LINK).unwrap();
    for search in [&poe1, &poe2] {
        app.trade
            .listings(search, TradePriority::Interactive)
            .await
            .unwrap();
    }
    let paths: Vec<_> = site.served().into_iter().map(|(_, p)| p).collect();
    let first_ten = "L0,L1,L2,L3,L4,L5,L6,L7,L8,L9";
    assert_eq!(
        paths,
        [
            "/api/trade/search/Conquerors%20of%20Wraeclast".to_string(),
            format!("/api/trade/fetch/{first_ten}"),
            "/api/trade2/search/poe2/Standard".to_string(),
            format!("/api/trade2/fetch/{first_ten}"),
        ]
    );
    for (sent, search) in site.searches().iter().zip([&poe1, &poe2]) {
        assert_eq!(sent["sort"], json!({"price": "asc"}));
        assert_eq!(sent["query"], search.query());
        assert_eq!(sent["query"]["status"]["option"], "securable");
    }
}

#[tokio::test]
async fn listings_carry_what_storage_keeps() {
    let site = StubSite::start(shared()).await;
    let (app, _dir) = app_for(&site).await;
    let search = Search::from_link(POE2_LINK).unwrap();
    let found = app
        .trade
        .listings(&search, TradePriority::Background)
        .await
        .unwrap();
    let first = &found.listings[0];
    assert_eq!(first.listing_id, "L0");
    assert_eq!((first.amount, first.currency.as_str()), (1.0, "chaos"));
    assert_eq!(first.indexed_at, Some(1_797_933_600));
    assert_eq!(first.seller.as_deref(), Some("Seller0"));
    assert_eq!(
        found.listings[9].amount, 10.0,
        "cheapest first, as returned"
    );
}

#[tokio::test]
async fn shutting_the_app_down_stops_the_queue() {
    let site = StubSite::start(shared()).await;
    let (app, _dir) = app_for(&site).await;
    let search = Search::from_link(POE2_LINK).unwrap();
    app.trade.shutdown();
    let refused = app.trade.listings(&search, TradePriority::Background).await;
    assert!(
        matches!(refused, Err(TradeError::Unavailable(_))),
        "{refused:?}"
    );
    assert_eq!(site.served(), []);
}

#[tokio::test]
async fn a_429_on_item_types_is_kept_to_its_own_key_and_does_not_hold_searches() {
    let site = StubSite::start(separate()).await;
    let (app, _dir) = app_for(&site).await;
    let started = std::time::Instant::now();

    let limited = app.trade.items(Realm::Poe2).await;
    assert!(
        matches!(limited, Err(TradeError::RateLimited { .. })),
        "{limited:?}"
    );
    assert_eq!(site.over_limit(), 1);
    // The 429 was recorded against the items key: asking again is refused without a send.
    let again = app.trade.items(Realm::Poe2).await;
    assert!(
        matches!(again, Err(TradeError::RateLimited { .. })),
        "{again:?}"
    );
    assert_eq!(site.over_limit(), 1, "the second request was not sent");

    // Searches, on their own policy, go out at once.
    let league = League::new("Standard").unwrap();
    let search = Search::new(Realm::Poe2, league, json!({"term": "item"})).unwrap();
    let found = app
        .trade
        .listings(&search, TradePriority::Interactive)
        .await
        .unwrap();
    assert_eq!(found.total, 345);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(site.over_limit(), 1);
}

/// A queue in front of `site` whose breaker opens after three failures in a row.
fn queue_with_breaker(site: &StubSite) -> QueuedTradeSearch {
    let ms = Duration::from_millis;
    let client = PoeTradeClient::new(&site.url, None, Duration::ZERO, 10)
        .unwrap()
        .with_retry_backoffs([ms(5), ms(5)])
        .with_breaker(BreakerConfig {
            failures: 3,
            cooldown: ms(1000),
            max_cooldown: ms(2000),
        });
    QueuedTradeSearch::new(client, 10)
}

fn is_open(result: &Result<impl std::fmt::Debug, TradeError>) -> bool {
    matches!(result, Err(TradeError::CircuitOpen { .. }))
}

#[tokio::test]
async fn a_failing_site_opens_the_breaker_and_nothing_is_sent_until_a_probe_recovers() {
    let site = StubSite::start(shared()).await;
    let trade = queue_with_breaker(&site);
    let search = Search::from_link(POE2_LINK).unwrap();
    site.fail_with(Some(StatusCode::SERVICE_UNAVAILABLE));

    // One search is tried three times, and the third failure opens the breaker.
    let failed = trade.listings(&search, TradePriority::Background).await;
    assert!(
        matches!(failed, Err(TradeError::Unavailable(_))),
        "{failed:?}"
    );
    assert_eq!(site.arrived(), 3);
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);

    // Every caller is refused at once, in either lane and for the other requests too.
    for priority in [TradePriority::Background, TradePriority::Interactive] {
        assert!(is_open(&trade.listings(&search, priority).await));
    }
    assert!(is_open(&trade.items(Realm::Poe2).await));
    assert!(is_open(&trade.leagues(Realm::Poe1).await));
    assert_eq!(
        site.arrived(),
        3,
        "nothing reached the site while it was open"
    );

    // After the cool-down one probe goes out. It fails, so the breaker opens again.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::HalfOpen);
    let probe = trade.listings(&search, TradePriority::Background).await;
    assert!(
        matches!(probe, Err(TradeError::Unavailable(_))),
        "the probe was sent, so the caller hears how the site failed it: {probe:?}"
    );
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);
    assert_eq!(site.arrived(), 4, "exactly one probe");
    assert!(is_open(
        &trade.listings(&search, TradePriority::Background).await
    ));
    assert_eq!(site.arrived(), 4);

    // The site is back: the next probe closes the breaker and searches flow again.
    site.fail_with(None);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let found = trade
        .listings(&search, TradePriority::Background)
        .await
        .unwrap();
    assert_eq!(found.total, 345);
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Closed);
    trade
        .listings(&search, TradePriority::Background)
        .await
        .unwrap();
    trade.shutdown();
}

#[tokio::test]
async fn a_search_that_goes_through_does_not_hide_fetches_that_keep_failing() {
    let site = StubSite::start(shared()).await;
    let client = PoeTradeClient::new(&site.url, None, Duration::ZERO, 10)
        .unwrap()
        .with_retry_backoffs([Duration::from_millis(5); 2])
        .with_breaker(BreakerConfig {
            failures: 4,
            cooldown: Duration::from_secs(60),
            max_cooldown: Duration::from_secs(60),
        });
    let trade = QueuedTradeSearch::new(client, 10);
    let search = Search::from_link(POE2_LINK).unwrap();
    site.fail_fetch_with(Some(StatusCode::BAD_GATEWAY));

    // Each call: the search answers, the fetch fails three times (one try and two retries).
    for _ in 0..2 {
        let failed = trade.listings(&search, TradePriority::Background).await;
        assert!(
            matches!(failed, Err(TradeError::Unavailable(_))),
            "{failed:?}"
        );
    }
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);
    trade.shutdown();
}

/// A queue whose breaker opens after `failures` in a row and whose cool-down starts at 1 s.
fn queue_opening_after(site: &StubSite, failures: u32) -> QueuedTradeSearch {
    let ms = Duration::from_millis;
    let client = PoeTradeClient::new(&site.url, None, Duration::ZERO, 10)
        .unwrap()
        .with_retry_backoffs([ms(5), ms(5)])
        .with_breaker(BreakerConfig {
            failures,
            cooldown: ms(1000),
            max_cooldown: Duration::from_secs(5),
        });
    QueuedTradeSearch::new(client, 10)
}

/// Fail searches until the breaker is open, then wait out its first cool-down.
async fn open_then_half_open(site: &StubSite, trade: &QueuedTradeSearch, search: &Search) {
    site.fail_with(Some(StatusCode::SERVICE_UNAVAILABLE));
    let _ = trade.listings(search, TradePriority::Background).await;
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);
    site.fail_with(None);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::HalfOpen);
}

#[tokio::test]
async fn item_type_429s_stay_out_of_the_breaker_and_free_a_half_open_probe() {
    let site = StubSite::start(separate()).await;
    // One failure would open it, so any 429 that counted would show.
    let trade = queue_opening_after(&site, 1);
    let search = Search::from_link(POE2_LINK).unwrap();
    for _ in 0..3 {
        let limited = trade.items(Realm::Poe2).await;
        assert!(
            matches!(limited, Err(TradeError::RateLimited { .. })),
            "{limited:?}"
        );
    }
    assert_eq!(
        site.over_limit(),
        1,
        "the first was sent, the rest refused here"
    );
    let state = trade.trade_status().breaker;
    assert_eq!(
        (state.phase, state.consecutive_failures),
        (BreakerPhase::Closed, 0)
    );
    trade
        .listings(&search, TradePriority::Background)
        .await
        .unwrap();

    // As the half-open probe, the 429 must not leave the breaker waiting for it.
    let trade = queue_opening_after(&site, 3);
    open_then_half_open(&site, &trade, &search).await;
    let limited = trade.items(Realm::Poe1).await;
    assert!(
        matches!(limited, Err(TradeError::RateLimited { .. })),
        "{limited:?}"
    );
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::HalfOpen);
    trade
        .listings(&search, TradePriority::Background)
        .await
        .unwrap();
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Closed);
}

#[tokio::test]
async fn a_failed_fetch_after_a_search_that_went_through_reopens_with_a_longer_cooldown() {
    let site = StubSite::start(shared()).await;
    let trade = queue_opening_after(&site, 3);
    let search = Search::from_link(POE2_LINK).unwrap();
    open_then_half_open(&site, &trade, &search).await;

    site.fail_fetch_with(Some(StatusCode::BAD_GATEWAY));
    let failed = trade.listings(&search, TradePriority::Background).await;
    assert!(
        matches!(failed, Err(TradeError::Unavailable(_))),
        "{failed:?}"
    );
    let state = trade.trade_status().breaker;
    assert_eq!(state.phase, BreakerPhase::Open);
    let left = state.retry_in.unwrap();
    assert!(
        left > Duration::from_millis(1000),
        "doubled from 1 s: {left:?}"
    );
    trade.shutdown();
}

#[tokio::test]
async fn a_body_that_is_cut_short_counts_as_a_failure_and_cannot_close_the_breaker() {
    let site = StubSite::start(shared()).await;
    let trade = queue_opening_after(&site, 3);
    let search = Search::from_link(POE2_LINK).unwrap();
    site.truncate_fetches(true);
    for expected in 1..=2 {
        let failed = trade.listings(&search, TradePriority::Background).await;
        assert!(
            matches!(failed, Err(TradeError::Unavailable(_))),
            "{failed:?}"
        );
        assert_eq!(trade.trade_status().breaker.consecutive_failures, expected);
    }
    let _ = trade.listings(&search, TradePriority::Background).await;
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);

    // The probe's headers are fine but its body is cut: still failing, so it reopens.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let _ = trade.listings(&search, TradePriority::Background).await;
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);
    trade.shutdown();
}

#[tokio::test]
async fn a_2xx_that_is_not_the_sites_answer_counts_as_a_failure() {
    let site = StubSite::start(shared()).await;
    let trade = queue_opening_after(&site, 3);
    let search = Search::from_link(POE2_LINK).unwrap();
    // An empty 200, as a proxy's error page would be, is not JSON.
    site.fail_with(Some(StatusCode::OK));
    for _ in 0..3 {
        let junk = trade.listings(&search, TradePriority::Background).await;
        assert!(
            matches!(junk, Err(TradeError::InvalidResponse(_))),
            "{junk:?}"
        );
    }
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Open);
    trade.shutdown();
}

#[tokio::test]
async fn a_search_the_site_rejects_does_not_count_against_the_breaker() {
    let site = StubSite::start(shared()).await;
    let trade = queue_with_breaker(&site);
    site.fail_with(Some(StatusCode::BAD_REQUEST));
    let search = Search::from_link(POE2_LINK).unwrap();
    for _ in 0..5 {
        let expired = trade.listings(&search, TradePriority::Background).await;
        assert!(
            matches!(expired, Err(TradeError::SearchExpired)),
            "{expired:?}"
        );
    }
    assert_eq!(trade.trade_status().breaker.phase, BreakerPhase::Closed);
    assert_eq!(trade.trade_status().breaker.consecutive_failures, 0);
    trade.shutdown();
}

/// The scheduler over the real queue and limiter, against a site that answers 429 past its
/// windows: the pace is the queue's, the scheduler never floods it, and a person's first
/// snapshot still goes ahead of a long backlog.
#[tokio::test]
async fn the_scheduler_over_the_queue_stays_inside_the_windows_and_lets_interactive_through() {
    use poe_trade_tracker_adapter::background::run_scheduler;
    use poe_trade_tracker_application::port::clock::{Clock, SystemClock};
    use poe_trade_tracker_application::usecase::scheduler::{SCHEDULER_INFLIGHT, Scheduler};

    let site = StubSite::start(shared()).await;
    let (app, _dir) = app_for(&site).await;
    let now = SystemClock.now();
    let backlog: Vec<Search> = (0..60)
        .map(|n| Search::from_link(&poe1_link(n)).unwrap())
        .collect();
    app.searches
        .register_many(&backlog, 10_800, now - 100)
        .await
        .unwrap();
    let scheduler = std::sync::Arc::new(Scheduler::new(
        app.searches.clone(),
        app.pricing.clone(),
        std::sync::Arc::new(SystemClock),
    ));
    let (stop, rx) = tokio::sync::watch::channel(());
    let task = tokio::spawn(run_scheduler(scheduler, rx));

    // Watch the queue while 60 searches are overdue.
    let mut most_queued = 0;
    let started = std::time::Instant::now();
    let mut interactive_took = None;
    while started.elapsed() < Duration::from_secs(8) {
        most_queued = most_queued.max(app.trade.trade_status().queued_background);
        if interactive_took.is_none() && started.elapsed() > Duration::from_secs(2) {
            let first = Search::from_link(POE2_LINK).unwrap();
            let asked = std::time::Instant::now();
            app.trade
                .listings(&first, TradePriority::Interactive)
                .await
                .unwrap();
            interactive_took = Some(asked.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drop(stop);
    task.await.unwrap();

    assert_eq!(site.over_limit(), 0, "the stub never had to answer 429");
    assert!(
        most_queued <= SCHEDULER_INFLIGHT,
        "{most_queued} queued in the background lane"
    );
    let searches = site
        .served()
        .iter()
        .filter(|(_, path)| path.contains("/search/"))
        .count();
    assert!(searches >= 4, "the schedule made progress: {searches}");
    assert!(
        searches < 40,
        "the limiter, not the scheduler, set the pace: {searches}"
    );
    let took = interactive_took.unwrap();
    assert!(
        took < Duration::from_secs(4),
        "the interactive request waited {took:?} behind the backlog"
    );
    app.shutdown().await;
}
