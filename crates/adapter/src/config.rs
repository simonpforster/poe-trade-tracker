use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::outbound::trade::BreakerConfig;

/// Every setting [`AppConfig::from_lookup`] reads, with its default.
pub const SETTINGS: &[(&str, &str)] = &[
    ("DATABASE_PATH", "data/poe-trade-tracker.db"),
    ("HOST", "127.0.0.1"),
    ("PORT", "8080"),
    ("POE2SCOUT_URL", "https://api.poe2scout.com"),
    ("RATES_REFRESH_SECS", "900"),
    ("TRADE_URL", "https://www.pathofexile.com"),
    ("TRADE_CONTACT", ""),
    ("TRADE_MIN_INTERVAL", "250ms"),
    ("TRADE_RATE_MARGIN", "10"),
    ("TRADE_QUEUE_SIZE", "200"),
    ("TRADE_BREAKER_FAILURES", "5"),
    ("TRADE_BREAKER_COOLDOWN_SECS", "30"),
    ("TRADE_BREAKER_COOLDOWN_MAX_SECS", "900"),
    ("SCHEDULER_ENABLED", "true"),
    ("DEMAND_FLUSH_ENABLED", "true"),
    ("DEMAND_FLUSH_SECS", "60"),
    ("NO_RATES_FILL_ENABLED", "true"),
    ("NO_RATES_FILL_SECS", "300"),
    ("NO_RATES_FILL_DEADLINE_HOURS", "168"),
    ("NO_RATES_FILL_BATCH", "5"),
    ("NO_RATES_FILL_RETRY_SECS", "3600"),
    ("LEAGUE_SYNC_ENABLED", "true"),
    ("LEAGUE_SYNC_SECS", "3600"),
    ("LEAGUE_END_AFTER_DAYS", "3"),
    ("ITEM_TYPES_SYNC_ENABLED", "true"),
    ("ITEM_TYPES_SYNC_SECS", "86400"),
    ("CLIENT_IP_HEADER", ""),
    ("TRUSTED_PROXIES", ""),
    ("REGISTER_PER_IP_HOUR", "20"),
    ("REGISTER_PER_IP_DAY", "25"),
    ("REGISTER_GLOBAL_HOUR", "200"),
    ("INTERACTIVE_PER_HOUR", "9"),
    ("SERVICE_TOKENS", ""),
];

/// The most of a rate-limit window `TRADE_RATE_MARGIN` can keep free.
const MAX_RATE_MARGIN_PERCENT: u8 = 50;
/// The longest `TRADE_MIN_INTERVAL`: far past any useful value.
const MAX_MIN_INTERVAL: Duration = Duration::from_mins(10);

/// A day: longer would leave rates stale, and keeps the cache's max age from overflowing.
const MAX_REFRESH_SECS: u64 = 86_400;

fn default_of(name: &str) -> &'static str {
    SETTINGS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, default)| *default)
        .expect("every setting is in SETTINGS")
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind: SocketAddr,
    /// The SQLite file, created when missing.
    pub database_path: PathBuf,
    /// Currency rate source for both realms.
    pub poe2scout_url: String,
    /// How often the in-memory current rates are refreshed.
    pub rates_refresh: Duration,
    pub trade: TradeConfig,
    pub jobs: JobsConfig,
    pub api: ApiConfig,
}

/// The background jobs; a job that is `None` is off. `AppConfig::default()` (what tests
/// and the e2e runs use) switches them all off so nothing searches or fills on its own.
#[derive(Debug, Clone)]
pub struct JobsConfig {
    /// Refreshes searches at the pace the trade budget allows.
    pub scheduler: bool,
    /// How often counted views are written out.
    pub demand_flush: Option<Duration>,
    pub no_rates_fill: Option<FillJob>,
    pub league_sync: Option<LeagueSyncJob>,
    pub item_types_sync: Option<ItemTypesSyncJob>,
}

#[derive(Debug, Clone, Copy)]
pub struct FillJob {
    pub every: Duration,
    /// Snapshots older than this stay `no_rates` for good.
    pub deadline: Duration,
    /// Snapshots tried per run.
    pub batch: u32,
    /// Wait before trying a snapshot history couldn't price again.
    pub retry: Duration,
}

#[derive(Debug, Clone, Copy)]
pub struct LeagueSyncJob {
    pub every: Duration,
    /// A league missing from the trade list this long has ended.
    pub end_after: Duration,
}

/// Fetches each realm's item names from the trade site, once at start and then this often.
#[derive(Debug, Clone, Copy)]
pub struct ItemTypesSyncJob {
    pub every: Duration,
}

impl JobsConfig {
    /// The settings' values with every job off.
    #[must_use]
    pub fn off(self) -> Self {
        Self {
            scheduler: false,
            demand_flush: None,
            no_rates_fill: None,
            league_sync: None,
            item_types_sync: None,
        }
    }
}

/// A network a proxy connects from: an address and a prefix length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// `192.0.2.0/24`, `2001:db8::/32`, or a bare address (a single host).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (addr, prefix) = match raw.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix.parse::<u8>().ok()?)),
            None => (raw, None),
        };
        let addr: IpAddr = addr.parse().ok()?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        (prefix <= max).then_some(Self { addr, prefix })
    }

    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// A service that may report views for its users and register without limits: a name and
/// the SHA-256 of its secret. The secret itself is never stored.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceToken {
    pub name: std::sync::Arc<str>,
    pub hash: [u8; 32],
}

// The hash is enough to check a guess against offline, so it stays out of logs too.
impl fmt::Debug for ServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ServiceToken({}, <hash>)", self.name)
    }
}

/// The most services one deployment can name.
const MAX_SERVICE_TOKENS: usize = 16;
const MAX_TOKEN_NAME: usize = 32;

impl ServiceToken {
    /// `name:sha256hex`; the name is 1 to 32 of `a-z`, `0-9`, `-` and `_`.
    ///
    /// # Errors
    ///
    /// Says what is wrong, without repeating the hash.
    pub fn parse(item: &str) -> Result<Self, String> {
        let (name, hash) = item
            .trim()
            .split_once(':')
            .ok_or("must be name:sha256hex")?;
        let name_ok = (1..=MAX_TOKEN_NAME).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
        if !name_ok {
            return Err(format!(
                "the name must be 1 to {MAX_TOKEN_NAME} of a-z, 0-9, - and _"
            ));
        }
        let hash = decode_hash(hash).ok_or("the hash must be 64 hexadecimal characters")?;
        Ok(Self {
            name: name.into(),
            hash,
        })
    }
}

fn decode_hash(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0_u8; 32];
    for (byte, pair) in out.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        let digit = |c: u8| char::from(c).to_digit(16);
        *byte = u8::try_from(digit(pair[0])? * 16 + digit(pair[1])?).ok()?;
    }
    Some(out)
}

/// How the REST API tells clients apart and limits registration (ADR 0003).
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// The CDN's client-IP header, read only from `trusted_proxies`.
    pub client_ip_header: Option<String>,
    pub trusted_proxies: Vec<Cidr>,
    pub register_per_ip_hour: u32,
    pub register_per_ip_day: u32,
    pub register_global_hour: u32,
    /// First snapshots of new searches an hour (the interactive share).
    pub interactive_per_hour: u32,
    /// Services trusted to report views and to register without the limits.
    pub service_tokens: Vec<ServiceToken>,
}

/// How the app talks to the trade site.
#[derive(Debug, Clone)]
pub struct TradeConfig {
    /// The site's address; tests point it at a stub.
    pub url: String,
    /// Added to the User-Agent, as GGG asks of API clients.
    pub contact: Option<String>,
    /// At least this long between any two requests.
    pub min_interval: Duration,
    /// The share of every rate-limit window kept free, in percent.
    pub rate_margin_percent: u8,
    /// Requests that can wait for the site, across both lanes.
    pub queue_size: usize,
    /// When to stop sending after the site keeps failing or refusing us.
    pub breaker: BreakerConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        let mut config = Self::from_lookup(|_| None).expect("the defaults in SETTINGS are valid");
        config.jobs = config.jobs.off();
        config
    }
}

/// Every invalid setting, so one run reports them all.
#[derive(Debug)]
pub struct ConfigError(Vec<String>);

impl ConfigError {
    #[must_use]
    pub fn problems(&self) -> &[String] {
        &self.0
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.join("; "))
    }
}

impl std::error::Error for ConfigError {}

impl AppConfig {
    /// # Errors
    ///
    /// Returns every setting that is set but invalid.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// A blank value counts as unset.
    ///
    /// # Errors
    ///
    /// Returns every setting that is set but invalid.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let value = |name: &str| get(name).unwrap_or_else(|| default_of(name).to_string());
        let mut problems = Vec::new();

        let host = value("HOST");
        let ip = host.trim().parse::<IpAddr>().ok();
        if ip.is_none() {
            problems.push(format!("HOST must be an IP address, got {host:?}"));
        }
        let port = value("PORT");
        let port = port.trim().parse::<u16>().ok();
        if port.is_none() {
            problems.push(format!(
                "PORT must be a number from 0 to 65535, got {:?}",
                value("PORT")
            ));
        }

        let scout_url = value("POE2SCOUT_URL");
        let scout_ok = reqwest::Url::parse(scout_url.trim())
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && !u.cannot_be_a_base());
        if !scout_ok {
            problems.push(format!(
                "POE2SCOUT_URL must be an http or https URL, got {scout_url:?}"
            ));
        }
        let refresh = value("RATES_REFRESH_SECS");
        let refresh = refresh
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|s| (1..=MAX_REFRESH_SECS).contains(s));
        if refresh.is_none() {
            problems.push(format!(
                "RATES_REFRESH_SECS must be from 1 to {MAX_REFRESH_SECS} seconds, got {:?}",
                value("RATES_REFRESH_SECS")
            ));
        }

        let trade = trade_config(&value, &get, &mut problems);
        let jobs = jobs_config(&value, &mut problems);
        let api = api_config(&value, &get, &mut problems);

        match (ip, port, refresh, trade, jobs, api) {
            (Some(ip), Some(port), Some(refresh), Some(trade), Some(jobs), Some(api))
                if problems.is_empty() =>
            {
                Ok(Self {
                    bind: SocketAddr::new(ip, port),
                    database_path: value("DATABASE_PATH").into(),
                    poe2scout_url: scout_url.trim().to_string(),
                    rates_refresh: Duration::from_secs(refresh),
                    trade,
                    jobs,
                    api,
                })
            }
            _ => Err(ConfigError(problems)),
        }
    }

    /// The directory to create before opening the database, if it has one.
    #[must_use]
    pub fn database_dir(&self) -> Option<&Path> {
        self.database_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
    }

    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "bind={} database={} trade_url={} trade_contact={} trade_min_interval={:?} trade_rate_margin={}% trade_queue_size={} jobs=[scheduler={} demand_flush={} no_rates_fill={} league_sync={} item_types_sync={}]",
            self.bind,
            self.database_path.display(),
            self.trade.url,
            if self.trade.contact.is_some() {
                "set"
            } else {
                "unset"
            },
            self.trade.min_interval,
            self.trade.rate_margin_percent,
            self.trade.queue_size,
            self.jobs.scheduler,
            self.jobs.demand_flush.is_some(),
            self.jobs.no_rates_fill.is_some(),
            self.jobs.league_sync.is_some(),
            self.jobs.item_types_sync.is_some()
        )
    }
}

/// The `TRADE_*` settings, noting each invalid one in `problems`.
fn trade_config(
    value: &impl Fn(&str) -> String,
    get: &impl Fn(&str) -> Option<String>,
    problems: &mut Vec<String>,
) -> Option<TradeConfig> {
    let url = value("TRADE_URL");
    let url = parse_url(&url);
    if url.is_none() {
        problems.push(
                "TRADE_URL must be an http or https address like https://example.com, without credentials, query or fragment".into(),
            );
    }
    let interval = value("TRADE_MIN_INTERVAL");
    let min_interval = parse_duration(interval.trim());
    if min_interval.is_none() {
        problems.push(format!(
                "TRADE_MIN_INTERVAL must be a whole number and one lowercase unit (ms, s or m) like 250ms, at most 10m, got {interval:?}"
            ));
    }
    let margin = value("TRADE_RATE_MARGIN");
    let rate_margin_percent = margin
        .trim()
        .trim_end_matches('%')
        .trim_end()
        .parse::<u8>()
        .ok()
        .filter(|p| *p <= MAX_RATE_MARGIN_PERCENT);
    if rate_margin_percent.is_none() {
        problems.push(format!(
                "TRADE_RATE_MARGIN must be a whole percentage up to {MAX_RATE_MARGIN_PERCENT}, like 10 or 10%, got {margin:?}"
            ));
    }
    let size = value("TRADE_QUEUE_SIZE");
    let queue_size = size.trim().parse::<usize>().ok().filter(|n| *n > 0);
    if queue_size.is_none() {
        problems.push(format!(
            "TRADE_QUEUE_SIZE must be a whole number above 0, got {size:?}"
        ));
    }

    let breaker = breaker_config(value, problems);

    Some(TradeConfig {
        breaker: breaker?,
        url: url?,
        contact: get("TRADE_CONTACT").map(|c| c.trim().to_string()),
        min_interval: min_interval?,
        rate_margin_percent: rate_margin_percent?,
        queue_size: queue_size?,
    })
}

/// The `TRADE_BREAKER_*` settings, noting each invalid one in `problems`.
fn breaker_config(
    value: &impl Fn(&str) -> String,
    problems: &mut Vec<String>,
) -> Option<BreakerConfig> {
    let mut number = |name: &str, max: u64| {
        let raw = value(name);
        let parsed = raw
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=max).contains(n));
        if parsed.is_none() {
            problems.push(format!(
                "{name} must be a whole number from 1 to {max}, got {raw:?}"
            ));
        }
        parsed
    };
    let failures = number("TRADE_BREAKER_FAILURES", 1_000);
    let cooldown = number("TRADE_BREAKER_COOLDOWN_SECS", MAX_JOB_SECS);
    let max_cooldown = number("TRADE_BREAKER_COOLDOWN_MAX_SECS", MAX_JOB_SECS);
    let (failures, cooldown, max_cooldown) = (failures?, cooldown?, max_cooldown?);
    if max_cooldown < cooldown {
        problems.push(
            "TRADE_BREAKER_COOLDOWN_MAX_SECS must not be below TRADE_BREAKER_COOLDOWN_SECS".into(),
        );
        return None;
    }
    Some(BreakerConfig {
        failures: u32::try_from(failures).ok()?,
        cooldown: Duration::from_secs(cooldown),
        max_cooldown: Duration::from_secs(max_cooldown),
    })
}

/// The longest job interval or age: a year.
const MAX_JOB_SECS: u64 = 365 * 86_400;

/// The job settings, noting each invalid one in `problems`.
fn jobs_config(value: &impl Fn(&str) -> String, problems: &mut Vec<String>) -> Option<JobsConfig> {
    let mut flag = |name: &str| {
        let raw = value(name);
        let parsed = match raw.trim() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        };
        if parsed.is_none() {
            problems.push(format!("{name} must be true or false, got {raw:?}"));
        }
        parsed
    };
    let scheduler = flag("SCHEDULER_ENABLED");
    let demand_flush = flag("DEMAND_FLUSH_ENABLED");
    let no_rates_fill = flag("NO_RATES_FILL_ENABLED");
    let league_sync = flag("LEAGUE_SYNC_ENABLED");
    let item_types_sync = flag("ITEM_TYPES_SYNC_ENABLED");
    // A whole number in `1..=max`.
    let mut count = |name: &str, max: u64| {
        let raw = value(name);
        let parsed = raw
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=max).contains(n));
        if parsed.is_none() {
            problems.push(format!(
                "{name} must be a whole number from 1 to {max}, got {raw:?}"
            ));
        }
        parsed
    };
    let flush_secs = count("DEMAND_FLUSH_SECS", 86_400);
    let fill_secs = count("NO_RATES_FILL_SECS", 86_400);
    let deadline_hours = count("NO_RATES_FILL_DEADLINE_HOURS", MAX_JOB_SECS / 3_600);
    let batch = count("NO_RATES_FILL_BATCH", 100);
    let retry_secs = count("NO_RATES_FILL_RETRY_SECS", 7 * 86_400);
    let sync_secs = count("LEAGUE_SYNC_SECS", 86_400);
    let items_secs = count("ITEM_TYPES_SYNC_SECS", 86_400);
    let end_days = count("LEAGUE_END_AFTER_DAYS", MAX_JOB_SECS / 86_400);
    Some(JobsConfig {
        scheduler: scheduler?,
        demand_flush: demand_flush?.then_some(Duration::from_secs(flush_secs?)),
        no_rates_fill: no_rates_fill?.then_some(FillJob {
            every: Duration::from_secs(fill_secs?),
            deadline: Duration::from_hours(deadline_hours?),
            batch: u32::try_from(batch?).ok()?,
            retry: Duration::from_secs(retry_secs?),
        }),
        league_sync: league_sync?.then_some(LeagueSyncJob {
            every: Duration::from_secs(sync_secs?),
            end_after: Duration::from_hours(end_days?.checked_mul(24)?),
        }),
        item_types_sync: item_types_sync?.then_some(ItemTypesSyncJob {
            every: Duration::from_secs(items_secs?),
        }),
    })
}

/// The `CLIENT_IP_HEADER`, `TRUSTED_PROXIES` and registration limit settings.
fn api_config(
    value: &impl Fn(&str) -> String,
    get: &impl Fn(&str) -> Option<String>,
    problems: &mut Vec<String>,
) -> Option<ApiConfig> {
    let header = get("CLIENT_IP_HEADER").map(|h| h.trim().to_string());
    if let Some(h) = &header
        && axum::http::HeaderName::from_bytes(h.as_bytes()).is_err()
    {
        problems.push(format!("CLIENT_IP_HEADER is not a header name: {h:?}"));
    }
    let mut trusted_proxies = Vec::new();
    if let Some(list) = get("TRUSTED_PROXIES") {
        for item in list.split(',') {
            match Cidr::parse(item) {
                Some(cidr) => trusted_proxies.push(cidr),
                None => problems.push(format!(
                    "TRUSTED_PROXIES must be comma separated addresses or CIDRs, got {item:?}"
                )),
            }
        }
    }
    // Trusting the header from anyone would let any client choose its own address.
    if header.is_some() && trusted_proxies.is_empty() {
        problems.push(
            "CLIENT_IP_HEADER needs TRUSTED_PROXIES: the proxy addresses it comes from".into(),
        );
    }
    let count = |name: &str, problems: &mut Vec<String>| {
        let raw = value(name);
        let n = raw.trim().parse::<u32>().ok().filter(|n| *n > 0);
        if n.is_none() {
            problems.push(format!(
                "{name} must be a whole number above 0, got {raw:?}"
            ));
        }
        n
    };
    let service_tokens = service_tokens(get("SERVICE_TOKENS").as_deref(), problems);
    let register_per_ip_hour = count("REGISTER_PER_IP_HOUR", problems);
    let register_per_ip_day = count("REGISTER_PER_IP_DAY", problems);
    let register_global_hour = count("REGISTER_GLOBAL_HOUR", problems);
    let interactive_per_hour = count("INTERACTIVE_PER_HOUR", problems);
    Some(ApiConfig {
        client_ip_header: header,
        trusted_proxies,
        register_per_ip_hour: register_per_ip_hour?,
        register_per_ip_day: register_per_ip_day?,
        register_global_hour: register_global_hour?,
        interactive_per_hour: interactive_per_hour?,
        service_tokens,
    })
}

/// `SERVICE_TOKENS`: comma separated `name:sha256hex`. Problems never quote the value,
/// which is a hash of a secret.
fn service_tokens(list: Option<&str>, problems: &mut Vec<String>) -> Vec<ServiceToken> {
    let mut tokens: Vec<ServiceToken> = Vec::new();
    for (n, item) in list.into_iter().flat_map(|l| l.split(',')).enumerate() {
        match ServiceToken::parse(item) {
            Ok(token)
                if tokens
                    .iter()
                    .any(|t| t.name == token.name || t.hash == token.hash) =>
            {
                problems.push(format!(
                    "SERVICE_TOKENS entry {} repeats a name or a hash",
                    n + 1
                ));
            }
            Ok(token) => tokens.push(token),
            Err(why) => problems.push(format!("SERVICE_TOKENS entry {}: {why}", n + 1)),
        }
    }
    if tokens.len() > MAX_SERVICE_TOKENS {
        problems.push(format!(
            "SERVICE_TOKENS names at most {MAX_SERVICE_TOKENS} services"
        ));
    }
    tokens
}

/// `250ms`, `10s` or `2m`: one number and one lowercase unit, above zero
/// for the intervals this is used for, and at most [`MAX_MIN_INTERVAL`].
fn parse_duration(raw: &str) -> Option<Duration> {
    let split = raw.find(|c: char| !c.is_ascii_digit())?;
    let (digits, unit) = raw.split_at(split);
    let n: u64 = digits.parse().ok()?;
    let duration = match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60)?),
        _ => return None,
    };
    (duration <= MAX_MIN_INTERVAL).then_some(duration)
}

fn parse_url(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    let rest = raw.trim().split_once("://")?.1;
    let ok = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|h| !h.is_empty())
        && !rest.starts_with('/')
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    ok.then(|| url.as_str().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn defaults_match_the_settings_table() {
        let config = AppConfig::from_lookup(lookup(&[])).unwrap();
        let [
            (_, db),
            (_, host),
            (_, port),
            (_, scout),
            (_, refresh),
            (_, trade_url),
            (_, _contact),
            (_, _interval),
            (_, _margin),
            (_, _queue),
            (_, _scheduler),
            (_, _flush),
            (_, _flush_secs),
            (_, _fill),
            (_, _fill_secs),
            (_, _deadline),
            (_, _batch),
            (_, _retry),
            (_, _sync),
            (_, _sync_secs),
            (_, _end_days),
            ..,
        ] = SETTINGS
        else {
            panic!("update this test with SETTINGS")
        };
        assert_eq!(config.bind.to_string(), format!("{host}:{port}"));
        assert_eq!(config.database_path, PathBuf::from(db));
        assert_eq!(config.poe2scout_url, *scout);
        assert_eq!(config.rates_refresh.as_secs().to_string(), *refresh);
        assert_eq!(config.trade.url, *trade_url);
        assert_eq!(config.trade.contact, None);
        assert_eq!(config.trade.min_interval, Duration::from_millis(250));
        assert_eq!(config.trade.rate_margin_percent, 10);
        assert_eq!(config.trade.queue_size, 200);
    }

    #[test]
    fn env_example_lists_every_setting_with_its_default() {
        let example = include_str!("../../../.env.example");
        for (name, default) in SETTINGS {
            assert!(
                example.lines().any(|l| l == format!("{name}={default}")),
                "{name} missing from .env.example"
            );
        }
    }

    #[test]
    fn accepts_an_ipv6_host() {
        let config = AppConfig::from_lookup(lookup(&[("HOST", "::1")])).unwrap();
        assert_eq!(config.bind.to_string(), "[::1]:8080");
    }

    #[test]
    fn reads_overrides_and_ignores_blanks() {
        let config = AppConfig::from_lookup(lookup(&[
            ("HOST", "0.0.0.0"),
            ("PORT", "9000"),
            ("DATABASE_PATH", " "),
        ]))
        .unwrap();
        assert_eq!(config.bind.to_string(), "0.0.0.0:9000");
        assert_eq!(config.database_path, AppConfig::default().database_path);
    }

    #[test]
    fn rates_settings_are_checked() {
        for (name, value) in [
            ("POE2SCOUT_URL", "ftp://example.test"),
            ("POE2SCOUT_URL", "mailto:a@b.test"),
            ("RATES_REFRESH_SECS", "86401"),
            ("RATES_REFRESH_SECS", "18446744073709551615"),
        ] {
            let err = AppConfig::from_lookup(lookup(&[(name, value)])).unwrap_err();
            assert!(err.to_string().contains(name), "{name}={value}");
        }
        let ok = AppConfig::from_lookup(lookup(&[("RATES_REFRESH_SECS", "86400")])).unwrap();
        assert_eq!(ok.rates_refresh, Duration::from_hours(24));
    }

    #[test]
    fn reports_every_invalid_setting() {
        let err = AppConfig::from_lookup(lookup(&[
            ("HOST", "nope"),
            ("PORT", "x"),
            ("POE2SCOUT_URL", "not a url"),
            ("RATES_REFRESH_SECS", "0"),
        ]))
        .unwrap_err();
        assert_eq!(err.problems().len(), 4);
    }

    #[test]
    fn reads_trade_settings() {
        let config = AppConfig::from_lookup(lookup(&[
            ("TRADE_URL", "http://127.0.0.1:9/"),
            ("TRADE_CONTACT", " me@example.test "),
            ("TRADE_MIN_INTERVAL", "2s"),
            ("TRADE_RATE_MARGIN", "25%"),
            ("TRADE_QUEUE_SIZE", "5"),
        ]))
        .unwrap();
        let trade = config.trade;
        assert_eq!(trade.url, "http://127.0.0.1:9");
        assert_eq!(trade.contact.as_deref(), Some("me@example.test"));
        assert_eq!(trade.min_interval, Duration::from_secs(2));
        assert_eq!(trade.rate_margin_percent, 25);
        assert_eq!(trade.queue_size, 5);
        let zero = AppConfig::from_lookup(lookup(&[("TRADE_MIN_INTERVAL", "0ms")])).unwrap();
        let tuned = AppConfig::from_lookup(lookup(&[
            ("TRADE_BREAKER_FAILURES", "2"),
            ("TRADE_BREAKER_COOLDOWN_SECS", "5"),
            ("TRADE_BREAKER_COOLDOWN_MAX_SECS", "60"),
        ]))
        .unwrap();
        assert_eq!(tuned.trade.breaker.failures, 2);
        assert_eq!(tuned.trade.breaker.max_cooldown, Duration::from_secs(60));
        assert_eq!(AppConfig::default().trade.breaker, BreakerConfig::default());
        assert_eq!(zero.trade.min_interval, Duration::ZERO);
    }

    #[test]
    fn rejects_invalid_trade_settings() {
        for (name, bad) in [
            ("TRADE_URL", "ftp://x"),
            ("TRADE_URL", "https://user:pw@x"),
            ("TRADE_URL", "https://x?q=1"),
            ("TRADE_URL", "nonsense"),
            ("TRADE_MIN_INTERVAL", "250"),
            ("TRADE_MIN_INTERVAL", "1h"),
            ("TRADE_MIN_INTERVAL", "11m"),
            ("TRADE_MIN_INTERVAL", "-1s"),
            ("TRADE_RATE_MARGIN", "51"),
            ("TRADE_RATE_MARGIN", "-1"),
            ("TRADE_RATE_MARGIN", "2.5"),
            ("TRADE_QUEUE_SIZE", "0"),
            ("TRADE_QUEUE_SIZE", "many"),
            ("TRADE_BREAKER_FAILURES", "0"),
            ("TRADE_BREAKER_COOLDOWN_SECS", "soon"),
            ("TRADE_BREAKER_COOLDOWN_MAX_SECS", "0"),
            ("TRADE_BREAKER_COOLDOWN_MAX_SECS", "10"),
        ] {
            let err = AppConfig::from_lookup(lookup(&[(name, bad)])).unwrap_err();
            assert!(err.to_string().contains(name), "{name}={bad}: {err}");
        }
    }

    #[test]
    fn jobs_are_on_in_the_settings_and_off_in_the_default() {
        let from_settings = AppConfig::from_lookup(lookup(&[])).unwrap().jobs;
        assert!(from_settings.scheduler);
        assert_eq!(from_settings.demand_flush, Some(Duration::from_mins(1)));
        let fill = from_settings.no_rates_fill.unwrap();
        assert_eq!((fill.deadline, fill.batch), (Duration::from_hours(168), 5));
        assert_eq!(
            from_settings.item_types_sync.unwrap().every,
            Duration::from_hours(24)
        );
        assert_eq!(
            from_settings.league_sync.unwrap().end_after,
            Duration::from_hours(72)
        );
        let off = AppConfig::default().jobs;
        assert!(!off.scheduler);
        assert!(
            off.demand_flush.is_none()
                && off.no_rates_fill.is_none()
                && off.league_sync.is_none()
                && off.item_types_sync.is_none()
        );
    }

    #[test]
    fn job_settings_are_checked() {
        let ok = AppConfig::from_lookup(lookup(&[
            ("SCHEDULER_ENABLED", "false"),
            ("LEAGUE_SYNC_SECS", "120"),
        ]))
        .unwrap();
        assert!(!ok.jobs.scheduler);
        assert_eq!(ok.jobs.league_sync.unwrap().every, Duration::from_secs(120));
        for (name, bad) in [
            ("SCHEDULER_ENABLED", "yes"),
            ("DEMAND_FLUSH_SECS", "0"),
            ("NO_RATES_FILL_BATCH", "101"),
            ("LEAGUE_END_AFTER_DAYS", "many"),
            ("ITEM_TYPES_SYNC_SECS", "86401"),
        ] {
            let err = AppConfig::from_lookup(lookup(&[(name, bad)])).unwrap_err();
            assert!(err.to_string().contains(name), "{name}={bad}: {err}");
        }
    }

    #[test]
    fn reads_api_settings() {
        let config = AppConfig::from_lookup(lookup(&[
            ("CLIENT_IP_HEADER", "CF-Connecting-IP"),
            ("TRUSTED_PROXIES", "192.0.2.0/24, 2001:db8::/32"),
            ("REGISTER_PER_IP_HOUR", "3"),
        ]))
        .unwrap();
        assert_eq!(
            config.api.client_ip_header.as_deref(),
            Some("CF-Connecting-IP")
        );
        assert_eq!(config.api.trusted_proxies.len(), 2);
        assert_eq!(config.api.register_per_ip_hour, 3);
        assert_eq!(config.api.register_per_ip_day, 25);
        let defaults = AppConfig::default().api;
        assert_eq!(defaults.client_ip_header, None);
        assert_eq!(defaults.interactive_per_hour, 9);
    }

    #[test]
    fn rejects_invalid_api_settings() {
        for (name, bad) in [
            ("CLIENT_IP_HEADER", "bad header"),
            ("TRUSTED_PROXIES", "10.0.0.0/33"),
            ("TRUSTED_PROXIES", "nope"),
            ("REGISTER_PER_IP_HOUR", "0"),
            ("INTERACTIVE_PER_HOUR", "-1"),
        ] {
            let err = AppConfig::from_lookup(lookup(&[(name, bad)])).unwrap_err();
            assert!(err.to_string().contains(name), "{name}={bad}: {err}");
        }
        // The header alone would be trusted from anyone.
        let err = AppConfig::from_lookup(lookup(&[("CLIENT_IP_HEADER", "X-Real-IP")])).unwrap_err();
        assert!(err.to_string().contains("TRUSTED_PROXIES"));
    }

    const HASH_A: &str = "2c26b46b68ffc68ff99b453c1d30413413422d706483bfa0f98a5e886266e7ae";
    const HASH_B: &str = "fcde2b2edba56bf408601fb721fe9b5c338d10ee429ea04fae5511b68fbf8fb9";

    #[test]
    fn reads_service_tokens_as_name_and_hash() {
        let list = format!("queue:{HASH_A}, other_1:{}", HASH_B.to_uppercase());
        let config = AppConfig::from_lookup(lookup(&[("SERVICE_TOKENS", &list)])).unwrap();
        let names: Vec<&str> = config.api.service_tokens.iter().map(|t| &*t.name).collect();
        assert_eq!(names, ["queue", "other_1"]);
        assert_eq!(config.api.service_tokens[0].hash[0], 0x2c);
        assert_eq!(config.api.service_tokens[1].hash[31], 0xb9);
        assert_eq!(AppConfig::default().api.service_tokens.len(), 0);
        // Neither Debug nor the summary has a hash.
        let shown = format!("{config:?} {}", config.summary());
        assert!(!shown.contains(HASH_A) && !shown.contains("2c26"));
    }

    #[test]
    fn rejects_bad_service_tokens_without_quoting_them() {
        let short = &HASH_A[..63];
        for bad in [
            "queue".to_string(),
            format!(":{HASH_A}"),
            format!("Queue:{HASH_A}"),
            format!("a b:{HASH_A}"),
            format!("{}:{HASH_A}", "q".repeat(33)),
            format!("queue:{short}"),
            format!("queue:{}", "g".repeat(64)),
            format!("queue:{HASH_A},queue:{HASH_B}"),
            format!("a:{HASH_A},b:{HASH_A}"),
            format!("queue:{HASH_A},"),
        ] {
            let err = AppConfig::from_lookup(lookup(&[("SERVICE_TOKENS", &bad)])).unwrap_err();
            assert!(err.to_string().contains("SERVICE_TOKENS"), "{bad}: {err}");
            assert!(!err.to_string().contains(&HASH_A[..16]), "{bad}: {err}");
        }
    }

    #[test]
    fn cidr_matches_its_network_only() {
        let net = Cidr::parse("192.0.2.0/24").unwrap();
        assert!(net.contains("192.0.2.77".parse().unwrap()));
        assert!(!net.contains("192.0.3.1".parse().unwrap()));
        assert!(!net.contains("2001:db8::1".parse().unwrap()));
        assert!(
            Cidr::parse("0.0.0.0/0")
                .unwrap()
                .contains("8.8.8.8".parse().unwrap())
        );
        assert!(
            Cidr::parse("2001:db8::/32")
                .unwrap()
                .contains("2001:db8:5::1".parse().unwrap())
        );
        assert!(
            Cidr::parse("192.0.2.1")
                .unwrap()
                .contains("192.0.2.1".parse().unwrap())
        );
    }

    #[test]
    fn the_summary_does_not_show_the_contact() {
        let config =
            AppConfig::from_lookup(lookup(&[("TRADE_CONTACT", "private@example.test")])).unwrap();
        assert!(!config.summary().contains("private"));
    }
}
