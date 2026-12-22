//! The one script file (the watch list, in the browser's storage) and nothing else.

use axum::http::HeaderMap;
use axum::response::Response;

use super::common::{Cache, respond};

const APP_JS: &str = include_str!("../../../../static/app.js");

pub async fn app_js(headers: HeaderMap) -> Response {
    respond(
        &headers,
        APP_JS.to_owned(),
        "text/javascript; charset=utf-8",
        Cache::Revalidate,
    )
}
