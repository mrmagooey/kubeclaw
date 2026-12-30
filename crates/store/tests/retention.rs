//! Retention batches (docs/specs/2026-11-29-v2-retention.md T2-T8, T12) and migration 0090.

use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy, TERMINAL_STATUSES};
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::retention::*;
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const DAY: Duration = Duration::from_secs(86_400);
const OWNER: Uuid = Uuid::from_u128(0x6b63_6c65_6173_6500_0000_0000_0000_0002);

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
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    World { pool, _g: g, user, conv }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ---- audit ----

async fn audit_rows(w: &World, ages_days: &[i32]) {
    for age in ages_days {
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) \
             VALUES ($1, 'invoke', 'tool:x', 'allow', 'r', now() - make_interval(days => $2))",
        )
        .bind(w.user)
        .bind(*age)
        .execute(&w.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn audit_old_rows_deleted_recent_kept() {
    let w = world().await;
    audit_rows(&w, &[100, 90, 80, 1, 0]).await;
    let o = prune_audit_batch(&w.pool, 30 * DAY, 100).await.unwrap();
    assert_eq!(o, BatchOutcome { taken: 5, deleted: 3 });
    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit").await, 2);
    let o = prune_audit_batch(&w.pool, 30 * DAY, 100).await.unwrap();
    assert_eq!(o, BatchOutcome { taken: 2, deleted: 0 });
}

#[tokio::test]
async fn audit_a_too_new_row_among_the_oldest_ids_is_kept_and_ends_the_pass() {
    let w = world().await;
    audit_rows(&w, &[100, 1, 100, 100]).await;
    let o = prune_audit_batch(&w.pool, 30 * DAY, 3).await.unwrap();
    assert_eq!(o, BatchOutcome { taken: 3, deleted: 2 });
    assert!(o.deleted < o.taken);
    // The recent row survives; the old row behind it is merely left.
    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit WHERE created_at > now() - interval '2 days'").await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit").await, 2);
}

#[tokio::test]
async fn audit_an_empty_table_takes_nothing_and_a_short_window_takes_less_than_the_limit() {
    let w = world().await;
    let o = prune_audit_batch(&w.pool, 30 * DAY, 5).await.unwrap();
    assert_eq!(o, BatchOutcome { taken: 0, deleted: 0 });
    audit_rows(&w, &[100, 100]).await;
    let o = prune_audit_batch(&w.pool, 30 * DAY, 5).await.unwrap();
    assert_eq!(o, BatchOutcome { taken: 2, deleted: 2 }, "taken < limit tells the caller the table is drained");
}

#[tokio::test]
async fn audit_batches_by_limit() {
    let w = world().await;
    audit_rows(&w, &[100, 100, 100, 100, 100]).await;
    let o = prune_audit_batch(&w.pool, 30 * DAY, 2).await.unwrap();
    assert_eq!(o, BatchOutcome { taken: 2, deleted: 2 });
    assert_eq!(count(&w.pool, "SELECT count(*) FROM authz_audit").await, 3);
}

// ---- outboxes ----

async fn lifecycle_row(pool: &PgPool, cap: &str, state: &str, age_days: i32) {
    let (delivered, gave_up) = match state {
        "delivered" => ("now() - make_interval(days => $3)", "NULL"),
        "gave_up" => ("NULL", "now() - make_interval(days => $3)"),
        _ => ("NULL", "NULL"),
    };
    sqlx::query(&format!(
        "INSERT INTO principal_lifecycle_outbox (event_id, principal, event, capability, occurred_at, delivered_at, gave_up_at) \
         VALUES (gen_random_uuid(), $1, 'disabled', $2, now(), {delivered}, {gave_up})"
    ))
    .bind(Uuid::new_v4())
    .bind(cap)
    .bind(age_days)
    .execute(pool)
    .await
    .unwrap();
}

async fn event_row(pool: &PgPool, task_id: Uuid, user: Uuid, cap: &str, state: &str, age_days: i32) {
    let (delivered, gave_up) = match state {
        "delivered" => ("now() - make_interval(days => $4)", "NULL"),
        "gave_up" => ("NULL", "now() - make_interval(days => $4)"),
        _ => ("NULL", "NULL"),
    };
    sqlx::query(&format!(
        "INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at, delivered_at, gave_up_at) \
         VALUES (gen_random_uuid(), $1, $2, $3, 'completed', now(), {delivered}, {gave_up})"
    ))
    .bind(task_id)
    .bind(user)
    .bind(cap)
    .bind(age_days)
    .execute(pool)
    .await
    .unwrap();
}

async fn running_task(w: &World, ext: &str) -> Uuid {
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

/// Pending rows hold the lowest ids; finished rows (old delivered, old given up, recent delivered) follow.
async fn outbox_scenario(w: &World, table: &str) {
    let tid = running_task(w, "ob-1").await;
    for i in 0..3 {
        let cap = format!("p{i}");
        if table == "principal_lifecycle_outbox" {
            lifecycle_row(&w.pool, &cap, "pending", 0).await;
        } else {
            event_row(&w.pool, tid, w.user, &cap, "pending", 0).await;
        }
    }
    for i in 0..7 {
        let (state, age) = if i % 2 == 0 { ("delivered", 60) } else { ("gave_up", 45) };
        let cap = format!("old{i}");
        if table == "principal_lifecycle_outbox" {
            lifecycle_row(&w.pool, &cap, state, age).await;
        } else {
            event_row(&w.pool, tid, w.user, &cap, state, age).await;
        }
    }
    for i in 0..2 {
        let cap = format!("new{i}");
        if table == "principal_lifecycle_outbox" {
            lifecycle_row(&w.pool, &cap, "delivered", 1).await;
        } else {
            event_row(&w.pool, tid, w.user, &cap, "delivered", 1).await;
        }
    }
}

async fn check_outbox<F, Fut>(table: &str, prune: F)
where
    F: Fn(PgPool, Duration, i64) -> Fut,
    Fut: std::future::Future<Output = u64>,
{
    let w = world().await;
    outbox_scenario(&w, table).await;
    // 7 old finished rows behind 3 pending ones with a limit of 3: three batches (3, 3, 1).
    let mut sizes = vec![];
    loop {
        let n = prune(w.pool.clone(), 30 * DAY, 3).await;
        sizes.push(n);
        if n < 3 {
            break;
        }
    }
    assert_eq!(sizes, vec![3, 3, 1]);
    assert_eq!(count(&w.pool, &format!("SELECT count(*) FROM {table} WHERE delivered_at IS NULL AND gave_up_at IS NULL")).await, 3);
    assert_eq!(count(&w.pool, &format!("SELECT count(*) FROM {table}")).await, 5, "3 pending + 2 recent finished");
    assert_eq!(prune(w.pool.clone(), 30 * DAY, 3).await, 0);
}

#[tokio::test]
async fn lifecycle_outbox_prunes_finished_old_rows_only() {
    check_outbox("principal_lifecycle_outbox", |p, a, l| async move { prune_lifecycle_outbox_batch(&p, a, l).await.unwrap() }).await;
}

#[tokio::test]
async fn task_event_outbox_prunes_finished_old_rows_only() {
    check_outbox("task_event_outbox", |p, a, l| async move { prune_task_event_outbox_batch(&p, a, l).await.unwrap() }).await;
}

// ---- task results ----

async fn result_task(w: &World, ext: &str, delivery: &str, ended_days: i32) -> Uuid {
    let id = running_task(w, ext).await;
    task::complete_task(&w.pool, "capability", "echo", ext, &json!([{"type": "text", "text": "big result"}]), false, task::ResultFiltered::None)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET delivery_status = $2, ended_at = now() - make_interval(days => $3) WHERE id = $1")
        .bind(id)
        .bind(delivery)
        .bind(ended_days)
        .execute(&w.pool)
        .await
        .unwrap();
    id
}

async fn task_json(pool: &PgPool, id: Uuid) -> serde_json::Value {
    sqlx::query_scalar("SELECT to_jsonb(t) - 'result_content' - 'result_pruned_at' FROM task t WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pruned(pool: &PgPool, id: Uuid) -> (bool, bool) {
    sqlx::query_as("SELECT result_content IS NULL, result_pruned_at IS NOT NULL FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn task_results_are_cleared_for_old_undeliverable_and_refused_only() {
    let w = world().await;
    let undeliverable = result_task(&w, "t-und", "undeliverable", 40).await;
    let refused = result_task(&w, "t-ref", "refused", 40).await;
    let delivered = result_task(&w, "t-del", "delivered", 40).await;
    let pending = result_task(&w, "t-pen", "pending", 40).await;
    let recent = result_task(&w, "t-rec", "undeliverable", 1).await;
    let running = running_task(&w, "t-run").await;
    let all = [undeliverable, refused, delivered, pending, recent, running];
    let mut before = vec![];
    for id in all {
        before.push(task_json(&w.pool, id).await);
    }
    let rows = count(&w.pool, "SELECT count(*) FROM task").await;

    assert_eq!(prune_task_results_batch(&w.pool, 30 * DAY, 100).await.unwrap(), 2);
    assert_eq!(prune_task_results_batch(&w.pool, 30 * DAY, 100).await.unwrap(), 0);

    assert_eq!(pruned(&w.pool, undeliverable).await, (true, true));
    assert_eq!(pruned(&w.pool, refused).await, (true, true));
    for id in [delivered, pending, recent] {
        assert_eq!(pruned(&w.pool, id).await, (false, false), "{id} untouched");
    }
    assert_eq!(pruned(&w.pool, running).await, (true, false));
    // Every other column, result_preview included, is unchanged; no row was added or removed.
    for (id, b) in all.iter().zip(&before) {
        assert_eq!(&task_json(&w.pool, *id).await, b);
    }
    let preview: Option<String> = sqlx::query_scalar("SELECT result_preview FROM task WHERE id = $1").bind(undeliverable).fetch_one(&w.pool).await.unwrap();
    assert!(preview.is_some());
    assert_eq!(count(&w.pool, "SELECT count(*) FROM task").await, rows);
}

#[tokio::test]
async fn task_result_batches_respect_the_limit() {
    let w = world().await;
    for i in 0..5 {
        result_task(&w, &format!("t{i}"), "undeliverable", 40).await;
    }
    assert_eq!(prune_task_results_batch(&w.pool, 30 * DAY, 2).await.unwrap(), 2);
    assert_eq!(prune_task_results_batch(&w.pool, 30 * DAY, 2).await.unwrap(), 2);
    assert_eq!(prune_task_results_batch(&w.pool, 30 * DAY, 2).await.unwrap(), 1);
}

#[tokio::test]
async fn erase_paths_do_not_set_result_pruned_at() {
    let w = world().await;
    let a = result_task(&w, "t-a", "undeliverable", 40).await;
    kubeclaw_store::conversation::erase(&w.pool, "c1", "room").await.unwrap().expect("conversation");
    assert_eq!(count(&w.pool, &format!("SELECT count(*) FROM task WHERE id = '{a}' AND result_content IS NULL")).await, 1);
    assert_eq!(pruned(&w.pool, a).await, (true, false), "conversation erase nulls the result without result_pruned_at");

    let w = world().await;
    let a = result_task(&w, "t-b", "refused", 40).await;
    let admin = insert_user(&w.pool, "admin", None, "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.user).execute(&w.pool).await.unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&w.pool, w.user, PrincipalId(admin), "admin").await.unwrap();
    assert_eq!(pruned(&w.pool, a).await, (true, false), "principal erase nulls the result without result_pruned_at");
}

// ---- agent runs ----

fn new_run(w: &World, parent: Option<Uuid>) -> NewRun {
    NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: parent,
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
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

/// A run with the given status; `created_days` / `ended_days` backdate it (`ended_at` only when terminal).
async fn run(w: &World, status: &str, created_days: i32, ended_days: i32, parent: Option<Uuid>) -> Uuid {
    let id = agent_run::insert(&w.pool, &new_run(w, parent), OWNER, Duration::from_secs(60), None).await.unwrap();
    let terminal = TERMINAL_STATUSES.contains(&status);
    sqlx::query(
        "UPDATE agent_run SET status = $2, created_at = now() - make_interval(days => $3), \
             ended_at = CASE WHEN $5 THEN now() - make_interval(days => $4) END WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(created_days)
    .bind(ended_days)
    .bind(terminal)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn exists(pool: &PgPool, id: Uuid) -> bool {
    count(pool, &format!("SELECT count(*) FROM agent_run WHERE id = '{id}'")).await == 1
}

#[tokio::test]
async fn agent_runs_every_terminal_status_is_deleted_when_old() {
    let w = world().await;
    let mut ids = vec![];
    for (i, s) in TERMINAL_STATUSES.iter().enumerate() {
        ids.push(run(&w, s, 100 - i as i32, 90, None).await);
    }
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 100, None).await.unwrap();
    assert_eq!((r.deleted, r.next), (6, None));
    for id in ids {
        assert!(!exists(&w.pool, id).await);
    }
}

/// S6-3: pruning an API-started run also removes its orphaned `run:<id>` conversation; a model-started run's conversation, and one a
/// live run still uses, stay.
#[tokio::test]
async fn agent_run_retention_deletes_the_orphaned_conversation_of_an_api_started_run_only() {
    let w = world().await;
    let conv_of = |name: &'static str| {
        let pool = w.pool.clone();
        async move { kubeclaw_store::conversation::load_or_create_conversation(&pool, "c1", name).await.unwrap().0 }
    };
    let api_conv = conv_of("run:api-old").await;
    let shared_conv = conv_of("run:api-shared").await;
    let api_old = run(&w, "completed", 100, 90, None).await;
    let api_shared_old = run(&w, "completed", 100, 90, None).await;
    let api_shared_live = run(&w, "running", 100, 0, None).await;
    let model_old = run(&w, "completed", 100, 90, None).await;
    for (id, conv, by) in [(api_old, api_conv, "api"), (api_shared_old, shared_conv, "api"), (api_shared_live, shared_conv, "api")] {
        sqlx::query("UPDATE agent_run SET conversation_id = $2, started_by = $3 WHERE id = $1")
            .bind(id)
            .bind(conv)
            .bind(by)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    // The API run's exec tools can own a warm sandbox and a conversation-scoped volume (keyed by conversation_id, no foreign key).
    sqlx::query("INSERT INTO warm_sandbox (id, sandbox, principal, conversation_id, pod_name, fingerprint, state, expires_at, generation) VALUES (gen_random_uuid(), 'sb', $1, $2, 'pod-1', 'fp', 'ready', now() + interval '1 hour', 1)")
        .bind(w.user)
        .bind(api_conv)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO volume_class (name, scope, size_mib, idle_days) VALUES ('scratch', 'conversation', 64, 1)").execute(&w.pool).await.unwrap();
    sqlx::query("INSERT INTO managed_volume (id, class, scope, principal, conversation_id, pvc_name, size_mib, state) VALUES (gen_random_uuid(), 'scratch', 'conversation', $1, $2, 'pvc-1', 64, 'ready')")
        .bind(w.user)
        .bind(api_conv)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 100, None).await.unwrap();
    assert_eq!((r.deleted, r.conversations_deleted, r.warm_stopped, r.volumes_erasing), (3, 1, 1, 1));
    assert_eq!(count(&w.pool, "SELECT count(*) FROM warm_sandbox WHERE state = 'stopping' AND stop_reason = 'erased'").await, 1);
    assert_eq!(count(&w.pool, "SELECT count(*) FROM managed_volume WHERE state = 'erasing' AND stop_reason = 'erased'").await, 1);
    assert!(!exists(&w.pool, api_old).await && !exists(&w.pool, api_shared_old).await && !exists(&w.pool, model_old).await);
    assert!(exists(&w.pool, api_shared_live).await);
    let conv_rows = |conv: Uuid| {
        let pool = w.pool.clone();
        async move { count(&pool, &format!("SELECT count(*) FROM conversation WHERE id = '{conv}'")).await }
    };
    assert_eq!(conv_rows(api_conv).await, 0, "the API run's own conversation went with it");
    assert_eq!(conv_rows(shared_conv).await, 1, "a conversation a live run still references stays");
    assert_eq!(conv_rows(w.conv).await, 1, "a model-started run's conversation is the parent turn's and stays");
}

#[tokio::test]
async fn agent_runs_live_and_recent_rows_are_kept_and_do_not_stall_the_scan() {
    let w = world().await;
    // Oldest first by created_at: three old live runs, then old terminal runs, a recent terminal run, more old terminal runs.
    let live: Vec<Uuid> = vec![
        run(&w, "pending", 200, 0, None).await,
        run(&w, "running", 199, 0, None).await,
        run(&w, "waiting", 198, 0, None).await,
    ];
    let mut old = vec![];
    for i in 0..4 {
        old.push(run(&w, "completed", 150 - i, 100, None).await);
    }
    let recent = run(&w, "failed", 50, 1, None).await;
    for i in 0..3 {
        old.push(run(&w, "cancelled", 40 - i, 35, None).await);
    }
    // limit 3: batches examine 3 rows each; the cursor moves past the live rows.
    let (mut total, mut cursor, mut batches) = (0, None, 0);
    loop {
        let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 3, cursor).await.unwrap();
        total += r.deleted;
        batches += 1;
        match r.next {
            Some(c) => cursor = Some(c),
            None => break,
        }
        assert!(batches < 10);
    }
    assert_eq!(total, 7);
    assert!(batches >= 3);
    for id in &live {
        assert!(exists(&w.pool, *id).await);
    }
    assert!(exists(&w.pool, recent).await);
    for id in &old {
        assert!(!exists(&w.pool, *id).await);
    }
}

#[tokio::test]
async fn agent_runs_rows_newer_than_the_cutoff_are_not_examined() {
    let w = world().await;
    // Two deletable old runs, an old live run, then retained rows created after the cutoff (terminal or not).
    let old_live = run(&w, "running", 100, 0, None).await;
    let old_a = run(&w, "completed", 99, 90, None).await;
    let old_b = run(&w, "failed", 98, 90, None).await;
    for i in 0..6 {
        run(&w, if i % 2 == 0 { "completed" } else { "running" }, 10 - i, 1, None).await;
    }
    // Limit 3: the window is exactly the three old rows (the live one included); nothing newer than 30 days is read.
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 3, None).await.unwrap();
    assert_eq!((r.examined, r.deleted), (3, 2));
    let cursor = r.next.expect("a full window leaves a cursor");
    // The next batch starts after the cursor and finds NO row older than the cutoff: it examines nothing and ends the scan.
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 3, Some(cursor)).await.unwrap();
    assert_eq!((r.examined, r.deleted, r.next), (0, 0, None));
    assert!(exists(&w.pool, old_live).await);
    assert!(!exists(&w.pool, old_a).await && !exists(&w.pool, old_b).await);
    // A single large batch reports only the old rows as examined, never the six retained ones.
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 100, None).await.unwrap();
    assert_eq!((r.examined, r.deleted, r.next), (1, 0, None));
}

/// Another transaction holds a candidate's row lock: the batch skips it promptly (well under the 2 s lock timeout) and still
/// handles the rest; the skipped row is taken once the lock is released.
#[tokio::test]
async fn task_result_batch_skips_a_row_another_transaction_holds() {
    let w = world().await;
    let locked = result_task(&w, "t-locked", "undeliverable", 40).await;
    let a = result_task(&w, "t-a", "undeliverable", 41).await;
    let b = result_task(&w, "t-b", "refused", 42).await;
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM task WHERE id = $1 FOR UPDATE").bind(locked).fetch_one(&mut *holder).await.unwrap();
    let n = tokio::time::timeout(Duration::from_millis(1500), prune_task_results_batch(&w.pool, 30 * DAY, 100))
        .await
        .expect("the batch must not wait for the lock")
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(pruned(&w.pool, a).await, (true, true));
    assert_eq!(pruned(&w.pool, b).await, (true, true));
    assert_eq!(pruned(&w.pool, locked).await, (false, false), "untouched while locked");
    holder.rollback().await.unwrap();
    assert_eq!(prune_task_results_batch(&w.pool, 30 * DAY, 100).await.unwrap(), 1);
    assert_eq!(pruned(&w.pool, locked).await, (true, true));
}

#[tokio::test]
async fn agent_run_and_outbox_batches_skip_rows_another_transaction_holds() {
    let w = world().await;
    let locked_run = run(&w, "completed", 100, 90, None).await;
    let free_run = run(&w, "completed", 99, 90, None).await;
    lifecycle_row(&w.pool, "locked", "delivered", 60).await;
    lifecycle_row(&w.pool, "free", "delivered", 59).await;
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM agent_run WHERE id = $1 FOR UPDATE").bind(locked_run).fetch_one(&mut *holder).await.unwrap();
    sqlx::query("SELECT id FROM principal_lifecycle_outbox WHERE capability = 'locked' FOR UPDATE").fetch_one(&mut *holder).await.unwrap();
    let r = tokio::time::timeout(Duration::from_millis(1500), prune_agent_runs_batch(&w.pool, 30 * DAY, 10, None)).await.expect("no lock wait").unwrap();
    assert_eq!((r.examined, r.deleted), (2, 1), "the locked row is examined but skipped");
    assert!(exists(&w.pool, locked_run).await && !exists(&w.pool, free_run).await);
    let n = tokio::time::timeout(Duration::from_millis(1500), prune_lifecycle_outbox_batch(&w.pool, 30 * DAY, 10)).await.expect("no lock wait").unwrap();
    assert_eq!(n, 1);
    holder.rollback().await.unwrap();
    assert_eq!(prune_agent_runs_batch(&w.pool, 30 * DAY, 10, None).await.unwrap().deleted, 1);
    assert_eq!(prune_lifecycle_outbox_batch(&w.pool, 30 * DAY, 10).await.unwrap(), 1);
}

#[tokio::test]
async fn agent_runs_a_live_run_is_never_deleted_even_when_old_and_ended_at_is_set() {
    let w = world().await;
    let mut live = vec![];
    for (i, status) in ["pending", "running", "waiting"].iter().enumerate() {
        let id = run(&w, status, 100 - i as i32, 0, None).await;
        // A stray `ended_at` on a non-terminal row (never written by the product) must not make it deletable.
        sqlx::query("UPDATE agent_run SET ended_at = now() - interval '90 days' WHERE id = $1").bind(id).execute(&w.pool).await.unwrap();
        live.push(id);
    }
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 100, None).await.unwrap();
    assert_eq!((r.examined, r.deleted), (3, 0));
    for id in live {
        assert!(exists(&w.pool, id).await);
    }
}

#[tokio::test]
async fn agent_runs_references_are_nulled_not_blocking() {
    let w = world().await;
    let parent = run(&w, "completed", 100, 90, None).await;
    let child = run(&w, "running", 50, 0, Some(parent)).await;
    let approval = NewApproval {
        id: Uuid::new_v4(),
        principal: w.user,
        turn_id: "turn-1".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    let mut conn = w.pool.acquire().await.unwrap();
    ar::insert_in(&mut conn, &approval, Some(parent), false, None).await.unwrap();
    drop(conn);
    let deleted = prune_agent_runs_batch(&w.pool, 30 * DAY, 100, None).await.unwrap().deleted;
    assert_eq!(deleted, 1);
    assert!(!exists(&w.pool, parent).await);
    let p: Option<Uuid> = sqlx::query_scalar("SELECT parent_run_id FROM agent_run WHERE id = $1").bind(child).fetch_one(&w.pool).await.unwrap();
    assert_eq!(p, None);
    let r: Option<Uuid> = sqlx::query_scalar("SELECT agent_run_id FROM approval_request WHERE id = $1").bind(approval.id).fetch_one(&w.pool).await.unwrap();
    assert_eq!(r, None);
}

// ---- migration 0090 ----

/// The plan of `sql` with sequential and bitmap scans disabled (so an unusable index shows as a sequential scan anyway).
async fn plan(pool: &PgPool, sql: &str) -> String {
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("SET enable_seqscan = off").execute(&mut *conn).await.unwrap();
    sqlx::query("SET enable_bitmapscan = off").execute(&mut *conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN {sql}")).fetch_all(&mut *conn).await.unwrap();
    rows.join("\n")
}

#[tokio::test]
async fn the_batches_can_use_their_partial_indexes() {
    let w = world().await;
    for (table, index) in [("principal_lifecycle_outbox", "principal_lifecycle_outbox_finished"), ("task_event_outbox", "task_event_outbox_finished")] {
        let n = count(&w.pool, &format!("SELECT count(*) FROM pg_indexes WHERE indexname = '{index}' AND tablename = '{table}'")).await;
        assert_eq!(n, 1, "{index}");
        let p = plan(
            &w.pool,
            &format!(
                "SELECT id FROM {table} WHERE (delivered_at IS NOT NULL OR gave_up_at IS NOT NULL) \
                 AND COALESCE(delivered_at, gave_up_at) < now() - interval '30 days' \
                 ORDER BY COALESCE(delivered_at, gave_up_at), id LIMIT 5000 FOR UPDATE SKIP LOCKED"
            ),
        )
        .await;
        assert!(p.contains(index), "{index} unused:\n{p}");
    }
    assert_eq!(count(&w.pool, "SELECT count(*) FROM pg_indexes WHERE indexname = 'task_result_retention_idx' AND tablename = 'task'").await, 1);
    let p = plan(
        &w.pool,
        "SELECT id FROM task WHERE result_content IS NOT NULL AND delivery_status IN ('undeliverable', 'refused') \
         AND ended_at < now() - interval '30 days' ORDER BY ended_at, id LIMIT 5000 FOR UPDATE SKIP LOCKED",
    )
    .await;
    assert!(p.contains("task_result_retention_idx"), "task_result_retention_idx unused:\n{p}");
}

/// docs/specs/2026-12-30-v2-run-file-export.md 8.10: pruning runs marks the exports anchored to the deleted runs and those of the API
/// conversations removed with them; the exports of a retained run stay.
#[tokio::test]
async fn pruning_runs_marks_their_exports_and_their_api_conversations_exports() {
    let w = world().await;
    let api_conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, "c1", "run:api-old").await.unwrap().0;
    let old = run(&w, "completed", 100, 90, None).await;
    let api_old = run(&w, "completed", 100, 90, None).await;
    let live = run(&w, "running", 100, 0, None).await;
    sqlx::query("UPDATE agent_run SET conversation_id = $2, started_by = 'api' WHERE id = $1")
        .bind(api_old)
        .bind(api_conv)
        .execute(&w.pool)
        .await
        .unwrap();
    let export = |key: &'static str, run: Option<Uuid>, conv: Option<Uuid>| {
        let pool = w.pool.clone();
        let user = w.user;
        async move {
            // Run anchor when `run` is set, else a turn anchor in the conversation.
            sqlx::query(
                "INSERT INTO run_export (id, anchor_run, anchor_turn, principal, conversation_id, sandbox, path, size, object_key, state) \
                 VALUES (gen_random_uuid(), $1, CASE WHEN $1::uuid IS NULL THEN 'turn-1' END, $2, $3, 'box', 'name.txt', 1, $4, 'uploading')",
            )
            .bind(run)
            .bind(user)
            .bind(conv)
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    export("k/old-run", Some(old), None).await;
    export("k/live-run", Some(live), None).await;
    export("k/api-conv", None, Some(api_conv)).await;
    export("k/elsewhere", None, Some(w.conv)).await;
    let r = prune_agent_runs_batch(&w.pool, 30 * DAY, 100, None).await.unwrap();
    assert_eq!((r.deleted, r.conversations_deleted, r.exports_erasing), (2, 1, 2));
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT object_key, state, path FROM run_export ORDER BY object_key")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    let kept = |k: &str| (k.to_string(), "uploading".to_string(), "name.txt".to_string());
    let erased = |k: &str| (k.to_string(), "erasing".to_string(), "[erased]".to_string());
    assert_eq!(rows, [erased("k/api-conv"), kept("k/elsewhere"), kept("k/live-run"), erased("k/old-run")]);
}
