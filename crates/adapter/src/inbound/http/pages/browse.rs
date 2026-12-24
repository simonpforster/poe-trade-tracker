//! `GET /leagues/{realm}/{league}`: most recently viewed and newest searches of a league.

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_application::port::search_repo::{BrowseSort, Cursor};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;

use super::common::{Cache, PageError, PagesState, page, realm_name};
use super::links::league_href;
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
    viewed: bool,
    viewed_href: String,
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
    const NO_LEAGUE: PageError = PageError::NotFound("No such league.");
    let realm = Realm::parse(&realm).ok_or(NO_LEAGUE)?;
    let league = League::new(&league).map_err(|_| NO_LEAGUE)?;
    let record = state.leagues.find(realm, &league).await?.ok_or(NO_LEAGUE)?;
    let sort = match params.sort.as_deref() {
        None | Some("viewed") => BrowseSort::Viewed,
        Some("recent") => BrowseSort::Recent,
        Some(_) => return Err(PageError::BadRequest("sort is viewed or recent".into())),
    };
    let after = match params.after.as_deref() {
        None => None,
        // The sort is part of the token: a last-viewed cursor means nothing in creation order.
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

    let base = league_href(realm, league.as_str());
    let sort_param = if sort == BrowseSort::Viewed {
        "viewed"
    } else {
        "recent"
    };
    let body = Browse {
        realm: realm_name(realm),
        league: league.to_string(),
        ended: record.ended_at.is_some(),
        viewed: sort == BrowseSort::Viewed,
        viewed_href: base.clone(),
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
        BrowseSort::Viewed => "v.",
        BrowseSort::Recent => "r.",
    }
}
