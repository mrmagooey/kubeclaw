//! The retention pass (docs/specs/2026-11-29-v2-retention.md T7, T12): `run_pass` over a real database. The counters are
//! process-global, so every test holds `LOCK` and asserts deltas.

use kubeclaw_coordinator::retention::{deleted_total, run_pass, run_pass_until, run_pass_with, PassOptions, RetentionSettings, CLASSES};
use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
use kubeclaw_store::attachment::insert_blob;
use kubeclaw_store::conversation::{append_user_message_with_attachments, load_or_create_conversation};
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ALL: RetentionSettings = RetentionSettings { audit_days: 30, outbox_days: 30, task_result_days: 30, agent_run_days: 30, turn_days: 30, usage_days: 30, usage_daily_days: 40, conversation_days: 0, egress_event_days: 30 };
const NONE: RetentionSettings = RetentionSettings { audit_days: 0, outbox_days: 0, task_result_days: 0, agent_run_days: 0, turn_days: 0, usage_days: 0, usage_daily_days: 0, conversation_days: 0, egress_event_days: 0 };
const SHA_OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_REF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHA_NEW: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = load_or_create_conversation(&pool, "c1", "room").await.unwrap().0;
    World { pool, _g: g, user, conv }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn audit(w: &World, n: usize, age_days: i32) {
    for _ in 0..n {
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) \
             VALUES ($1, 'invoke', 'tool:x', 'allow', 'r', now() - make_interval(days => $2))",
        )
        .bind(w.user)
        .bind(age_days)
        .execute(&w.pool)
        .await
        .unwrap();
    }
}

async fn lifecycle(w: &World, n: usize, age_days: i32) {
    for _ in 0..n {
        sqlx::query(
            "INSERT INTO principal_lifecycle_outbox (event_id, principal, event, capability, occurred_at, delivered_at) \
             VALUES (gen_random_uuid(), $1, 'disabled', $2, now(), now() - make_interval(days => $3))",
        )
        .bind(w.user)
        .bind(Uuid::new_v4().to_string())
        .bind(age_days)
        .execute(&w.pool)
        .await
        .unwrap();
    }
}

async fn task_row(w: &World, ext: &str) -> Uuid {
    let nt = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: ext,
        principal: PrincipalId(w.user),
        channel_instance: "c1",
        conversation_ref: "room",
        conversation_id: w.conv,
        origin_turn_id: "turn-1",
        description: "scan example.org",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    match task::create_task(&w.pool, &nt).await.unwrap() {
        CreateOutcome::Created(r) => r.id.0,
        _ => panic!("not created"),
    }
}

async fn events(w: &World, task: Uuid, n: usize, age_days: i32) {
    for _ in 0..n {
        sqlx::query(
            "INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at, gave_up_at) \
             VALUES (gen_random_uuid(), $1, $2, $3, 'failed', now(), now() - make_interval(days => $4))",
        )
        .bind(task)
        .bind(w.user)
        .bind(Uuid::new_v4().to_string())
        .bind(age_days)
        .execute(&w.pool)
        .await
        .unwrap();
    }
}

async fn undeliverable(w: &World, ext: &str, ended_days: i32) -> Uuid {
    let id = task_row(w, ext).await;
    task::complete_task(&w.pool, "capability", "echo", ext, &serde_json::json!([{"type": "text", "text": "big"}]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET delivery_status = 'undeliverable', ended_at = now() - make_interval(days => $2) WHERE id = $1")
        .bind(id)
        .bind(ended_days)
        .execute(&w.pool)
        .await
        .unwrap();
    id
}

async fn run(w: &World, status: &str, created_days: i32) -> Uuid {
    let r = NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: None,
        profile: "general".into(),
        mode: "foreground".into(),
        principal: w.user,
        conversation_id: w.conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: None,
        status: RunStatus::Running,
        profile_snapshot: serde_json::json!({"name": "general"}),
        effective_tools: serde_json::json!([]),
        model: None,
        task_text: "t".into(),
    };
    let id = agent_run::insert(&w.pool, &r, Uuid::new_v4(), Duration::from_secs(60), None).await.unwrap();
    sqlx::query(
        "UPDATE agent_run SET status = $2, created_at = now() - make_interval(days => $3), \
             ended_at = CASE WHEN $2 = 'running' THEN NULL ELSE now() - make_interval(days => $3) END WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(created_days)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn blobs(w: &World) {
    for (sha, bytes) in [(SHA_OLD, b"old"), (SHA_REF, b"ref"), (SHA_NEW, b"new")] {
        insert_blob(&w.pool, "c1", sha, "image/png", 3, bytes).await.unwrap();
    }
    let content = serde_json::json!([{"type": "kubeclaw_attachment", "sha256": SHA_REF, "mime": "image/png", "size": 3}]);
    append_user_message_with_attachments(&w.pool, kubeclaw_coordinator::ConversationId(w.conv), &content, "c1", &[SHA_REF.to_string()], None).await.unwrap();
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours' WHERE sha256 IN ($1, $2)")
        .bind(SHA_OLD)
        .bind(SHA_REF)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn snapshot() -> Vec<u64> {
    CLASSES.iter().map(|c| deleted_total(c)).collect()
}

#[tokio::test]
async fn a_pass_with_every_class_enabled_deletes_the_expected_rows_and_counts_them() {
    let _l = LOCK.lock().await;
    let w = world().await;
    audit(&w, 3, 60).await;
    audit(&w, 2, 1).await;
    lifecycle(&w, 4, 60).await;
    lifecycle(&w, 1, 1).await;
    let t = task_row(&w, "evt").await;
    events(&w, t, 2, 60).await;
    events(&w, t, 1, 1).await;
    let old_res = undeliverable(&w, "r-old", 60).await;
    undeliverable(&w, "r-new", 1).await;
    run(&w, "completed", 60).await;
    run(&w, "failed", 60).await;
    run(&w, "running", 60).await;
    run(&w, "completed", 1).await;
    blobs(&w).await;

    let before = snapshot();
    let report = run_pass(&w.pool, &ALL).await;
    assert!(!report.failed(), "{report:?}");
    let got: Vec<u64> = CLASSES.iter().map(|c| report.deleted(c)).collect();
    assert_eq!(got, vec![3, 4, 2, 1, 2, 0, 0, 0, 0, 0, 1], "audit, lifecycle, task_event, task_result, agent_run, turn, usage, usage_daily, egress_event, egress_workload, blob");
    let after = snapshot();
    let delta: Vec<u64> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
    assert_eq!(delta, got, "counters moved by the reported counts");

    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit WHERE created_at > now() - interval '2 days'").await, 2);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM principal_lifecycle_outbox").await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task_event_outbox WHERE gave_up_at > now() - interval '2 days'").await, 1);
    assert_eq!(count(&w.pool, &format!("SELECT count(*) FROM task WHERE id = '{old_res}' AND result_content IS NULL AND result_pruned_at IS NOT NULL")).await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM agent_run").await, 2);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM blob").await, 2);

    // A second pass finds nothing.
    let again = run_pass(&w.pool, &ALL).await;
    assert_eq!(again.total_deleted(), 0, "{again:?}");
}

#[tokio::test]
async fn with_every_day_setting_zero_only_the_blob_sweep_runs() {
    let _l = LOCK.lock().await;
    let w = world().await;
    audit(&w, 2, 400).await;
    lifecycle(&w, 2, 400).await;
    undeliverable(&w, "r-old", 400).await;
    run(&w, "completed", 400).await;
    blobs(&w).await;
    let report = run_pass(&w.pool, &NONE).await;
    assert!(!report.failed());
    let got: Vec<u64> = CLASSES.iter().map(|c| report.deleted(c)).collect();
    assert_eq!(got, vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit").await, 2);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM principal_lifecycle_outbox").await, 2);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task WHERE result_content IS NOT NULL").await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM agent_run").await, 1);
    // The orphan older than the hour went; the referenced and the recent blob stayed.
    let left: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM blob ORDER BY sha256").fetch_all(&w.pool).await.unwrap();
    assert_eq!(left, vec![SHA_REF.to_string(), SHA_NEW.to_string()]);
}

/// Failure is injected deterministically by renaming `task_event_outbox` inside this test's own database: that class's statement
/// fails with "relation does not exist" while every other class (other tables) is untouched. The table is renamed back afterwards.
#[tokio::test]
async fn a_failing_class_does_not_stop_the_others() {
    let _l = LOCK.lock().await;
    let w = world().await;
    audit(&w, 2, 60).await;
    lifecycle(&w, 2, 60).await;
    undeliverable(&w, "r-old", 60).await;
    run(&w, "completed", 60).await;
    sqlx::query("ALTER TABLE task_event_outbox RENAME TO task_event_outbox_away").execute(&w.pool).await.unwrap();

    let before = snapshot();
    let report = run_pass(&w.pool, &ALL).await;
    assert!(report.failed());
    let failing: Vec<&str> = report.classes.iter().filter(|c| c.error.is_some()).map(|c| c.class).collect();
    assert_eq!(failing, vec!["task_event_outbox"]);
    assert!(report.class("task_event_outbox").error.as_deref().unwrap().contains("task_event_outbox"));
    let got: Vec<u64> = CLASSES.iter().map(|c| report.deleted(c)).collect();
    assert_eq!(got, vec![2, 2, 0, 1, 1, 0, 0, 0, 0, 0, 0], "the classes after the failing one still ran");
    let delta: Vec<u64> = snapshot().iter().zip(&before).map(|(a, b)| a - b).collect();
    assert_eq!(delta, got);

    sqlx::query("ALTER TABLE task_event_outbox_away RENAME TO task_event_outbox").execute(&w.pool).await.unwrap();
    assert!(!run_pass(&w.pool, &ALL).await.failed());
}

#[tokio::test]
async fn the_batch_cap_limits_a_pass_and_the_next_pass_continues() {
    let _l = LOCK.lock().await;
    let w = world().await;
    lifecycle(&w, 7, 60).await;
    audit(&w, 7, 60).await;
    for _ in 0..7 {
        run(&w, "completed", 60).await;
    }
    // batch 2 x max 2 batches: 4 rows per class per pass.
    let r = run_pass_with(&w.pool, &ALL, 2, 2).await;
    assert_eq!((r.deleted("lifecycle_outbox"), r.deleted("audit"), r.deleted("agent_run")), (4, 4, 4));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM principal_lifecycle_outbox").await, 3);
    let r = run_pass_with(&w.pool, &ALL, 2, 2).await;
    assert_eq!((r.deleted("lifecycle_outbox"), r.deleted("audit"), r.deleted("agent_run")), (3, 3, 3));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM agent_run").await, 0);
}

/// Every class gets rows aged 10, 20, 40 and 60 days and its OWN setting, chosen so each keeps a different subset: a swapped or
/// misrouted setting changes a count. (Both outbox classes share `outbox_days`.)
#[tokio::test]
async fn each_class_uses_its_own_setting() {
    let _l = LOCK.lock().await;
    let w = world().await;
    let s = RetentionSettings { audit_days: 15, outbox_days: 30, task_result_days: 50, agent_run_days: 5, turn_days: 7, usage_days: 0, usage_daily_days: 0, conversation_days: 0, egress_event_days: 0 };
    let t = task_row(&w, "evt").await;
    for age in [10, 20, 40, 60] {
        audit(&w, 1, age).await;
        lifecycle(&w, 1, age).await;
        events(&w, t, 1, age).await;
        undeliverable(&w, &format!("r-{age}"), age).await;
        run(&w, "completed", age).await;
    }
    let report = run_pass(&w.pool, &s).await;
    assert!(!report.failed(), "{report:?}");
    let got: Vec<u64> = CLASSES.iter().map(|c| report.deleted(c)).collect();
    // audit >15d: 20,40,60 = 3; outboxes >30d: 40,60 = 2 each; task results >50d: 60 = 1; agent runs >5d: all 4; no orphan blobs.
    assert_eq!(got, vec![3, 2, 2, 1, 4, 0, 0, 0, 0, 0, 0]);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM principal_lifecycle_outbox").await, 2);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task_event_outbox").await, 2);
}

/// The `blob` class loops its batch like the others: 7 old orphans with batch 2 take four batches (the last one short), the cap
/// bounds a pass, and a recent and a referenced blob are never touched.
#[tokio::test]
async fn the_blob_class_loops_batches_and_respects_the_cap() {
    let _l = LOCK.lock().await;
    let w = world().await;
    blobs(&w).await;
    for n in 0..7 {
        let sha = format!("{:064x}", n + 1);
        insert_blob(&w.pool, "c1", &sha, "image/png", 3, b"orp").await.unwrap();
        sqlx::query("UPDATE blob SET created_at = now() - interval '3 hours' WHERE sha256 = $1").bind(&sha).execute(&w.pool).await.unwrap();
    }
    // blobs() leaves one old orphan too: 8 in all. batch 3 x max 2 batches = 6 per pass.
    let r = run_pass_with(&w.pool, &ALL, 3, 2).await;
    assert_eq!((r.deleted("blob"), r.batches("blob")), (6, 2), "{r:?}");
    assert_eq!(count(&w.pool, "SELECT count(*) FROM blob").await, 4);
    // the rest: a short batch (2 < 3) ends the class
    let r = run_pass_with(&w.pool, &ALL, 3, 20).await;
    assert_eq!((r.deleted("blob"), r.batches("blob")), (2, 1), "{r:?}");
    let left: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM blob ORDER BY sha256").fetch_all(&w.pool).await.unwrap();
    assert_eq!(left, vec![SHA_REF.to_string(), SHA_NEW.to_string()], "the referenced and the recent blob stayed");
}

#[tokio::test]
async fn an_empty_or_short_audit_table_is_one_batch_not_the_whole_cap() {
    let _l = LOCK.lock().await;
    let w = world().await;
    let r = run_pass_with(&w.pool, &ALL, 5, 20).await;
    assert_eq!(r.batches("audit"), 1, "empty table: {r:?}");
    assert_eq!(r.batches("lifecycle_outbox"), 1);
    assert_eq!(r.batches("agent_run"), 1);

    audit(&w, 3, 60).await;
    let r = run_pass_with(&w.pool, &ALL, 5, 20).await;
    assert_eq!((r.deleted("audit"), r.batches("audit")), (3, 1), "fewer than one batch of old rows");

    // Exactly one full batch of old rows: the second batch finds the table empty and ends it.
    audit(&w, 5, 60).await;
    let r = run_pass_with(&w.pool, &ALL, 5, 20).await;
    assert_eq!((r.deleted("audit"), r.batches("audit")), (5, 2));
}

#[tokio::test]
async fn a_pass_stops_early_when_asked_and_reports_it() {
    let _l = LOCK.lock().await;
    let w = world().await;
    audit(&w, 7, 60).await;
    lifecycle(&w, 3, 60).await;
    let opts = PassOptions { batch: 2, max_batches: 20, pause: Duration::ZERO };
    // The first ask (before the audit class) says go; every later ask says stop.
    let asked = std::sync::atomic::AtomicU32::new(0);
    let stop = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0;
    let r = run_pass_until(&w.pool, &ALL, opts, &stop).await;
    assert!(r.stopped);
    assert_eq!((r.deleted("audit"), r.batches("audit")), (2, 1), "one batch, then stopped before the next");
    assert_eq!(r.batches("lifecycle_outbox"), 0, "the later classes did not run");
    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit").await, 5);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM principal_lifecycle_outbox").await, 3);

    let r = run_pass_until(&w.pool, &ALL, opts, &|| false).await;
    assert!(!r.stopped);
    assert_eq!((r.deleted("audit"), r.deleted("lifecycle_outbox")), (5, 3));
}

/// Both egress tables are swept by the one window (`KUBECLAW_EGRESS_EVENT_RETENTION_DAYS`): events by `last_seen`, workload rows by
/// the end time plus the token lifetime (never while live); younger rows stay, the batch bound is honoured and a disabled class (0 days) deletes nothing.
#[tokio::test]
async fn rows_older_than_retention_are_swept_with_their_workload_rows() {
    let _l = LOCK.lock().await;
    let w = world().await;
    for i in 0..5 {
        sqlx::query(
            "INSERT INTO egress_event (source, scope, entry, dest, reason, count, first_seen, last_seen) \
             VALUES ('broker', 'unattributed', 'e', $1, 'deny_list', 1, now() - interval '60 days', now() - interval '40 days')",
        )
        .bind(format!("old{i}.example:443"))
        .execute(&w.pool)
        .await
        .unwrap();
    }
    // Old first_seen but seen yesterday: kept (the window is on last_seen).
    sqlx::query(
        "INSERT INTO egress_event (source, scope, entry, dest, reason, count, first_seen, last_seen) \
         VALUES ('broker', 'unattributed', 'e', 'live.example:443', 'deny_list', 9, now() - interval '60 days', now() - interval '1 day')",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    for (age, n) in [(40, 3), (2, 2)] {
        for _ in 0..n {
            sqlx::query("INSERT INTO egress_workload (job_id, principal, created_at, ended_at) VALUES ($1, $2, now() - make_interval(days => $3), now() - make_interval(days => $3))")
                .bind(Uuid::new_v4())
                .bind(w.user)
                .bind(age)
                .execute(&w.pool)
                .await
                .unwrap();
        }
    }
    let off = run_pass(&w.pool, &NONE).await;
    assert_eq!((off.deleted("egress_event"), off.deleted("egress_workload")), (0, 0), "0 days keeps everything");

    let (ev0, wl0) = (deleted_total("egress_event"), deleted_total("egress_workload"));
    // A batch of 2 and 2 batches per class: bounded, so 4 of the 5 old events go in this pass.
    let r = run_pass_with(&w.pool, &ALL, 2, 2).await;
    assert!(!r.failed(), "{r:?}");
    assert_eq!((r.deleted("egress_event"), r.batches("egress_event")), (4, 2));
    assert_eq!(r.deleted("egress_workload"), 3);
    let r = run_pass(&w.pool, &ALL).await;
    assert_eq!((r.deleted("egress_event"), r.deleted("egress_workload")), (1, 0));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM egress_event").await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM egress_event WHERE dest = 'live.example:443'").await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM egress_workload").await, 2);
    assert_eq!((deleted_total("egress_event") - ev0, deleted_total("egress_workload") - wl0), (5, 3));
}

/// V7: an `egress_workload` row is kept while an `egress_event` row still names it (by `job_id`, or by `workload` for an event stored
/// before the registration), even when the row itself is older than the window; it goes in the pass after its last event ages out.
#[tokio::test]
async fn a_workload_row_outlives_the_events_it_attributes() {
    let _l = LOCK.lock().await;
    let w = world().await;
    let (by_job, by_text, bare) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for job in [by_job, by_text, bare] {
        sqlx::query("INSERT INTO egress_workload (job_id, principal, created_at, ended_at) VALUES ($1, $2, now() - interval '40 days', now() - interval '40 days')")
            .bind(job)
            .bind(w.user)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    for (scope, job, workload, dest) in [
        (format!("job:{by_job}"), Some(by_job), None, "a.example:443"),
        (format!("workload:{by_text}"), None, Some(by_text.to_string()), "b.example:443"),
    ] {
        sqlx::query(
            "INSERT INTO egress_event (source, scope, entry, dest, reason, job_id, workload, count, first_seen, last_seen) \
             VALUES ('broker', $1, 'e', $2, 'deny_list', $3, $4, 1, now() - interval '40 days', now() - interval '1 day')",
        )
        .bind(scope)
        .bind(dest)
        .bind(job)
        .bind(workload)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    let r = run_pass(&w.pool, &ALL).await;
    assert!(!r.failed(), "{r:?}");
    assert_eq!((r.deleted("egress_event"), r.deleted("egress_workload")), (0, 1), "only the row no event names goes");
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT job_id FROM egress_workload ORDER BY job_id").fetch_all(&w.pool).await.unwrap();
    let mut want = vec![by_job, by_text];
    want.sort();
    assert_eq!(left, want);
    // The events age out; the same pass removes them and then their rows.
    sqlx::query("UPDATE egress_event SET last_seen = now() - interval '35 days'").execute(&w.pool).await.unwrap();
    let r = run_pass(&w.pool, &ALL).await;
    assert_eq!((r.deleted("egress_event"), r.deleted("egress_workload")), (2, 2));
}
