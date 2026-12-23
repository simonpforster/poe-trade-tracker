pub mod api;
pub mod chart;
pub mod pages;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use sqlx::SqlitePool;

pub fn router(pool: SqlitePool, api: api::ApiState, pages: pages::PagesState) -> Router {
    let api = api::router(api);
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(pool)
        .merge(api)
        .merge(pages::router(pages))
        .layer(middleware::from_fn(vary_accept_encoding))
}

/// Every response may be served compressed or not, so every response names that (and a 304
/// carries the `Vary` its 200 would, RFC 9110 section 15.4.5). The compression layer adds it
/// only to bodies it compresses, which leaves small answers and 304s without.
async fn vary_accept_encoding(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let image = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"image/"));
    let named = response
        .headers()
        .get_all(header::VARY)
        .iter()
        .any(|v| v.as_bytes().eq_ignore_ascii_case(b"accept-encoding") || v == "*");
    if !image && !named {
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    response
}

/// Healthy when the database answers.
async fn healthz(axum::extract::State(pool): axum::extract::State<SqlitePool>) -> StatusCode {
    match sqlx::query("SELECT 1").execute(&pool).await {
        Ok(_) => StatusCode::OK,
        Err(e) => {
            tracing::error!(error = %e, "health check failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
