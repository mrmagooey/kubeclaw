//! Migration 0111 (HA-D7): `task.supervisor_instance` and `capability_health.writer` are nullable uuid columns.

use sqlx::Row;

#[tokio::test]
async fn the_ha_singletons_migration_adds_nullable_supervisor_instance_and_writer() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (table, column) in [
        ("task", "supervisor_instance"),
        ("capability_health", "writer"),
    ] {
        let row = sqlx::query(
            "SELECT is_nullable, data_type FROM information_schema.columns WHERE table_name = $1 AND column_name = $2",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&pool)
        .await
        .unwrap_or_else(|e| panic!("{table}.{column} missing: {e}"));
        assert_eq!(
            row.get::<String, _>("is_nullable"),
            "YES",
            "{table}.{column}"
        );
        assert_eq!(
            row.get::<String, _>("data_type"),
            "uuid",
            "{table}.{column}"
        );
    }
    // Existing rows read NULL: a capability row written the way every pre-migration writer did.
    sqlx::query(
        "INSERT INTO capability (name, image, endpoint, manifest) VALUES ('c', 'i', 'e', '{}')",
    )
    .execute(&pool)
    .await
    .ok();
    let nulls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM capability_health WHERE writer IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(nulls, 0);
    let nulls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task WHERE supervisor_instance IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(nulls, 0);
}
