//! Migration 0130 (docs/specs/2026-12-27-v2-capability-notices.md 4.1): the `notice_grant` table.
use sqlx::PgPool;
use uuid::Uuid;

async fn pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(4))
        .await
}

#[tokio::test]
async fn the_migration_file_is_0130_and_applied() {
    let (pool, _g) = pool().await;
    let desc: Option<String> =
        sqlx::query_scalar("SELECT description FROM _sqlx_migrations WHERE version = 130")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(desc.as_deref(), Some("notice grant"));
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0130_notice_grant.sql")
        .is_file());
}

#[tokio::test]
async fn the_table_has_six_typed_columns() {
    let (pool, _g) = pool().await;
    let cols: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
         WHERE table_name = 'notice_grant' ORDER BY ordinal_position",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let want = [
        ("principal", "uuid"),
        ("capability", "text"),
        ("channel_instance", "text"),
        ("conversation_ref", "text"),
        ("created_at", "timestamp with time zone"),
        ("expires_at", "timestamp with time zone"),
    ];
    assert_eq!(cols.len(), want.len(), "{cols:?}");
    for ((n, t, nullable), (wn, wt)) in cols.iter().zip(want) {
        assert_eq!((n.as_str(), t.as_str(), nullable.as_str()), (wn, wt, "NO"));
    }
}

#[tokio::test]
async fn primary_key_check_indexes_and_no_foreign_key() {
    let (pool, _g) = pool().await;
    let pk: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
         WHERE i.indrelid = 'notice_grant'::regclass AND i.indisprimary ORDER BY array_position(i.indkey::int[], a.attnum::int)",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pk, ["principal", "capability"]);
    for (idx, def) in [
        (
            "notice_grant_conv_idx",
            "(channel_instance, conversation_ref)",
        ),
        ("notice_grant_expiry_idx", "(expires_at)"),
    ] {
        let d: String = sqlx::query_scalar(
            "SELECT indexdef FROM pg_indexes WHERE tablename = 'notice_grant' AND indexname = $1",
        )
        .bind(idx)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(d.ends_with(def), "{d}");
    }
    let fks: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_constraint WHERE conrelid = 'notice_grant'::regclass AND contype = 'f'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(fks, 0, "no foreign key");
    let ins = "INSERT INTO notice_grant (principal, capability, channel_instance, conversation_ref, created_at, expires_at) \
               VALUES ($1, 'echo', 'c1', 'r', now(), now() + $2::interval)";
    sqlx::query(ins)
        .bind(Uuid::new_v4())
        .bind("1 day")
        .execute(&pool)
        .await
        .unwrap();
    for bad in ["0 seconds", "-1 day"] {
        match sqlx::query(ins)
            .bind(Uuid::new_v4())
            .bind(bad)
            .execute(&pool)
            .await
        {
            Err(sqlx::Error::Database(e)) => {
                assert_eq!(e.constraint(), Some("notice_grant_expiry"), "{bad}")
            }
            other => panic!("{bad}: expected the check to fail, got {other:?}"),
        }
    }
}
