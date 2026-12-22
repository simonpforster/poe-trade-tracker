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
        .filter_map(|p| p.median.filter(|m| m.is_finite()).map(|m| (p.t, m)))
        .collect()
}

/// A change between the latest priced median and an earlier one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    pub pct: f64,
    /// Seconds between the two medians, so the label states the real span.
    pub span_secs: i64,
}

impl Change {
    /// "24h", "6h", "7d": the span the percentage really covers.
    #[must_use]
    pub fn label(self) -> String {
        let hours = (self.span_secs + 1800) / 3600;
        if hours < 48 {
            format!("{}h", hours.max(1))
        } else {
            format!("{}d", (hours + 12) / 24)
        }
    }
}

/// Change of the latest priced median against the priced point nearest `window`
/// seconds earlier, if one lies within a quarter of the window of that time.
/// Sparse data therefore gives `None` rather than a mislabelled change.
#[must_use]
pub fn change_pct(points: &[Point], window: i64) -> Option<Change> {
    let priced = priced(points);
    let &(last_t, last) = priced.last()?;
    let target = last_t - window;
    let &(ref_t, reference) = priced
        .iter()
        .filter(|(t, _)| *t < last_t)
        .min_by_key(|(t, _)| (t - target).abs())?;
    if (ref_t - target).abs() * 4 > window || reference.abs() <= f64::EPSILON {
        return None;
    }
    Some(Change {
        pct: (last - reference) / reference * 100.0,
        span_secs: last_t - ref_t,
    })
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
            let window = if range.span() <= 3 * DAY {
                DAY
            } else {
                7 * DAY
            };
            let base = format!("median {} {unit}", price(median));
            // A 3-5 day range has no 7d lookup; fall back to the daily change.
            let change = change_pct(&inside, window)
                .or_else(|| (window != DAY).then(|| change_pct(&inside, DAY)).flatten());
            match change {
                Some(c) if c.pct.abs() < 0.05 => format!("{base}, unchanged in {}", c.label()),
                Some(c) => {
                    let dir = if c.pct > 0.0 { "up" } else { "down" };
                    let digits = usize::from(c.pct.abs() < 1.0);
                    format!(
                        "{base}, {dir} {}% in {}",
                        trim(c.pct.abs(), digits),
                        c.label()
                    )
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

    fn pct(points: &[Point], window: i64) -> Option<f64> {
        change_pct(points, window).map(|c| c.pct)
    }

    #[test]
    fn change_compares_with_the_point_nearest_the_window() {
        let pts = [pr(0, 1.0), pr(DAY + 100, 100.0), pr(2 * DAY, 108.0)];
        assert!((pct(&pts, DAY).unwrap() - 8.0).abs() < 1e-9);
    }

    #[test]
    fn sparse_data_gives_no_change() {
        // A 2 h move is not a 24 h change.
        assert_eq!(change_pct(&[pr(DAY, 1.0), pr(DAY + 7200, 2.0)], DAY), None);
        assert_eq!(change_pct(&[pr(0, 1.0), pr(2 * DAY, 2.0)], DAY), None);
        assert_eq!(change_pct(&[pr(0, 1.0)], DAY), None);
        assert_eq!(change_pct(&[], DAY), None);
    }

    #[test]
    fn daily_cadence_with_jitter_counts_as_24h() {
        let pts = [pr(5, 100.0), pr(DAY + 31, 110.0)];
        let c = change_pct(&pts, DAY).unwrap();
        assert_eq!(c.span_secs, DAY + 26);
        assert_eq!(c.label(), "24h");
    }

    #[test]
    fn the_label_states_the_real_span() {
        let pts = [pr(DAY + 2 * 3600, 100.0), pr(2 * DAY, 110.0)];
        // 22 h is within a quarter of 24 h and is labelled as such.
        assert_eq!(change_pct(&pts, DAY).unwrap().label(), "22h");
        let week = [pr(0, 100.0), pr(6 * DAY + 3600 * 3, 110.0)];
        assert_eq!(change_pct(&week, 7 * DAY).unwrap().label(), "6d");
    }

    #[test]
    fn range_shorter_than_the_window_has_no_change() {
        let pts = [pr(0, 100.0), pr(6 * 3600, 110.0)];
        assert_eq!(change_pct(&pts, DAY), None);
    }

    #[test]
    fn gaps_are_not_reference_points() {
        let pts = [
            p(DAY + 10, None, Outcome::NoListings),
            pr(DAY + 20, 100.0),
            pr(2 * DAY, 90.0),
        ];
        assert!((pct(&pts, DAY).unwrap() + 10.0).abs() < 1e-9);
    }

    #[test]
    fn zero_reference_and_non_finite_medians_have_no_change() {
        assert_eq!(change_pct(&[pr(DAY, 0.0), pr(2 * DAY, 5.0)], DAY), None);
        let bad = [pr(DAY, f64::NAN), pr(2 * DAY, 5.0)];
        assert_eq!(change_pct(&bad, DAY), None);
        assert_eq!(describe(&bad, "ex", RANGE), "median 5 ex");
    }

    #[test]
    fn unsorted_input_is_handled() {
        let pts = [
            pr(2 * DAY, 108.0),
            p(DAY + 90, None, Outcome::Expired),
            pr(DAY + 100, 100.0),
        ];
        // The expired marker precedes the later point, so only the first priced one counts.
        assert_eq!(change_pct(&pts, DAY), None);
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
    fn mid_length_ranges_fall_back_to_the_daily_change() {
        let range = TimeRange {
            from: 0,
            to: 5 * DAY,
        };
        let pts = [pr(4 * DAY, 100.0), pr(5 * DAY, 110.0)];
        assert_eq!(describe(&pts, "ex", range), "median 110 ex, up 10% in 24h");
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
