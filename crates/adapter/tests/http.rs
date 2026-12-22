use poe_trade_tracker_adapter::config::AppConfig;
use poe_trade_tracker_adapter::{build_app, connect_database};
use tokio::net::TcpListener;

#[tokio::test]
async fn health_check_fails_when_the_database_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = build_app(pool.clone(), &AppConfig::default())
        .unwrap()
        .router;
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    pool.close().await;
    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.status(), 503);
}

#[tokio::test]
async fn serves_health_check_and_home_page() {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(pool, &AppConfig::default()).unwrap().router,
        )
        .await
        .unwrap();
    });

    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.status(), 200);

    let home = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(home.status(), 200);
    let body = home.text().await.unwrap();
    assert!(body.contains("<title>poe-trade-tracker</title>"));
    assert!(body.contains("No searches are tracked yet."));
}

#[tokio::test]
async fn serves_the_chart_demo_page() {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            listener,
            build_app(pool, &AppConfig::default()).unwrap().router,
        )
        .await
        .unwrap();
    });

    let page = reqwest::get(format!("{base}/charts/demo")).await.unwrap();
    assert_eq!(page.status(), 200);
    let body = page.text().await.unwrap();
    assert!(body.contains("<svg class=\"c-ch\""));
    assert!(body.contains("<svg class=\"c-sp\""));
    assert!(body.contains("c-leg"));
    assert!(!body.contains("src=\"http"));
}
