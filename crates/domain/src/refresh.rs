//! The refresh floor: two snapshots of one search are never closer than this
//! (owner decision, 2026-12-24; ADR 0003).

/// The least time between two snapshots of one search, whatever asked for the second.
pub const MIN_REFRESH_GAP_S: u32 = 3 * 3_600;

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
    fn a_first_snapshot_has_no_floor() {
        assert_eq!(due_after_floor(5, None), 5);
    }

    #[test]
    fn the_floor_holds_a_sooner_wish_back_and_leaves_a_later_one() {
        let gap = i64::from(MIN_REFRESH_GAP_S);
        assert_eq!(due_after_floor(100, Some(0)), gap);
        assert_eq!(due_after_floor(gap + 1, Some(0)), gap + 1);
    }
}
