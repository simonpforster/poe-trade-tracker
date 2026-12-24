//! A stub trade site that enforces its rate limits the way the real one
//! does: it counts the requests that arrive, per policy and window, answers
//! with the `X-Rate-Limit-*` headers, and answers 429 when a window is over.
//! A test that must not hit the limits asserts that it never had to.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// A policy: `(max hits, window secs, penalty secs)` per rule.
#[derive(Clone)]
pub struct Policy {
    pub name: &'static str,
    pub rules: &'static [(u64, u64, u64)],
}

/// Which policy each endpoint falls under.
#[derive(Clone)]
pub struct Policies {
    pub search_poe1: Policy,
    pub search_poe2: Policy,
    pub fetch_poe1: Policy,
    pub fetch_poe2: Policy,
    /// `data/*`, both realms.
    pub data: Policy,
}

#[derive(Default)]
struct State {
    /// When each policy's requests arrived.
    hits: HashMap<&'static str, Vec<Instant>>,
    /// `(method, path)` of every request that was counted.
    served: Vec<(String, String)>,
    /// The bodies of the searches.
    searches: Vec<Value>,
    over_limit: usize,
    /// Every request that reached the site, answered or not.
    arrived: usize,
    /// Answer every request with this status, as a site that is down.
    failing: Option<StatusCode>,
    /// Answer only the fetches with this status.
    failing_fetch: Option<StatusCode>,
    /// Cut the connection in the middle of every fetch's body.
    truncate_fetch: bool,
}

pub struct StubSite {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl StubSite {
    pub async fn start(policies: Policies) -> Self {
        Self::start_with(policies, 0).await
    }

    /// `others` hits of every policy were already counted, as if another
    /// client on our address had made them just now.
    pub async fn start_with(policies: Policies, others: usize) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        for policy in [
            &policies.search_poe1,
            &policies.search_poe2,
            &policies.fetch_poe1,
            &policies.fetch_poe2,
            &policies.data,
        ] {
            state
                .lock()
                .unwrap()
                .hits
                .insert(policy.name, vec![Instant::now(); others]);
        }
        let shared = state.clone();
        let app = axum::Router::new().fallback(move |req: Request| {
            let (state, policies) = (shared.clone(), policies.clone());
            async move { handle(&state, &policies, req).await }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, state }
    }

    /// Requests answered with 429 because a window was over.
    pub fn over_limit(&self) -> usize {
        self.state.lock().unwrap().over_limit
    }

    /// Requests that reached the site, whatever it answered.
    pub fn arrived(&self) -> usize {
        self.state.lock().unwrap().arrived
    }

    /// Answer everything with `status` from now on, or with the normal answers again.
    pub fn fail_with(&self, status: Option<StatusCode>) {
        self.state.lock().unwrap().failing = status;
    }

    /// Answer only the fetches of listings with `status`; searches keep working.
    pub fn fail_fetch_with(&self, status: Option<StatusCode>) {
        self.state.lock().unwrap().failing_fetch = status;
    }

    /// Send the fetches' headers and the start of a body, then drop the connection.
    pub fn truncate_fetches(&self, on: bool) {
        self.state.lock().unwrap().truncate_fetch = on;
    }

    pub fn served(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().served.clone()
    }

    pub fn searches(&self) -> Vec<Value> {
        self.state.lock().unwrap().searches.clone()
    }
}

/// Counts the request, and answers it as a broken site when a test asked for that.
fn injected_failure(state: &Mutex<State>, kind: &str) -> Option<Response> {
    let mut state = state.lock().unwrap();
    state.arrived += 1;
    if kind == "fetch" && state.truncate_fetch {
        // The pause lets the headers and the first bytes reach the client before the cut.
        let cut = futures_util::stream::unfold(0, |step| async move {
            match step {
                0 => Some((Ok(Bytes::from_static(b"{\"result\":[")), 1)),
                1 => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some((Err(std::io::Error::other("cut")), 2))
                }
                _ => None,
            }
        });
        let mut response = Response::new(axum::body::Body::from_stream(cut));
        response
            .headers_mut()
            .insert("content-type", HeaderValue::from_static("application/json"));
        return Some(response);
    }
    state
        .failing
        .or(state.failing_fetch.filter(|_| kind == "fetch"))
        .map(IntoResponse::into_response)
}

async fn handle(state: &Mutex<State>, policies: &Policies, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
        .await
        .unwrap_or_else(|_| Bytes::new());
    let Some((realm, kind, rest)) = route(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(response) = injected_failure(state, kind) {
        return response;
    }
    let policy = match (realm, kind) {
        (_, "data") => &policies.data,
        (1, "search") => &policies.search_poe1,
        (_, "search") => &policies.search_poe2,
        (1, _) => &policies.fetch_poe1,
        _ => &policies.fetch_poe2,
    };
    let state_header = {
        let mut state = state.lock().unwrap();
        let now = Instant::now();
        let longest = policy.rules.iter().map(|r| r.1).max().unwrap_or(0);
        let hits = state.hits.entry(policy.name).or_default();
        hits.retain(|at| now.duration_since(*at) < Duration::from_secs(longest));
        let counts: Vec<u64> = policy
            .rules
            .iter()
            .map(|(_, period, _)| {
                hits.iter()
                    .filter(|at| now.duration_since(**at) < Duration::from_secs(*period))
                    .count() as u64
                    + 1
            })
            .collect();
        let over = policy
            .rules
            .iter()
            .zip(&counts)
            .any(|((max, _, _), count)| count > max);
        hits.push(now);
        if over {
            state.over_limit += 1;
            drop(state);
            return limited(policy, &counts, StatusCode::TOO_MANY_REQUESTS);
        }
        state.served.push((method.to_string(), path.clone()));
        let rules: Vec<String> = policy
            .rules
            .iter()
            .zip(&counts)
            .map(|((_, period, _), count)| format!("{count}:{period}:0"))
            .collect();
        (rules.join(","), counts)
    };
    let mut response = match (kind, &method) {
        ("search", &Method::POST) => {
            let sent: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            state.lock().unwrap().searches.push(sent);
            let ids: Vec<String> = (0..12).map(|n| format!("L{n}")).collect();
            axum::Json(json!({"id": "QID", "total": 345, "result": ids})).into_response()
        }
        ("data", &Method::GET) => axum::Json(
            json!({"result": [{"id": "gem", "label": "Gems", "entries": [{"type": "Arc"}]}]}),
        )
        .into_response(),
        ("fetch", &Method::GET) if query == "query=QID" => {
            let listings: Vec<Value> = rest
                .split(',')
                .map(|id| {
                    let n: u32 = id.trim_start_matches('L').parse().unwrap_or(0);
                    json!({
                        "id": id,
                        "listing": {
                            "indexed": "2026-12-22T10:00:00Z",
                            "account": {"name": format!("Seller{n}")},
                            "price": {"type": "~b/o", "amount": 1 + n, "currency": "chaos"},
                        },
                        "item": {"id": id},
                    })
                })
                .collect();
            axum::Json(json!({"result": listings})).into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    };
    rate_headers(&mut response, policy, &state_header.0);
    response
}

/// `(1 or 2, search or fetch, the rest of the path)`.
fn route(path: &str) -> Option<(u8, &'static str, String)> {
    let (realm, rest) = path
        .strip_prefix("/api/trade2/")
        .map(|r| (2, r))
        .or_else(|| path.strip_prefix("/api/trade/").map(|r| (1, r)))?;
    let (kind, rest) = rest.split_once('/')?;
    let kind = match kind {
        "search" => "search",
        "fetch" => "fetch",
        "data" => "data",
        _ => return None,
    };
    Some((realm, kind, rest.rsplit('/').next()?.to_string()))
}

fn rate_headers(response: &mut Response, policy: &Policy, state: &str) {
    let limits: Vec<String> = policy
        .rules
        .iter()
        .map(|(max, period, penalty)| format!("{max}:{period}:{penalty}"))
        .collect();
    let headers = response.headers_mut();
    for (name, value) in [
        ("x-rate-limit-policy", policy.name.to_string()),
        ("x-rate-limit-rules", "Ip".to_string()),
        ("x-rate-limit-ip", limits.join(",")),
        ("x-rate-limit-ip-state", state.to_string()),
    ] {
        headers.insert(name, HeaderValue::from_str(&value).unwrap());
    }
}

fn limited(policy: &Policy, counts: &[u64], status: StatusCode) -> Response {
    let state: Vec<String> = policy
        .rules
        .iter()
        .zip(counts)
        .map(|((_, period, penalty), count)| format!("{count}:{period}:{penalty}"))
        .collect();
    let mut response = status.into_response();
    response
        .headers_mut()
        .insert("retry-after", HeaderValue::from_static("2"));
    rate_headers(&mut response, policy, &state.join(","));
    response
}
