use super::{Outcome, Point};

/// A priced point ready to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pt {
    pub t: i64,
    pub median: f64,
    pub low: f64,
    pub high: f64,
}

/// What to draw for a thinned series.
#[derive(Debug, Default, PartialEq)]
pub struct Segments {
    /// Unbroken stretches of priced points. Anything else breaks the line.
    pub runs: Vec<Vec<Pt>>,
    /// `(from, to)` of each stretch with nothing listed, to shade.
    pub none_listed: Vec<(i64, i64)>,
    /// Where the search expired; the line stops there.
    pub expired: Option<i64>,
    /// The series ends on a priced point, so the last run is the current price.
    pub live: bool,
}

/// Split points (sorted by time) into runs, shaded stretches and the end marker.
/// A stretch with nothing listed ends at the next point, or at `end` if none follows.
#[must_use]
pub fn segment(points: &[Point], end: i64) -> Segments {
    let mut out = Segments::default();
    let mut run: Vec<Pt> = Vec::new();
    let mut none_from: Option<i64> = None;

    for p in points {
        match (p.outcome, p.median) {
            (Outcome::Priced, Some(median)) if sane(median) => {
                if let Some(from) = none_from.take() {
                    out.none_listed.push((from, p.t));
                }
                run.push(Pt {
                    t: p.t,
                    median,
                    low: p.low.filter(|v| sane(*v)).unwrap_or(median),
                    high: p.high.filter(|v| sane(*v)).unwrap_or(median),
                });
            }
            (Outcome::NoListings, _) => {
                close(&mut run, &mut out.runs);
                none_from.get_or_insert(p.t);
            }
            (Outcome::Expired, _) => {
                close(&mut run, &mut out.runs);
                if let Some(from) = none_from.take() {
                    out.none_listed.push((from, p.t));
                }
                out.expired = Some(p.t);
                return out;
            }
            // No rates, or a priced point that lost its median: a gap.
            _ => {
                close(&mut run, &mut out.runs);
                if let Some(from) = none_from.take() {
                    out.none_listed.push((from, p.t));
                }
            }
        }
    }
    out.live = !run.is_empty();
    close(&mut run, &mut out.runs);
    if let Some(from) = none_from {
        out.none_listed.push((from, end.max(from)));
    }
    out
}

/// Finite and small enough that scaling cannot overflow.
fn sane(v: f64) -> bool {
    v.is_finite() && v.abs() < 1e12
}

fn close(run: &mut Vec<Pt>, runs: &mut Vec<Vec<Pt>>) {
    if !run.is_empty() {
        runs.push(std::mem::take(run));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(t: i64, outcome: Outcome) -> Point {
        let priced = outcome == Outcome::Priced;
        Point {
            t,
            median: priced.then_some(10.0),
            low: priced.then_some(9.0),
            high: priced.then_some(12.0),
            total: u32::from(priced),
            outcome,
        }
    }

    #[test]
    fn no_rates_breaks_the_line_without_a_band() {
        let s = segment(
            &[
                p(0, Outcome::Priced),
                p(1, Outcome::Priced),
                p(2, Outcome::NoRates),
                p(3, Outcome::Priced),
            ],
            10,
        );
        assert_eq!(s.runs.len(), 2);
        assert_eq!(s.runs[0].len(), 2);
        assert_eq!(s.none_listed, vec![]);
    }

    #[test]
    fn none_listed_stretch_runs_to_the_next_point() {
        let s = segment(
            &[
                p(0, Outcome::Priced),
                p(1, Outcome::NoListings),
                p(2, Outcome::NoListings),
                p(5, Outcome::Priced),
            ],
            10,
        );
        assert_eq!(s.none_listed, vec![(1, 5)]);
        assert_eq!(s.runs.len(), 2);
    }

    #[test]
    fn trailing_none_listed_runs_to_the_end() {
        let s = segment(&[p(0, Outcome::Priced), p(4, Outcome::NoListings)], 10);
        assert_eq!(s.none_listed, vec![(4, 10)]);
    }

    #[test]
    fn non_finite_prices_are_gaps_and_live_tracks_the_ending() {
        let mut bad = p(1, Outcome::Priced);
        bad.median = Some(f64::INFINITY);
        let s = segment(&[p(0, Outcome::Priced), bad, p(2, Outcome::Priced)], 10);
        assert_eq!(s.runs.len(), 2);
        assert!(s.live);
        assert!(!segment(&[p(0, Outcome::Priced), p(1, Outcome::NoListings)], 10).live);
    }

    #[test]
    fn expiry_stops_everything() {
        let s = segment(
            &[
                p(0, Outcome::Priced),
                p(1, Outcome::NoListings),
                p(3, Outcome::Expired),
                p(4, Outcome::Priced),
            ],
            10,
        );
        assert_eq!(s.expired, Some(3));
        assert_eq!(s.none_listed, vec![(1, 3)]);
        assert_eq!(s.runs.len(), 1);
    }

    #[test]
    fn priced_without_median_is_a_gap() {
        let mut broken = p(1, Outcome::Priced);
        broken.median = None;
        let s = segment(&[p(0, Outcome::Priced), broken, p(2, Outcome::Priced)], 10);
        assert_eq!(s.runs.len(), 2);
    }

    #[test]
    fn missing_band_edges_fall_back_to_the_median() {
        let mut point = p(0, Outcome::Priced);
        point.low = None;
        point.high = None;
        let s = segment(&[point], 10);
        assert_eq!((s.runs[0][0].low, s.runs[0][0].high), (10.0, 10.0));
    }
}
