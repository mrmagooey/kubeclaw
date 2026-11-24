//! Migration 0078 and the parked-run store (docs/specs/2026-11-24-v2-agent-run-approvals.md section 5, Store).

use chrono::{Duration as Dur, Utc};
use kubeclaw_store::agent_run::{self, Appended, NewRun, Park, RunCounts, RunStatus, StartedBy};
use kubeclaw_store::approval_request::{
    self as ar, DecideOutcome, Decider, NewParkedApproval, ParkedDecision,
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

fn new_run(w: &World, task: Uuid) -> NewRun {
    NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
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

/// A claimed (running) background run owned by `owner`; returns (run, task).
async fn claimed(w: &World, owner: Uuid) -> (Uuid, Uuid) {
    let t = task(w).await;
    let id = agent_run::insert(&w.pool, &new_run(w, t), owner, LEASE)
        .await
        .unwrap();
    let got = agent_run::claim_pending(&w.pool, 10, owner, LEASE)
        .await
        .unwrap();
    assert!(got.iter().any(|r| r.id == id));
    (id, t)
}

fn counts(n: i32) -> RunCounts {
    RunCounts {
        iterations: n,
        tool_calls: n,
        model_calls: n,
        input_tokens: i64::from(n) * 10,
        output_tokens: i64::from(n) * 5,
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
        rationale: Some("because".into()),
        expires_at: Utc::now() + Dur::minutes(30),
    }
}

fn call(id: Uuid) -> Value {
    json!({"approval_id": id.to_string(), "tool_use_id": "tu-9", "tool": "mail__send", "canonical_args": "{\"to\":\"bob\"}",
           "arguments_sha256": DIGEST, "reasons": [{"kind": "approval_tools"}], "rewritten_by": null})
}

async fn park_with(
    w: &World,
    run: Uuid,
    owner: Uuid,
    exec: i32,
    first: i32,
    n: usize,
    approval: Uuid,
) -> Park {
    let content: Vec<Value> = (0..n)
        .map(|i| json!([{"type": "text", "text": format!("m{i}")}]))
        .collect();
    let rows: Vec<(&str, &Value, Option<i32>)> =
        content.iter().map(|c| ("assistant", c, Some(3))).collect();
    agent_run::park_run(
        &w.pool,
        run,
        owner,
        exec,
        first,
        &rows,
        &counts(2),
        req(w, approval),
        call(approval),
    )
    .await
    .unwrap()
}

/// A claimed run parked on a fresh approval: (run, task, approval).
async fn parked(w: &World, owner: Uuid) -> (Uuid, Uuid, Uuid) {
    let (run, t) = claimed(w, owner).await;
    let a = Uuid::new_v4();
    assert_eq!(park_with(w, run, owner, 0, 1, 2, a).await, Park::Parked);
    (run, t, a)
}

async fn status(w: &World, run: Uuid) -> String {
    agent_run::get(&w.pool, run).await.unwrap().unwrap().status
}

async fn state(w: &World, a: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, resolution FROM approval_request WHERE id = $1")
        .bind(a)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn msgs(w: &World, run: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM agent_run_message WHERE run_id = $1")
        .bind(run)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn audits(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn parked_call_of(w: &World, run: Uuid) -> Option<Value> {
    sqlx::query_scalar("SELECT parked_call FROM agent_run WHERE id = $1")
        .bind(run)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn end_task(w: &World, t: Uuid, how: &str) {
    if how == "timed_out" {
        sqlx::query("UPDATE task SET status = 'timed_out', ended_at = now(), delivery_status = 'pending', next_attempt_at = now() WHERE id = $1")
            .bind(t)
            .execute(&w.pool)
            .await
            .unwrap();
    } else {
        sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1").bind(t).execute(&w.pool).await.unwrap();
    }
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

async fn decide(
    w: &World,
    a: Uuid,
    d: ParkedDecision,
    who: Decider,
    digest: &str,
) -> DecideOutcome {
    let res = if matches!(who, Decider::Owner(_)) {
        "api"
    } else {
        "admin"
    };
    ar::decide_parked(&w.pool, a, d, who, digest, res)
        .await
        .unwrap()
}

// ---- park ----

#[tokio::test]
async fn park_writes_the_run_the_rows_and_the_request_together() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    let row = agent_run::get(&w.pool, run).await.unwrap().unwrap();
    assert_eq!(row.status, "waiting");
    assert!(row.owner_instance.is_none() && row.lease_until.is_none());
    assert_eq!(
        (row.approvals, row.iterations, row.input_tokens),
        (1, 2, 20)
    );
    assert_eq!(msgs(&w, run).await, 2);
    assert_eq!(
        parked_call_of(&w, run).await.unwrap()["approval_id"],
        a.to_string()
    );
    let (parked, agent_run_id, st, tool): (bool, Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT parked, agent_run_id, state, tool FROM approval_request WHERE id = $1",
    )
    .bind(a)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        (parked, agent_run_id, st.as_str(), tool.as_str()),
        (true, Some(run), "pending", "mail__send")
    );
}

#[tokio::test]
async fn park_is_owner_and_execution_conditional() {
    let w = world().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (run, _t) = claimed(&w, a).await;
    let ap = Uuid::new_v4();
    assert_eq!(
        park_with(&w, run, b, 0, 1, 2, ap).await,
        Park::Fenced,
        "foreign owner"
    );
    assert_eq!(
        park_with(&w, run, a, 1, 1, 2, ap).await,
        Park::Fenced,
        "stale execution"
    );
    assert_eq!(status(&w, run).await, "running");
    assert_eq!(msgs(&w, run).await, 0);
    assert!(parked_call_of(&w, run).await.is_none());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a fenced park inserts no request");
    assert_eq!(
        agent_run::get(&w.pool, run)
            .await
            .unwrap()
            .unwrap()
            .approvals,
        0
    );
    // a run that is not running is fenced too
    agent_run::finish_pooled(&w.pool, run, a, 0, RunStatus::Completed, &counts(1), "")
        .await
        .unwrap();
    assert_eq!(park_with(&w, run, a, 0, 1, 2, ap).await, Park::Fenced);
}

#[tokio::test]
async fn park_on_an_ended_task_writes_nothing() {
    let w = world().await;
    let o = Uuid::new_v4();
    for how in ["cancelled", "timed_out", "deadline"] {
        let (run, t) = claimed(&w, o).await;
        match how {
            "deadline" => {
                sqlx::query(
                    "UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1",
                )
                .bind(t)
                .execute(&w.pool)
                .await
                .unwrap();
            }
            h => end_task(&w, t, h).await,
        }
        let ap = Uuid::new_v4();
        assert_eq!(
            park_with(&w, run, o, 0, 1, 2, ap).await,
            Park::TaskEnded,
            "{how}"
        );
        let row = agent_run::get(&w.pool, run).await.unwrap().unwrap();
        assert_eq!(
            (row.status.as_str(), row.approvals, row.iterations),
            ("running", 0, 0),
            "{how}"
        );
        assert_eq!(msgs(&w, run).await, 0);
        assert!(ar::get(&w.pool, ap).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn park_rejects_a_foreign_principal_or_a_mismatched_approval_id_and_rolls_back() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t) = claimed(&w, o).await;
    let ap = Uuid::new_v4();
    let mut bad = req(&w, ap);
    bad.principal = insert_user(&w.pool, "mallory", None, "active").await;
    assert!(
        agent_run::park_run(&w.pool, run, o, 0, 1, &[], &counts(1), bad, call(ap))
            .await
            .is_err()
    );
    assert!(agent_run::park_run(
        &w.pool,
        run,
        o,
        0,
        1,
        &[],
        &counts(1),
        req(&w, ap),
        call(Uuid::new_v4())
    )
    .await
    .is_err());
    assert_eq!(
        status(&w, run).await,
        "running",
        "the failed park rolled back"
    );
    assert_eq!(
        agent_run::get(&w.pool, run)
            .await
            .unwrap()
            .unwrap()
            .approvals,
        0
    );
}

#[tokio::test]
async fn park_clamps_the_expiry_to_the_task_deadline() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, t) = claimed(&w, o).await;
    sqlx::query("UPDATE task SET deadline_at = now() + interval '5 minutes' WHERE id = $1")
        .bind(t)
        .execute(&w.pool)
        .await
        .unwrap();
    let ap = Uuid::new_v4();
    assert_eq!(park_with(&w, run, o, 0, 1, 1, ap).await, Park::Parked);
    let left: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - now())::bigint FROM approval_request WHERE id = $1",
    )
    .bind(ap)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        left <= 300,
        "expires_at {left}s ahead, at most the deadline"
    );
}

// ---- claim / execution numbering ----

#[tokio::test]
async fn claim_pending_never_takes_waiting_rows() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, _a) = parked(&w, o).await;
    assert!(agent_run::claim_pending(&w.pool, 10, o, LEASE)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(status(&w, run).await, "waiting");
}

#[tokio::test]
async fn execution_numbers_are_distinct_across_a_park_and_a_requeue() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t) = claimed(&w, o).await;
    let exec = |r: Vec<agent_run::RunRow>| r.into_iter().next().map(|r| r.execution);
    assert_eq!(
        agent_run::get(&w.pool, run)
            .await
            .unwrap()
            .unwrap()
            .execution,
        0
    );
    // park -> decide -> claim: approvals 1, resume_count 0
    let a1 = Uuid::new_v4();
    assert_eq!(park_with(&w, run, o, 0, 1, 1, a1).await, Park::Parked);
    assert!(matches!(
        decide(
            &w,
            a1,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::Decided { .. }
    ));
    assert_eq!(
        exec(
            agent_run::claim_pending(&w.pool, 10, o, LEASE)
                .await
                .unwrap()
        ),
        Some(1)
    );
    // requeue by recovery: resume_count 1, approvals 1
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = agent_run::recover_expired(&w.pool, 10, 5).await.unwrap();
    assert_eq!(r.requeued.len(), 1);
    assert_eq!(
        exec(
            agent_run::claim_pending(&w.pool, 10, o, LEASE)
                .await
                .unwrap()
        ),
        Some(2)
    );
    // a second park + decision: approvals 2, resume_count 1
    let a2 = Uuid::new_v4();
    assert_eq!(park_with(&w, run, o, 2, 3, 1, a2).await, Park::Parked);
    assert!(matches!(
        decide(&w, a2, ParkedDecision::Deny, Decider::Owner(w.user), DIGEST).await,
        DecideOutcome::Decided { .. }
    ));
    assert_eq!(
        exec(
            agent_run::claim_pending(&w.pool, 10, o, LEASE)
                .await
                .unwrap()
        ),
        Some(3)
    );
}

// ---- decide ----

#[tokio::test]
async fn decide_approve_and_deny_move_the_request_and_the_run_together() {
    let w = world().await;
    let o = Uuid::new_v4();
    for (d, want) in [
        (ParkedDecision::Approve, "approved"),
        (ParkedDecision::Deny, "denied"),
    ] {
        let (run, _t, a) = parked(&w, o).await;
        let out = decide(&w, a, d, Decider::Owner(w.user), DIGEST).await;
        assert_eq!(
            out,
            DecideOutcome::Decided {
                agent_run_id: run,
                state: want
            }
        );
        assert_eq!(
            state(&w, a).await,
            (want.to_string(), Some("api".to_string()))
        );
        assert_eq!(status(&w, run).await, "pending");
        assert!(
            parked_call_of(&w, run).await.is_some(),
            "the call stays until the resume consumes or answers it"
        );
        // decided once
        assert_eq!(
            decide(&w, a, d, Decider::Owner(w.user), DIGEST).await,
            DecideOutcome::NotFound
        );
        agent_run::claim_pending(&w.pool, 10, o, LEASE)
            .await
            .unwrap();
    }
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'approval:mail__send' AND via = 'api'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        n, 2,
        "one audit row per decision, none for the refused repeats"
    );
    let v: Vec<(String, String)> = sqlx::query_as("SELECT reason, verdict FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY reason").fetch_all(&w.pool).await.unwrap();
    assert_eq!(
        v,
        vec![
            ("approved".into(), "allow".into()),
            ("denied".into(), "deny".into())
        ]
    );
}

#[tokio::test]
async fn decide_refuses_a_foreign_principal_a_wrong_digest_and_an_operator_approve() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    let mallory = insert_user(&w.pool, "mallory", None, "active").await;
    assert_eq!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(mallory),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound,
        "foreign principal"
    );
    assert_eq!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(mallory),
            "00"
        )
        .await,
        DecideOutcome::NotFound,
        "foreign principal never learns the digest is wrong"
    );
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, Decider::Owner(w.user), "00").await,
        DecideOutcome::Mismatch
    );
    assert_eq!(
        decide(&w, a, ParkedDecision::Approve, Decider::Operator, DIGEST).await,
        DecideOutcome::NotFound,
        "operator approve"
    );
    assert_eq!(
        decide(
            &w,
            Uuid::new_v4(),
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound,
        "unknown id"
    );
    assert_eq!(state(&w, a).await.0, "pending");
    assert_eq!(status(&w, run).await, "waiting");
    assert_eq!(
        audits(&w).await,
        0,
        "every refusal rolled its audit row back"
    );
    // an operator may deny (digest still checked)
    assert_eq!(
        decide(&w, a, ParkedDecision::Deny, Decider::Operator, "00").await,
        DecideOutcome::Mismatch
    );
    assert_eq!(
        decide(&w, a, ParkedDecision::Deny, Decider::Operator, DIGEST).await,
        DecideOutcome::Decided {
            agent_run_id: run,
            state: "denied"
        }
    );
    assert_eq!(state(&w, a).await, ("denied".into(), Some("admin".into())));
    assert_eq!(status(&w, run).await, "pending");
    assert_eq!(audits(&w).await, 1);
}

#[tokio::test]
async fn decide_refuses_an_expired_request_and_one_whose_run_is_not_waiting_on_it() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (_run, _t, a) = parked(&w, o).await;
    past_due(&w, a).await;
    assert_eq!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound
    );
    assert_eq!(state(&w, a).await.0, "pending", "decide never expires");
    // a run waiting on a different approval id: the second UPDATE touches 0 rows and the first rolls back
    let (run2, _t2, a2) = parked(&w, o).await;
    sqlx::query("UPDATE agent_run SET parked_call = jsonb_set(parked_call, '{approval_id}', to_jsonb($2::text)) WHERE id = $1")
        .bind(run2).bind(Uuid::new_v4().to_string()).execute(&w.pool).await.unwrap();
    assert_eq!(
        decide(
            &w,
            a2,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound
    );
    assert_eq!(state(&w, a2).await.0, "pending", "rolled back as one");
    assert_eq!(audits(&w).await, 0);
}

#[tokio::test]
async fn decide_ignores_non_parked_rows() {
    let w = world().await;
    let a = Uuid::new_v4();
    ar::insert(&w.pool, &req(&w, a)).await.unwrap();
    assert_eq!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound
    );
    assert_eq!(state(&w, a).await.0, "pending");
}

// ---- expiry, task end, exactly one wins ----

#[tokio::test]
async fn expire_parked_expires_only_due_rows_and_requeues_their_runs() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (due_run, _t, due) = parked(&w, o).await;
    let (live_run, _t2, live) = parked(&w, o).await;
    past_due(&w, due).await;
    assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 1);
    assert_eq!(
        state(&w, due).await,
        ("expired".into(), Some("timeout".into()))
    );
    assert_eq!(status(&w, due_run).await, "pending");
    assert_eq!(
        (
            state(&w, live).await.0.as_str(),
            status(&w, live_run).await.as_str()
        ),
        ("pending", "waiting")
    );
    assert_eq!(
        ar::expire_parked(&w.pool, 10).await.unwrap(),
        0,
        "idempotent"
    );
    // limit
    for _ in 0..3 {
        let (_r, _t, a) = parked(&w, o).await;
        past_due(&w, a).await;
    }
    assert_eq!(ar::expire_parked(&w.pool, 2).await.unwrap(), 2);
    assert_eq!(ar::expire_parked(&w.pool, 2).await.unwrap(), 1);
}

#[tokio::test]
async fn decide_expire_and_task_end_exactly_one_wins_sequentially() {
    let w = world().await;
    let o = Uuid::new_v4();
    // decided first: expiry and task end find nothing
    let (run, t, a) = parked(&w, o).await;
    assert!(matches!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::Decided { .. }
    ));
    past_due(&w, a).await;
    assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 0);
    assert_eq!(state(&w, a).await.0, "approved");
    end_task(&w, t, "cancelled").await;
    // the run is pending now, so the task-end sweep ends it as before; the approved request stays approved
    assert_eq!(
        agent_run::finish_pending_of_ended_tasks(&w.pool)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(state(&w, a).await.0, "approved");
    assert_eq!(status(&w, run).await, "cancelled");

    // expired first: decide and task end find nothing to win
    let (run, t, a) = parked(&w, o).await;
    past_due(&w, a).await;
    assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 1);
    assert_eq!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound
    );
    assert_eq!(state(&w, a).await.0, "expired");
    end_task(&w, t, "cancelled").await;
    assert_eq!(
        agent_run::finish_pending_of_ended_tasks(&w.pool)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        state(&w, a).await.0,
        "expired",
        "task end does not rewrite a resolved request"
    );
    assert_eq!(status(&w, run).await, "cancelled");

    // task end first: decide and expiry find nothing
    let (run, t, a) = parked(&w, o).await;
    end_task(&w, t, "cancelled").await;
    assert_eq!(
        agent_run::finish_pending_of_ended_tasks(&w.pool)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        state(&w, a).await,
        ("cancelled".into(), Some("turn_cancelled".into()))
    );
    assert_eq!(status(&w, run).await, "cancelled");
    past_due(&w, a).await;
    assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 0);
    assert_eq!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::NotFound
    );
    assert_eq!(status(&w, run).await, "cancelled");
}

/// Waits until some other backend of this database is blocked on a lock.
async fn wait_for_lock_waiter(pool: &PgPool) {
    for _ in 0..500 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND pid <> pg_backend_pid()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no backend ever blocked on a lock");
}

#[tokio::test]
async fn a_concurrent_decide_and_task_end_have_exactly_one_winner() {
    // Task end holds its transaction open after cancelling the request; the decision blocks on the request row and then finds it
    // cancelled. Whichever commits first wins, and the other is a no-op.
    for decide_first in [false, true] {
        let w = world().await;
        let o = Uuid::new_v4();
        let (run, t, a) = parked(&w, o).await;
        end_task(&w, t, "cancelled").await;
        if decide_first {
            // the decision holds the request row open; task end blocks on it
            let mut tx = w.pool.begin().await.unwrap();
            sqlx::query("UPDATE approval_request SET state = 'approved', resolution = 'api', decided_at = now() WHERE id = $1").bind(a).execute(&mut *tx).await.unwrap();
            let pool = w.pool.clone();
            let end = tokio::spawn(async move {
                agent_run::finish_pending_of_ended_tasks(&pool)
                    .await
                    .unwrap()
            });
            wait_for_lock_waiter(&w.pool).await;
            tx.commit().await.unwrap();
            end.await.unwrap();
            assert_eq!(
                state(&w, a).await.0,
                "approved",
                "the committed decision stays"
            );
            assert_eq!(
                status(&w, run).await,
                "cancelled",
                "and the run still ends with its task"
            );
        } else {
            let mut tx = w.pool.begin().await.unwrap();
            sqlx::query("UPDATE approval_request SET state = 'cancelled', resolution = 'turn_cancelled', decided_at = now() WHERE id = $1").bind(a).execute(&mut *tx).await.unwrap();
            let pool = w.pool.clone();
            let dec = tokio::spawn(async move {
                ar::decide_parked(
                    &pool,
                    a,
                    ParkedDecision::Approve,
                    Decider::Owner(w.user),
                    DIGEST,
                    "api",
                )
                .await
                .unwrap()
            });
            wait_for_lock_waiter(&w.pool).await;
            tx.commit().await.unwrap();
            assert_eq!(dec.await.unwrap(), DecideOutcome::NotFound);
            assert_eq!(state(&w, a).await.0, "cancelled");
            assert_eq!(audits(&w).await, 0, "the loser's audit row rolled back");
        }
    }
}

#[tokio::test]
async fn a_concurrent_decide_and_expiry_have_exactly_one_winner() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    // expiry holds the request row uncommitted (as expire_parked's first statement does)
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("UPDATE approval_request SET state = 'expired', resolution = 'timeout', decided_at = now(), expires_at = now() - interval '1 second' WHERE id = $1").bind(a).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE agent_run SET status = 'pending' WHERE id = $1")
        .bind(run)
        .execute(&mut *tx)
        .await
        .unwrap();
    let pool = w.pool.clone();
    let user = w.user;
    let dec = tokio::spawn(async move {
        ar::decide_parked(
            &pool,
            a,
            ParkedDecision::Approve,
            Decider::Owner(user),
            DIGEST,
            "api",
        )
        .await
        .unwrap()
    });
    wait_for_lock_waiter(&w.pool).await;
    tx.commit().await.unwrap();
    assert_eq!(dec.await.unwrap(), DecideOutcome::NotFound);
    assert_eq!(state(&w, a).await.0, "expired");
    assert_eq!(audits(&w).await, 0);
}

#[tokio::test]
async fn two_concurrent_decisions_have_exactly_one_winner() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (_run, _t, a) = parked(&w, o).await;
    let (p1, p2, u) = (w.pool.clone(), w.pool.clone(), w.user);
    let (x, y) = tokio::join!(
        ar::decide_parked(
            &p1,
            a,
            ParkedDecision::Approve,
            Decider::Owner(u),
            DIGEST,
            "api"
        ),
        ar::decide_parked(
            &p2,
            a,
            ParkedDecision::Deny,
            Decider::Operator,
            DIGEST,
            "admin"
        ),
    );
    let outs = [x.unwrap(), y.unwrap()];
    assert_eq!(
        outs.iter()
            .filter(|o| matches!(o, DecideOutcome::Decided { .. }))
            .count(),
        1,
        "{outs:?}"
    );
    assert_eq!(audits(&w).await, 1);
}

#[tokio::test]
async fn task_end_ends_waiting_runs_cancels_their_requests_and_deletes_the_transcript() {
    let w = world().await;
    let o = Uuid::new_v4();
    for (how, want) in [("cancelled", "cancelled"), ("timed_out", "timed_out")] {
        let (run, t, a) = parked(&w, o).await;
        assert_eq!(msgs(&w, run).await, 2);
        assert!(
            agent_run::finish_pending_of_ended_tasks(&w.pool)
                .await
                .unwrap()
                .is_empty(),
            "task still running"
        );
        end_task(&w, t, how).await;
        let ended = agent_run::finish_pending_of_ended_tasks(&w.pool)
            .await
            .unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!((ended[0].id, ended[0].status.as_str()), (run, want));
        assert_eq!(
            state(&w, a).await,
            ("cancelled".into(), Some("turn_cancelled".into()))
        );
        assert_eq!(msgs(&w, run).await, 0);
        assert!(
            parked_call_of(&w, run).await.is_none(),
            "the parked call is cleared"
        );
    }
}

// ---- sweeps, previews, recovery ----

#[tokio::test]
async fn sweep_pending_keeps_parked_rows_and_cancels_the_others() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    let plain = Uuid::new_v4();
    ar::insert(&w.pool, &req(&w, plain)).await.unwrap();
    assert_eq!(ar::sweep_pending(&w.pool).await.unwrap(), 1);
    assert_eq!(state(&w, a).await.0, "pending");
    assert_eq!(
        state(&w, plain).await,
        ("cancelled".into(), Some("coordinator_restart".into()))
    );
    assert_eq!(status(&w, run).await, "waiting");
    // still decidable after the sweep (a restart)
    assert!(matches!(
        decide(
            &w,
            a,
            ParkedDecision::Approve,
            Decider::Owner(w.user),
            DIGEST
        )
        .await,
        DecideOutcome::Decided { .. }
    ));
}

#[tokio::test]
async fn waiting_is_excluded_from_previews_recovery_and_the_sweeps() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, t, _a) = parked(&w, o).await;
    // set_result_preview never writes a waiting row, owned or not
    assert!(!agent_run::set_result_preview(&w.pool, run, None, "x")
        .await
        .unwrap());
    assert!(
        !agent_run::set_result_preview(&w.pool, run, Some((o, 0)), "x")
            .await
            .unwrap()
    );
    assert_eq!(
        agent_run::get(&w.pool, run)
            .await
            .unwrap()
            .unwrap()
            .result_preview,
        ""
    );
    // recovery, lease renewal and release never touch it
    let r = agent_run::recover_expired(&w.pool, 10, 5).await.unwrap();
    assert!(r.requeued.is_empty() && r.failed.is_empty());
    assert!(agent_run::renew_leases(&w.pool, o, LEASE, &[run])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(agent_run::release_leases(&w.pool, o).await.unwrap(), 0);
    // the ended-run sweeps skip it, even with its task ended
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '1 day' WHERE id = $1")
        .bind(run)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        agent_run::sweep_ended_transcripts(&w.pool, std::time::Duration::from_secs(1))
            .await
            .unwrap(),
        0
    );
    assert_eq!(msgs(&w, run).await, 2);
    assert!(agent_run::ended_runs_with_running_task(
        &w.pool,
        std::time::Duration::from_secs(1),
        10
    )
    .await
    .unwrap()
    .is_empty());
    let _ = t;
    assert!(!RunStatus::Waiting.is_terminal());
    assert_eq!(RunStatus::parse("waiting"), Some(RunStatus::Waiting));
    assert_eq!(RunStatus::Waiting.as_str(), "waiting");
}

#[tokio::test]
async fn finish_and_recovery_clear_the_parked_call() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    decide(
        &w,
        a,
        ParkedDecision::Approve,
        Decider::Owner(w.user),
        DIGEST,
    )
    .await;
    let row = agent_run::claim_pending(&w.pool, 10, o, LEASE)
        .await
        .unwrap()
        .remove(0);
    assert!(parked_call_of(&w, run).await.is_some());
    assert!(agent_run::finish_pooled(
        &w.pool,
        run,
        o,
        row.execution,
        RunStatus::Completed,
        &counts(3),
        "done"
    )
    .await
    .unwrap());
    assert!(parked_call_of(&w, run).await.is_none());
}

// ---- consume / clear_parked ----

#[tokio::test]
async fn consume_parked_call_is_conditional() {
    let w = world().await;
    let (a_owner, b_owner) = (Uuid::new_v4(), Uuid::new_v4());
    let (run, _t, a) = parked(&w, a_owner).await;
    let mut conn = w.pool.acquire().await.unwrap();
    // waiting: not consumable
    assert!(
        !agent_run::consume_parked_call(&mut conn, run, a_owner, 0, a)
            .await
            .unwrap()
    );
    decide(
        &w,
        a,
        ParkedDecision::Approve,
        Decider::Owner(w.user),
        DIGEST,
    )
    .await;
    let row = agent_run::claim_pending(&w.pool, 10, a_owner, LEASE)
        .await
        .unwrap()
        .remove(0);
    let ex = row.execution;
    assert!(
        !agent_run::consume_parked_call(&mut conn, run, b_owner, ex, a)
            .await
            .unwrap(),
        "foreign owner"
    );
    assert!(
        !agent_run::consume_parked_call(&mut conn, run, a_owner, ex + 1, a)
            .await
            .unwrap(),
        "stale execution"
    );
    assert!(
        !agent_run::consume_parked_call(&mut conn, run, a_owner, ex, Uuid::new_v4())
            .await
            .unwrap(),
        "other approval id"
    );
    assert!(parked_call_of(&w, run).await.is_some());
    assert!(
        agent_run::consume_parked_call(&mut conn, run, a_owner, ex, a)
            .await
            .unwrap()
    );
    assert!(parked_call_of(&w, run).await.is_none());
    assert!(
        !agent_run::consume_parked_call(&mut conn, run, a_owner, ex, a)
            .await
            .unwrap(),
        "consumed at most once"
    );
}

#[tokio::test]
async fn append_clear_parked_is_conditional_and_atomic_with_the_rows() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    decide(&w, a, ParkedDecision::Deny, Decider::Owner(w.user), DIGEST).await;
    let ex = agent_run::claim_pending(&w.pool, 10, o, LEASE)
        .await
        .unwrap()
        .remove(0)
        .execution;
    let c = json!([{"type": "tool_result", "content": "denied"}]);
    let mut conn = w.pool.acquire().await.unwrap();
    // a different approval id leaves the call in place (rows still go in)
    assert_eq!(
        agent_run::append_transcript(
            &mut conn,
            run,
            o,
            ex,
            3,
            &[("tool", &c, None)],
            &counts(3),
            Some(Uuid::new_v4())
        )
        .await
        .unwrap(),
        Appended::Appended
    );
    assert!(parked_call_of(&w, run).await.is_some());
    // the matching id clears it with the row, in the same statement
    assert_eq!(
        agent_run::append_transcript(
            &mut conn,
            run,
            o,
            ex,
            4,
            &[("tool", &c, None)],
            &counts(4),
            Some(a)
        )
        .await
        .unwrap(),
        Appended::Appended
    );
    assert!(parked_call_of(&w, run).await.is_none());
    assert_eq!(msgs(&w, run).await, 4);
    // a fenced append clears nothing
    let (run2, _t2, a2) = parked(&w, o).await;
    decide(&w, a2, ParkedDecision::Deny, Decider::Owner(w.user), DIGEST).await;
    let row = agent_run::claim_pending(&w.pool, 10, o, LEASE)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        agent_run::append_transcript(
            &mut conn,
            run2,
            Uuid::new_v4(),
            row.execution,
            3,
            &[("tool", &c, None)],
            &counts(3),
            Some(a2)
        )
        .await
        .unwrap(),
        Appended::Fenced
    );
    assert!(parked_call_of(&w, run2).await.is_some());
}

// ---- API reads ----

#[tokio::test]
async fn parked_queries_list_pending_unexpired_rows_and_give_arguments_to_the_owner_only() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    let (_run2, _t2, gone) = parked(&w, o).await;
    past_due(&w, gone).await;
    let other = insert_user(&w.pool, "bob", None, "active").await;
    let list = ar::list_parked_pending(&w.pool, w.user).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(
        (
            list[0].row.id,
            list[0].agent_run_id,
            list[0].agent_profile.as_deref()
        ),
        (a, Some(run), Some("general"))
    );
    assert_eq!(list[0].canonical_args.as_deref(), Some("{\"to\":\"bob\"}"));
    assert!(ar::list_parked_pending(&w.pool, other)
        .await
        .unwrap()
        .is_empty());
    let got = ar::get_parked_pending(&w.pool, a, Some(w.user))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.canonical_args.as_deref(), Some("{\"to\":\"bob\"}"));
    assert!(
        ar::get_parked_pending(&w.pool, a, Some(other))
            .await
            .unwrap()
            .unwrap()
            .canonical_args
            .is_none(),
        "not for a foreign caller"
    );
    assert!(
        ar::get_parked_pending(&w.pool, a, None)
            .await
            .unwrap()
            .unwrap()
            .canonical_args
            .is_none(),
        "not for an operator"
    );
    assert!(
        ar::get_parked_pending(&w.pool, gone, Some(w.user))
            .await
            .unwrap()
            .is_none(),
        "expired"
    );
    assert_eq!(
        ar::parked_arguments(&w.pool, a, w.user)
            .await
            .unwrap()
            .as_deref(),
        Some("{\"to\":\"bob\"}")
    );
    assert!(ar::parked_arguments(&w.pool, a, other)
        .await
        .unwrap()
        .is_none());
    decide(
        &w,
        a,
        ParkedDecision::Approve,
        Decider::Owner(w.user),
        DIGEST,
    )
    .await;
    assert!(
        ar::parked_arguments(&w.pool, a, w.user)
            .await
            .unwrap()
            .is_none(),
        "only while pending"
    );
    assert!(ar::list_parked_pending(&w.pool, w.user)
        .await
        .unwrap()
        .is_empty());
}

// ---- erasure ----

#[tokio::test]
async fn conversation_erase_cancels_pending_parked_requests() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (_run, _t, a) = parked(&w, o).await;
    let (run2, _t2, decided) = parked(&w, o).await;
    decide(
        &w,
        decided,
        ParkedDecision::Approve,
        Decider::Owner(w.user),
        DIGEST,
    )
    .await;
    kubeclaw_store::conversation::erase(&w.pool, "c1", "room")
        .await
        .unwrap()
        .expect("erased");
    assert_eq!(
        state(&w, a).await,
        ("cancelled".into(), Some("turn_cancelled".into()))
    );
    assert_eq!(
        state(&w, decided).await.0,
        "approved",
        "a resolved request is not rewritten"
    );
    let id: Option<Uuid> =
        sqlx::query_scalar("SELECT agent_run_id FROM approval_request WHERE id = $1")
            .bind(a)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(id.is_none(), "the run is gone (FK SET NULL)");
    assert!(agent_run::get(&w.pool, run2).await.unwrap().is_none());
}

#[tokio::test]
async fn principal_erase_cancels_pending_parked_requests() {
    let w = world().await;
    let victim = insert_user(&w.pool, "victim", None, "active").await;
    let t = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'room', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(t).bind(format!("agent:{t}")).bind(victim).bind(w.conv).execute(&w.pool).await.unwrap();
    let o = Uuid::new_v4();
    let mut nr = new_run(&w, t);
    nr.principal = victim;
    let run = agent_run::insert(&w.pool, &nr, o, LEASE).await.unwrap();
    agent_run::claim_pending(&w.pool, 10, o, LEASE)
        .await
        .unwrap();
    let a = Uuid::new_v4();
    let mut r = req(&w, a);
    r.principal = victim;
    assert_eq!(
        agent_run::park_run(&w.pool, run, o, 0, 1, &[], &counts(1), r, call(a))
            .await
            .unwrap(),
        Park::Parked
    );
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(victim)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = kubeclaw_store::principal_erase::erase_principal_rows(
        &w.pool,
        victim,
        kubeclaw_store::PrincipalId(w.user),
    )
    .await
    .unwrap();
    assert_eq!(c.agent_runs_removed, 1);
    assert_eq!(
        state(&w, a).await,
        ("cancelled".into(), Some("turn_cancelled".into()))
    );
}
