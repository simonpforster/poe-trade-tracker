//! The trade site's rate limits (poe-queue ADR 0015), learnt from the `X-Rate-Limit-*`
//! headers of every response and applied before each request, so a window is
//! never filled rather than only noticed once it is.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use reqwest::header::HeaderMap;
use tokio::time::Instant;

use super::Endpoint;

/// The longest pause taken from a response's headers, whatever they say.
pub(super) const MAX_WAIT: Duration = Duration::from_hours(24);
/// Default wait after a 429 without `Retry-After`.
pub(super) const DEFAULT_RETRY: Duration = Duration::from_secs(60);
/// Rules and windows read from one response; the headers are not trusted.
const MAX_WINDOWS: usize = 32;
const MAX_POLICY_NAME: usize = 64;
/// How long sends are remembered before any window says how long matters,
/// and how many are, whatever the windows say.
const MIN_HISTORY: Duration = Duration::from_secs(300);
const MAX_HISTORY: usize = 4096;

/// One rule's window: at most `max` hits per `period`. The site counted `hits`
/// of them in the response that arrived at `observed_at`, to a request we sent
/// at `sent_at`.
#[derive(Debug, Clone)]
struct Window {
    rule: String,
    max: u64,
    period: Duration,
    hits: u64,
    sent_at: Instant,
    observed_at: Instant,
}

impl Window {
    /// Requests allowed in the window before the margin is used up: the margin
    /// (a percentage of the window, and at least one request) is kept free for
    /// requests we don't know of. A window of one allows that one.
    fn cap(&self, margin_percent: u64) -> u64 {
        let margin = (self.max.saturating_mul(margin_percent))
            .div_ceil(100)
            .max(1);
        self.max.saturating_sub(margin).max(1)
    }

    /// Hits in the window at `now`, by the same reckoning as `clear_at`.
    fn live(&self, sent: &VecDeque<Instant>, now: Instant) -> u64 {
        let own = sent
            .iter()
            .filter(|at| **at > self.sent_at && **at + self.period > now)
            .count() as u64;
        let server = if self.observed_at + self.period > now {
            self.hits
        } else {
            0
        };
        server.saturating_add(own)
    }

    /// When sending next stops being over `cap` hits, from `from` on. Hits the
    /// site counted at `observed_at` are all assumed to expire together with
    /// the last of them; our own sends since then expire one by one.
    fn clear_at(&self, sent: &VecDeque<Instant>, cap: u64, from: Instant) -> Instant {
        let mut hits: Vec<(Instant, u64)> = sent
            .iter()
            .filter(|at| **at > self.sent_at)
            .map(|at| (*at + self.period, 1))
            .collect();
        if self.hits > 0 {
            hits.push((self.observed_at + self.period, self.hits));
        }
        hits.retain(|(expires, _)| *expires > from);
        hits.sort_by_key(|(expires, _)| *expires);
        let live = hits.iter().fold(0_u64, |n, (_, c)| n.saturating_add(*c));
        // One slot must stay free for the request itself.
        let mut excess = live.saturating_sub(cap.saturating_sub(1));
        for (expires, count) in hits {
            if excess == 0 {
                break;
            }
            if count >= excess {
                return expires;
            }
            excess -= count;
        }
        from
    }
}

/// What we know of one rate-limit policy: its windows, our own recent sends
/// and any restriction.
#[derive(Debug, Default)]
struct Policy {
    windows: Vec<Window>,
    /// When our requests were sent (or are due to be), oldest first.
    sent: VecDeque<Instant>,
    paused_until: Option<Instant>,
}

impl Policy {
    fn earliest(&self, margin_percent: u64, now: Instant) -> Instant {
        let mut at = self.paused_until.map_or(now, |until| until.max(now));
        for window in &self.windows {
            let cap = window.cap(margin_percent);
            at = at.max(window.clear_at(&self.sent, cap, now));
        }
        at
    }

    fn forget_old_sends(&mut self, now: Instant) {
        let longest = self
            .windows
            .iter()
            .map(|w| w.period)
            .max()
            .unwrap_or_default()
            .max(MIN_HISTORY);
        while self.sent.len() > MAX_HISTORY
            || self.sent.front().is_some_and(|at| *at + longest <= now)
        {
            self.sent.pop_front();
        }
    }
}

/// The fullest window, for logs.
pub struct LimitState {
    /// The policy and rule, e.g. `trade-search-request-limit/ip`.
    pub rule: String,
    /// Hits in the window out of its maximum, e.g. `4/5 per 10s`.
    pub state: String,
}

/// The rate limits of every trade endpoint. Policies are told apart by the
/// site's own `X-Rate-Limit-Policy`, so endpoints that share one share its
/// windows. Pure: the clock is passed in.
pub(super) struct RateLimiter {
    margin_percent: u64,
    policies: HashMap<String, Policy>,
    /// The policy each endpoint answered with; until then, its own key.
    policy_of: HashMap<Endpoint, String>,
}

impl RateLimiter {
    pub(super) fn new(margin_percent: u8) -> Self {
        Self {
            margin_percent: u64::from(margin_percent),
            policies: HashMap::new(),
            policy_of: HashMap::new(),
        }
    }

    /// An endpoint's first request goes out before its policy is known, so
    /// it can't tell it shares a window with another realm's: the margin
    /// is what covers that one request.
    fn key(&self, endpoint: Endpoint) -> String {
        self.policy_of
            .get(&endpoint)
            .cloned()
            .unwrap_or_else(|| format!("{endpoint:?}"))
    }

    /// The window closest to full at `now`, if any limits are known.
    pub(super) fn tightest(&self, now: Instant) -> Option<LimitState> {
        let mut fullest: Option<(u64, u64, LimitState)> = None;
        for (name, policy) in &self.policies {
            for w in &policy.windows {
                let live = w.live(&policy.sent, now);
                let fuller = fullest.as_ref().is_none_or(|(l, m, _)| {
                    u128::from(live) * u128::from(*m) > u128::from(*l) * u128::from(w.max)
                });
                if fuller {
                    let state = LimitState {
                        rule: format!("{name}/{}", w.rule),
                        state: format!("{live}/{} per {}s", w.max, w.period.as_secs()),
                    };
                    fullest = Some((live, w.max, state));
                }
            }
        }
        fullest.map(|(_, _, state)| state)
    }

    /// How long from `now` until a request is safe to send.
    pub(super) fn delay(&self, endpoint: Endpoint, now: Instant) -> Duration {
        self.policies
            .get(&self.key(endpoint))
            .map_or(Duration::ZERO, |p| {
                p.earliest(self.margin_percent, now)
                    .saturating_duration_since(now)
            })
    }

    /// Take the next free slot for `endpoint` and return when it starts, or
    /// the wait when that is longer than `max_wait`, without taking it.
    ///
    /// # Errors
    ///
    /// Returns how long the wait would be.
    pub(super) fn reserve(
        &mut self,
        endpoint: Endpoint,
        now: Instant,
        max_wait: Duration,
    ) -> Result<Instant, Duration> {
        let margin = self.margin_percent;
        let policy = self.policies.entry(self.key(endpoint)).or_default();
        policy.forget_old_sends(now);
        let at = policy.earliest(margin, now);
        let wait = at.saturating_duration_since(now);
        if wait > max_wait {
            return Err(wait);
        }
        policy.sent.push_back(at);
        Ok(at)
    }

    /// Learn from a response to a request sent at `sent_at`. Returns how long
    /// the endpoint's policy is now paused for, if it is: after a 429, or
    /// when the site reports a restriction.
    pub(super) fn observe(
        &mut self,
        endpoint: Endpoint,
        sent_at: Instant,
        now: Instant,
        too_many_requests: bool,
        headers: &HeaderMap,
    ) -> Option<Duration> {
        let old_key = self.key(endpoint);
        let key = header(headers, "x-rate-limit-policy")
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty() && p.len() <= MAX_POLICY_NAME)
            .unwrap_or_else(|| old_key.clone());
        let mut policy = self.policies.remove(&old_key).unwrap_or_default();
        if key != old_key {
            // What we sent before learning the policy counts towards it.
            let known = self.policies.remove(&key).unwrap_or_default();
            policy.sent.extend(known.sent);
            policy.sent.make_contiguous().sort_unstable();
            policy.paused_until = policy.paused_until.max(known.paused_until);
            if known.windows.len() > policy.windows.len() {
                policy.windows = known.windows;
            }
            self.policy_of.insert(endpoint, key.clone());
        }
        let mut restricted = None;
        if let Some((read, locked)) = windows(headers, sent_at, now) {
            restricted = locked;
            // Headers we can't read leave what we knew.
            if !read.is_empty() {
                policy.windows = read;
            }
        }
        let pause = if too_many_requests {
            Some(retry_after(headers).or(restricted).unwrap_or(DEFAULT_RETRY))
        } else {
            restricted
        }
        .map(|wait| wait.min(MAX_WAIT));
        if let Some(until) = pause.and_then(|wait| now.checked_add(wait)) {
            policy.paused_until = policy.paused_until.max(Some(until));
        }
        policy.forget_old_sends(now);
        self.policies.insert(key, policy);
        pause
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Windows of the rules a response lists, and the longest restriction in
/// force, e.g. rules `Ip`, limits `5:10:60,15:60:300` (max hits : window
/// secs : penalty secs) and state `5:10:0,7:60:0` (hits : window : secs
/// restricted). `None` when it lists no rules.
fn windows(
    headers: &HeaderMap,
    sent_at: Instant,
    observed_at: Instant,
) -> Option<(Vec<Window>, Option<Duration>)> {
    let triples = |s: &str| -> Vec<[u64; 3]> {
        s.split(',')
            .filter_map(|t| {
                let mut parts = t.trim().split(':').map(|n| n.parse::<u64>().ok());
                Some([parts.next()??, parts.next()??, parts.next()??])
            })
            .collect()
    };
    let mut windows = Vec::new();
    let mut restricted = 0;
    for rule in header(headers, "x-rate-limit-rules")?.split(',') {
        let rule = rule.trim().to_ascii_lowercase();
        let limits = triples(header(headers, &format!("x-rate-limit-{rule}")).unwrap_or(""));
        let states = triples(header(headers, &format!("x-rate-limit-{rule}-state")).unwrap_or(""));
        for (i, [max, period, _]) in limits.into_iter().enumerate() {
            let [hits, _, locked] = states.get(i).copied().unwrap_or_default();
            restricted = restricted.max(locked);
            if period > 0 && windows.len() < MAX_WINDOWS {
                windows.push(Window {
                    rule: rule.clone(),
                    max,
                    period: Duration::from_secs(period).min(MAX_WAIT),
                    hits,
                    sent_at,
                    observed_at,
                });
            }
        }
    }
    let restricted = (restricted > 0).then(|| Duration::from_secs(restricted).min(MAX_WAIT));
    Some((windows, restricted))
}

pub(super) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    header(headers, "retry-after")?
        .trim()
        .parse()
        .ok()
        .map(|secs| Duration::from_secs(secs).min(MAX_WAIT))
}

#[cfg(test)]
mod tests {
    use poe_trade_tracker_domain::realm::Realm;

    use super::*;

    const SEARCH: Endpoint = Endpoint::Search(Realm::Poe2);
    const FETCH: Endpoint = Endpoint::Fetch(Realm::Poe2);
    const SOON: Duration = Duration::from_secs(1);
    const FOREVER: Duration = Duration::from_hours(48);

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    /// The limits the site advertised when ADR 0011 was tested, with the
    /// state after `hits` requests.
    fn search_headers(hits: u64) -> HeaderMap {
        let state = format!("{hits}:10:0,{hits}:60:0,{hits}:300:0");
        headers(&[
            ("x-rate-limit-policy", "trade-search-request-limit"),
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "5:10:60,15:60:300,30:300:1800"),
            ("x-rate-limit-ip-state", &state),
        ])
    }

    /// A response at `t0` to a request sent just before.
    fn learn(
        limiter: &mut RateLimiter,
        endpoint: Endpoint,
        t0: Instant,
        h: &HeaderMap,
    ) -> Option<Duration> {
        limiter.observe(endpoint, t0 - Duration::from_millis(1), t0, false, h)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// Reserve at `now` and take the slot, as `send` does.
    fn send(limiter: &mut RateLimiter, endpoint: Endpoint, now: Instant) -> Duration {
        let at = limiter.reserve(endpoint, now, FOREVER).unwrap();
        at.saturating_duration_since(now)
    }

    #[test]
    fn nothing_is_known_before_the_first_response() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        assert_eq!(limiter.delay(SEARCH, t0), Duration::ZERO);
        assert_eq!(send(&mut limiter, SEARCH, t0), Duration::ZERO);
        assert_eq!(send(&mut limiter, SEARCH, t0), Duration::ZERO);
    }

    #[test]
    fn a_window_is_never_filled() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        learn(&mut limiter, SEARCH, t0, &search_headers(1));
        // 5 per 10s, one kept free: 4 in the window, and the first one is
        // already counted by the site.
        for _ in 0..3 {
            assert_eq!(send(&mut limiter, SEARCH, t0), Duration::ZERO);
        }
        assert_eq!(send(&mut limiter, SEARCH, t0), secs(10), "the fifth waits");
    }

    #[test]
    fn requests_are_spread_over_every_window() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        learn(&mut limiter, SEARCH, t0, &search_headers(0));
        let mut starts = Vec::new();
        for _ in 0..40 {
            starts.push(limiter.reserve(SEARCH, t0, FOREVER).unwrap());
        }
        // Replay: no window of the advertised rules ever holds its maximum.
        for (max, period) in [(5, 10), (15, 60), (30, 300)] {
            for (i, at) in starts.iter().enumerate() {
                let in_window = starts[..=i]
                    .iter()
                    .filter(|s| **s + secs(period) > *at)
                    .count();
                assert!(in_window < max, "{in_window} in {period}s at {i}");
            }
        }
    }

    #[test]
    fn sends_expire_with_their_window() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        learn(&mut limiter, SEARCH, t0, &search_headers(1));
        for _ in 0..3 {
            send(&mut limiter, SEARCH, t0);
        }
        assert_eq!(limiter.delay(SEARCH, t0), secs(10));
        assert_eq!(limiter.delay(SEARCH, t0 + secs(4)), secs(6));
        assert_eq!(limiter.delay(SEARCH, t0 + secs(10)), Duration::ZERO);
    }

    #[test]
    fn hits_the_site_counted_are_respected_before_we_send_anything() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        // Another client on our address has used the window up.
        learn(&mut limiter, SEARCH, t0, &search_headers(4));
        assert_eq!(limiter.delay(SEARCH, t0), secs(10));
        learn(&mut limiter, SEARCH, t0, &search_headers(2));
        assert_eq!(limiter.delay(SEARCH, t0), Duration::ZERO);
    }

    #[test]
    fn the_margin_is_configurable_and_never_below_one_request() {
        let t0 = Instant::now();
        let used = |percent| {
            let mut limiter = RateLimiter::new(percent);
            learn(&mut limiter, SEARCH, t0, &search_headers(0));
            (0..5)
                .take_while(|_| limiter.reserve(SEARCH, t0, SOON).is_ok())
                .count()
        };
        assert_eq!(used(0), 4, "one request is always kept free");
        assert_eq!(used(10), 4);
        assert_eq!(used(50), 2, "half of 5, rounded up, is kept free");
    }

    #[test]
    fn a_limit_of_one_still_allows_one() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        let h = headers(&[
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "1:5:60"),
            ("x-rate-limit-ip-state", "0:5:0"),
        ]);
        learn(&mut limiter, SEARCH, t0, &h);
        assert_eq!(send(&mut limiter, SEARCH, t0), Duration::ZERO);
        assert_eq!(send(&mut limiter, SEARCH, t0), secs(5));
    }

    #[test]
    fn a_wait_that_is_too_long_is_refused_and_takes_no_slot() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        learn(&mut limiter, SEARCH, t0, &search_headers(4));
        assert_eq!(limiter.reserve(SEARCH, t0, SOON), Err(secs(10)));
        assert_eq!(limiter.delay(SEARCH, t0), secs(10), "unchanged");
        assert_eq!(limiter.reserve(SEARCH, t0, secs(10)), Ok(t0 + secs(10)));
    }

    #[test]
    fn a_restriction_pauses_until_it_is_lifted() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        let locked = headers(&[
            ("x-rate-limit-policy", "trade-search-request-limit"),
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "5:10:60,15:60:300"),
            ("x-rate-limit-ip-state", "6:10:60,6:60:0"),
        ]);
        assert_eq!(learn(&mut limiter, SEARCH, t0, &locked), Some(secs(60)));
        assert_eq!(limiter.delay(SEARCH, t0 + secs(20)), secs(40));
        assert_eq!(
            limiter.observe(SEARCH, t0, t0, false, &search_headers(0)),
            None
        );
    }

    #[test]
    fn a_429_pauses_for_retry_after_or_a_default() {
        let t0 = Instant::now();
        let mut limiter = RateLimiter::new(10);
        let pause = limiter.observe(SEARCH, t0, t0, true, &headers(&[("retry-after", "42")]));
        assert_eq!(pause, Some(secs(42)));
        assert_eq!(limiter.delay(SEARCH, t0), secs(42));
        let mut limiter = RateLimiter::new(10);
        assert_eq!(
            limiter.observe(FETCH, t0, t0, true, &HeaderMap::new()),
            Some(DEFAULT_RETRY)
        );
        assert_eq!(limiter.delay(FETCH, t0), DEFAULT_RETRY);
        assert_eq!(limiter.delay(SEARCH, t0), Duration::ZERO, "another policy");
    }

    #[test]
    fn endpoints_with_one_policy_share_its_windows() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        learn(&mut limiter, SEARCH, t0, &search_headers(0));
        learn(&mut limiter, FETCH, t0, &search_headers(0));
        for _ in 0..4 {
            send(&mut limiter, SEARCH, t0);
        }
        assert_eq!(limiter.delay(FETCH, t0), secs(10));
        // A policy of its own is not held up.
        let other = headers(&[
            ("x-rate-limit-policy", "trade-fetch-request-limit"),
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "12:4:10"),
            ("x-rate-limit-ip-state", "1:4:0"),
        ]);
        limiter.observe(Endpoint::Fetch(Realm::Poe1), t0, t0, false, &other);
        assert_eq!(
            limiter.delay(Endpoint::Fetch(Realm::Poe1), t0),
            Duration::ZERO
        );
    }

    #[test]
    fn realms_with_one_policy_share_one_budget() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        let poe1 = Endpoint::Search(Realm::Poe1);
        learn(&mut limiter, SEARCH, t0, &search_headers(0));
        learn(&mut limiter, poe1, t0, &search_headers(0));
        for _ in 0..2 {
            send(&mut limiter, SEARCH, t0);
            send(&mut limiter, poe1, t0);
        }
        assert_eq!(limiter.delay(SEARCH, t0), secs(10));
        assert_eq!(limiter.delay(poe1, t0), secs(10));
    }

    #[test]
    fn realms_with_their_own_policies_do_not_hold_each_other_up() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        let poe1 = Endpoint::Search(Realm::Poe1);
        let own = headers(&[
            ("x-rate-limit-policy", "trade-search-request-limit-poe1"),
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "5:10:60"),
            ("x-rate-limit-ip-state", "0:10:0"),
        ]);
        learn(&mut limiter, SEARCH, t0, &search_headers(0));
        learn(&mut limiter, poe1, t0, &own);
        for _ in 0..4 {
            send(&mut limiter, SEARCH, t0);
        }
        assert_eq!(limiter.delay(SEARCH, t0), secs(10));
        assert_eq!(limiter.delay(poe1, t0), Duration::ZERO);
    }

    #[test]
    fn sends_before_the_policy_is_known_count_towards_it() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        for _ in 0..3 {
            send(&mut limiter, SEARCH, t0);
        }
        learn(&mut limiter, SEARCH, t0, &search_headers(1));
        assert_eq!(send(&mut limiter, SEARCH, t0), secs(10));
    }

    #[test]
    fn several_rules_must_all_hold() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        let two_rules = headers(&[
            ("x-rate-limit-rules", "Ip,Account"),
            ("x-rate-limit-ip", "20:10:60"),
            ("x-rate-limit-ip-state", "0:10:0"),
            ("x-rate-limit-account", "3:10:60"),
            ("x-rate-limit-account-state", "0:10:0"),
        ]);
        learn(&mut limiter, SEARCH, t0, &two_rules);
        assert_eq!(send(&mut limiter, SEARCH, t0), Duration::ZERO);
        assert_eq!(send(&mut limiter, SEARCH, t0), Duration::ZERO);
        assert_eq!(send(&mut limiter, SEARCH, t0), secs(10), "the account rule");
    }

    #[test]
    fn unreadable_headers_change_nothing() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        learn(&mut limiter, SEARCH, t0, &search_headers(4));
        let junk = headers(&[("x-rate-limit-rules", "Ip"), ("x-rate-limit-ip", "a:b:c")]);
        learn(&mut limiter, SEARCH, t0, &junk);
        assert_eq!(limiter.delay(SEARCH, t0), secs(10), "the windows are kept");
        learn(&mut limiter, SEARCH, t0, &HeaderMap::new());
        assert_eq!(limiter.delay(SEARCH, t0), secs(10));
    }

    #[test]
    fn the_fullest_window_is_described() {
        let mut limiter = RateLimiter::new(10);
        let t0 = Instant::now();
        assert!(limiter.tightest(t0).is_none());
        learn(&mut limiter, SEARCH, t0, &search_headers(2));
        send(&mut limiter, SEARCH, t0);
        let state = limiter.tightest(t0).unwrap();
        assert_eq!(state.rule, "trade-search-request-limit/ip");
        assert_eq!(state.state, "3/5 per 10s");
        assert_eq!(
            limiter.tightest(t0 + secs(11)).unwrap().state,
            "3/15 per 60s",
            "the short window has emptied"
        );
    }

    #[test]
    fn retry_after_is_read() {
        assert_eq!(
            retry_after(&headers(&[("retry-after", "42")])),
            Some(secs(42))
        );
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn huge_waits_are_capped() {
        let max = u64::MAX.to_string();
        assert_eq!(
            retry_after(&headers(&[("retry-after", &max)])),
            Some(MAX_WAIT)
        );
        let t0 = Instant::now();
        let mut limiter = RateLimiter::new(10);
        let restricted = headers(&[
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", "5:10:60"),
            ("x-rate-limit-ip-state", &format!("6:10:{max}")),
        ]);
        assert_eq!(
            limiter.observe(SEARCH, t0, t0, false, &restricted),
            Some(MAX_WAIT)
        );
        let huge = headers(&[
            ("x-rate-limit-rules", "Ip"),
            ("x-rate-limit-ip", &format!("{max}:{max}:{max}")),
            ("x-rate-limit-ip-state", &format!("{max}:{max}:0")),
        ]);
        learn(&mut limiter, FETCH, t0, &huge);
        assert!(limiter.delay(FETCH, t0) <= MAX_WAIT);
    }
}
