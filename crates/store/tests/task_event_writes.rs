//! Every terminal transition writes its `task_event_outbox` rows atomically
//! (docs/specs/2026-10-28-v2-task-complete-hook.md section 3.2 and 6.2; cancels: docs/specs/2026-12-29-v2-task-cancel-events.md).
use kubeclaw_store::conversation::{erase, load_or_create_conversation};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::task::{self, CancelTaskOutcome, CompleteOutcome, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    World { pool, _g: g, alice }
}

async fn cap(pool: &PgPool, name: &str, hooks: &[&str], hook_config: serde_json::Value, uses: serde_json::Value) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config, uses) \
         VALUES ($1, $2, $3, '{}'::text[], $4, $5, $6)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("http://{name}:8080/mcp"))
    .bind(&hooks)
    .bind(hook_config)
    .bind(uses)
    .execute(pool)
    .await
    .unwrap();
}

/// A running task of `source` ("capability" -> capability `cap_name`; "job" -> tool `cap_name`).
async fn mk(pool: &PgPool, principal: PrincipalId, source: &str, cap_name: &str, ext: &str, conv_ref: &str) -> TaskId {
    let conv = load_or_create_conversation(pool, "chan-1", conv_ref).await.unwrap();
    let id = Uuid::new_v4();
    let job_ext;
    let (external_id, fixed_id, global_cap) = if source == "job" {
        job_ext = task::job_external_id(id);
        (job_ext.as_str(), Some(id), Some(1000))
    } else {
        (ext, None, None)
    };
    match task::create_task(pool, &NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source, id: fixed_id, global_cap, capability: cap_name, external_id, principal, channel_instance: "chan-1",
        conversation_ref: conv_ref, conversation_id: conv.0, origin_turn_id: "t1", description: "scan example.org",
        deadline_seconds: 3600, refuse: None, origin_tool: Some("slow_task").filter(|_| source == "capability"),
        parent: None,
    }).await.unwrap() {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

async fn ext_of(pool: &PgPool, id: TaskId) -> String {
    sqlx::query_scalar("SELECT external_id FROM task WHERE id = $1").bind(id.0).fetch_one(pool).await.unwrap()
}

async fn outbox(pool: &PgPool) -> Vec<(Uuid, Uuid, String, String, Option<String>, Option<bool>)> {
    sqlx::query_as("SELECT event_id, task_id, capability, status, result_text, result_truncated FROM task_event_outbox ORDER BY id")
        .fetch_all(pool).await.unwrap()
}

fn text(t: &str) -> serde_json::Value {
    json!([{"type": "text", "text": t}])
}

const HOOK: [&str; 1] = ["kubeclaw.on_task_complete"];
const SLASH: [&str; 1] = ["kubeclaw/on_task_complete"];

#[tokio::test]
async fn complete_task_writes_one_row_per_declaring_capability_for_completed_and_failed() {
    let w = world().await;
    cap(&w.pool, "echo", &HOOK, json!({}), json!({"tasks": true})).await;
    cap(&w.pool, "second", &SLASH, json!({}), json!({})).await;
    cap(&w.pool, "silent", &[], json!({}), json!({})).await;
    for (ext, is_error, want) in [("ok-1", false, "completed"), ("bad-1", true, "failed")] {
        let id = mk(&w.pool, w.alice, "capability", "echo", ext, "c1").await;
        let out = task::complete_task(&w.pool, "capability", "echo", ext, &text("done"), is_error, task::ResultFiltered::None).await.unwrap();
        assert!(matches!(out, CompleteOutcome::Completed(_)));
        let mut rows: Vec<_> = outbox(&w.pool).await.into_iter().filter(|r| r.1 == id.0).collect();
        rows.sort_by(|a, b| a.2.cmp(&b.2)); // fan-out insertion order is the planner's, not ours
        assert_eq!(rows.iter().map(|r| (r.2.as_str(), r.3.as_str())).collect::<Vec<_>>(), [("echo", want), ("second", want)], "{ext}");
        assert_eq!(rows[0].0, rows[1].0, "one event_id");
        assert!(rows.iter().all(|r| r.4.is_none()), "no include_result flag: no snapshot");
    }
    // a second completion of the same task is AlreadyCompleted and writes nothing more (first result wins)
    let before = outbox(&w.pool).await.len();
    let again = task::complete_task(&w.pool, "capability", "echo", "ok-1", &text("again"), false, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(again, CompleteOutcome::AlreadyCompleted(_)));
    assert_eq!(outbox(&w.pool).await.len(), before);
}

#[tokio::test]
async fn the_past_deadline_branch_writes_a_timed_out_event_although_it_returns_not_running() {
    let w = world().await;
    cap(&w.pool, "echo", &HOOK, json!({}), json!({"tasks": true})).await;
    let id = mk(&w.pool, w.alice, "capability", "echo", "late-1", "c1").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(id.0).execute(&w.pool).await.unwrap();
    let out = task::complete_task(&w.pool, "capability", "echo", "late-1", &text("too late, with a result"), false, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::NotRunning));
    let rows = outbox(&w.pool).await;
    assert_eq!(rows.len(), 1, "the early-returning branch must enqueue BEFORE its commit");
    assert_eq!((rows[0].3.as_str(), rows[0].4.clone()), ("timed_out", None), "a timeout has no result, even when the late result was posted");
    // the same call again: the task is terminal (NotRunning at the top), nothing more is written
    let again = task::complete_task(&w.pool, "capability", "echo", "late-1", &text("x"), false, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(again, CompleteOutcome::NotRunning));
    assert_eq!(outbox(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn the_sweeper_writes_rows_with_one_event_id_per_task_and_no_result() {
    let w = world().await;
    cap(&w.pool, "echo", &HOOK, json!({}), json!({"tasks": true})).await;
    cap(&w.pool, "second", &SLASH, json!({"kubeclaw/on_task_complete": {"include_result": true}}), json!({})).await;
    let a = mk(&w.pool, w.alice, "capability", "echo", "s-1", "c1").await;
    let b = mk(&w.pool, w.alice, "capability", "echo", "s-2", "c1").await;
    let live = mk(&w.pool, w.alice, "capability", "echo", "s-live", "c1").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = ANY($1)").bind(vec![a.0, b.0]).execute(&w.pool).await.unwrap();
    let ids = task::timeout_overdue(&w.pool, 100).await.unwrap();
    assert_eq!(ids.len(), 2);
    let rows = outbox(&w.pool).await;
    assert_eq!(rows.len(), 4, "two tasks x two declaring capabilities");
    assert!(rows.iter().all(|r| r.3 == "timed_out" && r.4.is_none() && r.5.is_none()), "no result_text even for the include_result capability");
    assert!(rows.iter().all(|r| r.1 != live.0), "positive control: the task still within its deadline wrote nothing");
    for t in [a, b] {
        let mine: Vec<_> = rows.iter().filter(|r| r.1 == t.0).collect();
        assert_eq!(mine.len(), 2);
        assert_eq!(mine[0].0, mine[1].0, "one event_id per task");
    }
    let (ea, eb) = (rows.iter().find(|r| r.1 == a.0).unwrap().0, rows.iter().find(|r| r.1 == b.0).unwrap().0);
    assert_ne!(ea, eb, "distinct tasks, distinct events");
    let same: bool = sqlx::query_scalar("SELECT bool_and(o.occurred_at = t.ended_at AND o.principal = t.principal) FROM task_event_outbox o JOIN task t ON t.id = o.task_id")
        .fetch_one(&w.pool).await.unwrap();
    assert!(same);
    // a second sweep finds nothing and writes nothing
    assert!(task::timeout_overdue(&w.pool, 100).await.unwrap().is_empty());
    assert_eq!(outbox(&w.pool).await.len(), 4);
}

#[tokio::test]
async fn a_job_source_task_completed_through_complete_task_writes_with_the_tool_name() {
    let w = world().await;
    cap(&w.pool, "notifier", &HOOK, json!({}), json!({})).await;
    let id = mk(&w.pool, w.alice, "job", "slow", "ignored", "c1").await;
    let ext = ext_of(&w.pool, id).await;
    let out = task::complete_task(&w.pool, "job", "slow", &ext, &text("hello"), false, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::Completed(_)));
    let rows = outbox(&w.pool).await;
    assert_eq!((rows.len(), rows[0].1, rows[0].2.as_str(), rows[0].3.as_str()), (1, id.0, "notifier", "completed"));
}

#[tokio::test]
async fn include_result_is_snapshotted_at_completion_cut_at_16000_characters_and_only_for_the_flagged_capability() {
    let w = world().await;
    cap(&w.pool, "flagged", &HOOK, json!({"kubeclaw.on_task_complete": {"include_result": true}}), json!({})).await;
    cap(&w.pool, "plain", &HOOK, json!({}), json!({})).await;
    cap(&w.pool, "echo", &[], json!({}), json!({"tasks": true})).await;
    let long: String = "\u{20ac}".repeat(20_000);
    mk(&w.pool, w.alice, "capability", "echo", "r-1", "c1").await;
    task::complete_task(&w.pool, "capability", "echo", "r-1", &text(&long), false, task::ResultFiltered::None).await.unwrap();
    let rows = outbox(&w.pool).await;
    let flagged = rows.iter().find(|r| r.2 == "flagged").unwrap();
    assert_eq!(flagged.4.as_ref().unwrap().chars().count(), 16_000);
    assert_eq!(flagged.5, Some(true));
    let plain = rows.iter().find(|r| r.2 == "plain").unwrap();
    assert_eq!((plain.4.clone(), plain.5), (None, None));
    // a short result: not truncated
    mk(&w.pool, w.alice, "capability", "echo", "r-2", "c1").await;
    task::complete_task(&w.pool, "capability", "echo", "r-2", &text("short"), false, task::ResultFiltered::None).await.unwrap();
    let r2 = outbox(&w.pool).await.into_iter().find(|r| r.2 == "flagged" && r.4.as_deref() == Some("short")).unwrap();
    assert_eq!(r2.5, Some(false));
    // seeded garbage include_result never breaks a completion (Review Focus 1)
    cap(&w.pool, "garbage", &HOOK, json!({"kubeclaw.on_task_complete": {"include_result": "soon"}}), json!({})).await;
    mk(&w.pool, w.alice, "capability", "echo", "r-3", "c1").await;
    let out = task::complete_task(&w.pool, "capability", "echo", "r-3", &text("still completes"), false, task::ResultFiltered::None).await.unwrap();
    assert!(matches!(out, CompleteOutcome::Completed(_)));
    assert!(outbox(&w.pool).await.iter().any(|r| r.2 == "garbage" && r.4.is_none()));
}

#[tokio::test]
async fn an_outbox_write_failure_rolls_the_whole_transition_back() {
    let w = world().await;
    cap(&w.pool, "echo", &HOOK, json!({}), json!({"tasks": true})).await;
    let normal = mk(&w.pool, w.alice, "capability", "echo", "atom-1", "c1").await;
    let late = mk(&w.pool, w.alice, "capability", "echo", "atom-2", "c1").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(late.0).execute(&w.pool).await.unwrap();
    // Positive control FIRST: with the table healthy a completion works (so the failure below is the CHECK, not the fixture).
    let ok = mk(&w.pool, w.alice, "capability", "echo", "atom-ok", "c1").await;
    assert!(matches!(task::complete_task(&w.pool, "capability", "echo", "atom-ok", &text("x"), false, task::ResultFiltered::None).await.unwrap(), CompleteOutcome::Completed(_)));
    let _ = ok;
    sqlx::query("ALTER TABLE task_event_outbox ADD CONSTRAINT force_fail CHECK (false) NOT VALID").execute(&w.pool).await.unwrap();
    let r = task::complete_task(&w.pool, "capability", "echo", "atom-1", &text("x"), false, task::ResultFiltered::None).await;
    assert!(r.is_err(), "the normal branch propagates the write error");
    let r = task::complete_task(&w.pool, "capability", "echo", "atom-2", &text("x"), false, task::ResultFiltered::None).await;
    assert!(r.is_err(), "the past-deadline branch propagates it too");
    let status = |id: TaskId| sqlx::query_scalar::<_, String>("SELECT status || '/' || delivery_status FROM task WHERE id = $1").bind(id.0).fetch_one(&w.pool);
    assert_eq!(status(normal).await.unwrap(), "running/none", "rolled back: still running, no delivery pending");
    assert_eq!(status(late).await.unwrap(), "running/none", "rolled back: the timeout did not commit either");
    // the sweeper statement is one statement: it fails whole
    assert!(task::timeout_overdue(&w.pool, 10).await.is_err());
    assert_eq!(status(late).await.unwrap(), "running/none");
    // the audit INSERT of the rolled-back past-deadline branch did not leak out
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1").bind(format!("task:{}", late.0)).fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn every_cancel_path_that_is_not_an_erase_writes_an_event_and_a_completion_still_does() {
    let w = world().await;
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let carol = PrincipalId(insert_user(&w.pool, "carol", None, "active").await);
    let dave = PrincipalId(insert_user(&w.pool, "dave", None, "active").await);
    let admin = PrincipalId(insert_user(&w.pool, "root", None, "active").await);
    cap(&w.pool, "notifier", &HOOK, json!({}), json!({})).await;
    cap(&w.pool, "echo", &[], json!({}), json!({"tasks": true})).await;
    // 1 user cancel (cancel_owned_task)
    let t1 = mk(&w.pool, w.alice, "capability", "echo", "c-user", "c1").await;
    assert_eq!(task::cancel_owned_task(&w.pool, w.alice, "chan-1", "c1", t1).await.unwrap(), CancelTaskOutcome::Cancelled);
    // 2 operator cancel
    let t2 = mk(&w.pool, w.alice, "capability", "echo", "c-admin", "c1").await;
    assert_eq!(task::admin_cancel_task(&w.pool, t2, admin).await.unwrap(), CancelTaskOutcome::Cancelled);
    // 3 capability removed (no manifest row for "gone")
    let t3 = mk(&w.pool, w.alice, "capability", "gone", "c-gone", "c1").await;
    assert_eq!(task::cancel_removed_capabilities(&w.pool, 10).await.unwrap(), 1);
    // 4 tool removed (a job whose tool has no tool_manifest row)
    let t4 = mk(&w.pool, w.alice, "job", "ghost", "x", "c1").await;
    assert_eq!(task::cancel_removed_tools(&w.pool, 10).await.unwrap(), 1);
    // 5 principal disabled (a job of a disabled user)
    let t5 = mk(&w.pool, bob, "job", "ghost2", "x", "c1").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(bob.0).execute(&w.pool).await.unwrap();
    // (created AFTER the tool-removed sweep, which would otherwise have cancelled this job too)
    assert_eq!(task::cancel_disabled_principal_jobs(&w.pool, 10).await.unwrap(), 1);
    // 6 principal erase cancels running tasks
    let t6 = mk(&w.pool, carol, "capability", "echo", "c-erase", "c1").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(carol.0).execute(&w.pool).await.unwrap();
    let c = erase_principal_rows(&w.pool, carol.0, admin, "admin").await.unwrap();
    assert_eq!(c.tasks_cancelled, 1);
    // 7 conversation delete trigger / erase
    let t7 = mk(&w.pool, dave, "capability", "echo", "c-conv", "c2").await;
    assert!(erase(&w.pool, "chan-1", "c2").await.unwrap().is_some());
    let cancelled: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE status = 'cancelled'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(cancelled, 7, "every path really cancelled its task");
    // one event (one capability declares the hook) for every path but the principal erase, which writes none
    let mut evented: Vec<Uuid> = outbox(&w.pool).await.into_iter().filter(|r| r.3 == "cancelled").map(|r| r.1).collect();
    evented.sort();
    let mut want = vec![t1.0, t2.0, t3.0, t4.0, t5.0, t7.0];
    want.sort();
    assert_eq!(evented, want);
    assert!(!evented.contains(&t6.0), "the principal erase writes none");
    // positive control: a completion in the same database writes
    mk(&w.pool, w.alice, "capability", "echo", "c-done", "c1").await;
    task::complete_task(&w.pool, "capability", "echo", "c-done", &text("ok"), false, task::ResultFiltered::None).await.unwrap();
    assert_eq!(outbox(&w.pool).await.iter().filter(|r| r.3 == "completed").count(), 1);
}

#[tokio::test]
async fn principal_erase_deletes_the_undelivered_events_and_keeps_delivered_ones_and_other_principals() {
    let w = world().await;
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let admin = PrincipalId(insert_user(&w.pool, "root", None, "active").await);
    cap(&w.pool, "notifier", &HOOK, json!({"kubeclaw.on_task_complete": {"include_result": true}}), json!({})).await;
    cap(&w.pool, "echo", &[], json!({}), json!({"tasks": true})).await;
    let a1 = mk(&w.pool, w.alice, "capability", "echo", "a-1", "c1").await;
    let a2 = mk(&w.pool, w.alice, "capability", "echo", "a-2", "c1").await;
    let b1 = mk(&w.pool, bob, "capability", "echo", "b-1", "c1").await;
    for (ext, _) in [("a-1", a1), ("a-2", a2), ("b-1", b1)] {
        task::complete_task(&w.pool, "capability", "echo", ext, &text("secret result"), false, task::ResultFiltered::None).await.unwrap();
    }
    sqlx::query("UPDATE task_event_outbox SET delivered_at = now(), result_text = NULL WHERE task_id = $1").bind(a1.0).execute(&w.pool).await.unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.alice.0).execute(&w.pool).await.unwrap();
    let c = erase_principal_rows(&w.pool, w.alice.0, admin, "admin").await.unwrap();
    assert_eq!(c.task_events_removed, 1, "only alice's undelivered row");
    let left = outbox(&w.pool).await;
    let mut left_tasks: Vec<Uuid> = left.iter().map(|r| r.1).collect();
    left_tasks.sort();
    let mut want = vec![a1.0, b1.0];
    want.sort();
    assert_eq!(left_tasks, want, "alice's delivered row and bob's survive");
    // alice's erased principal: no leftover result text anywhere for her
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task_event_outbox WHERE principal = $1 AND result_text IS NOT NULL").bind(w.alice.0).fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
    // idempotent re-run
    let again = erase_principal_rows(&w.pool, w.alice.0, admin, "admin").await.unwrap();
    assert_eq!(again.task_events_removed, 0);
}

#[tokio::test]
async fn conversation_erase_nulls_the_snapshotted_result_text_but_keeps_the_event() {
    let w = world().await;
    cap(&w.pool, "notifier", &HOOK, json!({"kubeclaw.on_task_complete": {"include_result": true}}), json!({})).await;
    cap(&w.pool, "echo", &[], json!({}), json!({"tasks": true})).await;
    mk(&w.pool, w.alice, "capability", "echo", "k-1", "doomed").await;
    mk(&w.pool, w.alice, "capability", "echo", "k-2", "kept").await;
    for ext in ["k-1", "k-2"] {
        task::complete_task(&w.pool, "capability", "echo", ext, &text("private result"), false, task::ResultFiltered::None).await.unwrap();
    }
    assert!(erase(&w.pool, "chan-1", "doomed").await.unwrap().is_some());
    let rows: Vec<(String, Option<String>, Option<bool>)> = sqlx::query_as(
        "SELECT t.external_id, o.result_text, o.result_truncated FROM task_event_outbox o JOIN task t ON t.id = o.task_id ORDER BY t.external_id")
        .fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows, vec![
        ("k-1".to_string(), None, None),
        ("k-2".to_string(), Some("private result".to_string()), Some(false)),
    ], "the erased conversation's snapshot is gone, the other conversation's (positive control) is intact; the event rows remain");
}

#[tokio::test]
async fn completing_and_the_sweeper_racing_on_an_overdue_task_make_exactly_one_terminal_transition() {
    let w = world().await;
    cap(&w.pool, "echo", &HOOK, json!({}), json!({"tasks": true})).await;
    cap(&w.pool, "second", &SLASH, json!({}), json!({})).await;
    for i in 0..8 {
        let ext = format!("race-{i}");
        let id = mk(&w.pool, w.alice, "capability", "echo", &ext, &format!("race-conv-{i}")).await;
        sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
            .bind(id.0).execute(&w.pool).await.unwrap();
        // two separate pool connections, started together
        let late = text("late");
        let (completed, swept) = tokio::join!(
            task::complete_task(&w.pool, "capability", "echo", &ext, &late, false, task::ResultFiltered::None),
            task::timeout_overdue(&w.pool, 100),
        );
        // whether the sweeper or complete_task won is the race; the invariants below hold either way
        completed.unwrap();
        swept.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1").bind(id.0).fetch_one(&w.pool).await.unwrap();
        assert_eq!(status, "timed_out", "iteration {i}: the deadline had passed, so the only terminal state is timed_out");
        let rows: Vec<_> = outbox(&w.pool).await.into_iter().filter(|r| r.1 == id.0).collect();
        let mut caps: Vec<&str> = rows.iter().map(|r| r.2.as_str()).collect();
        caps.sort();
        assert_eq!(caps, ["echo", "second"], "iteration {i}: exactly one row per subscribing capability, not one per racer");
        assert!(rows.iter().all(|r| r.0 == rows[0].0 && r.3 == "timed_out"), "iteration {i}: one event_id, one status");
    }
}
