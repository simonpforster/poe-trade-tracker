//! What a snapshot records, and how a series of them is thinned for a chart.
//! Prices here are in the realm's base currency, frozen when the snapshot was taken.

use std::collections::BTreeMap;

/// How many of the cheapest listings the headline price is taken from.
pub const HEADLINE_LISTINGS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Priced,
    NoListings,
    /// The site no longer knows the search: the series ends here.
    Expired,
    /// Listings were found but couldn't be converted: a gap, our failure.
    NoRates,
}

impl Outcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Priced => "priced",
            Self::NoListings => "no_listings",
            Self::Expired => "expired",
            Self::NoRates => "no_rates",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Priced, Self::NoListings, Self::Expired, Self::NoRates]
            .into_iter()
            .find(|o| o.as_str() == s)
    }
}

/// The fixed bucket sizes of a history read, so that URLs repeat and cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Minutes15,
    Hour1,
    Hours6,
    Day1,
}

impl Resolution {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minutes15 => "15m",
            Self::Hour1 => "1h",
            Self::Hours6 => "6h",
            Self::Day1 => "1d",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Minutes15, Self::Hour1, Self::Hours6, Self::Day1]
            .into_iter()
            .find(|r| r.as_str() == s)
    }

    #[must_use]
    pub fn seconds(self) -> i64 {
        match self {
            Self::Minutes15 => 900,
            Self::Hour1 => 3_600,
            Self::Hours6 => 21_600,
            Self::Day1 => 86_400,
        }
    }
}

/// One stored snapshot, as the history read sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapshotPoint {
    pub taken_at: i64,
    pub outcome: Outcome,
    pub total: u32,
    pub median: Option<f64>,
    pub cheapest: Option<f64>,
    pub base_per_divine: Option<f64>,
}

/// A bucket of snapshots. The field names are the API's history point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryPoint {
    /// Bucket start, unix seconds.
    pub t: i64,
    /// Median of the snapshots' medians.
    pub median: Option<f64>,
    /// Lowest snapshot median in the bucket.
    pub low: Option<f64>,
    /// Highest snapshot median in the bucket.
    pub high: Option<f64>,
    /// Mean listing total, rounded.
    pub total: u32,
    pub outcome: Outcome,
    /// Mean of the divine rates frozen on the bucket's snapshots.
    pub base_per_divine: Option<f64>,
}

/// Median of `values`, the mean of the middle two when the count is even.
/// `None` when there are none.
#[must_use]
pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[mid]),
        _ => Some(f64::midpoint(sorted[mid - 1], sorted[mid])),
    }
}

/// The bucket's outcome: an expired search ends the series whatever else
/// the bucket holds, then any priced snapshot, then "none listed", else a gap.
fn bucket_outcome(points: &[SnapshotPoint]) -> Outcome {
    for outcome in [Outcome::Expired, Outcome::Priced, Outcome::NoListings] {
        if points.iter().any(|p| p.outcome == outcome) {
            return outcome;
        }
    }
    Outcome::NoRates
}

fn mean(values: &[f64]) -> Option<f64> {
    let count = u32::try_from(values.len()).ok().filter(|n| *n > 0)?;
    Some(values.iter().sum::<f64>() / f64::from(count))
}

/// Mean of `values` rounded to the nearest whole number.
fn rounded_mean(values: &[u32]) -> u32 {
    let count = values.len() as u64;
    if count == 0 {
        return 0;
    }
    let sum: u64 = values.iter().map(|v| u64::from(*v)).sum();
    u32::try_from((sum + count / 2) / count).unwrap_or(u32::MAX)
}

/// Thin snapshots to one point per bucket of `resolution`, oldest first.
/// Computed here, not in SQL, which has no median.
#[must_use]
pub fn thin(points: &[SnapshotPoint], resolution: Resolution) -> Vec<HistoryPoint> {
    let size = resolution.seconds();
    let mut buckets: BTreeMap<i64, Vec<SnapshotPoint>> = BTreeMap::new();
    for point in points {
        buckets
            .entry(point.taken_at.div_euclid(size) * size)
            .or_default()
            .push(*point);
    }
    buckets
        .into_iter()
        .map(|(t, points)| {
            let medians: Vec<f64> = points.iter().filter_map(|p| p.median).collect();
            let totals: Vec<u32> = points
                .iter()
                .filter(|p| p.outcome != Outcome::Expired)
                .map(|p| p.total)
                .collect();
            let rates: Vec<f64> = points.iter().filter_map(|p| p.base_per_divine).collect();
            HistoryPoint {
                t,
                median: median(&medians),
                low: medians.iter().copied().min_by(f64::total_cmp),
                high: medians.iter().copied().max_by(f64::total_cmp),
                total: rounded_mean(&totals),
                outcome: bucket_outcome(&points),
                base_per_divine: mean(&rates),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(taken_at: i64, outcome: Outcome, total: u32, median: Option<f64>) -> SnapshotPoint {
        SnapshotPoint {
            taken_at,
            outcome,
            total,
            median,
            cheapest: median,
            base_per_divine: median.map(|_| 100.0),
        }
    }

    #[test]
    fn median_of_odd_even_and_empty() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
    }

    #[test]
    fn a_bucket_takes_median_low_high_and_mean_total() {
        let thinned = thin(
            &[
                point(3_600, Outcome::Priced, 10, Some(5.0)),
                point(4_500, Outcome::Priced, 20, Some(9.0)),
                point(5_400, Outcome::Priced, 30, Some(7.0)),
                point(7_200, Outcome::Priced, 4, Some(1.0)),
            ],
            Resolution::Hour1,
        );
        assert_eq!(thinned.len(), 2);
        assert_eq!(thinned[0].t, 3_600);
        assert_eq!(thinned[0].median, Some(7.0));
        assert_eq!(thinned[0].low, Some(5.0));
        assert_eq!(thinned[0].high, Some(9.0));
        assert_eq!(thinned[0].total, 20);
        assert_eq!(thinned[0].base_per_divine, Some(100.0));
        assert_eq!(thinned[1].t, 7_200);
    }

    #[test]
    fn gaps_and_markers_keep_their_outcome() {
        let thinned = thin(
            &[
                point(0, Outcome::NoRates, 7, None),
                point(86_400, Outcome::NoListings, 0, None),
                point(172_800, Outcome::Priced, 3, Some(2.0)),
                point(172_900, Outcome::Expired, 0, None),
            ],
            Resolution::Day1,
        );
        let outcomes: Vec<_> = thinned.iter().map(|p| p.outcome).collect();
        assert_eq!(
            outcomes,
            [Outcome::NoRates, Outcome::NoListings, Outcome::Expired]
        );
        assert_eq!(thinned[0].median, None);
        assert_eq!(thinned[0].total, 7);
        assert_eq!(thinned[2].median, Some(2.0));
    }

    #[test]
    fn parses_what_it_prints() {
        for o in [
            Outcome::Priced,
            Outcome::NoListings,
            Outcome::Expired,
            Outcome::NoRates,
        ] {
            assert_eq!(Outcome::parse(o.as_str()), Some(o));
        }
        for r in ["15m", "1h", "6h", "1d"] {
            assert_eq!(Resolution::parse(r).unwrap().as_str(), r);
        }
        assert_eq!(Outcome::parse("gone"), None);
        assert_eq!(Resolution::parse("2h"), None);
    }

    #[test]
    fn the_mean_of_nothing_is_none() {
        assert_eq!(mean(&[]), None);
        assert_eq!(mean(&[1.0, 2.0]), Some(1.5));
    }
}
