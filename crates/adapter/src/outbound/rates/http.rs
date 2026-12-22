use std::time::{Duration, Instant};

use reqwest::Url;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use poe_trade_tracker_application::port::rate_source::RateError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const USER_AGENT: &str = concat!("poe-trade-tracker/", env!("CARGO_PKG_VERSION"));

/// A JSON GET client that keeps `min_interval` between its requests.
pub struct Fetcher {
    http: reqwest::Client,
    base: Url,
    min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
}

impl Fetcher {
    pub fn new(base_url: &str, min_interval: Duration) -> Result<Self, RateError> {
        let base = Url::parse(base_url)
            .map_err(|e| RateError::Unavailable(format!("bad base URL {base_url:?}: {e}")))?;
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| RateError::Unavailable(e.to_string()))?;
        Ok(Self {
            http,
            base,
            min_interval,
            last_request: Mutex::new(None),
        })
    }

    /// `segments` are percent-encoded one by one, so league names are safe.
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

        self.space_out().await;
        let response = self
            .http
            .get(url.clone())
            .send()
            .await
            .map_err(|e| RateError::Unavailable(e.to_string()))?;
        let status = response.status();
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

    async fn space_out(&self) {
        let mut last = self.last_request.lock().await;
        if let Some(at) = *last {
            let wait = self.min_interval.saturating_sub(at.elapsed());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
        *last = Some(Instant::now());
    }
}
