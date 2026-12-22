//! `PoE2` Scout client (<https://api.poe2scout.com>, spec at `/openapi/v1.json`).
//!
//! It serves both games: the API realm is `poe2` for `PoE2` and `pc` for `PoE1` on PC.
//! Prices are in the league's base currency (exalted, or chaos on `PoE1`).

use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::{Deserializer, Error as _};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

use super::http::Fetcher;

/// Stays inside the 2 requests a second the API allows.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
/// A league the source stopped updating must not set rates (an ended or unlisted one).
const MAX_DATA_AGE: Duration = Duration::from_hours(72);
/// Points are hourly, so a point much older than this means a gap in the data.
const MAX_HISTORY_GAP: Duration = Duration::from_hours(6);
const MAX_PAGES: u32 = 10;

pub struct Poe2ScoutClient {
    fetcher: Fetcher,
}

impl Poe2ScoutClient {
    /// # Errors
    ///
    /// Returns [`RateError::Unavailable`] when the URL or the HTTP client is invalid.
    pub fn new(base_url: &str) -> Result<Self, RateError> {
        Self::with_interval(base_url, MIN_REQUEST_INTERVAL)
    }

    /// # Errors
    ///
    /// As [`Self::new`].
    pub fn with_interval(base_url: &str, min_interval: Duration) -> Result<Self, RateError> {
        Ok(Self {
            fetcher: Fetcher::new(base_url, min_interval)?,
        })
    }

    async fn currencies(&self, realm: Realm, league: &str) -> Result<Vec<CurrencyDto>, RateError> {
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let page_number = page.to_string();
            let body: CategoryPage = self
                .fetcher
                .get(
                    &[
                        api_realm(realm),
                        "Leagues",
                        league,
                        "Currencies",
                        "ByCategory",
                    ],
                    &[
                        ("category", "currency"),
                        ("perPage", "100"),
                        // The API only accepts 7 or 8.
                        ("dataPoints", "7"),
                        ("page", &page_number),
                    ],
                )
                .await?;
            // One malformed currency must not cost the league its rates.
            all.extend(
                body.items
                    .into_iter()
                    .filter_map(|item| serde_json::from_value::<CurrencyDto>(item).ok()),
            );
            if page >= body.pages {
                break;
            }
        }
        Ok(all)
    }
}

fn api_realm(realm: Realm) -> &'static str {
    match realm {
        Realm::Poe1 => "pc",
        Realm::Poe2 => "poe2",
    }
}

#[async_trait]
impl RateSource for Poe2ScoutClient {
    async fn current(&self, realm: Realm, league: &str) -> Result<RateTable, RateError> {
        let currencies = self.currencies(realm, league).await?;
        let divine_updated = currencies
            .iter()
            .filter(|c| c.api_id.as_deref() == Some(CurrencyId::divine().as_str()))
            .flat_map(|c| c.price_logs.iter().flatten())
            .filter_map(|log| parse_time(&log.time))
            .max();
        match divine_updated {
            Some(t) if t + MAX_DATA_AGE >= SystemTime::now() => {}
            Some(t) => {
                return Err(RateError::Stale(format!(
                    "{league}: newest divine price is from {}",
                    OffsetDateTime::from(t)
                )));
            }
            None => {
                return Err(RateError::Stale(format!(
                    "{league}: no recent divine price"
                )));
            }
        }
        let base = realm.base_currency();
        RateTable::new(
            &base,
            currencies
                .into_iter()
                .filter_map(|c| Some((CurrencyId::new(c.api_id.as_deref()?)?, c.current_price?))),
        )
        .ok_or_else(|| RateError::InvalidResponse("no divine rate in the currency list".into()))
    }

    async fn at(
        &self,
        realm: Realm,
        league: &str,
        currencies: &[CurrencyId],
        time: SystemTime,
    ) -> Result<Option<RateTable>, RateError> {
        let base = realm.base_currency();
        let listing = self.currencies(realm, league).await?;
        let end_time = OffsetDateTime::from(time)
            .format(&Rfc3339)
            .map_err(|e| RateError::Unavailable(e.to_string()))?;

        let mut wanted = vec![CurrencyId::divine()];
        for currency in currencies {
            if *currency != base && !wanted.contains(currency) {
                wanted.push(currency.clone());
            }
        }

        let mut rates = Vec::new();
        for currency in wanted {
            let Some(item) = listing
                .iter()
                .find(|c| c.api_id.as_deref() == Some(currency.as_str()))
            else {
                continue;
            };
            let history: HistoryPage = self
                .fetcher
                .get(
                    &[
                        api_realm(realm),
                        "Leagues",
                        league,
                        "Items",
                        &item.item_id.to_string(),
                        "History",
                    ],
                    &[
                        ("logCount", "1"),
                        ("endTime", &end_time),
                        ("referenceCurrency", base.as_str()),
                    ],
                )
                .await?;
            let near = history.price_history.first().filter(|p| {
                parse_time(&p.time).is_some_and(|t| t + MAX_HISTORY_GAP >= time && t <= time)
            });
            if let Some(point) = near {
                rates.push((currency, point.price));
            }
        }
        Ok(RateTable::new(&base, rates))
    }
}

fn parse_time(s: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(s, &Rfc3339)
        .ok()
        .map(SystemTime::from)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CategoryPage {
    #[serde(default = "one")]
    pages: u32,
    items: Vec<serde_json::Value>,
}

fn one() -> u32 {
    1
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CurrencyDto {
    api_id: Option<String>,
    item_id: u32,
    #[serde(default, deserialize_with = "lenient_f64")]
    current_price: Option<f64>,
    /// Entries are `null` in leagues the source no longer updates.
    #[serde(default)]
    price_logs: Vec<Option<PriceLog>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PriceLog {
    time: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HistoryPage {
    price_history: Vec<HistoryPoint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HistoryPoint {
    #[serde(deserialize_with = "required_f64")]
    price: f64,
    time: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NumberOrString {
    Number(f64),
    Text(String),
}

/// The spec allows numbers to arrive as strings.
fn lenient_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    match Option::<NumberOrString>::deserialize(d)? {
        None => Ok(None),
        Some(NumberOrString::Number(n)) => Ok(Some(n)),
        Some(NumberOrString::Text(s)) => s.trim().parse().map(Some).map_err(D::Error::custom),
    }
}

fn required_f64<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    lenient_f64(d)?.ok_or_else(|| D::Error::custom("missing number"))
}
