//! `GET /compare?ids=a,b,c`: two to five searches on one price axis.

use askama::Template;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_application::port::league_repo::LeagueRecord;
use poe_trade_tracker_application::port::search_repo::SearchRecord;
use poe_trade_tracker_domain::search::PUBLIC_ID_BYTES;

use super::common::{
    Cache, Choice, PageError, PagesState, Range, UnitChoice, Window, chart_points, hex, page,
    range_choices, realm_name, suffix_ids, switch_query, unit_choices,
};
use super::currency::icon;
use super::tiles::ItemView;
use crate::inbound::http::api::parse_id;
use crate::inbound::http::chart::{MAX_COMPARED, Series, Spec, compare};

#[derive(serde::Deserialize)]
pub struct Params {
    ids: Option<String>,
    range: Option<String>,
    unit: Option<String>,
}

struct Item {
    id: String,
    label: String,
    league: String,
    realm: &'static str,
    cheapest: Option<ItemView>,
}

#[derive(Template)]
#[template(path = "pages/compare.html")]
struct ComparePage {
    wide: String,
    narrow: String,
    ranges: Vec<Choice>,
    units: Vec<Choice>,
    mixed: bool,
    items: Vec<Item>,
}

pub async fn compare_page(
    State(state): State<PagesState>,
    headers: HeaderMap,
    Query(params): Query<Params>,
) -> Result<Response, PageError> {
    let range = Range::parse(params.range.as_deref())?;
    let mut choice = UnitChoice::parse(params.unit.as_deref())?;
    let ids = parse_ids(params.ids.as_deref().unwrap_or(""))?;
    let records = find_all(&state, &ids).await?;
    // Exalted and chaos are different currencies: only the divine is common.
    let mixed = records.iter().any(|r| r.realm != records[0].realm);
    if mixed {
        choice = UnitChoice::Divine;
    }

    let now = state.clock.now();
    let league = span_of_leagues(&state, &records).await?;
    let window = Window::new(range, now, league.as_ref());
    let search_ids: Vec<_> = records.iter().map(|r| r.id).collect();
    let (history, latest) = tokio::join!(
        state
            .snapshots
            .history_many(&search_ids, window.from, window.to, window.resolution),
        state.snapshots.latest_many(&search_ids),
    );
    let history = history?;
    // The items are decoration: the chart stands without them.
    let latest = latest.unwrap_or_else(|error| {
        tracing::warn!(%error, "compare: no cheapest items");
        std::collections::HashMap::default()
    });

    let histories: Vec<&[_]> = records
        .iter()
        .map(|r| history.get(&r.id).map_or(&[][..], Vec::as_slice))
        .collect();
    let unit = choice.for_series(histories.iter().copied());
    let series: Vec<Series> = records
        .iter()
        .map(|r| Series {
            label: legend(r, &records),
            points: chart_points(history.get(&r.id).map_or(&[][..], Vec::as_slice), unit),
        })
        .collect();
    let label = unit.label(records[0].realm);
    let axis_icon = icon(records[0].realm, label);
    let time = window.chart_range();
    let wide = Spec {
        unit: label,
        icon: axis_icon.as_deref(),
        range: time,
        width: 720,
        height: 300,
        supply: false,
        max_points: 120,
    };
    let narrow = Spec {
        icon: axis_icon.as_deref(),
        ..Spec::compact(label, time)
    };

    let joined = ids.iter().map(|id| hex(id)).collect::<Vec<_>>().join(",");
    let href = |range: Range, unit: UnitChoice| {
        format!("/compare?ids={joined}&{}", switch_query(range, unit))
    };
    let ranges = range_choices(range, |r| href(r, choice));
    let units = unit_choices(choice, |u| href(range, u));
    let body = ComparePage {
        wide: compare(&series, &wide),
        narrow: suffix_ids(&compare(&series, &narrow), "-n"),
        ranges,
        units,
        mixed,
        items: records
            .iter()
            .map(|r| Item {
                id: hex(&r.public_id),
                label: r.label.clone(),
                league: r.league.to_string(),
                realm: realm_name(r.realm),
                cheapest: latest.get(&r.id).and_then(ItemView::of),
            })
            .collect(),
    };
    page(&headers, &body, Cache::Short)
}

fn parse_ids(text: &str) -> Result<Vec<[u8; PUBLIC_ID_BYTES]>, PageError> {
    let mut ids = Vec::new();
    for part in text.split(',') {
        let id = parse_id(part).map_err(|_| {
            PageError::BadRequest("ids are 32 hex characters, comma separated".into())
        })?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if !(2..=MAX_COMPARED).contains(&ids.len()) {
        return Err(PageError::BadRequest(format!(
            "Pick two to {MAX_COMPARED} different searches to compare."
        )));
    }
    Ok(ids)
}

async fn find_all(
    state: &PagesState,
    ids: &[[u8; PUBLIC_ID_BYTES]],
) -> Result<Vec<SearchRecord>, PageError> {
    let mut records = Vec::with_capacity(ids.len());
    for id in ids {
        let record = state
            .searches
            .find(id)
            .await?
            .ok_or(PageError::NotFound("One of these searches isn't tracked."))?;
        records.push(record);
    }
    Ok(records)
}

/// Two searches can have the same derived label; the league tells them apart.
fn legend(record: &SearchRecord, all: &[SearchRecord]) -> String {
    let twins = all.iter().filter(|r| r.label == record.label).count() > 1;
    if twins {
        format!("{} ({})", record.label, record.league)
    } else {
        record.label.clone()
    }
}

/// The span of every league compared, so `range=league` covers all the series: from the
/// earliest start to the latest end (none while any of them still runs).
async fn span_of_leagues(
    state: &PagesState,
    records: &[SearchRecord],
) -> Result<Option<LeagueRecord>, PageError> {
    let mut span: Option<LeagueRecord> = None;
    for record in records {
        let Some(found) = state.leagues.find(record.realm, &record.league).await? else {
            continue;
        };
        span = Some(match span {
            None => found,
            Some(mut acc) => {
                acc.first_seen = acc.first_seen.min(found.first_seen);
                acc.ended_at = acc.ended_at.zip(found.ended_at).map(|(a, b)| a.max(b));
                acc
            }
        });
    }
    Ok(span)
}
