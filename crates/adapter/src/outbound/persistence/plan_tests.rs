//! The queries the design leans on must use their indexes (ADR 0002).

use sqlx::SqlitePool;

use super::search_repo::{
    ACTIVE_SCORES_SQL, NEXT_DUE_SQL, WAKE_SQL, browse_sql, find_many_sql, ids_of_sql,
    pull_forward_sql, service_wake_sql, touch_sql,
};
use super::snapshot_repo::{HISTORY_SQL, UNPRICED_SQL, history_many_sql, latest_sql};
use crate::connect_database;
use poe_trade_tracker_application::port::search_repo::BrowseSort;

async fn pool() -> (SqlitePool, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect_database(dir.path().join("plan.db")).await.unwrap();
    (pool, dir)
}

/// The plan's text, one line per step.
async fn plan(pool: &SqlitePool, sql: &str, binds: usize) -> String {
    let mut query = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN QUERY PLAN {sql}"
    )));
    for n in 0..binds {
        query = query.bind(i64::try_from(n).unwrap());
    }
    query
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn the_scheduler_query_uses_the_partial_index() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, NEXT_DUE_SQL, 2).await;
    assert!(plan.contains("USING INDEX searches_due"), "{plan}");
    assert!(
        !plan.contains("USE TEMP B-TREE"),
        "the index gives the order: {plan}"
    );
}

#[tokio::test]
async fn the_pull_forward_seeks_its_ids_and_each_last_snapshot_by_index() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, &pull_forward_sql(4, 3), 11).await;
    assert!(
        plan.contains("SEARCH searches USING INTEGER PRIMARY KEY"),
        "{plan}"
    );
    assert!(plan.contains("snapshots_search_time"), "{plan}");
    assert!(!plan.contains("SCAN"), "no scan of any table: {plan}");
}

#[tokio::test]
async fn touches_and_id_lookups_seek_by_key() {
    let (pool, _dir) = pool().await;
    for (sql, binds, index) in [
        (touch_sql(3), 4, "INTEGER PRIMARY KEY"),
        (service_wake_sql(3), 4, "INTEGER PRIMARY KEY"),
        (ids_of_sql(3), 3, "public_id"),
        (find_many_sql(3), 3, "public_id"),
    ] {
        let plan = plan(&pool, &sql, binds).await;
        assert!(plan.contains(index), "{plan}");
        assert!(!plan.contains("SCAN"), "{plan}");
    }
}

#[tokio::test]
async fn a_different_state_test_does_not_use_the_partial_index() {
    // Why the scheduler's query repeats the predicate verbatim (ADR 0002).
    let (pool, _dir) = pool().await;
    for test in ["state = 'active'", "state <> 'ended'"] {
        let sql =
            format!("SELECT id FROM searches WHERE {test} AND next_due <= ? ORDER BY next_due");
        assert!(
            !plan(&pool, &sql, 1).await.contains("searches_due"),
            "{test}"
        );
    }
}

#[tokio::test]
async fn the_history_range_read_is_one_index_range() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, HISTORY_SQL, 3).await;
    assert!(
        plan.contains(
            "USING INDEX snapshots_search_time (search_id=? AND taken_at>? AND taken_at<?)"
        ),
        "{plan}"
    );
    assert!(!plan.contains("USE TEMP B-TREE"), "{plan}");
}

#[tokio::test]
async fn history_for_many_seeks_the_unique_key_in_order() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, &history_many_sql(3), 5).await;
    assert!(
        plan.contains(
            "USING INDEX snapshots_search_time (search_id=? AND taken_at>? AND taken_at<?)"
        ),
        "{plan}"
    );
    assert!(!plan.contains("SCAN"), "{plan}");
    assert!(!plan.contains("USE TEMP B-TREE"), "{plan}");
}

#[tokio::test]
async fn latest_for_many_seeks_the_unique_key_per_search() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, &latest_sql(3), 3).await;
    assert!(
        plan.contains("snapshots_search_time (search_id=?)"),
        "{plan}"
    );
    assert!(!plan.contains("SCAN sn"), "{plan}");
    // The cheapest item is a primary-key seek on (snapshot, rank 1), then the listing's rowid.
    assert!(
        !plan.contains("SCAN sl") && !plan.contains("SCAN li"),
        "{plan}"
    );
}

#[tokio::test]
async fn browsing_uses_the_keyset_indexes() {
    let (pool, _dir) = pool().await;
    for (sort, index) in [
        (BrowseSort::Popular, "searches_popular"),
        (BrowseSort::Recent, "searches_recent"),
    ] {
        for (with_cursor, binds) in [(true, 5), (false, 3)] {
            let plan = plan(&pool, &browse_sql(sort, with_cursor), binds).await;
            assert!(plan.contains(&format!("USING INDEX {index}")), "{plan}");
            assert!(!plan.contains("USE TEMP B-TREE"), "{plan}");
        }
    }
}

#[tokio::test]
async fn the_database_frees_pages_in_steps() {
    let (pool, _dir) = pool().await;
    let (mode,): (i64,) = sqlx::query_as("PRAGMA auto_vacuum")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mode, 2, "incremental");
}

#[tokio::test]
async fn the_fill_query_uses_the_no_rates_index() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, UNPRICED_SQL, 2).await;
    assert!(plan.contains("USING INDEX snapshots_no_rates"), "{plan}");
}

#[tokio::test]
async fn the_active_scores_read_uses_the_partial_index() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, ACTIVE_SCORES_SQL, 0).await;
    assert!(plan.contains("searches_due"), "{plan}");
}

#[tokio::test]
async fn the_wake_update_seeks_by_key_and_counts_wakes_by_index() {
    let (pool, _dir) = pool().await;
    let plan = plan(&pool, WAKE_SQL, 4).await;
    assert!(plan.contains("PRIMARY KEY"), "{plan}");
    assert!(plan.contains("search_wakes_at"), "{plan}");
}
