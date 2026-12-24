use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use poe_trade_tracker_domain::items::ItemList;

/// Answers each request from a script, taking `latency` of (paused) time, and
/// notes what it was asked and when.
struct Script {
    latency: Duration,
    replies: Mutex<VecDeque<Reply>>,
    asked: Mutex<Vec<(String, Instant)>>,
    calls: AtomicUsize,
}

impl Script {
    fn new(latency: Duration, replies: Vec<Reply>) -> Self {
        Self {
            latency,
            replies: Mutex::new(replies.into()),
            asked: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Upstream for Arc<Script> {
    fn requests_sent(&self) -> u64 {
        self.calls.load(Ordering::SeqCst) as u64
    }

    async fn run(&self, request: &Search) -> Reply {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.asked
            .lock()
            .unwrap()
            .push((name(request), Instant::now()));
        tokio::time::sleep(self.latency).await;
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(listings(1)))
    }

    async fn leagues(&self, realm: Realm) -> Result<Vec<String>, TradeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.asked
            .lock()
            .unwrap()
            .push((format!("leagues {}", realm.as_str()), Instant::now()));
        tokio::time::sleep(self.latency).await;
        Ok(vec!["Fate".into()])
    }

    async fn items(&self, _: Realm) -> Result<Arc<ItemList>, TradeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.asked
            .lock()
            .unwrap()
            .push(("items".into(), Instant::now()));
        tokio::time::sleep(self.latency).await;
        Err(TradeError::RateLimited {
            retry_after_secs: 30,
        })
    }

    fn limit_state(&self) -> Option<LimitState> {
        Some(LimitState {
            rule: "search/ip".into(),
            state: "4/5 per 10s".into(),
        })
    }
}

fn link(id: &str) -> Search {
    let league = poe_trade_tracker_domain::league::League::new("Standard").unwrap();
    Search::new(
        poe_trade_tracker_domain::realm::Realm::Poe2,
        league,
        serde_json::json!({ "type": id }),
    )
    .unwrap()
}

fn name(request: &Search) -> String {
    request.query()["type"].as_str().unwrap().to_string()
}

fn listings(total: u32) -> SearchListings {
    SearchListings {
        total,
        listings: Vec::new(),
    }
}

fn queue(script: &Arc<Script>, capacity: usize) -> Arc<QueuedTradeSearch<Arc<Script>>> {
    Arc::new(QueuedTradeSearch::with_upstream(script.clone(), capacity))
}

/// Ask for `id` in the background and let the request reach the queue.
async fn ask(
    queue: &Arc<QueuedTradeSearch<Arc<Script>>>,
    id: &str,
) -> tokio::task::JoinHandle<Result<SearchListings, TradeError>> {
    ask_as(queue, id, TradePriority::Interactive).await
}

async fn ask_as(
    queue: &Arc<QueuedTradeSearch<Arc<Script>>>,
    id: &str,
    priority: TradePriority,
) -> tokio::task::JoinHandle<Result<SearchListings, TradeError>> {
    let (queue, link) = (queue.clone(), link(id));
    let task = tokio::spawn(async move { queue.listings(&link, priority).await });
    tokio::task::yield_now().await;
    task
}

/// The log lines written while a test runs.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    fn line(&self, needle: &str) -> Option<String> {
        self.text()
            .lines()
            .find(|l| l.contains(needle))
            .map(str::to_string)
    }
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[tokio::test(start_paused = true)]
async fn requests_are_sent_one_at_a_time_in_the_order_they_came() {
    let script = Arc::new(Script::new(secs(1), vec![]));
    let queue = queue(&script, 10);
    let start = Instant::now();
    let tasks = [
        ask(&queue, "a").await,
        ask(&queue, "b").await,
        ask(&queue, "c").await,
    ];
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let asked = script.asked.lock().unwrap().clone();
    let names: Vec<_> = asked.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);
    let at: Vec<_> = asked.iter().map(|(_, t)| t.duration_since(start)).collect();
    assert_eq!(at, [secs(0), secs(1), secs(2)], "one in flight");
}

#[tokio::test(start_paused = true)]
async fn identical_requests_wait_once_and_share_the_answer() {
    let script = Arc::new(Script::new(secs(1), vec![Ok(listings(7))]));
    let queue = queue(&script, 10);
    let first = ask(&queue, "a").await;
    let other = ask(&queue, "b").await;
    let second = ask(&queue, "a").await;
    tokio::time::sleep(secs(1) / 2).await;
    // The same search, asked for while it runs.
    let third = ask(&queue, "a").await;
    for task in [first, second, third] {
        assert_eq!(task.await.unwrap().unwrap().total, 7);
    }
    other.await.unwrap().unwrap();
    assert_eq!(script.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_request_nobody_waits_for_is_not_sent() {
    let script = Arc::new(Script::new(secs(1), vec![]));
    let queue = queue(&script, 10);
    let first = ask(&queue, "a").await;
    let gone = ask(&queue, "b").await;
    let kept = ask(&queue, "c").await;
    gone.abort();
    first.await.unwrap().unwrap();
    kept.await.unwrap().unwrap();
    let asked = script.asked.lock().unwrap().clone();
    assert_eq!(
        asked.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["a", "c"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_refuses_new_requests_and_says_why() {
    let (logs, _guard) = Logs::capture();
    let script = Arc::new(Script::new(secs(10), vec![]));
    let queue = queue(&script, 2);
    let first = ask(&queue, "a").await;
    let second = ask(&queue, "b").await;
    tokio::time::sleep(secs(3)).await;
    let refused = queue.listings(&link("c"), TradePriority::Interactive).await;
    assert_eq!(refused.unwrap_err(), TradeError::QueueFull);
    // The same search as a pending one still joins it.
    let joined = ask(&queue, "b").await;
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    joined.await.unwrap().unwrap();
    let warning = logs.line("WARN").expect("a warning");
    for field in [
        "reason=\"full\"",
        "lane=\"interactive\"",
        "queue_depth=2",
        "oldest_age_ms=3000",
        "rule=\"search/ip\"",
        "rule_state=\"4/5 per 10s\"",
        "paused_for_secs=0",
    ] {
        assert!(warning.contains(field), "{field} in {warning}");
    }
}

#[tokio::test(start_paused = true)]
async fn failures_are_passed_on_not_repeated() {
    for error in [
        TradeError::SearchExpired,
        TradeError::InvalidResponse("404".into()),
        TradeError::Unavailable("502".into()),
    ] {
        let script = Arc::new(Script::new(Duration::ZERO, vec![Err(error.clone())]));
        let got = queue(&script, 10)
            .listings(&link("a"), TradePriority::Interactive)
            .await;
        assert_eq!(got.unwrap_err(), error);
        assert_eq!(script.calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_rate_limit_holds_the_queue_until_it_lifts() {
    let (logs, _guard) = Logs::capture();
    let limited = Err(TradeError::RateLimited {
        retry_after_secs: 30,
    });
    let script = Arc::new(Script::new(Duration::ZERO, vec![limited]));
    let queue = queue(&script, 10);
    let start = Instant::now();
    let first = ask(&queue, "a").await;
    let second = ask(&queue, "b").await;
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    let asked = script.asked.lock().unwrap().clone();
    let names: Vec<_> = asked.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "a", "b"], "a is tried again before b");
    let waited = asked[1].1.duration_since(start);
    assert!(
        waited >= secs(30) && waited <= secs(30) + secs(8),
        "{waited:?}"
    );
    let paused = logs
        .line("paused by a rate limit")
        .expect("a pause is logged");
    for field in [
        "INFO",
        "paused_for_secs=3",
        "rule=\"search/ip\"",
        "rule_state=\"4/5 per 10s\"",
    ] {
        assert!(paused.contains(field), "{field} in {paused}");
    }
    assert!(
        logs.line("trade queue resumed")
            .is_some_and(|l| l.contains("INFO"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_pending_during_a_pause_says_so_when_refused() {
    let (logs, _guard) = Logs::capture();
    let limited = || {
        Err(TradeError::RateLimited {
            retry_after_secs: 110,
        })
    };
    let script = Arc::new(Script::new(Duration::ZERO, vec![limited()]));
    let queue = queue(&script, 1);
    let held = ask(&queue, "a").await;
    tokio::time::sleep(secs(10)).await;
    assert_eq!(
        queue
            .listings(&link("b"), TradePriority::Interactive)
            .await
            .unwrap_err(),
        TradeError::QueueFull
    );
    let warning = logs.line("WARN").unwrap();
    // 110s and up to a quarter more.
    let left: u64 = warning
        .split("paused_for_secs=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap();
    assert!((100..=140).contains(&left), "{warning}");
    held.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_long_penalty_is_reported_instead_of_waited_for() {
    let day = TradeError::RateLimited {
        retry_after_secs: 86_400,
    };
    let script = Arc::new(Script::new(Duration::ZERO, vec![Err(day.clone())]));
    let start = Instant::now();
    let error = queue(&script, 10)
        .listings(&link("a"), TradePriority::Interactive)
        .await
        .unwrap_err();
    assert_eq!(error, day);
    assert_eq!(script.calls.load(Ordering::SeqCst), 1);
    assert!(start.elapsed() < secs(1));
}

#[tokio::test(start_paused = true)]
async fn a_limit_that_does_not_lift_gives_up() {
    let limited = || {
        Err(TradeError::RateLimited {
            retry_after_secs: 5,
        })
    };
    let script = Arc::new(Script::new(
        Duration::ZERO,
        vec![limited(), limited(), limited(), limited()],
    ));
    let error = queue(&script, 10)
        .listings(&link("a"), TradePriority::Interactive)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        TradeError::RateLimited {
            retry_after_secs: 5
        }
    );
    assert_eq!(script.calls.load(Ordering::SeqCst), 4);
}

#[tokio::test(start_paused = true)]
async fn statistics_are_logged_now_and_then() {
    let (logs, _guard) = Logs::capture();
    let script = Arc::new(Script::new(secs(2), vec![]));
    let queue = queue(&script, 10);
    let tasks = [ask(&queue, "a").await, ask(&queue, "b").await];
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert!(logs.line("statistics").is_none(), "not yet");
    tokio::time::sleep(STATS_EVERY).await;
    queue
        .listings(&link("c"), TradePriority::Interactive)
        .await
        .unwrap();
    let stats = logs.line("statistics").expect("statistics");
    for field in [
        "DEBUG",
        "requests=3",
        "wait_max_ms=",
        "wait_p50_ms=",
        "queue_depth=",
    ] {
        assert!(stats.contains(field), "{field} in {stats}");
    }
    let done = logs.line("trade request done").expect("each request");
    assert!(done.contains("waited_ms="), "{done}");
}

#[tokio::test(start_paused = true)]
async fn a_panic_fails_what_waited_and_the_queue_carries_on() {
    struct Panics(AtomicUsize);
    #[async_trait]
    impl Upstream for Panics {
        async fn run(&self, _: &Search) -> Reply {
            assert!(self.0.fetch_add(1, Ordering::SeqCst) > 0, "boom");
            Ok(listings(1))
        }
        fn limit_state(&self) -> Option<LimitState> {
            None
        }
    }
    let queue = QueuedTradeSearch::with_upstream(Panics(AtomicUsize::new(0)), 10);
    assert!(
        queue
            .listings(&link("a"), TradePriority::Interactive)
            .await
            .is_err()
    );
    assert_eq!(
        queue
            .listings(&link("b"), TradePriority::Interactive)
            .await
            .unwrap()
            .total,
        1
    );
}

#[tokio::test(start_paused = true)]
async fn people_go_ahead_of_the_refresh_and_each_lane_keeps_its_order() {
    let script = Arc::new(Script::new(secs(1), vec![]));
    let queue = queue(&script, 10);
    let running = ask_as(&queue, "running", TradePriority::Background).await;
    let tasks = [
        ask_as(&queue, "refresh1", TradePriority::Background).await,
        ask_as(&queue, "refresh2", TradePriority::Background).await,
        ask_as(&queue, "entry", TradePriority::Interactive).await,
        ask_as(&queue, "page", TradePriority::Interactive).await,
    ];
    running.await.unwrap().unwrap();
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let asked = script.asked.lock().unwrap().clone();
    let names: Vec<_> = asked.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["running", "entry", "page", "refresh1", "refresh2"]);
}

#[tokio::test(start_paused = true)]
async fn a_refresh_someone_now_wants_moves_up() {
    let script = Arc::new(Script::new(secs(1), vec![]));
    let queue = queue(&script, 10);
    let running = ask_as(&queue, "running", TradePriority::Background).await;
    let first = ask_as(&queue, "first", TradePriority::Background).await;
    let wanted = ask_as(&queue, "wanted", TradePriority::Background).await;
    let page = ask_as(&queue, "wanted", TradePriority::Interactive).await;
    for task in [running, first, wanted, page] {
        task.await.unwrap().unwrap();
    }
    let asked = script.asked.lock().unwrap().clone();
    let names: Vec<_> = asked.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["running", "wanted", "first"]);
}

#[tokio::test(start_paused = true)]
async fn the_refresh_cannot_fill_the_queue_people_need() {
    let script = Arc::new(Script::new(secs(100), vec![]));
    let queue = queue(&script, 4);
    // Three of four places go to the refresh.
    let held: Vec<_> = vec![
        ask_as(&queue, "r1", TradePriority::Background).await,
        ask_as(&queue, "r2", TradePriority::Background).await,
        ask_as(&queue, "r3", TradePriority::Background).await,
    ];
    let refused = queue.listings(&link("r4"), TradePriority::Background).await;
    assert_eq!(refused.unwrap_err(), TradeError::QueueFull);
    let page = ask_as(&queue, "page", TradePriority::Interactive).await;
    for task in held.into_iter().chain([page]) {
        task.await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_has_no_time_limit() {
    let script = Arc::new(Script::new(secs(100), vec![]));
    let queue = queue(&script, 10);
    let first = ask(&queue, "a").await;
    let entry = ask_as(&queue, "entry", TradePriority::Interactive).await;
    let refresh = ask_as(&queue, "refresh", TradePriority::Background).await;
    for task in [first, entry, refresh] {
        task.await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn shutting_down_fails_what_waits_and_refuses_what_comes() {
    let script = Arc::new(Script::new(secs(100), vec![]));
    let queue = queue(&script, 10);
    let running = ask(&queue, "running").await;
    let waiting = ask(&queue, "waiting").await;
    queue.shutdown();
    for task in [running, waiting] {
        assert!(matches!(
            task.await.unwrap(),
            Err(TradeError::Unavailable(_))
        ));
    }
    let later = queue
        .listings(&link("later"), TradePriority::Interactive)
        .await;
    assert!(matches!(later, Err(TradeError::Unavailable(_))));
    assert_eq!(script.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_queue_stops_its_worker() {
    let script = Arc::new(Script::new(Duration::ZERO, vec![]));
    let queue = queue(&script, 10);
    let waiting = ask(&queue, "a").await;
    waiting.await.unwrap().unwrap();
    let held = Arc::strong_count(&queue.shared);
    assert!(held >= 2, "the worker holds the queue's state");
    let shared = queue.shared.clone();
    drop(queue);
    tokio::time::sleep(secs(1)).await;
    assert_eq!(Arc::strong_count(&shared), 1, "the worker has ended");
}

#[tokio::test(start_paused = true)]
async fn someone_who_joins_as_the_last_waiter_leaves_still_gets_an_answer() {
    let script = Arc::new(Script::new(secs(10), vec![]));
    let queue = queue(&script, 10);
    let gone = ask(&queue, "a").await;
    tokio::time::sleep(secs(1)).await;
    gone.abort();
    tokio::task::yield_now().await;
    // The worker is still running "a" with nobody waiting; a new caller joins.
    let joined = ask(&queue, "a").await;
    assert_eq!(joined.await.unwrap().unwrap().total, 1);
}

#[tokio::test(start_paused = true)]
async fn a_panic_tells_waiters_the_worker_restarted() {
    struct Panics;
    #[async_trait]
    impl Upstream for Panics {
        async fn run(&self, _: &Search) -> Reply {
            panic!("boom");
        }
        fn limit_state(&self) -> Option<LimitState> {
            None
        }
    }
    let queue = QueuedTradeSearch::with_upstream(Panics, 10);
    let error = queue
        .listings(&link("a"), TradePriority::Interactive)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        TradeError::Unavailable("trade worker restarted".into())
    );
}

#[tokio::test(start_paused = true)]
async fn waiters_on_one_search_are_bounded() {
    let script = Arc::new(Script::new(secs(10), vec![]));
    let queue = queue(&script, 10);
    let mut waiting = Vec::new();
    for _ in 0..MAX_WAITERS {
        waiting.push(ask(&queue, "a").await);
    }
    let refused = queue.listings(&link("a"), TradePriority::Interactive).await;
    assert_eq!(refused.unwrap_err(), TradeError::QueueFull);
    for task in waiting {
        task.await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn the_league_list_goes_through_the_queue_behind_interactive_requests() {
    let script = Arc::new(Script::new(Duration::from_secs(1), vec![]));
    let queue = queue(&script, 10);
    // Occupy the worker, then queue a league list and an interactive search.
    let first = ask(&queue, "first").await;
    let leagues = tokio::spawn({
        let queue = queue.clone();
        async move { queue.leagues(Realm::Poe1).await }
    });
    tokio::task::yield_now().await;
    let urgent = ask(&queue, "urgent").await;
    first.await.unwrap().unwrap();
    urgent.await.unwrap().unwrap();
    assert_eq!(leagues.await.unwrap().unwrap(), ["Fate"]);
    let order: Vec<String> = script
        .asked
        .lock()
        .unwrap()
        .iter()
        .map(|(n, _)| n.clone())
        .collect();
    assert_eq!(order, ["first", "urgent", "leagues poe1"]);
}

#[tokio::test(start_paused = true)]
async fn the_status_counts_each_lane_and_reports_a_pause() {
    let limited = Err(TradeError::RateLimited {
        retry_after_secs: 30,
    });
    let script = Arc::new(Script::new(Duration::ZERO, vec![limited]));
    let queue = queue(&script, 10);
    assert_eq!(queue.trade_status(), TradeState::default());
    let first = ask(&queue, "a").await;
    let second = ask_as(&queue, "b", TradePriority::Background).await;
    let during = queue.trade_status();
    assert_eq!(
        (during.queued_interactive, during.queued_background),
        (1, 1)
    );
    let held = during.paused_for.expect("held after the 429");
    assert!(held >= secs(30) && held <= secs(38), "{held:?}");
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    let after = queue.trade_status();
    assert_eq!(
        (
            after.queued_interactive,
            after.queued_background,
            after.paused_for
        ),
        (0, 0, None)
    );
    assert_eq!(
        after.background_sent_last_hour, 1,
        "only the background send"
    );
    assert!(!after.sent_history_complete, "not an hour yet");
}

#[tokio::test(start_paused = true)]
async fn background_sends_are_counted_for_an_hour_and_the_history_is_whole_after_one() {
    let script = Arc::new(Script::new(Duration::ZERO, vec![]));
    let queue = queue(&script, 10);
    for name in ["a", "b", "c"] {
        ask_as(&queue, name, TradePriority::Background)
            .await
            .await
            .unwrap()
            .unwrap();
    }
    ask(&queue, "urgent").await.await.unwrap().unwrap();
    assert_eq!(queue.trade_status().background_sent_last_hour, 3);
    tokio::time::sleep(Duration::from_mins(61)).await;
    let later = queue.trade_status();
    assert_eq!(later.background_sent_last_hour, 0);
    assert!(later.sent_history_complete);
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_item_types_request_does_not_hold_the_queue() {
    let script = Arc::new(Script::new(Duration::from_secs(1), vec![]));
    let queue = queue(&script, 10);
    let start = Instant::now();
    let items = tokio::spawn({
        let queue = queue.clone();
        async move { queue.items(Realm::Poe2).await }
    });
    tokio::task::yield_now().await;
    let search = ask(&queue, "urgent").await;
    assert!(matches!(
        items.await.unwrap(),
        Err(TradeError::RateLimited {
            retry_after_secs: 30
        })
    ));
    search.await.unwrap().unwrap();
    let asked = script.asked.lock().unwrap().clone();
    let names: Vec<&str> = asked.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["items", "urgent"], "asked once, no retry");
    assert_eq!(
        asked[1].1 - start,
        secs(1),
        "the search went out as soon as the worker was free, not after a 30 s hold"
    );
    assert_eq!(queue.trade_status().paused_for, None);
}
