//! Server-rendered SVG charts from plain price series.
//!
//! Pure: no I/O and no clock; callers map their rows to [`Point`]. Colours come from
//! the CSS tokens in `templates/base.html` (classes `c-*`), so light and dark mode need no
//! work here.

mod change;
#[cfg(test)]
mod fixtures;
mod num;
mod render;
mod segments;
mod thin;
mod ticks;

pub use change::{Change, change_pct, describe};
pub use num::{fnv, price};
pub use render::{MAX_COMPARED, compare, line, sparkline};
pub use segments::{Segments, segment};
pub use thin::thin;
pub use ticks::{Tick, nice_ticks, time_ticks, widen};

/// How a snapshot ended (ADR 0002's `outcome`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Priced,
    NoListings,
    Expired,
    NoRates,
}

/// One history point (ADR 0003): prices are in the series' unit, `t` is unix seconds.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub t: i64,
    pub median: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
    pub total: u32,
    pub outcome: Outcome,
}

#[derive(Clone, Debug)]
pub struct Series {
    pub label: String,
    pub points: Vec<Point>,
}

/// Unix seconds, `from < to`.
#[derive(Clone, Copy, Debug)]
pub struct TimeRange {
    pub from: i64,
    pub to: i64,
}

impl TimeRange {
    pub(crate) fn span(self) -> i64 {
        self.to.saturating_sub(self.from).max(1)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Spec<'a> {
    /// The currency's name, such as `exalted` or `divine`: spoken in the text alternative
    /// and drawn on the axis when there is no icon.
    pub unit: &'a str,
    /// Drawn on the axis in place of the name.
    pub icon: Option<&'a str>,
    pub range: TimeRange,
    /// Width and height in SVG units. The page scales the SVG with CSS.
    pub width: u32,
    pub height: u32,
    /// Listing-count strip under the price (full charts only).
    pub supply: bool,
    /// Bound on the points drawn per series, whatever the input length.
    pub max_points: usize,
}

impl<'a> Spec<'a> {
    /// For narrow layouts (about 360 wide): fewer points and ticks, relatively larger text.
    #[must_use]
    pub fn compact(unit: &'a str, range: TimeRange) -> Self {
        Spec {
            unit,
            icon: None,
            range,
            width: 360,
            height: 220,
            supply: false,
            max_points: 60,
        }
    }

    /// Narrow specs get larger text and no minimum width (see `.c-sm` in base.html).
    pub(crate) fn is_compact(&self) -> bool {
        self.width < 480
    }
}
