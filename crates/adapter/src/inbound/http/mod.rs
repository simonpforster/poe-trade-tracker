pub mod api;
pub mod chart;
pub mod pages;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use sqlx::SqlitePool;

pub fn router(pool: SqlitePool, api: api::ApiState, pages: pages::PagesState) -> Router {
    let api = api::router(api);
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(pool)
        .merge(api)
        .merge(pages::router(pages))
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
