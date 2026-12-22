use time::{Month, OffsetDateTime};

use super::TimeRange;
use super::num::fu;

/// Round-number price ticks covering `min..=max`, at most about `max_ticks` of them.
/// Returns the values and the step between them.
#[must_use]
pub fn nice_ticks(min: f64, max: f64, max_ticks: usize) -> (Vec<f64>, f64) {
    let (mut lo, mut hi) = (min.min(max), min.max(max));
    if hi - lo < hi.abs().max(1.0) * 1e-9 {
        let pad = if hi.abs() > 1e-6 {
            hi.abs() * 0.05
        } else {
            1.0
        };
        lo -= pad;
        hi += pad;
    }
    let intervals = fu(max_ticks.max(2) - 1);
    let step = nice((hi - lo) / intervals);
    let mut k = (lo / step).floor();
    let last = (hi / step).ceil();
    let mut values = Vec::new();
    while k <= last + 0.5 {
        // Rounding removes 0.1 + 0.2 style noise.
        values.push((k * step * 1e9).round() / 1e9);
        k += 1.0;
    }
    if values.len() < 2 {
        values = vec![lo, hi];
    }
    (values, step)
}

fn nice(x: f64) -> f64 {
    let exp = x.log10().floor();
    let frac = x / 10f64.powf(exp);
    // Round up, so the ticks never outnumber the requested count.
    let nice_frac = if frac <= 1.0 {
        1.0
    } else if frac <= 2.0 {
        2.0
    } else if frac <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice_frac * 10f64.powf(exp)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tick {
    pub t: i64,
    pub label: String,
}

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const WEEK: i64 = 7 * DAY;
const STEPS: [i64; 13] = [
    HOUR,
    2 * HOUR,
    3 * HOUR,
    6 * HOUR,
    12 * HOUR,
    DAY,
    2 * DAY,
    WEEK,
    2 * WEEK,
    4 * WEEK,
    13 * WEEK,
    26 * WEEK,
    52 * WEEK,
];
/// The epoch was a Thursday, so weeks start 4 days later (Monday, UTC).
const MONDAY_OFFSET: i64 = 4 * DAY;
/// From here labels carry the year.
const YEAR_LABELS_FROM: i64 = 26 * WEEK;

/// Ticks on UTC hour, day or Monday boundaries, never more than `max_ticks`,
/// whatever the range: past a year the step doubles.
#[must_use]
pub fn time_ticks(range: TimeRange, max_ticks: usize) -> Vec<Tick> {
    let max_ticks = i64::try_from(max_ticks.max(1)).unwrap_or(1);
    let span = range.span();
    let mut step = STEPS
        .iter()
        .copied()
        .find(|s| span / s < max_ticks)
        .unwrap_or(STEPS[STEPS.len() - 1]);
    while span / step >= max_ticks && step < i64::MAX / 4 {
        step *= 2;
    }
    let offset = if step % WEEK == 0 { MONDAY_OFFSET } else { 0 };
    let Some(mut t) = range
        .from
        .checked_sub(offset)
        .and_then(|v| v.checked_add(step - 1))
        .map(|v| v.div_euclid(step) * step + offset)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while t <= range.to && i64::try_from(out.len()).unwrap_or(max_ticks) < max_ticks {
        out.push(Tick {
            t,
            label: time_label(t, step),
        });
        match t.checked_add(step) {
            Some(next) => t = next,
            None => break,
        }
    }
    out
}

fn time_label(t: i64, step: i64) -> String {
    let Ok(dt) = OffsetDateTime::from_unix_timestamp(t) else {
        return String::new();
    };
    if step < DAY && dt.hour() != 0 {
        return format!("{:02}:00", dt.hour());
    }
    if step >= YEAR_LABELS_FROM {
        return format!("{} {}", month_name(dt.month()), dt.year());
    }
    format!("{} {}", dt.day(), month_name(dt.month()))
}

/// Widen a flat extent to at least ±5% of its midpoint (and a small absolute
/// floor), centred, so a 1% wobble does not fill the plot. A series that is all
/// non-negative keeps its floor at 0.
#[must_use]
pub fn widen(min: f64, max: f64) -> (f64, f64) {
    let mid = f64::midpoint(min, max);
    // Relative, with an absolute floor only where the midpoint is about zero.
    let half = if mid.abs() > 1e-9 {
        mid.abs() * 0.05
    } else {
        0.05
    };
    if (max - min) / 2.0 >= half {
        return (min, max);
    }
    let low = mid - half;
    (if min >= 0.0 { low.max(0.0) } else { low }, mid + half)
}

fn month_name(m: Month) -> &'static str {
    match m {
        Month::January => "Jan",
        Month::February => "Feb",
        Month::March => "Mar",
        Month::April => "Apr",
        Month::May => "May",
        Month::June => "Jun",
        Month::July => "Jul",
        Month::August => "Aug",
        Month::September => "Sep",
        Month::October => "Oct",
        Month::November => "Nov",
        Month::December => "Dec",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widen_centres_and_keeps_the_zero_floor() {
        assert_eq!(widen(100.0, 100.0), (95.0, 105.0));
        let (lo, hi) = widen(299.0, 301.0);
        assert!((lo - 285.0).abs() < 1e-9 && (hi - 315.0).abs() < 1e-9);
        assert_eq!(widen(10.0, 200.0), (10.0, 200.0));
        let (lo, hi) = widen(0.0, 0.0);
        assert!(lo.abs() < f64::EPSILON && (hi - 0.05).abs() < 1e-9);
        let (lo, hi) = widen(0.02, 0.02);
        assert!((lo - 0.019).abs() < 1e-9 && (hi - 0.021).abs() < 1e-9);
        assert!(widen(-1.0, -1.0).0 < -1.0);
    }

    #[test]
    fn any_range_honours_max_ticks() {
        for span in [
            1,
            3600,
            86_400,
            30 * 86_400,
            400 * 86_400,
            40_000 * 86_400,
            i64::MAX / 2,
        ] {
            for max in [2, 5, 8] {
                let ticks = time_ticks(TimeRange { from: 0, to: span }, max);
                assert!(ticks.len() <= max, "span {span} max {max}: {}", ticks.len());
            }
        }
        let extreme = time_ticks(
            TimeRange {
                from: i64::MIN / 2,
                to: i64::MAX / 2,
            },
            6,
        );
        assert!(extreme.len() <= 6);
    }

    #[test]
    fn long_ranges_label_months_and_years() {
        let ticks = time_ticks(
            TimeRange {
                from: MON,
                to: MON + 800 * DAY,
            },
            8,
        );
        assert!(ticks.iter().all(|t| t.label.len() == 8), "{ticks:?}");
        assert!(ticks[0].label.ends_with("2026") || ticks[0].label.ends_with("2027"));
    }

    #[test]
    fn price_ticks_are_round_and_cover_the_data() {
        let (v, step) = nice_ticks(287.0, 341.0, 5);
        assert_eq!(v, vec![280.0, 300.0, 320.0, 340.0, 360.0]);
        assert!((step - 20.0).abs() < 1e-9);
    }

    #[test]
    fn small_prices_get_fractional_ticks() {
        let (v, _) = nice_ticks(0.12, 0.47, 5);
        assert_eq!(v.first(), Some(&0.1));
        assert_eq!(v.last(), Some(&0.5));
        assert!(v.contains(&0.2));
    }

    #[test]
    fn flat_series_still_gets_a_scale() {
        let (v, _) = nice_ticks(50.0, 50.0, 5);
        assert!(v.len() >= 2);
        assert!(v.first().unwrap() < &50.0 && v.last().unwrap() > &50.0);
    }

    #[test]
    fn tick_count_is_bounded() {
        for (lo, hi) in [(0.0, 1.0), (1.0, 1e6), (3.3, 3.4), (0.0, 7.0)] {
            let (v, _) = nice_ticks(lo, hi, 5);
            assert!(v.len() <= 7, "{lo}..{hi} gave {v:?}");
        }
    }

    // 2026-12-21 00:00 UTC is a Monday.
    const MON: i64 = 1_797_811_200;

    #[test]
    fn a_day_gets_hour_ticks_with_the_date_at_midnight() {
        let ticks = time_ticks(
            TimeRange {
                from: MON + 3 * HOUR,
                to: MON + 27 * HOUR,
            },
            5,
        );
        let labels: Vec<_> = ticks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["06:00", "12:00", "18:00", "22 Dec"]);
    }

    #[test]
    fn a_week_gets_day_ticks() {
        let ticks = time_ticks(
            TimeRange {
                from: MON + 5 * HOUR,
                to: MON + 7 * DAY + 5 * HOUR,
            },
            8,
        );
        assert_eq!(ticks.len(), 7);
        assert_eq!(ticks[0].label, "22 Dec");
        assert!(ticks.iter().all(|t| t.t % DAY == 0));
    }

    #[test]
    fn a_season_gets_monday_ticks() {
        let ticks = time_ticks(
            TimeRange {
                from: MON + 1,
                to: MON + 90 * DAY,
            },
            8,
        );
        assert!(ticks.len() <= 8);
        assert!(ticks.iter().all(|t| (t.t - MON) % WEEK == 0));
    }

    #[test]
    fn ticks_stay_inside_the_range() {
        let range = TimeRange {
            from: MON + 100,
            to: MON + 2 * DAY,
        };
        assert!(
            time_ticks(range, 6)
                .iter()
                .all(|t| t.t >= range.from && t.t <= range.to)
        );
    }
}
