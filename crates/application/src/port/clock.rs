use std::time::{SystemTime, UNIX_EPOCH};

/// Unix seconds now; a port so tests can fix the time.
pub trait Clock: Send + Sync {
    fn now(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_clock_reads_unix_seconds() {
        // After 2023 and before 2100: not a default, not milliseconds.
        let now = SystemClock.now();
        assert!((1_700_000_000..4_100_000_000).contains(&now), "{now}");
    }
}
