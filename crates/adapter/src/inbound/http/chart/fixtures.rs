//! Deterministic series for the demo page and the golden tests.

use std::f64::consts::TAU;

use super::{Outcome, Point, Series, TimeRange};

/// 2026-12-22 00:00 UTC; fixtures never read the clock.
pub const NOW: i64 = 1_797_897_600;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

pub fn range(days: i64) -> TimeRange {
    TimeRange {
        from: NOW - days * DAY,
        to: NOW,
    }
}

struct Rng(u64);

impl Rng {
    /// Uniform in -1..1.
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        f64::from(u32::try_from(self.0 >> 33).unwrap_or(0)) / 1_073_741_824.0 - 1.0
    }
}

fn point(t: i64, median: f64, total: f64) -> Point {
    let round = |v: f64| (v * 10.0).round() / 10.0;
    Point {
        t,
        median: Some(round(median)),
        low: Some(round(median * 0.93)),
        high: Some(round(median * 1.12)),
        total: (1..=200u32)
            .find(|n| f64::from(*n) >= total.round())
            .unwrap_or(200),
        outcome: Outcome::Priced,
    }
}

fn gap(t: i64, outcome: Outcome) -> Point {
    Point {
        t,
        median: None,
        low: None,
        high: None,
        total: 0,
        outcome,
    }
}

/// Points every `step` seconds over the last `days`; `level` maps progress (0..1)
/// to a median and `outage` marks stretches by progress.
fn build(
    label: &str,
    days: i64,
    step: i64,
    seed: u64,
    level: impl Fn(f64) -> f64,
    outage: impl Fn(f64) -> Option<Outcome>,
) -> Series {
    let mut rng = Rng(seed);
    let count = days * DAY / step;
    let points = (0..=count)
        .map(|i| {
            let t = NOW - days * DAY + i * step;
            let progress = f64::from(i32::try_from(i).unwrap_or(0))
                / f64::from(i32::try_from(count).unwrap_or(1));
            let noise = rng.next();
            match outage(progress) {
                Some(outcome) => gap(t, outcome),
                None => point(
                    t,
                    level(progress) * (1.0 + 0.015 * noise),
                    30.0 + 12.0 * (progress * TAU * 7.0).sin() + 4.0 * rng.next(),
                ),
            }
        })
        .collect();
    Series {
        label: label.to_owned(),
        points,
    }
}

/// Seven days at 30 minutes: a currency-rate gap and a stretch with nothing listed.
pub fn week() -> Series {
    build(
        "Rare ring, life and resists",
        7,
        30 * 60,
        7,
        |p| 300.0 + 14.0 * (p * TAU * 7.0).sin() + 30.0 * p,
        |p| match p {
            p if (0.31..0.34).contains(&p) => Some(Outcome::NoRates),
            p if (0.62..0.74).contains(&p) => Some(Outcome::NoListings),
            _ => None,
        },
    )
}

pub fn day() -> Series {
    build(
        "Rare ring, life and resists",
        1,
        15 * 60,
        11,
        |p| 280.0 + 40.0 * p,
        |_| None,
    )
}

/// Three days, then the search expired six hours before the end of the range.
pub fn expired() -> Series {
    let mut s = build("Expired search", 3, HOUR, 5, |p| 90.0 - 25.0 * p, |_| None);
    s.points.retain(|p| p.t <= NOW - 6 * HOUR);
    s.points.push(gap(NOW - 6 * HOUR, Outcome::Expired));
    s
}

pub fn compared() -> Vec<Series> {
    let flat = |base: f64, amp: f64| move |p: f64| base + amp * (p * TAU * 3.0).sin();
    vec![
        build(
            "Rare ring, life and resists",
            7,
            HOUR,
            21,
            flat(312.0, 12.0),
            |_| None,
        ),
        build(
            "Rare ring, energy shield",
            7,
            HOUR,
            22,
            |p| 205.0 - 30.0 * p,
            |_| None,
        ),
        build("Rare amulet, crit", 7, HOUR, 23, flat(160.0, 25.0), |p| {
            (0.5..0.58).contains(&p).then_some(Outcome::NoListings)
        }),
        build(
            "Unique belt",
            7,
            HOUR,
            24,
            |p| 90.0 + 70.0 * p * p,
            |_| None,
        ),
    ]
}

/// Tiles for a watch list: rising, falling, steady, and one with an outage.
pub fn sparks() -> Vec<Series> {
    vec![
        build("Rising", 7, 2 * HOUR, 31, |p| 40.0 + 25.0 * p, |_| None),
        build("Falling", 7, 2 * HOUR, 32, |p| 120.0 - 50.0 * p, |_| None),
        build("Steady", 7, 2 * HOUR, 33, |_| 8.0, |_| None),
        build(
            "With an outage",
            7,
            2 * HOUR,
            34,
            |p| 55.0 + 10.0 * (p * TAU * 2.0).sin(),
            |p| (0.4..0.6).contains(&p).then_some(Outcome::NoListings),
        ),
    ]
}
