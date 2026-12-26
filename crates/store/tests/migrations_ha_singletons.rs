//! Migration 0111 (HA-D7): `task.supervisor_instance` and `capability_health.writer` are nullable uuid columns.

use chrono::Utc;
use kubeclaw_store::capability_health::{self as health, HealthRow};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::registry::{put_capability, CapabilityManifest};
use kubeclaw_store::task::{create_task, CreateOutcome, NewTask};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::Row;

#[tokio::test]
async fn the_ha_singletons_migration_adds_nullable_supervisor_instance_and_writer() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (table, column) in [
        ("task", "supervisor_instance"),
        ("capability_health", "writer"),
    ] {
        let row = sqlx::query(
            "SELECT is_nullable, data_type FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2",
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
    // Existing rows read NULL: a task and a health row written the way every pre-migration writer did (neither names the new columns).
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = load_or_create_conversation(&pool, "c1", "room")
        .await
        .unwrap();
    put_capability(&pool, &capability("docs")).await.unwrap();
    let created = create_task(
        &pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "docs",
            external_id: "t1",
            principal: PrincipalId(user),
            channel_instance: "c1",
            conversation_ref: "room",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "a task",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(created, CreateOutcome::Created(_)), "{created:?}");
    let now = Utc::now();
    health::upsert(
        &pool,
        &HealthRow {
            seq: 1,
            writer: None,
            name: "docs".into(),
            status: "healthy".into(),
            consecutive_failures: 0,
            last_ok_at: Some(now),
            last_checked_at: Some(now),
            last_error: None,
            updated_at: now,
        },
    )
    .await
    .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "positive control: the task row exists");
    let nulls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task WHERE supervisor_instance IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(nulls, 1);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM capability_health")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1, "positive control: the health row exists");
    let nulls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM capability_health WHERE writer IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(nulls, 1);
}

fn capability(name: &str) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        name: name.to_string(),
        image: format!("registry.example/{name}@sha256:{}", "0".repeat(64)),
        endpoint: format!("http://{name}.acme.svc.cluster.local:8080/mcp"),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        uses: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: Default::default(),
    }
}
