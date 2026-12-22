use super::num::{price, trim};
use super::{Outcome, Point, TimeRange};

const DAY: i64 = 86_400;

fn priced(points: &[Point]) -> Vec<(i64, f64)> {
    let mut sorted: Vec<&Point> = points.iter().collect();
    sorted.sort_by_key(|p| p.t);
    sorted
        .into_iter()
        .take_while(|p| p.outcome != Outcome::Expired)
        .filter(|p| p.outcome == Outcome::Priced)
        .filter_map(|p| p.median.map(|m| (p.t, m)))
        .collect()
}

/// Percentage change of the latest priced median against the earliest priced one
/// within `window` seconds before it. `None` when there is no such point.
#[must_use]
pub fn change_pct(points: &[Point], window: i64) -> Option<f64> {
    let priced = priced(points);
    let &(last_t, last) = priced.last()?;
    let &(_, reference) = priced
        .iter()
        .find(|(t, _)| *t < last_t && *t >= last_t - window)?;
    (reference.abs() > f64::EPSILON).then(|| (last - reference) / reference * 100.0)
}

/// The chart's text alternative, e.g. "median 312 ex, up 8% in 24h".
#[must_use]
pub fn describe(points: &[Point], unit: &str, range: TimeRange) -> String {
    let mut inside: Vec<Point> = points
        .iter()
        .filter(|p| p.t >= range.from && p.t <= range.to)
        .cloned()
        .collect();
    inside.sort_by_key(|p| p.t);
    let Some(last) = inside
        .iter()
        .find(|p| p.outcome == Outcome::Expired)
        .or(inside.last())
    else {
        return "no data in this period".to_owned();
    };
    let last_median = priced(&inside).last().map(|&(_, m)| m);
    let before = |state: &str| match last_median {
        Some(m) => format!("{state}, last median {} {unit}", price(m)),
        None => state.to_owned(),
    };
    match last.outcome {
        Outcome::Expired => before("search expired"),
        Outcome::NoListings => before("none listed now"),
        Outcome::NoRates => before("no currency rates now"),
        Outcome::Priced => {
            let Some(median) = last_median else {
                return "no priced listings in this period".to_owned();
            };
            let (window, label) = if range.span() <= 3 * DAY {
                (DAY, "24h")
            } else {
                (7 * DAY, "7d")
            };
            let base = format!("median {} {unit}", price(median));
            match change_pct(&inside, window) {
                Some(pct) if pct.abs() < 0.05 => format!("{base}, unchanged in {label}"),
                Some(pct) => {
                    let dir = if pct > 0.0 { "up" } else { "down" };
                    let digits = usize::from(pct.abs() < 1.0);
                    format!("{base}, {dir} {}% in {label}", trim(pct.abs(), digits))
                }
                None => base,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(t: i64, median: Option<f64>, outcome: Outcome) -> Point {
        Point {
            t,
            median,
            low: median,
            high: median,
            total: 1,
            outcome,
        }
    }

    fn pr(t: i64, m: f64) -> Point {
        p(t, Some(m), Outcome::Priced)
    }

    const RANGE: TimeRange = TimeRange {
        from: 0,
        to: 2 * DAY,
    };

    #[test]
    fn change_compares_with_the_earliest_point_in_the_window() {
        let pts = [pr(0, 1.0), pr(DAY + 100, 100.0), pr(2 * DAY, 108.0)];
        let pct = change_pct(&pts, DAY).unwrap();
        assert!((pct - 8.0).abs() < 1e-9);
    }

    #[test]
    fn no_change_without_a_point_in_the_window() {
        assert_eq!(change_pct(&[pr(0, 1.0), pr(2 * DAY, 2.0)], DAY), None);
        assert_eq!(change_pct(&[pr(0, 1.0)], DAY), None);
        assert_eq!(change_pct(&[], DAY), None);
    }

    #[test]
    fn gaps_are_not_reference_points() {
        let pts = [
            p(DAY + 10, None, Outcome::NoListings),
            pr(DAY + 20, 100.0),
            pr(2 * DAY, 90.0),
        ];
        assert!((change_pct(&pts, DAY).unwrap() + 10.0).abs() < 1e-9);
    }

    #[test]
    fn zero_reference_has_no_change() {
        assert_eq!(change_pct(&[pr(DAY, 0.0), pr(2 * DAY, 5.0)], DAY), None);
    }

    #[test]
    fn describes_a_rise() {
        let pts = [pr(DAY, 289.0), pr(2 * DAY, 312.0)];
        assert_eq!(describe(&pts, "ex", RANGE), "median 312 ex, up 8% in 24h");
    }

    #[test]
    fn describes_a_fall_flat_and_small_moves() {
        let down = [pr(DAY, 100.0), pr(2 * DAY, 90.0)];
        assert_eq!(
            describe(&down, "ex", RANGE),
            "median 90 ex, down 10% in 24h"
        );
        let flat = [pr(DAY, 100.0), pr(2 * DAY, 100.0)];
        assert_eq!(
            describe(&flat, "ex", RANGE),
            "median 100 ex, unchanged in 24h"
        );
        let small = [pr(DAY, 100.0), pr(2 * DAY, 100.4)];
        assert_eq!(
            describe(&small, "ex", RANGE),
            "median 100 ex, up 0.4% in 24h"
        );
    }

    #[test]
    fn long_ranges_use_the_weekly_change() {
        let range = TimeRange {
            from: 0,
            to: 8 * DAY,
        };
        let pts = [pr(DAY + 5, 100.0), pr(8 * DAY, 150.0)];
        assert_eq!(describe(&pts, "div", range), "median 150 div, up 50% in 7d");
    }

    #[test]
    fn describes_the_non_priced_states() {
        let r = RANGE;
        assert_eq!(describe(&[], "ex", r), "no data in this period");
        let none = [pr(10, 5.0), p(20, None, Outcome::NoListings)];
        assert_eq!(
            describe(&none, "ex", r),
            "none listed now, last median 5 ex"
        );
        let rates = [p(20, None, Outcome::NoRates)];
        assert_eq!(describe(&rates, "ex", r), "no currency rates now");
        let expired = [pr(10, 5.0), p(20, None, Outcome::Expired)];
        assert_eq!(
            describe(&expired, "ex", r),
            "search expired, last median 5 ex"
        );
    }
}
