use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::{Deserializer, Error as _};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use poe_trade_tracker_application::port::league_source::CurrentLeagues;
use poe_trade_tracker_application::port::rate_source::{RateError, RateSource};
use poe_trade_tracker_domain::{CurrencyId, RateTable, Realm};

use super::http::Fetcher;

/// Under the 2 requests a second the API allows, with room for other users of the IP.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(600);
/// A currency the source stopped updating must not set rates (an ended or unlisted league).
const MAX_DATA_AGE: Duration = Duration::from_hours(72);
/// Points are hourly, so a point much older than this means a gap in the data.
const MAX_HISTORY_GAP: Duration = Duration::from_hours(6);
const MAX_PAGES: u32 = 10;
/// How long a league's currency ids are reused by `at` before the listing is fetched again.
const ITEM_IDS_TTL: Duration = Duration::from_hours(1);

type ItemIds = Arc<HashMap<CurrencyId, u32>>;
type IdGates = Mutex<HashMap<(Realm, String), Arc<tokio::sync::Mutex<()>>>>;

/// `current` and `at` share one request spacing. `at` reuses the item ids that `current`
/// (the refresher) saw, so a backfill doesn't refetch the listing for every snapshot.
pub struct Poe2ScoutClient {
    fetcher: Fetcher,
    item_ids: Mutex<HashMap<(Realm, String), (Instant, ItemIds)>>,
    /// One listing fetch at a time per league for `item_ids`.
    id_gates: IdGates,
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
            item_ids: Mutex::new(HashMap::new()),
            id_gates: Mutex::new(HashMap::new()),
        })
    }

    async fn listing(&self, realm: Realm, league: &str) -> Result<Vec<CurrencyDto>, RateError> {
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
            if body.pages > MAX_PAGES {
                return Err(RateError::InvalidResponse(format!(
                    "{} pages of currencies, more than the {MAX_PAGES} read",
                    body.pages
                )));
            }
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
        self.remember_ids(realm, league, &all);
        Ok(all)
    }

    fn ids_guard(&self) -> std::sync::MutexGuard<'_, HashMap<(Realm, String), (Instant, ItemIds)>> {
        self.item_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn remember_ids(&self, realm: Realm, league: &str, listing: &[CurrencyDto]) {
        let ids: HashMap<_, _> = listing
            .iter()
            .filter_map(|c| Some((CurrencyId::new(c.api_id.as_deref()?)?, c.item_id)))
            .collect();
        self.ids_guard()
            .insert((realm, league.to_string()), (Instant::now(), Arc::new(ids)));
    }

    fn known_ids(&self, realm: Realm, league: &str) -> Option<ItemIds> {
        self.ids_guard()
            .get(&(realm, league.to_string()))
            .filter(|(at, _)| at.elapsed() < ITEM_IDS_TTL)
            .map(|(_, ids)| Arc::clone(ids))
    }

    async fn item_ids(&self, realm: Realm, league: &str) -> Result<ItemIds, RateError> {
        if let Some(ids) = self.known_ids(realm, league) {
            return Ok(ids);
        }
        let gate = Arc::clone(
            self.id_gates
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry((realm, league.to_string()))
                .or_default(),
        );
        let _held = gate.lock().await;
        // A caller ahead of us may have fetched it.
        if let Some(ids) = self.known_ids(realm, league) {
            return Ok(ids);
        }
        self.listing(realm, league).await?;
        Ok(self.known_ids(realm, league).unwrap_or_default())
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
        let listing = self.listing(realm, league).await?;
        current_table(&listing, realm, league, SystemTime::now())
    }

    async fn at(
        &self,
        realm: Realm,
        league: &str,
        currencies: &[CurrencyId],
        time: SystemTime,
    ) -> Result<Option<RateTable>, RateError> {
        let base = realm.base_currency();
        let ids = self.item_ids(realm, league).await?;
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
            let Some(item_id) = ids.get(&currency) else {
                continue;
            };
            let history: HistoryPage = match self
                .fetcher
                .get(
                    &[
                        api_realm(realm),
                        "Leagues",
                        league,
                        "Items",
                        &item_id.to_string(),
                        "History",
                    ],
                    &[
                        ("logCount", "1"),
                        ("endTime", &end_time),
                        ("referenceCurrency", base.as_str()),
                    ],
                )
                .await
            {
                Ok(history) => history,
                // The listing knew the currency but the history doesn't: no point.
                Err(RateError::UnknownLeague(_)) => continue,
                Err(error) => return Err(error),
            };
            let near = price_near(history, time);
            if let Some(price) = near {
                rates.push((currency, price));
            }
        }
        Ok(RateTable::new(&base, rates))
    }
}

#[async_trait]
impl CurrentLeagues for Poe2ScoutClient {
    async fn current_leagues(&self, realm: Realm) -> Result<Vec<String>, RateError> {
        let body: serde_json::Value = self
            .fetcher
            .get(&[api_realm(realm), "Leagues"], &[])
            .await?;
        Ok(current_names(&body))
    }
}

/// The rates of a league's currency listing, leaving out what has stopped updating.
fn current_table(
    listing: &[CurrencyDto],
    realm: Realm,
    league: &str,
    now: SystemTime,
) -> Result<RateTable, RateError> {
    let is_divine = |c: &CurrencyDto| c.api_id.as_deref() == Some(CurrencyId::divine().as_str());

    let divine = listing
        .iter()
        .find(|c| is_divine(c))
        .ok_or_else(|| RateError::InvalidResponse("no divine in the currency list".into()))?;
    if divine.price_logs.is_none() {
        return Err(RateError::InvalidResponse("PriceLogs is null".into()));
    }
    if !divine.updated_within(MAX_DATA_AGE, now) {
        return Err(RateError::Stale(format!(
            "{league}: no divine price in the last {MAX_DATA_AGE:?}"
        )));
    }
    // A currency whose own prices stopped is left out rather than trusted.
    RateTable::new(
        &realm.base_currency(),
        listing
            .iter()
            .filter(|c| c.updated_within(MAX_DATA_AGE, now))
            .filter_map(|c| Some((CurrencyId::new(c.api_id.as_deref()?)?, c.current_price?))),
    )
    .ok_or_else(|| RateError::InvalidResponse("no divine rate in the currency list".into()))
}

/// The price of the first usable history point if it is at or before `time` and not much
/// older.
fn price_near(history: HistoryPage, time: SystemTime) -> Option<f64> {
    history
        .price_history
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| serde_json::from_value::<HistoryPoint>(p).ok())
        .find_map(|p| Some((p.price, parse_time(&p.time)?)))
        .filter(|(_, t)| *t <= time && *t + MAX_HISTORY_GAP >= time)
        .map(|(price, _)| price)
}

/// The response's shape is unverified: an array (or an object holding one) of entries
/// with a name and an `IsCurrent` flag, in either case. Entries that don't fit are skipped.
fn current_names(body: &serde_json::Value) -> Vec<String> {
    let entries = body
        .as_array()
        .or_else(|| {
            ["Items", "items", "Leagues", "leagues"]
                .iter()
                .find_map(|k| body.get(k)?.as_array())
        })
        .map_or(&[][..], Vec::as_slice);
    let field = |entry: &serde_json::Value, names: &[&str]| {
        names.iter().find_map(|n| entry.get(n)).cloned()
    };
    entries
        .iter()
        .filter(|e| field(e, &["IsCurrent", "isCurrent"]).and_then(|v| v.as_bool()) == Some(true))
        .filter_map(|e| {
            field(e, &["Value", "value", "Name", "name", "LeagueName"])?
                .as_str()
                .map(str::to_string)
        })
        .collect()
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
    price_logs: Option<Vec<Option<PriceLog>>>,
}

impl CurrencyDto {
    fn updated_within(&self, age: Duration, now: SystemTime) -> bool {
        self.price_logs
            .iter()
            .flatten()
            .flatten()
            .filter_map(|log| parse_time(&log.time))
            .max()
            .is_some_and(|t| t + age >= now)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PriceLog {
    time: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HistoryPage {
    /// Points are parsed one by one, so a bad one doesn't hide the rest.
    #[serde(default)]
    price_history: Option<Vec<serde_json::Value>>,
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

#[cfg(any(test, feature = "fuzzing"))]
pub mod fuzzing {
    //! Entry point for the cargo-fuzz target `scout` (`fuzz/`), also run on stable.

    use std::time::{Duration, SystemTime};

    use poe_trade_tracker_domain::{CurrencyId, Realm};

    use super::{CategoryPage, CurrencyDto, HistoryPage, current_names, current_table, price_near};

    /// A Scout response of any of the three kinds the client reads: the first byte picks
    /// the currency listing, a price history or the league list.
    ///
    /// # Panics
    ///
    /// When an invariant breaks: that is the finding.
    pub fn scout(data: &[u8]) {
        let Some((&kind, body)) = data.split_first() else {
            return;
        };
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(body) else {
            return;
        };
        // Late 2026, so that seeds with real timestamps stay current.
        let now = SystemTime::UNIX_EPOCH + Duration::from_mins(29_965_000);
        match kind % 3 {
            0 => {
                let Ok(page) = serde_json::from_value::<CategoryPage>(body) else {
                    return;
                };
                let listing: Vec<CurrencyDto> = page
                    .items
                    .into_iter()
                    .filter_map(|item| serde_json::from_value(item).ok())
                    .collect();
                if let Ok(table) = current_table(&listing, Realm::Poe2, "Standard", now) {
                    assert!(table.base_per_divine().is_finite() && table.base_per_divine() > 0.0);
                    assert_eq!(
                        table.rate(&CurrencyId::divine()),
                        Some(table.base_per_divine())
                    );
                }
            }
            1 => {
                if let Ok(history) = serde_json::from_value::<HistoryPage>(body) {
                    let at = now - Duration::from_secs(u64::from(kind) * 60);
                    let _ = price_near(history, at);
                }
            }
            _ => {
                let names = current_names(&body);
                assert!(names.len() <= 100_000);
            }
        }
    }

    #[test]
    fn the_corpus_passes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/scout");
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{dir:?}: {e}")) {
            scout(&std::fs::read(entry.unwrap().path()).unwrap());
        }
    }
}

#[cfg(test)]
mod league_tests {
    use super::current_names;
    use serde_json::json;

    #[test]
    fn current_leagues_are_the_flagged_entries_in_either_shape() {
        let list = json!([
            {"Value": "Fate of the Vaal", "IsCurrent": true},
            {"Value": "Old", "IsCurrent": false},
            {"Value": "No flag"},
            {"nonsense": 1}
        ]);
        assert_eq!(current_names(&list), ["Fate of the Vaal"]);
        let wrapped = json!({"Items": [{"Name": "Dawn", "isCurrent": true}]});
        assert_eq!(current_names(&wrapped), ["Dawn"]);
        assert_eq!(current_names(&json!("odd")).len(), 0);
    }
}
