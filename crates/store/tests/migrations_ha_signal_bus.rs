//! Migration 0113 (HA-D8, HA-D10): the turn cancel flag columns and their partial index.

#[tokio::test]
async fn the_signal_bus_migration_adds_the_cancel_columns_and_the_partial_index() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (col, ty) in [
        ("cancel_requested_at", "timestamp with time zone"),
        ("cancel_requested_by", "uuid"),
    ] {
        let found: Option<(String, String)> = sqlx::query_as(
            "SELECT data_type, is_nullable FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = 'turn' AND column_name = $1",
        )
        .bind(col)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .map(|(t, n): (String, String)| (t, n));
        let (t, nullable) = found.unwrap_or_else(|| panic!("{col} missing"));
        assert_eq!(t, ty);
        assert_eq!(nullable, "YES");
    }
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE tablename = 'turn' AND indexname = 'turn_cancel_requested_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(def.contains("(owner_instance)"), "{def}");
    assert!(def.contains("cancel_requested_at IS NOT NULL"), "{def}");
    assert!(def.contains("state <> 'ended'"), "{def}");
    let fks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.key_column_usage \
         WHERE table_name = 'turn' AND column_name = 'cancel_requested_by' AND constraint_name IN \
         (SELECT constraint_name FROM information_schema.table_constraints WHERE constraint_type = 'FOREIGN KEY')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fks, 0, "cancel_requested_by must have no foreign key");
}

#[tokio::test]
async fn existing_rows_have_no_cancel_request() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM turn WHERE cancel_requested_at IS NOT NULL OR cancel_requested_by IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 0);
}
