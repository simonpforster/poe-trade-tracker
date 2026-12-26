//! The refresh floor: two snapshots of one search are never closer than this
//! (owner decision, 2026-12-24; ADR 0003).

/// The least time between two snapshots of one search, whatever asked for the second.
pub const MIN_REFRESH_GAP_S: u32 = 3 * 3_600;

/// A search not viewed for this long goes dormant: history kept, no refresh.
pub const DORMANT_AFTER_S: i64 = 14 * 86_400;

/// How often a search is refreshed once it was last viewed `idle_s` seconds ago: every 3 h
/// within a day, then 6 h up to 3 days, 12 h up to 7 days and 24 h up to 14 days (ADR 0003).
/// Never under the floor; past [`DORMANT_AFTER_S`] a search is dormant and this is not asked.
#[must_use]
pub fn interval_for_idle(idle_s: i64) -> u32 {
    const DAY: i64 = 86_400;
    let hours = if idle_s <= DAY {
        3
    } else if idle_s <= 3 * DAY {
        6
    } else if idle_s <= 7 * DAY {
        12
    } else {
        24
    };
    hours * 3_600
}

/// The earliest second a search with this last snapshot may be refreshed again.
#[must_use]
pub fn earliest_refresh(last_snapshot: Option<i64>) -> i64 {
    last_snapshot.map_or(i64::MIN, |at| {
        at.saturating_add(i64::from(MIN_REFRESH_GAP_S))
    })
}

/// `wanted` moved out to the floor, for a search whose last snapshot is `last_snapshot`.
#[must_use]
pub fn due_after_floor(wanted: i64, last_snapshot: Option<i64>) -> i64 {
    wanted.max(earliest_refresh(last_snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_grows_with_the_time_since_the_last_view() {
        let day = 86_400;
        let hours = |idle| interval_for_idle(idle) / 3_600;
        assert_eq!(hours(-5), 3, "a clock step back is a fresh view");
        assert_eq!(hours(0), 3);
        assert_eq!(hours(day), 3);
        assert_eq!(hours(day + 1), 6);
        assert_eq!(hours(3 * day), 6);
        assert_eq!(hours(3 * day + 1), 12);
        assert_eq!(hours(7 * day), 12);
        assert_eq!(hours(7 * day + 1), 24);
        assert_eq!(hours(DORMANT_AFTER_S), 24);
    }

    #[test]
    fn the_interval_never_shrinks_as_a_search_goes_unviewed() {
        let mut last = 0;
        for idle in (0..DORMANT_AFTER_S).step_by(997) {
            let interval = interval_for_idle(idle);
            assert!(interval >= MIN_REFRESH_GAP_S && interval >= last, "{idle}");
            last = interval;
        }
    }

    #[test]
    fn a_first_snapshot_has_no_floor() {
        assert_eq!(due_after_floor(5, None), 5);
    }

    #[test]
    fn the_floor_holds_a_sooner_wish_back_and_leaves_a_later_one() {
        let gap = i64::from(MIN_REFRESH_GAP_S);
        assert_eq!(due_after_floor(100, Some(0)), gap);
        assert_eq!(due_after_floor(gap + 1, Some(0)), gap + 1);
    }

    #[test]
    fn the_floor_and_the_dormant_limit_are_the_decided_ones() {
        assert_eq!(MIN_REFRESH_GAP_S, 10_800);
        assert_eq!(DORMANT_AFTER_S, 1_209_600);
    }
}
