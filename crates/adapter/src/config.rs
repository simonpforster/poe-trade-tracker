use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Every setting [`AppConfig::from_lookup`] reads, with its default.
pub const SETTINGS: &[(&str, &str)] = &[
    ("DATABASE_PATH", "data/poe-trade-tracker.db"),
    ("HOST", "127.0.0.1"),
    ("PORT", "8080"),
    ("POE2SCOUT_URL", "https://api.poe2scout.com"),
    ("RATES_REFRESH_SECS", "900"),
];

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
}

impl Default for AppConfig {
    fn default() -> Self {
        Self::from_lookup(|_| None).expect("the defaults in SETTINGS are valid")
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

        match (ip, port, refresh) {
            (Some(ip), Some(port), Some(refresh)) if problems.is_empty() => Ok(Self {
                bind: SocketAddr::new(ip, port),
                database_path: value("DATABASE_PATH").into(),
                poe2scout_url: scout_url.trim().to_string(),
                rates_refresh: Duration::from_secs(refresh),
            }),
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
            "bind={} database={}",
            self.bind,
            self.database_path.display()
        )
    }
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
        let [(_, db), (_, host), (_, port), (_, scout), (_, refresh)] = SETTINGS else {
            panic!("update this test with SETTINGS")
        };
        assert_eq!(config.bind.to_string(), format!("{host}:{port}"));
        assert_eq!(config.database_path, PathBuf::from(db));
        assert_eq!(config.poe2scout_url, *scout);
        assert_eq!(config.rates_refresh.as_secs().to_string(), *refresh);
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
}
