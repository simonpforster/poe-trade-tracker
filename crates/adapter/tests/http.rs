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
    assert!(body.contains("Watch a trade search"));
}

/// With every connection held, the check answers 503 in about its own 2 s bound, not after the
/// pool's 30 s wait.
#[tokio::test]
async fn health_check_answers_503_promptly_when_the_pool_is_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = build_app(pool.clone(), &AppConfig::default())
        .unwrap()
        .router;
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        held.push(pool.acquire().await.unwrap());
    }
    let started = std::time::Instant::now();
    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.status(), 503);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    drop(held);
    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.status(), 200, "a free pool is healthy again");
}

async fn serve_app() -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("test.db")).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = build_app(pool, &AppConfig::default()).unwrap().router;
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (base, dir)
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> &'a str {
    response
        .headers()
        .get(name)
        .map_or("", |v| v.to_str().unwrap())
}

#[tokio::test]
async fn compressed_and_plain_answers_share_a_weak_etag_and_vary_on_the_encoding() {
    let (base, _dir) = serve_app().await;
    let client = reqwest::Client::new();
    // A big body, a page, and a small body that the compression layer leaves alone.
    for path in [
        "/api/v1/openapi.json",
        "/api/v1/docs",
        "/",
        "/api/v1/leagues",
    ] {
        let mut etags = Vec::new();
        for encoding in ["gzip", "identity"] {
            let get = |tag: Option<String>| {
                let mut request = client
                    .get(format!("{base}{path}"))
                    .header("accept-encoding", encoding);
                if let Some(tag) = tag {
                    request = request.header("if-none-match", tag);
                }
                request.send()
            };
            let full = get(None).await.unwrap();
            assert_eq!(full.status(), 200, "{path} {encoding}");
            let vary = header(&full, "vary").to_ascii_lowercase();
            assert!(
                vary.contains("accept-encoding"),
                "{path} {encoding}: {vary}"
            );
            let etag = header(&full, "etag").to_string();
            assert!(etag.starts_with("W/\""), "{path}: {etag}");
            let encoded = header(&full, "content-encoding").to_string();
            let big = full.bytes().await.unwrap().len() > 1_000;
            assert_eq!(
                encoded == "gzip",
                encoding == "gzip" && big,
                "{path} {encoding}"
            );

            let not_modified = get(Some(etag.clone())).await.unwrap();
            assert_eq!(not_modified.status(), 304, "{path} {encoding}");
            assert_eq!(header(&not_modified, "etag"), etag);
            let vary_304 = header(&not_modified, "vary").to_ascii_lowercase();
            assert_eq!(vary_304, vary, "{path} {encoding}: a 304 varies as the 200");
            assert!(not_modified.bytes().await.unwrap().is_empty());
            etags.push(etag);
        }
        assert_eq!(etags[0], etags[1], "{path}: one tag for both encodings");
    }
}

#[tokio::test]
async fn a_page_and_the_health_check_name_their_methods_too() {
    let (base, _dir) = serve_app().await;
    let client = reqwest::Client::new();
    for (path, allowed) in [("/", "GET"), ("/healthz", "GET"), ("/track", "POST")] {
        let reply = client.delete(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(reply.status(), 405, "{path}");
        assert!(header(&reply, "allow").contains(allowed), "{path}");
    }
}
