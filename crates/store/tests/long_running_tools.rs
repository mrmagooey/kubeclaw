//! Migration 0124 and the stored per-tool capability call timeouts
//! (docs/specs/2026-12-24-v2-long-running-tools.md LT2, LT25).

use chrono::Utc;
use kubeclaw_store::capability::load_all_capability_manifests;
use kubeclaw_store::capability_health::{self as health, HealthRow};
use kubeclaw_store::registry::{
    get_capability, put_capability, tool_timeouts_from_db, CapabilityManifest, PutOutcome,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::collections::BTreeMap;

const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

async fn migrate_to(pool: &PgPool, version: i64) {
    let mut m = sqlx::migrate!("./migrations");
    m.migrations = m
        .migrations
        .iter()
        .filter(|x| x.version <= version)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    m.run(pool).await.expect("partial migrate");
}

fn a_capability(name: &str, timeouts: &[(&str, u32)]) -> CapabilityManifest {
    CapabilityManifest {
        upstream: None,
        tools: None,
        approval_tools: Vec::new(),
        parallel_tools: Vec::new(),
        uses: Default::default(),
        name: name.to_string(),
        image: format!("ghcr.io/kubeclaw/{name}@sha256:{DIGEST}"),
        endpoint: "http://capability-echo:8080/mcp".to_string(),
        credentials: vec![],
        user_credentials: Vec::new(),
        hooks: vec![],
        hook_config: Default::default(),
        identity_claims: None,
        workload: None,
        tool_timeouts: timeouts.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
    }
}

async fn insert_old_capability(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint) VALUES ($1, $2, 'http://x:1/mcp')",
    )
    .bind(name)
    .bind(format!("img@sha256:{DIGEST}"))
    .execute(pool)
    .await
    .unwrap();
}

fn sqlstate(e: sqlx::Error) -> String {
    e.as_database_error()
        .and_then(|d| d.code().map(|c| c.to_string()))
        .unwrap_or_default()
}

#[tokio::test]
async fn migration_0124_adds_the_column_and_widens_the_profile_check() {
    let (pool, _g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    migrate_to(&pool, 123).await;
    insert_old_capability(&pool, "old").await;
    sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, max_iterations) VALUES ('p25', 'd', 's', 25)")
        .execute(&pool)
        .await
        .unwrap();
    migrate_to(&pool, 124).await;

    let old: serde_json::Value =
        sqlx::query_scalar("SELECT tool_timeouts FROM capability_manifest WHERE name = 'old'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(old, serde_json::json!({}));
    let err = sqlx::query("UPDATE capability_manifest SET tool_timeouts = '[]' WHERE name = 'old'")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(err), "23514");

    for ok in [100, 1] {
        sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, max_iterations) VALUES ($1, 'd', 's', $2)")
            .bind(format!("p{ok}"))
            .bind(ok)
            .execute(&pool)
            .await
            .unwrap();
    }
    for bad in [101, 0] {
        let err = sqlx::query("INSERT INTO agent_profile (name, description, system_prompt, max_iterations) VALUES ($1, 'd', 's', $2)")
            .bind(format!("bad{bad}"))
            .bind(bad)
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(sqlstate(err), "23514", "max_iterations {bad}");
    }
    let kept: i32 = sqlx::query("SELECT max_iterations FROM agent_profile WHERE name = 'p25'")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept, 25);
}

#[tokio::test]
async fn put_capability_round_trips_tool_timeouts_and_an_identical_re_put_is_unchanged() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let m = a_capability("slowcap", &[("slow", 200)]);
    assert!(matches!(
        put_capability(&pool, &m).await.unwrap(),
        PutOutcome::Created
    ));
    assert_eq!(
        get_capability(&pool, "slowcap")
            .await
            .unwrap()
            .unwrap()
            .tool_timeouts,
        m.tool_timeouts
    );
    let rows = load_all_capability_manifests(&pool).await.unwrap();
    assert_eq!(
        rows.iter()
            .find(|r| r.name == "slowcap")
            .unwrap()
            .tool_timeouts,
        m.tool_timeouts
    );

    let again = put_capability(&pool, &m).await.unwrap();
    assert!(matches!(
        again,
        PutOutcome::Updated {
            manifest_changed: false,
            ..
        }
    ));

    health::upsert(
        &pool,
        &HealthRow {
            name: "slowcap".into(),
            status: "healthy".into(),
            consecutive_failures: 0,
            last_ok_at: Some(Utc::now()),
            last_checked_at: Some(Utc::now()),
            last_error: None,
            seq: 1,
            writer: None,
            updated_at: Utc::now(),
        },
    )
    .await
    .unwrap();
    let longer = a_capability("slowcap", &[("slow", 300)]);
    let out = put_capability(&pool, &longer).await.unwrap();
    assert!(matches!(
        out,
        PutOutcome::Updated {
            manifest_changed: false,
            ..
        }
    ));
    assert_eq!(
        get_capability(&pool, "slowcap")
            .await
            .unwrap()
            .unwrap()
            .tool_timeouts,
        longer.tool_timeouts
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM capability_health WHERE name = 'slowcap'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "healthy");
}

#[tokio::test]
async fn an_old_shaped_upsert_leaves_tool_timeouts_untouched() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    put_capability(&pool, &a_capability("keep", &[("slow", 200)]))
        .await
        .unwrap();
    let old_upsert = "INSERT INTO capability_manifest (name, image, endpoint, credentials, user_credentials, hooks, uses, identity_claims, workload_namespace, workload_service_account, hook_config, approval_tools, parallel_tools, upstream, tools) \
         VALUES ($1, $2, 'http://y:1/mcp', '{}', '{}', '{}', '{}', NULL, NULL, NULL, '{}', '[]', '[]', NULL, NULL) \
         ON CONFLICT (name) DO UPDATE SET image = EXCLUDED.image, endpoint = EXCLUDED.endpoint, \
            credentials = EXCLUDED.credentials, user_credentials = EXCLUDED.user_credentials, hooks = EXCLUDED.hooks, \
            uses = EXCLUDED.uses, identity_claims = EXCLUDED.identity_claims, workload_namespace = EXCLUDED.workload_namespace, \
            workload_service_account = EXCLUDED.workload_service_account, hook_config = EXCLUDED.hook_config, \
            approval_tools = EXCLUDED.approval_tools, parallel_tools = EXCLUDED.parallel_tools, upstream = EXCLUDED.upstream, tools = EXCLUDED.tools";
    for name in ["keep", "fresh"] {
        sqlx::query(old_upsert)
            .bind(name)
            .bind(format!("img@sha256:{DIGEST}"))
            .execute(&pool)
            .await
            .unwrap();
    }
    let read = |name: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT tool_timeouts FROM capability_manifest WHERE name = $1",
            )
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(read("keep").await, serde_json::json!({"slow": 200}));
    assert_eq!(read("fresh").await, serde_json::json!({}));
}

#[test]
fn tool_timeouts_from_db_is_lenient() {
    use serde_json::json;
    let long_key = "k".repeat(65);
    for not_object in [json!([]), json!("x"), json!(null), json!(5)] {
        assert!(
            tool_timeouts_from_db("c", &not_object).is_empty(),
            "{not_object}"
        );
    }
    for bad in [
        json!({"a b": 5}),
        json!({"ok": 0}),
        json!({"ok": 3601}),
        json!({"ok": "5"}),
        json!({"ok": -1}),
        json!({"ok": 1.5}),
        json!({ long_key.clone(): 5 }),
    ] {
        assert!(tool_timeouts_from_db("c", &bad).is_empty(), "{bad}");
    }
    let kept = tool_timeouts_from_db("c", &json!({"ok": 1, "also": 3600, "bad": 0}));
    assert_eq!(
        kept,
        BTreeMap::from([("ok".to_string(), 1), ("also".to_string(), 3600)])
    );
}
