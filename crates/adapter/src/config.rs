use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

/// Every setting [`AppConfig::from_lookup`] reads, with its default.
pub const SETTINGS: &[(&str, &str)] = &[
    ("DATABASE_PATH", "data/poe-trade-tracker.db"),
    ("HOST", "127.0.0.1"),
    ("PORT", "8080"),
];

/// Read outside [`AppConfig`], by the log filter.
pub const READ_ELSEWHERE: &[&str] = &["RUST_LOG"];

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub bind: SocketAddr,
    /// The SQLite file, created when missing.
    pub database_path: PathBuf,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8080)),
            database_path: "data/poe-trade-tracker.db".into(),
        }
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
        let mut config = Self::default();
        let mut problems = Vec::new();

        let host = get("HOST").unwrap_or_else(|| "127.0.0.1".into());
        let port = match get("PORT") {
            None => 8080,
            Some(v) => v.trim().parse::<u16>().unwrap_or_else(|_| {
                problems.push(format!("PORT must be a number from 0 to 65535, got {v:?}"));
                8080
            }),
        };
        match host.trim().parse::<IpAddr>() {
            Ok(ip) => config.bind = SocketAddr::new(ip, port),
            Err(_) => problems.push(format!("HOST must be an IP address, got {host:?}")),
        }
        if let Some(path) = get("DATABASE_PATH") {
            config.database_path = path.into();
        }

        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError(problems))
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
        assert_eq!(config.bind.to_string(), "127.0.0.1:8080");
        assert_eq!(
            config.database_path,
            PathBuf::from("data/poe-trade-tracker.db")
        );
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
        assert_eq!(
            config.database_path,
            PathBuf::from("data/poe-trade-tracker.db")
        );
    }

    #[test]
    fn reports_every_invalid_setting() {
        let err = AppConfig::from_lookup(lookup(&[("HOST", "nope"), ("PORT", "x")])).unwrap_err();
        assert_eq!(err.problems().len(), 2);
    }
}
