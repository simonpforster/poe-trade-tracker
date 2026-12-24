//! Tiles: a search as a sparkline, its latest median and its change. The watch list
//! fetches them as an HTML fragment; the browse page renders the same ones.

use askama::Template;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_application::port::search_repo::{SearchId, SearchRecord};
use poe_trade_tracker_application::port::snapshot_repo::LatestSnapshot;
use poe_trade_tracker_domain::search::PUBLIC_ID_BYTES;
use poe_trade_tracker_domain::snapshot::{Outcome, Resolution};
use poe_trade_tracker_domain::state::SearchState;

use super::common::{
    Cache, DAY, MAX_TILES, PageError, PagesState, Unit, UnitChoice, chart_points, hex, page,
    realm_name,
};
use super::currency::Money;
use crate::inbound::http::api::parse_id;
use crate::inbound::http::chart::{Point, Series, Spec, TimeRange, change_pct, sparkline};

/// Tiles above the fold on a phone, whose icons are not deferred.
const EAGER_TILES: usize = 4;
const SPARK_SPAN: i64 = 7 * DAY;

/// The cheapest listing's item: its name, and its icon when it has one.
pub struct ItemView {
    pub name: String,
    pub icon: Option<String>,
}

impl ItemView {
    pub fn of(latest: &LatestSnapshot) -> Option<Self> {
        let item = latest.cheapest.and(latest.cheapest_item.as_ref())?;
        Some(Self {
            name: item
                .name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| item.type_line.clone()),
            icon: item.icon.clone(),
        })
    }
}

pub struct TileView {
    pub id: String,
    pub known: bool,
    pub label: String,
    pub realm: &'static str,
    pub league: String,
    pub state: &'static str,
    pub spark: String,
    pub item: Option<ItemView>,
    /// Icons of the first tiles load at once, the rest when scrolled to.
    pub lazy: bool,
    pub price: Option<Money>,
    /// Why there is no price, when there isn't one.
    pub note: &'static str,
    pub change: String,
    pub direction: &'static str,
}

impl TileView {
    fn unknown(id: &[u8; PUBLIC_ID_BYTES]) -> Self {
        Self {
            id: hex(id),
            known: false,
            label: "Unknown search".into(),
            realm: "",
            league: String::new(),
            state: "",
            spark: String::new(),
            item: None,
            lazy: true,
            price: None,
            note: "",
            change: String::new(),
            direction: "",
        }
    }
}

fn change_text(points: &[Point]) -> (String, &'static str) {
    let Some(change) = change_pct(points, DAY).or_else(|| change_pct(points, 7 * DAY)) else {
        return (String::new(), "");
    };
    if change.pct.abs() < 0.05 {
        return (format!("unchanged in {}", change.label()), "flat");
    }
    let (arrow, direction) = if change.pct > 0.0 {
        ("▲", "up")
    } else {
        ("▼", "down")
    };
    let digits = usize::from(change.pct.abs() < 1.0);
    (
        format!(
            "{arrow} {:.digits$}% in {}",
            change.pct.abs(),
            change.label()
        ),
        direction,
    )
}

fn note(state: SearchState, latest: Option<&LatestSnapshot>) -> &'static str {
    match latest.map(|l| l.outcome) {
        Some(Outcome::NoListings) => "none listed",
        Some(Outcome::NoRates) => "no rates yet",
        Some(Outcome::Expired) => "expired",
        Some(Outcome::Priced) if latest.is_some_and(|l| l.median.is_none()) => "no price yet",
        Some(Outcome::Priced) => "",
        None if state == SearchState::Pending => "waiting for a price",
        None => "no price yet",
    }
}

/// Tiles for `records`, in order; an `Err` is an id nobody tracks.
pub async fn build(
    state: &PagesState,
    records: &[Result<SearchRecord, [u8; PUBLIC_ID_BYTES]>],
) -> Result<Vec<TileView>, PageError> {
    let ids: Vec<SearchId> = records
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|r| r.id))
        .collect();
    let now = state.clock.now();
    let size = Resolution::Hours6.seconds();
    let to = now.div_euclid(size) * size + size;
    let from = to - SPARK_SPAN;
    let range = TimeRange { from, to };
    let (latest, history) = tokio::try_join!(
        state.snapshots.latest_many(&ids),
        state
            .snapshots
            .history_many(&ids, from, to, Resolution::Hours6),
    )?;
    let empty = Vec::new();
    Ok(records
        .iter()
        .enumerate()
        .map(|(n, entry)| match entry {
            Err(id) => TileView::unknown(id),
            Ok(record) => {
                let history = history.get(&record.id).unwrap_or(&empty);
                let unit = UnitChoice::Auto.for_series([history.as_slice()]);
                let points = chart_points(history, unit);
                let latest = latest.get(&record.id);
                let spec = Spec {
                    unit: unit.label(record.realm),
                    icon: None,
                    range,
                    width: 96,
                    height: 28,
                    supply: false,
                    max_points: 28,
                };
                let series = Series {
                    label: String::new(),
                    points,
                };
                let (change, direction) = change_text(&series.points);
                TileView {
                    id: hex(&record.public_id),
                    known: true,
                    label: record.label.clone(),
                    realm: realm_name(record.realm),
                    league: record.league.to_string(),
                    state: record.state.as_str(),
                    spark: sparkline(&series, &spec),
                    item: latest.and_then(ItemView::of),
                    lazy: n >= EAGER_TILES,
                    price: latest
                        .filter(|l| l.outcome == Outcome::Priced && l.median.is_some())
                        .map(|l| {
                            // The newest snapshot may lack the rate the series was converted by.
                            let unit = if l.base_per_divine.is_some() {
                                unit
                            } else {
                                Unit::Base
                            };
                            Money::in_unit(unit, record.realm, l.median, l.base_per_divine)
                        }),
                    note: note(record.state, latest),
                    change,
                    direction,
                }
            }
        })
        .collect())
}

#[derive(Template)]
#[template(path = "pages/tiles_fragment.html")]
struct Fragment {
    tiles: Vec<TileView>,
    tools: bool,
}

#[derive(serde::Deserialize)]
pub struct Params {
    ids: Option<String>,
}

/// `GET /fragments/tiles?ids=a,b,c`: the watch list's tiles, in the order asked.
/// Not a view of any of them: a batch could inflate demand (ADR 0003).
pub async fn fragment(
    State(state): State<PagesState>,
    headers: HeaderMap,
    Query(params): Query<Params>,
) -> Result<Response, PageError> {
    let mut ids: Vec<[u8; PUBLIC_ID_BYTES]> = Vec::new();
    for text in params.ids.as_deref().unwrap_or("").split(',') {
        if text.is_empty() {
            continue;
        }
        // A stale entry in the visitor's list must not block the others.
        let Ok(id) = parse_id(text) else {
            continue;
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.len() > MAX_TILES {
        return Err(PageError::BadRequest(format!(
            "at most {MAX_TILES} searches at a time"
        )));
    }
    let mut records = Vec::new();
    for id in ids {
        records.push(state.searches.find(&id).await?.ok_or(id));
    }
    let tiles = build(&state, &records).await?;
    page(&headers, &Fragment { tiles, tools: true }, Cache::Short)
}
