//! Migration 0080 and the parked approval notice outbox (docs/specs/2026-11-25-v2-parked-approval-notices.md A1, A2, A4, A11, A12).

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::agent_run::{self, NewRun, Park, RunCounts, RunStatus, StartedBy};
use kubeclaw_store::approval_notice::{self as an, Kind, ParkNotice};
use kubeclaw_store::approval_request::{
    self as ar, DecideOutcome, Decider, NewParkedApproval, ParkedDecision,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const LEASE: std::time::Duration = std::time::Duration::from_secs(60);
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";
const INSTANCES: &[&str] = &["c1"];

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
    World {
        pool,
        _g: g,
        user,
        conv,
    }
}

fn instances() -> Vec<String> {
    INSTANCES.iter().map(|s| s.to_string()).collect()
}

fn new_run(w: &World, task: Uuid) -> NewRun {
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
        principal: w.user,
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

async fn task(w: &World) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

fn counts() -> RunCounts {
    RunCounts {
        iterations: 1,
        tool_calls: 1,
        model_calls: 1,
        input_tokens: 10,
        output_tokens: 5,
    }
}

fn req(w: &World, id: Uuid) -> NewParkedApproval {
    NewParkedApproval {
        id,
        principal: w.user,
        turn_id: "bg-turn".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "agent", "profile": "general"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: DIGEST.into(),
        rationale: None,
        expires_at: Utc::now() + Dur::minutes(30),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

fn call(id: Uuid) -> Value {
    json!({"approval_id": id.to_string(), "tool_use_id": "tu-9", "tool": "mail__send", "canonical_args": "{}",
           "arguments_sha256": DIGEST, "reasons": [], "rewritten_by": null})
}

fn notice(code: &str, approve: bool) -> ParkNotice {
    ParkNotice {
        text: format!("kubeclaw: waiting; reply /deny {code}"),
        code_hash: format!("hash-{code}"),
        channel_approve: approve,
    }
}

async fn claimed(w: &World) -> (Uuid, Uuid, Uuid) {
    let owner = Uuid::new_v4();
    let t = task(w).await;
    let id = agent_run::insert(&w.pool, &new_run(w, t), owner, LEASE, None)
        .await
        .unwrap();
    agent_run::claim_pending(&w.pool, 10, owner, LEASE)
        .await
        .unwrap();
    (id, t, owner)
}

/// A run parked with a `created` notice carrying `code`: (run, task, approval).
async fn parked_with(w: &World, code: &str, approve: bool) -> (Uuid, Uuid, Uuid) {
    let (run, t, owner) = claimed(w).await;
    let a = Uuid::new_v4();
    let got = agent_run::park_run(
        &w.pool,
        run,
        owner,
        0,
        1,
        &[],
        &counts(),
        req(w, a),
        Some(notice(code, approve)),
        call(a),
        10,
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Parked);
    (run, t, a)
}

/// (approval id, kind, text) of every notice, oldest first.
async fn notices(w: &World) -> Vec<(Uuid, String, String)> {
    sqlx::query_as("SELECT approval_id, kind, text FROM approval_notice ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

async fn kinds(w: &World, a: Uuid) -> Vec<String> {
    notices(w)
        .await
        .into_iter()
        .filter(|n| n.0 == a)
        .map(|n| n.1)
        .collect()
}

/// The worker's delivery: claim the oldest deliverable notice and commit.
async fn deliver(w: &World) -> an::Notice {
    let mut tx = w.pool.begin().await.unwrap();
    let n = an::claim_next(&mut tx, &instances())
        .await
        .unwrap()
        .expect("a deliverable notice");
    an::commit_delivered(tx, &n).await.unwrap();
    n
}

async fn announced(w: &World, a: Uuid) -> bool {
    sqlx::query_scalar("SELECT announced_at IS NOT NULL FROM approval_request WHERE id = $1")
        .bind(a)
        .fetch_one(&w.pool)
        .await
        .unwrap()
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

async fn code_hash(w: &World, a: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT channel_code_hash FROM approval_request WHERE id = $1")
        .bind(a)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// True when another connection can lock the request row without waiting.
async fn lockable(w: &World, a: Uuid) -> bool {
    let mut c = w.pool.acquire().await.unwrap();
    let mut t = sqlx::Connection::begin(&mut *c).await.unwrap();
    let r = sqlx::query("SELECT id FROM approval_request WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(a)
        .fetch_optional(&mut *t)
        .await;
    t.rollback().await.unwrap();
    r.is_ok()
}

/// The resolution paths of A2 that leave a request resolved (the erase paths are tested apart).
#[derive(Debug, Clone, Copy)]
enum Path {
    OwnerApi,
    OperatorDeny,
    Channel,
    Expiry,
    OrphanCancel,
    TaskEnd,
}

/// Resolves `a` by `path`; returns the text the `resolved` notice must have (`None`: none is written).
async fn resolve(w: &World, path: Path, run: Uuid, task: Uuid, a: Uuid) -> Option<&'static str> {
    let decide = |d, who, res: &'static str| {
        let (pool, digest) = (w.pool.clone(), DIGEST);
        async move {
            let got = ar::decide_parked(&pool, a, d, who, digest, res, "via")
                .await
                .unwrap();
            assert!(matches!(got, DecideOutcome::Decided { .. }), "{got:?}");
        }
    };
    match path {
        Path::OwnerApi => {
            decide(ParkedDecision::Approve, Decider::Owner(w.user), "api").await;
            Some("kubeclaw: The request to call `mail__send` was approved (in the approval UI).")
        }
        Path::OperatorDeny => {
            decide(ParkedDecision::Deny, Decider::Operator, "admin").await;
            Some("kubeclaw: The request to call `mail__send` was denied (by an operator).")
        }
        Path::Channel => {
            decide(ParkedDecision::Deny, Decider::Owner(w.user), "channel").await;
            None
        }
        Path::Expiry => {
            past_due(w, a).await;
            assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 1);
            Some("kubeclaw: The request to call `mail__send` was expired (on expiry).")
        }
        Path::OrphanCancel => {
            sqlx::query(
                "UPDATE agent_run SET status = 'cancelled', parked_call = NULL WHERE id = $1",
            )
            .bind(run)
            .execute(&w.pool)
            .await
            .unwrap();
            assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 1);
            Some("kubeclaw: The request to call `mail__send` was cancelled (because the task ended).")
        }
        Path::TaskEnd => {
            sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(task).execute(&w.pool).await.unwrap();
            agent_run::finish_pending_of_ended_tasks(&w.pool)
                .await
                .unwrap();
            Some("kubeclaw: The request to call `mail__send` was cancelled (because the task ended).")
        }
    }
}

const PATHS: [Path; 6] = [
    Path::OwnerApi,
    Path::OperatorDeny,
    Path::Channel,
    Path::Expiry,
    Path::OrphanCancel,
    Path::TaskEnd,
];

#[tokio::test]
async fn park_writes_the_notice_the_hash_and_the_approve_flag() {
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", true).await;
    let (_r2, _t2, b) = parked_with(&w, "BBB222", false).await;
    let rows: Vec<(Uuid, Option<String>, bool, bool)> = sqlx::query_as(
        "SELECT id, channel_code_hash, channel_approve, announced_at IS NOT NULL FROM approval_request ORDER BY created_at, id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    let find = |id| rows.iter().find(|r| r.0 == id).unwrap().clone();
    assert_eq!(
        (find(a).1.as_deref(), find(a).2, find(a).3),
        (Some("hash-AAA111"), true, false)
    );
    assert_eq!(
        (find(b).1.as_deref(), find(b).2, find(b).3),
        (Some("hash-BBB222"), false, false)
    );
    let n = notices(&w).await;
    assert_eq!(n.len(), 2);
    let na = n.iter().find(|x| x.0 == a).unwrap();
    assert_eq!(
        (na.1.as_str(), na.2.as_str()),
        ("created", "kubeclaw: waiting; reply /deny AAA111")
    );
    // The view source reports `announced` (false until delivery).
    assert!(!ar::get(&w.pool, a).await.unwrap().unwrap().announced);
    // No notice: no hash, no notice row.
    let (run, _t, owner) = claimed(&w).await;
    let c = Uuid::new_v4();
    assert_eq!(
        agent_run::park_run(
            &w.pool,
            run,
            owner,
            0,
            1,
            &[],
            &counts(),
            req(&w, c),
            None,
            call(c),
            10
        )
        .await
        .unwrap(),
        Park::Parked
    );
    assert!(kinds(&w, c).await.is_empty());
}

#[tokio::test]
async fn before_delivery_every_path_deletes_the_created_notice_and_writes_no_resolved() {
    for path in PATHS {
        let w = world().await;
        let (run, t, a) = parked_with(&w, "AAA111", false).await;
        assert_eq!(kinds(&w, a).await, ["created"], "{path:?}");
        assert!(
            code_hash(&w, a).await.is_some(),
            "{path:?}: pending keeps the hash"
        );
        resolve(&w, path, run, t, a).await;
        assert_eq!(
            code_hash(&w, a).await,
            None,
            "{path:?}: no hash at rest once resolved"
        );
        assert!(
            notices(&w).await.is_empty(),
            "{path:?}: nobody saw the prompt, so nothing follows"
        );
        assert!(!announced(&w, a).await);
    }
}

#[tokio::test]
async fn after_delivery_every_path_writes_exactly_one_resolved_and_a_channel_decision_none() {
    for path in PATHS {
        let w = world().await;
        let (run, t, a) = parked_with(&w, "AAA111", false).await;
        let n = deliver(&w).await;
        assert_eq!((n.kind, n.approval_id), (Kind::Created, a));
        assert!(announced(&w, a).await, "{path:?}");
        assert!(ar::get(&w.pool, a).await.unwrap().unwrap().announced);
        assert!(notices(&w).await.is_empty(), "delivery deletes the notice");
        let want = resolve(&w, path, run, t, a).await;
        assert_eq!(
            code_hash(&w, a).await,
            None,
            "{path:?}: no hash at rest once resolved"
        );
        let got = notices(&w).await;
        match want {
            Some(text) => assert_eq!(
                got,
                vec![(a, "resolved".to_string(), text.to_string())],
                "{path:?}"
            ),
            None => assert!(
                got.is_empty(),
                "{path:?}: a channel decision writes no follow-up"
            ),
        }
    }
}

#[tokio::test]
async fn erase_deletes_every_notice_writes_no_resolved_and_reports_counts() {
    // Conversation erase: one undelivered created, one delivered-then-pending (no notice left), one resolved row.
    let w = world().await;
    let (_r1, _t1, _a1) = parked_with(&w, "AAA111", false).await; // created, undelivered
    let (_r2, _t2, a2) = parked_with(&w, "BBB222", false).await;
    let (r3, t3, a3) = parked_with(&w, "CCC333", false).await;
    deliver(&w).await; // a1 delivered, its created row gone
    deliver(&w).await; // a2
    deliver(&w).await; // a3
    resolve(&w, Path::OwnerApi, r3, t3, a3).await; // a3: a resolved row queued
    assert_eq!(kinds(&w, a3).await, ["resolved"]);
    // a fourth request keeps an undelivered created row
    let (_r4, _t4, a4) = parked_with(&w, "DDD444", false).await;
    assert_eq!(notices(&w).await.len(), 2);
    let counts = kubeclaw_store::conversation::erase(&w.pool, "c1", "room")
        .await
        .unwrap()
        .expect("erased");
    assert_eq!(counts.approval_notices, 2);
    assert_eq!(
        code_hash(&w, a2).await,
        None,
        "conversation erase clears the hash"
    );
    assert!(notices(&w).await.is_empty(), "no created, no resolved");
    assert_eq!(
        ar::get(&w.pool, a2).await.unwrap().unwrap().state,
        "cancelled"
    );
    assert!(kinds(&w, a4).await.is_empty());

    // Principal erase.
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
    let (r2, t2, a2) = parked_with(&w, "BBB222", false).await;
    deliver(&w).await;
    deliver(&w).await;
    resolve(&w, Path::OwnerApi, r2, t2, a2).await;
    let (_r3, _t3, _a3) = parked_with(&w, "CCC333", false).await;
    assert_eq!(notices(&w).await.len(), 2);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.user)
        .execute(&w.pool)
        .await
        .unwrap();
    let admin = insert_user(&w.pool, "admin", None, "active").await;
    let c = kubeclaw_store::principal_erase::erase_principal_rows(
        &w.pool,
        w.user,
        kubeclaw_store::PrincipalId(admin),
        "admin",
    )
    .await
    .unwrap();
    assert_eq!(c.approval_notices_removed, 2);
    assert_eq!(
        code_hash(&w, a).await,
        None,
        "principal erase clears the hash"
    );
    assert!(notices(&w).await.is_empty());
    assert_eq!(
        ar::get(&w.pool, a).await.unwrap().unwrap().state,
        "cancelled"
    );
}

#[tokio::test]
async fn find_parked_by_code_needs_instance_conversation_principal_pending_and_unexpired() {
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", true).await;
    let other = insert_user(&w.pool, "bob", None, "active").await;
    let find = |hash: &'static str, inst: &'static str, conv: &'static str, who: Uuid| {
        let pool = w.pool.clone();
        async move {
            an::find_parked_by_code(&pool, hash, inst, conv, who)
                .await
                .unwrap()
        }
    };
    let hit = find("hash-AAA111", "c1", "room", w.user)
        .await
        .expect("match");
    assert_eq!(
        (hit.id, hit.arguments_sha256.as_str(), hit.channel_approve),
        (a, DIGEST, true)
    );
    assert!(
        find("hash-AAA112", "c1", "room", w.user).await.is_none(),
        "wrong code"
    );
    assert!(
        find("hash-AAA111", "c2", "room", w.user).await.is_none(),
        "wrong instance"
    );
    assert!(
        find("hash-AAA111", "c1", "other", w.user).await.is_none(),
        "wrong conversation"
    );
    assert!(
        find("hash-AAA111", "c1", "room", other).await.is_none(),
        "wrong principal"
    );
    past_due(&w, a).await;
    assert!(
        find("hash-AAA111", "c1", "room", w.user).await.is_none(),
        "expired"
    );
    sqlx::query("UPDATE approval_request SET expires_at = now() + interval '1 hour' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(find("hash-AAA111", "c1", "room", w.user).await.is_some());
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(
        find("hash-AAA111", "c1", "room", w.user).await.is_none(),
        "not pending"
    );
}

#[tokio::test]
async fn the_claim_skips_a_locked_request_and_rechecks_pending_and_expiry() {
    let w = world().await;
    let (_r1, _t1, a1) = parked_with(&w, "AAA111", false).await;
    let (_r2, _t2, a2) = parked_with(&w, "BBB222", false).await;
    // Another worker holds the oldest request: the claim goes to the next one.
    let mut other = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(a1)
        .fetch_one(&mut *other)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let n = an::claim_next(&mut tx, &instances())
        .await
        .unwrap()
        .expect("the second");
    assert_eq!(n.approval_id, a2);
    tx.rollback().await.unwrap();
    other.rollback().await.unwrap();
    // An instance without a session is not served.
    let mut tx = w.pool.begin().await.unwrap();
    assert!(an::claim_next(&mut tx, &["elsewhere".to_string()])
        .await
        .unwrap()
        .is_none());
    tx.rollback().await.unwrap();
    // A created notice of an expired (but not yet swept) request is not sent; a not-pending one neither.
    past_due(&w, a1).await;
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api' WHERE id = $1")
        .bind(a2)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert!(an::claim_next(&mut tx, &instances())
        .await
        .unwrap()
        .is_none());
    tx.rollback().await.unwrap();
    assert_eq!(notices(&w).await.len(), 2, "left for the resolvers");
}

#[tokio::test]
async fn commit_delivered_sets_announced_at_for_created_only_and_deletes() {
    let w = world().await;
    let (r, t, a) = parked_with(&w, "AAA111", false).await;
    let n = deliver(&w).await;
    assert_eq!(n.text, "kubeclaw: waiting; reply /deny AAA111");
    assert!(announced(&w, a).await && notices(&w).await.is_empty());
    resolve(&w, Path::OwnerApi, r, t, a).await;
    let n = deliver(&w).await;
    assert_eq!(n.kind, Kind::Resolved);
    assert!(notices(&w).await.is_empty());
    assert!(
        !format!("{n:?}").contains("approved"),
        "Debug redacts the text"
    );
}

async fn wait_for_lock_waiters(pool: &PgPool, n: i64) {
    for _ in 0..1000 {
        let got: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND pid <> pg_backend_pid()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if got >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("fewer than {n} backends ever blocked on a lock");
}

#[tokio::test]
async fn a_resolution_racing_a_held_claim_gives_a_delivered_prompt_plus_one_resolved() {
    // The worker holds the request lock while it sends; the owner's decision queues behind it (on the request row, after the run lock).
    for _ in 0..3 {
        let w = world().await;
        let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
        let mut tx = w.pool.begin().await.unwrap();
        let n = an::claim_next(&mut tx, &instances())
            .await
            .unwrap()
            .expect("claimed");
        let (pool, user) = (w.pool.clone(), w.user);
        let dec = tokio::spawn(async move {
            ar::decide_parked(
                &pool,
                a,
                ParkedDecision::Approve,
                Decider::Owner(user),
                DIGEST,
                "api",
                "api",
            )
            .await
            .unwrap()
        });
        wait_for_lock_waiters(&w.pool, 1).await;
        an::commit_delivered(tx, &n).await.unwrap(); // the prompt went out, then the decision proceeds
        assert!(matches!(dec.await.unwrap(), DecideOutcome::Decided { .. }));
        let got = notices(&w).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].0, got[0].1.as_str()), (a, "resolved"));
        assert!(announced(&w, a).await);
    }
}

#[tokio::test]
async fn a_resolution_that_wins_the_race_leaves_no_prompt_and_no_follow_up() {
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
    // The decision holds the locks first (an open transaction models the in-flight resolver); the worker skips the locked request.
    let mut res = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM approval_request WHERE id = $1 FOR UPDATE")
        .bind(a)
        .fetch_one(&mut *res)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    assert!(
        an::claim_next(&mut tx, &instances())
            .await
            .unwrap()
            .is_none(),
        "the locked request is skipped, never sent"
    );
    // While the skipped claim's transaction is still open, the resolver's next step (the notice row, after the request row) must not wait
    // on it: the worker locks the request first and so never holds a notice row of a request it could not lock.
    sqlx::query("SET LOCAL lock_timeout = '500ms'")
        .execute(&mut *res)
        .await
        .unwrap();
    let freed =
        sqlx::query("DELETE FROM approval_notice WHERE approval_id = $1 AND kind = 'created'")
            .bind(a)
            .execute(&mut *res)
            .await;
    assert!(
        freed.is_ok(),
        "the resolver was blocked on the worker's notice lock: {freed:?}"
    );
    tx.rollback().await.unwrap();
    res.rollback().await.unwrap();
    let got = ar::decide_parked(
        &w.pool,
        a,
        ParkedDecision::Deny,
        Decider::Owner(w.user),
        DIGEST,
        "api",
        "api",
    )
    .await
    .unwrap();
    assert!(matches!(got, DecideOutcome::Decided { .. }));
    let mut tx = w.pool.begin().await.unwrap();
    assert!(
        an::claim_next(&mut tx, &instances())
            .await
            .unwrap()
            .is_none(),
        "no stale prompt"
    );
    tx.rollback().await.unwrap();
    assert!(notices(&w).await.is_empty() && !announced(&w, a).await);
}

#[tokio::test]
async fn prune_removes_old_undelivered_resolved_rows_only() {
    let w = world().await;
    let (r, t, a) = parked_with(&w, "AAA111", false).await;
    deliver(&w).await;
    resolve(&w, Path::OwnerApi, r, t, a).await;
    let (_r2, _t2, b) = parked_with(&w, "BBB222", false).await; // an undelivered created row, also old
    sqlx::query("UPDATE approval_notice SET created_at = now() - interval '25 hours'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(an::prune(&w.pool).await.unwrap(), 1);
    assert_eq!(kinds(&w, a).await.len(), 0);
    assert_eq!(
        kinds(&w, b).await,
        ["created"],
        "a created row leaves with its request, not by age"
    );
    // A fresh resolved row stays.
    let (r3, t3, c) = parked_with(&w, "CCC333", false).await;
    sqlx::query("DELETE FROM approval_notice WHERE approval_id = $1")
        .bind(b)
        .execute(&w.pool)
        .await
        .unwrap();
    deliver(&w).await;
    resolve(&w, Path::OwnerApi, r3, t3, c).await;
    assert_eq!(an::prune(&w.pool).await.unwrap(), 0);
    assert_eq!(kinds(&w, c).await, ["resolved"]);
}

#[tokio::test]
async fn a_code_collision_in_the_same_conversation_writes_nothing_and_other_scopes_do_not_collide()
{
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
    let (run, t, owner) = claimed(&w).await;
    let b = Uuid::new_v4();
    let got = agent_run::park_run(
        &w.pool,
        run,
        owner,
        0,
        1,
        &[],
        &counts(),
        req(&w, b),
        Some(notice("AAA111", false)),
        call(b),
        10,
    )
    .await
    .unwrap();
    assert_eq!(got, Park::CodeCollision);
    assert!(ar::get(&w.pool, b).await.unwrap().is_none());
    assert_eq!(
        agent_run::get(&w.pool, run).await.unwrap().unwrap().status,
        "running",
        "the fence UPDATE did not run"
    );
    // A new code parks.
    let got = agent_run::park_run(
        &w.pool,
        run,
        owner,
        0,
        1,
        &[],
        &counts(),
        req(&w, b),
        Some(notice("EEE555", false)),
        call(b),
        10,
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Parked);
    // The same code once the first request is resolved is free,.
    sqlx::query("UPDATE approval_request SET state = 'denied', resolution = 'api' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    let (run3, _t3, owner3) = claimed(&w).await;
    let c = Uuid::new_v4();
    let got = agent_run::park_run(
        &w.pool,
        run3,
        owner3,
        0,
        1,
        &[],
        &counts(),
        req(&w, c),
        Some(notice("AAA111", false)),
        call(c),
        10,
    )
    .await
    .unwrap();
    assert_eq!(got, Park::Parked);
    let _ = t;
}

#[tokio::test]
async fn the_claim_never_locks_a_request_it_does_not_deliver() {
    let w = world().await;
    let (_r1, _t1, a1) = parked_with(&w, "AAA111", false).await;
    past_due(&w, a1).await;
    // Only an expired request: nothing to claim, and its row stays free for other connections while the claim transaction is open.
    let mut tx = w.pool.begin().await.unwrap();
    assert!(an::claim_next(&mut tx, &instances())
        .await
        .unwrap()
        .is_none());
    assert!(
        lockable(&w, a1).await,
        "expired request locked by a claim that returned None"
    );
    tx.rollback().await.unwrap();
    // A live one behind it is claimed (and locked); the expired one is still free.
    let (_r2, _t2, a2) = parked_with(&w, "BBB222", false).await;
    let mut tx = w.pool.begin().await.unwrap();
    let n = an::claim_next(&mut tx, &instances())
        .await
        .unwrap()
        .expect("live");
    assert_eq!(n.approval_id, a2);
    assert!(
        lockable(&w, a1).await,
        "expired request locked while another notice was claimed"
    );
    assert!(!lockable(&w, a2).await, "the claimed request is locked");
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn dead_created_heads_do_not_starve_live_notices() {
    let w = world().await;
    for i in 0..52 {
        let (_r, _t, a) = parked_with(&w, &format!("D{i:05}"), false).await;
        past_due(&w, a).await;
    }
    let (_r, _t, live) = parked_with(&w, "LIVE01", false).await;
    let mut tx = w.pool.begin().await.unwrap();
    let n = an::claim_next(&mut tx, &instances())
        .await
        .unwrap()
        .expect("the live notice");
    assert_eq!(n.approval_id, live);
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn resolve_stale_never_touches_a_parked_request() {
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
    past_due(&w, a).await;
    assert!(
        !ar::resolve_stale(&w.pool, a, std::time::Duration::from_secs(0))
            .await
            .unwrap()
    );
    assert_eq!(ar::get(&w.pool, a).await.unwrap().unwrap().state, "pending");
    assert_eq!(kinds(&w, a).await, ["created"]);
}

#[tokio::test]
async fn prune_also_removes_created_rows_of_requests_no_longer_pending() {
    // The state an older binary leaves after a rollback: a resolver that did not know the outbox left the `created` row behind.
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
    let (_r2, _t2, b) = parked_with(&w, "BBB222", false).await;
    sqlx::query("UPDATE approval_request SET state = 'expired' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(kinds(&w, a).await, ["created"]);
    assert_eq!(an::prune(&w.pool).await.unwrap(), 1);
    assert!(kinds(&w, a).await.is_empty());
    assert_eq!(kinds(&w, b).await, ["created"], "the pending request keeps its notice");
}

#[tokio::test]
async fn backlog_counts_present_notices_and_has_no_give_up_state() {
    let w = world().await;
    let b = an::backlog(&w.pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, None));
    parked_with(&w, "code-a", true).await;
    parked_with(&w, "code-b", true).await;
    let b = an::backlog(&w.pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (2, None));
    assert!(b.oldest_age_secs.unwrap() >= 0.0);
    deliver(&w).await;
    assert_eq!(an::backlog(&w.pool).await.unwrap().pending, 1);
}

#[tokio::test]
async fn backlog_skips_created_notices_of_requests_no_longer_pending() {
    // The claim query never takes a `created` notice whose request is not pending and unexpired; it is not undelivered work.
    let w = world().await;
    let (_r, _t, a) = parked_with(&w, "AAA111", false).await;
    parked_with(&w, "BBB222", false).await;
    assert_eq!(an::backlog(&w.pool).await.unwrap().pending, 2);
    sqlx::query("UPDATE approval_request SET state = 'expired' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(an::backlog(&w.pool).await.unwrap().pending, 1);
}
