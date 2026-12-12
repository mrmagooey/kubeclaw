//! Migration 0112 (HA-D19/D20): the admin-state tables and the single registry generation row.

use sqlx::Row;

#[tokio::test]
async fn the_ha_admin_state_migration_creates_the_four_tables_and_the_generation_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for table in [
        "admin_session",
        "login_attempt",
        "code_attempt",
        "registry_generation",
    ] {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema = current_schema() AND table_name = $1",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "{table} missing");
    }
    let row = sqlx::query("SELECT id, value FROM registry_generation")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(row.len(), 1);
    assert_eq!(row[0].get::<i32, _>("id"), 1);
    assert_eq!(row[0].get::<i64, _>("value"), 0);
    let second = sqlx::query("INSERT INTO registry_generation VALUES (2, 0)")
        .execute(&pool)
        .await;
    assert!(second.is_err(), "the check must refuse a second row");
}
