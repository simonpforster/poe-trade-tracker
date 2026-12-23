use std::fmt::Write;

use super::num::{clip, esc, f, fnv, fu, r1, tick_label};
use super::segments::{Pt, Segments};
use super::{Point, Series, Spec, describe, nice_ticks, segment, thin, time_ticks, widen};

macro_rules! w {
    ($dst:expr, $($arg:tt)*) => {{ let _ = write!($dst, $($arg)*); }};
}

/// How many series `compare` draws; more than this cannot be told apart.
pub const MAX_COMPARED: usize = 5;

/// Labels and the unit are clipped before they reach the page.
const LABEL_MAX: usize = 60;
const AXIS_UNIT_MAX: usize = 12;

/// Room above the plot for the unit label.
const TOP: f64 = 24.0;
const AXIS: f64 = 24.0;
const SUPPLY_GAP: f64 = 14.0;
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

impl Frame<'_> {
    fn char_w(&self) -> f64 {
        if self.spec.is_compact() { 7.2 } else { 6.0 }
    }
}

impl Scale {
    fn x(&self, t: i64) -> f64 {
        r1(self.left + f(t.saturating_sub(self.from)) / f(self.span) * self.plot_w)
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
    let (width, height) = (f64::from(spec.width), f64::from(spec.height));
    let char_w = if spec.is_compact() { 6.6 } else { 5.5 };
    // Compact text is larger, and year labels reach further past the last tick.
    let right = if spec.is_compact() { 32.0 } else { RIGHT };
    let left = (8.0 + char_w * fu(label_chars)).max(40.0);
    let supply_h = if spec.supply {
        (height * 0.16).max(24.0)
    } else {
        0.0
    };
    let gap = if spec.supply { SUPPLY_GAP } else { 0.0 };
    let plot_h = (height - TOP - AXIS - supply_h - gap).max(40.0);
    Layout {
        left,
        plot_w: (width - left - right).max(40.0),
        plot_h,
        supply_top: TOP + plot_h + gap,
        supply_h,
    }
}

/// The price axis; no ticks when nothing is priced.
struct PriceAxis {
    ticks: Vec<f64>,
    step: f64,
    lo: f64,
    hi: f64,
}

fn price_axis(extent: Option<(f64, f64)>) -> PriceAxis {
    let Some((min, max)) = extent else {
        return PriceAxis {
            ticks: Vec::new(),
            step: 1.0,
            lo: 0.0,
            hi: 1.0,
        };
    };
    let (min, max) = widen(min, max);
    let (ticks, step) = nice_ticks(min, max, 5);
    PriceAxis {
        lo: ticks[0],
        hi: ticks[ticks.len() - 1],
        ticks,
        step,
    }
}

/// Everything a chart needs before drawing.
struct Frame<'a> {
    spec: &'a Spec<'a>,
    lay: Layout,
    sc: Scale,
    axis: PriceAxis,
}

fn frame<'a>(spec: &'a Spec<'a>, extent: Option<(f64, f64)>) -> Frame<'a> {
    let axis = price_axis(extent);
    let chars = axis
        .ticks
        .iter()
        .map(|&v| tick_label(v, axis.step).len())
        .max()
        .unwrap_or(3);
    let lay = layout(spec, chars);
    let sc = Scale {
        left: lay.left,
        top: TOP,
        plot_w: lay.plot_w,
        plot_h: lay.plot_h,
        lo: axis.lo,
        hi: axis.hi,
        from: spec.range.from,
        span: spec.range.span(),
    };
    Frame {
        spec,
        lay,
        sc,
        axis,
    }
}

/// A full chart: median line, low–high band, gaps, "none listed" shading, expiry
/// marker, axes and an optional listing-count strip.
#[must_use]
pub fn line(series: &Series, spec: &Spec) -> String {
    let pts = thin(&series.points, spec.range, spec.max_points);
    let segs = segment(&pts, spec.range.to);
    let alt = describe(&series.points, &clip(spec.unit, LABEL_MAX), spec.range);
    let fr = frame(spec, y_extent(&segs.runs, true));
    let mut s = begin(&fr, Some(&alt), &format!("t{:x}", fnv(&alt)));
    none_listed(&mut s, &fr, &segs);
    if segs.runs.is_empty() {
        message(&mut s, &fr, empty_message(&pts));
    }
    let bands: String = segs
        .runs
        .iter()
        .filter(|r| r.len() > 1)
        .map(|r| band_d(r, &fr.sc))
        .collect();
    if !bands.is_empty() {
        w!(s, r#"<path class="c-band" d="{bands}"/>"#);
    }
    series_marks(&mut s, &segs, &fr.sc);
    if let Some(t) = segs.expired {
        expiry(&mut s, &fr.sc, &fr.lay, t);
    }
    if spec.supply {
        supply(&mut s, &pts, &fr.lay, &fr.sc);
    }
    s.push_str("</svg>");
    wrap(&s)
}

/// A tiny line for list tiles: no axes, no band, one dot on the latest price.
#[must_use]
pub fn sparkline(series: &Series, spec: &Spec) -> String {
    let pts = thin(&series.points, spec.range, spec.max_points);
    let segs = segment(&pts, spec.range.to);
    let alt = describe(&series.points, &clip(spec.unit, LABEL_MAX), spec.range);
    let (width, height) = (f64::from(spec.width), f64::from(spec.height));
    let mut s = format!(
        r#"<svg class="c-sp" width="{width}" height="{height}" viewBox="0 0 {width} {height}" role="img" aria-label="{}">"#,
        esc(&alt)
    );
    if let Some((min, max)) = y_extent(&segs.runs, false) {
        let (lo, hi) = widen(min, max);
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
        series_marks(&mut s, &segs, &sc);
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
    let labels: Vec<String> = all.iter().map(|s| clip(&s.label, LABEL_MAX)).collect();
    let kept: Vec<Vec<Point>> = all
        .iter()
        .map(|s| thin(&s.points, spec.range, spec.max_points))
        .collect();
    let thinned: Vec<Segments> = kept.iter().map(|p| segment(p, spec.range.to)).collect();
    let alt = compare_alt(all, &labels, spec);
    let all_runs: Vec<Vec<Pt>> = thinned.iter().flat_map(|g| g.runs.clone()).collect();
    let fr = frame(spec, y_extent(&all_runs, false));

    // The visible caption names the chart, so the svg points at it.
    let caption_id = format!("c{:x}", fnv(&alt));
    let mut s = begin(&fr, None, &caption_id);
    if all_runs.is_empty() {
        message(&mut s, &fr, empty_message(kept.iter().flatten()));
    }
    for (i, segs) in thinned.iter().enumerate() {
        w!(s, r#"<g class="c-s{}">"#, i + 1);
        series_marks(&mut s, segs, &fr.sc);
        s.push_str("</g>");
    }
    s.push_str("</svg>");

    let mut out = format!(r#"<figure class="c-fig">{}<ul class="c-leg">"#, wrap(&s));
    for (i, label) in labels.iter().enumerate() {
        w!(
            out,
            r#"<li><svg class="c-s{}" width="28" height="8" aria-hidden="true"><path class="c-ln" d="M0 4H28"/></svg>{}</li>"#,
            i + 1,
            esc(label)
        );
    }
    w!(
        out,
        r#"</ul><figcaption id="{caption_id}" class="c-cap">{}</figcaption></figure>"#,
        esc(&alt)
    );
    out
}

fn compare_alt(all: &[Series], labels: &[String], spec: &Spec) -> String {
    let unit = clip(spec.unit, LABEL_MAX);
    let parts: Vec<String> = all
        .iter()
        .zip(labels)
        .map(|(s, label)| format!("{label}: {}", describe(&s.points, &unit, spec.range)))
        .collect();
    format!(
        "Comparison of {} search{}. {}",
        all.len(),
        if all.len() == 1 { "" } else { "es" },
        parts.join("; ")
    )
}

/// Opens the svg and draws the axes. The caller closes it. The accessible name is
/// the `<title>` when given, else the element with id `label_id`.
fn begin(fr: &Frame, title: Option<&str>, label_id: &str) -> String {
    let spec = fr.spec;
    let class = if spec.is_compact() {
        "c-ch c-sm"
    } else {
        "c-ch"
    };
    let mut s = format!(
        r#"<svg class="{class}" viewBox="0 0 {} {}" role="img" aria-labelledby="{label_id}">"#,
        spec.width, spec.height,
    );
    if let Some(title) = title {
        w!(s, r#"<title id="{label_id}">{}</title>"#, esc(title));
    }
    axes(&mut s, fr);
    s
}

fn wrap(svg: &str) -> String {
    format!(
        r#"<div class="c-wrap" role="region" tabindex="0" aria-label="Price chart">{svg}</div>"#
    )
}

fn empty_message<'a>(points: impl IntoIterator<Item = &'a Point>) -> &'static str {
    if points.into_iter().next().is_none() {
        "no data in this period"
    } else {
        "no priced listings"
    }
}

fn message(s: &mut String, fr: &Frame, text: &str) {
    w!(
        s,
        r#"<text class="c-msg" x="{}" y="{}" text-anchor="middle">{}</text>"#,
        r1(fr.lay.left + fr.lay.plot_w / 2.0),
        r1(TOP + fr.lay.plot_h * 0.3),
        esc(text)
    );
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

/// Grid, price labels, unit and time labels.
fn axes(s: &mut String, fr: &Frame) {
    let (spec, lay, sc, axis) = (fr.spec, &fr.lay, &fr.sc, &fr.axis);
    let right = r1(lay.left + lay.plot_w);
    let mut grid = String::new();
    for &v in &axis.ticks {
        w!(grid, "M{} {}H{right}", lay.left, sc.y(v));
    }
    let spacing = if spec.is_compact() { 64.0 } else { 80.0 };
    let time = time_ticks(spec.range, max_time_ticks(lay.plot_w, spacing));
    for t in &time {
        w!(grid, "M{} {TOP}v{}", sc.x(t.t), lay.plot_h);
    }
    w!(s, r#"<path class="c-grid" d="{grid}"/>"#);
    for &v in &axis.ticks {
        w!(
            s,
            r#"<text x="{}" y="{}" text-anchor="end">{}</text>"#,
            r1(lay.left - 4.0),
            r1(sc.y(v) + 3.5),
            esc(&tick_label(v, axis.step))
        );
    }
    // The name stays beside the icon, for when the image doesn't load.
    let name_x = if let Some(icon) = spec.icon {
        w!(
            s,
            r#"<image href="{}" referrerpolicy="no-referrer" x="2" y="0" width="12" height="12" aria-hidden="true"/>"#,
            esc(icon)
        );
        17
    } else {
        2
    };
    w!(
        s,
        r#"<text x="{name_x}" y="9">{}</text>"#,
        esc(&clip(spec.unit, AXIS_UNIT_MAX))
    );
    let base = f64::from(spec.height) - 4.0;
    for t in &time {
        w!(
            s,
            r#"<text x="{}" y="{base}" text-anchor="middle">{}</text>"#,
            sc.x(t.t),
            esc(&t.label)
        );
    }
}

/// Shaded "none listed" stretches as one path, labelled where there is room.
fn none_listed(s: &mut String, fr: &Frame, segs: &Segments) {
    let mut d = String::new();
    for &(a, b) in &segs.none_listed {
        let (x0, x1) = (fr.sc.x(a), fr.sc.x(b));
        w!(
            d,
            "M{x0} {TOP}h{}v{}h-{}z",
            r1(x1 - x0).max(1.0),
            fr.lay.plot_h,
            r1(x1 - x0).max(1.0)
        );
        // "none listed" is 11 characters; skip the caption where it would not fit.
        if x1 - x0 >= 11.0 * fr.char_w() + 8.0 {
            w!(
                s,
                r#"<text x="{}" y="{}" text-anchor="middle">none listed</text>"#,
                r1(f64::midpoint(x0, x1)),
                r1(TOP + fr.lay.plot_h * 0.6)
            );
        }
    }
    if !d.is_empty() {
        w!(s, r#"<path class="c-none" d="{d}"/>"#);
    }
}

/// The line (all runs in one path) and the dots, in the current colour.
fn series_marks(s: &mut String, segs: &Segments, sc: &Scale) {
    let ln: String = segs
        .runs
        .iter()
        .filter(|r| r.len() > 1)
        .map(|r| line_d(r, sc))
        .collect();
    if !ln.is_empty() {
        w!(s, r#"<path class="c-ln" d="{ln}"/>"#);
    }
    dots(s, segs, sc);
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

/// Dots for lone points, which have no line, and for the latest price while the
/// series is live. One path of zero-length round-capped segments, not one element each.
fn dots(s: &mut String, segs: &Segments, sc: &Scale) {
    let mut d = String::new();
    for run in segs.runs.iter().filter(|r| r.len() == 1) {
        w!(d, "M{} {}h0", sc.x(run[0].t), sc.y(run[0].median));
    }
    let latest = segs
        .runs
        .last()
        .and_then(|r| r.last().filter(|_| r.len() > 1))
        .filter(|_| segs.live);
    if let Some(p) = latest {
        w!(d, "M{} {}h0", sc.x(p.t), sc.y(p.median));
    }
    if !d.is_empty() {
        w!(s, r#"<path class="c-dot" d="{d}"/>"#);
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
fn supply(s: &mut String, pts: &[Point], lay: &Layout, sc: &Scale) {
    let counted: Vec<&Point> = pts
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

/// About one label per `spacing` units of width.
fn max_time_ticks(plot_w: f64, spacing: f64) -> usize {
    let mut n = 2;
    while fu(n + 1) * spacing <= plot_w {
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
    use super::super::{Outcome, TimeRange};
    use super::*;

    fn full(days: i64, supply: bool) -> Spec<'static> {
        Spec {
            unit: "ex",
            icon: None,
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
            icon: None,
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
    fn charts_with_an_axis_icon_match_golden() {
        let icon = Some("https://web.poecdn.com/image/Art/2DItems/Currency/CurrencyModValues.png");
        let wide = Spec {
            unit: "divine",
            icon,
            ..full(7, true)
        };
        golden("week-icon", &line(&fixtures::week(), &wide));
        golden(
            "compare-icon",
            &compare(
                &fixtures::compared(),
                &Spec {
                    supply: false,
                    ..wide
                },
            ),
        );
        let compact = Spec {
            icon,
            ..Spec::compact("divine", range(7))
        };
        golden("week-compact-icon", &line(&fixtures::week(), &compact));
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
        assert!(svg.contains("<title id=\"t") && svg.contains("aria-labelledby=\"t"));
        assert!(!svg.contains("aria-label=\"median"));
        // The no_rates gap splits the line into two runs, drawn as one path.
        assert_eq!(svg.matches("class=\"c-ln\"").count(), 1);
        let d = svg
            .split("class=\"c-ln\" d=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(d.matches('M').count() >= 3, "{d}");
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
    fn empty_series_render_without_panicking() {
        let empty = Series {
            label: "x".into(),
            points: vec![],
        };
        let chart = line(&empty, &full(7, true));
        assert!(chart.contains("no data") && chart.contains("c-grid"));
        assert!(sparkline(&empty, &spark_spec()).starts_with("<svg"));
        let cmp = compare(&[empty], &full(7, false));
        assert!(cmp.contains("no data") && cmp.contains("c-leg") && cmp.contains("c-grid"));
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

    fn pt(t: i64, outcome: Outcome, median: f64) -> Point {
        let priced = outcome == Outcome::Priced;
        Point {
            t,
            median: priced.then_some(median),
            low: priced.then_some(median * 0.9),
            high: priced.then_some(median * 1.1),
            total: if priced { 37 } else { 0 },
            outcome,
        }
    }

    /// `n` points over the last 7 days cycling through `pattern`; prices zig-zag
    /// so every point is a distinct coordinate.
    fn cycling(n: i64, pattern: &[Outcome]) -> Series {
        let r = range(7);
        let step = (r.to - r.from) / n;
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        Series {
            label: "worst case".into(),
            points: (0..n)
                .map(|i| {
                    let o = pattern[usize::try_from(i).unwrap() % pattern.len()];
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    // Pseudo-random prices: real data does not zig-zag, and gzip loves repeats.
                    let price = 50.0 + f64::from(u32::try_from(state >> 40).unwrap()) / 1000.0;
                    pt(r.from + i * step, o, price)
                })
                .collect(),
        }
    }

    #[test]
    fn worst_case_sizes_are_bounded() {
        use Outcome::{NoListings, NoRates, Priced};
        let blocks: Vec<Outcome> = std::iter::repeat_n(Priced, 20)
            .chain(std::iter::repeat_n(NoListings, 64))
            .collect();
        let patterns: [&[Outcome]; 6] = [
            &[Priced, NoListings],
            &[Priced, NoRates],
            &[Priced, Priced, NoListings],
            &[Priced, NoListings, Priced, NoRates],
            &[Priced, NoListings, NoListings],
            // Mostly empty buckets alternating with priced ones once thinned.
            &blocks,
        ];
        for pattern in patterns {
            // Under max_points (passed through whole) and over it (thinned).
            for n in [120, 5000] {
                let series = cycling(n, pattern);
                let big = line(&series, &full(7, true));
                assert!(
                    big.len() < 10_000,
                    "{pattern:?} {n}: line is {} bytes",
                    big.len()
                );
                assert!(
                    gzipped(&big) < 3_500,
                    "{pattern:?} {n}: line gzips to {}",
                    gzipped(&big)
                );

                let five: Vec<Series> = (0..5)
                    .map(|k| {
                        let mut s = series.clone();
                        let scale = 1.0 + 0.13 * f64::from(k);
                        for p in &mut s.points {
                            p.median = p.median.map(|m| m * scale);
                            p.low = p.low.map(|m| m * scale);
                            p.high = p.high.map(|m| m * scale);
                        }
                        s
                    })
                    .collect();
                let cmp = compare(&five, &full(7, false));
                assert!(
                    cmp.len() < 12_000,
                    "{pattern:?} {n}: compare is {} bytes",
                    cmp.len()
                );
                assert!(
                    gzipped(&cmp) < 6_000,
                    "{pattern:?} {n}: compare gzips to {}",
                    gzipped(&cmp)
                );

                let spark = sparkline(&series, &spark_spec());
                assert!(
                    spark.len() < 600,
                    "{pattern:?} {n}: sparkline is {} bytes",
                    spark.len()
                );
                assert!(
                    gzipped(&spark) < 400,
                    "{pattern:?} {n}: sparkline gzips to {}",
                    gzipped(&spark)
                );
            }
        }
    }

    fn texts(svg: &str, char_w: f64) -> Vec<(f64, f64, f64, f64, String)> {
        // (left, right, top, bottom, content), with 6 units per character at the 11px font.
        let mut out = Vec::new();
        for chunk in svg.split("<text ").skip(1) {
            let (attrs, rest) = chunk.split_once('>').unwrap();
            let content = rest.split("</text>").next().unwrap();
            let num = |key: &str| -> f64 {
                let pat = format!(" {key}=\"");
                let pat = if attrs.starts_with(&pat[1..]) {
                    pat[1..].to_owned()
                } else {
                    pat
                };
                attrs
                    .split(&pat)
                    .nth(1)
                    .unwrap()
                    .split('"')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            };
            let (x, y) = (num("x"), num("y"));
            let width = char_w * f64::from(u32::try_from(content.chars().count()).unwrap());
            let (l, r) = if attrs.contains("text-anchor=\"end\"") {
                (x - width, x)
            } else if attrs.contains("text-anchor=\"middle\"") {
                (x - width / 2.0, x + width / 2.0)
            } else {
                (x, x + width)
            };
            out.push((l, r, y - 8.0, y + 2.0, content.to_owned()));
        }
        out
    }

    fn view_width(svg: &str) -> f64 {
        svg.split("viewBox=\"0 0 ")
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn labels_never_overlap_or_leave_the_chart() {
        let compact = Spec::compact("ex", range(7));
        let long = |spec: Spec<'static>| Spec {
            range: TimeRange {
                from: fixtures::NOW - 800 * 86_400,
                ..spec.range
            },
            ..spec
        };
        let charts = [
            (line(&fixtures::week(), &full(7, true)), 6.0),
            (line(&fixtures::day(), &full(1, true)), 6.0),
            (line(&fixtures::expired(), &full(3, false)), 6.0),
            (compare(&fixtures::compared(), &full(7, false)), 6.0),
            (line(&fixtures::week(), &compact), 7.2),
            // Year labels on a long range, at both sizes.
            (line(&fixtures::week(), &long(full(7, false))), 6.0),
            (line(&fixtures::week(), &long(compact)), 7.2),
        ];
        for (svg, char_w) in charts {
            let boxes = texts(&svg, char_w);
            let width = view_width(&svg);
            assert!(boxes.len() > 3);
            for (i, a) in boxes.iter().enumerate() {
                assert!(
                    a.0 >= 0.0 && a.1 <= width,
                    "{:?} leaves the chart ({}..{} of {width})",
                    a.4,
                    a.0,
                    a.1
                );
                for b in &boxes[i + 1..] {
                    let overlap = a.0 < b.1 && b.0 < a.1 && a.2 < b.3 && b.2 < a.3;
                    assert!(!overlap, "{:?} overlaps {:?}", a.4, b.4);
                }
            }
        }
    }

    #[test]
    fn empty_message_follows_the_points_in_range() {
        // Data only outside the range reads as no data, not "no priced listings".
        let outside = Series {
            label: "old".into(),
            points: vec![pt(fixtures::NOW - 30 * 86_400, Outcome::Priced, 5.0)],
        };
        assert!(line(&outside, &full(7, false)).contains("no data in this period"));
        let cmp = compare(&[outside.clone(), outside], &full(7, false));
        assert!(cmp.contains("no data in this period") && !cmp.contains("no priced listings"));
        let gaps = Series {
            label: "gaps".into(),
            points: vec![pt(fixtures::NOW - 3600, Outcome::NoListings, 0.0)],
        };
        assert!(compare(&[gaps], &full(7, false)).contains("no priced listings"));
    }

    #[test]
    fn none_listed_caption_needs_room() {
        let r = range(7);
        let mk = |gap: i64| Series {
            label: "g".into(),
            points: (0..100)
                .map(|i| {
                    let t = r.from + i * 6000;
                    let gone = t > r.from + 300_000 && t < r.from + 300_000 + gap;
                    pt(
                        t,
                        if gone {
                            Outcome::NoListings
                        } else {
                            Outcome::Priced
                        },
                        100.0 + f64::from(i32::try_from(i % 5).unwrap()),
                    )
                })
                .collect(),
        };
        assert!(!line(&mk(30_000), &full(7, false)).contains(">none listed<"));
        assert!(line(&mk(120_000), &full(7, false)).contains(">none listed<"));
    }

    fn path_ys(svg: &str, class: &str) -> Vec<f64> {
        let d = svg
            .split(&format!("class=\"{class}\" d=\""))
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        d.split(['M', ' '])
            .filter(|v| !v.is_empty())
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, v)| v.parse().unwrap())
            .collect()
    }

    fn flat_series(median: f64, wobble: f64) -> Series {
        let r = range(7);
        Series {
            label: "flat".into(),
            points: (0..60)
                .map(|i| {
                    let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
                    pt(
                        r.from + i * 10_000,
                        Outcome::Priced,
                        median * (1.0 + sign * wobble),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn a_flat_series_looks_flat_and_centred() {
        // A 1% wobble spans well under a quarter of the plot.
        let spec = Spec {
            supply: false,
            ..full(7, false)
        };
        let line_ys = path_ys(&line(&flat_series(300.0, 0.005), &spec), "c-ln");
        let plot_h = f64::from(spec.height) - TOP - AXIS;
        let span = line_ys.iter().copied().fold(f64::MIN, f64::max)
            - line_ys.iter().copied().fold(f64::MAX, f64::min);
        assert!(span < 0.25 * plot_h, "span {span} of {plot_h}");

        let spark = sparkline(&flat_series(300.0, 0.005), &spark_spec());
        let ys = path_ys(&spark, "c-ln");
        let span = ys.iter().copied().fold(f64::MIN, f64::max)
            - ys.iter().copied().fold(f64::MAX, f64::min);
        assert!(span < 0.25 * 28.0, "sparkline span {span}");
        let mid = f64::midpoint(
            ys.iter().copied().fold(f64::MIN, f64::max),
            ys.iter().copied().fold(f64::MAX, f64::min),
        );
        assert!((mid - 14.0).abs() < 2.0, "centre {mid}");
    }

    #[test]
    fn an_icon_replaces_the_unit_text_on_the_axis() {
        let spec = Spec {
            icon: Some("https://cdn.example/a\"b.png"),
            ..full(7, false)
        };
        let svg = line(&fixtures::day(), &spec);
        assert!(
            svg.contains(r#"<image href="https://cdn.example/a&quot;b.png""#),
            "{svg}"
        );
        assert!(svg.contains(">ex</text>"), "the name stays beside the icon");
    }

    #[test]
    fn hostile_text_is_escaped_and_clipped() {
        let mut s = fixtures::day();
        s.label = format!("\"><script>alert(1)</script>{}", "x".repeat(200));
        let spec = Spec {
            unit: "\"><b>ex</b>",
            ..full(1, true)
        };
        for svg in [
            compare(&[s.clone(), s.clone()], &spec),
            line(&s, &spec),
            sparkline(&s, &spec),
        ] {
            assert!(!svg.contains("<script") && !svg.contains("<b>"), "{svg}");
            assert!(svg.len() < 20_000);
        }
        let cmp = compare(&[s.clone(), s], &spec);
        assert!(cmp.contains('…'));
        assert!(!cmp.contains(&"x".repeat(100)));
    }

    #[test]
    fn extreme_prices_do_not_break_the_svg() {
        let mut s = fixtures::day();
        s.points[3].median = Some(f64::INFINITY);
        s.points[4].median = Some(f64::NAN);
        s.points[5].median = Some(1e300);
        s.points[6].low = Some(-1e300);
        s.points[7].high = Some(f64::NAN);
        for svg in [
            line(&s, &full(1, true)),
            compare(&[s.clone(), s.clone()], &full(1, false)),
            sparkline(&s, &spark_spec()),
        ] {
            for bad in ["NaN", "inf", "∞"] {
                assert!(!svg.contains(bad), "{bad} in output");
            }
        }
        let alt = describe(&s.points, "ex", range(1));
        assert!(
            alt.starts_with("median ") && !alt.contains("inf") && !alt.contains("NaN"),
            "{alt}"
        );

        let flat = flat_series(1e-12, 0.0);
        assert!(!line(&flat, &full(7, false)).contains("NaN"));
        let huge = flat_series(9e11, 0.5);
        assert!(!line(&huge, &full(7, false)).contains("NaN"));
    }

    #[test]
    fn only_gaps_still_draw_axes_and_shading() {
        let r = range(2);
        let gaps = Series {
            label: "gaps".into(),
            points: (0..20)
                .map(|i| pt(r.from + i * 3600, Outcome::NoListings, 0.0))
                .collect(),
        };
        let svg = line(&gaps, &full(2, true));
        assert!(
            svg.contains("c-none") && svg.contains("c-grid") && svg.contains("no priced listings")
        );
        assert!(svg.contains(">none listed now"));
    }

    #[test]
    fn compact_preset_is_narrow_with_larger_text_class() {
        let spec = Spec::compact("ex", range(7));
        let svg = line(&fixtures::week(), &spec);
        assert!(svg.contains("viewBox=\"0 0 360 220\"") && svg.contains("c-sm"));
        assert!(!line(&fixtures::week(), &full(7, true)).contains("c-sm"));
    }

    #[test]
    fn charts_are_title_and_caption_described() {
        let svg = line(&fixtures::week(), &full(7, true));
        assert!(svg.contains("</title>"));
        let cmp = compare(&fixtures::compared(), &full(7, false));
        assert!(cmp.contains("<figcaption id=\"c") && !cmp.contains("<title"));
        let id = cmp
            .split("aria-labelledby=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(cmp.contains(&format!("<figcaption id=\"{id}\"")));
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
