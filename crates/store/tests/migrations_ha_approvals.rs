//! Migration 0116 (HA-D12, HA-D13): `owner_subject`, the live code index and the `approval_event` log written by deferred constraint
//! triggers. Covers every writer that moves a row out of `pending`, the commit-time global lock and its timeout.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::agent_run::{self, NewRun, Park, RunCounts, RunStatus, StartedBy};
use kubeclaw_store::approval_event::{self, EventKind};
use kubeclaw_store::approval_request::{
    self as ar, ApprovalAudit, Decider, NewApproval, ParkedDecision,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sqlx::postgres::{PgListener, PgPoolOptions};
use sqlx::PgPool;
use std::time::{Duration, Instant};
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) =
        kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(8)).await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

fn req(w: &World, id: Uuid, turn: &str) -> NewApproval {
    req_for(w, w.user, id, turn)
}

fn req_for(_w: &World, user: Uuid, id: Uuid, turn: &str) -> NewApproval {
    NewApproval {
        id,
        principal: user,
        turn_id: turn.into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: DIGEST.into(),
        rationale: Some("because".into()),
        expires_at: Utc::now() + Dur::minutes(30),
        required_resources: Some(vec!["tool:mail__send".into()]),
        channel_code_hash: Some("cc".repeat(32)),
        owner_subject: None,
    }
}

async fn live(w: &World, turn: &str) -> Uuid {
    let id = Uuid::new_v4();
    ar::insert(&w.pool, &req(w, id, turn)).await.unwrap();
    id
}

async fn events_of(pool: &PgPool, id: Uuid) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT id, kind FROM approval_event WHERE approval_id = $1 ORDER BY id")
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn resolved_count(pool: &PgPool, id: Uuid) -> usize {
    events_of(pool, id)
        .await
        .iter()
        .filter(|e| e.1 == "resolved")
        .count()
}

async fn listener(pool: &PgPool) -> PgListener {
    let mut l = PgListener::connect_with(pool).await.unwrap();
    l.listen("kc_approval").await.unwrap();
    l
}

/// Collects the notifications sent so far: a sentinel notify (delivered in order after every earlier one) ends the read.
async fn drain(pool: &PgPool, l: &mut PgListener) -> Vec<String> {
    sqlx::query("SELECT pg_notify('kc_approval', 'sentinel')")
        .execute(pool)
        .await
        .unwrap();
    let mut out = Vec::new();
    loop {
        let n = l.recv().await.unwrap();
        if n.payload() == "sentinel" {
            return out;
        }
        out.push(n.payload().to_string());
    }
}

fn audit(w: &World) -> ApprovalAudit<'static> {
    let _ = w;
    ApprovalAudit {
        principal: w.user,
        qualified_tool: "mail__send",
        reason: "approved",
        turn_id: "t1",
        via: "api",
        rationale: None,
        agent_run: None,
    }
}

// ---- parked-run helpers (as tests/agent_run_approval.rs) ----

async fn task(w: &World, user: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

fn new_run(w: &World, user: Uuid, task: Uuid) -> NewRun {
    NewRun {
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
        mode: "background".into(),
        principal: user,
        conversation_id: w.conv,
        channel_instance_id: "c1".into(),
        conversation_ref: "room".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: "tu-1".into(),
        task_id: Some(task),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!(["echo"]),
        model: None,
        task_text: "look into it".into(),
    }
}

/// A run parked on a fresh approval: (run, task, approval).
async fn parked(w: &World) -> (Uuid, Uuid, Uuid) {
    parked_for(w, w.user).await
}

async fn parked_for(w: &World, user: Uuid) -> (Uuid, Uuid, Uuid) {
    let owner = Uuid::new_v4();
    let t = task(w, user).await;
    let run = agent_run::insert(&w.pool, &new_run(w, user, t), owner, LEASE, None)
        .await
        .unwrap();
    agent_run::claim_pending(&w.pool, 10, owner, LEASE)
        .await
        .unwrap();
    let a = Uuid::new_v4();
    let content = json!([{"type": "text", "text": "m"}]);
    let rows: Vec<(&str, &Value, Option<i32>)> = vec![("assistant", &content, Some(3))];
    let counts = RunCounts {
        iterations: 1,
        tool_calls: 1,
        model_calls: 1,
        input_tokens: 1,
        output_tokens: 1,
    };
    let call = json!({"approval_id": a.to_string(), "tool_use_id": "tu-9", "tool": "mail__send", "canonical_args": "{}",
                      "arguments_sha256": DIGEST, "reasons": [{"kind": "approval_tools"}], "rewritten_by": null});
    let mut r = req_for(w, user, a, "bg-turn");
    r.source = json!({"kind": "agent", "profile": "general"});
    let p = agent_run::park_run(
        &w.pool,
        run,
        owner,
        0,
        1,
        &rows,
        &counts,
        r,
        None,
        call,
        10,
        &|_, _| false,
        &kubeclaw_store::approval_request::CapabilityParkLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(p, Park::Parked);
    (run, t, a)
}

async fn past_due(w: &World, a: Uuid) {
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(a)
    .execute(&w.pool)
    .await
    .unwrap();
}

// ---- migration ----

#[tokio::test]
async fn the_new_column_and_index_exist_and_old_rows_are_null() {
    let (pool, _g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    let mut m = sqlx::migrate!("./migrations");
    m.migrations = m
        .migrations
        .iter()
        .filter(|x| x.version <= 115)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    m.run(&pool).await.unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, \
         arguments_sha256, expires_at) VALUES ($1, $2, 't', 'c1', 'room', 'x', '{}', '[]', 'ab', now() + interval '1 minute')",
    )
    .bind(id)
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let subject: Option<String> =
        sqlx::query_scalar("SELECT owner_subject FROM approval_request WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(subject, None);
    let idx: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'approval_request_live_code_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(idx, 1);
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_event")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(events, 0, "the migration backfills nothing");
    assert_eq!(approval_event::head(&pool).await.unwrap(), 0);
}

// ---- insert ----

#[tokio::test]
async fn an_insert_writes_one_created_event_at_commit_and_none_on_rollback() {
    let w = world().await;
    let mut l = listener(&w.pool).await;
    let rolled = Uuid::new_v4();
    let mut tx = w.pool.begin().await.unwrap();
    ar::insert_in(&mut tx, &req(&w, rolled, "t"), None, false, None)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(events_of(&w.pool, rolled).await.is_empty());
    assert!(drain(&w.pool, &mut l).await.is_empty());

    let id = live(&w, "t").await;
    assert_eq!(events_of(&w.pool, id).await.len(), 1);
    assert_eq!(events_of(&w.pool, id).await[0].1, "created");
    assert_eq!(drain(&w.pool, &mut l).await, vec![id.to_string()]);
    let rows = approval_event::read_after(&w.pool, 0, None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, EventKind::Created);
    assert_eq!(rows[0].state, "pending");
}

// ---- every writer ----

#[tokio::test]
async fn every_state_leaving_writer_writes_one_event_and_one_notify() {
    let w = world().await;
    let mut l = listener(&w.pool).await;
    let pool = &w.pool;
    let mut cases: Vec<(&str, Uuid)> = Vec::new();

    // 1. RESOLVE_SQL (resolve_with_audit)
    let a = live(&w, "t").await;
    assert!(
        ar::resolve_with_audit(pool, a, "approved", "api", &audit(&w))
            .await
            .unwrap()
    );
    cases.push(("resolve_with_audit", a));
    // 1b. resolve_row shares the statement
    let a = live(&w, "t").await;
    assert!(ar::resolve_row(pool, a, "denied", "channel").await.unwrap());
    cases.push(("resolve_row", a));
    // 2. resolve_stale
    let a = live(&w, "t").await;
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '5 minutes' WHERE id = $1",
    )
    .bind(a)
    .execute(pool)
    .await
    .unwrap();
    assert!(ar::resolve_stale(pool, a, Duration::from_secs(60))
        .await
        .unwrap());
    cases.push(("resolve_stale", a));
    // 3. cancel_pending_for_dead_owners (stale clause)
    let a = live(&w, "t").await;
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '5 minutes' WHERE id = $1",
    )
    .bind(a)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        ar::cancel_pending_for_dead_owners(pool, &[], ar::STALE_PENDING_AFTER)
            .await
            .unwrap(),
        1
    );
    cases.push(("cancel_pending_for_dead_owners", a));
    // 4. cancel_pending_for_turn
    let a = live(&w, "turn-x").await;
    assert_eq!(
        ar::cancel_pending_for_turn(pool, "turn-x").await.unwrap(),
        1
    );
    cases.push(("cancel_pending_for_turn", a));
    // 5. decide_parked
    let (_r, _t, a) = parked(&w).await;
    ar::decide_parked(
        pool,
        a,
        ParkedDecision::Approve,
        Decider::Owner(w.user),
        DIGEST,
        "api",
        "api",
    )
    .await
    .unwrap();
    cases.push(("decide_parked", a));
    // 6. expire_parked, linked and due: expired
    let (_r, _t, a) = parked(&w).await;
    past_due(&w, a).await;
    assert_eq!(ar::expire_parked(pool, 10).await.unwrap(), 1);
    cases.push(("expire_parked (expired)", a));
    // 7. expire_parked, orphan (run no longer waiting): cancelled
    let (run, _t, a) = parked(&w).await;
    sqlx::query("UPDATE agent_run SET status = 'pending' WHERE id = $1")
        .bind(run)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(ar::expire_parked(pool, 10).await.unwrap(), 1);
    cases.push(("expire_parked (orphan)", a));
    // 8. agent_run finish_pending_of_ended_tasks
    let (_r, t, a) = parked(&w).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1")
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
    // the run is `waiting`; the sweep picks `waiting` runs of ended tasks
    agent_run::finish_pending_of_ended_tasks(pool)
        .await
        .unwrap();
    cases.push(("finish_pending_of_ended_tasks", a));
    // 9. principal erase (a second user, so the first conversation stays for case 10)
    let bob = insert_user(pool, "bob", None, "active").await;
    let (_r, _t, a) = parked_for(&w, bob).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(bob)
        .execute(pool)
        .await
        .unwrap();
    let op = insert_user(pool, "op", None, "active").await;
    kubeclaw_store::principal_erase::erase_principal_rows(pool, bob, PrincipalId(op), "admin")
        .await
        .unwrap();
    cases.push(("principal_erase", a));
    // 10. conversation erase
    let (_r, _t, a) = parked(&w).await;
    kubeclaw_store::conversation::erase(pool, "c1", "room")
        .await
        .unwrap()
        .expect("erased");
    cases.push(("conversation erase", a));

    let mut notified = drain(&w.pool, &mut l).await;
    for (name, id) in &cases {
        assert_eq!(
            resolved_count(pool, *id).await,
            1,
            "{name}: one resolved event"
        );
        let n = notified.iter().filter(|p| **p == id.to_string()).count();
        // a parked row also notifies once for its `created` event
        let expected = 1 + events_of(pool, *id)
            .await
            .iter()
            .filter(|e| e.1 == "created")
            .count();
        assert_eq!(n, expected, "{name}: one notify per event");
    }
    notified.clear();

    // writes that leave `pending` alone write nothing
    let a = live(&w, "t").await;
    drain(&w.pool, &mut l).await;
    sqlx::query("UPDATE approval_request SET state = 'pending' WHERE id = $1")
        .bind(a)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET channel_code_hash = NULL WHERE id = $1")
        .bind(a)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approval_request SET decided_at = now() WHERE id = $1")
        .bind(a)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(events_of(pool, a).await.len(), 1, "only the created event");
    assert!(drain(&w.pool, &mut l).await.is_empty());
    // and a second leaving update of a resolved row writes no second event
    assert!(ar::resolve_row(pool, a, "denied", "channel").await.unwrap());
    sqlx::query("UPDATE approval_request SET state = 'expired' WHERE id = $1")
        .bind(a)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(resolved_count(pool, a).await, 1);
}

#[tokio::test]
async fn a_bulk_cancel_writes_one_event_per_row_in_id_order() {
    let w = world().await;
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(live(&w, "bulk").await);
    }
    let before = approval_event::head(&w.pool).await.unwrap();
    assert_eq!(
        ar::cancel_pending_for_turn(&w.pool, "bulk").await.unwrap(),
        4
    );
    let rows = approval_event::read_after(&w.pool, before, None, 100)
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows
        .iter()
        .all(|r| r.kind == EventKind::Resolved && r.state == "cancelled"));
    let got: Vec<i64> = rows.iter().map(|r| r.id).collect();
    assert_eq!(got, (before + 1..=before + 4).collect::<Vec<_>>());
    let mut seen: Vec<Uuid> = rows.iter().map(|r| r.approval_id).collect();
    seen.sort();
    ids.sort();
    assert_eq!(seen, ids);
}

// ---- the global lock ----

async fn blocked_on_the_lock(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        > 0
}

async fn wait_blocked(pool: &PgPool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !blocked_on_the_lock(pool).await {
        assert!(Instant::now() < deadline, "no writer blocked on the lock");
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn event_ids_equal_commit_order_for_two_writers() {
    let w = world().await;
    let a = live(&w, "t").await;
    let b = live(&w, "t").await;
    let head = approval_event::head(&w.pool).await.unwrap();

    let mut t1 = w.pool.begin().await.unwrap();
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api', decided_at = now() WHERE id = $1")
        .bind(a)
        .execute(&mut *t1)
        .await
        .unwrap();
    // fires the deferred trigger now: T1 holds the global lock until it commits
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *t1)
        .await
        .unwrap();

    let mut t2 = w.pool.begin().await.unwrap();
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api', decided_at = now() WHERE id = $1")
        .bind(b)
        .execute(&mut *t2)
        .await
        .unwrap();
    let c2 = tokio::spawn(async move { t2.commit().await });
    wait_blocked(&w.pool).await;
    // neither is visible, and T2 cannot take an id before T1 commits
    assert!(approval_event::read_after(&w.pool, head, None, 10)
        .await
        .unwrap()
        .is_empty());
    t1.commit().await.unwrap();
    c2.await.unwrap().unwrap();

    let rows = approval_event::read_after(&w.pool, head, None, 10)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|r| r.approval_id).collect::<Vec<_>>(),
        vec![a, b],
        "ids follow commit order"
    );
    assert_eq!(rows[1].id, rows[0].id + 1);
}

#[tokio::test]
async fn a_park_transaction_does_not_hold_the_global_lock_before_commit() {
    let w = world().await;
    let mut park = w.pool.begin().await.unwrap();
    let parked_id = Uuid::new_v4();
    ar::insert_in(&mut park, &req(&w, parked_id, "park"), None, false, None)
        .await
        .unwrap();
    for _ in 0..3 {
        sqlx::query("SELECT 1").execute(&mut *park).await.unwrap();
    }
    // another writer commits meanwhile: it would fail with a lock timeout if the park transaction held the lock
    let other = live(&w, "t").await;
    assert!(ar::resolve_row(&w.pool, other, "denied", "channel")
        .await
        .unwrap());
    park.commit().await.unwrap();
    let later = events_of(&w.pool, parked_id).await;
    let earlier = events_of(&w.pool, other).await;
    assert_eq!(later.len(), 1);
    assert!(later[0].0 > earlier.last().unwrap().0);
}

#[tokio::test]
async fn a_lock_timeout_aborts_the_whole_write() {
    let w = world().await;
    let a = live(&w, "t").await;
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('approval_event', 0))")
        .execute(&mut *holder)
        .await
        .unwrap();
    let err = ar::resolve_row(&w.pool, a, "denied", "channel")
        .await
        .expect_err("the commit times out on the lock");
    let code = err
        .downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("55P03"));
    holder.rollback().await.unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(a)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(state, "pending");
    assert_eq!(resolved_count(&w.pool, a).await, 0);
}

#[tokio::test]
async fn the_event_payload_has_only_state_resolution_and_decided_at() {
    let w = world().await;
    let a = live(&w, "t").await;
    assert!(ar::resolve_row(&w.pool, a, "approved", "api")
        .await
        .unwrap());
    let payloads: Vec<Value> =
        sqlx::query_scalar("SELECT payload FROM approval_event WHERE approval_id = $1 ORDER BY id")
            .bind(a)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(payloads.len(), 2);
    for p in &payloads {
        let mut keys: Vec<&str> = p.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(keys, ["decided_at", "resolution", "state"]);
    }
    assert_eq!(payloads[1]["state"], "approved");
    assert_eq!(payloads[1]["resolution"], "api");
    assert!(payloads[1]["decided_at"].is_string());
}

#[tokio::test]
async fn head_waits_for_an_in_flight_commit_and_returns_a_visible_id() {
    let w = world().await;
    let a = live(&w, "t").await;
    let mut t1 = w.pool.begin().await.unwrap();
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api', decided_at = now() WHERE id = $1")
        .bind(a)
        .execute(&mut *t1)
        .await
        .unwrap();
    // fires the deferred trigger: T1 has taken its id and holds the lock until commit
    sqlx::query("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *t1)
        .await
        .unwrap();
    let pool = w.pool.clone();
    let h = tokio::spawn(async move { approval_event::head(&pool).await });
    wait_blocked(&w.pool).await;
    t1.commit().await.unwrap();
    let head = h.await.unwrap().unwrap();
    let rows = approval_event::read_after(&w.pool, head - 1, None, 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "the head's own event is visible");
    assert_eq!(rows[0].id, head);
    assert_eq!(rows[0].approval_id, a);
}
