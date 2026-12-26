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
    // `tool_timeouts` is excluded from the changed set (docs/specs/2026-12-24-v2-long-running-tools.md LT25): a timeout change must not reset
    // the capability's health, so the put below is stored but is not `manifest_changed`.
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

    // A put without `tool_timeouts` clears them (changed to empty): the column is `{}` and the read is empty.
    let cleared = a_capability("slowcap", &[]);
    let out = put_capability(&pool, &cleared).await.unwrap();
    assert!(matches!(
        out,
        PutOutcome::Updated {
            manifest_changed: false,
            ..
        }
    ));
    assert!(get_capability(&pool, "slowcap")
        .await
        .unwrap()
        .unwrap()
        .tool_timeouts
        .is_empty());
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT tool_timeouts FROM capability_manifest WHERE name = 'slowcap'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, serde_json::json!({}));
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

#[derive(Clone, Default)]
struct CapturingWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// `tool_timeouts_from_db("c", v)` under a capturing subscriber: the result and the log it wrote.
fn decode(v: &serde_json::Value) -> (BTreeMap<String, u32>, String) {
    let buf = CapturingWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .finish();
    let out = tracing::subscriber::with_default(subscriber, || tool_timeouts_from_db("c", v));
    let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    (out, log)
}

fn names_the_capability(log: &str) -> bool {
    log.contains("capability=\"c\"") || log.contains("capability=c ")
}

#[test]
fn tool_timeouts_from_db_is_lenient_and_warns_naming_the_capability() {
    use serde_json::json;
    let long_key = "k".repeat(65);
    for not_object in [json!([]), json!("x"), json!(null), json!(5)] {
        let (out, log) = decode(&not_object);
        assert!(out.is_empty(), "{not_object}");
        assert!(
            log.contains("WARN") && log.contains("is not an object") && names_the_capability(&log),
            "{not_object}: {log}"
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
        let (out, log) = decode(&bad);
        assert!(out.is_empty(), "{bad}");
        assert!(
            log.contains("WARN") && log.contains("entry is invalid") && names_the_capability(&log),
            "{bad}: {log}"
        );
    }
    let (kept, log) = decode(&json!({"ok": 1, "also": 3600, "bad": 0}));
    assert_eq!(
        kept,
        BTreeMap::from([("ok".to_string(), 1), ("also".to_string(), 3600)])
    );
    assert!(
        log.contains("bad"),
        "only the invalid entry is named: {log}"
    );
    let (_, log) = decode(&json!({"ok": 1}));
    assert!(log.is_empty(), "a valid value logs nothing: {log}");
}

// ---- the run's own task note (docs/specs/2026-12-24-v2-long-running-tools.md LT18) ----

mod run_note {
    use kubeclaw_store::conversation::load_or_create_conversation;
    use kubeclaw_store::task::{self, CreateOutcome, NewTask, RunProgress, TaskId, TaskStatus};
    use kubeclaw_store::PrincipalId;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    use sqlx::PgPool;

    /// A running capability task that is not a run's own task.
    async fn plain_task(pool: &PgPool) -> TaskId {
        let principal = PrincipalId(insert_user(pool, "alice", None, "active").await);
        insert_channel(pool, "chan-1", "none").await;
        let conv = load_or_create_conversation(pool, "chan-1", "c1")
            .await
            .unwrap();
        let new = NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "echo",
            external_id: "run-1",
            principal,
            channel_instance: "chan-1",
            conversation_ref: "c1",
            conversation_id: conv.0,
            origin_turn_id: "turn-1",
            description: "a run",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        };
        match task::create_task(pool, &new).await.unwrap() {
            CreateOutcome::Created(row) => row.id,
            other => panic!("expected Created, got {other:?}"),
        }
    }

    /// A running task that some `agent_run` row names, as a background run's own task is.
    async fn running_task(pool: &PgPool) -> TaskId {
        let id = plain_task(pool).await;
        sqlx::query(
            "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
                                    parent_turn_id, parent_tool_use_id, task_id, profile_snapshot, task_text) \
             SELECT t.id, 'general', 'background', t.principal, t.conversation_id, 'chan-1', 'c1', 'turn-1', 'tu-1', t.id, '{}', 'scan' \
             FROM task t WHERE t.id = $1",
        )
        .bind(id.0)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn row(pool: &PgPool, id: TaskId) -> task::TaskRow {
        task::get_task(pool, id).await.unwrap().expect("row")
    }

    async fn age_note(pool: &PgPool, id: TaskId, secs: i64) {
        sqlx::query(
            "UPDATE task SET progress_at = now() - $2::bigint * interval '1 second' WHERE id = $1",
        )
        .bind(id.0)
        .bind(secs)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn set_run_progress_note_records_then_rate_limits() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let id = running_task(&pool).await;
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "scan: 1 of 3")
                .await
                .unwrap(),
            RunProgress::Recorded
        );
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "scan: 2 of 3")
                .await
                .unwrap(),
            RunProgress::RateLimited
        );
        let r = row(&pool, id).await;
        assert_eq!(r.progress_note.as_deref(), Some("scan: 1 of 3"));
        assert!(r.progress_at.is_some());
        // The boundary: a note 9 s old still limits, one 11 s old does not.
        age_note(&pool, id, 9).await;
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "scan: 2 of 3")
                .await
                .unwrap(),
            RunProgress::RateLimited
        );
        age_note(&pool, id, 11).await;
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "scan: 3 of 3")
                .await
                .unwrap(),
            RunProgress::Recorded
        );
        assert_eq!(
            row(&pool, id).await.progress_note.as_deref(),
            Some("scan: 3 of 3")
        );
    }

    #[tokio::test]
    async fn set_run_progress_note_not_running_cases() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let id = running_task(&pool).await;
        // Past its deadline, with a fresh note: never RateLimited.
        sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second', progress_at = now() WHERE id = $1")
            .bind(id.0)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "late")
                .await
                .unwrap(),
            RunProgress::NotRunning
        );
        // An ended task.
        sqlx::query("UPDATE task SET deadline_at = now() + interval '1 hour' WHERE id = $1")
            .bind(id.0)
            .execute(&pool)
            .await
            .unwrap();
        let owner = row(&pool, id).await.principal;
        task::cancel_task_as(&pool, id, owner, "test")
            .await
            .unwrap();
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "done")
                .await
                .unwrap(),
            RunProgress::NotRunning
        );
        // No row at all.
        assert_eq!(
            task::set_run_progress_note(&pool, uuid::Uuid::new_v4(), "none")
                .await
                .unwrap(),
            RunProgress::NotRunning
        );
        assert!(row(&pool, id).await.progress_note.is_none());
    }

    #[tokio::test]
    async fn set_run_progress_note_never_changes_status_or_deadline() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let id = running_task(&pool).await;
        let before = row(&pool, id).await;
        task::set_run_progress_note(&pool, id.0, "x: progress 1")
            .await
            .unwrap();
        let after = row(&pool, id).await;
        assert_eq!(after.status, TaskStatus::Running);
        assert_eq!(after.deadline_at, before.deadline_at);
        assert_eq!(after.progress_note.as_deref(), Some("x: progress 1"));
    }

    #[tokio::test]
    async fn a_task_no_run_names_is_not_written() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let id = plain_task(&pool).await;
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, "echo: progress 1")
                .await
                .unwrap(),
            RunProgress::NotRunning,
            "running and in time, but no run's task"
        );
        let r = row(&pool, id).await;
        assert!(r.progress_note.is_none() && r.progress_at.is_none());
    }

    #[tokio::test]
    async fn a_nul_becomes_a_replacement_character() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let id = running_task(&pool).await;
        task::set_run_progress_note(&pool, id.0, "echo: a\u{0}b")
            .await
            .unwrap();
        assert_eq!(
            row(&pool, id).await.progress_note.as_deref(),
            Some("echo: a\u{fffd}b")
        );
    }

    #[tokio::test]
    async fn a_note_the_table_refuses_is_an_error_and_writes_nothing() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let id = running_task(&pool).await;
        let too_long = "x".repeat(201);
        assert!(task::set_run_progress_note(&pool, id.0, &too_long)
            .await
            .is_err());
        assert!(task::set_run_progress_note(&pool, id.0, "a\nb")
            .await
            .is_err());
        let exact = "y".repeat(200);
        assert_eq!(
            task::set_run_progress_note(&pool, id.0, &exact)
                .await
                .unwrap(),
            RunProgress::Recorded,
            "200 characters is the limit"
        );
        assert_eq!(
            row(&pool, id).await.progress_note.as_deref(),
            Some(exact.as_str())
        );
    }
}
