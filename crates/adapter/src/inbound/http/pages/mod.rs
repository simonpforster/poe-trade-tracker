//! The server-rendered pages. They call the application layer directly, not the REST API.

mod assets;
mod browse;
mod common;
mod compare;
mod currency;
mod home;
mod links;
mod search;
mod tiles;
mod track;

use std::sync::LazyLock;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderValue, header};
use axum::middleware::map_response;
use axum::response::Response;
use axum::routing::get;
use base64::Engine as _;
use sha2::{Digest, Sha256};

pub use common::PagesState;

/// A pasted query is at most 64 KiB; percent-encoding in a form can triple that.
const TRACK_BODY_LIMIT: usize = 256 * 1024;

/// The inline theme script, which the policy allows by its hash (ADR 0004).
const THEME_SCRIPT: &str = include_str!("../../../../../../templates/theme.js");

static CSP: LazyLock<HeaderValue> = LazyLock::new(|| {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(THEME_SCRIPT));
    let policy = format!(
        "default-src 'self'; script-src 'self' 'sha256-{hash}'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: https://web.poecdn.com; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    );
    HeaderValue::from_str(&policy).expect("the policy is ASCII")
});

async fn csp(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, CSP.clone());
    // Other sites learn nothing of the page (some browsers ignore `referrerpolicy` on an SVG
    // `<image>`); same-origin requests keep a real `Origin`, which the track form checks.
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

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
        .layer(map_response(csp))
}
