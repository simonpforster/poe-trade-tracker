use std::fmt::Write;

use super::num::{esc, f, fu, r1, tick_label};
use super::segments::{Pt, Segments};
use super::{Series, Spec, describe, nice_ticks, segment, thin, time_ticks};

macro_rules! w {
    ($dst:expr, $($arg:tt)*) => {{ let _ = write!($dst, $($arg)*); }};
}

/// How many series `compare` draws; more than this cannot be told apart.
pub const MAX_COMPARED: usize = 5;

const TOP: f64 = 16.0;
const AXIS: f64 = 24.0;
const SUPPLY_GAP: f64 = 8.0;
const RIGHT: f64 = 24.0;

/// Maps data to SVG coordinates.
struct Scale {
    left: f64,
    top: f64,
    plot_w: f64,
    plot_h: f64,
    lo: f64,
    hi: f64,
    from: i64,
    span: i64,
}

impl Scale {
    fn x(&self, t: i64) -> f64 {
        r1(self.left + f(t - self.from) / f(self.span) * self.plot_w)
    }

    fn y(&self, v: f64) -> f64 {
        r1(self.top + (1.0 - (v - self.lo) / (self.hi - self.lo)) * self.plot_h)
    }
}

struct Layout {
    left: f64,
    plot_w: f64,
    plot_h: f64,
    supply_top: f64,
    supply_h: f64,
}

fn layout(spec: &Spec, label_chars: usize) -> Layout {
    let (w, h) = (f64::from(spec.width), f64::from(spec.height));
    let left = (8.0 + 5.5 * fu(label_chars)).max(34.0);
    let supply_h = if spec.supply {
        (h * 0.16).max(24.0)
    } else {
        0.0
    };
    let gap = if spec.supply { SUPPLY_GAP } else { 0.0 };
    let plot_h = (h - TOP - AXIS - supply_h - gap).max(40.0);
    Layout {
        left,
        plot_w: (w - left - RIGHT).max(40.0),
        plot_h,
        supply_top: TOP + plot_h + gap,
        supply_h,
    }
}

/// A full chart: median line, low–high band, gaps, "none listed" shading, expiry
/// marker, axes and an optional listing-count strip.
#[must_use]
pub fn line(series: &Series, spec: &Spec) -> String {
    let pts = thin(&series.points, spec.range, spec.max_points);
    let segs = segment(&pts, spec.range.to);
    let alt = describe(&series.points, spec.unit, spec.range);
    let Some((min, max)) = y_extent(&segs.runs, true) else {
        return empty_chart(spec, &alt, &alt);
    };
    let (ticks, step) = nice_ticks(min, max, 5);
    let lay = layout(spec, label_chars(&ticks, step));
    let sc = scale(spec, &lay, &ticks);

    let mut s = open(spec, "c-ch", &alt);
    axes(&mut s, spec, &lay, &sc, &ticks, step);
    for &(a, b) in &segs.none_listed {
        let (x0, x1) = (sc.x(a), sc.x(b));
        w!(
            s,
            r#"<rect class="c-none" x="{x0}" y="{TOP}" width="{}" height="{}"/>"#,
            r1(x1 - x0),
            lay.plot_h
        );
        if x1 - x0 >= 56.0 {
            w!(
                s,
                r#"<text x="{}" y="{}" text-anchor="middle">none listed</text>"#,
                r1(f64::midpoint(x0, x1)),
                r1(TOP + lay.plot_h / 2.0)
            );
        }
    }
    for run in segs.runs.iter().filter(|r| r.len() > 1) {
        w!(s, r#"<path class="c-band" d="{}"/>"#, band_d(run, &sc));
    }
    for run in &segs.runs {
        if run.len() > 1 {
            w!(s, r#"<path class="c-ln" d="{}"/>"#, line_d(run, &sc));
        }
    }
    dots(&mut s, &segs, &sc);
    if let Some(t) = segs.expired {
        expiry(&mut s, &sc, &lay, t);
    }
    if spec.supply {
        supply(&mut s, &pts, &lay, &sc);
    }
    s.push_str("</svg>");
    s
}

/// A tiny line for list tiles: no axes, no band, one dot on the latest price.
#[must_use]
pub fn sparkline(series: &Series, spec: &Spec) -> String {
    let pts = thin(&series.points, spec.range, spec.max_points);
    let segs = segment(&pts, spec.range.to);
    let alt = describe(&series.points, spec.unit, spec.range);
    let (width, height) = (f64::from(spec.width), f64::from(spec.height));
    let mut s = format!(
        r#"<svg class="c-sp" width="{width}" height="{height}" viewBox="0 0 {width} {height}" role="img" aria-label="{}">"#,
        esc(&alt)
    );
    if let Some((min, max)) = y_extent(&segs.runs, false) {
        let (lo, hi) = if (max - min).abs() < f64::EPSILON {
            (min - 1.0, max + 1.0)
        } else {
            (min, max)
        };
        // Room for the end dot.
        let pad = 3.0;
        let sc = Scale {
            left: pad,
            top: pad,
            plot_w: width - 2.0 * pad,
            plot_h: height - 2.0 * pad,
            lo,
            hi,
            from: spec.range.from,
            span: spec.range.span(),
        };
        let mut d = String::new();
        for run in segs.runs.iter().filter(|r| r.len() > 1) {
            for (i, p) in run.iter().enumerate() {
                let (x, y) = (sc.x(p.t), sc.y(p.median));
                w!(d, "{}{x} {y}", if i == 0 { "M" } else { " " });
            }
        }
        if !d.is_empty() {
            w!(s, r#"<path class="c-ln" d="{d}"/>"#);
        }
        if let Some(p) = segs
            .runs
            .last()
            .and_then(|r| r.last())
            .filter(|_| segs.live)
        {
            let (x, y) = (sc.x(p.t), sc.y(p.median));
            w!(s, r#"<circle class="c-dot" cx="{x}" cy="{y}" r="2.5"/>"#);
        }
    }
    s.push_str("</svg>");
    s
}

/// Several series on one price axis, as medians only (bands would hide each other),
/// with a legend. Lines differ by dash pattern as well as colour. At most
/// [`MAX_COMPARED`] series are drawn.
#[must_use]
pub fn compare(all: &[Series], spec: &Spec) -> String {
    let all = &all[..all.len().min(MAX_COMPARED)];
    let thinned: Vec<Segments> = all
        .iter()
        .map(|s| segment(&thin(&s.points, spec.range, spec.max_points), spec.range.to))
        .collect();
    let alt = compare_alt(all, spec);

    let all_runs: Vec<Vec<Pt>> = thinned.iter().flat_map(|g| g.runs.clone()).collect();
    let mut s = String::from(r#"<figure class="c-fig">"#);
    let Some((min, max)) = y_extent(&all_runs, false) else {
        s.push_str(&empty_chart(spec, &alt, "no data in this period"));
        s.push_str("</figure>");
        return s;
    };
    let (ticks, step) = nice_ticks(min, max, 5);
    let lay = layout(spec, label_chars(&ticks, step));
    let sc = scale(spec, &lay, &ticks);

    s.push_str(&open(spec, "c-ch", &alt));
    axes(&mut s, spec, &lay, &sc, &ticks, step);
    for (i, segs) in thinned.iter().enumerate() {
        w!(s, r#"<g class="c-s{}">"#, i + 1);
        for run in segs.runs.iter().filter(|r| r.len() > 1) {
            w!(s, r#"<path class="c-ln" d="{}"/>"#, line_d(run, &sc));
        }
        dots(&mut s, segs, &sc);
        s.push_str("</g>");
    }
    s.push_str("</svg>");
    s.push_str(r#"<ul class="c-leg">"#);
    for (i, series) in all.iter().enumerate() {
        w!(
            s,
            r#"<li><svg class="c-s{}" width="28" height="8" aria-hidden="true"><path class="c-ln" d="M0 4H28"/></svg>{}</li>"#,
            i + 1,
            esc(&series.label)
        );
    }
    s.push_str("</ul></figure>");
    s
}

fn compare_alt(all: &[Series], spec: &Spec) -> String {
    let parts: Vec<String> = all
        .iter()
        .map(|s| {
            format!(
                "{}: {}",
                s.label,
                describe(&s.points, spec.unit, spec.range)
            )
        })
        .collect();
    format!(
        "Comparison of {} search{}. {}",
        all.len(),
        if all.len() == 1 { "" } else { "es" },
        parts.join("; ")
    )
}

fn open(spec: &Spec, class: &str, alt: &str) -> String {
    format!(
        r#"<svg class="{class}" viewBox="0 0 {} {}" role="img" aria-label="{}">"#,
        spec.width,
        spec.height,
        esc(alt)
    )
}

fn empty_chart(spec: &Spec, alt: &str, text: &str) -> String {
    let mut s = open(spec, "c-ch", alt);
    w!(
        s,
        r#"<text x="{}" y="{}" text-anchor="middle">{}</text></svg>"#,
        spec.width / 2,
        spec.height / 2,
        esc(text)
    );
    s
}

/// Lowest and highest price to show; `bands` includes low and high.
fn y_extent(runs: &[Vec<Pt>], bands: bool) -> Option<(f64, f64)> {
    let mut it = runs.iter().flatten();
    let first = it.next()?;
    let edge = |p: &Pt| {
        if bands {
            (p.low, p.high)
        } else {
            (p.median, p.median)
        }
    };
    let (mut lo, mut hi) = edge(first);
    for p in it {
        let (l, h) = edge(p);
        lo = lo.min(l);
        hi = hi.max(h);
    }
    Some((lo.min(hi), hi.max(lo)))
}

fn label_chars(ticks: &[f64], step: f64) -> usize {
    ticks
        .iter()
        .map(|&v| tick_label(v, step).len())
        .max()
        .unwrap_or(1)
}

fn scale(spec: &Spec, lay: &Layout, ticks: &[f64]) -> Scale {
    Scale {
        left: lay.left,
        top: TOP,
        plot_w: lay.plot_w,
        plot_h: lay.plot_h,
        lo: ticks[0],
        hi: ticks[ticks.len() - 1],
        from: spec.range.from,
        span: spec.range.span(),
    }
}

/// Grid, price labels, unit and time labels.
fn axes(s: &mut String, spec: &Spec, lay: &Layout, sc: &Scale, ticks: &[f64], step: f64) {
    let right = r1(lay.left + lay.plot_w);
    let mut grid = String::new();
    for &v in ticks {
        w!(grid, "M{} {}H{right}", lay.left, sc.y(v));
    }
    let time = time_ticks(spec.range, max_time_ticks(lay.plot_w));
    for t in &time {
        w!(grid, "M{} {TOP}v{}", sc.x(t.t), lay.plot_h);
    }
    w!(s, r#"<path class="c-grid" d="{grid}"/>"#);
    for &v in ticks {
        w!(
            s,
            r#"<text x="{}" y="{}" text-anchor="end">{}</text>"#,
            r1(lay.left - 4.0),
            r1(sc.y(v) + 3.5),
            tick_label(v, step)
        );
    }
    w!(s, r#"<text x="2" y="9">{}</text>"#, esc(spec.unit));
    let base = f64::from(spec.height) - 4.0;
    for t in &time {
        w!(
            s,
            r#"<text x="{}" y="{base}" text-anchor="middle">{}</text>"#,
            sc.x(t.t),
            t.label
        );
    }
}

fn line_d(run: &[Pt], sc: &Scale) -> String {
    path(run.iter().map(|p| (sc.x(p.t), sc.y(p.median))))
}

/// `M x y x y …`: implicit line-to keeps the path short.
fn path(points: impl Iterator<Item = (f64, f64)>) -> String {
    let mut d = String::new();
    for (i, (x, y)) in points.enumerate() {
        w!(d, "{}{x} {y}", if i == 0 { "M" } else { " " });
    }
    d
}

fn band_d(run: &[Pt], sc: &Scale) -> String {
    let upper = run.iter().map(|p| (sc.x(p.t), sc.y(p.high)));
    let lower = run.iter().rev().map(|p| (sc.x(p.t), sc.y(p.low)));
    let mut d = path(upper.chain(lower));
    d.push('z');
    d
}

/// A dot for a lone point, which has no line, and for the latest price.
fn dots(s: &mut String, segs: &Segments, sc: &Scale) {
    for run in segs.runs.iter().filter(|r| r.len() == 1) {
        w!(
            s,
            r#"<circle class="c-dot" cx="{}" cy="{}" r="2.5"/>"#,
            sc.x(run[0].t),
            sc.y(run[0].median)
        );
    }
    if let Some(p) = segs
        .runs
        .last()
        .and_then(|r| r.last().filter(|_| r.len() > 1))
        .filter(|_| segs.live)
    {
        w!(
            s,
            r#"<circle class="c-dot" cx="{}" cy="{}" r="2.5"/>"#,
            sc.x(p.t),
            sc.y(p.median)
        );
    }
}

fn expiry(s: &mut String, sc: &Scale, lay: &Layout, t: i64) {
    let x = sc.x(t);
    w!(s, r#"<path class="c-exp" d="M{x} {TOP}v{}"/>"#, lay.plot_h);
    let (anchor, dx) = if x - lay.left > 60.0 {
        ("end", -4.0)
    } else {
        ("start", 4.0)
    };
    w!(
        s,
        r#"<text class="c-exp-t" x="{}" y="{}" text-anchor="{anchor}">expired</text>"#,
        r1(x + dx),
        TOP + 9.0
    );
}

/// Listing count under the price, on the same time axis.
fn supply(s: &mut String, pts: &[super::Point], lay: &Layout, sc: &Scale) {
    let counted: Vec<&super::Point> = pts
        .iter()
        .filter(|p| p.outcome != super::Outcome::Expired)
        .collect();
    let max = counted.iter().map(|p| p.total).max().unwrap_or(0);
    if max == 0 {
        return;
    }
    let base = r1(lay.supply_top + lay.supply_h);
    let bar = (lay.plot_w / fu(counted.len())).clamp(1.0, 10.0) * 0.8;
    let mut d = String::new();
    for p in counted.iter().filter(|p| p.total > 0) {
        let h = r1(f64::from(p.total) / f64::from(max) * lay.supply_h).max(0.5);
        w!(
            d,
            "M{} {base}v-{h}h{}v{h}",
            r1(sc.x(p.t) - bar / 2.0),
            r1(bar)
        );
    }
    w!(s, r#"<path class="c-sup" d="{d}"/>"#);
    w!(
        s,
        r#"<text x="{}" y="{}" text-anchor="end">{max}</text><text x="{}" y="{}" text-anchor="end">listed</text>"#,
        r1(lay.left - 4.0),
        r1(lay.supply_top + 8.0),
        r1(lay.left - 4.0),
        r1(lay.supply_top + 18.0)
    );
}

/// About one label per 80 units of width.
fn max_time_ticks(plot_w: f64) -> usize {
    let mut n = 2;
    while fu(n + 1) * 80.0 <= plot_w {
        n += 1;
    }
    n
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::super::fixtures::{self, range};
    use super::*;

    fn full(days: i64, supply: bool) -> Spec<'static> {
        Spec {
            unit: "ex",
            range: range(days),
            width: 720,
            height: 280,
            supply,
            max_points: 120,
        }
    }

    fn spark_spec() -> Spec<'static> {
        Spec {
            unit: "ex",
            range: range(7),
            width: 96,
            height: 28,
            supply: false,
            max_points: 36,
        }
    }

    /// Compares with `golden/<name>.svg`; `UPDATE_GOLDEN=1 cargo test` rewrites it.
    fn golden(name: &str, actual: &str) {
        let path = format!(
            "{}/src/inbound/http/chart/golden/{name}.svg",
            env!("CARGO_MANIFEST_DIR")
        );
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, actual).unwrap();
            return;
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            expected == actual,
            "{name} differs from its golden file; rerun with UPDATE_GOLDEN=1 and review the diff"
        );
    }

    fn gzipped(s: &str) -> usize {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(s.as_bytes()).unwrap();
        e.finish().unwrap().len()
    }

    #[test]
    fn week_chart_matches_golden() {
        golden("week", &line(&fixtures::week(), &full(7, true)));
    }

    #[test]
    fn day_chart_matches_golden() {
        golden("day", &line(&fixtures::day(), &full(1, true)));
    }

    #[test]
    fn expired_chart_matches_golden() {
        golden("expired", &line(&fixtures::expired(), &full(3, false)));
    }

    #[test]
    fn compare_chart_matches_golden() {
        golden("compare", &compare(&fixtures::compared(), &full(7, false)));
    }

    #[test]
    fn sparkline_matches_golden() {
        golden("spark", &sparkline(&fixtures::sparks()[0], &spark_spec()));
    }

    #[test]
    fn week_chart_draws_every_feature() {
        let svg = line(&fixtures::week(), &full(7, true));
        for class in ["c-ln", "c-band", "c-none", "c-sup", "c-dot", "c-grid"] {
            assert!(svg.contains(class), "missing {class}");
        }
        assert!(svg.contains("none listed"));
        assert!(svg.contains("aria-label=\"median "));
        // The no_rates gap splits the line into two runs.
        assert_eq!(svg.matches("class=\"c-ln\"").count(), 3);
    }

    #[test]
    fn expired_chart_has_a_marker_and_stops() {
        let svg = line(&fixtures::expired(), &full(3, false));
        assert!(svg.contains("c-exp") && svg.contains(">expired<"));
        assert!(!svg.contains("c-sup"));
    }

    #[test]
    fn compare_has_a_legend_and_distinct_lines() {
        let svg = compare(&fixtures::compared(), &full(7, false));
        assert_eq!(svg.matches("<li>").count(), 4);
        for n in 1..=4 {
            assert!(svg.contains(&format!("c-s{n}")));
        }
        assert!(svg.contains("Comparison of 4 searches"));
    }

    #[test]
    fn compare_draws_at_most_five() {
        let many: Vec<Series> = (0..8).map(|_| fixtures::day()).collect();
        let svg = compare(&many, &full(1, false));
        assert_eq!(svg.matches("<li>").count(), MAX_COMPARED);
    }

    #[test]
    fn labels_are_escaped() {
        let mut s = fixtures::day();
        s.label = "<script>&".to_owned();
        let svg = compare(&[s.clone(), s], &full(1, false));
        assert!(!svg.contains("<script>"));
        assert!(svg.contains("&lt;script&gt;&amp;"));
    }

    #[test]
    fn no_current_price_dot_after_an_outage_or_expiry() {
        let svg = line(&fixtures::expired(), &full(3, false));
        assert!(!svg.contains("c-dot"));
    }

    #[test]
    fn extreme_prices_do_not_panic() {
        let mut s = fixtures::day();
        s.points[3].median = Some(f64::INFINITY);
        s.points[4].median = Some(f64::NAN);
        assert!(line(&s, &full(1, true)).contains("<path"));
        let flat = Series {
            label: "f".into(),
            points: fixtures::day()
                .points
                .into_iter()
                .map(|mut p| {
                    p.median = Some(1e-12);
                    p.low = None;
                    p.high = None;
                    p
                })
                .collect(),
        };
        assert!(!line(&flat, &full(1, false)).contains("NaN"));
    }

    #[test]
    fn empty_series_render_without_panicking() {
        let empty = Series {
            label: "x".into(),
            points: vec![],
        };
        assert!(line(&empty, &full(7, true)).contains("no data"));
        assert!(sparkline(&empty, &spark_spec()).starts_with("<svg"));
        assert!(compare(&[empty], &full(7, false)).contains("no data"));
    }

    #[test]
    fn output_size_does_not_grow_with_input_length() {
        let small = line(&fixtures::week(), &full(7, true)).len();
        let mut dense = fixtures::week();
        let copy = dense.points.clone();
        for shift in 1..20 {
            dense.points.extend(copy.iter().cloned().map(|mut p| {
                p.t += shift;
                p
            }));
        }
        let big = line(&dense, &full(7, true)).len();
        assert!(big < small + small / 10, "{small} grew to {big}");
    }

    #[test]
    fn size_budgets() {
        let week = line(&fixtures::week(), &full(7, true));
        assert!(week.len() < 9_000, "7-day chart is {} bytes", week.len());
        assert!(
            gzipped(&week) < 3_000,
            "7-day chart gzips to {}",
            gzipped(&week)
        );

        let spark = sparkline(&fixtures::sparks()[0], &spark_spec());
        assert!(spark.len() < 700, "sparkline is {} bytes", spark.len());
        assert!(
            gzipped(&spark) < 450,
            "sparkline gzips to {}",
            gzipped(&spark)
        );
    }
}
