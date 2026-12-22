//! `GET /leagues/{realm}/{league}`: popular and recent searches of a league.

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_application::port::search_repo::{BrowseSort, Cursor};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

use super::common::{Cache, PageError, PagesState, page, realm_name};
use super::links::encode;
use super::tiles::{TileView, build};

const PAGE_SIZE: u32 = 12;

#[derive(serde::Deserialize)]
pub struct Params {
    sort: Option<String>,
    after: Option<String>,
}

#[derive(Template)]
#[template(path = "pages/browse.html")]
struct Browse {
    realm: &'static str,
    league: String,
    ended: bool,
    popular: bool,
    popular_href: String,
    recent_href: String,
    first_href: Option<String>,
    next_href: Option<String>,
    tiles: Vec<TileView>,
    tools: bool,
}

pub async fn browse(
    State(state): State<PagesState>,
    headers: HeaderMap,
    Path((realm, league)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> Result<Response, PageError> {
    let not_found = PageError::NotFound("No such league.");
    let realm = Realm::parse(&realm).ok_or(PageError::NotFound("No such league."))?;
    let league = League::new(&league).map_err(|_| not_found)?;
    let record = state
        .leagues
        .find(realm, &league)
        .await?
        .ok_or(PageError::NotFound("No such league."))?;
    let sort = match params.sort.as_deref() {
        None | Some("popular") => BrowseSort::Popular,
        Some("recent") => BrowseSort::Recent,
        Some(_) => return Err(PageError::BadRequest("sort is popular or recent".into())),
    };
    let after = match params.after.as_deref() {
        None => None,
        // The sort is part of the token: a score cursor means nothing in time order.
        Some(token) => Some(
            token
                .strip_prefix(sort_tag(sort))
                .and_then(Cursor::decode)
                .ok_or_else(|| PageError::BadRequest("that page token isn't valid".into()))?,
        ),
    };
    let found = state
        .searches
        .browse(realm, &league, sort, after, PAGE_SIZE)
        .await?;
    let entries: Vec<_> = found.items.into_iter().map(Ok).collect();
    let tiles = build(&state, &entries).await?;

    let base = format!("/leagues/{}/{}", realm.as_str(), encode(league.as_str()));
    let sort_param = if sort == BrowseSort::Popular {
        "popular"
    } else {
        "recent"
    };
    let body = Browse {
        realm: realm_name(realm),
        league: league.to_string(),
        ended: record.ended_at.is_some(),
        popular: sort == BrowseSort::Popular,
        popular_href: base.clone(),
        recent_href: format!("{base}?sort=recent"),
        first_href: after.is_some().then(|| format!("{base}?sort={sort_param}")),
        next_href: found.next.map(|c| {
            format!(
                "{base}?sort={sort_param}&after={}{}",
                sort_tag(sort),
                c.encode()
            )
        }),
        tiles,
        tools: false,
    };
    page(&headers, &body, Cache::Short)
}

fn sort_tag(sort: BrowseSort) -> &'static str {
    match sort {
        BrowseSort::Popular => "p.",
        BrowseSort::Recent => "r.",
    }
}
