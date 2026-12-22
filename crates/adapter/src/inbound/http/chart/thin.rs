use super::num::median;
use super::{Outcome, Point, TimeRange};

/// Reduce `points` to at most `max` (plus a trailing expired marker), taking the
/// median of each time bucket so one spike cannot move the line.
///
/// Points outside `range` are dropped and nothing after the first expired point is kept.
#[must_use]
pub fn thin(points: &[Point], range: TimeRange, max: usize) -> Vec<Point> {
    let max = max.max(1);
    let mut body: Vec<&Point> = points
        .iter()
        .filter(|p| p.t >= range.from && p.t <= range.to)
        .collect();
    body.sort_by_key(|p| p.t);

    let expired = body
        .iter()
        .position(|p| p.outcome == Outcome::Expired)
        .map(|i| {
            let marker = body[i].clone();
            body.truncate(i);
            marker
        });

    let mut out = if body.len() <= max {
        body.into_iter().cloned().collect()
    } else {
        collapse_buckets(&body, range, max)
    };
    out.extend(expired);
    out
}

fn collapse_buckets(body: &[&Point], range: TimeRange, max: usize) -> Vec<Point> {
    let buckets = i64::try_from(max).unwrap_or(i64::MAX);
    let mut out = Vec::with_capacity(max);
    let mut group: Vec<&Point> = Vec::new();
    let mut current = 0;
    for p in body {
        let index = ((p.t - range.from) * buckets / range.span()).min(buckets - 1);
        if index != current && !group.is_empty() {
            out.push(collapse(&group));
            group.clear();
        }
        current = index;
        group.push(p);
    }
    if !group.is_empty() {
        out.push(collapse(&group));
    }
    out
}

/// A bucket is priced when at least half its points are, so a long outage is not
/// hidden by one lucky snapshot.
fn collapse(group: &[&Point]) -> Point {
    let t = i64::midpoint(group[0].t, group[group.len() - 1].t);
    let priced: Vec<&&Point> = group
        .iter()
        .filter(|p| p.outcome == Outcome::Priced && p.median.is_some())
        .collect();

    if priced.len() * 2 >= group.len() {
        let mut medians: Vec<f64> = priced.iter().filter_map(|p| p.median).collect();
        let mut totals: Vec<u32> = priced.iter().map(|p| p.total).collect();
        totals.sort_unstable();
        let median_value = median(&mut medians);
        let low = priced
            .iter()
            .filter_map(|p| p.low.or(p.median))
            .min_by(f64::total_cmp);
        let high = priced
            .iter()
            .filter_map(|p| p.high.or(p.median))
            .max_by(f64::total_cmp);
        let total = totals[totals.len() / 2];
        return Point {
            t,
            median: median_value,
            low,
            high,
            total,
            outcome: Outcome::Priced,
        };
    }

    // The more common gap wins; a tie reads as no rates, the weaker claim.
    let no_rates = group
        .iter()
        .filter(|p| p.outcome == Outcome::NoRates)
        .count();
    let outcome = if no_rates * 2 >= group.len() - priced.len() {
        Outcome::NoRates
    } else {
        Outcome::NoListings
    };
    // A gap starts where its first point did, so shading begins at the real start.
    Point {
        t: group[0].t,
        median: None,
        low: None,
        high: None,
        total: 0,
        outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priced(t: i64, median: f64, total: u32) -> Point {
        Point {
            t,
            median: Some(median),
            low: Some(median - 1.0),
            high: Some(median + 1.0),
            total,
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

    const RANGE: TimeRange = TimeRange { from: 0, to: 1000 };

    #[test]
    fn short_input_passes_through() {
        let pts = vec![priced(0, 1.0, 1), priced(500, 2.0, 1)];
        assert_eq!(thin(&pts, RANGE, 10), pts);
    }

    #[test]
    fn output_is_bounded_and_takes_bucket_medians() {
        let mut pts: Vec<Point> = (0..100).map(|i| priced(i * 10, 10.0, 5)).collect();
        pts[3].median = Some(1000.0); // a spike inside bucket 0
        let out = thin(&pts, RANGE, 10);
        assert_eq!(out.len(), 10);
        assert_eq!(out[0].median, Some(10.0));
        assert_eq!(out[0].total, 5);
        assert_eq!(out[0].low, Some(9.0));
    }

    #[test]
    fn drops_points_outside_the_range_and_after_expiry() {
        let pts = vec![
            priced(-5, 1.0, 1),
            priced(10, 2.0, 1),
            gap(20, Outcome::Expired),
            priced(30, 3.0, 1),
        ];
        let out = thin(&pts, RANGE, 10);
        assert_eq!(out.iter().map(|p| p.t).collect::<Vec<_>>(), vec![10, 20]);
    }

    #[test]
    fn expired_marker_survives_bucketing() {
        let mut pts: Vec<Point> = (0..50).map(|i| priced(i * 10, 10.0, 5)).collect();
        pts.push(gap(600, Outcome::Expired));
        let out = thin(&pts, RANGE, 5);
        assert!(out.len() <= 6);
        assert_eq!(out[out.len() - 1].outcome, Outcome::Expired);
    }

    #[test]
    fn mostly_empty_bucket_is_a_gap() {
        let mut pts: Vec<Point> = (0..10).map(|i| gap(i * 10, Outcome::NoListings)).collect();
        pts.push(priced(95, 5.0, 1));
        let out = thin(&pts, RANGE, 1);
        assert_eq!(out[0].outcome, Outcome::NoListings);

        pts.push(gap(96, Outcome::NoRates));
        let out = thin(&pts, RANGE, 1);
        assert_eq!(out[0].outcome, Outcome::NoListings);
    }

    #[test]
    fn mixed_gap_bucket_takes_the_majority_and_the_real_start() {
        let pts = vec![
            gap(10, Outcome::NoListings),
            gap(20, Outcome::NoListings),
            gap(30, Outcome::NoRates),
        ];
        let out = thin(&pts, RANGE, 1);
        assert_eq!((out[0].outcome, out[0].t), (Outcome::NoListings, 10));
    }

    #[test]
    fn unsorted_input_is_sorted() {
        let pts = vec![priced(50, 2.0, 1), priced(10, 1.0, 1)];
        let out = thin(&pts, RANGE, 10);
        assert_eq!(out[0].t, 10);
    }
}
