//! Entry point for the cargo-fuzz target `http_request` (`fuzz/`), also run by the unit tests
//! on stable: whole requests against the real router, pages and API, over a seeded database,
//! a stub trade site and rates that are never reachable.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode, header};
use serde_json::json;
use sha2::Digest as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt as _;

use crate::config::AppConfig;
use crate::outbound::persistence::{SqliteSearchRepository, SqliteSnapshotRepository};
use crate::outbound::trade::fuzzing::header_lines;
use crate::{App, build_app, connect_database};
use poe_trade_tracker_application::port::search_repo::SearchRepository;
use poe_trade_tracker_application::port::snapshot_repo::{
    ListingToStore, SearchUpdate, SellerAccount, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::state::SearchState;

const HOUR: i64 = 3_600;
/// The service token the harness accepts: requests may carry it as a bearer token.
const SERVICE_SECRET: &[u8] = b"fuzz-secret";
const SELLER: &str = "FuzzSeller#0001";
/// Searches of the seeded database: `/api/v1/searches/{id}` for these ids exist.
pub const SEEDED: [&str; 2] = ["Fuzz Orb", "Fuzz Ring"];

struct Harness {
    runtime: tokio::runtime::Runtime,
    app: App,
    _dir: PathBuf,
}

fn seeded_items() -> poe_trade_tracker_application::usecase::items::FetchedItems {
    use poe_trade_tracker_domain::items::{ItemCategory, ItemEntry, ItemList};
    let entry = |base_type: &str, name: Option<&str>| ItemEntry {
        base_type: base_type.into(),
        name: name.map(Into::into),
    };
    poe_trade_tracker_application::usecase::items::FetchedItems {
        fetched_at: 1_800_000_000,
        list: std::sync::Arc::new(ItemList {
            categories: vec![
                ItemCategory {
                    id: "gem".into(),
                    label: "Gems".into(),
                    entries: vec![entry("Arc", None), entry("Herald of Ice", None)],
                },
                ItemCategory {
                    id: "accessory".into(),
                    label: "Accessories".into(),
                    entries: vec![entry("Leather Belt", Some("Headhunter"))],
                },
            ],
        }),
    }
}

fn harness() -> &'static Harness {
    static HARNESS: OnceLock<Harness> = OnceLock::new();
    HARNESS.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let dir = database_dir();
        let app = runtime.block_on(async {
            let site = refusing_site().await;
            let pool = connect_database(dir.join("fuzz.db"))
                .await
                .expect("a database");
            seed(&pool).await;
            let mut config = AppConfig::default();
            config.trade.url.clone_from(&site);
            config.poe2scout_url = site;
            // Registrations would hit their limits after a few inputs and starve the parsers.
            config.api.register_per_ip_hour = u32::MAX;
            config.api.register_per_ip_day = u32::MAX;
            config.api.register_global_hour = u32::MAX;
            config.api.service_tokens = vec![crate::config::ServiceToken {
                name: "fuzz".into(),
                hash: sha2::Sha256::digest(SERVICE_SECRET).into(),
            }];
            let app = build_app(pool, &config).expect("the app");
            // Jobs are off, so the catalogue is filled by hand: the endpoint's checks and its
            // render cache are reachable, and a 503 would trip the no-server-error invariant.
            for realm in poe_trade_tracker_domain::Realm::ALL {
                app.items.put(realm, seeded_items());
            }
            app
        });
        Harness {
            runtime,
            app,
            _dir: dir,
        }
    })
}

/// A directory for this process's database, named by its pid. Those left by processes that
/// are gone (a crash, a killed run) are removed first. `FUZZ_DB_DIR` picks where, for a
/// temporary directory that is too small.
fn database_dir() -> PathBuf {
    const PREFIX: &str = "ptt-fuzz-";
    let base = std::env::var_os("FUZZ_DB_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    for entry in std::fs::read_dir(&base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let gone = name
            .to_str()
            .and_then(|n| n.strip_prefix(PREFIX))
            .and_then(|pid| pid.parse::<u32>().ok())
            .is_some_and(|pid| !std::path::Path::new(&format!("/proc/{pid}")).exists());
        if gone {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let dir = base.join(format!("{PREFIX}{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a database directory");
    dir
}

/// A site that answers every request with a 400 at once, so that registering a search never
/// waits for the network.
async fn refusing_site() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let _ = socket.read(&mut buf).await;
                let reply =
                    b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                let _ = socket.write_all(reply).await;
            });
        }
    });
    base
}

async fn seed(pool: &sqlx::SqlitePool) {
    let searches = SqliteSearchRepository::new(pool.clone());
    let snapshots = SqliteSnapshotRepository::new(pool.clone());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1_800_000_000, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    for (n, item) in SEEDED.iter().enumerate() {
        let search = Search::new(
            Realm::Poe2,
            League::new("Fuzz League").expect("a league"),
            json!({"query": {"type": item}}),
        )
        .expect("a search");
        let record = searches
            .register(&search, 3_600, now - 50 * HOUR)
            .await
            .expect("registered")
            .search;
        for h in (0..48_i64).rev() {
            let median = 100.0
                + f64::from(u32::try_from(h).unwrap_or(0))
                + 10.0 * f64::from(u8::try_from(n).unwrap_or(0));
            let listings = if h == 0 {
                (0..5_u32)
                    .map(|i| ListingToStore {
                        listing_id: format!("{i:064x}"),
                        seller: Some(SellerAccount(SELLER.into())),
                        listed_at: Some(now - 900),
                        amount: median + f64::from(i),
                        currency: "exalted".into(),
                        rate: Some(1.0),
                        item: None,
                    })
                    .collect()
            } else {
                vec![]
            };
            let snapshot = SnapshotToStore {
                search: record.id,
                taken_at: now - h * HOUR - 120,
                outcome: Outcome::Priced,
                total: 30,
                median: Some(median),
                cheapest: Some(median * 0.9),
                base_per_divine: Some(120.0),
                unconverted: 0,
                listings,
            };
            let update = SearchUpdate {
                state: SearchState::Active,
                next_due: now + HOUR,
                interval_s: 10_800,
            };
            snapshots.append(&snapshot, update).await.expect("stored");
        }
    }
}

/// One request, as text: `METHOD target`, header lines, a blank line, the body. A `POST`
/// without a content type is sent as a form to `/track` and as JSON elsewhere. The answer
/// must be finished and never a server error or a seller.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn http_request(data: &[u8]) {
    exchange(data);
}

/// [`http_request`], returning the status and body when a request was made.
fn exchange(data: &[u8]) -> Option<(StatusCode, String)> {
    let (head, body) = split_head(data);
    let head = String::from_utf8_lossy(head);
    let (line, header_text) = head.split_once('\n').unwrap_or((&head, ""));
    let mut words = line.split_whitespace();
    let (Some(method), Some(target)) = (words.next(), words.next()) else {
        return None;
    };
    let Ok(method) = Method::from_bytes(method.as_bytes()) else {
        return None;
    };
    if !target.starts_with('/') {
        return None;
    }
    let mut request = Request::builder().method(method.clone()).uri(target);
    let headers = header_lines(header_text);
    for (name, value) in &headers {
        request = request.header(name, value);
    }
    if method == Method::POST && !headers.contains_key(header::CONTENT_TYPE) {
        let kind = if target.starts_with("/track") {
            "application/x-www-form-urlencoded"
        } else {
            "application/json"
        };
        request = request.header(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static(kind),
        );
    }
    let Ok(mut request) = request.body(Body::from(body.to_vec())) else {
        return None;
    };
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 7], 4711))));

    let harness = harness();
    let router = harness.app.router.clone();
    Some(harness.runtime.block_on(async {
        let response = router.oneshot(request).await.expect("infallible");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 32 << 20)
            .await
            .expect("a finished body");
        assert!(!status.is_server_error(), "{status} for {target}");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains(SELLER), "a seller in the answer to {target}");
        (status, text)
    }))
}

fn split_head(data: &[u8]) -> (&[u8], &[u8]) {
    let at = data
        .windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| (i, 2))
        .or_else(|| {
            data.windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|i| (i, 4))
        });
    at.map_or((data, &[]), |(i, n)| (&data[..i], &data[i + n..]))
}

/// The track form: `Name: value` header lines (an `Origin`, a `Host`), a blank line, then the
/// urlencoded body, posted to `/track`.
///
/// # Panics
///
/// When an invariant breaks: that is the finding.
pub fn track_form(data: &[u8]) {
    let mut request = b"POST /track\n".to_vec();
    request.extend_from_slice(data);
    http_request(&request);
}

/// Every byte but an ASCII letter or digit as `%XX`, so the server reads back what was sent.
#[cfg(test)]
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn query_parameters_are_read_or_refused(
            from in prop_oneof![Just(i64::MIN), Just(i64::MAX), any::<i64>(), 0_i64..4],
            to in prop_oneof![Just(i64::MIN), Just(i64::MAX), any::<i64>(), 0_i64..4],
            resolution in "(15m|1h|6h|1d|7d|\\PC{0,6})",
            spark in prop_oneof![any::<u32>(), 0_u32..60],
            ids in "[0-9a-f,% ]{0,80}",
            cursor in "[0-9a-fx+.-]{0,40}",
            unit in "(base|divine|auto|\\PC{0,6})",
            twice in any::<bool>(),
        ) {
            let id = "02a72e8f1b122eb4446a7c283853dfd2";
            for request in [
                format!("GET /api/v1/searches/{id}/history?from={from}&to={to}&resolution={resolution}\n\n"),
                format!("GET /api/v1/latest?ids={ids}&spark={spark}\n\n"),
                format!("GET /api/v1/leagues/poe2/Fuzz%20League/searches?cursor={cursor}&limit={spark}\n\n"),
                format!("GET /s/{id}?range={resolution}&unit={unit}\n\n"),
                format!("GET /compare?ids={ids}&unit={unit}\n\n"),
                format!("GET /fragments/tiles?ids={ids}\n\n"),
            ] {
                http_request(request.as_bytes());
            }
            // Empty and repeated values; a refusal never repeats what was sent.
            let second = if twice { format!("&unit={unit}") } else { String::new() };
            for request in [
                format!("GET /s/{id}?unit={second}\n\n"),
                format!("GET /s/{id}?unit={unit}{second}\n\n"),
                format!("GET /compare?ids={id},{id}&unit={unit}{second}\n\n"),
            ] {
                http_request(request.as_bytes());
            }
            let sent = format!("zz{unit}qq");
            let encoded = percent_encode(&sent);
            let html = sent
                .replace('&', "&#38;")
                .replace('<', "&#60;")
                .replace('>', "&#62;")
                .replace('"', "&#34;")
                .replace('\'', "&#39;");
            for probe in [
                format!("GET /s/{id}?unit={encoded}\n\n"),
                format!("GET /compare?ids={id},{id}&unit={encoded}\n\n"),
            ] {
                if let Some((status, text)) = exchange(probe.as_bytes()) {
                    let echoed = text.contains(&sent) || text.contains(&html);
                    prop_assert!(status != StatusCode::BAD_REQUEST || !echoed);
                }
            }
        }

        #[test]
        fn any_form_body_is_read_or_refused(body in prop::collection::vec(any::<u8>(), 0..200)) {
            let mut data = b"Host: localhost\n\n".to_vec();
            data.extend(body);
            track_form(&data);
        }
    }

    #[test]
    fn the_corpus_passes() {
        for target in ["http_request", "track_form"] {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fuzz/corpus")
                .join(target);
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{dir:?}: {e}")) {
                let data = std::fs::read(entry.unwrap().path()).unwrap();
                if target == "track_form" {
                    track_form(&data);
                } else {
                    http_request(&data);
                }
            }
        }
    }
}
