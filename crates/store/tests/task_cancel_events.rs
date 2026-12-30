//! A task that becomes `cancelled` writes its `on_task_complete` event rows in the cancelling transaction or statement, except when
//! a principal erase cancels it (docs/specs/2026-12-29-v2-task-cancel-events.md 4.1 to 4.4): the paths that already hold a
//! transaction, the refused insert, the conversation trigger and the batch sweeps. The list of paths is pinned by
//! `task_cancel_paths_scan.rs`.
use kubeclaw_store::conversation::{erase, load_or_create_conversation};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::task::{
    self, CancelTaskOutcome, CapabilityCancelOutcome, CreateOutcome, NewTask, ParentLink,
    ResultFiltered, ScopeStart, TaskId, TaskRow, TaskStatus,
};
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
    let (pool, g) = kubeclaw_test_support::fresh_db_with(
        sqlx::postgres::PgPoolOptions::new().max_connections(8),
    )
    .await;
    let alice = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    notifiers(&pool).await;
    World { pool, _g: g, alice }
}

async fn cap(
    pool: &PgPool,
    name: &str,
    hooks: &[&str],
    hook_config: serde_json::Value,
    upstream: Option<serde_json::Value>,
) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config, uses, upstream) \
         VALUES ($1, $2, $3, '{}'::text[], $4, $5, '{\"tasks\": true}'::jsonb, $6)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("http://{name}:8080/mcp"))
    .bind(&hooks)
    .bind(hook_config)
    .bind(upstream)
    .execute(pool)
    .await
    .unwrap();
}

const HOOK: [&str; 1] = ["kubeclaw.on_task_complete"];
const SLASH: [&str; 1] = ["kubeclaw/on_task_complete"];
/// The capabilities that receive every event below, in name order.
const RECIPIENTS: [&str; 2] = ["notifier", "second"];

/// Two declaring capabilities (one per spelling; the first asks for the result, which a cancel never has), the tasks' own
/// capability without the hook, and an upstream manifest that declares it (never selected).
async fn notifiers(pool: &PgPool) {
    cap(
        pool,
        "notifier",
        &HOOK,
        json!({"kubeclaw.on_task_complete": {"include_result": true}}),
        None,
    )
    .await;
    cap(pool, "second", &SLASH, json!({}), None).await;
    cap(pool, "echo", &[], json!({}), None).await;
    cap(
        pool,
        "relay",
        &HOOK,
        json!({}),
        Some(json!({"credential": "relay-host"})),
    )
    .await;
}

struct Start<'a> {
    principal: PrincipalId,
    source: &'a str,
    /// The task's capability (or tool) name; `echo` (`slow` for a Job) when `None`.
    capability: Option<&'a str>,
    ext: &'a str,
    channel: &'a str,
    conv_ref: &'a str,
    refuse: Option<&'static str>,
    parent: Option<ParentLink<'a>>,
}

impl<'a> Start<'a> {
    fn new(principal: PrincipalId, source: &'a str, ext: &'a str, conv_ref: &'a str) -> Self {
        Start {
            principal,
            source,
            capability: None,
            ext,
            channel: "chan-1",
            conv_ref,
            refuse: None,
            parent: None,
        }
    }
}

async fn create(pool: &PgPool, s: Start<'_>) -> anyhow::Result<CreateOutcome> {
    let conv = load_or_create_conversation(pool, s.channel, s.conv_ref)
        .await
        .unwrap();
    let id = Uuid::new_v4();
    let key;
    let (capability, external_id, fixed, global_cap, origin_tool) = match s.source {
        "job" => {
            key = task::job_external_id(id);
            (
                s.capability.unwrap_or("slow"),
                key.as_str(),
                Some(id),
                Some(1000),
                None,
            )
        }
        "agent" => {
            key = task::agent_external_id(id);
            (
                "general",
                key.as_str(),
                Some(id),
                Some(1000),
                Some(task::AGENT_ORIGIN_TOOL),
            )
        }
        _ => (
            s.capability.unwrap_or("echo"),
            s.ext,
            None,
            None,
            Some("slow_task"),
        ),
    };
    let child = s.parent.is_some();
    let nt = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: s.source,
        id: fixed,
        global_cap,
        capability,
        external_id,
        principal: s.principal,
        channel_instance: s.channel,
        conversation_ref: s.conv_ref,
        conversation_id: conv.0,
        origin_turn_id: "t1",
        description: "scan example.org",
        deadline_seconds: 3600,
        refuse: s.refuse,
        origin_tool,
        parent: s.parent,
    };
    if child {
        task::create_task_supervised(pool, &nt, None, None).await
    } else {
        task::create_task(pool, &nt).await
    }
}

async fn running(pool: &PgPool, s: Start<'_>) -> TaskRow {
    match create(pool, s).await.unwrap() {
        CreateOutcome::Created(r) => r,
        other => panic!("{other:?}"),
    }
}

/// A running agent child of the capability task `parent`.
async fn child(pool: &PgPool, parent: &TaskRow) -> TaskRow {
    let mut s = Start::new(parent.principal, "agent", "", &parent.conversation_ref);
    s.channel = "chan-1";
    s.parent = Some(link(parent));
    running(pool, s).await
}

fn link(parent: &TaskRow) -> ParentLink<'static> {
    ParentLink {
        id: parent.id,
        capability: "echo",
        max_children: 10,
        max_nested_calls: 100,
        min_remaining_secs: 30,
        scope: ScopeStart::Inherit { required: false },
    }
}

#[derive(Debug, sqlx::FromRow)]
struct Ev {
    event_id: Uuid,
    principal: Uuid,
    capability: String,
    status: String,
    result_text: Option<String>,
    result_truncated: Option<bool>,
    at_end: bool,
}

async fn events(pool: &PgPool, id: TaskId) -> Vec<Ev> {
    sqlx::query_as(
        "SELECT o.event_id, o.principal, o.capability, o.status, o.result_text, o.result_truncated, \
                o.occurred_at = t.ended_at AS at_end \
         FROM task_event_outbox o JOIN task t ON t.id = o.task_id WHERE o.task_id = $1 ORDER BY o.capability",
    )
    .bind(id.0)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn status_of(pool: &PgPool, id: TaskId) -> String {
    sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn outbox_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_event_outbox")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The task is cancelled and has exactly one event: one row per declaring capability, one `event_id`, `status` `cancelled`,
/// `occurred_at = ended_at`, the task's principal, no result.
async fn assert_one_cancel_event(pool: &PgPool, id: TaskId, principal: PrincipalId, what: &str) {
    assert_eq!(status_of(pool, id).await, "cancelled", "{what}");
    let rows = events(pool, id).await;
    let caps: Vec<&str> = rows.iter().map(|r| r.capability.as_str()).collect();
    assert_eq!(caps, RECIPIENTS, "{what}: {rows:?}");
    assert!(
        rows.iter().all(|r| r.event_id == rows[0].event_id),
        "{what}: one event_id"
    );
    for r in &rows {
        assert_eq!(r.status, "cancelled", "{what}");
        assert!(r.at_end, "{what}: occurred_at = ended_at");
        assert_eq!(r.principal, principal.0, "{what}");
        assert_eq!(
            (r.result_text.as_deref(), r.result_truncated),
            (None, None),
            "{what}"
        );
    }
}

fn text(t: &str) -> serde_json::Value {
    json!([{"type": "text", "text": t}])
}

#[tokio::test]
async fn every_cancel_path_writes_one_event_per_declaring_capability() {
    let w = world().await;
    let p = &w.pool;
    let admin = PrincipalId(insert_user(p, "root", None, "active").await);
    // the model's cancel_task
    let t = running(p, Start::new(w.alice, "capability", "user-1", "c1")).await;
    assert_eq!(
        task::cancel_owned_task(p, w.alice, "chan-1", "c1", t.id)
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    );
    assert_one_cancel_event(p, t.id, w.alice, "cancel_owned_task").await;
    // the operator and the agent-runs API
    for via in ["admin", "api"] {
        let t = running(p, Start::new(w.alice, "capability", via, "c1")).await;
        assert_eq!(
            task::cancel_task_as(p, t.id, admin, via).await.unwrap(),
            CancelTaskOutcome::Cancelled
        );
        assert_one_cancel_event(p, t.id, w.alice, via).await;
    }
    // a capability cancels a top-level agent run
    let run = running(p, Start::new(w.alice, "agent", "", "c1")).await;
    assert_eq!(
        task::cancel_task_labelled(p, run.id, w.alice, "capability:echo", "capability:echo")
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    );
    assert_one_cancel_event(p, run.id, w.alice, "cancel_task_labelled").await;
    // a capability cancels its own task
    let t = running(p, Start::new(w.alice, "capability", "own-1", "c1")).await;
    assert!(matches!(
        task::cancel_by_capability(
            p,
            "echo",
            "own-1",
            Some("not needed"),
            task::ResultFiltered::None
        )
        .await
        .unwrap(),
        CapabilityCancelOutcome::Cancelled(_)
    ));
    assert_one_cancel_event(p, t.id, w.alice, "cancel_by_capability").await;
    // a start refused at creation
    let mut s = Start::new(w.alice, "capability", "refused-1", "c1");
    s.refuse = Some("quota");
    let row = match create(p, s).await.unwrap() {
        CreateOutcome::Refused { row, reason } => {
            assert_eq!(reason, "quota");
            row
        }
        other => panic!("{other:?}"),
    };
    assert_one_cancel_event(p, row.id, w.alice, "refused insert").await;
    // the conversation erase: a capability task and a Job, each its own event
    let a = running(p, Start::new(w.alice, "capability", "conv-1", "doomed")).await;
    let j = running(p, Start::new(w.alice, "job", "", "doomed")).await;
    assert!(erase(p, "chan-1", "doomed").await.unwrap().is_some());
    assert_one_cancel_event(p, a.id, w.alice, "conversation erase").await;
    assert_one_cancel_event(p, j.id, w.alice, "conversation erase, job").await;
    assert_ne!(
        events(p, a.id).await[0].event_id,
        events(p, j.id).await[0].event_id,
        "one event per task"
    );
    // the channel-instance cascade
    insert_channel(p, "chan-2", "none").await;
    let mut s = Start::new(w.alice, "capability", "cascade-1", "c9");
    s.channel = "chan-2";
    let c = running(p, s).await;
    sqlx::query("DELETE FROM channel_instance WHERE id = 'chan-2'")
        .execute(p)
        .await
        .unwrap();
    assert_one_cancel_event(p, c.id, w.alice, "channel-instance cascade").await;
    // nothing for the capability without the hook or the upstream manifest, anywhere
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_event_outbox WHERE capability NOT IN ('notifier', 'second')",
    )
    .fetch_one(p)
    .await
    .unwrap();
    assert_eq!(others, 0);
    // positive control: a task left running wrote nothing
    let live = running(p, Start::new(w.alice, "capability", "live-1", "c1")).await;
    assert!(events(p, live.id).await.is_empty());
}

#[tokio::test]
async fn a_child_cancel_writes_no_event() {
    let w = world().await;
    let p = &w.pool;
    // a child cancelled by a capability through the agent-runs route
    let parent = running(p, Start::new(w.alice, "capability", "parent-1", "c1")).await;
    let kid = child(p, &parent).await;
    assert_eq!(
        task::cancel_task_labelled(p, kid.id, w.alice, "capability:echo", "capability:echo")
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    );
    assert_eq!(status_of(p, kid.id).await, "cancelled");
    assert!(events(p, kid.id).await.is_empty());
    // the parent-ended trigger's children: the parent has its event, the children none
    let kids = [child(p, &parent).await, child(p, &parent).await];
    task::cancel_owned_task(p, w.alice, "chan-1", "c1", parent.id)
        .await
        .unwrap();
    assert_one_cancel_event(p, parent.id, w.alice, "the parent").await;
    for k in &kids {
        assert_eq!(status_of(p, k.id).await, "cancelled");
        assert!(events(p, k.id).await.is_empty());
    }
    // a conversation delete cancelling a running parent and its running child: only the parent's event
    let parent = running(p, Start::new(w.alice, "capability", "parent-2", "c2")).await;
    let kid = child(p, &parent).await;
    assert!(erase(p, "chan-1", "c2").await.unwrap().is_some());
    assert_one_cancel_event(p, parent.id, w.alice, "the erased conversation's parent").await;
    assert_eq!(status_of(p, kid.id).await, "cancelled");
    assert!(events(p, kid.id).await.is_empty());
    // a child is never born refused: the start fails and writes nothing
    let parent = running(p, Start::new(w.alice, "capability", "parent-3", "c3")).await;
    let before = outbox_count(p).await;
    let mut s = Start::new(w.alice, "agent", "", "c3");
    s.refuse = Some("quota");
    s.parent = Some(link(&parent));
    assert!(create(p, s).await.is_err());
    assert_eq!(outbox_count(p).await, before);
}

#[tokio::test]
async fn the_principal_erase_paths_write_no_event_and_earlier_rows_go() {
    let w = world().await;
    let p = &w.pool;
    let admin = PrincipalId(insert_user(p, "root", None, "active").await);
    // the coordinator-side per-task cancel of an erase
    for (via, actor) in [("admin", admin), ("self", w.alice)] {
        let t = running(p, Start::new(w.alice, "capability", via, "c1")).await;
        assert_eq!(
            task::cancel_task_for_erase(p, t.id, actor, via)
                .await
                .unwrap(),
            CancelTaskOutcome::Cancelled
        );
        let row = task::get_task(p, t.id).await.unwrap().unwrap();
        assert_eq!(row.status, TaskStatus::Cancelled, "{via}");
        assert_eq!(
            row.cancelled_by,
            Some(format!("{via}:{}", actor.0)),
            "{via}"
        );
        assert!(events(p, t.id).await.is_empty(), "{via}");
        // and on an ended task it is the same no-op as cancel_task_as
        assert_eq!(
            task::cancel_task_for_erase(p, t.id, actor, via)
                .await
                .unwrap(),
            CancelTaskOutcome::AlreadyFinished(TaskStatus::Cancelled)
        );
    }
    // positive control: the same call through cancel_task_as sends
    let t = running(p, Start::new(w.alice, "capability", "control", "c1")).await;
    task::cancel_task_as(p, t.id, admin, "admin").await.unwrap();
    assert_one_cancel_event(p, t.id, w.alice, "cancel_task_as").await;
    // the store erase: carol has an earlier cancel not yet delivered, one delivered, and a running task
    let carol = PrincipalId(insert_user(p, "carol", None, "active").await);
    let earlier = running(p, Start::new(carol, "capability", "carol-1", "cc")).await;
    let delivered = running(p, Start::new(carol, "capability", "carol-2", "cc")).await;
    let live = running(p, Start::new(carol, "capability", "carol-3", "cc")).await;
    for t in [&earlier, &delivered] {
        task::cancel_owned_task(p, carol, "chan-1", "cc", t.id)
            .await
            .unwrap();
        assert_one_cancel_event(p, t.id, carol, "carol's earlier cancel").await;
    }
    sqlx::query("UPDATE task_event_outbox SET delivered_at = now() WHERE task_id = $1")
        .bind(delivered.id.0)
        .execute(p)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(carol.0)
        .execute(p)
        .await
        .unwrap();
    let c = erase_principal_rows(p, carol.0, admin, "admin")
        .await
        .unwrap();
    assert_eq!(c.tasks_cancelled, 1);
    assert_eq!(
        c.task_events_removed, 2,
        "the earlier undelivered rows, one per capability"
    );
    assert_eq!(status_of(p, live.id).await, "cancelled");
    assert!(
        events(p, live.id).await.is_empty(),
        "the erase's own cancel writes none"
    );
    assert!(
        events(p, earlier.id).await.is_empty(),
        "deleted undelivered"
    );
    assert_eq!(
        events(p, delivered.id).await.len(),
        2,
        "a delivered row stays"
    );
}

/// One terminal write and one set of rows, whose `status` is the task's.
async fn assert_one_set_with_the_winners_status(pool: &PgPool, id: TaskId, what: &str) {
    let status = status_of(pool, id).await;
    assert_ne!(status, "running", "{what}");
    let rows = events(pool, id).await;
    let caps: Vec<&str> = rows.iter().map(|r| r.capability.as_str()).collect();
    assert_eq!(
        caps, RECIPIENTS,
        "{what}: one row per capability, not one per racer"
    );
    assert!(
        rows.iter()
            .all(|r| r.event_id == rows[0].event_id && r.status == status),
        "{what}: {status} {rows:?}"
    );
}

#[tokio::test]
async fn a_cancel_racing_complete_timeout_and_cancel_writes_one_event_set_with_the_winners_status()
{
    let w = world().await;
    let p = &w.pool;
    let admin = PrincipalId(insert_user(p, "root", None, "active").await);
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..12 {
        let conv = format!("race-{i}");
        // a completion against a cancel
        let ext = format!("complete-{i}");
        let t = running(p, Start::new(w.alice, "capability", &ext, &conv)).await;
        let done = text("done");
        let (a, b) = tokio::join!(
            task::complete_task(
                p,
                "capability",
                "echo",
                &ext,
                &done,
                false,
                ResultFiltered::None
            ),
            task::cancel_owned_task(p, w.alice, "chan-1", &conv, t.id),
        );
        a.unwrap();
        b.unwrap();
        assert_one_set_with_the_winners_status(p, t.id, &format!("complete {i}")).await;
        seen.insert(("complete", status_of(p, t.id).await));
        // the timeout sweep against a cancel, on an overdue task
        let t = running(
            p,
            Start::new(w.alice, "capability", &format!("late-{i}"), &conv),
        )
        .await;
        sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
            .bind(t.id.0)
            .execute(p)
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            task::timeout_overdue(p, 100),
            task::cancel_owned_task(p, w.alice, "chan-1", &conv, t.id),
        );
        a.unwrap();
        b.unwrap();
        assert_one_set_with_the_winners_status(p, t.id, &format!("timeout {i}")).await;
        seen.insert(("timeout", status_of(p, t.id).await));
        // two cancels
        let t = running(
            p,
            Start::new(w.alice, "capability", &format!("twice-{i}"), &conv),
        )
        .await;
        let (a, b) = tokio::join!(
            task::cancel_owned_task(p, w.alice, "chan-1", &conv, t.id),
            task::cancel_task_as(p, t.id, admin, "admin"),
        );
        let outcomes = [a.unwrap(), b.unwrap()];
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| **o == CancelTaskOutcome::Cancelled)
                .count(),
            1,
            "twice {i}: {outcomes:?}"
        );
        assert_one_set_with_the_winners_status(p, t.id, &format!("twice {i}")).await;
    }
    // which side won is the race; the invariants above held whichever did
    eprintln!("winners seen: {seen:?}");
}

#[tokio::test]
async fn a_failed_enqueue_rolls_the_cancel_back() {
    let w = world().await;
    let p = &w.pool;
    let admin = PrincipalId(insert_user(p, "root", None, "active").await);
    // positive control first: with the table healthy the same call cancels
    let ok = running(p, Start::new(w.alice, "capability", "ok", "c1")).await;
    task::cancel_owned_task(p, w.alice, "chan-1", "c1", ok.id)
        .await
        .unwrap();
    assert_one_cancel_event(p, ok.id, w.alice, "control").await;
    let owned = running(p, Start::new(w.alice, "capability", "owned", "c1")).await;
    let as_admin = running(p, Start::new(w.alice, "capability", "as-admin", "c1")).await;
    let own = running(p, Start::new(w.alice, "capability", "own", "c1")).await;
    let erased = running(p, Start::new(w.alice, "capability", "for-erase", "c1")).await;
    let conv = running(p, Start::new(w.alice, "capability", "conv", "doomed")).await;
    sqlx::query("ALTER TABLE task_event_outbox ADD CONSTRAINT force_fail CHECK (false) NOT VALID")
        .execute(p)
        .await
        .unwrap();
    assert!(
        task::cancel_owned_task(p, w.alice, "chan-1", "c1", owned.id)
            .await
            .is_err()
    );
    assert!(task::cancel_task_as(p, as_admin.id, admin, "admin")
        .await
        .is_err());
    assert!(
        task::cancel_by_capability(p, "echo", "own", None, task::ResultFiltered::None)
            .await
            .is_err()
    );
    assert!(erase(p, "chan-1", "doomed").await.is_err());
    for t in [&owned, &as_admin, &own, &conv] {
        assert_eq!(status_of(p, t.id).await, "running", "rolled back");
    }
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = ANY($1)")
            .bind(vec![
                format!("task:{}", own.id.0),
                format!("task:{}", conv.id.0),
            ])
            .fetch_one(p)
            .await
            .unwrap();
    assert_eq!(audits, 0, "the audit rows went with the rollback");
    let mut s = Start::new(w.alice, "capability", "refused", "c1");
    s.refuse = Some("quota");
    assert!(create(p, s).await.is_err());
    let refused: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task WHERE external_id = 'refused'")
            .fetch_one(p)
            .await
            .unwrap();
    assert_eq!(refused, 0, "the refused row went with the rollback");
    // the erase path writes no row, so the failing table does not stop it
    assert_eq!(
        task::cancel_task_for_erase(p, erased.id, admin, "admin")
            .await
            .unwrap(),
        CancelTaskOutcome::Cancelled
    );
}

/// Every column of an outbox row except its ids and times, with the times as their relations.
#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Shape {
    principal: Uuid,
    capability: String,
    status: String,
    result_text: Option<String>,
    result_truncated: Option<bool>,
    attempts: i32,
    at_end: bool,
    due: bool,
    unleased: bool,
    undelivered: bool,
    not_given_up: bool,
    last_error: Option<String>,
    events: i64,
}

#[tokio::test]
async fn the_trigger_rows_equal_enqueue_in_tx_rows() {
    let w = world().await;
    let p = &w.pool;
    let by_trigger = running(p, Start::new(w.alice, "capability", "trig", "t-conv")).await;
    let trigger_kid = child(p, &by_trigger).await;
    let by_call = running(p, Start::new(w.alice, "capability", "call", "c-conv")).await;
    let call_kid = child(p, &by_call).await;
    assert!(erase(p, "chan-1", "t-conv").await.unwrap().is_some());
    task::cancel_owned_task(p, w.alice, "chan-1", "c-conv", by_call.id)
        .await
        .unwrap();
    let shape = |id: TaskId| {
        sqlx::query_as::<_, Shape>(
            "SELECT o.principal, o.capability, o.status, o.result_text, o.result_truncated, o.attempts, \
                    o.occurred_at = t.ended_at AS at_end, o.next_attempt_at <= now() AS due, \
                    o.leased_until IS NULL AS unleased, o.delivered_at IS NULL AS undelivered, \
                    o.gave_up_at IS NULL AS not_given_up, o.last_error, \
                    (SELECT count(DISTINCT x.event_id) FROM task_event_outbox x WHERE x.task_id = o.task_id) AS events \
             FROM task_event_outbox o JOIN task t ON t.id = o.task_id WHERE o.task_id = $1 ORDER BY o.capability",
        )
        .bind(id.0)
        .fetch_all(p)
    };
    let from_trigger = shape(by_trigger.id).await.unwrap();
    let from_call = shape(by_call.id).await.unwrap();
    assert_eq!(from_trigger.len(), 2, "{from_trigger:?}");
    assert_eq!(from_trigger, from_call);
    for kid in [trigger_kid, call_kid] {
        assert_eq!(status_of(p, kid.id).await, "cancelled");
        assert!(
            events(p, kid.id).await.is_empty(),
            "parent exclusion on both sides"
        );
    }
}

#[tokio::test]
async fn the_trigger_keeps_the_0127_behaviour() {
    let w = world().await;
    let p = &w.pool;
    let job = running(p, Start::new(w.alice, "job", "", "doomed")).await;
    let other_job = running(p, Start::new(w.alice, "job", "", "kept")).await;
    for j in [&job, &other_job] {
        sqlx::query(
            "INSERT INTO egress_workload (job_id, principal, turn_id) VALUES ($1, $2, 't')",
        )
        .bind(j.id.0)
        .bind(w.alice.0)
        .execute(p)
        .await
        .unwrap();
    }
    let parent = running(p, Start::new(w.alice, "capability", "parent", "doomed")).await;
    let kid = child(p, &parent).await;
    assert!(erase(p, "chan-1", "doomed").await.unwrap().is_some());
    let ended = |id: TaskId| {
        sqlx::query_scalar::<_, bool>(
            "SELECT ended_at IS NOT NULL FROM egress_workload WHERE job_id = $1",
        )
        .bind(id.0)
        .fetch_one(p)
    };
    assert!(
        ended(job.id).await.unwrap(),
        "the Job's egress row is ended"
    );
    assert!(
        !ended(other_job.id).await.unwrap(),
        "another conversation's Job keeps its row"
    );
    for (t, via) in [
        (&job, "tool:slow"),
        (&parent, "capability:echo"),
        (&kid, "agent:general"),
    ] {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND via = $2 \
               AND reason = 'task cancelled by system: conversation_deleted'",
        )
        .bind(format!("task:{}", t.id.0))
        .bind(via)
        .fetch_one(p)
        .await
        .unwrap();
        assert_eq!(n, 1, "{via}");
        let row = task::get_task(p, t.id).await.unwrap().unwrap();
        assert_eq!(row.cancel_reason.as_deref(), Some("conversation_deleted"));
        assert_eq!(
            row.cancelled_by.as_deref(),
            Some("system:conversation_deleted")
        );
    }
    assert_one_cancel_event(p, job.id, w.alice, "job").await;
    assert_one_cancel_event(p, parent.id, w.alice, "parent").await;
    assert_eq!(status_of(p, other_job.id).await, "running");
}

#[tokio::test]
async fn a_second_conversation_delete_writes_nothing_more() {
    let w = world().await;
    let p = &w.pool;
    let live = running(p, Start::new(w.alice, "capability", "live", "doomed")).await;
    running(p, Start::new(w.alice, "capability", "done", "doomed")).await;
    task::complete_task(
        p,
        "capability",
        "echo",
        "done",
        &text("ok"),
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    let before = outbox_count(p).await;
    assert_eq!(before, 2, "the completion's rows");
    assert!(erase(p, "chan-1", "doomed").await.unwrap().is_some());
    assert_one_cancel_event(p, live.id, w.alice, "the running task").await;
    assert_eq!(
        outbox_count(p).await,
        before + 2,
        "nothing for the ended task"
    );
    // the conversation is gone: erasing it again finds nothing and writes nothing; a new conversation under the same ref with no
    // running task writes nothing when deleted either
    assert!(erase(p, "chan-1", "doomed").await.unwrap().is_none());
    load_or_create_conversation(p, "chan-1", "doomed")
        .await
        .unwrap();
    assert!(erase(p, "chan-1", "doomed").await.unwrap().is_some());
    assert_eq!(outbox_count(p).await, before + 2);
}

async fn cancel_reason_of(pool: &PgPool, id: TaskId) -> Option<String> {
    task::get_task(pool, id)
        .await
        .unwrap()
        .unwrap()
        .cancel_reason
}

/// A capability task of `capability`, for the removed-capability sweep.
async fn cap_task(pool: &PgPool, principal: PrincipalId, capability: &str, ext: &str) -> TaskRow {
    let mut s = Start::new(principal, "capability", ext, "sweeps");
    s.capability = Some(capability);
    running(pool, s).await
}

/// Each task is cancelled with `reason` and has its one event; the events of the batch are distinct.
async fn assert_batch(pool: &PgPool, tasks: &[&TaskRow], reason: &str, what: &str) {
    let mut ids = std::collections::BTreeSet::new();
    for t in tasks {
        assert_one_cancel_event(pool, t.id, t.principal, what).await;
        assert_eq!(
            cancel_reason_of(pool, t.id).await.as_deref(),
            Some(reason),
            "{what}"
        );
        ids.insert(events(pool, t.id).await[0].event_id);
    }
    assert_eq!(ids.len(), tasks.len(), "{what}: one event_id per task");
}

#[tokio::test]
async fn the_sweeps_write_one_event_per_declaring_capability_per_task() {
    let w = world().await;
    let p = &w.pool;
    // a manifest that no longer declares uses.tasks
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, uses) \
         VALUES ('undeclared', $1, 'http://undeclared:8080/mcp', '{}'::text[], '{}'::jsonb)",
    )
    .bind(format!(
        "registry.example/undeclared@sha256:{}",
        "0".repeat(64)
    ))
    .execute(p)
    .await
    .unwrap();
    // removed capabilities: two tasks of a capability that is gone and one whose manifest dropped uses.tasks, in one batch
    let gone = [
        cap_task(p, w.alice, "gone", "gone-1").await,
        cap_task(p, w.alice, "gone", "gone-2").await,
    ];
    let undeclared = cap_task(p, w.alice, "undeclared", "undeclared-1").await;
    let kept = cap_task(p, w.alice, "echo", "kept-1").await;
    assert_eq!(task::cancel_removed_capabilities(p, 100).await.unwrap(), 3);
    assert_batch(
        p,
        &[&gone[0], &gone[1]],
        "capability_removed",
        "capability removed",
    )
    .await;
    assert_batch(p, &[&undeclared], "tasks_undeclared", "tasks undeclared").await;
    let all: Vec<Uuid> = sqlx::query_scalar("SELECT DISTINCT event_id FROM task_event_outbox")
        .fetch_all(p)
        .await
        .unwrap();
    assert_eq!(all.len(), 3, "three tasks in one batch, three events");
    assert!(events(p, kept.id).await.is_empty(), "positive control");
    assert_eq!(status_of(p, kept.id).await, "running");
    // removed tools: no tool_manifest row exists in this world, so every running Job is orphaned
    let jobs = [
        running(p, Start::new(w.alice, "job", "", "sweeps")).await,
        running(p, Start::new(w.alice, "job", "", "sweeps")).await,
    ];
    assert_eq!(task::cancel_removed_tools(p, 100).await.unwrap(), 2);
    assert_batch(p, &[&jobs[0], &jobs[1]], "tool_removed", "tool removed").await;
    // a disabled principal: a Job, a top-level agent run and a parent-linked child; the capability parent is not touched
    let bob = PrincipalId(insert_user(p, "bob", None, "active").await);
    let job = running(p, Start::new(bob, "job", "", "bob")).await;
    let run = running(p, Start::new(bob, "agent", "", "bob")).await;
    let parent = running(p, Start::new(bob, "capability", "bob-parent", "bob")).await;
    let kid = child(p, &parent).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(bob.0)
        .execute(p)
        .await
        .unwrap();
    assert_eq!(
        task::cancel_disabled_principal_jobs(p, 100).await.unwrap(),
        3
    );
    assert_batch(p, &[&job, &run], "principal_disabled", "principal disabled").await;
    assert_eq!(status_of(p, kid.id).await, "cancelled");
    assert!(events(p, kid.id).await.is_empty(), "a child writes none");
    assert_eq!(status_of(p, parent.id).await, "running");
    assert!(events(p, parent.id).await.is_empty());
    // an unstarted agent run undone, and a child undone the same way
    let run = running(p, Start::new(w.alice, "agent", "", "sweeps")).await;
    assert!(task::cancel_task_system(p, run.id, "agent_start_failed")
        .await
        .unwrap());
    assert_batch(p, &[&run], "agent_start_failed", "cancel_task_system").await;
    let parent = running(
        p,
        Start::new(w.alice, "capability", "alice-parent", "sweeps"),
    )
    .await;
    let kid = child(p, &parent).await;
    assert!(task::cancel_task_system(p, kid.id, "agent_start_failed")
        .await
        .unwrap());
    assert_eq!(status_of(p, kid.id).await, "cancelled");
    assert!(events(p, kid.id).await.is_empty(), "a child writes none");
    // nothing for the capability without the hook or the upstream manifest
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_event_outbox WHERE capability NOT IN ('notifier', 'second')",
    )
    .fetch_one(p)
    .await
    .unwrap();
    assert_eq!(others, 0);
}

#[tokio::test]
async fn the_sweeps_return_what_they_returned_before() {
    let w = world().await;
    let p = &w.pool;
    for ext in ["rm-a", "rm-b", "rm-c"] {
        cap_task(p, w.alice, "gone", ext).await;
    }
    // a limit bounds one pass; the backlog drains over several
    assert_eq!(task::cancel_removed_capabilities(p, 2).await.unwrap(), 2);
    assert_eq!(outbox_count(p).await, 4, "two tasks x two capabilities");
    // another transaction holds the last row: the sweep skips it without waiting, and writes nothing for it
    let mut tx = p.begin().await.unwrap();
    let held: Uuid = sqlx::query_scalar(
        "SELECT id FROM task WHERE status = 'running' AND external_id LIKE 'rm-%' FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let skipped = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        task::cancel_removed_capabilities(p, 10),
    )
    .await
    .expect("SKIP LOCKED: the sweep does not wait for the held row")
    .unwrap();
    assert_eq!(skipped, 0);
    assert!(events(p, TaskId(held)).await.is_empty());
    tx.rollback().await.unwrap();
    assert_eq!(task::cancel_removed_capabilities(p, 10).await.unwrap(), 1);
    assert_eq!(task::cancel_removed_capabilities(p, 10).await.unwrap(), 0);
    assert_eq!(outbox_count(p).await, 6);
    // the tool sweep: limited, then drained, then nothing
    for _ in 0..3 {
        running(p, Start::new(w.alice, "job", "", "sweeps")).await;
    }
    assert_eq!(task::cancel_removed_tools(p, 2).await.unwrap(), 2);
    assert_eq!(task::cancel_removed_tools(p, 2).await.unwrap(), 1);
    assert_eq!(task::cancel_removed_tools(p, 2).await.unwrap(), 0);
    // the disabled-principal sweep: limited, then drained, then nothing
    let bob = PrincipalId(insert_user(p, "bob", None, "active").await);
    for _ in 0..2 {
        running(p, Start::new(bob, "agent", "", "bob")).await;
    }
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(bob.0)
        .execute(p)
        .await
        .unwrap();
    assert_eq!(task::cancel_disabled_principal_jobs(p, 1).await.unwrap(), 1);
    assert_eq!(
        task::cancel_disabled_principal_jobs(p, 100).await.unwrap(),
        1
    );
    assert_eq!(
        task::cancel_disabled_principal_jobs(p, 100).await.unwrap(),
        0
    );
    // cancel_task_system: true once, then false, and the second call writes nothing
    let run = running(p, Start::new(w.alice, "agent", "", "sweeps")).await;
    assert!(task::cancel_task_system(p, run.id, "agent_start_failed")
        .await
        .unwrap());
    let before = outbox_count(p).await;
    assert!(!task::cancel_task_system(p, run.id, "agent_start_failed")
        .await
        .unwrap());
    assert_eq!(outbox_count(p).await, before);
    assert_eq!(
        before,
        6 + 3 * 2 + 2 * 2 + 2,
        "one event per cancelled task"
    );
}

#[tokio::test]
async fn a_failed_enqueue_rolls_a_sweep_back() {
    let w = world().await;
    let p = &w.pool;
    let gone = cap_task(p, w.alice, "gone", "gone-1").await;
    let job = running(p, Start::new(w.alice, "job", "", "sweeps")).await;
    let run = running(p, Start::new(w.alice, "agent", "", "sweeps")).await;
    sqlx::query("ALTER TABLE task_event_outbox ADD CONSTRAINT force_fail CHECK (false) NOT VALID")
        .execute(p)
        .await
        .unwrap();
    assert!(task::cancel_removed_capabilities(p, 10).await.is_err());
    assert!(task::cancel_removed_tools(p, 10).await.is_err());
    assert!(task::cancel_task_system(p, run.id, "agent_start_failed")
        .await
        .is_err());
    for t in [&gone, &job, &run] {
        assert_eq!(
            status_of(p, t.id).await,
            "running",
            "one statement: rolled back"
        );
    }
}
