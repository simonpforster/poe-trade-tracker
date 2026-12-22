use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

const RATE_MARGIN_PERCENT: u8 = 10;

#[tokio::test]
async fn requests_keep_the_minimum_interval() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, reply).await;
        }
    });
    let gap = Duration::from_millis(300);
    let client = PoeTradeClient::new(&base, None, gap, RATE_MARGIN_PERCENT).unwrap();
    let started = Instant::now();
    for _ in 0..3 {
        client
            .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
            .await
            .unwrap();
    }
    assert!(started.elapsed() >= gap * 2, "{:?}", started.elapsed());
}

/// A site that answers 200 with these rate-limit headers and counts the
/// requests it gets.
async fn limited_site(limit: &'static str, state: &'static str) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            seen.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\
                 x-rate-limit-policy: test\r\nx-rate-limit-rules: Ip\r\n\
                 x-rate-limit-ip: {limit}\r\nx-rate-limit-ip-state: {state}\r\n\r\n"
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, reply.as_bytes()).await;
        }
    });
    (base, hits)
}

/// A site that answers with these statuses in turn, then 200, and counts
/// the requests it gets.
async fn failing_site(statuses: &'static [u16]) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let n = seen.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let status = statuses.get(n).copied().unwrap_or(200);
            let reply =
                format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, reply.as_bytes()).await;
        }
    });
    (base, hits)
}

fn quick_retries(base: &str) -> PoeTradeClient {
    let mut client = PoeTradeClient::new(base, None, Duration::ZERO, RATE_MARGIN_PERCENT).unwrap();
    client.retry_backoffs = [Duration::from_millis(20), Duration::from_millis(40)];
    client
}

#[tokio::test]
async fn a_failing_site_is_asked_again_a_couple_of_times() {
    let (base, hits) = failing_site(&[502, 503]).await;
    let client = quick_retries(&base);
    let response = client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    let (base, hits) = failing_site(&[500; 5]).await;
    let client = quick_retries(&base);
    let error = client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap_err();
    assert!(matches!(error, TradeError::Unavailable(_)), "{error:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 3, "the first try and two more");
}

#[tokio::test]
async fn a_request_the_site_calls_wrong_is_not_sent_again() {
    let (base, hits) = failing_site(&[404; 5]).await;
    let client = quick_retries(&base);
    let response = client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn requests_wait_for_the_window_to_have_room() {
    let (base, hits) = limited_site("2:1:60", "1:1:0").await;
    let client = PoeTradeClient::new(&base, None, Duration::ZERO, RATE_MARGIN_PERCENT).unwrap();
    let started = Instant::now();
    for _ in 0..3 {
        client
            .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
            .await
            .unwrap();
    }
    // Two per second with one kept free: each request waits for the last
    // one's window to pass.
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_long_wait_is_refused_without_sending() {
    let (base, hits) = limited_site("2:60:60", "2:60:0").await;
    let client = PoeTradeClient::new(&base, None, Duration::ZERO, RATE_MARGIN_PERCENT).unwrap();
    client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap();
    let refused = client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, TradeError::RateLimited { retry_after_secs } if (58..=60).contains(&retry_after_secs)),
        "{refused:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_block_pauses_the_policy_instead_of_being_met_again() {
    let (base, hits) = failing_site(&[403; 5]).await;
    let client = quick_retries(&base);
    let first = client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap_err();
    assert_eq!(
        first,
        TradeError::RateLimited {
            retry_after_secs: 3600
        }
    );
    let second = client
        .send(Endpoint::Search(Realm::Poe2), client.http.get(&base))
        .await
        .unwrap_err();
    assert!(
        matches!(second, TradeError::RateLimited { .. }),
        "{second:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1, "the second was not sent");
}

#[tokio::test]
async fn huge_bodies_are_refused_and_redirects_not_followed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let n = seen.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let reply = if n == 0 {
                let big = " ".repeat(MAX_BODY_BYTES + 1);
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{big}",
                    big.len()
                )
            } else {
                "HTTP/1.1 302 Found\r\nlocation: /elsewhere\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            };
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, reply.as_bytes()).await;
        }
    });
    let client = quick_retries(&base);
    let endpoint = Endpoint::Search(Realm::Poe2);
    let response = client.send(endpoint, client.http.get(&base)).await.unwrap();
    let refused: Result<serde_json::Value, _> = json_body(response).await;
    assert!(
        matches!(refused, Err(TradeError::InvalidResponse(_))),
        "{refused:?}"
    );
    let response = client.send(endpoint, client.http.get(&base)).await.unwrap();
    assert_eq!(response.status(), StatusCode::FOUND, "not followed");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}
