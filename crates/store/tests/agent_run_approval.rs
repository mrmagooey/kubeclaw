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
const OP_VIA: &str = "admin:00000000-0000-0000-0000-0000000000a1";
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

/// A claimed (running) background run owned by `owner`; returns (run, task).
async fn claimed(w: &World, owner: Uuid) -> (Uuid, Uuid) {
    let t = task(w).await;
    let id = agent_run::insert(&w.pool, &new_run(w, t), owner, LEASE, None)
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
        required_resources: Some(vec!["tool:mail__send".into(), "agent:general".into()]),
        channel_code_hash: None,
        owner_subject: None,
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
        None,
        call(approval),
        10,
        &|_, _| false,
        &kubeclaw_store::approval_request::CapabilityParkLimits::default(),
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
    let (res, via) = if matches!(who, Decider::Owner(_)) {
        ("api", "api")
    } else {
        ("admin", OP_VIA)
    };
    ar::decide_parked(&w.pool, a, d, who, digest, res, via)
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
    // O3: the parked row carries the resources the call needed.
    let row = kubeclaw_store::approval_request::get(&w.pool, a).await.unwrap().unwrap();
    assert_eq!(
        row.required_resources,
        Some(vec!["tool:mail__send".to_string(), "agent:general".to_string()])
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
        agent_run::park_run(&w.pool, run, o, 0, 1, &[], &counts(1), bad, None, call(ap), 10, &|_, _| false, &kubeclaw_store::approval_request::CapabilityParkLimits::default())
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
        None,
        call(Uuid::new_v4()),
        10,
        &|_, _| false,
        &kubeclaw_store::approval_request::CapabilityParkLimits::default(),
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

/// Waits until at least `n` other backends of this database are blocked on a lock.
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

async fn deadlocks(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Opens a transaction that holds `FOR UPDATE` on the run row (an in-flight decider/sweeper that has taken the first lock).
async fn hold_run_lock(w: &World, run: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM agent_run WHERE id = $1 FOR UPDATE")
        .bind(run)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx
}

#[tokio::test]
async fn decide_and_task_end_race_for_a_held_run_lock_without_deadlock() {
    // Tx A holds FOR UPDATE on the run row; the REAL decide_parked and finish_pending_of_ended_tasks both queue behind it. Whichever
    // gets the lock first, nothing deadlocks, and afterwards the run is cancelled with its request in one consistent state.
    for _ in 0..3 {
        let w = world().await;
        let o = Uuid::new_v4();
        let (run, t, a) = parked(&w, o).await;
        end_task(&w, t, "cancelled").await;
        let dl = deadlocks(&w.pool).await;
        let hold = hold_run_lock(&w, run).await;
        let (p1, p2, user) = (w.pool.clone(), w.pool.clone(), w.user);
        let dec = tokio::spawn(async move {
            ar::decide_parked(
                &p1,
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
        let fin =
            tokio::spawn(
                async move { agent_run::finish_pending_of_ended_tasks(&p2).await.unwrap() },
            );
        wait_for_lock_waiters(&w.pool, 2).await;
        hold.rollback().await.unwrap();
        let dec = dec.await.unwrap();
        fin.await.unwrap();
        assert_eq!(deadlocks(&w.pool).await, dl, "no 40P01");
        assert_eq!(
            status(&w, run).await,
            "cancelled",
            "the run ends with its task either way"
        );
        let (st, _) = state(&w, a).await;
        match dec {
            DecideOutcome::Decided { .. } => {
                assert_eq!(st, "approved");
                assert_eq!(audits(&w).await, 1);
            }
            other => {
                assert_eq!(other, DecideOutcome::NotFound);
                assert_eq!(st, "cancelled");
                assert_eq!(audits(&w).await, 1, "the loser's audit row rolled back; the task end's own `cancelled` row is the only one");
                assert_eq!(audit_rows(&w).await[0].3, "cancelled");
            }
        }
        assert_eq!(parked_call_of(&w, run).await, None);
    }
}

#[tokio::test]
async fn decide_and_expiry_race_for_a_held_run_lock_have_exactly_one_winner() {
    // The request becomes due while both competitors queue on the run lock: decide's predicate (unexpired) fails, expire wins.
    for _ in 0..3 {
        let w = world().await;
        let o = Uuid::new_v4();
        let (run, _t, a) = parked(&w, o).await;
        let dl = deadlocks(&w.pool).await;
        let hold = hold_run_lock(&w, run).await;
        let (p1, p2, user) = (w.pool.clone(), w.pool.clone(), w.user);
        let dec = tokio::spawn(async move {
            ar::decide_parked(
                &p1,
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
        wait_for_lock_waiters(&w.pool, 1).await; // decide queues on the run lock
        past_due(&w, a).await; // now due: decide's predicate fails, and two sweepers queue behind the same lock
        let exps: Vec<_> = (0..2)
            .map(|_| {
                let p = p2.clone();
                tokio::spawn(async move { ar::expire_parked(&p, 10).await.unwrap() })
            })
            .collect();
        wait_for_lock_waiters(&w.pool, 3).await;
        hold.rollback().await.unwrap();
        let dec = dec.await.unwrap();
        let mut swept = 0;
        for e in exps {
            swept += e.await.unwrap();
        }
        assert_eq!(deadlocks(&w.pool).await, dl, "no 40P01");
        assert_eq!(dec, DecideOutcome::NotFound);
        assert_eq!(swept, 1, "exactly one sweeper expired it");
        assert_eq!(
            state(&w, a).await,
            ("expired".into(), Some("timeout".into()))
        );
        assert_eq!(status(&w, run).await, "pending");
        assert_eq!(audits(&w).await, 1, "the loser's audit row rolled back; the expiry's own row is the only one");
        assert_eq!(audit_rows(&w).await[0].3, "expired");
    }
}

#[tokio::test]
async fn concurrent_task_end_sweeps_do_not_deadlock() {
    let w = world().await;
    let o = Uuid::new_v4();
    let mut runs = vec![];
    for _ in 0..4 {
        let (run, t, a) = parked(&w, o).await;
        end_task(&w, t, "cancelled").await;
        runs.push((run, a));
    }
    let dl = deadlocks(&w.pool).await;
    let hold = hold_run_lock(&w, runs[0].0).await;
    let tasks: Vec<_> = (0..3)
        .map(|_| {
            let p = w.pool.clone();
            tokio::spawn(async move {
                agent_run::finish_pending_of_ended_tasks(&p)
                    .await
                    .unwrap()
                    .len()
            })
        })
        .collect();
    wait_for_lock_waiters(&w.pool, 3).await;
    hold.rollback().await.unwrap();
    let mut total = 0;
    for t in tasks {
        total += t.await.unwrap();
    }
    assert_eq!(total, 4, "each run ended exactly once");
    assert_eq!(deadlocks(&w.pool).await, dl);
    for (run, a) in runs {
        assert_eq!(status(&w, run).await, "cancelled");
        assert_eq!(state(&w, a).await.0, "cancelled");
    }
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
            "api",
            "api"
        ),
        ar::decide_parked(
            &p2,
            a,
            ParkedDecision::Deny,
            Decider::Operator,
            DIGEST,
            "admin",
            OP_VIA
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
async fn the_dead_owner_cancel_keeps_parked_rows_and_cancels_the_stale_others() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    let plain = Uuid::new_v4();
    ar::insert(&w.pool, &req(&w, plain)).await.unwrap();
    // Stale (30 s past its expiry) so it needs no owner; the parked row is not (it is still decidable below).
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '31 seconds' WHERE id = $1")
        .bind(plain)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(ar::cancel_pending_for_dead_owners(&w.pool, &[], ar::STALE_PENDING_AFTER).await.unwrap(), 1);
    assert_eq!(state(&w, a).await.0, "pending");
    assert_eq!(
        state(&w, plain).await,
        ("cancelled".into(), Some("coordinator_restart".into()))
    );
    assert_eq!(status(&w, run).await, "waiting");
    // still decidable after the cancel (a restart)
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
            list[0].row.agent_run_id,
            list[0].row.agent_profile.as_deref()
        ),
        (a, Some(run), Some("general"))
    );
    assert_eq!(list[0].canonical_args, None, "the list never reads the arguments");
    assert!(ar::list_parked_pending(&w.pool, other)
        .await
        .unwrap()
        .is_empty());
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
    let run = agent_run::insert(&w.pool, &nr, o, LEASE, None).await.unwrap();
    agent_run::claim_pending(&w.pool, 10, o, LEASE)
        .await
        .unwrap();
    let a = Uuid::new_v4();
    let mut r = req(&w, a);
    r.principal = victim;
    assert_eq!(
        agent_run::park_run(&w.pool, run, o, 0, 1, &[], &counts(1), r, None, call(a), 10, &|_, _| false, &kubeclaw_store::approval_request::CapabilityParkLimits::default())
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
        "admin",
    )
    .await
    .unwrap();
    assert_eq!(c.agent_runs_removed, 1);
    assert_eq!(
        state(&w, a).await,
        ("cancelled".into(), Some("turn_cancelled".into()))
    );
}

// ---- orphans, the unique index, the erase race ----

/// A claimed run on its own task, parked, with the request due at `expires_in` seconds from now (negative = past).
async fn parked_due(w: &World, owner: Uuid, expires_in: i64) -> (Uuid, Uuid) {
    let (run, _t, a) = parked(w, owner).await;
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() + make_interval(secs => $2) WHERE id = $1",
    )
    .bind(a)
    .bind(expires_in as f64)
    .execute(&w.pool)
    .await
    .unwrap();
    (run, a)
}

#[tokio::test]
async fn expiry_sweep_cancels_orphans_and_does_not_starve_later_rows() {
    let w = world().await;
    let o = Uuid::new_v4();
    // two orphans due first: one with a NULL run, one whose run is not waiting on it; then a NOT due orphan; then a live due request.
    let (_r1, orphan_null) = parked_due(&w, o, -300).await;
    sqlx::query("UPDATE approval_request SET agent_run_id = NULL WHERE id = $1")
        .bind(orphan_null)
        .execute(&w.pool)
        .await
        .unwrap();
    let (r2, orphan_mismatch) = parked_due(&w, o, -200).await;
    sqlx::query("UPDATE agent_run SET parked_call = jsonb_set(parked_call, '{approval_id}', to_jsonb($2::text)) WHERE id = $1")
        .bind(r2)
        .bind(Uuid::new_v4().to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    let (_r3, orphan_future) = parked_due(&w, o, 600).await;
    sqlx::query("UPDATE approval_request SET agent_run_id = NULL WHERE id = $1")
        .bind(orphan_future)
        .execute(&w.pool)
        .await
        .unwrap();
    let (live_run, live) = parked_due(&w, o, -100).await;
    let (idle_run, idle) = parked_due(&w, o, 600).await; // linked and not due: untouched

    // limit 2: the sweep fills its page with the two orphans, which COMMIT; the next sweep reaches the rows behind them.
    assert_eq!(ar::expire_parked(&w.pool, 2).await.unwrap(), 2);
    for orphan in [orphan_null, orphan_mismatch] {
        assert_eq!(
            state(&w, orphan).await,
            ("cancelled".into(), Some("turn_cancelled".into()))
        );
    }
    assert_eq!(state(&w, live).await.0, "pending", "not reached yet");
    assert_eq!(
        ar::expire_parked(&w.pool, 10).await.unwrap(),
        2,
        "the future orphan and the live due request"
    );
    assert_eq!(
        state(&w, orphan_future).await,
        ("cancelled".into(), Some("turn_cancelled".into()))
    );
    assert_eq!(
        state(&w, live).await,
        ("expired".into(), Some("timeout".into()))
    );
    assert_eq!(status(&w, live_run).await, "pending");
    assert_eq!(state(&w, idle).await.0, "pending");
    assert_eq!(status(&w, idle_run).await, "waiting");
    assert_eq!(
        ar::expire_parked(&w.pool, 10).await.unwrap(),
        0,
        "idempotent"
    );
}

#[tokio::test]
async fn the_unique_index_refuses_a_second_pending_parked_request_for_one_run() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, first) = parked(&w, o).await;
    let mut conn = w.pool.acquire().await.unwrap();
    let err = ar::insert_in(&mut conn, &req(&w, Uuid::new_v4()), Some(run), true, None)
        .await
        .unwrap_err();
    let code = err
        .downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("23505"), "{err:#}");
    // a non-parked request for the run, and a second one once the first resolved, are fine
    ar::insert_in(&mut conn, &req(&w, Uuid::new_v4()), Some(run), false, None)
        .await
        .unwrap();
    drop(conn);
    past_due(&w, first).await;
    ar::expire_parked(&w.pool, 10).await.unwrap();
    let mut conn = w.pool.acquire().await.unwrap();
    ar::insert_in(&mut conn, &req(&w, Uuid::new_v4()), Some(run), true, None)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_erase_racing_a_park_leaves_no_orphan_pending_parked_request() {
    let w = world().await;
    for i in 0..12 {
        let room = format!("race{i}");
        let conv: Uuid = sqlx::query_scalar(
            "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'c1', $1) RETURNING id",
        )
        .bind(&room)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        let t = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
                conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
             VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', $4, $5, 't1', 'subagent', 'running', now() + interval '1 hour')",
        )
        .bind(t)
        .bind(format!("agent:{t}"))
        .bind(w.user)
        .bind(&room)
        .bind(conv)
        .execute(&w.pool)
        .await
        .unwrap();
        let o = Uuid::new_v4();
        let mut nr = new_run(&w, t);
        nr.conversation_id = conv;
        nr.conversation_ref = room.clone();
        let run = agent_run::insert(&w.pool, &nr, o, LEASE, None).await.unwrap();
        agent_run::claim_pending(&w.pool, 10, o, LEASE)
            .await
            .unwrap();
        let a = Uuid::new_v4();
        let mut r = req(&w, a);
        r.conversation_ref = room.clone();
        let (pp, pe) = (w.pool.clone(), w.pool.clone());
        let park = tokio::spawn(async move {
            if i % 2 == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            }
            agent_run::park_run(&pp, run, o, 0, 1, &[], &counts(1), r, None, call(a), 10, &|_, _| false, &kubeclaw_store::approval_request::CapabilityParkLimits::default())
                .await
                .unwrap()
        });
        let erase = tokio::spawn(async move {
            if i % 2 == 1 {
                tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            }
            kubeclaw_store::conversation::erase(&pe, "c1", &room)
                .await
                .unwrap()
        });
        let parked = park.await.unwrap();
        erase.await.unwrap().expect("erased");
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM approval_request WHERE parked AND state = 'pending'",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(
            pending, 0,
            "iteration {i} (park result {parked:?}) left a pending parked request"
        );
        assert!(agent_run::get(&w.pool, run).await.unwrap().is_none());
        let orphan: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM approval_request WHERE id = $1 AND state = 'pending'",
        )
        .bind(a)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(orphan, 0);
    }
}

/// P11: the cap is in the fence UPDATE: a run already at `max_approvals` parks nothing, whatever the caller counted.
#[tokio::test]
async fn park_refuses_a_run_at_the_cap_in_sql() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t) = claimed(&w, o).await;
    sqlx::query("UPDATE agent_run SET approvals = 10, execution = 10 WHERE id = $1").bind(run).execute(&w.pool).await.unwrap();
    let ap = Uuid::new_v4();
    let got = agent_run::park_run(&w.pool, run, o, 10, 1, &[], &counts(1), req(&w, ap), None, call(ap), 10, &|_, _| false, &kubeclaw_store::approval_request::CapabilityParkLimits::default()).await.unwrap();
    assert_eq!(got, Park::CapReached);
    assert_eq!(status(&w, run).await, "running");
    assert_eq!(state_exists(&w, ap).await, 0);
    // Below the cap the same call parks.
    sqlx::query("UPDATE agent_run SET approvals = 9, execution = 9 WHERE id = $1").bind(run).execute(&w.pool).await.unwrap();
    let got = agent_run::park_run(&w.pool, run, o, 9, 1, &[], &counts(1), req(&w, ap), None, call(ap), 10, &|_, _| false, &kubeclaw_store::approval_request::CapabilityParkLimits::default()).await.unwrap();
    assert_eq!(got, Park::Parked);
}

async fn state_exists(w: &World, a: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM approval_request WHERE id = $1").bind(a).fetch_one(&w.pool).await.unwrap()
}

// ---- Task 4: the detailed sweeps and the declined set ----

#[tokio::test]
async fn the_detailed_sweeps_name_the_requests_they_resolved() {
    let w = world().await;
    let o = Uuid::new_v4();
    // Expiry: the due request is named with `expired`; an orphan with `cancelled`.
    let (_run, _t, due) = parked(&w, o).await;
    let (_run2, _t2, _live) = parked(&w, o).await;
    past_due(&w, due).await;
    assert_eq!(ar::expire_parked_detailed(&w.pool, 10).await.unwrap(), (vec![(due, "expired")], 0));
    let (orphan_run, _t3, orphan) = parked(&w, o).await;
    sqlx::query("DELETE FROM agent_run WHERE id = $1").bind(orphan_run).execute(&w.pool).await.unwrap();
    assert_eq!(ar::expire_parked_detailed(&w.pool, 10).await.unwrap(), (vec![(orphan, "cancelled")], 0));
    // Task end: the cancelled requests come back with the ended runs.
    let (run, t, a) = parked(&w, o).await;
    end_task(&w, t, "cancelled").await;
    let (ended, cancelled) = agent_run::finish_pending_of_ended_tasks_detailed(&w.pool).await.unwrap();
    assert_eq!((ended.iter().map(|r| r.id).collect::<Vec<_>>(), cancelled), (vec![run], vec![a]));
    assert!(agent_run::finish_pending_of_ended_tasks_detailed(&w.pool).await.unwrap().1.is_empty(), "each request is named once");
}

#[tokio::test]
async fn declined_of_run_lists_only_this_runs_denied_and_expired_requests() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, denied) = parked(&w, o).await;
    assert!(ar::declined_of_run(&w.pool, run).await.unwrap().is_empty(), "a pending request is not declined");
    let sha = ar::get(&w.pool, denied).await.unwrap().unwrap().arguments_sha256;
    let out = ar::decide_parked(&w.pool, denied, ar::ParkedDecision::Deny, ar::Decider::Operator, &sha, "admin", OP_VIA).await.unwrap();
    assert!(matches!(out, ar::DecideOutcome::Decided { .. }));
    let (_other, _t2, approved) = parked(&w, o).await;
    let sha2 = ar::get(&w.pool, approved).await.unwrap().unwrap().arguments_sha256;
    ar::decide_parked(&w.pool, approved, ar::ParkedDecision::Approve, ar::Decider::Owner(w_principal(&w, approved).await), &sha2, "api", "api").await.unwrap();
    let declined = ar::declined_of_run(&w.pool, run).await.unwrap();
    assert_eq!(declined.len(), 1);
    assert_eq!((declined[0].id, declined[0].state.as_str(), declined[0].resolution.as_deref()), (denied, "denied", Some("admin")));
    let any = ar::list_parked_pending_any(&w.pool, None).await.unwrap();
    assert!(any.iter().all(|p| p.canonical_args.is_none()), "an operator listing never carries arguments");
}

async fn w_principal(w: &World, approval: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT principal FROM approval_request WHERE id = $1").bind(approval).fetch_one(&w.pool).await.unwrap()
}

#[tokio::test]
async fn a_failing_row_is_skipped_and_never_starves_or_discards_the_rows_behind_it() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (_r0, _t0, bad) = parked(&w, o).await;
    let mut good = Vec::new();
    for _ in 0..3 {
        good.push(parked(&w, o).await.2);
    }
    // The failing row is the earliest due one, so it heads the candidate order on every call.
    for (i, a) in std::iter::once(bad).chain(good.iter().copied()).enumerate() {
        sqlx::query("UPDATE approval_request SET expires_at = now() - ($2 || ' seconds')::interval WHERE id = $1")
            .bind(a)
            .bind((100 - i).to_string())
            .execute(&w.pool)
            .await
            .unwrap();
    }
    sqlx::query("CREATE FUNCTION boom() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'boom'; END; $$ LANGUAGE plpgsql")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER boom_trg BEFORE UPDATE ON approval_request FOR EACH ROW WHEN (OLD.id = '{bad}' AND NEW.state <> OLD.state) EXECUTE FUNCTION boom()"
    ))
    .execute(&w.pool)
    .await
    .unwrap();
    // limit 2: the failing row is skipped inside the batch and the two behind it are resolved and returned, not discarded.
    let (resolved, errors) = ar::expire_parked_detailed(&w.pool, 2).await.unwrap();
    assert_eq!(errors, 1);
    assert_eq!(resolved, vec![(good[0], "expired"), (good[1], "expired")]);
    assert_eq!(state(&w, bad).await.0, "pending");
    assert_eq!(state(&w, good[0]).await.0, "expired");
    // The next call still reaches the last good row past the failing one.
    let (resolved, errors) = ar::expire_parked_detailed(&w.pool, 2).await.unwrap();
    assert_eq!((resolved, errors), (vec![(good[2], "expired")], 1));
    assert_eq!(state(&w, bad).await.0, "pending");
}

// ---- final review: the audit of every parked resolution ----

type AuditRow = (Option<Uuid>, String, String, String, Option<String>, Option<Uuid>);

async fn audit_rows(w: &World) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT principal, resource, verdict, reason, via, agent_run_id FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_parked_owner_approve_and_operator_deny_audit_their_surface_and_the_run() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run1, _t1, a1) = parked(&w, o).await;
    let (run2, _t2, a2) = parked(&w, o).await;
    assert!(matches!(decide(&w, a1, ParkedDecision::Approve, Decider::Owner(w.user), DIGEST).await, DecideOutcome::Decided { .. }));
    assert!(matches!(decide(&w, a2, ParkedDecision::Deny, Decider::Operator, DIGEST).await, DecideOutcome::Decided { .. }));
    let rows = audit_rows(&w).await;
    assert_eq!(
        rows,
        vec![
            (Some(w.user), "approval:mail__send".into(), "allow".into(), "approved".into(), Some("api".into()), Some(run1)),
            (Some(w.user), "approval:mail__send".into(), "deny".into(), "denied".into(), Some(OP_VIA.into()), Some(run2)),
        ]
    );
}

#[tokio::test]
async fn expiry_orphan_cancel_and_task_end_each_audit_in_their_transaction() {
    let w = world().await;
    let o = Uuid::new_v4();
    // expiry
    let (run_e, _t, expired) = parked(&w, o).await;
    past_due(&w, expired).await;
    // orphan: the run link is gone
    let (_run_o, _t, orphan) = parked(&w, o).await;
    sqlx::query("UPDATE approval_request SET agent_run_id = NULL WHERE id = $1").bind(orphan).execute(&w.pool).await.unwrap();
    let (resolved, errors) = ar::expire_parked_detailed(&w.pool, 10).await.unwrap();
    assert_eq!(errors, 0);
    assert_eq!(resolved.len(), 2);
    // task end
    let (run_t, t, ended) = parked(&w, o).await;
    end_task(&w, t, "cancelled").await;
    let (_rows, cancelled) = agent_run::finish_pending_of_ended_tasks_detailed(&w.pool).await.unwrap();
    assert_eq!(cancelled, vec![ended]);
    let mut got = audit_rows(&w).await;
    got.sort_by(|a, b| a.3.cmp(&b.3).then(a.5.cmp(&b.5)));
    let mut want: Vec<AuditRow> = vec![
        (Some(w.user), "approval:mail__send".into(), "deny".into(), "expired".into(), Some("channel:c1".into()), Some(run_e)),
        (Some(w.user), "approval:mail__send".into(), "deny".into(), "cancelled".into(), Some("channel:c1".into()), None),
        (Some(w.user), "approval:mail__send".into(), "deny".into(), "cancelled".into(), Some("channel:c1".into()), Some(run_t)),
    ];
    want.sort_by(|a, b| a.3.cmp(&b.3).then(a.5.cmp(&b.5)));
    assert_eq!(got, want);
    // a second sweep resolves nothing and audits nothing more
    assert_eq!(ar::expire_parked(&w.pool, 10).await.unwrap(), 0);
    assert_eq!(audits(&w).await, 3);
}

#[tokio::test]
async fn a_conversation_erase_audits_the_parked_requests_it_cancels() {
    let w = world().await;
    let o = Uuid::new_v4();
    let (run, _t, a) = parked(&w, o).await;
    let counts = kubeclaw_store::conversation::erase(&w.pool, "c1", "room").await.unwrap();
    let counts = counts.expect("erased");
    assert_eq!(counts.cancelled_approvals.len(), 1);
    assert_eq!(state(&w, a).await, ("cancelled".into(), Some("turn_cancelled".into())));
    assert_eq!(
        audit_rows(&w).await,
        vec![(Some(w.user), "approval:mail__send".into(), "deny".into(), "cancelled".into(), Some("channel:c1".into()), Some(run))]
    );
}

/// One approval request of `run` inserted as stored: `state`, created `age_min` minutes ago, decided (when not pending) `age_min - 1`
/// minutes ago, expiring at `expires_in_min` from now.
async fn raw_request(w: &World, run: Uuid, state: &str, age_min: i64, expires_in_min: i64) -> Uuid {
    let id = Uuid::new_v4();
    let decided = (state != "pending").then(|| Utc::now() - Dur::minutes(age_min - 1));
    let resolution = match state {
        "pending" => None,
        "refused" => Some("repeat_declined"),
        "expired" => Some("timeout"),
        _ => Some("api"),
    };
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, \
         arguments_sha256, expires_at, agent_run_id, parked, state, resolution, decided_at, created_at) \
         VALUES ($1, $2, 'bg-turn', 'c1', 'room', 'mail__send', '{}'::jsonb, '[]'::jsonb, $3, $4, $5, true, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(w.user)
    .bind(DIGEST)
    .bind(Utc::now() + Dur::minutes(expires_in_min))
    .bind(run)
    .bind(state)
    .bind(resolution)
    .bind(decided)
    .bind(Utc::now() - Dur::minutes(age_min))
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn last_decided_for_runs_reads_the_newest_request_that_is_no_longer_pending() {
    let w = world().await;
    let owner = Uuid::new_v4();
    let (decided_run, _) = claimed(&w, owner).await;
    let (stale_run, _) = claimed(&w, owner).await;
    let (pending_run, _) = claimed(&w, owner).await;
    let (refused_run, _) = claimed(&w, owner).await;
    let (quiet_run, _) = claimed(&w, owner).await;

    raw_request(&w, decided_run, "approved", 30, 60).await;
    let denied = raw_request(&w, decided_run, "denied", 20, 60).await;
    // A stale pending row (past expires_at) reads as expired, decided at its expiry.
    let stale = raw_request(&w, stale_run, "pending", 40, -5).await;
    raw_request(&w, pending_run, "pending", 10, 30).await;
    let refused = raw_request(&w, refused_run, "refused", 5, 30).await;

    let got = ar::last_decided_for_runs(&w.pool, &[decided_run, stale_run, pending_run, refused_run, quiet_run]).await.unwrap();
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!((got[&decided_run].id, got[&decided_run].outcome.as_str()), (denied, "denied"));
    assert_eq!((got[&stale_run].id, got[&stale_run].outcome.as_str()), (stale, "expired"));
    let expires: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT expires_at FROM approval_request WHERE id = $1").bind(stale).fetch_one(&w.pool).await.unwrap();
    assert_eq!(got[&stale_run].decided_at, expires);
    assert_eq!((got[&refused_run].id, got[&refused_run].outcome.as_str()), (refused, "refused"));
    assert!(!got.contains_key(&pending_run) && !got.contains_key(&quiet_run), "{got:?}");
    assert!(ar::last_decided_for_runs(&w.pool, &[]).await.unwrap().is_empty());
}
