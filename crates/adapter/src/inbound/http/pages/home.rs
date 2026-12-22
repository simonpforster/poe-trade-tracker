//! `GET /`: a shell. The watch list is the visitor's own (localStorage), so the
//! server renders only what everyone sees; the script fills in the tiles.

use askama::Template;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;

use poe_trade_tracker_domain::Realm;

use super::common::{Cache, PageError, PagesState, page, realm_name};
use super::track::FormView;

/// League links on the home page.
const MAX_LEAGUES: usize = 12;

struct LeagueLink {
    realm: &'static str,
    name: String,
    href: String,
    ended: bool,
}

#[derive(Template)]
#[template(path = "pages/home.html")]
struct Home {
    leagues: Vec<LeagueLink>,
    form: FormView,
}

pub async fn home(
    State(state): State<PagesState>,
    headers: HeaderMap,
) -> Result<Response, PageError> {
    let mut records = state.leagues.list().await?;
    // Running leagues first, newest first.
    records.sort_by_key(|l| (l.ended_at.is_some(), std::cmp::Reverse(l.first_seen)));
    let leagues = records
        .into_iter()
        .take(MAX_LEAGUES)
        .map(|l| LeagueLink {
            realm: realm_name(l.realm),
            href: league_href(l.realm, l.league.as_str()),
            name: l.league.to_string(),
            ended: l.ended_at.is_some(),
        })
        .collect();
    page(
        &headers,
        &Home {
            leagues,
            form: FormView::default(),
        },
        Cache::Shell,
    )
}

pub fn league_href(realm: Realm, league: &str) -> String {
    format!(
        "/leagues/{}/{}",
        realm.as_str(),
        super::links::encode(league)
    )
}
