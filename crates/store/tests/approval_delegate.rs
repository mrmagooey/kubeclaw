//! Migration 0103 and the delegate decider (docs/specs/2026-12-05-v2-delegated-access.md D9, D10): a delegate approves or denies a parked
//! request of the owner, the grant is re-checked inside the write, and the row records who decided and under which grant.

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::access_grant::{self, CreateOutcome, NewGrant, Scope};
use kubeclaw_store::agent_run::{self, NewRun, Park, RunCounts, RunStatus, StartedBy};
use kubeclaw_store::approval_request::{
    self as ar, ApprovalAudit, DecideOutcome, Decider, DelegateDecision, NewApproval,
    NewParkedApproval, ParkedDecision,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const LEASE: std::time::Duration = std::time::Duration::from_secs(60);
const DIGEST: &str = "abababababababababababababababababababababababababababababababab";

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: Uuid,
    bob: Uuid,
    op: Uuid,
    conv: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    let op = insert_user(&pool, "op", None, "active").await;
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', 'room') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    World {
        pool,
        _g: g,
        alice,
        bob,
        op,
        conv,
    }
}

async fn grant(w: &World, scopes: &[Scope]) -> Uuid {
    let new = NewGrant {
        delegate_id: w.bob,
        target_id: w.alice,
        scopes: scopes.to_vec(),
        granted_by: w.op,
        reason: "team lead".into(),
        expires_at: Some(Utc::now() + Dur::hours(1)),
    };
    match access_grant::create(&w.pool, &new).await.unwrap() {
        CreateOutcome::Created(g) => g.id,
        other => panic!("{other:?}"),
    }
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
        principal: w.alice,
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

fn request(w: &World, id: Uuid) -> NewParkedApproval {
    NewParkedApproval {
        id,
        principal: w.alice,
        turn_id: "bg-turn".into(),
        channel_instance: "c1".into(),
        conversation_ref: "room".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability", "capability": "mail"}),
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

/// A run of alice parked on a fresh pending request: (run, approval).
async fn parked(w: &World) -> (Uuid, Uuid) {
    let task = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(task)
    .bind(format!("agent:{task}"))
    .bind(w.alice)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    let owner = Uuid::new_v4();
    let run = agent_run::insert(&w.pool, &new_run(w, task), owner, LEASE, None)
        .await
        .unwrap();
    agent_run::claim_pending(&w.pool, 10, owner, LEASE)
        .await
        .unwrap();
    let a = Uuid::new_v4();
    let counts = RunCounts {
        iterations: 1,
        tool_calls: 1,
        model_calls: 1,
        input_tokens: 10,
        output_tokens: 5,
    };
    let call: Value = json!({"approval_id": a.to_string(), "tool_use_id": "tu-9", "tool": "mail__send", "canonical_args": "{\"to\":\"x\"}",
        "arguments_sha256": DIGEST, "reasons": [{"kind": "approval_tools"}], "rewritten_by": null});
    let p = agent_run::park_run(
        &w.pool,
        run,
        owner,
        0,
        1,
        &[],
        &counts,
        request(w, a),
        None,
        call,
        10,
        &|_, _| false,
        &kubeclaw_store::approval_request::CapabilityParkLimits::default(),
    )
    .await
    .unwrap();
    assert_eq!(p, Park::Parked);
    (run, a)
}

fn via(w: &World) -> String {
    format!("delegate:{}", w.bob)
}

async fn decide(w: &World, a: Uuid, d: ParkedDecision, g: Uuid, digest: &str) -> DecideOutcome {
    let by = Decider::Delegate {
        delegate: w.bob,
        grant_id: g,
    };
    ar::decide_parked(&w.pool, a, d, by, digest, "delegate", &via(w))
        .await
        .unwrap()
}

async fn stored(w: &World, a: Uuid) -> (String, Option<String>, Option<Uuid>, Option<Uuid>) {
    sqlx::query_as("SELECT state, resolution, decided_by_delegate, decided_grant_id FROM approval_request WHERE id = $1")
        .bind(a)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_delegate_approves_and_denies_parked_requests_and_the_row_records_who_and_under_which_grant(
) {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    for (d, want) in [
        (ParkedDecision::Approve, "approved"),
        (ParkedDecision::Deny, "denied"),
    ] {
        let (run, a) = parked(&w).await;
        let out = decide(&w, a, d, g, DIGEST).await;
        assert_eq!(
            out,
            DecideOutcome::Decided {
                agent_run_id: run,
                state: want
            }
        );
        assert_eq!(
            stored(&w, a).await,
            (want.into(), Some("delegate".into()), Some(w.bob), Some(g))
        );
        // decided once
        assert_eq!(decide(&w, a, d, g, DIGEST).await, DecideOutcome::NotFound);
        let (status,): (String,) = sqlx::query_as("SELECT status FROM agent_run WHERE id = $1")
            .bind(run)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(
            status, "pending",
            "the run resumes exactly as after an owner decision"
        );
    }
    let rows: Vec<(Uuid, String, Option<String>)> =
        sqlx::query_as("SELECT principal, reason, via FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY reason")
            .fetch_all(&w.pool)
            .await
            .map(|v: Vec<(Uuid, String, Option<String>)>| v)
            .unwrap();
    assert_eq!(
        rows,
        vec![
            (w.alice, "approved".into(), Some(via(&w))),
            (w.alice, "denied".into(), Some(via(&w)))
        ],
        "the audit principal is the owner"
    );
}

#[tokio::test]
async fn the_read_model_carries_the_deciding_delegates_username() {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let (_run, a) = parked(&w).await;
    decide(&w, a, ParkedDecision::Approve, g, DIGEST).await;
    let row = ar::get(&w.pool, a).await.unwrap().unwrap();
    assert_eq!(row.resolution.as_deref(), Some("delegate"));
    assert_eq!(
        (row.decided_by_delegate, row.decided_by_username.as_deref()),
        (Some(w.bob), Some("bob"))
    );
}

#[tokio::test]
async fn the_grant_is_rechecked_inside_the_write() {
    let w = world().await;
    let read_only = grant(&w, &[Scope::ApprovalsRead]).await;
    let (_run, a) = parked(&w).await;
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, read_only, DIGEST).await,
        DecideOutcome::NotFound,
        "approvals_read cannot decide"
    );
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, Uuid::new_v4(), DIGEST).await,
        DecideOutcome::NotFound,
        "unknown grant"
    );
    access_grant::revoke(&w.pool, read_only, w.op)
        .await
        .unwrap();
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, g, "00").await,
        DecideOutcome::Mismatch,
        "wrong digest with a good grant"
    );
    access_grant::revoke(&w.pool, g, w.op).await.unwrap();
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, g, DIGEST).await,
        DecideOutcome::NotFound,
        "revoked between check and write"
    );
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, g, "00").await,
        DecideOutcome::NotFound,
        "no mismatch hint without a grant"
    );
    assert_eq!(stored(&w, a).await.0, "pending");
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'approval:mail__send'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(n, 0, "a refused decision leaves no audit row");
}

#[tokio::test]
async fn a_grant_on_another_target_cannot_decide() {
    let w = world().await;
    let carol = insert_user(&w.pool, "carol", None, "active").await;
    let new = NewGrant {
        delegate_id: w.bob,
        target_id: carol,
        scopes: vec![Scope::ApprovalsDecide],
        granted_by: w.op,
        reason: "r".into(),
        expires_at: None,
    };
    let CreateOutcome::Created(other) = access_grant::create(&w.pool, &new).await.unwrap() else {
        panic!()
    };
    let (_run, a) = parked(&w).await;
    assert_eq!(
        decide(&w, a, ParkedDecision::Deny, other.id, DIGEST).await,
        DecideOutcome::NotFound
    );
}

#[tokio::test]
async fn the_check_constraint_accepts_delegate_and_nothing_new() {
    let w = world().await;
    let (_run, a) = parked(&w).await;
    let bad = sqlx::query("UPDATE approval_request SET resolution = 'bogus' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await;
    assert!(bad.is_err());
    sqlx::query("UPDATE approval_request SET resolution = 'delegate' WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_foreground_resolution_records_the_delegate_and_the_grant() {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &NewApproval {
            id,
            principal: w.alice,
            turn_id: "t".into(),
            channel_instance: "c1".into(),
            conversation_ref: "room".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "registry"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: DIGEST.into(),
            rationale: None,
            expires_at: Utc::now() + Dur::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    let v = via(&w);
    let audit = ApprovalAudit {
        principal: w.alice,
        qualified_tool: "mail__send",
        reason: "approved",
        turn_id: "t",
        via: &v,
        rationale: None,
        agent_run: None,
    };
    let by = DelegateDecision {
        delegate: w.bob,
        grant_id: g,
    };
    assert!(
        ar::resolve_with_audit_by(&w.pool, id, "approved", "delegate", &audit, Some(by), None)
            .await
            .unwrap()
    );
    assert_eq!(
        stored(&w, id).await,
        (
            "approved".into(),
            Some("delegate".into()),
            Some(w.bob),
            Some(g)
        )
    );
    assert!(
        !ar::resolve_with_audit_by(&w.pool, id, "denied", "delegate", &audit, Some(by), None)
            .await
            .unwrap(),
        "not pending any more"
    );
}

#[tokio::test]
async fn the_resolved_notice_never_names_the_delegate() {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let (_run, a) = parked(&w).await;
    sqlx::query("UPDATE approval_request SET announced_at = now() WHERE id = $1")
        .bind(a)
        .execute(&w.pool)
        .await
        .unwrap();
    decide(&w, a, ParkedDecision::Deny, g, DIGEST).await;
    let text: String = sqlx::query_scalar(
        "SELECT text FROM approval_notice WHERE approval_id = $1 AND kind = 'resolved'",
    )
    .bind(a)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        text,
        "kubeclaw: The request to call `mail__send` was denied (by an approver)."
    );
    assert!(!text.contains("bob"), "no username in a stored notice");
}

#[tokio::test]
async fn erasing_the_delegate_clears_the_columns_and_keeps_the_resolution() {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let (_run, a) = parked(&w).await;
    decide(&w, a, ParkedDecision::Approve, g, DIGEST).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.bob)
        .execute(&w.pool)
        .await
        .unwrap();
    let counts = kubeclaw_store::principal_erase::erase_principal_rows(
        &w.pool,
        w.bob,
        kubeclaw_store::PrincipalId(w.op),
        "admin",
    )
    .await
    .unwrap();
    assert_eq!(counts.delegate_decisions_cleared, 1);
    assert_eq!(
        stored(&w, a).await,
        ("approved".into(), Some("delegate".into()), None, None)
    );
    let row = ar::get(&w.pool, a).await.unwrap().unwrap();
    assert!(row.decided_by_delegate.is_none() && row.decided_by_username.is_none());
}

#[tokio::test]
async fn the_argument_delivery_audit_writes_one_row_per_pair_even_concurrently() {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let a = Uuid::new_v4();
    let (r1, r2, r3) = tokio::join!(
        kubeclaw_store::audit::insert_delegate_argument_read(&w.pool, w.alice, w.bob, a, g),
        kubeclaw_store::audit::insert_delegate_argument_read(&w.pool, w.alice, w.bob, a, g),
        kubeclaw_store::audit::insert_delegate_argument_read(&w.pool, w.alice, w.bob, a, g),
    );
    let wrote = [r1.unwrap(), r2.unwrap(), r3.unwrap()]
        .iter()
        .filter(|b| **b)
        .count();
    assert_eq!(wrote, 1);
    assert!(
        !kubeclaw_store::audit::insert_delegate_argument_read(&w.pool, w.alice, w.bob, a, g)
            .await
            .unwrap()
    );
    // Another approval, or another delegate, is a new pair.
    assert!(kubeclaw_store::audit::insert_delegate_argument_read(
        &w.pool,
        w.alice,
        w.bob,
        Uuid::new_v4(),
        g
    )
    .await
    .unwrap());
    assert!(
        kubeclaw_store::audit::insert_delegate_argument_read(&w.pool, w.alice, w.op, a, g)
            .await
            .unwrap()
    );
    let rows: Vec<(Uuid, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT principal, verb, resource, verdict, reason, via FROM authz_audit WHERE resource = $1 AND via = $2",
    )
    .bind(format!("approval:{a}"))
    .bind(format!("delegate:{}", w.bob))
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let (p, verb, _res, verdict, reason, _via) = &rows[0];
    assert_eq!(
        (*p, verb.as_str(), verdict.as_str()),
        (w.alice, "read", "allow")
    );
    assert!(reason.contains(&g.to_string()));
}

#[tokio::test]
async fn the_row_only_fallback_keeps_the_delegate_and_the_grant() {
    let w = world().await;
    let g = grant(&w, &[Scope::ApprovalsDecide]).await;
    let id = Uuid::new_v4();
    let mut req = request(&w, id);
    req.source = json!({"kind": "registry"});
    ar::insert(&w.pool, &req).await.unwrap();
    let by = DelegateDecision {
        delegate: w.bob,
        grant_id: g,
    };
    assert!(
        ar::resolve_row_by(&w.pool, id, "denied", "delegate", Some(by))
            .await
            .unwrap()
    );
    assert_eq!(
        stored(&w, id).await,
        (
            "denied".into(),
            Some("delegate".into()),
            Some(w.bob),
            Some(g)
        )
    );
    assert!(
        !ar::resolve_row_by(&w.pool, id, "approved", "delegate", Some(by))
            .await
            .unwrap(),
        "not pending any more"
    );
}
