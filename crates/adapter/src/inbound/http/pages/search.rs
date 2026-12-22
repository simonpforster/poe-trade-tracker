//! `GET /s/{id}`: one search's chart, latest listings and where it came from.

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_application::port::snapshot_repo::StoredListing;
use poe_trade_tracker_domain::snapshot::Outcome;

use super::common::{
    Cache, Choice, Client, PageError, PagesState, Range, Unit, Window, ago, chart_points,
    count_view, hex, page, range_choices, realm_name, state_note, suffix_ids, unit_choices,
};
use super::links::trade_url;
use crate::inbound::http::api::parse_id;
use crate::inbound::http::chart::{Series, Spec, describe, line, price};

/// A query longer than this is not shown inline.
const MAX_INLINE_QUERY: usize = 2_000;

#[derive(serde::Deserialize)]
pub struct Params {
    range: Option<String>,
    unit: Option<String>,
}

struct Row {
    rank: u32,
    listed: String,
    currency: String,
    converted: String,
    listed_at: String,
}

struct Latest {
    median: String,
    cheapest: String,
    total: u32,
    updated: String,
    note: &'static str,
}

#[derive(Template)]
#[template(path = "pages/search.html")]
struct SearchPage {
    id: String,
    label: String,
    realm: &'static str,
    league: String,
    state: &'static str,
    state_note: &'static str,
    unit: &'static str,
    ranges: Vec<Choice>,
    units: Vec<Choice>,
    wide: String,
    narrow: String,
    alt: String,
    latest: Option<Latest>,
    rows: Vec<Row>,
    trade_url: Option<String>,
    query: Option<String>,
}

fn latest_view(
    now: i64,
    unit: Unit,
    latest: &poe_trade_tracker_application::port::snapshot_repo::LatestSnapshot,
) -> Latest {
    let show = |v: Option<f64>| {
        unit.convert(v, latest.base_per_divine)
            .map_or_else(|| "–".to_owned(), price)
    };
    let note = match latest.outcome {
        Outcome::Priced => "",
        Outcome::NoListings => "Nothing is listed right now.",
        Outcome::NoRates => "No currency rates were available for this snapshot.",
        Outcome::Expired => "The trade site no longer accepts this search.",
    };
    Latest {
        median: show(latest.median),
        cheapest: show(latest.cheapest),
        total: latest.total,
        updated: ago(now, latest.taken_at),
        note,
    }
}

fn row(now: i64, unit: Unit, per_divine: Option<f64>, l: &StoredListing) -> Row {
    let converted = unit
        .convert(l.rate.map(|rate| l.amount * rate), per_divine)
        .map_or_else(|| "–".to_owned(), price);
    Row {
        rank: l.rank,
        listed: price(l.amount),
        currency: l.currency.clone(),
        converted,
        listed_at: l.listed_at.map_or_else(String::new, |t| ago(now, t)),
    }
}

pub async fn search(
    State(state): State<PagesState>,
    Client(client): Client,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> Result<Response, PageError> {
    let range = Range::parse(params.range.as_deref())?;
    let unit = Unit::parse(params.unit.as_deref())?;
    let public = parse_id(&id).map_err(|_| PageError::NotFound("No search has this id."))?;
    let record = state
        .searches
        .find(&public)
        .await?
        .ok_or(PageError::NotFound("No search has this id."))?;
    count_view(&state, &record, client);

    let now = state.clock.now();
    let league = state.leagues.find(record.realm, &record.league).await?;
    let window = Window::new(range, now, league.as_ref());
    let ids = [record.id];
    let (history, mut latest, listings) = tokio::try_join!(
        state
            .snapshots
            .history(record.id, window.from, window.to, window.resolution),
        state.snapshots.latest_many(&ids),
        state.snapshots.latest_listings(record.id),
    )?;
    let latest = latest.remove(&record.id);

    let label = unit.label(record.realm);
    let series = Series {
        label: record.label.clone(),
        points: chart_points(&history, unit),
    };
    let time = window.chart_range();
    let wide = Spec {
        unit: label,
        range: time,
        width: 720,
        height: 280,
        supply: true,
        max_points: 120,
    };
    let narrow = Spec::compact(label, time);
    let per_divine = latest.as_ref().and_then(|l| l.base_per_divine);
    let hex_id = hex(&record.public_id);
    let link = |range: Range, unit: Unit| {
        format!("/s/{hex_id}?range={}&unit={}", range.param(), unit.param())
    };
    let ranges = range_choices(range, |r| link(r, unit));
    let units = unit_choices(unit, |u| link(range, u));

    let query = (record.query.len() <= MAX_INLINE_QUERY).then(|| record.query.clone());
    let body = SearchPage {
        label: record.label.clone(),
        realm: realm_name(record.realm),
        league: record.league.to_string(),
        state: record.state.as_str(),
        state_note: state_note(record.state),
        unit: label,
        ranges,
        units,
        wide: line(&series, &wide),
        narrow: suffix_ids(&line(&series, &narrow), "-n"),
        alt: describe(&series.points, label, time),
        latest: latest.as_ref().map(|l| latest_view(now, unit, l)),
        rows: listings
            .iter()
            .map(|l| row(now, unit, per_divine, l))
            .collect(),
        trade_url: trade_url(record.realm, record.league.as_str(), &record.query),
        query,
        id: hex_id.clone(),
    };
    page(&headers, &body, Cache::Short)
}
