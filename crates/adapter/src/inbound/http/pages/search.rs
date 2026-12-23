//! `GET /s/{id}`: one search's chart, latest listings and where it came from.

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_application::port::snapshot_repo::StoredListing;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::snapshot::Outcome;

use super::common::{
    Cache, Choice, Client, PageError, PagesState, Range, Unit, UnitChoice, Window, ago,
    chart_points, hex, page, range_choices, realm_name, state_note, suffix_ids, switch_query,
    unit_choices,
};
use super::currency::{Money, icon};
use super::links::trade_url;
use crate::inbound::http::api::parse_id;
use crate::inbound::http::chart::{Series, Spec, describe, line};

/// A query longer than this is not shown inline.
const MAX_INLINE_QUERY: usize = 2_000;

#[derive(serde::Deserialize)]
pub struct Params {
    range: Option<String>,
    unit: Option<String>,
}

struct Row {
    rank: u32,
    listed: Money,
    converted: Money,
    listed_at: String,
}

struct Latest {
    median: Money,
    cheapest: Money,
    total: u32,
    updated: String,
    note: &'static str,
    /// The cheapest listing's item: its name (or type) and icon.
    item: Option<(String, Option<String>)>,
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
    worth_name: &'static str,
    worth_icon: Option<String>,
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
    choice: UnitChoice,
    realm: Realm,
    latest: &poe_trade_tracker_application::port::snapshot_repo::LatestSnapshot,
) -> Latest {
    // The median and the cheapest are read side by side: one unit, the median's.
    let unit = choice.for_amount(latest.median, latest.base_per_divine);
    let show = |v: Option<f64>| Money::in_unit(unit, realm, v, latest.base_per_divine);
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
        item: latest
            .cheapest
            .and(latest.cheapest_item.as_ref())
            .map(|item| {
                (
                    item.name.clone().unwrap_or_else(|| item.type_line.clone()),
                    item.icon.clone(),
                )
            }),
    }
}

fn row(now: i64, unit: Unit, realm: Realm, per_divine: Option<f64>, l: &StoredListing) -> Row {
    let base = l.rate.map(|rate| l.amount * rate);
    Row {
        rank: l.rank,
        listed: Money::listed(realm, l.amount, &l.currency),
        converted: Money::in_unit(unit, realm, base, per_divine),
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
    let choice = UnitChoice::parse(params.unit.as_deref())?;
    let public = parse_id(&id).map_err(|_| PageError::NotFound("No search has this id."))?;
    let record = state
        .searches
        .find(&public)
        .await?
        .ok_or(PageError::NotFound("No search has this id."))?;
    state.count_view(&record, client);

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

    let unit = choice.for_series([history.as_slice()]);
    let label = unit.label(record.realm);
    let axis_icon = icon(record.realm, label);
    let series = Series {
        label: record.label.clone(),
        points: chart_points(&history, unit),
    };
    let time = window.chart_range();
    let wide = Spec {
        unit: label,
        icon: axis_icon.as_deref(),
        range: time,
        width: 720,
        height: 280,
        supply: true,
        max_points: 120,
    };
    let narrow = Spec {
        icon: axis_icon.as_deref(),
        ..Spec::compact(label, time)
    };
    let per_divine = latest.as_ref().and_then(|l| l.base_per_divine);
    // The listings share the Latest line's unit, so the column doesn't switch currencies.
    let worth = latest.as_ref().map_or(Unit::Base, |l| {
        choice.for_amount(l.median, l.base_per_divine)
    });
    let worth_name = worth.label(record.realm);
    let hex_id = hex(&record.public_id);
    let link =
        |range: Range, unit: UnitChoice| format!("/s/{hex_id}?{}", switch_query(range, unit));
    let ranges = range_choices(range, |r| link(r, choice));
    let units = unit_choices(choice, |u| link(range, u));

    let query = (record.query.len() <= MAX_INLINE_QUERY).then(|| record.query.clone());
    let body = SearchPage {
        label: record.label.clone(),
        realm: realm_name(record.realm),
        league: record.league.to_string(),
        state: record.state.as_str(),
        state_note: state_note(record.state),
        worth_name,
        worth_icon: icon(record.realm, worth_name),
        ranges,
        units,
        wide: line(&series, &wide),
        narrow: suffix_ids(&line(&series, &narrow), "-n"),
        alt: describe(&series.points, label, time),
        latest: latest
            .as_ref()
            .map(|l| latest_view(now, choice, record.realm, l)),
        rows: listings
            .iter()
            .map(|l| row(now, worth, record.realm, per_divine, l))
            .collect(),
        trade_url: trade_url(record.realm, record.league.as_str(), &record.query),
        query,
        id: hex_id.clone(),
    };
    page(&headers, &body, Cache::Short)
}
