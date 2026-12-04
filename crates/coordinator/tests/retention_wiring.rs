//! The retention settings reach the running loop (docs/specs/2026-12-02-v2-governance-docs-tests.md section 9): ONE test, in its own
//! binary because `serve` is process-global (the loop registry and the shutting-down flag; see `turn_recovery_serve.rs`) and the
//! retention counters are process-global statics. The config is built with `CoordinatorConfig::from_lookup` from a map (no process
//! environment is read or written), `build_wiring` and `serve` run it on a per-test database, and back-dated rows of three classes are
//! deleted by the loop's first pass (`KUBECLAW_RETENTION_TICK_SECS=1`) while the fresh control rows stay.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::retention::deleted_total;
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use kubeclaw_coordinator::CoordinatorConfig;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use server_world::wiring_with_llm;
use sqlx::PgPool;
use tokio::sync::watch;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(30);

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_config_from_a_map_drives_the_retention_loop_through_serve() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;

    let vars: HashMap<&str, &str> = HashMap::from([
        ("KUBECLAW_JOB_RUNNER", "none"),
        ("KUBECLAW_DATABASE_URL", "postgres://u:p@127.0.0.1:1/k"),
        ("KUBECLAW_CATALOG_PATH", "/nonexistent/catalog.json"),
        ("KUBECLAW_KEYRING_PATH", "/nonexistent/keyring.json"),
        (
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.invalid/anthropic",
        ),
        ("KUBECLAW_RETENTION_AUDIT_DAYS", "7"),
        ("KUBECLAW_RETENTION_TURN_DAYS", "1"),
        ("KUBECLAW_RETENTION_USAGE_DAYS", "1"),
        ("KUBECLAW_RETENTION_TICK_SECS", "1"),
    ]);
    let lookup = |k: &str| vars.get(k).map(OsString::from);
    let mut cfg = CoordinatorConfig::from_lookup(&lookup).expect("the map parses");
    assert_eq!(cfg.retention_audit_days, 7);
    assert_eq!(cfg.retention_turn_days, 1);
    assert_eq!(cfg.retention_usage_days, 1);
    assert_eq!(cfg.retention_tick_secs, Some(1));
    assert_eq!(cfg.retention_outbox_days, 30, "unset: the default");
    cfg.gateway_bind = "127.0.0.1:0".parse().unwrap();
    cfg.metrics_bind = Some("127.0.0.1:0".parse().unwrap());
    cfg.admin_bind = "127.0.0.1:0".parse().unwrap();
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    cfg.grpc_bind = "127.0.0.1:0".parse().unwrap();

    // Old rows (past each class's age) and fresh controls.
    insert_channel(&pool, "ret-chan", "none").await;
    let user = insert_user(&pool, "ret-user", None, "active").await;
    for age in [10, 0] {
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) \
             VALUES ($1, 'invoke', 'tool:x', 'allow', $3, now() - make_interval(days => $2))",
        )
        .bind(user)
        .bind(age)
        .bind(if age > 0 { "old" } else { "fresh" })
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, end_reason, owner_instance, \
                               lease_until, created_at, ended_at) \
             VALUES ($1, 'inbound', 'ret-chan', 'room', $2, 'ended', 'completed', $1, now(), \
                     now() - make_interval(days => $3), now() - make_interval(days => $3))",
        )
        .bind(Uuid::new_v4())
        .bind(user)
        .bind(if age > 0 { 3 } else { 0 })
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO llm_usage (created_at, principal, source, model, input_tokens, cache_creation_tokens, cache_read_tokens, \
                                    output_tokens) \
             VALUES (now() - make_interval(days => $2), $1, 'turn', 'm', 1, 0, 0, 1)",
        )
        .bind(user)
        .bind(if age > 0 { 3 } else { 0 })
        .execute(&pool)
        .await
        .unwrap();
    }
    let (audit0, turn0, usage0) = (
        deleted_total("audit"),
        deleted_total("turn"),
        deleted_total("usage"),
    );

    let (llm, _started, _release) = common::gated();
    let w = wiring_with_llm(
        pool.clone(),
        cfg,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
        llm,
    )
    .await
    .unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let (btx, mut brx) = watch::channel(BoundAddrs::default());
    let server = tokio::spawn(serve(
        w,
        shutdown,
        Arc::new(AtomicBool::new(false)),
        Some(btx),
    ));
    tokio::time::timeout(
        WAIT,
        brx.wait_for(|b| {
            b.grpc.is_some() && b.admin.is_some() && b.blob.is_some() && b.gateway.is_some()
        }),
    )
    .await
    .expect("listeners bound")
    .unwrap();

    let deadline = Instant::now() + WAIT;
    loop {
        let old = count(&pool, "SELECT (SELECT count(*) FROM authz_audit WHERE reason = 'old') \
                                      + (SELECT count(*) FROM turn WHERE ended_at < now() - interval '2 days') \
                                      + (SELECT count(*) FROM llm_usage WHERE created_at < now() - interval '2 days')")
            .await;
        if old == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the retention loop did not delete the old rows ({old} left)"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM authz_audit WHERE reason = 'fresh'"
        )
        .await,
        1,
        "control: audit kept"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM turn").await,
        1,
        "control: turn kept"
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM llm_usage").await,
        1,
        "control: usage kept"
    );
    assert!(deleted_total("audit") > audit0, "audit counter moved");
    assert!(deleted_total("turn") > turn0, "turn counter moved");
    assert!(deleted_total("usage") > usage0, "usage counter moved");
    let metrics = kubeclaw_coordinator::metrics::render_all();
    for class in ["audit", "turn", "usage"] {
        assert!(
            metrics.contains(&format!(
                "kubeclaw_retention_deleted_total{{class=\"{class}\"}}"
            )),
            "series {class} renders"
        );
    }

    trigger.fire();
    tokio::time::timeout(WAIT, server)
        .await
        .expect("serve returns after shutdown")
        .unwrap()
        .unwrap();
}
