//! The queue in front of the trade site (poe-queue ADR 0015): every request waits its
//! turn, in order, and one worker sends them one at a time, so the site's
//! limits are kept by construction. Identical requests wait once.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::Instant;

use poe_trade_tracker_application::port::budget::TradeBudget;
use poe_trade_tracker_application::port::items::TradeItems;
use poe_trade_tracker_application::port::league_source::TradeLeagues;
use poe_trade_tracker_application::port::status::{BreakerState, TradeState, TradeStatus};
use poe_trade_tracker_application::port::trade_search::{
    SearchListings, TradeError, TradePriority, TradeSearch,
};
use poe_trade_tracker_domain::items::ItemList;
use poe_trade_tracker_domain::realm::Realm;
use poe_trade_tracker_domain::search::Search;

use super::limits::LimitState;
use super::with_jitter;

/// The most callers that wait on one search; more are refused as a full queue.
const MAX_WAITERS: usize = 64;
/// How often a request waits for a rate limit to lift before giving up.
const MAX_LIMIT_HOLDS: u32 = 3;
/// The longest the queue holds itself for a rate limit. A longer one (a
/// penalty of minutes or hours) is reported to the caller instead, who tries
/// again later, as nobody should wait that long behind it.
const MAX_HOLD: Duration = Duration::from_secs(120);
/// How far back the background sends are counted, and the most remembered.
const SENT_WINDOW: Duration = Duration::from_secs(3_600);
const MAX_SENT: usize = 10_000;
/// How often queue statistics are logged, while requests keep coming.
const STATS_EVERY: Duration = Duration::from_secs(60);

type Reply = Result<SearchListings, TradeError>;

/// What the queue sends: a search, or a realm's league list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Request {
    Search(Search),
    Leagues(Realm),
    Items(Realm),
}

#[derive(Debug, Clone)]
enum Found {
    Listings(SearchListings),
    Leagues(Vec<String>),
    Items(Arc<ItemList>),
}

type Answer = Result<Found, TradeError>;

/// What the queue sends: the trade client, or a stand-in in tests.
#[async_trait]
pub trait Upstream: Send + Sync + 'static {
    async fn run(&self, request: &Search) -> Reply;
    /// How many requests have left for the site so far, to tell a send from a refusal.
    fn requests_sent(&self) -> u64 {
        0
    }
    /// The site's league list for a realm.
    async fn leagues(&self, _realm: Realm) -> Result<Vec<String>, TradeError> {
        Err(TradeError::Unavailable(
            "league lists aren't supported".into(),
        ))
    }
    /// The site's item names for a realm.
    async fn items(&self, _realm: Realm) -> Result<Arc<ItemList>, TradeError> {
        Err(TradeError::Unavailable(
            "item names aren't supported".into(),
        ))
    }
    /// The circuit breaker's state, for the status.
    fn breaker_state(&self) -> BreakerState {
        BreakerState::default()
    }
    /// How much longer the breaker refuses everything, when it does.
    fn circuit_open(&self) -> Option<Duration> {
        None
    }
    /// The fullest rate-limit window, for logs.
    fn limit_state(&self) -> Option<LimitState>;
    /// Searches an hour the site's limits sustain, once the margin is kept free.
    fn sustained_searches_per_hour(&self) -> Option<f64> {
        None
    }
    /// How much longer the limiter holds searches for a 429, restriction or block.
    fn paused_for(&self) -> Option<Duration> {
        None
    }
}

/// Interactive requests go first; each lane is first come, first served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Interactive,
    Background,
}

impl Lane {
    fn of(priority: TradePriority) -> Self {
        match priority {
            TradePriority::Interactive => Self::Interactive,
            TradePriority::Background => Self::Background,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Background => "background",
        }
    }
}

struct Pending {
    waiters: Vec<oneshot::Sender<Answer>>,
    queued_at: Instant,
    lane: Lane,
}

#[derive(Default)]
struct State {
    /// Requests not yet taken by the worker, oldest first.
    interactive: VecDeque<Request>,
    background: VecDeque<Request>,
    /// Every request waiting or running, with who waits for it.
    pending: HashMap<Request, Pending>,
    paused_until: Option<Instant>,
    waited_ms: Vec<u64>,
    /// When background searches went to the site, oldest first: what the interactive lane's
    /// adaptive allowance subtracts.
    background_sent: VecDeque<Instant>,
    stopped: bool,
}

struct Shared<U> {
    upstream: U,
    started: Instant,
    capacity: usize,
    state: Mutex<State>,
    wake: Notify,
}

impl<U: Upstream> Shared<U> {
    /// Log a refused or given up request with what the queue looks like.
    fn warn_refused(&self, reason: &str, lane: Lane, message: &str) {
        let (depth, oldest, paused) = {
            let state = self.state();
            let (depth, oldest) = depth_and_oldest(&state);
            (depth, oldest, paused_for(&state))
        };
        let limit = self.upstream.limit_state();
        let (rule, rule_state) = rule_fields(limit.as_ref());
        tracing::warn!(
            reason,
            lane = lane.name(),
            queue_depth = depth,
            oldest_age_ms = oldest,
            rule,
            rule_state,
            paused_for_secs = paused,
            "{message}"
        );
    }
}

impl State {
    fn enqueue(&mut self, request: Request, lane: Lane) {
        match lane {
            Lane::Interactive => self.interactive.push_back(request),
            Lane::Background => self.background.push_back(request),
        }
    }

    /// Fail everything waiting with `error` (or, with none, by dropping the
    /// waiters, which callers read as the queue having stopped).
    fn clear_pending(&mut self, error: Option<&TradeError>) {
        if let Some(error) = error {
            for pending in self.pending.values_mut() {
                for waiter in pending.waiters.drain(..) {
                    let _ = waiter.send(Err(error.clone()));
                }
            }
        }
        self.interactive.clear();
        self.background.clear();
        self.pending.clear();
        self.paused_until = None;
    }
}

impl<U> Shared<U> {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A [`TradeSearch`] that sends its requests through the queue.
pub struct QueuedTradeSearch<U: 'static = super::PoeTradeClient> {
    shared: Arc<Shared<U>>,
    /// Stops the worker when set, or when dropped.
    stop: watch::Sender<bool>,
}

impl QueuedTradeSearch {
    /// Start the worker. Needs a running tokio runtime.
    #[must_use]
    pub fn new(client: super::PoeTradeClient, capacity: usize) -> Self {
        Self::with_upstream(client, capacity)
    }
}

impl<U: Upstream> QueuedTradeSearch<U> {
    pub fn with_upstream(upstream: U, capacity: usize) -> Self {
        let shared = Arc::new(Shared {
            upstream,
            started: Instant::now(),
            capacity: capacity.max(1),
            state: Mutex::new(State::default()),
            wake: Notify::new(),
        });
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(supervise(shared.clone(), stopped));
        Self { shared, stop }
    }

    /// Searches an hour the site's live limits sustain with the margin kept
    /// free (the lowest `cap ÷ period` of the search policy's windows), for
    /// the scheduler to pace at. `None` until a response has shown the limits.
    #[must_use]
    pub fn sustained_searches_per_hour(&self) -> Option<f64> {
        self.shared.upstream.sustained_searches_per_hour()
    }

    /// Stop sending: what waits fails as unavailable, and so does anything
    /// asked later.
    pub fn shutdown(&self) {
        let _ = self.stop.send(true);
    }

    async fn submit(&self, request: Request, priority: TradePriority) -> Answer {
        let shared = &self.shared;
        let lane = Lane::of(priority);
        let stopped = || Err(TradeError::Unavailable("trade queue stopped".into()));
        let reply = {
            let mut state = shared.state();
            if state.stopped {
                return stopped();
            }
            if let Some(wait) = shared.upstream.circuit_open() {
                return Err(TradeError::CircuitOpen {
                    retry_after_secs: wait.as_secs() + u64::from(wait.subsec_nanos() > 0),
                });
            }
            let (tx, rx) = oneshot::channel();
            // Background requests leave a quarter of the queue to people.
            let room = match lane {
                Lane::Interactive => shared.capacity,
                Lane::Background => shared.capacity - shared.capacity / 4,
            };
            if let Some(pending) = state.pending.get_mut(&request) {
                if pending.waiters.len() >= MAX_WAITERS {
                    drop(state);
                    shared.warn_refused("waiters", lane, "trade request refused");
                    return Err(TradeError::QueueFull);
                }
                pending.waiters.push(tx);
                // Someone now wants what a refresh was going to fetch.
                if lane == Lane::Interactive && pending.lane == Lane::Background {
                    pending.lane = Lane::Interactive;
                    if state.background.contains(&request) {
                        state.background.retain(|r| *r != request);
                        state.enqueue(request, Lane::Interactive);
                    }
                }
            } else if state.pending.len() >= room {
                drop(state);
                shared.warn_refused("full", lane, "trade request refused");
                return Err(TradeError::QueueFull);
            } else {
                state.enqueue(request.clone(), lane);
                state.pending.insert(
                    request,
                    Pending {
                        waiters: vec![tx],
                        queued_at: Instant::now(),
                        lane,
                    },
                );
                shared.wake.notify_one();
            }
            rx
        };
        reply.await.unwrap_or_else(|_| stopped())
    }
}

fn rule_fields(limit: Option<&LimitState>) -> (&str, &str) {
    limit.map_or(("none", "none"), |l| (l.rule.as_str(), l.state.as_str()))
}

fn depth_and_oldest(state: &State) -> (usize, u64) {
    let oldest = state
        .pending
        .values()
        .map(|p| p.queued_at)
        .min()
        .map_or(0, |at| millis(at.elapsed()));
    (state.pending.len(), oldest)
}

fn paused_for(state: &State) -> u64 {
    state.paused_until.map_or(0, |until| {
        until.saturating_duration_since(Instant::now()).as_secs()
    })
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The next request that someone still waits for, interactive ones first.
async fn take<U: Upstream>(shared: &Shared<U>) -> (Request, Lane) {
    loop {
        {
            let mut state = shared.state();
            while let Some(request) = state
                .interactive
                .pop_front()
                .or_else(|| state.background.pop_front())
            {
                let Some(pending) = state.pending.get_mut(&request) else {
                    continue;
                };
                // Callers that gave up (a page closed, a task dropped) don't
                // cost the site a request.
                pending.waiters.retain(|w| !w.is_closed());
                if pending.waiters.is_empty() {
                    state.pending.remove(&request);
                    continue;
                }
                let lane = pending.lane;
                return (request, lane);
            }
        }
        shared.wake.notified().await;
    }
}

/// Keep the worker alive: if a request panics, the ones waiting fail and the
/// worker starts again, rather than every price stalling. Stops it on shutdown.
async fn supervise<U: Upstream>(shared: Arc<Shared<U>>, mut stop: watch::Receiver<bool>) {
    loop {
        let mut worker = tokio::spawn(work(shared.clone()));
        tokio::select! {
            result = &mut worker => {
                if result.is_ok() {
                    return;
                }
                tracing::error!("trade queue worker panicked; failing its requests and restarting");
                let restarted = TradeError::Unavailable("trade worker restarted".into());
                shared.state().clear_pending(Some(&restarted));
            }
            // Also when the queue is dropped.
            _ = stop.wait_for(|stopping| *stopping) => {
                worker.abort();
                let mut state = shared.state();
                state.stopped = true;
                state.clear_pending(None);
                return;
            }
        }
    }
}

fn nobody_waits<U>(shared: &Shared<U>, request: &Request) -> bool {
    shared
        .state()
        .pending
        .get(request)
        .is_none_or(|p| p.waiters.iter().all(oneshot::Sender::is_closed))
}

async fn work<U: Upstream>(shared: Arc<Shared<U>>) {
    let mut reported = Instant::now();
    loop {
        let (request, lane) = take(&shared).await;
        let reply = send(&shared, &request, lane).await;
        let (waiters, waited, depth) = {
            let mut state = shared.state();
            let Some(pending) = state.pending.get_mut(&request) else {
                continue;
            };
            if reply.is_none() {
                // Nobody waited when the answer came; someone may have joined
                // since, and must not lose the request to the clean-up.
                pending.waiters.retain(|w| !w.is_closed());
                if !pending.waiters.is_empty() {
                    let lane = pending.lane;
                    state.enqueue(request, lane);
                    drop(state);
                    shared.wake.notify_one();
                    continue;
                }
            }
            let Some(pending) = state.pending.remove(&request) else {
                continue;
            };
            let waited = millis(pending.queued_at.elapsed());
            state.waited_ms.push(waited);
            (pending.waiters, waited, state.pending.len())
        };
        tracing::debug!(
            lane = lane.name(),
            waited_ms = waited,
            queue_depth = depth,
            "trade request done"
        );
        if let Some(reply) = reply {
            for waiter in waiters {
                let _ = waiter.send(reply.clone());
            }
        }
        if reported.elapsed() >= STATS_EVERY {
            reported = Instant::now();
            report(&shared);
        }
    }
}

fn report<U>(shared: &Shared<U>) {
    let mut state = shared.state();
    let mut waits = std::mem::take(&mut state.waited_ms);
    waits.sort_unstable();
    tracing::debug!(
        lane = "all",
        queue_depth = state.pending.len(),
        requests = waits.len(),
        wait_p50_ms = waits.get(waits.len() / 2).copied().unwrap_or(0),
        wait_max_ms = waits.last().copied().unwrap_or(0),
        "trade queue statistics"
    );
}

/// Run one request, waiting out rate limits.
/// `None` when nobody waits for it any more.
async fn send<U: Upstream>(shared: &Shared<U>, request: &Request, lane: Lane) -> Option<Answer> {
    let mut holds = 0;
    loop {
        let sent_before = shared.upstream.requests_sent();
        let reply = match request {
            Request::Search(search) => shared.upstream.run(search).await.map(Found::Listings),
            Request::Leagues(realm) => shared.upstream.leagues(*realm).await.map(Found::Leagues),
            Request::Items(realm) => shared.upstream.items(*realm).await.map(Found::Items),
        };
        // A refusal by the breaker or the limiter never reached the site; a 429 did.
        if lane == Lane::Background
            && matches!(request, Request::Search(_))
            && shared.upstream.requests_sent() > sent_before
        {
            note_background_send(shared);
        }
        if nobody_waits(shared, request) {
            return None;
        }
        match reply {
            // The item types are never urgent and their policy isn't the searches': the
            // caller (a job with its own backoff) hears of the limit; the queue isn't held.
            Err(error @ TradeError::RateLimited { .. }) if matches!(request, Request::Items(_)) => {
                return Some(Err(error));
            }
            Err(TradeError::RateLimited { retry_after_secs })
                if holds < MAX_LIMIT_HOLDS && Duration::from_secs(retry_after_secs) <= MAX_HOLD =>
            {
                holds += 1;
                pause(shared, Duration::from_secs(retry_after_secs), lane).await;
            }
            reply => return Some(reply),
        }
    }
}

fn note_background_send<U>(shared: &Shared<U>) {
    let now = Instant::now();
    let mut state = shared.state();
    while state
        .background_sent
        .front()
        .is_some_and(|t| now.duration_since(*t) >= SENT_WINDOW)
        || state.background_sent.len() >= MAX_SENT
    {
        state.background_sent.pop_front();
    }
    state.background_sent.push_back(now);
}

/// Hold the whole queue until a rate limit lifts.
async fn pause<U: Upstream>(shared: &Shared<U>, wait: Duration, lane: Lane) {
    let wait = with_jitter(wait);
    shared.state().paused_until = Instant::now().checked_add(wait);
    let limit = shared.upstream.limit_state();
    let (rule, rule_state) = rule_fields(limit.as_ref());
    tracing::info!(
        lane = lane.name(),
        paused_for_secs = wait.as_secs(),
        rule,
        rule_state,
        "trade queue paused by a rate limit"
    );
    tokio::time::sleep(wait).await;
    shared.state().paused_until = None;
    tracing::info!(lane = lane.name(), "trade queue resumed");
}

#[async_trait]
impl<U: Upstream> TradeSearch for QueuedTradeSearch<U> {
    async fn listings(
        &self,
        search: &Search,
        priority: TradePriority,
    ) -> Result<SearchListings, TradeError> {
        match self
            .submit(Request::Search(search.clone()), priority)
            .await?
        {
            Found::Listings(listings) => Ok(listings),
            Found::Leagues(_) | Found::Items(_) => {
                Err(TradeError::InvalidResponse("unexpected answer".into()))
            }
        }
    }
}

#[async_trait]
impl<U: Upstream> TradeLeagues for QueuedTradeSearch<U> {
    /// Always the background lane: the list is never urgent.
    async fn leagues(&self, realm: Realm) -> Result<Vec<String>, TradeError> {
        match self
            .submit(Request::Leagues(realm), TradePriority::Background)
            .await?
        {
            Found::Leagues(names) => Ok(names),
            Found::Listings(_) | Found::Items(_) => {
                Err(TradeError::InvalidResponse("unexpected answer".into()))
            }
        }
    }
}

#[async_trait]
impl<U: Upstream> TradeItems for QueuedTradeSearch<U> {
    /// Always the background lane: the names are never urgent.
    async fn items(&self, realm: Realm) -> Result<Arc<ItemList>, TradeError> {
        match self
            .submit(Request::Items(realm), TradePriority::Background)
            .await?
        {
            Found::Items(list) => Ok(list),
            Found::Listings(_) | Found::Leagues(_) => {
                Err(TradeError::InvalidResponse("unexpected answer".into()))
            }
        }
    }
}

impl<U: Upstream> TradeBudget for QueuedTradeSearch<U> {
    fn sustained_searches_per_hour(&self) -> Option<f64> {
        Self::sustained_searches_per_hour(self)
    }
}

impl<U: Upstream> TradeStatus for QueuedTradeSearch<U> {
    fn trade_status(&self) -> TradeState {
        let now = Instant::now();
        let (queued_interactive, queued_background, held, sent) = {
            let state = self.shared.state();
            let sent = state
                .background_sent
                .iter()
                .filter(|t| now.duration_since(**t) < SENT_WINDOW)
                .count();
            let in_lane = |lane| state.pending.values().filter(|p| p.lane == lane).count();
            let held = state
                .paused_until
                .map(|until| until.saturating_duration_since(Instant::now()));
            (
                in_lane(Lane::Interactive),
                in_lane(Lane::Background),
                held,
                sent,
            )
        };
        let breaker = self.shared.upstream.breaker_state();
        let paused_for = [held, self.shared.upstream.paused_for(), breaker.retry_in]
            .into_iter()
            .flatten()
            .filter(|left| !left.is_zero())
            .max();
        TradeState {
            sustained_per_hour: self.sustained_searches_per_hour(),
            queued_interactive,
            queued_background,
            paused_for,
            breaker,
            background_sent_last_hour: u32::try_from(sent).unwrap_or(u32::MAX),
            sent_history_complete: now.duration_since(self.shared.started) >= SENT_WINDOW,
        }
    }
}

#[cfg(test)]
mod tests;
