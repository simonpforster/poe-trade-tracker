use std::time::Duration;

use reqwest::{StatusCode, Url, header::RETRY_AFTER};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;
use tokio::time::Instant;

use poe_trade_tracker_application::port::rate_source::RateError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = concat!("poe-trade-tracker/", env!("CARGO_PKG_VERSION"));
/// Used when a 429 carries no usable `Retry-After`.
const DEFAULT_BACKOFF: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_mins(1);

/// A JSON GET client that keeps `min_interval` between its requests, and
/// holds off entirely after a 429.
pub struct Fetcher {
    http: reqwest::Client,
    base: Url,
    min_interval: Duration,
    /// The earliest moment the next request may start.
    next_allowed: Mutex<Instant>,
}

impl Fetcher {
    pub fn new(base_url: &str, min_interval: Duration) -> Result<Self, RateError> {
        let base = Url::parse(base_url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https") && !u.cannot_be_a_base())
            .ok_or_else(|| RateError::Unavailable(format!("bad base URL {base_url:?}")))?;
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| RateError::Unavailable(e.to_string()))?;
        Ok(Self {
            http,
            base,
            min_interval,
            next_allowed: Mutex::new(Instant::now()),
        })
    }

    /// `segments` are percent-encoded one by one. A 400 or 404 is an unknown
    /// league (the API answers 400 for one), a 429 pauses all requests.
    pub async fn get<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, RateError> {
        // The url crate keeps `.` and `..` as path steps instead of encoding them.
        if segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(RateError::Unavailable(format!(
                "bad path segment in {segments:?}"
            )));
        }
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| RateError::Unavailable("base URL can't hold a path".into()))?
            .pop_if_empty()
            .extend(segments);
        url.query_pairs_mut().extend_pairs(query);

        self.wait_turn().await;
        let response = self
            .http
            .get(url.clone())
            .send()
            .await
            .map_err(|e| RateError::Unavailable(e.to_string()))?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let pause = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map_or(DEFAULT_BACKOFF, Duration::from_secs)
                .min(MAX_BACKOFF);
            let mut next = self.next_allowed.lock().await;
            *next = (*next).max(Instant::now() + pause);
            return Err(RateError::Unavailable(format!(
                "{} returned 429, pausing {pause:?}",
                url.path()
            )));
        }
        if matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND) {
            return Err(RateError::UnknownLeague(format!(
                "{} returned {status}",
                url.path()
            )));
        }
        if !status.is_success() {
            return Err(RateError::Unavailable(format!(
                "{} returned {status}",
                url.path()
            )));
        }
        response
            .json()
            .await
            .map_err(|e| RateError::InvalidResponse(e.to_string()))
    }

    /// Callers take turns. The lock isn't held while sleeping, so a pause set
    /// meanwhile (a 429) applies to callers already waiting.
    async fn wait_turn(&self) {
        loop {
            let wake = {
                let mut next = self.next_allowed.lock().await;
                let now = Instant::now();
                if *next <= now {
                    *next = now + self.min_interval;
                    return;
                }
                *next
            };
            tokio::time::sleep_until(wake).await;
        }
    }
}
