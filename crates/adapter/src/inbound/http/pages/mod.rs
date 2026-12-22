//! The server-rendered pages. They call the application layer directly, not the REST API.

mod assets;
mod browse;
mod common;
mod compare;
mod home;
mod links;
mod search;
mod tiles;
mod track;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::get;

pub use common::PagesState;

/// A pasted query is at most 64 KiB; percent-encoding in a form can triple that.
const TRACK_BODY_LIMIT: usize = 256 * 1024;

pub fn router(state: PagesState) -> Router {
    Router::new()
        .route("/", get(home::home))
        .route("/s/{id}", get(search::search))
        .route("/compare", get(compare::compare_page))
        .route("/leagues/{realm}/{league}", get(browse::browse))
        .route("/fragments/tiles", get(tiles::fragment))
        .route(
            "/track",
            get(track::form)
                .post(track::submit)
                .layer(DefaultBodyLimit::max(TRACK_BODY_LIMIT)),
        )
        .route("/static/app.js", get(assets::app_js))
        .with_state(state)
}
