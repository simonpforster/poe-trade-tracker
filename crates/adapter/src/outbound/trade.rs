//! Official trade site client (poe-queue ADR 0011, ADR 0001): `POST /api/trade*/search`
//! finds listings, `GET /api/trade*/fetch` reads the cheapest ones. `PoE1` uses
//! `/api/trade/*` and `PoE2` `/api/trade2/*`.
//!
//! The site's rate limits are strict and it locks out clients that exceed
//! them, so every response's `X-Rate-Limit-*` headers are read and requests
//! are spaced to stay inside every window (poe-queue ADR 0015), or refused
//! here without being sent when the wait is long. Limits are kept per
//! `X-Rate-Limit-Policy`, so realms and endpoints that share a policy share
//! its windows.

use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;
use tokio::sync::Mutex;
use tokio::time::Instant;

use poe_trade_tracker_application::port::status::{BreakerPhase, BreakerState};
use poe_trade_tracker_application::port::trade_search::{
    SearchListings, TradeError, TradePriority, TradeSearch,
};
use poe_trade_tracker_domain::items::ItemList;
use poe_trade_tracker_domain::realm::Realm;
use poe_trade_tracker_domain::search::Search;

mod codec;
#[cfg(any(test, feature = "fuzzing"))]
pub mod fuzzing;
mod items;
mod limits;
mod listings;
mod queue;

use codec::{encode_component, fetch_path, items_path, leagues_path, search_body, search_path};
use limits::{DEFAULT_RETRY, RateLimiter};
use listings::{FetchResult, LeaguesResult, SearchResult};
pub use poe_trade_tracker_circuit_breaker::BreakerConfig;
use poe_trade_tracker_circuit_breaker::{Admit, Breaker, Phase, Transition};
pub use queue::QueuedTradeSearch;
use queue::Upstream;

/// How long a policy is held after the site answers 401 or 403.
const BLOCKED_PAUSE: Duration = Duration::from_hours(1);
/// The most of a response body that is read: real ones are a few KiB.
const MAX_BODY_BYTES: usize = 1 << 20;
/// The longest search id the site may hand back. It goes into the fetch URL,
/// where a query up to 64 KiB (ADR 0001) makes a long one; the site's own
/// limit on URLs applies beyond this.
const MAX_QUERY_ID_LEN: usize = 32 * 1024;
/// The item names are the one large body. The real size isn't known offline (an estimate is
/// 1 to 1.5 MiB), so this is generous: the parser's own caps bound what is kept.
const MAX_ITEMS_BYTES: usize = 16 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// The fetch endpoint takes at most 10 ids.
const FETCH_LISTINGS: usize = 10;
/// The longest a request waits for a rate-limit window to clear; past that it
/// is refused with the wait, rather than holding its caller.
const MAX_INLINE_WAIT: Duration = Duration::from_secs(15);
/// Waits before sending a request again after the site failed it, each with
/// jitter. A request the site refused as wrong is never sent again: it counts
/// our mistakes against us (poe-queue ADR 0015).
const RETRY_BACKOFFS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(8)];

/// Each endpoint of each realm starts with its own rate-limit policy, until
/// the site's `X-Rate-Limit-Policy` says which ones are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Endpoint {
    Search(Realm),
    Fetch(Realm),
    /// Static data such as the league list.
    Data(Realm),
    /// The item names: a policy of its own until the site's header says which one it shares.
    Items(Realm),
}

pub struct PoeTradeClient {
    http: reqwest::Client,
    base_url: String,
    /// Every request goes through one queue: at least this long between any two.
    min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
    /// Requests that left for the site (not the ones the limiter or breaker refused).
    sent: std::sync::atomic::AtomicU64,
    limiter: std::sync::Mutex<RateLimiter>,
    retry_backoffs: [Duration; 2],
    breaker: std::sync::Mutex<Breaker>,
}

impl PoeTradeClient {
    /// `contact` is added to the User-Agent, as GGG asks of API clients.
    ///
    /// # Errors
    ///
    /// Returns [`TradeError::Unavailable`] when the HTTP client can't be built.
    pub fn new(
        base_url: &str,
        contact: Option<&str>,
        min_interval: Duration,
        rate_margin_percent: u8,
    ) -> Result<Self, TradeError> {
        let mut agent = concat!("poe-trade-tracker/", env!("CARGO_PKG_VERSION")).to_string();
        if let Some(c) = contact {
            let _ = write!(agent, " (contact: {c})");
        }
        let http = reqwest::Client::builder()
            .user_agent(agent)
            .timeout(REQUEST_TIMEOUT)
            // The site doesn't redirect its API; one that does is not followed.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| TradeError::Unavailable(e.to_string()))?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            min_interval,
            last_request: Mutex::new(None),
            sent: std::sync::atomic::AtomicU64::new(0),
            limiter: std::sync::Mutex::new(RateLimiter::new(rate_margin_percent)),
            retry_backoffs: RETRY_BACKOFFS,
            breaker: std::sync::Mutex::new(Breaker::new(BreakerConfig::default())),
        })
    }

    /// Wait these long before sending a failed request again (jitter is added).
    #[must_use]
    pub fn with_retry_backoffs(mut self, backoffs: [Duration; 2]) -> Self {
        self.retry_backoffs = backoffs;
        self
    }

    /// Replace the breaker's settings (it starts closed).
    #[must_use]
    pub fn with_breaker(mut self, config: BreakerConfig) -> Self {
        self.breaker = std::sync::Mutex::new(Breaker::new(config));
        self
    }

    fn breaker(&self) -> std::sync::MutexGuard<'_, Breaker> {
        self.breaker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The error for a request the open breaker refuses, which never reaches the network.
    fn circuit_open(wait: Duration) -> TradeError {
        TradeError::CircuitOpen {
            retry_after_secs: wait.as_secs() + u64::from(wait.subsec_nanos() > 0),
        }
    }

    /// The site failed or refused a request: count it, and say so when the breaker opens.
    fn site_failed(&self, hint: Option<Duration>) {
        let transition = self.breaker().failure(Instant::now(), hint);
        if let Some(Transition::Opened { cooldown, failures }) = transition {
            tracing::warn!(
                failures,
                cooldown_secs = cooldown.as_secs(),
                "trade circuit breaker opened: sending nothing until the cool-down is over"
            );
        }
    }

    /// A whole request was answered, even if the site rejected our query.
    fn site_answered(&self) {
        if self.breaker().success() == Some(Transition::Closed) {
            tracing::info!("trade circuit breaker closed: the site answered the probe");
        }
    }

    fn limiter(&self) -> std::sync::MutexGuard<'_, RateLimiter> {
        self.limiter.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Send a request, again if the site fails it (a 5xx, or no answer).
    async fn send(
        &self,
        endpoint: Endpoint,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, TradeError> {
        self.send_within(endpoint, request, MAX_INLINE_WAIT, &self.retry_backoffs)
            .await
    }

    /// [`Self::send`], waiting at most `max_wait` for a rate-limit window and trying again
    /// after each of `backoffs` when the site fails the request.
    async fn send_within(
        &self,
        endpoint: Endpoint,
        mut request: reqwest::RequestBuilder,
        max_wait: Duration,
        backoffs: &[Duration],
    ) -> Result<reqwest::Response, TradeError> {
        let mut failures = 0;
        let mut last_failure: Option<TradeError> = None;
        loop {
            let again = request.try_clone();
            let outcome = self.send_once(endpoint, request, max_wait).await;
            // Requests did reach the site, so say how it failed them, not that we stopped.
            if let (Err(TradeError::CircuitOpen { .. }), Some(failure)) = (&outcome, &last_failure)
            {
                return Err(failure.clone());
            }
            match outcome {
                Err(TradeError::Unavailable(why)) if failures < backoffs.len() => {
                    let Some(next) = again else {
                        return Err(TradeError::Unavailable(why));
                    };
                    last_failure = Some(TradeError::Unavailable(why.clone()));
                    let wait = with_jitter(backoffs[failures]);
                    failures += 1;
                    tracing::info!(%why, retry_in_ms = wait.as_millis(), attempt = failures, "trade site failed; retrying");
                    tokio::time::sleep(wait).await;
                    request = next;
                }
                other => return other,
            }
        }
    }

    /// Send a request once the advertised limits leave room for it, or refuse
    /// it when that is further off than `MAX_INLINE_WAIT`; record the limits
    /// the response reports.
    async fn send_once(
        &self,
        endpoint: Endpoint,
        request: reqwest::RequestBuilder,
        max_wait: Duration,
    ) -> Result<reqwest::Response, TradeError> {
        if let Some(wait) = self.breaker().refusing_for(Instant::now()) {
            return Err(Self::circuit_open(wait));
        }
        let refused = |wait: Duration| TradeError::RateLimited {
            retry_after_secs: wait.as_secs().max(1),
        };
        let wait = self.limiter().delay(endpoint, Instant::now());
        if wait > max_wait {
            return Err(refused(wait));
        }
        let sent_at = {
            // One at a time, so requests start in the order they arrived.
            let mut last = self.last_request.lock().await;
            if let Some(at) = *last {
                let wait = self.min_interval.saturating_sub(at.elapsed());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            }
            let start = self
                .limiter()
                .reserve(endpoint, Instant::now(), max_wait)
                .map_err(refused)?;
            tokio::time::sleep_until(start).await;
            let sent_at = Instant::now();
            *last = Some(sent_at);
            sent_at
        };
        // The breaker may have opened while this request waited for its turn. Its limiter slot is
        // spent either way: refusing here, after the wait, keeps `admit` next to the send.
        if let Admit::Refused { retry_after } = self.breaker().admit(Instant::now()) {
            return Err(Self::circuit_open(retry_after));
        }
        self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                self.site_failed(None);
                return Err(TradeError::Unavailable(e.to_string()));
            }
        };
        let too_many = response.status() == StatusCode::TOO_MANY_REQUESTS;
        let pause = self.limiter().observe(
            endpoint,
            sent_at,
            Instant::now(),
            too_many,
            response.headers(),
        );
        if let Some(pause) = pause {
            tracing::info!(
                ?endpoint,
                secs = pause.as_secs(),
                "trade rate limit reached; pausing"
            );
        }
        if too_many {
            let wait = pause.unwrap_or(DEFAULT_RETRY);
            // The item types have a policy and a backoff of their own (see the queue): their
            // 429s must not stop the searches.
            if matches!(endpoint, Endpoint::Items(_)) {
                // Not counted, and not an answer either: a half-open probe is free again.
                self.breaker().release_probe();
            } else {
                self.site_failed(Some(wait));
            }
            return Err(refused(wait));
        }
        // A block (the IP, the User-Agent) pauses the whole policy for long,
        // and is reported as a wait too long for the queue to hold and send
        // again, rather than every queued request meeting the same 403.
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            tracing::warn!(status = %response.status(), ?endpoint, "trade site blocked a request; pausing");
            self.limiter()
                .pause(endpoint, Instant::now(), BLOCKED_PAUSE);
            self.site_failed(Some(BLOCKED_PAUSE));
            return Err(refused(BLOCKED_PAUSE));
        }
        if response.status().is_server_error() {
            self.site_failed(None);
            return Err(TradeError::Unavailable(format!(
                "{} returned {}",
                response.url(),
                response.status()
            )));
        }
        // The request isn't done until its body is read: that decides whether the site answered.
        self.breaker().release_probe();
        Ok(response)
    }

    /// The body of a 2xx response, read in full or not: a stall, a cut connection or a page that
    /// isn't what the site sends (an HTML error page from a proxy) is the site failing.
    fn read<T>(&self, body: Result<T, TradeError>) -> Result<T, TradeError> {
        if matches!(
            body,
            Err(TradeError::Unavailable(_) | TradeError::InvalidResponse(_))
        ) {
            self.site_failed(None);
        }
        body
    }

    async fn body<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T, TradeError> {
        // A 4xx is the site answering that it dislikes our request.
        if !response.status().is_success() {
            return json_body(response).await;
        }
        self.read(json_body(response).await)
    }

    /// Fetch the first listings of a search, when it found any.
    async fn fetch_first(
        &self,
        realm: Realm,
        found: &SearchResult,
    ) -> Result<Option<FetchResult>, TradeError> {
        let ids: Vec<&str> = found
            .result
            .iter()
            .take(FETCH_LISTINGS)
            .map(String::as_str)
            .collect();
        if ids.is_empty() {
            return Ok(None);
        }
        // Ids go into the URL as they are, so a response can't smuggle in a path.
        let plain = |id: &str| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        if !ids.iter().all(|id| plain(id)) || !plain(&found.id) || found.id.len() > MAX_QUERY_ID_LEN
        {
            return Err(TradeError::InvalidResponse("odd listing ids".into()));
        }
        let url = format!(
            "{}{}/{}?query={}",
            self.base_url,
            fetch_path(realm),
            ids.join(","),
            encode_component(&found.id)
        );
        let response = self
            .send(Endpoint::Fetch(realm), self.http.get(&url))
            .await?;
        self.body(response).await.map(Some)
    }
}

#[async_trait]
impl Upstream for PoeTradeClient {
    fn requests_sent(&self) -> u64 {
        self.sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn run(&self, search: &Search) -> Result<SearchListings, TradeError> {
        self.listings(search, TradePriority::Background).await
    }

    async fn leagues(&self, realm: Realm) -> Result<Vec<String>, TradeError> {
        let url = format!("{}{}", self.base_url, leagues_path(realm));
        let response = self
            .send(Endpoint::Data(realm), self.http.get(&url))
            .await?;
        let body: LeaguesResult = self.body(response).await?;
        self.site_answered();
        Ok(body.names())
    }

    async fn items(&self, realm: Realm) -> Result<Arc<ItemList>, TradeError> {
        let url = format!("{}{}", self.base_url, items_path(realm));
        // No waiting for a window and no retries: the job has its own backoff, and the worker
        // is better spent on searches.
        let response = self
            .send_within(
                Endpoint::Items(realm),
                self.http.get(&url),
                Duration::ZERO,
                &[],
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            // `send` retried 5xx already; what is left is the site failing or refusing.
            return Err(TradeError::Unavailable(format!(
                "{} returned {status}",
                response.url()
            )));
        }
        let body = self.read(body_bytes(response, MAX_ITEMS_BYTES).await)?;
        self.site_answered();
        tracing::info!(
            realm = realm.as_str(),
            bytes = body.len(),
            "item types downloaded"
        );
        self.read(items::parse_items(&body)).map(Arc::new)
    }

    fn sustained_searches_per_hour(&self) -> Option<f64> {
        let limiter = self.limiter();
        Realm::ALL
            .into_iter()
            .filter_map(|realm| limiter.sustained_per_hour(Endpoint::Search(realm)))
            .min_by(f64::total_cmp)
    }

    fn breaker_state(&self) -> BreakerState {
        let state = self.breaker().state(Instant::now());
        BreakerState {
            phase: match state.phase {
                Phase::Closed => BreakerPhase::Closed,
                Phase::Open => BreakerPhase::Open,
                Phase::HalfOpen => BreakerPhase::HalfOpen,
            },
            consecutive_failures: state.consecutive_failures,
            retry_in: state.retry_in,
        }
    }

    fn circuit_open(&self) -> Option<Duration> {
        self.breaker().refusing_for(Instant::now())
    }

    fn limit_state(&self) -> Option<limits::LimitState> {
        self.limiter().tightest(Instant::now())
    }

    fn paused_for(&self) -> Option<Duration> {
        self.limiter().search_paused_for(Instant::now())
    }
}

#[async_trait]
impl TradeSearch for PoeTradeClient {
    async fn listings(
        &self,
        search: &Search,
        _: TradePriority,
    ) -> Result<SearchListings, TradeError> {
        let realm = search.realm();
        let url = format!(
            "{}{}",
            self.base_url,
            search_path(realm, search.league().as_str())
        );
        let request = self.http.post(&url).json(&search_body(search));
        let response = self.send(Endpoint::Search(realm), request).await?;
        if response.status() == StatusCode::BAD_REQUEST {
            // The site no longer accepts the query, e.g. an unknown stat.
            let body = self.read(body_bytes(response, MAX_BODY_BYTES).await)?;
            self.site_answered();
            let body = String::from_utf8_lossy(&body[..body.len().min(512)]).into_owned();
            tracing::info!(search = search.public_id_hex(), %body, "trade site rejected a search");
            return Err(TradeError::SearchExpired);
        }
        let found: SearchResult = self.body(response).await?;
        let listings = self
            .fetch_first(realm, &found)
            .await
            .map_err(|error| match error {
                // The search went out, so the breaker opening is the site failing it.
                TradeError::CircuitOpen { .. } => {
                    TradeError::Unavailable("the trade site failed the fetch".into())
                }
                other => other,
            })?
            .map_or_default(FetchResult::into_listings);
        self.site_answered();
        Ok(SearchListings {
            total: found.total,
            listings,
        })
    }
}

/// `base` plus up to a quarter more, so waits don't line up.
fn with_jitter(base: Duration) -> Duration {
    let bits = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    base + base.mul_f64(f64::from(u32::try_from(bits % 1000).unwrap_or(0)) / 4000.0)
}

async fn json_body<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, TradeError> {
    let status = response.status();
    if !status.is_success() {
        let what = format!("{} returned {status}", response.url());
        // Only the site failing is worth trying again: it counts our
        // mistakes against us (poe-queue ADR 0015).
        return Err(if status.is_server_error() {
            TradeError::Unavailable(what)
        } else {
            TradeError::InvalidResponse(what)
        });
    }
    let body = body_bytes(response, MAX_BODY_BYTES).await?;
    serde_json::from_slice(&body).map_err(|e| TradeError::InvalidResponse(e.to_string()))
}

/// The body, refused when it is longer than `limit`.
async fn body_bytes(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, TradeError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| TradeError::Unavailable(e.to_string()))?
    {
        if body.len() + chunk.len() > limit {
            tracing::error!(
                seen_bytes = body.len() + chunk.len(),
                limit_bytes = limit,
                "a trade site response is over the size limit"
            );
            return Err(TradeError::InvalidResponse(format!(
                "the response is over {limit} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fuzz_tests;
