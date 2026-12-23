//! Number helpers. Pedantic clippy forbids lossy `as` casts, so conversions live here.

/// Exact for any `i64` up to rounding in the last bits: high and low halves converted separately.
pub fn f(n: i64) -> f64 {
    let high = i32::try_from(n >> 32).unwrap_or(0);
    let low = u32::try_from(n & 0xFFFF_FFFF).unwrap_or(0);
    f64::from(high) * 4_294_967_296.0 + f64::from(low)
}

pub fn fu(n: usize) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

/// One decimal keeps coordinates short.
pub fn r1(v: f64) -> f64 {
    if v.is_finite() {
        // + 0.0 turns -0 into 0, which prints shorter.
        (v * 10.0).round() / 10.0 + 0.0
    } else {
        0.0
    }
}

/// At most `max` characters, ending in an ellipsis when cut.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        f64::midpoint(values[mid - 1], values[mid])
    })
}

pub fn trim(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

/// A price for prose: three or so significant figures.
#[must_use]
pub fn price(v: f64) -> String {
    let a = v.abs();
    let decimals = if a >= 100.0 {
        0
    } else if a >= 10.0 {
        1
    } else if a >= 1.0 {
        2
    } else {
        3
    };
    trim(v, decimals)
}

/// An axis label: `step` fixes the decimals so every tick looks alike.
pub fn tick_label(v: f64, step: f64) -> String {
    // The k form only when the step survives it, or distinct ticks would share a label.
    if v.abs() >= 10_000.0 && step >= 100.0 {
        return format!("{}k", trim(v / 1000.0, decimals(step / 1000.0)));
    }
    trim(v, decimals(step))
}

fn decimals(step: f64) -> usize {
    // step is 1, 2 or 5 times a power of ten, so this is exact enough.
    let mut d = 0;
    let mut s = step;
    while s < 0.999 && d < 6 {
        s *= 10.0;
        d += 1;
    }
    d
}

/// A short stable hash (FNV-1a): the same across builds, unlike `DefaultHasher`.
#[must_use]
pub fn fnv(bytes: impl AsRef<[u8]>) -> u64 {
    bytes.as_ref().iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_of_odd_and_even() {
        assert_eq!(median(&mut [3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(median(&mut []), None);
    }

    #[test]
    fn prices_read_naturally() {
        assert_eq!(price(312.4), "312");
        assert_eq!(price(12.5), "12.5");
        assert_eq!(price(3.0), "3");
        assert_eq!(price(0.0456), "0.046");
    }

    #[test]
    fn tick_labels_share_decimals() {
        assert_eq!(tick_label(250.0, 50.0), "250");
        assert_eq!(tick_label(0.5, 0.5), "0.5");
        assert_eq!(tick_label(1.0, 0.5), "1");
        assert_eq!(tick_label(0.25, 0.05), "0.25");
        assert_eq!(tick_label(12_500.0, 500.0), "12.5k");
        assert_eq!(tick_label(10_025.0, 25.0), "10025");
        assert_eq!(tick_label(10_100.0, 100.0), "10.1k");
    }

    #[test]
    fn converts_large_integers() {
        assert!((f(5_000_000_000) - 5e9).abs() < 1.0);
        assert!((f(-5_000_000_000) + 5e9).abs() < 1.0);
        assert!(f(i64::MAX).is_finite() && f(i64::MIN).is_finite());
    }

    #[test]
    fn clips_by_characters() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "ab…");
        assert_eq!(clip("ééééé", 4).chars().count(), 4);
    }

    #[test]
    fn escapes_markup() {
        assert_eq!(esc("a<b & \"c\""), "a&lt;b &amp; &quot;c&quot;");
    }
}
