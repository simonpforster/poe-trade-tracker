//! The scheduler, demand flush, fill and league sync against in-memory stand-ins.

use std::sync::Arc;
use std::time::Duration;

use poe_trade_tracker_domain::Realm;
use poe_trade_tracker_domain::league::League;
use poe_trade_tracker_domain::refresh::MIN_REFRESH_GAP_S;
use poe_trade_tracker_domain::search::Search;
use poe_trade_tracker_domain::state::SearchState;
use serde_json::json;

use super::demand::{DemandCounter, DemandFlush, MAX_CLIENTS_PER_SEARCH};
use super::fill::{FillConfig, NoRatesFill};
use super::league_sync::LeagueSync;
use super::scheduler::{
    DORMANT_AFTER_S, SCHEDULED_SHARE, Scheduler, Step, Tier, stretch_factor, stretched_interval_s,
};
use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::demand::{ClientKey, DemandRecorder};
use crate::port::search_repo::{DueSearch, SearchId, SearchRepository};
use crate::port::snapshot_repo::{SnapshotId, StoredListing, UnpricedSnapshot};
use crate::port::status::TradeState;
use crate::port::trade_search::{TradeError, TradePriority};
use crate::testing::{
    FixedBudget, FixedClock, FixedTradeStatus, MemLeagues, MemSearches, MemSnapshots,
    RecordingPricing, StubLeagues, StubRateSource,
};
use crate::usecase::pricing::PricingError;
use crate::usecase::status::{ReadStatus, SchedulerReport, StatusService};

const NOW: i64 = 1_800_000_000;

fn search(n: i64, score: i64) -> DueSearch {
    let query = json!({"query": {"type": format!("Orb {n}")}});
    DueSearch {
        id: SearchId(n),
        search: Search::new(Realm::Poe2, League::new("Fate").unwrap(), query).unwrap(),
        state: SearchState::Active,
        interval_s: 86_400,
        next_due: NOW - 10 * n,
        last_view: NOW - 3_600,
        demand_score: score,
    }
}

struct Rig {
    searches: Arc<MemSearches>,
    pricing: Arc<RecordingPricing>,
    clock: Arc<FixedClock>,
    scheduler: Scheduler,
}

fn rig(per_hour: f64) -> Rig {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let pricing = Arc::new(RecordingPricing::new(searches.clone(), clock.clone()));
    let scheduler = Scheduler::new(
        searches.clone(),
        pricing.clone(),
        Arc::new(FixedBudget::of(per_hour)),
        clock.clone(),
    );
    Rig {
        searches,
        pricing,
        clock,
        scheduler,
    }
}

#[test]
fn tiers_follow_the_demand_score() {
    let tiers: Vec<_> = [100, 20, 19, 10, 8, 7, 1, 0]
        .map(|s| Tier::for_score(s).interval_s())
        .to_vec();
    assert_eq!(
        tiers,
        [
            10_800, 10_800, 21_600, 21_600, 21_600, 86_400, 86_400, 86_400
        ]
    );
}

#[test]
fn no_score_earns_an_interval_under_the_floor() {
    for score in (-5..1_000).chain([i64::MAX]) {
        assert!(Tier::for_score(score).interval_s() >= MIN_REFRESH_GAP_S);
    }
    // A stretch under 1 can't happen, but must not break the floor if it did.
    assert_eq!(stretched_interval_s(Tier::Hours3, 0.5), MIN_REFRESH_GAP_S);
    assert_eq!(stretched_interval_s(Tier::Hours3, 0.0), MIN_REFRESH_GAP_S);
}

#[test]
fn the_stretch_is_one_until_demand_exceeds_the_share() {
    // 66.7 an hour: 100 at 3 h (33.3), 100 at 6 h (16.7), 400 at 24 h (16.7).
    let mut scores = vec![20; 100];
    scores.extend([8; 100]);
    scores.extend([1; 400]);
    assert!((stretch_factor(&scores, 67.5) - 1.0).abs() < 1e-9);
    // Twice the searches at every tier: twice the intervals, the same ratios.
    let doubled: Vec<i64> = scores.iter().chain(&scores).copied().collect();
    let stretch = stretch_factor(&doubled, 67.5);
    assert!((stretch - 2.0 * 66.67 / 67.5).abs() < 0.05, "{stretch}");
    assert_eq!(stretched_interval_s(Tier::Hours3, 2.0), 21_600);
    assert_eq!(stretched_interval_s(Tier::Hours24, 1.0), 86_400);
}

#[tokio::test]
async fn pace_is_the_scheduled_share_of_the_budget() {
    let r = rig(90.0);
    let pace = r.scheduler.pace().as_secs_f64();
    assert!(
        (pace - 3_600.0 / (90.0 * SCHEDULED_SHARE)).abs() < 1e-6,
        "{pace}"
    );
    // Unknown limits: a conservative fallback, not a burst.
    let unknown = Scheduler::new(
        r.searches.clone(),
        r.pricing.clone(),
        Arc::new(FixedBudget(std::sync::Mutex::new(None))),
        r.clock.clone(),
    );
    assert!(unknown.pace() >= Duration::from_secs(60));
}

#[tokio::test]
async fn prices_the_longest_overdue_in_the_background_lane_with_its_tier() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    r.searches.add(search(2, 60));
    r.searches.add(search(3, 0));
    // Longest overdue is the one with the highest id here (next_due = NOW - 10n).
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(3)));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(2)));
    let calls = r.pricing.calls.lock().unwrap().clone();
    assert_eq!(calls[0].1, 86_400);
    assert_eq!(calls[1].1, 10_800, "a score of 60 is the 3 hour tier");
    assert!(calls.iter().all(|c| c.2 == TradePriority::Background));
    assert_eq!(r.searches.get(SearchId(2)).unwrap().next_due, NOW + 10_800);
}

#[tokio::test]
async fn stretches_every_interval_when_demand_exceeds_the_budget() {
    // 12 searches at 3 h is 4 an hour against the smallest share, 1.
    let r = rig(1.0);
    for n in 1..=12 {
        r.searches.add(search(n, 50));
    }
    r.scheduler.step().await;
    let interval = r.pricing.calls.lock().unwrap()[0].1;
    assert!((43_200..=43_201).contains(&interval), "{interval}");
}

#[tokio::test]
async fn publishes_the_stretch_it_priced_with() {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let report = Arc::new(SchedulerReport::default());
    let scheduler = Scheduler::new(
        searches.clone(),
        Arc::new(RecordingPricing::new(searches.clone(), clock.clone())),
        Arc::new(FixedBudget::of(1.0)),
        clock,
    )
    .with_report(report.clone());
    for n in 1..=12 {
        searches.add(search(n, 50));
    }
    scheduler.step().await;
    let status = StatusService::new(
        Arc::new(FixedTradeStatus(TradeState::default())),
        report,
        Arc::new(FixedClock::at(NOW)),
    )
    .status();
    let seen = status.scheduler.observed.unwrap();
    assert!(status.scheduler.running);
    assert!((seen.demand_per_hour - 4.0).abs() < 1e-9);
    assert!((seen.share_per_hour - 1.0).abs() < 1e-9);
    assert!((seen.stretch_factor - 4.0).abs() < 1e-9);
    assert_eq!(seen.at, NOW);
}

#[tokio::test]
async fn idle_when_nothing_is_due() {
    let r = rig(90.0);
    let mut later = search(1, 0);
    later.next_due = NOW + 5;
    r.searches.add(later);
    assert_eq!(r.scheduler.step().await, Step::Idle);
    assert!(r.pricing.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_short_page_does_not_mean_nothing_is_due() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    // The repository skipped bad rows and returned nothing for two pages.
    *r.searches.hidden_pages.lock().unwrap() = 2;
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
}

#[tokio::test]
async fn a_search_unviewed_for_14_days_goes_dormant_and_costs_no_slot() {
    let r = rig(90.0);
    let mut old = search(1, 0);
    old.last_view = NOW - DORMANT_AFTER_S - 1;
    old.next_due = NOW - 1_000;
    r.searches.add(old);
    r.searches.add(search(2, 0));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(2)));
    assert_eq!(
        r.searches.get(SearchId(1)).unwrap().state,
        SearchState::Dormant
    );
    let calls = r.pricing.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "the dormant search wasn't priced");
}

#[tokio::test]
async fn viewed_13_days_ago_stays_at_24_hours() {
    let r = rig(90.0);
    let mut s = search(1, 0);
    s.last_view = NOW - 13 * 86_400;
    r.searches.add(s);
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    assert_eq!(r.pricing.calls.lock().unwrap()[0].1, 86_400);
}

#[tokio::test]
async fn an_open_breaker_holds_the_schedule_without_a_send_or_a_failure() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    let due = r.searches.get(SearchId(1)).unwrap().next_due;
    let open = || {
        Err(PricingError::Trade(TradeError::CircuitOpen {
            retry_after_secs: 42,
        }))
    };
    r.pricing.script.lock().unwrap().extend([open(), open()]);
    for _ in 0..2 {
        assert_eq!(
            r.scheduler.step().await,
            Step::BreakerOpen {
                pause: Duration::from_secs(42)
            }
        );
    }
    // Held searches keep their place, and no failure was counted: the first real failure
    // backs off by the base.
    assert_eq!(r.searches.get(SearchId(1)).unwrap().next_due, due);
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Trade(TradeError::Unavailable(
            "down".into(),
        ))));
    let Step::Retry { retry_in_s, .. } = r.scheduler.step().await else {
        panic!("expected a retry");
    };
    assert_eq!(retry_in_s, 60);
}

#[tokio::test]
async fn a_refused_slot_is_not_counted_as_sent() {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let report = Arc::new(SchedulerReport::default());
    let pricing = Arc::new(RecordingPricing::new(searches.clone(), clock.clone()));
    let scheduler = Scheduler::new(
        searches.clone(),
        pricing.clone(),
        Arc::new(FixedBudget::of(90.0)),
        clock.clone(),
    )
    .with_report(report.clone());
    searches.add(search(1, 0));
    pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Trade(TradeError::CircuitOpen {
            retry_after_secs: 5,
        })));
    let sent = || {
        StatusService::new(
            Arc::new(FixedTradeStatus(TradeState::default())),
            report.clone(),
            clock.clone(),
        )
        .status()
        .scheduler
        .scheduled_last_hour
    };
    assert!(matches!(scheduler.step().await, Step::BreakerOpen { .. }));
    assert_eq!(sent(), 0);
    assert!(matches!(scheduler.step().await, Step::Priced(_)));
    assert_eq!(sent(), 1);
}

#[tokio::test]
async fn a_trade_failure_defers_with_a_growing_backoff() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    let down = || Err(PricingError::Trade(TradeError::Unavailable("down".into())));
    r.pricing
        .script
        .lock()
        .unwrap()
        .extend([down(), down(), down()]);
    let mut waits = Vec::new();
    for _ in 0..3 {
        let Step::Retry {
            retry_in_s, pause, ..
        } = r.scheduler.step().await
        else {
            panic!("expected a retry");
        };
        assert_eq!(pause, None);
        let due = r.searches.get(SearchId(1)).unwrap().next_due;
        assert_eq!(due, r.clock.now() + i64::try_from(retry_in_s).unwrap());
        waits.push(retry_in_s);
        r.clock.set(due);
    }
    assert_eq!(waits, [60, 120, 240]);
    // Not due again until the backoff has passed.
    r.clock.set(NOW);
    assert_eq!(r.scheduler.step().await, Step::Idle);
    // Success resets the count.
    r.clock.set(NOW + 10_000);
    assert!(matches!(r.scheduler.step().await, Step::Priced(_)));
    r.pricing.script.lock().unwrap().push_back(down());
    r.clock.set(NOW + 100_000);
    let Step::Retry { retry_in_s, .. } = r.scheduler.step().await else {
        panic!("expected a retry");
    };
    assert_eq!(retry_in_s, 60);
}

#[tokio::test]
async fn a_rate_limit_holds_the_whole_loop() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Trade(TradeError::RateLimited {
            retry_after_secs: 900,
        })));
    let step = r.scheduler.step().await;
    assert_eq!(step.pause(), Duration::from_mins(15));
    assert!(matches!(
        step,
        Step::Retry {
            retry_in_s: 900,
            ..
        }
    ));
}

#[tokio::test]
async fn a_duplicate_snapshot_is_ignored() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Repo(RepoError::Duplicate("x".into()))));
    assert_eq!(r.scheduler.step().await, Step::Duplicate(SearchId(1)));
    assert_eq!(r.searches.get(SearchId(1)).unwrap().next_due, NOW + 86_400);
}

#[tokio::test]
async fn a_search_under_the_floor_is_held_out_and_the_slot_goes_on_to_the_next() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    r.searches.add(search(2, 0));
    let earliest = NOW + 5_000;
    // Search 2 is the longest overdue, so it is tried first.
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::TooSoon { earliest }));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    assert_eq!(r.searches.get(SearchId(2)).unwrap().next_due, earliest);
    assert_eq!(r.scheduler.step().await, Step::Idle);
}

#[tokio::test]
async fn a_slot_looks_past_a_busy_search_and_gives_up_after_many_held_ones() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    r.searches.add(search(2, 0));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::InFlight));
    assert_eq!(r.scheduler.step().await, Step::Priced(SearchId(1)));
    let busy = r.searches.get(SearchId(2)).unwrap();
    assert_eq!(busy.next_due, NOW - 20, "left as it was");

    let r = rig(90.0);
    for n in 1..=105 {
        r.searches.add(search(n, 0));
        r.pricing
            .script
            .lock()
            .unwrap()
            .push_back(Err(PricingError::TooSoon { earliest: NOW + 99 }));
    }
    assert!(matches!(r.scheduler.step().await, Step::Held(_)));
    assert_eq!(
        r.pricing.calls.lock().unwrap().len(),
        101,
        "100 looked past, then one"
    );
}

#[tokio::test]
async fn a_held_or_busy_search_is_no_send_and_a_busy_one_is_left_alone() {
    let clock = Arc::new(FixedClock::at(NOW));
    let searches = Arc::new(MemSearches::default());
    let report = Arc::new(SchedulerReport::default());
    let pricing = Arc::new(RecordingPricing::new(searches.clone(), clock.clone()));
    let scheduler = Scheduler::new(
        searches.clone(),
        pricing.clone(),
        Arc::new(FixedBudget::of(90.0)),
        clock,
    )
    .with_report(report.clone());
    let sends = || {
        StatusService::new(
            Arc::new(FixedTradeStatus(TradeState::default())),
            report.clone(),
            Arc::new(FixedClock::at(NOW)),
        )
        .status()
        .scheduler
        .scheduled_last_hour
    };
    searches.add(search(1, 0));
    pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::TooSoon { earliest: NOW + 99 }));
    assert_eq!(scheduler.step().await, Step::Idle);
    assert_eq!(sends(), 0, "held: nothing reached the site");

    searches.add(search(2, 0));
    let before = searches.get(SearchId(2)).unwrap().next_due;
    pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::InFlight));
    assert_eq!(scheduler.step().await, Step::Busy(SearchId(2)));
    assert_eq!(searches.get(SearchId(2)).unwrap().next_due, before);
    assert_eq!(sends(), 0, "busy: nothing reached the site");

    assert_eq!(scheduler.step().await, Step::Priced(SearchId(2)));
    assert_eq!(sends(), 1);
}

#[tokio::test]
async fn views_count_once_per_client_and_day_and_flush_as_growth() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let a = ClientKey::from_ip("192.0.2.1".parse().unwrap());
    let b = ClientKey::from_ip("192.0.2.2".parse().unwrap());
    for _ in 0..5 {
        counter.record_view(SearchId(1), a.clone());
    }
    counter.record_view(SearchId(1), b.clone());
    counter.record_view(SearchId(2), a.clone());
    let mut changes = counter.take_changes();
    assert_eq!(changes.len(), 1);
    changes[0].1.sort_by_key(|d| d.search);
    let counts: Vec<_> = changes[0]
        .1
        .iter()
        .map(|d| (d.search.0, d.clients))
        .collect();
    assert_eq!(counts, [(1, 2), (2, 1)]);
    assert!(counter.take_changes().is_empty(), "nothing grew");
    counter.record_view(SearchId(2), b.clone());
    let again = counter.take_changes();
    assert_eq!(again[0].1.len(), 1);
    assert_eq!(again[0].1[0].clients, 2);
    // A new day starts a new count.
    clock.set(NOW + 86_400);
    counter.record_view(SearchId(1), a.clone());
    let next = counter.take_changes();
    assert_eq!(next[0].0, (NOW + 86_400).div_euclid(86_400));
    assert_eq!(next[0].1[0].clients, 1);
}

#[test]
fn clients_are_capped_per_search() {
    let counter = DemandCounter::new(Arc::new(FixedClock::at(NOW)));
    for n in 0..u32::try_from(MAX_CLIENTS_PER_SEARCH + 50).unwrap() {
        counter.record_view(
            SearchId(1),
            ClientKey::from_ip(std::net::Ipv4Addr::from(n).into()),
        );
    }
    assert_eq!(
        counter.take_changes()[0].1[0].clients as usize,
        MAX_CLIENTS_PER_SEARCH
    );
}

#[tokio::test]
async fn the_flush_writes_growth_and_retries_what_failed() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let repo = Arc::new(MemSearches::default());
    let flush = DemandFlush::new(
        counter.clone(),
        repo.clone(),
        clock.clone(),
        Arc::new(FixedBudget::of(90.0)),
    );
    let day = NOW.div_euclid(86_400);

    counter.record_view(
        SearchId(1),
        ClientKey::from_ip("192.0.2.1".parse().unwrap()),
    );
    *repo.fail_demand.lock().unwrap() = true;
    assert!(flush.flush().await.is_err());
    *repo.fail_demand.lock().unwrap() = false;
    flush.flush().await.unwrap();
    // Nothing new: still called, with no counts, so scores age.
    flush.flush().await.unwrap();
    let calls = repo.demand.lock().unwrap().clone();
    assert_eq!(calls, [(day, vec![(1, 1)]), (day, vec![])]);
}

#[test]
fn a_delegated_view_and_a_keepalive_touch_a_search_and_an_ip_view_does_not() {
    let demand = DemandCounter::new(Arc::new(FixedClock::at(NOW)));
    let service: Arc<str> = Arc::from("queue");
    let ip = ClientKey::from_ip("192.0.2.1".parse().unwrap());
    demand.record_view(SearchId(1), ip);
    assert_eq!(demand.take_touches().len(), 0);
    demand.record_view(SearchId(2), ClientKey::delegated(&service, [1; 16]));
    demand.record_keepalive(SearchId(3));
    let mut touched: Vec<_> = demand
        .take_touches()
        .into_iter()
        .map(|(_, id)| id.0)
        .collect();
    touched.sort_unstable();
    assert_eq!(touched, [2, 3]);
    assert_eq!(demand.take_touches().len(), 0, "taken once");
    // A keepalive alone is no visitor; the delegated view is one.
    let changes = demand.take_changes();
    let counted: Vec<_> = changes[0]
        .1
        .iter()
        .map(|d| (d.search.0, d.clients))
        .collect();
    assert!(counted.contains(&(1, 1)) && counted.contains(&(2, 1)));
    assert!(!counted.iter().any(|(id, _)| *id == 3));
    // The same user twice is one visitor; two services' users don't collide.
    let other: Arc<str> = Arc::from("other");
    demand.record_view(SearchId(2), ClientKey::delegated(&service, [1; 16]));
    demand.record_view(SearchId(2), ClientKey::delegated(&other, [1; 16]));
    assert_eq!(demand.take_changes()[0].1[0].clients, 2);
}

#[tokio::test]
async fn the_flush_writes_touches_first_and_gives_them_back_when_writing_fails() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let repo = Arc::new(MemSearches::default());
    let flush = DemandFlush::new(
        counter.clone(),
        repo.clone(),
        clock,
        Arc::new(FixedBudget::of(90.0)),
    );
    counter.record_keepalive(SearchId(4));
    counter.record_view(
        SearchId(5),
        ClientKey::from_ip("192.0.2.9".parse().unwrap()),
    );
    *repo.fail_touches.lock().unwrap() = true;
    assert!(flush.flush().await.is_err());
    // The views were still written; the touches wait.
    let written = repo.demand.lock().unwrap().clone();
    assert_eq!(written, [(NOW.div_euclid(86_400), vec![(5, 1)])]);
    *repo.fail_touches.lock().unwrap() = false;
    flush.flush().await.unwrap();
    flush.flush().await.unwrap();
    let touches = repo.touches.lock().unwrap().clone();
    assert_eq!(touches, [vec![SearchId(4)]], "once, after the retry");
}

#[tokio::test]
async fn a_failed_pull_forward_is_retried_by_the_next_flush() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let repo = Arc::new(MemSearches::default());
    let flush = DemandFlush::new(
        counter.clone(),
        repo.clone(),
        clock,
        Arc::new(FixedBudget::of(90.0)),
    );
    counter.record_view(
        SearchId(7),
        ClientKey::from_ip("192.0.2.9".parse().unwrap()),
    );
    *repo.fail_pulls.lock().unwrap() = 1;
    flush.flush().await.unwrap();
    assert_eq!(repo.pulls.lock().unwrap().len(), 0);
    // Nothing new grew, yet the search is tried again.
    flush.flush().await.unwrap();
    let pulls = repo.pulls.lock().unwrap().clone();
    assert_eq!(pulls.len(), 1);
    assert_eq!(pulls[0].1, [SearchId(7)]);
    flush.flush().await.unwrap();
    assert_eq!(repo.pulls.lock().unwrap().len(), 1, "and then not again");
}

#[tokio::test]
async fn ids_of_resolves_against_the_rows() {
    let repo = MemSearches::default();
    repo.add(search(1, 0));
    let known = search(1, 0).search.public_id();
    let found = repo.ids_of(&[known, [0; 16]]).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[&known], SearchId(1));
}

#[tokio::test]
async fn the_flush_pulls_forward_with_the_tiers_stretched_by_the_load() {
    let clock = Arc::new(FixedClock::at(NOW));
    let counter = Arc::new(DemandCounter::new(clock.clone()));
    let repo = Arc::new(MemSearches::default());
    // 67.5 an hour scheduled, and 100 searches at 3 hours: 33 an hour, no stretch.
    let flush = DemandFlush::new(
        counter.clone(),
        repo.clone(),
        clock.clone(),
        Arc::new(FixedBudget::of(90.0)),
    );
    for n in 0..100 {
        repo.add(search(n, 60));
    }
    // Nothing grew: no pull, so a quiet flush never takes the write lock for it.
    flush.flush().await.unwrap();
    assert_eq!(repo.pulls.lock().unwrap().len(), 0);
    let viewer = ClientKey::from_ip("192.0.2.1".parse().unwrap());
    counter.record_view(SearchId(3), viewer.clone());
    flush.flush().await.unwrap();
    let pulls = repo.pulls.lock().unwrap().clone();
    assert_eq!(pulls[0].1, [SearchId(3)], "only the search that grew");
    let intervals: Vec<(i64, u32)> = pulls[0]
        .0
        .iter()
        .map(|b| (b.min_score, b.interval_s))
        .collect();
    assert_eq!(intervals, [(20, 10_800), (8, 21_600)]);

    // More load than the budget holds: every interval stretches.
    let busy = DemandFlush::new(
        counter.clone(),
        repo.clone(),
        clock,
        Arc::new(FixedBudget::of(30.0)),
    );
    counter.record_view(SearchId(4), viewer);
    busy.flush().await.unwrap();
    let pulls = repo.pulls.lock().unwrap().clone();
    let expected = stretched_interval_s(Tier::Hours3, (100.0 / 3.0) / 22.5);
    assert!(pulls[1].0[0].interval_s.abs_diff(expected) <= 1);
    assert!(pulls[1].0[0].interval_s > 10_800, "stretched, not floored");
}

fn unpriced(listings: &[(f64, &str, Option<f64>)]) -> UnpricedSnapshot {
    UnpricedSnapshot {
        id: SnapshotId(1),
        realm: Realm::Poe2,
        league: League::new("Fate").unwrap(),
        taken_at: NOW - 3_600,
        listings: listings
            .iter()
            .enumerate()
            .map(|(i, (amount, currency, rate))| StoredListing {
                rank: u32::try_from(i).unwrap() + 1,
                listing_id: format!("id{i}"),
                listed_at: None,
                amount: *amount,
                currency: (*currency).into(),
                rate: *rate,
                item: None,
            })
            .collect(),
    }
}

fn filler(rates: StubRateSource, snap: UnpricedSnapshot) -> (NoRatesFill, Arc<MemSnapshots>) {
    let snapshots = Arc::new(MemSnapshots::default());
    snapshots.unpriced.lock().unwrap().push(snap);
    let fill = NoRatesFill::new(
        snapshots.clone(),
        Arc::new(rates),
        Arc::new(FixedClock::at(NOW)),
        FillConfig {
            deadline_s: 7 * 86_400,
            batch: 5,
            retry_after_s: 3_600,
        },
    );
    (fill, snapshots)
}

#[tokio::test]
async fn the_fill_prices_from_history_and_reranks() {
    // 2 divine = 600, 7 exalted, 3 chaos = 30: cheapest first after conversion.
    let snap = unpriced(&[
        (2.0, "divine", None),
        (7.0, "exalted", Some(1.0)),
        (3.0, "chaos", None),
    ]);
    let (fill, snapshots) = filler(
        StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)]),
        snap,
    );
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (1, 0));
    let (id, f) = snapshots.filled.lock().unwrap()[0].clone();
    assert_eq!(id, SnapshotId(1));
    assert_eq!(f.median, 30.0);
    assert_eq!(f.cheapest, 7.0);
    assert_eq!(f.base_per_divine, 300.0);
    assert_eq!(
        f.listings,
        [(2, Some(1.0)), (3, Some(10.0)), (1, Some(300.0))]
    );
    assert_eq!(f.unconverted, 0);
    // Frozen: not offered again.
    assert_eq!(fill.run().await.unwrap().filled, 0);
}

#[tokio::test]
async fn a_listing_history_cannot_price_leaves_the_snapshot_a_gap_and_waits_to_retry() {
    let snap = unpriced(&[(1.0, "mirror", None), (7.0, "exalted", Some(1.0))]);
    let (fill, snapshots) = filler(StubRateSource::with(Realm::Poe2, 300.0, &[]), snap);
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (0, 1));
    assert!(snapshots.filled.lock().unwrap().is_empty());
    // Not asked again straight away.
    assert_eq!(fill.run().await.unwrap().skipped, 0);
}

#[tokio::test]
async fn the_fill_skips_snapshots_past_the_deadline() {
    let mut snap = unpriced(&[(7.0, "exalted", None)]);
    snap.taken_at = NOW - 8 * 86_400;
    let (fill, _) = filler(StubRateSource::with(Realm::Poe2, 300.0, &[]), snap);
    assert_eq!(fill.run().await.unwrap().filled, 0);
}

#[tokio::test]
async fn an_unreachable_source_stops_the_batch_without_giving_up() {
    let snap = unpriced(&[(7.0, "chaos", None)]);
    let down = StubRateSource(Err(crate::port::rate_source::RateError::Unavailable(
        "x".into(),
    )));
    let (fill, snapshots) = filler(down, snap);
    let report = fill.run().await.unwrap();
    assert_eq!((report.filled, report.skipped), (0, 0));
    assert!(snapshots.filled.lock().unwrap().is_empty());
}

struct LeagueRig {
    sync: LeagueSync,
    leagues: Arc<MemLeagues>,
    lists: Arc<StubLeagues>,
    clock: Arc<FixedClock>,
}

fn league_rig() -> LeagueRig {
    let lists = Arc::new(StubLeagues::new());
    let leagues = Arc::new(MemLeagues::default());
    let clock = Arc::new(FixedClock::at(NOW));
    let sync = LeagueSync::new(
        lists.clone(),
        lists.clone(),
        leagues.clone(),
        clock.clone(),
        3 * 86_400,
    );
    LeagueRig {
        sync,
        leagues,
        lists,
        clock,
    }
}

fn list(r: &LeagueRig, realm: Realm, names: &[&str]) {
    r.lists
        .trade
        .lock()
        .unwrap()
        .insert(realm, Ok(names.iter().map(|n| (*n).to_string()).collect()));
}

fn ended(r: &LeagueRig, name: &str) -> bool {
    r.leagues
        .rows
        .lock()
        .unwrap()
        .iter()
        .find(|l| l.league.as_str() == name)
        .unwrap()
        .ended_at
        .is_some()
}

#[tokio::test]
async fn leagues_listed_are_noted_with_duplicates_folded() {
    let r = league_rig();
    list(&r, Realm::Poe1, &["Standard", "Mirage", "Mirage", "Mirage"]);
    list(&r, Realm::Poe2, &["Fate"]);
    r.sync.run().await.unwrap();
    let rows = r.leagues.rows.lock().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|l| l.last_listed == Some(NOW)));
}

#[tokio::test]
async fn a_league_missing_for_the_grace_period_ends() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Standard"]);
    list(&r, Realm::Poe1, &["Mirage"]);
    r.sync.run().await.unwrap();

    r.clock.set(NOW + 2 * 86_400);
    list(&r, Realm::Poe2, &["Standard", "Dawn"]);
    assert!(
        r.sync.run().await.unwrap().is_empty(),
        "two days isn't enough"
    );

    r.clock.set(NOW + 3 * 86_400);
    let done = r.sync.run().await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].1.as_str(), "Fate");
    assert!(ended(&r, "Fate"));
    assert!(!ended(&r, "Dawn"));
    assert!(!ended(&r, "Standard"));
    assert!(
        !ended(&r, "Mirage"),
        "a failing realm list leaves its leagues alone"
    );
}

#[tokio::test]
async fn nothing_ends_on_an_empty_list_or_one_the_rate_source_still_calls_current() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Dawn"]);
    r.sync.run().await.unwrap();
    r.clock.set(NOW + 10 * 86_400);
    list(&r, Realm::Poe2, &[]);
    let none = r.sync.run().await.unwrap();
    assert_eq!(none.len(), 0);
    list(&r, Realm::Poe2, &["Dawn"]);
    r.lists
        .scout
        .lock()
        .unwrap()
        .insert(Realm::Poe2, vec!["Fate".into()]);
    r.sync.run().await.unwrap();
    assert!(!ended(&r, "Fate"));
    r.lists.scout.lock().unwrap().clear();
    r.sync.run().await.unwrap();
    assert!(ended(&r, "Fate"));
}

#[tokio::test]
async fn with_no_stored_rates_the_site_order_rule_applies_exactly() {
    // Site order: 7 chaos, 8 chaos, 9 chaos, 1 exalted, 2 exalted, then a mirror (6th).
    let mut rows: Vec<_> = (0..5)
        .map(|n| {
            (
                if n < 3 {
                    7.0 + f64::from(n)
                } else {
                    f64::from(n - 2)
                },
                if n < 3 { "chaos" } else { "exalted" },
                None,
            )
        })
        .collect();
    rows.push((1.0, "mirror", None));
    let (fill, snapshots) = filler(
        StubRateSource::with(Realm::Poe2, 300.0, &[("chaos", 10.0)]),
        unpriced(&rows),
    );
    assert_eq!(fill.run().await.unwrap().filled, 1);
    let (_, f) = snapshots.filled.lock().unwrap()[0].clone();
    assert_eq!(f.unconverted, 1);
    assert_eq!(
        f.listings.last(),
        Some(&(6, None)),
        "unconverted listings go last"
    );
    assert_eq!(f.median, 70.0, "5 cheapest: 1, 2, 70, 80, 90");
}

#[tokio::test]
async fn an_unrated_listing_among_the_sites_first_five_keeps_the_gap() {
    let snap = unpriced(&[
        (1.0, "exalted", None),
        (1.0, "mirror", None),
        (2.0, "exalted", None),
    ]);
    let (fill, snapshots) = filler(StubRateSource::with(Realm::Poe2, 300.0, &[]), snap);
    assert_eq!(fill.run().await.unwrap().skipped, 1);
    assert_eq!(snapshots.filled.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn a_storage_failure_after_the_search_defers_it_too() {
    let r = rig(90.0);
    r.searches.add(search(1, 0));
    r.pricing
        .script
        .lock()
        .unwrap()
        .push_back(Err(PricingError::Repo(RepoError::Database("busy".into()))));
    let step = r.scheduler.step().await;
    assert!(
        matches!(step, Step::Retry { retry_in_s: 60, .. }),
        "{step:?}"
    );
    assert_eq!(r.scheduler.step().await, Step::Idle);
}

#[tokio::test]
async fn nothing_ends_while_the_rate_source_list_is_down() {
    let r = league_rig();
    list(&r, Realm::Poe2, &["Fate", "Dawn"]);
    r.sync.run().await.unwrap();
    r.clock.set(NOW + 10 * 86_400);
    list(&r, Realm::Poe2, &["Dawn"]);
    *r.lists.scout_down.lock().unwrap() = true;
    let none = r.sync.run().await.unwrap();
    assert_eq!(none.len(), 0);
    assert!(!ended(&r, "Fate"));
}
