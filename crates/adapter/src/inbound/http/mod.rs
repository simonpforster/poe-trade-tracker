pub mod api;
pub mod chart;
mod pages;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use sqlx::SqlitePool;

pub fn router(pool: SqlitePool, api: api::ApiState) -> Router {
    let api = api::router(api);
    Router::new()
        .route("/", get(pages::home))
        .route("/charts/demo", get(chart::demo::page))
        .route("/healthz", get(healthz))
        .with_state(pool)
        .merge(api)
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
