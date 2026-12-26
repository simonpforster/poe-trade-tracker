//! The pages over HTTP: a real server and `SQLite` file, data seeded through the repositories.

use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;

use poe_trade_tracker_adapter::config::{ApiConfig, AppConfig};
use poe_trade_tracker_adapter::inbound::http::{pages::PagesState, router};
use poe_trade_tracker_application::port::clock::SystemClock;
use poe_trade_tracker_application::port::league_repo::LeagueRepository;
use poe_trade_tracker_application::port::search_repo::{SearchRecord, SearchRepository};
use poe_trade_tracker_application::port::snapshot_repo::{
    ListingToStore, SearchUpdate, SellerAccount, SnapshotRepository, SnapshotToStore,
};
use poe_trade_tracker_application::port::trade_search::{
    SearchListings, TradeError, TradePriority,
};
use poe_trade_tracker_application::testing::{StubRateSource, listing};
use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::item::Item;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::snapshot::Outcome;
use poe_trade_tracker_domain::state::SearchState;

const SELLER: &str = "SecretSeller#4242";
const BUDGET: usize = 14 * 1024;
/// Uncompressed, so nothing balloons while compression hides it.
const RAW_CEILING: usize = 60 * 1024;
const VAAL: &str = "Fate of the Vaal";

#[path = "support/stack.rs"]
mod stack;
use stack::{Stack, public_hex};

struct Site {
    base: String,
    http: reqwest::Client,
    stack: Stack,
}

impl std::ops::Deref for Site {
    type Target = Stack;

    fn deref(&self) -> &Stack {
        &self.stack
    }
}

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

async fn site() -> Site {
    site_with(vec![], |_| {}).await
}

/// `answers` are what the stub trade site says to first snapshots, in order.
async fn site_with(
    answers: Vec<Result<SearchListings, TradeError>>,
    tune: impl FnOnce(&mut ApiConfig),
) -> Site {
    let stack = Stack::open(answers).await;
    let clock = Arc::new(SystemClock);
    let pricing = stack.pricing(StubRateSource::with(Realm::Poe2, 300.0, &[]), clock.clone());
    let mut config = AppConfig::default().api;
    tune(&mut config);
    let api = stack.api_state(Arc::new(pricing), clock, &config);
    let app = router(stack.pool.clone(), api.clone(), PagesState::new(api));
    Site {
        base: stack::serve(app).await,
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        stack,
    }
}

impl Site {
    async fn get(&self, path: &str) -> (reqwest::StatusCode, reqwest::header::HeaderMap, String) {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .unwrap();
        (
            response.status(),
            response.headers().clone(),
            response.text().await.unwrap(),
        )
    }

    /// A search in `realm`/`league` named `item`, with an hourly series over the last
    /// week and ten listings by `SELLER` in the last snapshot.
    async fn seed(&self, realm: Realm, league: &str, item: &str, base: f64) -> SearchRecord {
        self.seed_rated(realm, league, item, base, 2.0).await
    }

    /// A newer snapshot with no listings, so the latest one has no cheapest item.
    async fn without_item(&self, record: &SearchRecord) {
        let snapshot = SnapshotToStore {
            search: record.id,
            taken_at: now() - 10,
            outcome: Outcome::Priced,
            total: 1,
            median: Some(10.0),
            cheapest: Some(9.0),
            base_per_divine: Some(2.0),
            unconverted: 0,
            listings: vec![],
        };
        let next = SearchUpdate {
            state: SearchState::Active,
            next_due: now() + 3_600,
            interval_s: 10_800,
        };
        self.snapshots.append(&snapshot, next).await.unwrap();
    }

    async fn seed_rated(
        &self,
        realm: Realm,
        league: &str,
        item: &str,
        base: f64,
        per_divine: f64,
    ) -> SearchRecord {
        let search = Search::new(
            realm,
            League::new(league).unwrap(),
            json!({"query": {"type": item}}),
        )
        .unwrap();
        let record = self
            .searches
            .register(&search, 3_600, now() - 8 * 86_400)
            .await
            .unwrap()
            .search;
        let hours = 7 * 24;
        for h in (0..hours).rev() {
            let median = base + f64::from(h % 17);
            let listings = if h == 0 {
                (0..10)
                    .map(|n| ListingToStore {
                        listing_id: format!("{n:064x}"),
                        seller: Some(SellerAccount(SELLER.into())),
                        listed_at: Some(now() - 600),
                        amount: median / 2.0 + f64::from(n),
                        currency: "divine".into(),
                        rate: Some(per_divine),
                        item: (n == 0).then(|| {
                            Item::new(
                                Some("Grim <b>Feast"),
                                "Vaal Grim Feast",
                                None,
                                None,
                                Some("https://web.poecdn.com/g.png"),
                                [],
                            )
                            .unwrap()
                        }),
                    })
                    .collect()
            } else {
                vec![]
            };
            let snapshot = SnapshotToStore {
                search: record.id,
                taken_at: now() - i64::from(h) * 3_600 - 60,
                outcome: Outcome::Priced,
                total: 40 + u32::try_from(h % 9).unwrap(),
                median: Some(median),
                cheapest: Some(median - 1.0),
                base_per_divine: Some(per_divine),
                unconverted: 0,
                listings,
            };
            let next = SearchUpdate {
                state: SearchState::Active,
                next_due: now() + 3_600,
                interval_s: 10_800,
            };
            self.snapshots.append(&snapshot, next).await.unwrap();
        }
        self.searches
            .find(&record.public_id)
            .await
            .unwrap()
            .unwrap()
    }
}

fn gzipped(body: &str) -> usize {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(body.as_bytes()).unwrap();
    gz.finish().unwrap().len()
}

fn no_seller(body: &str) {
    assert!(
        !body.contains("SecretSeller"),
        "a seller name is on the page"
    );
    assert!(!body.contains("4242"), "a seller name is on the page");
}

#[tokio::test]
async fn the_home_shell_is_small_cacheable_and_works_without_script() {
    let site = site().await;
    let (status, headers, body) = site.get("/").await;
    assert_eq!(status, 200);
    assert!(body.contains(r#"action="/track""#), "the track form");
    assert!(body.contains(r#"<script src="/static/app.js" defer>"#));
    assert!(
        body.contains(r#"id="intro""#),
        "the explainer shows without script"
    );
    assert!(!body.contains(" onclick=") && !body.contains(" onload="));
    assert!(
        headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("max-age=300")
    );
    assert!(gzipped(&body) < BUDGET, "{} bytes gzipped", gzipped(&body));
    assert!(body.len() < RAW_CEILING, "{} bytes raw", body.len());
    assert!(body.len() < RAW_CEILING, "{} bytes raw", body.len());

    let etag = headers["etag"].to_str().unwrap().to_owned();
    let again = site
        .http
        .get(format!("{}/", site.base))
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 304);

    let listed = site
        .http
        .get(format!("{}/", site.base))
        .header("if-none-match", format!(r#""other", {etag}, "another""#))
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 304, "a list with the weak ETag in it");
    let star = site
        .http
        .get(format!("{}/", site.base))
        .header("if-none-match", "*")
        .send()
        .await
        .unwrap();
    assert_eq!(star.status(), 304);
}

#[tokio::test]
async fn the_home_page_links_leagues_that_exist() {
    let site = site().await;
    site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let (_, _, body) = site.get("/").await;
    assert!(
        body.contains(r#"href="/leagues/poe2/Fate%20of%20the%20Vaal""#),
        "{body}"
    );
}

#[tokio::test]
async fn the_script_is_served_and_the_demo_is_gone() {
    let site = site().await;
    let (status, headers, body) = site.get("/static/app.js").await;
    assert_eq!(status, 200);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    assert!(body.contains("localStorage"));
    assert!(body.len() < 10_000, "{} bytes", body.len());
    assert_eq!(site.get("/charts/demo").await.0, 404);
}

#[tokio::test]
async fn tiles_come_in_the_order_asked_with_sparkline_price_and_state() {
    let site = site().await;
    let a = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let b = site
        .seed_rated(Realm::Poe1, "Standard", "Chaos Orb", 5.0, 20.0)
        .await;
    let unknown = "0".repeat(32);
    let (status, headers, body) = site
        .get(&format!(
            "/fragments/tiles?ids={},{unknown},{}",
            public_hex(&b),
            public_hex(&a)
        ))
        .await;
    assert_eq!(status, 200);
    let (pb, pu, pa) = (
        body.find(&public_hex(&b)).unwrap(),
        body.find(&unknown).unwrap(),
        body.rfind(&public_hex(&a)).unwrap(),
    );
    assert!(pb < pu && pu < pa, "order of the request");
    assert!(body.contains("c-sp"), "a sparkline");
    assert!(body.contains("st-active") && body.contains("Unknown search"));
    assert!(
        body.contains(r#"alt="chaos""#) && body.contains(r#"alt="divine""#),
        "under a divine in the base currency, else in divine"
    );
    assert!(body.contains("https://web.poecdn.com/"), "icons");
    assert!(
        body.contains(
            r#"<img class="it" src="https://web.poecdn.com/g.png" alt="" width="24" height="24""#
        ) && body.contains("Grim ")
            && !body.contains("<b>Feast"),
        "the cheapest item's icon and name, escaped"
    );
    assert!(body.contains(r#"data-act="remove""#));
    assert!(
        headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("max-age=60")
    );
    no_seller(&body);
    assert!(
        site.demand.views.lock().unwrap().is_empty(),
        "a batch is not a view of each search"
    );
}

#[tokio::test]
async fn a_tile_without_a_cheapest_item_has_no_item_line() {
    let site = site().await;
    let a = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    site.without_item(&a).await;
    let (status, _, body) = site
        .get(&format!("/fragments/tiles?ids={}", public_hex(&a)))
        .await;
    assert_eq!(status, 200);
    assert!(body.contains("c-sp") && body.contains("t-price"));
    assert!(!body.contains(r#"class="it""#) && !body.contains("t-item"));

    let (_, _, compare) = {
        let b = site.seed(Realm::Poe2, VAAL, "Chaos Orb", 20.0).await;
        site.without_item(&b).await;
        site.get(&format!(
            "/compare?ids={},{}",
            public_hex(&a),
            public_hex(&b)
        ))
        .await
    };
    assert!(!compare.contains(r#"class="it""#));
}

#[tokio::test]
async fn tiles_reject_bad_and_too_many_ids() {
    let site = site().await;
    assert_eq!(
        site.get("/fragments/tiles?ids=nothex").await.0,
        200,
        "a stale entry is skipped"
    );
    let many = (0..25)
        .map(|n| format!("{n:032x}"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(
        site.get(&format!("/fragments/tiles?ids={many}")).await.0,
        400
    );
    let (status, _, body) = site.get("/fragments/tiles").await;
    assert_eq!(status, 200);
    assert!(body.contains("Nothing here yet"));
}

#[tokio::test]
async fn the_search_page_charts_lists_without_sellers_and_counts_the_view() {
    let site = site().await;
    let record = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let (status, headers, body) = site.get(&format!("/s/{}", public_hex(&record))).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(r#"<svg class="c-ch""#) && body.contains("c-sm"),
        "wide and compact"
    );
    assert!(body.contains("median"), "the text alternative");
    assert!(body.contains("Divine Orb") && body.contains(VAAL));
    assert!(
        body.contains(r#"alt="divine""#),
        "listed currency as an icon"
    );
    assert!(
        body.contains("https://web.poecdn.com/g.png")
            && body.contains("Grim ")
            && !body.contains("<b>Feast"),
        "the cheapest item's icon and name, escaped"
    );
    assert!(body.contains("Open it on the trade site"));
    assert!(body.contains(r#"id="watch-btn""#));
    assert!(
        headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("stale-while-revalidate")
    );
    no_seller(&body);
    assert!(
        gzipped(&body) < BUDGET,
        "{} bytes gzipped of {}",
        gzipped(&body),
        body.len()
    );
    assert_eq!(site.demand.views.lock().unwrap().len(), 1);

    // The chart ids stay unique with two renderings on the page.
    let ids: Vec<&str> = body
        .split("id=\"")
        .skip(1)
        .filter_map(|p| p.split('"').next())
        .collect();
    let mut unique = ids.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(ids.len(), unique.len(), "{ids:?}");
}

#[tokio::test]
async fn the_range_and_unit_switchers_are_plain_links_that_change_the_chart() {
    let site = site().await;
    let record = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let id = public_hex(&record);
    let (_, _, week) = site.get(&format!("/s/{id}")).await;
    for range in ["24h", "7d", "30d", "league"] {
        assert!(
            week.contains(&format!("/s/{id}?range={range}\"")),
            "{range}: the default unit has no parameter"
        );
    }
    assert!(week.contains(&format!("/s/{id}?range=7d&#38;unit=base")));
    assert!(week.contains(r#"aria-current="true">Auto"#));
    let (status, _, divine) = site.get(&format!("/s/{id}?range=24h&unit=divine")).await;
    assert_eq!(status, 200);
    assert!(divine.contains("CurrencyModValues"), "the axis icon");
    assert!(divine.contains(r#"aria-current="true">Divine"#));
    for range in ["30d", "league"] {
        assert_eq!(site.get(&format!("/s/{id}?range={range}")).await.0, 200);
    }
    assert_eq!(site.get(&format!("/s/{id}?range=1y")).await.0, 400);
    assert_eq!(site.get(&format!("/s/{id}?unit=gold")).await.0, 400);
    assert_eq!(site.get(&format!("/s/{id}?unit=auto")).await.0, 400);
}

#[tokio::test]
async fn the_automatic_unit_follows_the_series_and_an_override_wins() {
    let site = site().await;
    let cheap = site
        .seed_rated(Realm::Poe1, "Standard", "Chaos Orb", 5.0, 200.0)
        .await;
    let dear = site.seed(Realm::Poe2, VAAL, "Mirror", 100.0).await;
    let (_, _, page) = site.get(&format!("/s/{}", public_hex(&cheap))).await;
    assert!(page.contains("CurrencyRerollRare"), "chaos axis: {page}");
    let (_, _, page) = site
        .get(&format!("/s/{}?unit=divine", public_hex(&cheap)))
        .await;
    assert!(page.contains("CurrencyModValues"), "divine on request");
    let (_, _, page) = site.get(&format!("/s/{}", public_hex(&dear))).await;
    assert!(page.contains("CurrencyModValues"), "divine axis");
    let (_, _, page) = site
        .get(&format!("/s/{}?unit=base", public_hex(&dear)))
        .await;
    assert!(page.contains("CurrencyAddModToRare"), "exalted on request");
}

#[tokio::test]
async fn an_unknown_or_malformed_search_is_a_404_page() {
    let site = site().await;
    let (status, _, body) = site.get(&format!("/s/{}", "a".repeat(32))).await;
    assert_eq!(status, 404);
    assert!(body.contains("No search has this id"));
    assert_eq!(site.get("/s/short").await.0, 404);
    assert!(site.demand.views.lock().unwrap().is_empty());
}

#[tokio::test]
async fn user_derived_text_is_escaped_on_every_page() {
    let site = site().await;
    let nasty = r"<img src=x onerror=alert(1)>";
    let a = site.seed(Realm::Poe2, VAAL, nasty, 100.0).await;
    let b = site.seed(Realm::Poe2, VAAL, "Other", 90.0).await;
    let (ia, ib) = (public_hex(&a), public_hex(&b));
    for path in [
        format!("/s/{ia}"),
        format!("/fragments/tiles?ids={ia}"),
        format!("/compare?ids={ia},{ib}"),
        "/leagues/poe2/Fate%20of%20the%20Vaal".to_owned(),
    ] {
        let (status, _, body) = site.get(&path).await;
        assert_eq!(status, 200, "{path}");
        assert!(!body.contains("<img src=x"), "{path} has unescaped markup");
        assert!(
            body.contains("&lt;img") || body.contains("&#60;img"),
            "{path} shows it escaped"
        );
        no_seller(&body);
    }
}

#[tokio::test]
async fn compare_draws_two_to_five_searches_and_says_why_not_otherwise() {
    let site = site().await;
    let a = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let b = site.seed(Realm::Poe2, VAAL, "Chaos Orb", 20.0).await;
    let (ia, ib) = (public_hex(&a), public_hex(&b));
    let (status, headers, body) = site.get(&format!("/compare?ids={ia},{ib}")).await;
    assert_eq!(status, 200);
    assert!(body.contains("c-leg") && body.contains("Divine Orb") && body.contains("Chaos Orb"));
    assert_eq!(
        body.matches(r#"<img class="it" src="https://web.poecdn.com/g.png""#)
            .count(),
        2,
        "each series' cheapest item in the legend"
    );
    assert!(body.contains("ch-narrow") && body.contains("c-sm"));
    assert!(
        headers["cache-control"]
            .to_str()
            .unwrap()
            .contains("max-age=60")
    );
    no_seller(&body);
    assert!(
        site.demand.views.lock().unwrap().is_empty(),
        "compare is not a view"
    );

    assert_eq!(site.get(&format!("/compare?ids={ia}")).await.0, 400);
    assert_eq!(
        site.get(&format!("/compare?ids={ia},{ia}")).await.0,
        400,
        "twice is one"
    );
    assert_eq!(site.get("/compare").await.0, 400);
    assert_eq!(
        site.get(&format!("/compare?ids={ia},{}", "b".repeat(32)))
            .await
            .0,
        404
    );
    let six = (0..6)
        .map(|n| format!("{n:032x}"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(site.get(&format!("/compare?ids={six}")).await.0, 400);
}

#[tokio::test]
async fn comparing_across_games_uses_the_divine() {
    let site = site().await;
    let a = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let b = site
        .seed(Realm::Poe1, "Standard", "Divine Orb", 100.0)
        .await;
    let (status, _, body) = site
        .get(&format!(
            "/compare?ids={},{}",
            public_hex(&a),
            public_hex(&b)
        ))
        .await;
    assert_eq!(status, 200);
    assert!(body.contains("both games"));
    // Same label in two leagues: the league tells the legend entries apart.
    assert!(body.contains("Divine Orb (Standard)"));
}

#[tokio::test]
async fn browse_pages_by_keyset_and_sorts() {
    let site = site().await;
    for n in 0..15 {
        site.seed(
            Realm::Poe2,
            VAAL,
            &format!("Item {n:02}"),
            50.0 + f64::from(n),
        )
        .await;
    }
    site.seed(Realm::Poe1, "Standard", "Elsewhere", 5.0).await;
    let base = "/leagues/poe2/Fate%20of%20the%20Vaal";
    let (status, _, first) = site.get(base).await;
    assert_eq!(status, 200);
    assert_eq!(first.matches(r#"class="tile""#).count(), 12);
    assert!(first.contains("c-sp"));
    assert_eq!(
        first.matches(r#"<img class="it""#).count(),
        12,
        "an icon on each row"
    );
    assert_eq!(
        first
            .matches(r#"alt="" width="24" height="24" loading="lazy""#)
            .count(),
        8,
        "the first rows load at once, the rest lazily"
    );
    assert!(!first.contains("Elsewhere"));
    assert!(
        !first.contains(r#"data-act="remove""#),
        "no watch-list tools in a browse list"
    );
    let next = first
        .split("href=\"")
        .map(|p| p.split('"').next().unwrap())
        .find(|h| h.contains("after="))
        .expect("a next page")
        .replace("&#38;", "&");
    let (_, _, second) = site.get(&next).await;
    assert_eq!(second.matches(r#"class="tile""#).count(), 3);
    assert!(!second.contains("rel=\"next\""));
    assert!(second.contains("First page"));

    let (_, _, recent) = site.get(&format!("{base}?sort=recent")).await;
    assert!(recent.contains("Item 14"), "newest first");
    assert_eq!(site.get(&format!("{base}?sort=best")).await.0, 400);
    assert_eq!(site.get(&format!("{base}?after=zz")).await.0, 400);
    let viewed_token = next.split("after=").nth(1).unwrap();
    assert_eq!(
        site.get(&format!("{base}?sort=recent&after={viewed_token}"))
            .await
            .0,
        400,
        "a cursor belongs to its sort"
    );
    assert_eq!(site.get("/leagues/poe2/Nowhere").await.0, 404);
    assert_eq!(site.get("/leagues/pc/Standard").await.0, 404);
    assert!(
        site.demand.views.lock().unwrap().is_empty(),
        "browsing is not a view"
    );
}

const LINK: &str = "https://www.pathofexile.com/trade2/search/poe2/Fate%20of%20the%20Vaal?q=%7B%22query%22%3A%7B%22type%22%3A%22Mirror%22%7D%7D";

fn found() -> SearchListings {
    SearchListings {
        total: 3,
        listings: vec![
            listing("a1", 2.0, "divine", SELLER),
            listing("a2", 3.0, "divine", SELLER),
        ],
    }
}

impl Site {
    async fn track(&self, fields: &[(&str, &str)]) -> reqwest::Response {
        self.http
            .post(format!("{}/track", self.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(urlencoded(fields))
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn tracking_a_link_registers_prices_once_and_redirects_to_the_page() {
    let site = site_with(vec![Ok(found())], |_| {}).await;
    let response = site.track(&[("input", LINK)]).await;
    assert_eq!(response.status(), 303);
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    assert!(
        location.starts_with("/s/") && !location.contains('?'),
        "{location}"
    );
    assert_eq!(
        *site.trade.priorities.lock().unwrap(),
        [TradePriority::Interactive]
    );

    let (status, _, body) = site.get(&location).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("Mirror") && body.contains(r#"alt="divine""#),
        "priced at once"
    );
    no_seller(&body);

    // The same search again: the same page, no second trip to the trade site.
    let again = site.track(&[("input", LINK)]).await;
    assert_eq!(again.headers()["location"].to_str().unwrap(), location);
    assert_eq!(site.trade.priorities.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pasted_json_needs_its_game_and_league() {
    let site = site_with(vec![Ok(found())], |_| {}).await;
    let json = r#"{"query":{"type":"Mirror"}}"#;
    let missing = site
        .track(&[("input", json), ("realm", "poe2"), ("league", "")])
        .await;
    assert_eq!(missing.status(), 400);
    assert!(
        missing
            .text()
            .await
            .unwrap()
            .contains("needs a game and a valid league")
    );

    let ok = site
        .track(&[
            ("input", json),
            ("realm", "poe2"),
            ("league", "Fate of the Vaal"),
        ])
        .await;
    assert_eq!(ok.status(), 303);
    // The same search as the link above: one identity.
    let by_link = site.track(&[("input", LINK)]).await;
    assert_eq!(by_link.headers()["location"], ok.headers()["location"]);
}

#[tokio::test]
async fn a_bad_input_comes_back_with_the_reason_and_what_was_typed_escaped() {
    let site = site().await;
    let nasty = "<script>alert(1)</script>";
    let response = site.track(&[("input", nasty)]).await;
    assert_eq!(response.status(), 400);
    let body = response.text().await.unwrap();
    assert!(body.contains("not a Path of Exile trade site search link"));
    assert!(!body.contains("<script>alert"));
    assert!(body.contains("&#60;script&#62;alert"));
    assert_eq!(site.get("/track").await.0, 200);
}

#[tokio::test]
async fn the_game_and_league_fields_are_collapsed_until_json_is_pasted() {
    let site = site_with(vec![Ok(found())], |_| {}).await;
    let fresh = site.get("/track").await.2;
    assert!(
        fresh.contains(r#"<details class="json-opts">"#),
        "closed by default"
    );

    let json = r#"{"query":{"type":"Mirror"}}"#;
    let failed = site
        .track(&[("input", json), ("realm", "poe1"), ("league", "")])
        .await;
    assert_eq!(failed.status(), 400);
    let body = failed.text().await.unwrap();
    assert!(
        body.contains(r#"<details class="json-opts" open>"#),
        "open after a JSON error"
    );
    assert!(body.contains("needs a game and a valid league"));
    assert!(
        body.contains(r#"value="poe1" selected"#),
        "the game is kept"
    );

    let kept = site
        .track(&[
            ("input", json),
            ("realm", "poe2"),
            ("league", &"x".repeat(100)),
        ])
        .await;
    assert!(
        kept.text()
            .await
            .unwrap()
            .contains(&format!(r#"value="{}""#, "x".repeat(100)))
    );

    let link_error = site.track(&[("input", "https://example.com/x")]).await;
    let body = link_error.text().await.unwrap();
    assert!(
        body.contains(r#"<details class="json-opts">"#),
        "a link error leaves it closed"
    );
}

#[tokio::test]
async fn registering_too_many_new_searches_is_a_429_with_retry_after() {
    let site = site_with(vec![Ok(found()), Ok(found())], |c| {
        c.register_per_ip_hour = 1;
    })
    .await;
    assert_eq!(site.track(&[("input", LINK)]).await.status(), 303);
    let other = LINK.replace("Mirror", "Headhunter");
    let limited = site.track(&[("input", &other)]).await;
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().contains_key("retry-after"));
    assert!(
        limited
            .text()
            .await
            .unwrap()
            .contains("too many new searches")
    );
    // Registering one that is already tracked is a read: no limit applies.
    assert_eq!(site.track(&[("input", LINK)]).await.status(), 303);
}

#[tokio::test]
async fn the_interactive_budget_is_shared_with_the_api() {
    // One first snapshot an hour: the second new search is registered, but pending.
    let site = site_with(vec![Ok(found())], |c| c.interactive_per_hour = 1).await;
    site.track(&[("input", LINK)]).await;
    let other = LINK.replace("Mirror", "Headhunter");
    let response = site.track(&[("input", &other)]).await;
    assert_eq!(response.status(), 303);
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    let (_, _, body) = site.get(&location).await;
    assert!(body.contains("waiting for its first price"), "{body}");
    assert_eq!(site.trade.priorities.lock().unwrap().len(), 1);
}

fn urlencoded(fields: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let encode = |text: &str| {
        text.bytes().fold(String::new(), |mut out, b| {
            if b.is_ascii_alphanumeric() {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "%{b:02X}");
            }
            out
        })
    };
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

#[tokio::test]
async fn comparing_a_league_range_covers_every_leagues_span() {
    let site = site().await;
    let a = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let b = site.seed(Realm::Poe2, "Standard", "Chaos Orb", 20.0).await;
    let (status, _, body) = site
        .get(&format!(
            "/compare?ids={},{}&range=league",
            public_hex(&a),
            public_hex(&b)
        ))
        .await;
    assert_eq!(status, 200);
    assert!(body.contains("Divine Orb") && body.contains("Chaos Orb"));
}

#[tokio::test]
async fn every_page_carries_a_csp_that_allows_the_theme_script_by_hash() {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    let site = site().await;
    let record = site.seed(Realm::Poe2, VAAL, "Divine Orb", 100.0).await;
    let (_, headers, home) = site.get("/").await;
    let inline = home
        .split("<script>")
        .nth(1)
        .and_then(|rest| rest.split("</script>").next())
        .expect("an inline script");
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(inline.as_bytes()));
    let csp = headers["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains(&format!("script-src 'self' 'sha256-{hash}'")),
        "{csp}"
    );
    assert!(
        csp.contains("img-src 'self' data: https://web.poecdn.com;"),
        "{csp}"
    );
    assert!(csp.contains("frame-ancestors 'none'") && csp.contains("default-src 'self'"));
    assert_eq!(
        home.matches("<script").count(),
        2,
        "the theme script and app.js only"
    );

    for path in [
        format!("/s/{}", public_hex(&record)),
        "/track".to_owned(),
        "/leagues/poe2/Fate%20of%20the%20Vaal".to_owned(),
        format!("/fragments/tiles?ids={}", public_hex(&record)),
        "/s/nothing".to_owned(),
    ] {
        let (_, headers, _) = site.get(&path).await;
        assert!(headers.contains_key("content-security-policy"), "{path}");
        assert_eq!(headers["referrer-policy"], "same-origin", "{path}");
    }
}

#[tokio::test]
async fn an_ended_leagues_pages_chart_its_own_span() {
    let site = site().await;
    let a = site
        .seed(Realm::Poe2, "Old League", "Divine Orb", 100.0)
        .await;
    let b = site
        .seed(Realm::Poe2, "Old League", "Chaos Orb", 20.0)
        .await;
    site.leagues
        .mark_ended(
            Realm::Poe2,
            &League::new("Old League").unwrap(),
            now() - 3 * 86_400,
        )
        .await
        .unwrap();
    let (status, _, one) = site
        .get(&format!("/s/{}?range=league", public_hex(&a)))
        .await;
    assert_eq!(status, 200);
    assert!(
        one.contains("median"),
        "the span holds the first five days of data"
    );
    let (status, _, two) = site
        .get(&format!(
            "/compare?ids={},{}&range=league",
            public_hex(&a),
            public_hex(&b)
        ))
        .await;
    assert_eq!(status, 200);
    assert!(two.contains("Divine Orb") && two.contains("Chaos Orb"));
}

impl Site {
    async fn track_from(&self, headers: &[(&str, &str)]) -> reqwest::Response {
        let mut request = self
            .http
            .post(format!("{}/track", self.base))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(urlencoded(&[("input", LINK)]));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }
}

#[tokio::test]
async fn a_cross_site_form_post_is_refused_and_registers_nothing() {
    let site = site_with(vec![Ok(found()), Ok(found()), Ok(found())], |_| {}).await;
    let own = site.base.clone();
    for headers in [
        vec![("sec-fetch-site", "cross-site")],
        vec![("sec-fetch-site", "same-site")],
        vec![("sec-fetch-site", "cross-site"), ("origin", "OWN")],
        vec![("sec-fetch-site", "same-site"), ("origin", "OWN")],
        vec![("origin", "https://evil.example")],
        vec![("origin", "null")],
        vec![("origin", "http://127.0.0.1:1")],
    ] {
        let headers: Vec<_> = headers
            .into_iter()
            .map(|(n, v)| (n, if v == "OWN" { own.as_str() } else { v }))
            .collect();
        let response = site.track_from(&headers).await;
        assert_eq!(response.status(), 403, "{headers:?}");
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    assert!(
        site.trade.priorities.lock().unwrap().is_empty(),
        "nothing was registered"
    );

    // Its own page, a same-origin fetch, or no browser headers at all (a script) are fine.
    assert_eq!(
        site.track_from(&[("origin", &own), ("sec-fetch-site", "same-origin")])
            .await
            .status(),
        303
    );
    // A browser's form under `Referrer-Policy: same-origin` may still send `Origin: null`.
    assert_eq!(
        site.track_from(&[("origin", "null"), ("sec-fetch-site", "same-origin")])
            .await
            .status(),
        303
    );
    assert_eq!(site.track_from(&[("origin", &own)]).await.status(), 303);
    assert_eq!(
        site.track_from(&[("sec-fetch-site", "none")])
            .await
            .status(),
        303
    );
    assert_eq!(site.track_from(&[]).await.status(), 303);
}

#[tokio::test]
async fn a_form_that_cannot_be_read_says_so() {
    let site = site().await;
    let response = site
        .http
        .post(format!("{}/track", site.base))
        .header("content-type", "text/plain")
        .body("input=x")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains("couldn&#39;t be read")
    );
}
