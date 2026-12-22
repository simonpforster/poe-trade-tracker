//! What every page handler shares: the state, errors, caching, ids, units and ranges.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use askama::Template;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

use poe_trade_tracker_application::port::RepoError;
use poe_trade_tracker_application::port::demand::ClientKey;
use poe_trade_tracker_application::port::league_repo::LeagueRecord;
use poe_trade_tracker_application::port::search_repo::SearchRecord;
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::search::PUBLIC_ID_BYTES;
use poe_trade_tracker_domain::snapshot::{HistoryPoint, Outcome, Resolution};
use poe_trade_tracker_domain::state::SearchState;

use crate::inbound::http::api::ApiState;
use crate::inbound::http::chart::{self, Point};

/// The most searches a tile list or a compare page shows.
pub const MAX_TILES: usize = 24;
const DAY: i64 = 86_400;

/// What the pages read from and register through: the API's state, so that both share
/// one registration limit, one interactive budget and one way to tell clients apart.
#[derive(Clone)]
pub struct PagesState {
    api: ApiState,
}

impl PagesState {
    #[must_use]
    pub fn new(api: ApiState) -> Self {
        Self { api }
    }
}

impl std::ops::Deref for PagesState {
    type Target = ApiState;

    fn deref(&self) -> &ApiState {
        &self.api
    }
}

/// Why a page can't be shown.
pub enum PageError {
    NotFound(&'static str),
    Forbidden(&'static str),
    BadRequest(String),
    Internal(String),
}

impl From<RepoError> for PageError {
    fn from(error: RepoError) -> Self {
        Self::Internal(error.to_string())
    }
}

impl From<askama::Error> for PageError {
    fn from(error: askama::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

#[derive(Template)]
#[template(path = "pages/message.html")]
struct Message<'a> {
    title: &'a str,
    text: &'a str,
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        let (status, title, text) = match self {
            Self::NotFound(what) => (StatusCode::NOT_FOUND, "Not found", what.to_owned()),
            Self::Forbidden(why) => (StatusCode::FORBIDDEN, "Not allowed", why.to_owned()),
            Self::BadRequest(why) => (StatusCode::BAD_REQUEST, "Can't show that", why),
            Self::Internal(why) => {
                tracing::error!(error = %why, "page failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Something went wrong",
                    "Try again in a moment.".to_owned(),
                )
            }
        };
        let body = Message { title, text: &text }
            .render()
            .unwrap_or_else(|_| title.to_owned());
        let mut response = (status, Html(body)).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}

/// How long a response may be reused (ADR 0002): data about now is short-lived,
/// pages without data are not.
#[derive(Clone, Copy)]
pub enum Cache {
    /// No data inside: the shell can wait a while.
    Shell,
    /// Recent data: a minute, then revalidate in the background.
    Short,
    /// Revalidate every time; the `ETag` makes that cheap.
    Revalidate,
}

impl Cache {
    fn value(self) -> &'static str {
        match self {
            Self::Shell => "public, max-age=300, stale-while-revalidate=3600",
            Self::Short => "public, max-age=60, stale-while-revalidate=300",
            Self::Revalidate => "no-cache",
        }
    }
}

/// `body` with its `ETag` and caching headers, or 304 when the client already has it.
pub fn respond(
    request: &HeaderMap,
    body: String,
    content_type: &'static str,
    cache: Cache,
) -> Response {
    let tag = format!("W/\"{:x}\"", chart::fnv(&body));
    let fresh = request
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == tag));
    let mut response = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, content_type)], body).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache.value()),
    );
    if let Ok(tag) = HeaderValue::from_str(&tag) {
        headers.insert(header::ETAG, tag);
    }
    response
}

pub fn page<T: Template>(
    request: &HeaderMap,
    template: &T,
    cache: Cache,
) -> Result<Response, PageError> {
    Ok(respond(
        request,
        template.render()?,
        "text/html; charset=utf-8",
        cache,
    ))
}

/// The caller as the API counts them: the CDN's client-IP header from a trusted proxy,
/// else the peer.
pub struct Client(pub ClientKey);

impl FromRequestParts<PagesState> for Client {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        state: &PagesState,
    ) -> impl Future<Output = Result<Self, Infallible>> + Send {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |c| c.0.ip());
        std::future::ready(Ok(Self(state.clients.resolve(&parts.headers, peer))))
    }
}

/// A view of a search's page or listings feeds demand, except that a client may only wake
/// so many dormant searches an hour.
pub fn count_view(state: &PagesState, record: &SearchRecord, client: ClientKey) {
    if record.state == SearchState::Dormant && !state.limits.take_wake(client, state.clock.now()) {
        return;
    }
    state.demand.record_view(record.id, client);
}

pub fn hex(id: &[u8; PUBLIC_ID_BYTES]) -> String {
    use std::fmt::Write as _;
    id.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// 32 lowercase hex characters.
pub fn parse_id(text: &str) -> Option<[u8; PUBLIC_ID_BYTES]> {
    if text.len() != PUBLIC_ID_BYTES * 2 {
        return None;
    }
    let mut id = [0u8; PUBLIC_ID_BYTES];
    for (byte, pair) in id.iter_mut().zip(text.as_bytes().chunks(2)) {
        let digit = |b: u8| match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        };
        *byte = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Base,
    Divine,
}

impl Unit {
    pub fn parse(text: Option<&str>) -> Result<Self, PageError> {
        match text {
            None | Some("base") => Ok(Self::Base),
            Some("divine") => Ok(Self::Divine),
            Some(_) => Err(PageError::BadRequest("unit is base or divine".into())),
        }
    }

    pub fn param(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Divine => "divine",
        }
    }

    pub fn label(self, realm: Realm) -> &'static str {
        match (self, realm) {
            (Self::Divine, _) => "div",
            (Self::Base, Realm::Poe1) => "chaos",
            (Self::Base, Realm::Poe2) => "ex",
        }
    }

    /// A base-currency price in this unit, with the divine rate frozen with it.
    pub fn value(self, base: Option<f64>, per_divine: Option<f64>) -> Option<f64> {
        match self {
            Self::Base => base,
            Self::Divine => base
                .zip(per_divine.filter(|r| *r > 0.0))
                .map(|(price, rate)| price / rate),
        }
    }
}

pub fn realm_name(realm: Realm) -> &'static str {
    match realm {
        Realm::Poe1 => "Path of Exile",
        Realm::Poe2 => "Path of Exile 2",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Range {
    Day,
    Week,
    Month,
    League,
}

impl Range {
    pub const ALL: [Self; 4] = [Self::Day, Self::Week, Self::Month, Self::League];

    pub fn parse(text: Option<&str>) -> Result<Self, PageError> {
        match text {
            None | Some("7d") => Ok(Self::Week),
            Some("24h") => Ok(Self::Day),
            Some("30d") => Ok(Self::Month),
            Some("league") => Ok(Self::League),
            Some(_) => Err(PageError::BadRequest(
                "range is 24h, 7d, 30d or league".into(),
            )),
        }
    }

    pub fn param(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
            Self::League => "league",
        }
    }
}

/// What to read for a chart: whole buckets, so that many viewers ask for the same range.
#[derive(Clone, Copy)]
pub struct Window {
    pub from: i64,
    pub to: i64,
    pub resolution: Resolution,
}

impl Window {
    pub fn new(range: Range, now: i64, league: Option<&LeagueRecord>) -> Self {
        let (from, to, resolution) = match range {
            Range::Day => Self::last(now, DAY, Resolution::Minutes15),
            Range::Week => Self::last(now, 7 * DAY, Resolution::Hour1),
            Range::Month => Self::last(now, 30 * DAY, Resolution::Hours6),
            Range::League => {
                // An ended league's chart stops where it ended.
                let end = league.and_then(|l| l.ended_at).unwrap_or(now);
                let start = league
                    .map_or(end - 30 * DAY, |l| l.first_seen)
                    .min(end - DAY);
                let resolution = match end - start {
                    s if s <= 2 * DAY => Resolution::Minutes15,
                    s if s <= 10 * DAY => Resolution::Hour1,
                    s if s <= 60 * DAY => Resolution::Hours6,
                    _ => Resolution::Day1,
                };
                let size = resolution.seconds();
                (
                    start.div_euclid(size) * size,
                    end.div_euclid(size) * size + size,
                    resolution,
                )
            }
        };
        Self {
            from,
            to,
            resolution,
        }
    }

    /// The last `span` seconds up to the end of the current bucket.
    fn last(now: i64, span: i64, resolution: Resolution) -> (i64, i64, Resolution) {
        let size = resolution.seconds();
        let to = now.div_euclid(size) * size + size;
        (to - span, to, resolution)
    }

    pub fn chart_range(self) -> chart::TimeRange {
        chart::TimeRange {
            from: self.from,
            to: self.to,
        }
    }
}

fn outcome(outcome: Outcome) -> chart::Outcome {
    match outcome {
        Outcome::Priced => chart::Outcome::Priced,
        Outcome::NoListings => chart::Outcome::NoListings,
        Outcome::Expired => chart::Outcome::Expired,
        Outcome::NoRates => chart::Outcome::NoRates,
    }
}

/// History buckets as chart points in `unit`.
pub fn chart_points(history: &[HistoryPoint], unit: Unit) -> Vec<Point> {
    history
        .iter()
        .map(|h| {
            let convert = |v: Option<f64>| unit.value(v, h.base_per_divine);
            Point {
                t: h.t,
                median: convert(h.median),
                low: convert(h.low),
                high: convert(h.high),
                total: h.total,
                outcome: outcome(h.outcome),
            }
        })
        .collect()
}

pub fn state_note(state: SearchState) -> &'static str {
    match state {
        SearchState::Pending => "waiting for its first price",
        SearchState::Active => "refreshed on a schedule",
        SearchState::Dormant => "not refreshed: nobody looked for 14 days; opening it wakes it",
        SearchState::Expired => "the trade site no longer accepts this search",
        SearchState::Ended => "its league ended",
    }
}

/// "5 min ago", "3 h ago".
pub fn ago(now: i64, then: i64) -> String {
    let secs = (now - then).max(0);
    match secs {
        s if s < 90 => "just now".to_owned(),
        s if s < 5_400 => format!("{} min ago", (s + 30) / 60),
        s if s < 2 * DAY => format!("{} h ago", (s + 1_800) / 3_600),
        s => format!("{} d ago", (s + DAY / 2) / DAY),
    }
}

/// Make the ids in a chart's markup unique, so a page can carry two renderings of it:
/// the `id` attributes and the `aria-labelledby` references to them.
pub fn suffix_ids(html: &str, suffix: &str) -> String {
    let mut out = html.to_owned();
    for part in html.split(" id=\"").skip(1) {
        if let Some(id) = part.split('"').next() {
            for attribute in ["id", "aria-labelledby"] {
                out = out.replace(
                    &format!(" {attribute}=\"{id}\""),
                    &format!(" {attribute}=\"{id}{suffix}\""),
                );
            }
        }
    }
    out
}

/// One link of a switcher: a range or a unit.
pub struct Choice {
    pub text: &'static str,
    pub href: String,
    pub current: bool,
}

pub fn range_choices(current: Range, href: impl Fn(Range) -> String) -> Vec<Choice> {
    Range::ALL
        .iter()
        .map(|&r| Choice {
            text: match r {
                Range::Day => "24 hours",
                Range::Week => "7 days",
                Range::Month => "30 days",
                Range::League => "League",
            },
            href: href(r),
            current: r == current,
        })
        .collect()
}

pub fn unit_choices(current: Unit, href: impl Fn(Unit) -> String) -> Vec<Choice> {
    [(Unit::Base, "Base"), (Unit::Divine, "Divine")]
        .into_iter()
        .map(|(u, text)| Choice {
            text,
            href: href(u),
            current: u == current,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use poe_trade_tracker_domain::league::League;

    fn league(first_seen: i64, ended_at: Option<i64>) -> LeagueRecord {
        LeagueRecord {
            realm: Realm::Poe2,
            league: League::new("Fate of the Vaal").unwrap(),
            first_seen,
            ended_at,
            archived_at: None,
            last_listed: None,
        }
    }

    #[test]
    fn an_ended_leagues_window_is_its_own_span_at_the_resolution_that_span_needs() {
        let now = 1_800_000_000;
        let (start, end) = (now - 100 * DAY, now - 95 * DAY);
        let w = Window::new(Range::League, now, Some(&league(start, Some(end))));
        assert_eq!(w.resolution, Resolution::Hour1, "five days, not a hundred");
        let size = w.resolution.seconds();
        assert!(w.from <= start && start - w.from < size);
        assert!(w.to >= end && w.to - end <= size);
    }

    #[test]
    fn a_running_leagues_window_ends_now() {
        let now = 1_800_000_000;
        let w = Window::new(Range::League, now, Some(&league(now - 20 * DAY, None)));
        assert_eq!(w.resolution, Resolution::Hours6);
        assert!(w.to >= now && w.to - now <= w.resolution.seconds());
    }

    #[test]
    fn a_league_younger_than_a_day_still_shows_a_day() {
        let now = 1_800_000_000;
        let w = Window::new(Range::League, now, Some(&league(now - 600, None)));
        assert!(w.to - w.from >= DAY);
    }
}
