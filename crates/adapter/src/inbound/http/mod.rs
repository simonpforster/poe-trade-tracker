pub mod api;
pub mod chart;
pub mod pages;

use std::time::Duration;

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
    // SVG is text and compresses; the other images are already compressed.
    let image = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| {
            v.as_bytes().starts_with(b"image/") && !v.as_bytes().starts_with(b"image/svg+xml")
        });
    let named = response
        .headers()
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|name| {
            let name = name.trim();
            name == "*" || name.eq_ignore_ascii_case("accept-encoding")
        });
    if !image && !named {
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    response
}

/// The whole check, acquiring a connection included: a stalled pool must read as unhealthy
/// well inside a container healthcheck's timeout, not after the pool's own 30 s wait.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Healthy when the database answers.
async fn healthz(axum::extract::State(pool): axum::extract::State<SqlitePool>) -> StatusCode {
    match tokio::time::timeout(HEALTH_TIMEOUT, sqlx::query("SELECT 1").execute(&pool)).await {
        Ok(Ok(_)) => StatusCode::OK,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "health check failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
        Err(_) => {
            tracing::error!("health check timed out");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use tower::ServiceExt;

    use super::*;

    async fn vary_of(content_type: &'static str, vary: Option<&'static str>) -> Vec<String> {
        let app = Router::new()
            .route(
                "/",
                get(move || async move {
                    let mut response = Response::new(Body::empty());
                    response
                        .headers_mut()
                        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
                    if let Some(vary) = vary {
                        response
                            .headers_mut()
                            .insert(header::VARY, HeaderValue::from_static(vary));
                    }
                    response
                }),
            )
            .layer(middleware::from_fn(vary_accept_encoding));
        let response = app
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        response
            .headers()
            .get_all(header::VARY)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn vary_names_the_encoding_once_and_skips_only_binary_images() {
        assert_eq!(vary_of("text/html", None).await, ["accept-encoding"]);
        assert_eq!(vary_of("image/svg+xml", None).await, ["accept-encoding"]);
        assert_eq!(vary_of("image/png", None).await.len(), 0);
        // Already named, however it is spelled or listed: left alone.
        for existing in [
            "Accept-Encoding",
            "Origin, Accept-Encoding",
            "origin,ACCEPT-ENCODING",
            "*",
        ] {
            assert_eq!(vary_of("text/html", Some(existing)).await, [existing]);
        }
        assert_eq!(
            vary_of("text/html", Some("Origin")).await,
            ["Origin", "accept-encoding"]
        );
    }
}
