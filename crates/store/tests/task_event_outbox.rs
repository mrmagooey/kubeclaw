//! The task-completion outbox (`kubeclaw_store::task_event_outbox`) and migration 0058
//! (docs/specs/2026-10-28-v2-task-complete-hook.md section 3).
use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use kubeclaw_store::task_event_outbox::{
    delete_undelivered_for_principal, enqueue_in_tx, hook_names, lease_due, mark_delivered, mark_gave_up,
    mark_retry, principal_erased, result_text_of, RESULT_MAX_CHARS,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = PrincipalId(insert_user(&pool, "alice", Some("alice@example.com"), "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    load_or_create_conversation(&pool, "chan-1", "c1").await.unwrap();
    World { pool, _g: g, principal }
}

/// A capability row declaring `hooks`, with an optional raw `hook_config` JSON (seeded rows skip validation).
async fn cap(pool: &PgPool, name: &str, hooks: &[&str], hook_config: serde_json::Value) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config) \
         VALUES ($1, $2, $3, '{}'::text[], $4, $5)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("http://{name}:8080/mcp"))
    .bind(&hooks)
    .bind(hook_config)
    .execute(pool)
    .await
    .unwrap();
}

/// A RUNNING task row for `principal`.
async fn new_task(w: &World, principal: PrincipalId, ext: &str) -> Uuid {
    let conv = load_or_create_conversation(&w.pool, "chan-1", "c1").await.unwrap();
    match task::create_task(&w.pool, &NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability", id: None, global_cap: None, capability: "echo", external_id: ext,
        principal, channel_instance: "chan-1", conversation_ref: "c1", conversation_id: conv.0,
        origin_turn_id: "t1", description: "scan example.org", deadline_seconds: 3600, refuse: None, origin_tool: None,
        parent: None,
    }).await.unwrap() {
        CreateOutcome::Created(r) => r.id.0,
        other => panic!("{other:?}"),
    }
}

/// Forces `id` into a terminal `status` without going through `complete_task`, so these tests exercise the module alone. Satisfies
/// the `task_result_shape` / `task_delivery_shape` / `task_cancel_shape` CHECKs of migration 0029 (a completed or failed task has a
/// preview and `result_is_error`; a timed-out one has neither; a cancelled one has `cancelled_by` and delivery `none`).
async fn end_task(pool: &PgPool, id: Uuid, status: &str) {
    let (is_error, preview): (Option<bool>, Option<&str>) = match status {
        "completed" => (Some(false), Some("ok")),
        "failed" => (Some(true), Some("boom")),
        _ => (None, None),
    };
    sqlx::query(
        "UPDATE task SET status = $2::text, ended_at = now(), \
                delivery_status = CASE WHEN $2::text = 'cancelled' THEN 'none' ELSE 'pending' END, \
                next_attempt_at = CASE WHEN $2::text = 'cancelled' THEN NULL ELSE now() END, \
                result_is_error = $3, result_preview = $4, \
                cancelled_by = CASE WHEN $2::text = 'cancelled' THEN 'system:test' END, \
                cancel_reason = CASE WHEN $2::text = 'cancelled' THEN 'cancelled' END \
         WHERE id = $1",
    )
    .bind(id).bind(status).bind(is_error).bind(preview)
    .execute(pool).await.unwrap();
}

async fn ended_task(w: &World, ext: &str, status: &str) -> Uuid {
    let id = new_task(w, w.principal, ext).await;
    end_task(&w.pool, id, status).await;
    id
}

async fn enqueue(pool: &PgPool, id: Uuid, result: Option<(&str, bool)>) -> u64 {
    let mut tx = pool.begin().await.unwrap();
    let n = enqueue_in_tx(&mut tx, id, result).await.unwrap();
    tx.commit().await.unwrap();
    n
}

async fn one<T>(pool: &PgPool, sql: &str) -> T
where
    T: Send + Unpin + for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn hook_names_are_both_spellings_dotted_first() {
    assert_eq!(hook_names(), ["kubeclaw.on_task_complete", "kubeclaw/on_task_complete"]);
    assert_eq!(RESULT_MAX_CHARS, 16_000);
}

#[tokio::test]
async fn migration_0058_creates_the_table_with_its_constraints_and_indexes() {
    let w = world().await;
    let cols: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
         WHERE table_name = 'task_event_outbox' ORDER BY ordinal_position",
    ).fetch_all(&w.pool).await.unwrap();
    let names: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(names, ["id", "event_id", "task_id", "principal", "capability", "status", "occurred_at", "result_text",
        "result_truncated", "attempts", "next_attempt_at", "leased_until", "delivered_at", "gave_up_at", "last_error"]);
    let nullable = |n: &str| cols.iter().find(|c| c.0 == n).unwrap().2 == "YES";
    for n in ["event_id", "task_id", "principal", "capability", "status", "occurred_at", "attempts", "next_attempt_at"] {
        assert!(!nullable(n), "{n} is NOT NULL");
    }
    for n in ["result_text", "result_truncated", "leased_until", "delivered_at", "gave_up_at", "last_error"] {
        assert!(nullable(n), "{n} is nullable");
    }
    let idx: Vec<String> = sqlx::query_scalar("SELECT indexname FROM pg_indexes WHERE tablename = 'task_event_outbox' ORDER BY indexname")
        .fetch_all(&w.pool).await.unwrap();
    assert!(idx.contains(&"task_event_outbox_pending".to_string()) && idx.contains(&"task_event_outbox_principal".to_string()), "{idx:?}");
    // the status CHECK refuses 'running' and an unknown value (migration 0132 added 'cancelled' to the accepted ones)
    let t = ended_task(&w, "e1", "completed").await;
    for bad in ["running", "bogus"] {
        let r = sqlx::query("INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) VALUES (gen_random_uuid(), $1, $2, 'x', $3, now())")
            .bind(t).bind(w.principal.0).bind(bad).execute(&w.pool).await;
        assert!(r.is_err(), "{bad}");
    }
    // ON DELETE CASCADE from task
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    assert_eq!(enqueue(&w.pool, t, None).await, 1);
    sqlx::query("DELETE FROM task WHERE id = $1").bind(t).execute(&w.pool).await.unwrap();
    assert_eq!(one::<i64>(&w.pool, "SELECT count(*) FROM task_event_outbox").await, 0);
}

#[test]
fn result_text_of_joins_text_blocks_and_counts_characters() {
    // joined with \n, images and unknown blocks skipped, empty text blocks skipped
    let c = json!([{"type":"text","text":"a"},{"type":"image","data":"x"},{"type":"text","text":""},{"type":"text","text":"b"}]);
    assert_eq!(result_text_of(&c, 16_000), ("a\nb".to_string(), false));
    assert_eq!(result_text_of(&json!("not an array"), 10), (String::new(), false));
    assert_eq!(result_text_of(&json!([]), 10), (String::new(), false));
    assert_eq!(result_text_of(&json!([{"type":"text"}]), 10), (String::new(), false), "a text block without text");
    // exactly the limit is not truncated; one more is
    let exact = "x".repeat(16_000);
    assert_eq!(result_text_of(&json!([{"type":"text","text":exact}]), 16_000), (exact.clone(), false));
    let over = "x".repeat(16_001);
    let (t, tr) = result_text_of(&json!([{"type":"text","text":over}]), 16_000);
    assert_eq!((t.chars().count(), tr), (16_000, true));
    // characters, not bytes: 16,000 three-byte characters are kept whole, the 16,001st is cut
    let wide = "\u{20ac}".repeat(16_001);
    let (t, tr) = result_text_of(&json!([{"type":"text","text":wide}]), 16_000);
    assert_eq!((t.chars().count(), t.len(), tr), (16_000, 48_000, true));
    // the separator counts as a character: "ab" + "\n" + "c" with limit 2 keeps "ab" and reports the cut
    let (t, tr) = result_text_of(&json!([{"type":"text","text":"ab"},{"type":"text","text":"c"}]), 2);
    assert_eq!((t.as_str(), tr), ("ab", true));
    // a 16 MiB block yields exactly 16,000 characters (correctness only; early stop is not asserted)
    let huge = "y".repeat(16 * 1024 * 1024);
    let (t, tr) = result_text_of(&json!([{"type":"text","text":huge}, {"type":"text","text":"never reached"}]), 16_000);
    assert_eq!((t.len(), tr), (16_000, true));
}

#[tokio::test]
async fn enqueue_fans_out_one_row_per_declaring_capability_sharing_one_event_id() {
    let w = world().await;
    cap(&w.pool, "dotted", &["kubeclaw.on_task_complete"], json!({})).await;
    cap(&w.pool, "slash", &["kubeclaw/on_task_complete", "kubeclaw/on_turn_post"], json!({})).await;
    cap(&w.pool, "other", &["kubeclaw/on_turn_post", "kubeclaw.on_principal_erased"], json!({})).await;
    cap(&w.pool, "plain", &[], json!({})).await;
    let t = ended_task(&w, "e1", "failed").await;
    assert_eq!(enqueue(&w.pool, t, None).await, 2);
    let rows: Vec<(String, Uuid, String, Uuid, i32)> = sqlx::query_as(
        "SELECT capability, event_id, status, principal, attempts FROM task_event_outbox ORDER BY capability")
        .fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["dotted", "slash"]);
    assert_eq!(rows[0].1, rows[1].1, "one event_id for the whole event");
    assert!(rows.iter().all(|r| r.2 == "failed" && r.3 == w.principal.0 && r.4 == 0));
    // occurred_at is the task's ended_at
    let same: bool = one(&w.pool, "SELECT bool_and(o.occurred_at = t.ended_at) FROM task_event_outbox o JOIN task t ON t.id = o.task_id").await;
    assert!(same);
    // UNIQUE (event_id, capability)
    let dup = sqlx::query("INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) SELECT event_id, task_id, principal, capability, status, occurred_at FROM task_event_outbox LIMIT 1")
        .execute(&w.pool).await;
    assert!(dup.is_err());
    // a second event for the same task (a different call) gets a different event_id; a capability registered AFTER gets nothing for past events
    cap(&w.pool, "late", &["kubeclaw.on_task_complete"], json!({})).await;
    assert_eq!(one::<i64>(&w.pool, "SELECT count(*) FROM task_event_outbox WHERE capability = 'late'").await, 0);
}

#[tokio::test]
async fn enqueue_refuses_a_task_that_is_not_terminal() {
    let w = world().await;
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    let running = new_task(&w, w.principal, "e-running").await;
    let mut tx = w.pool.begin().await.unwrap();
    assert!(enqueue_in_tx(&mut tx, running, None).await.is_err(), "running: the status CHECK is the net");
    drop(tx);
    assert_eq!(one::<i64>(&w.pool, "SELECT count(*) FROM task_event_outbox").await, 0);
    // positive controls: the same call on a completed and on a cancelled task writes
    let done = ended_task(&w, "e-done", "completed").await;
    assert_eq!(enqueue(&w.pool, done, None).await, 1);
    let cancelled = ended_task(&w, "e-cancelled", "cancelled").await;
    assert_eq!(enqueue(&w.pool, cancelled, None).await, 1);
    let status: String = one(&w.pool, "SELECT status FROM task_event_outbox WHERE task_id = (SELECT id FROM task WHERE external_id = 'e-cancelled')").await;
    assert_eq!(status, "cancelled");
}

#[tokio::test]
async fn include_result_snapshots_only_for_an_exact_json_true_and_never_aborts_on_garbage() {
    let w = world().await;
    cap(&w.pool, "on_dotted", &["kubeclaw.on_task_complete"], json!({"kubeclaw.on_task_complete": {"include_result": true}})).await;
    cap(&w.pool, "on_slash", &["kubeclaw/on_task_complete"], json!({"kubeclaw/on_task_complete": {"include_result": true}})).await;
    cap(&w.pool, "off", &["kubeclaw.on_task_complete"], json!({"kubeclaw.on_task_complete": {"include_result": false}})).await;
    cap(&w.pool, "absent", &["kubeclaw.on_task_complete"], json!({})).await;
    // seeded garbage: a ::boolean cast would read "yes" as true and abort on "soon"
    for (name, bad) in [("g_yes", json!("yes")), ("g_soon", json!("soon")), ("g_one", json!(1)), ("g_null", json!(null)),
                        ("g_arr", json!([true])), ("g_str_true", json!("true"))] {
        cap(&w.pool, name, &["kubeclaw.on_task_complete"], json!({"kubeclaw.on_task_complete": {"include_result": bad}})).await;
    }
    // a non-object hook_config entry and a wrong-hook entry must not abort either
    cap(&w.pool, "g_entry_not_object", &["kubeclaw.on_task_complete"], json!({"kubeclaw.on_task_complete": 5})).await;
    cap(&w.pool, "g_other_hook", &["kubeclaw.on_task_complete"], json!({"kubeclaw.on_turn_post": {"include_result": true}})).await;
    let t = ended_task(&w, "e1", "completed").await;
    assert_eq!(enqueue(&w.pool, t, Some(("found 3 issues", false))).await, 12);
    let got: Vec<(String, Option<String>, Option<bool>)> = sqlx::query_as(
        "SELECT capability, result_text, result_truncated FROM task_event_outbox WHERE result_text IS NOT NULL ORDER BY capability")
        .fetch_all(&w.pool).await.unwrap();
    assert_eq!(got, vec![
        ("on_dotted".to_string(), Some("found 3 issues".to_string()), Some(false)),
        ("on_slash".to_string(), Some("found 3 issues".to_string()), Some(false)),
    ], "positive control: the two exact-true rows have it; every other row (incl. garbage) has none");
    // truncation flag carried through
    let t2 = ended_task(&w, "e2", "completed").await;
    enqueue(&w.pool, t2, Some(("cut", true))).await;
    let tr: Option<bool> = sqlx::query_scalar("SELECT result_truncated FROM task_event_outbox WHERE task_id = $1 AND capability = 'on_dotted'")
        .bind(t2).fetch_one(&w.pool).await.unwrap();
    assert_eq!(tr, Some(true));
    // a timeout passes None: no row has a result
    let t3 = ended_task(&w, "e3", "timed_out").await;
    enqueue(&w.pool, t3, None).await;
    assert_eq!(one::<i64>(&w.pool, &format!("SELECT count(*) FROM task_event_outbox WHERE task_id = '{t3}' AND result_text IS NOT NULL")).await, 0);
}

async fn row_ids(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT id FROM task_event_outbox ORDER BY id").fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn lease_due_leases_without_an_ordering_guard_and_skips_leased_future_and_finished_rows() {
    let w = world().await;
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    // three tasks of the SAME principal for the SAME capability: all three are leaseable at once (no (principal, capability) ordering guard, T12)
    for i in 0..3 {
        let t = ended_task(&w, &format!("e{i}"), "completed").await;
        enqueue(&w.pool, t, None).await;
    }
    let leased = lease_due(&w.pool, 8, 150).await.unwrap();
    assert_eq!(leased.len(), 3, "a stuck earlier row must not hold later rows of the same principal and capability");
    assert!(leased.windows(2).all(|p| p[0].id < p[1].id), "id order");
    assert!(leased.iter().all(|r| r.leased_until > Utc::now() && r.attempts == 0 && r.status == "completed"));
    assert!(lease_due(&w.pool, 8, 150).await.unwrap().is_empty(), "leased rows are skipped until the lease expires");
    // lease expiry
    sqlx::query("UPDATE task_event_outbox SET leased_until = now() - interval '1 second'").execute(&w.pool).await.unwrap();
    assert_eq!(lease_due(&w.pool, 2, 150).await.unwrap().len(), 2, "batch limit");
    // not yet due / delivered / given up are skipped
    let ids = row_ids(&w.pool).await;
    sqlx::query("UPDATE task_event_outbox SET leased_until = NULL, next_attempt_at = now() + interval '1 hour' WHERE id = $1").bind(ids[0]).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE task_event_outbox SET leased_until = NULL, delivered_at = now() WHERE id = $1").bind(ids[1]).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE task_event_outbox SET leased_until = NULL, gave_up_at = now() WHERE id = $1").bind(ids[2]).execute(&w.pool).await.unwrap();
    assert!(lease_due(&w.pool, 8, 150).await.unwrap().is_empty());
}

#[tokio::test]
async fn two_concurrent_leasers_never_get_the_same_row() {
    let w = world().await;
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    for i in 0..6 {
        let t = ended_task(&w, &format!("e{i}"), "completed").await;
        enqueue(&w.pool, t, None).await;
    }
    let (a, b) = tokio::join!(lease_due(&w.pool, 4, 150), lease_due(&w.pool, 4, 150));
    let (a, b) = (a.unwrap(), b.unwrap());
    let mut all: Vec<i64> = a.iter().chain(b.iter()).map(|r| r.id).collect();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), a.len() + b.len(), "SKIP LOCKED: no row leased twice");
    assert_eq!(a.len() + b.len(), 6);
}

#[tokio::test]
async fn mark_functions_are_lease_conditional_and_null_the_result_text_on_a_terminal_mark() {
    let w = world().await;
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({"kubeclaw.on_task_complete": {"include_result": true}})).await;
    let t = ended_task(&w, "e1", "completed").await;
    enqueue(&w.pool, t, Some(("secret result", false))).await;
    let r = lease_due(&w.pool, 8, 150).await.unwrap().pop().unwrap();
    assert_eq!(r.result_text.as_deref(), Some("secret result"));
    let stale = r.leased_until - Duration::seconds(5);
    assert!(!mark_retry(&w.pool, r.id, stale, 1, Utc::now(), "timeout").await.unwrap(), "a stale lease changes nothing");
    assert!(!mark_delivered(&w.pool, r.id, stale).await.unwrap());
    assert!(!mark_gave_up(&w.pool, r.id, stale, "max_age").await.unwrap());
    let text = || one::<Option<String>>(&w.pool, "SELECT result_text FROM task_event_outbox");
    assert_eq!(text().await.as_deref(), Some("secret result"), "a retry keeps the snapshot for the next attempt");
    let next = Utc::now() + Duration::seconds(5);
    assert!(mark_retry(&w.pool, r.id, r.leased_until, 1, next, "http_500").await.unwrap());
    let (attempts, err, lease): (i32, Option<String>, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT attempts, last_error, leased_until FROM task_event_outbox").fetch_one(&w.pool).await.unwrap();
    assert_eq!((attempts, err.as_deref(), lease), (1, Some("http_500"), None));
    assert_eq!(text().await.as_deref(), Some("secret result"));
    // delivered nulls the text and the flag
    sqlx::query("UPDATE task_event_outbox SET next_attempt_at = now()").execute(&w.pool).await.unwrap();
    let r = lease_due(&w.pool, 8, 150).await.unwrap().pop().unwrap();
    assert!(mark_delivered(&w.pool, r.id, r.leased_until).await.unwrap());
    let (txt, tr, d, e): (Option<String>, Option<bool>, Option<DateTime<Utc>>, Option<String>) =
        sqlx::query_as("SELECT result_text, result_truncated, delivered_at, last_error FROM task_event_outbox").fetch_one(&w.pool).await.unwrap();
    assert_eq!((txt, tr, e), (None, None, None));
    assert!(d.is_some());
    assert!(!mark_gave_up(&w.pool, r.id, r.leased_until, "max_age").await.unwrap(), "terminal rows are final");
    // gave_up nulls the text too
    let t2 = ended_task(&w, "e2", "completed").await;
    enqueue(&w.pool, t2, Some(("another", true))).await;
    let r2 = lease_due(&w.pool, 8, 150).await.unwrap().pop().unwrap();
    assert!(mark_gave_up(&w.pool, r2.id, r2.leased_until, "not_authorized").await.unwrap());
    let (txt, tr, g, e): (Option<String>, Option<bool>, Option<DateTime<Utc>>, Option<String>) =
        sqlx::query_as(&format!("SELECT result_text, result_truncated, gave_up_at, last_error FROM task_event_outbox WHERE id = {}", r2.id)).fetch_one(&w.pool).await.unwrap();
    assert_eq!((txt, tr, e.as_deref()), (None, None, Some("not_authorized")));
    assert!(g.is_some());
}

#[tokio::test]
async fn delete_undelivered_for_principal_keeps_delivered_rows_and_other_principals() {
    let w = world().await;
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    let t1 = ended_task(&w, "a1", "completed").await;
    let t2 = ended_task(&w, "a2", "completed").await;
    enqueue(&w.pool, t1, None).await;
    enqueue(&w.pool, t2, None).await;
    // bob's task
    let bob_task = new_task(&w, bob, "b1").await;
    end_task(&w.pool, bob_task, "completed").await;
    enqueue(&w.pool, bob_task, None).await;
    // alice's first row is delivered
    let first: i64 = one(&w.pool, &format!("SELECT id FROM task_event_outbox WHERE task_id = '{t1}'")).await;
    sqlx::query("UPDATE task_event_outbox SET delivered_at = now() WHERE id = $1").bind(first).execute(&w.pool).await.unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert_eq!(delete_undelivered_for_principal(&mut tx, w.principal.0).await.unwrap(), 1);
    tx.commit().await.unwrap();
    let left: Vec<(Uuid,)> = sqlx::query_as("SELECT task_id FROM task_event_outbox ORDER BY id").fetch_all(&w.pool).await.unwrap();
    assert_eq!(left.iter().map(|r| r.0).collect::<Vec<_>>(), vec![t1, bob_task], "alice's delivered row and bob's row survive");
}

#[tokio::test]
async fn principal_erased_reads_erased_at_and_treats_a_missing_user_as_erased() {
    let w = world().await;
    assert!(!principal_erased(&w.pool, w.principal.0).await.unwrap());
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#).bind(w.principal.0).execute(&w.pool).await.unwrap();
    assert!(principal_erased(&w.pool, w.principal.0).await.unwrap());
    assert!(principal_erased(&w.pool, Uuid::new_v4()).await.unwrap(), "no such user: nothing to notify about");
}

#[tokio::test]
async fn enqueue_with_no_subscriber_or_an_unknown_task_writes_nothing_and_succeeds() {
    let w = world().await;
    cap(&w.pool, "plain", &["kubeclaw/on_turn_post"], json!({})).await;
    let t = ended_task(&w, "e1", "completed").await;
    assert_eq!(enqueue(&w.pool, t, Some(("x", false))).await, 0, "terminal task, no subscribing capability");
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    assert_eq!(enqueue(&w.pool, Uuid::new_v4(), None).await, 0, "unknown task id: Ok(0)");
    assert_eq!(one::<i64>(&w.pool, "SELECT count(*) FROM task_event_outbox").await, 0);
    assert_eq!(enqueue(&w.pool, t, None).await, 1, "positive control: the subscriber now gets a row");
}

#[tokio::test]
async fn an_expired_lease_is_re_leased_and_the_first_workers_marks_are_refused() {
    let w = world().await;
    cap(&w.pool, "echo", &["kubeclaw.on_task_complete"], json!({})).await;
    let t = ended_task(&w, "e1", "completed").await;
    enqueue(&w.pool, t, None).await;
    let a = lease_due(&w.pool, 8, 1).await.unwrap().pop().unwrap();
    sqlx::query("UPDATE task_event_outbox SET leased_until = now() - interval '1 second'").execute(&w.pool).await.unwrap();
    let b = lease_due(&w.pool, 8, 150).await.unwrap().pop().unwrap();
    assert_eq!(a.id, b.id);
    assert_ne!(a.leased_until, b.leased_until);
    assert!(!mark_delivered(&w.pool, a.id, a.leased_until).await.unwrap());
    assert!(!mark_retry(&w.pool, a.id, a.leased_until, 1, Utc::now(), "timeout").await.unwrap());
    let (lease, attempts, delivered): (Option<DateTime<Utc>>, i32, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT leased_until, attempts, delivered_at FROM task_event_outbox").fetch_one(&w.pool).await.unwrap();
    assert_eq!((lease, attempts, delivered), (Some(b.leased_until), 0, None), "still leased to B, untouched");
    assert!(mark_delivered(&w.pool, b.id, b.leased_until).await.unwrap(), "B's mark succeeds");
}

#[tokio::test]
async fn backlog_counts_pending_leased_and_given_up_rows() {
    let w = world().await;
    let b = kubeclaw_store::task_event_outbox::backlog(&w.pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, Some(0)));
    cap(&w.pool, "one", &["kubeclaw.on_task_complete"], json!({})).await;
    cap(&w.pool, "two", &["kubeclaw.on_task_complete"], json!({})).await;
    let t = ended_task(&w, "e1", "completed").await;
    assert_eq!(enqueue(&w.pool, t, None).await, 2);
    let b = kubeclaw_store::task_event_outbox::backlog(&w.pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (2, Some(0)));
    assert!(b.oldest_age_secs.unwrap() >= 0.0);
    let rows = lease_due(&w.pool, 10, 60).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(kubeclaw_store::task_event_outbox::backlog(&w.pool).await.unwrap().pending, 2, "leased rows count");
    assert!(mark_delivered(&w.pool, rows[0].id, rows[0].leased_until).await.unwrap());
    assert_eq!(kubeclaw_store::task_event_outbox::backlog(&w.pool).await.unwrap().pending, 1);
    assert!(mark_gave_up(&w.pool, rows[1].id, rows[1].leased_until, "boom").await.unwrap());
    let b = kubeclaw_store::task_event_outbox::backlog(&w.pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, Some(1)));
}
