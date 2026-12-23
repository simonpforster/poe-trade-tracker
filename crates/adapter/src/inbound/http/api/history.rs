//! Chart data for one search, and the latest price of many.

use std::collections::HashSet;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use utoipa::IntoParams;

use poe_trade_tracker_application::port::search_repo::{SearchId, SearchRecord};
use poe_trade_tracker_application::port::snapshot_repo::MAX_BATCH;
use poe_trade_tracker_domain::snapshot::Resolution;

use super::ApiState;
use super::cache::{self, Cache};
use super::dto::{
    self, History, HistoryPoint, LatestItem, LatestMany, ResolutionName, SparkPoint, Unit,
};
use super::error::{ApiError, Problem};
use super::extract::{P, Params, Q, parse_id};
use super::searches::find;

const DAY: i64 = 86_400;
/// A `no_rates` snapshot is final after this long (ADR 0002), so a range that ended earlier can't change.
const FILL_WINDOW: i64 = 7 * DAY;
/// The most buckets one read returns.
const MAX_POINTS: i64 = 1_500;
/// Buckets when `from` is left out.
const DEFAULT_POINTS: i64 = 200;
const MAX_SPARK: u32 = 48;
/// The most hourly buckets one `latest` request reads in all.
const MAX_SPARK_POINTS: usize = 1_200;

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct HistoryParams {
    /// Start of the range, unix seconds, a multiple of the bucket size. Default: 200 buckets before `to`.
    from: Option<i64>,
    /// End of the range (exclusive), unix seconds, a multiple of the bucket size. Default: the end of the current bucket.
    to: Option<i64>,
    /// The bucket size. Default `1h`.
    resolution: Option<ResolutionName>,
    /// The unit of the prices. Default `base`.
    #[serde(default)]
    unit: Unit,
}

impl Params for HistoryParams {
    const NAMES: &'static str = "from, to, resolution, unit";
}

/// The price history of a search, bucketed.
///
/// A closed range (both `from` and `to` given, `to` in the past) is served `immutable` once
/// nothing in it can still be repriced: when it ended over 7 days ago, or its league is archived.
/// Any other range is cached for a minute.
#[utoipa::path(
    get,
    path = "/api/v1/searches/{id}/history",
    operation_id = "get_history",
    tag = "searches",
    params(("id" = String, Path, description = "32 lowercase hex characters"), HistoryParams),
    responses(
        (status = 200, description = "Buckets, oldest first. Buckets with nothing priced are gaps, marked by `outcome`.", body = History, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "How long the answer may be reused: a minute for recent data, five for leagues, immutable for closed history ranges."))),
        (status = 400, description = "Not a search id, or a bad range or parameter.", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "Not tracked.", body = Problem, content_type = "application/problem+json"),
        (status = 304, description = "Not modified: If-None-Match matched the ETag. No body."),
        (status = 429, description = "Over the request rate limit of the CDN in front of the service, which sets Retry-After.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn history(
    State(state): State<ApiState>,
    headers: HeaderMap,
    P(id): P<String>,
    Q(params): Q<HistoryParams>,
) -> Result<Response, ApiError> {
    let record = find(&state, &id).await?;
    let resolution = Resolution::from(params.resolution.unwrap_or(ResolutionName::Hour1));
    let size = resolution.seconds();
    let now = state.clock.now();
    let (from, to) = bucket_range(&params, size, now)?;

    let points = state
        .snapshots
        .history(record.id, from, to, resolution)
        .await?;
    let body = History {
        id: dto::hex(&record.public_id),
        currency: params.unit.currency(record.realm),
        unit: params.unit.into(),
        resolution: params.resolution.unwrap_or(ResolutionName::Hour1),
        from,
        to,
        points: points
            .iter()
            .map(|p| HistoryPoint {
                t: p.t,
                median: params.unit.convert(p.median, p.base_per_divine),
                low: params.unit.convert(p.low, p.base_per_divine),
                high: params.unit.convert(p.high, p.base_per_divine),
                total: p.total,
                outcome: p.outcome.into(),
            })
            .collect(),
    };

    let closed = params.from.is_some() && params.to.is_some() && to <= now;
    let cache = if closed && (to <= now - FILL_WINDOW || archived(&state, &record).await?) {
        Cache::Immutable
    } else {
        Cache::Short
    };
    cache::json(&headers, StatusCode::OK, &body, cache)
}

/// The range asked for, checked, or the default one ending with the current bucket.
fn bucket_range(params: &HistoryParams, size: i64, now: i64) -> Result<(i64, i64), ApiError> {
    let to = params
        .to
        .unwrap_or_else(|| (now.div_euclid(size) + 1) * size);
    let from = params
        .from
        .unwrap_or_else(|| to.saturating_sub(DEFAULT_POINTS * size));
    if from.rem_euclid(size) != 0 || to.rem_euclid(size) != 0 {
        return Err(ApiError::param(format!(
            "from and to must be multiples of the bucket size, {size} seconds"
        )));
    }
    if from >= to {
        return Err(ApiError::param("from must be before to"));
    }
    if to
        .checked_sub(from)
        .is_none_or(|span| span / size > MAX_POINTS)
    {
        return Err(ApiError::param(format!(
            "at most {MAX_POINTS} buckets a request; ask for a coarser resolution or a shorter range"
        )));
    }
    Ok((from, to))
}

async fn archived(state: &ApiState, record: &SearchRecord) -> Result<bool, ApiError> {
    Ok(state
        .leagues
        .find(record.realm, &record.league)
        .await?
        .is_some_and(|l| l.archived_at.is_some()))
}

/// The distinct ids of a comma separated list, each checked.
fn listed_ids(text: &str) -> Result<Vec<&str>, ApiError> {
    // Stop splitting at the first one over the cap: the text can be long.
    let mut listed: Vec<&str> = text.split(',').take(MAX_BATCH + 1).collect();
    if listed.len() > MAX_BATCH {
        return Err(ApiError::param(format!(
            "at most {MAX_BATCH} ids a request"
        )));
    }
    let mut seen = HashSet::new();
    listed.retain(|id| seen.insert(id.trim()));
    let mut ids = Vec::with_capacity(listed.len());
    for id in listed {
        let id = id.trim();
        parse_id(id)?;
        ids.push(id);
    }
    Ok(ids)
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LatestParams {
    /// Up to 100 search ids, comma separated.
    ids: String,
    /// Add the last N hourly buckets of each search (at most 48; ids times spark at most 1,200).
    spark: Option<u32>,
    /// The unit of the prices. Default `base`.
    #[serde(default)]
    unit: Unit,
}

impl Params for LatestParams {
    const NAMES: &'static str = "ids, spark, unit";
}

/// The latest price of many searches, for a board or watch list.
///
/// Does not count as a view of any of them.
#[utoipa::path(
    get,
    path = "/api/v1/latest",
    operation_id = "get_latest",
    tag = "searches",
    params(LatestParams),
    responses(
        (status = 200, description = "One item per tracked id, in the order asked.", body = LatestMany, headers(("ETag" = String, description = "A hash of the body; send it back as If-None-Match."), ("Cache-Control" = String, description = "How long the answer may be reused: a minute for recent data, five for leagues, immutable for closed history ranges."))),
        (status = 400, description = "No ids, too many, or one that isn't a search id.", body = Problem, content_type = "application/problem+json"),
        (status = 304, description = "Not modified: If-None-Match matched the ETag. No body."),
        (status = 429, description = "Over the request rate limit of the CDN in front of the service, which sets Retry-After.", body = Problem, content_type = "application/problem+json"),
        (status = 500, description = "Storage failed.", body = Problem, content_type = "application/problem+json"),
    )
)]
pub async fn latest(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Q(params): Q<LatestParams>,
) -> Result<Response, ApiError> {
    let ids = listed_ids(&params.ids)?;
    if params.spark.is_some_and(|n| n > MAX_SPARK) {
        return Err(ApiError::param(format!("spark is at most {MAX_SPARK}")));
    }
    let spark = params.spark.filter(|n| *n > 0);
    // Each spark is a query of its own: bound the work of one request.
    if let Some(n) = spark
        && ids.len() * n as usize > MAX_SPARK_POINTS
    {
        return Err(ApiError::param(format!(
            "ids times spark is at most {MAX_SPARK_POINTS} (for example 25 ids with spark=48)"
        )));
    }

    let mut records = Vec::new();
    let mut not_found = Vec::new();
    for id in ids {
        match state.searches.find(&parse_id(id)?).await? {
            Some(record) => records.push(record),
            None => not_found.push(id.to_string()),
        }
    }
    let keys: Vec<SearchId> = records.iter().map(|r| r.id).collect();
    let snapshots = state.snapshots.latest_many(&keys).await?;

    let now = state.clock.now();
    let hour = Resolution::Hour1.seconds();
    let mut items = Vec::with_capacity(records.len());
    for record in &records {
        let spark = match spark {
            Some(n) => {
                let end = now.div_euclid(hour) * hour + hour;
                let points = state
                    .snapshots
                    .history(record.id, end - i64::from(n) * hour, end, Resolution::Hour1)
                    .await?;
                Some(
                    points
                        .iter()
                        .map(|p| SparkPoint {
                            t: p.t,
                            median: params.unit.convert(p.median, p.base_per_divine),
                        })
                        .collect(),
                )
            }
            None => None,
        };
        items.push(LatestItem {
            id: dto::hex(&record.public_id),
            state: record.state.into(),
            currency: params.unit.currency(record.realm),
            latest: snapshots
                .get(&record.id)
                .map(|s| dto::Latest::new(s, record.realm, params.unit)),
            spark,
        });
    }
    cache::json(
        &headers,
        StatusCode::OK,
        &LatestMany { items, not_found },
        Cache::Short,
    )
}
