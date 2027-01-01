//! Approvals for capability-started background runs (docs/specs/2026-12-22-v2-capability-run-approvals.md, C16 and section 10.2), at
//! the coordinator level: the real gateway start, the real agent pass, the real approvals APIs over the SAME `TurnControl`, a scripted
//! model. Every test asserts against rows and HTTP answers.
//!
//! Ordering is never a sleep. Runs start only when a test calls the agent pass; a model request can be held with `Opts::hold_from`;
//! waits poll a row with a generous cap.

mod common;

use common::approvals_world::{admin_with_addr, decide_as_addr, get_as_addr};
use common::cbr_world::*;
use common::delegated_http::{self as dh, Frame, Sse};
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_store::access_grant::Scope;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const DECLINED: &str = "The user declined this tool call.";
const BACKLOG: &str =
    "Approval requests are limited right now. Try again later or finish without this call.";
const NO_USER: &str = "This tool requires approval but no user is present to approve it.";
const CANNOT_WAIT: &str = "This tool needs approval, but this run cannot wait for one.";
const EXPIRED: &str = "This tool call was not approved before the approval request expired.";

fn gated_call(id: &str, args: Value) -> Vec<StreamEvent> {
    common::tool_call(id, "gated", args)
}

/// The model script of a run that calls `gated` once with `args` and then reports.
fn script(args: Value) -> Vec<Vec<StreamEvent>> {
    vec![gated_call("g1", args), reply("REPORT")]
}

fn opts(events: Vec<Vec<StreamEvent>>) -> Opts {
    Opts {
        events,
        ..Opts::default()
    }
}

/// The `(reason, resource)` rows of the approval audit, oldest first.
async fn approval_audit(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT reason, resource FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn run_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(state, resolution)` of every approval request, oldest first.
async fn requests(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT state, resolution FROM approval_request ORDER BY created_at, id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The text of every message of the model's request number `n` (0-based).
fn request_text(w: &W, n: usize) -> String {
    serde_json::to_string(&w.llm.requests()[n].messages).unwrap()
}

impl ApprovalsWorld {
    async fn get(&self, bearer: &str, path: &str) -> (u16, Value) {
        get_as_addr(&self.http, self.addr, bearer, path).await
    }

    async fn mine(&self, path: &str) -> (u16, Value) {
        self.get(&self.alice_token, path).await
    }

    async fn decide(&self, id: impl std::fmt::Display, decision: &str, sha: &str) -> (u16, Value) {
        decide_as_addr(&self.http, self.addr, &self.alice_token, id, decision, sha).await
    }

    /// A background start through the gateway (the live manifest decides the opt-in); the run id.
    async fn start(&self) -> Uuid {
        let (status, v) = self.h.start(&self.w, None).await;
        assert_eq!(status, 202, "{v}");
        v["id"].as_str().unwrap().parse().unwrap()
    }

    /// One agent pass and every run drained.
    async fn pass(&self) {
        run_pending(&self.w).await;
    }

    /// The pending approvals of alice, newest first.
    async fn pending(&self) -> Vec<Value> {
        let (status, v) = self.mine("/v1/approvals?status=pending").await;
        assert_eq!(status, 200, "{v}");
        v["items"].as_array().unwrap().clone()
    }

    /// Starts a run, runs it to its park and returns `(run, approval id, arguments digest)`.
    async fn parked(&self) -> (Uuid, Uuid, String) {
        let run = self.start().await;
        self.pass().await;
        assert_eq!(run_status(&self.w.pool, run).await, "waiting");
        let item = self.pending().await.remove(0);
        (
            run,
            item["id"].as_str().unwrap().parse().unwrap(),
            item["arguments_sha256"].as_str().unwrap().to_string(),
        )
    }
}

// ------------------------------------------------------------------------------------------------ opt-in

const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";

/// A guard capability that answers `ask` for the tool calls with these `tool_use_id`s (a call that needs approval though its tool is
/// not statically gated).
fn guard_asking(ids: &[&str]) -> kubeclaw_coordinator::FakeCapability {
    let ok = kubeclaw_coordinator::capability::CallResult {
        content: json!([]),
        is_error: false,
        structured_content: None,
    };
    kubeclaw_coordinator::FakeCapability::new(vec![], std::collections::HashMap::new())
        .with_endpoint_answer(
            GUARD_URL,
            CALL_HOOK,
            ok,
            Some(json!({"kubeclaw/verdict": "ask"})),
        )
        .with_verdict_only_for(ids)
}

async fn seed_guard(w: &W) {
    common::seed_capability(&w.pool, "guard", GUARD_URL, &[CALL_HOOK]).await;
    common::grant_both(&w.pool, &w.alice, "chan-1", "capability:guard").await;
}

#[tokio::test]
async fn opt_in_off_excludes_the_tool_and_refuses_no_user() {
    let aw = approvals_world(
        Opts {
            events: vec![
                gated_call("g1", json!({"to": "a"})),
                common::tool_call("q1", "plain", json!({"n": 1})),
                reply("REPORT"),
            ],
            cap: Some(guard_asking(&["q1"])),
            ..Opts::default()
        },
        false,
    )
    .await;
    seed_guard(&aw.w).await;
    let run = aw.start().await;
    let stored: (bool, Value) =
        sqlx::query_as("SELECT approval_reachable, effective_tools FROM agent_run WHERE id = $1")
            .bind(run)
            .fetch_one(&aw.w.pool)
            .await
            .unwrap();
    assert!(!stored.0, "the stored flag is false");
    assert!(
        stored.1.to_string().contains("plain"),
        "control: {}",
        stored.1
    );
    assert!(!stored.1.to_string().contains("gated"), "{}", stored.1);
    aw.pass().await;
    assert_eq!(run_status(&aw.w.pool, run).await, "completed");
    assert!(
        requests(&aw.w.pool).await.is_empty(),
        "nothing is asked of the user"
    );
    // The statically gated tool is not even offered: the model's call of it is an unknown tool.
    assert!(
        request_text(&aw.w, 1).contains("unknown tool gated"),
        "{}",
        request_text(&aw.w, 1)
    );
    // A call that needs approval through the guard is refused `no_user`: nobody can be asked.
    assert!(
        request_text(&aw.w, 2).contains(NO_USER),
        "{}",
        request_text(&aw.w, 2)
    );
    assert_eq!(
        approval_audit(&aw.w.pool).await,
        vec![("no_user".to_string(), "approval:plain".to_string())]
    );
}

/// The opted-in world where `gated` parks: up to four pending parks per parent task.
fn roomy(events: Vec<Vec<StreamEvent>>) -> Opts {
    Opts {
        events,
        limits: Some(kubeclaw_coordinator::turn::control::AgentRunLimits {
            capability_parked_per_task: 4,
            capability_parked_per_user: 20,
            ..Default::default()
        }),
        ..Opts::default()
    }
}

async fn notice_texts(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM approval_notice WHERE kind = 'created' ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// The two attribution fields every approval view carries for a capability run.
fn assert_attribution(view: &Value, parent: Uuid, external_id: &str) {
    assert_eq!(view["started_via"], "capability:echo", "{view}");
    assert_eq!(
        view["parent_task"],
        json!({"id": parent.to_string(), "external_id": external_id}),
        "{view}"
    );
}

#[tokio::test]
async fn opt_in_on_parks_and_the_owner_approves() {
    let aw = approvals_world(
        roomy(vec![
            gated_call("g1", json!({"to": "a"})),
            gated_call("g1", json!({"to": "b"})),
            reply("REPORT"),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    // A valid but hostile-looking id the capability chose: it may appear as a structured field, never in channel text.
    let hostile = "ext.id:x-1";
    sqlx::query("UPDATE task SET external_id = $1, external_key = $1 WHERE id = $2")
        .bind(hostile)
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let parent = w.parent.id.0;

    let run = aw.start().await;
    let (reachable, tools): (bool, Value) =
        sqlx::query_as("SELECT approval_reachable, effective_tools FROM agent_run WHERE id = $1")
            .bind(run)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(reachable, "the opt-in is stored on the run");
    assert!(tools.to_string().contains("gated"), "{tools}");
    aw.pass().await;
    assert_eq!(run_status(&w.pool, run).await, "waiting");

    // The owner's API: list and get.
    let pending = aw.pending().await;
    assert_eq!(pending.len(), 1, "{pending:?}");
    let (id, sha) = (
        pending[0]["id"].as_str().unwrap().to_string(),
        pending[0]["arguments_sha256"].as_str().unwrap().to_string(),
    );
    assert_attribution(&pending[0], parent, hostile);
    let (status, got) = aw.mine(&format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200, "{got}");
    assert_attribution(&got, parent, hostile);
    assert_eq!(got["arguments"], json!({"to": "a"}));

    // The gateway view of the engine: waiting, the id, no arguments.
    let (status, _, view) = get_run(w, &aw.h, &run_path(run)).await;
    assert_eq!(
        (status, view["status"].as_str()),
        (200, Some("waiting")),
        "{view}"
    );
    assert_eq!(view["pending_approval_id"], id);
    assert!(
        view["last_approval"].is_null(),
        "nothing decided yet: {view}"
    );
    assert!(!view.to_string().contains("\"to\""), "no arguments: {view}");

    // The stream: the snapshot carries the pending request; a second run's park arrives as a created event.
    let mut sse = Sse::open(aw.addr, &aw.alice_token, "/v1/approval-events")
        .await
        .expect("the stream opens");
    let snapshot = sse.next().await;
    assert_eq!(snapshot.name, "snapshot");
    assert_attribution(&snapshot.data["items"][0], parent, hostile);
    let second = aw.start().await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, second).await, "waiting");
    let created: Frame = loop {
        let f = sse.next().await;
        if f.name == "approval.created" {
            break f;
        }
    };
    assert_attribution(&created.data, parent, hostile);

    // The operator's list and a delegate's list carry both fields too.
    let op = admin_with_addr(&w.pool, aw.addr, "op", "read").await;
    let (status, admin) = aw.get(&op, "/admin/approvals?status=pending").await;
    assert_eq!(status, 200, "{admin}");
    assert_eq!(admin["items"].as_array().unwrap().len(), 2);
    for item in admin["items"].as_array().unwrap() {
        assert_attribution(item, parent, hostile);
    }
    let bob = admin_with_addr(&w.pool, aw.addr, "bob", "").await;
    dh::grant(&w.pool, "bob", "alice", &[Scope::ApprovalsRead], "alice").await;
    let (status, delegated) = aw.get(&bob, "/v1/delegated/approvals?status=pending").await;
    assert_eq!(status, 200, "{delegated}");
    assert_eq!(delegated["items"].as_array().unwrap().len(), 2);
    for item in delegated["items"].as_array().unwrap() {
        assert_attribution(item, parent, hostile);
    }

    // The channel notice names the capability, never the id the capability chose.
    let notices = notice_texts(&w.pool).await;
    assert_eq!(notices.len(), 2, "{notices:?}");
    for text in &notices {
        assert!(
            text.contains("It was started by capability `echo`."),
            "{text}"
        );
        assert!(!text.contains(hostile) && !text.contains("x-1"), "{text}");
    }

    // The owner approves the first; the run resumes, runs the tool once with the approved arguments and completes.
    assert!(
        aw.w.jobs.received_for("gated").is_empty(),
        "nothing ran before the decision"
    );
    let (status, decided) = aw.decide(&id, "approve", &sha).await;
    assert_eq!(status, 200, "{decided}");
    aw.pass().await;
    assert_eq!(run_status(&w.pool, run).await, "completed");
    assert_eq!(
        aw.w.jobs.received_for("gated").len(),
        1,
        "the tool ran exactly once"
    );
    let fed = aw.w.jobs.fed_for("gated").remove(0).to_string();
    assert!(
        fed.contains("\"to\":\"a\""),
        "the approved arguments: {fed}"
    );
    assert!(request_text(w, 2).contains("gated-ok") || request_text(w, 3).contains("gated-ok"));
    let reachable: bool =
        sqlx::query_scalar("SELECT approval_reachable FROM agent_run WHERE id = $1")
            .bind(run)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(reachable, "the stored flag survived the resume");
    let (status, _, view) = get_run(w, &aw.h, &run_path(run)).await;
    assert_eq!(status, 200);
    assert!(view["pending_approval_id"].is_null(), "{view}");
    assert_eq!(
        (
            view["last_approval"]["id"].as_str(),
            view["last_approval"]["outcome"].as_str()
        ),
        (Some(id.as_str()), Some("approved")),
        "{view}"
    );
    assert!(view["last_approval"]["decided_at"].is_string(), "{view}");
    assert_eq!(
        run_status(&w.pool, second).await,
        "waiting",
        "the other run still waits"
    );

    // The opt-in widens nothing: a manifest ceiling and a revoked grant still narrow the stored tools.
    let tools_of = |id: Uuid| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, Value>("SELECT effective_tools FROM agent_run WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
                .to_string()
        }
    };
    set_uses(
        w,
        json!({"tasks": true, "agents": [{"profile": "general", "tools": ["plain"], "approvals": true}]}),
    )
    .await;
    let capped = aw.start().await;
    let tools = tools_of(capped).await;
    assert!(
        tools.contains("plain") && !tools.contains("gated"),
        "ceiling: {tools}"
    );
    set_uses(w, agents_uses(true)).await;
    revoke(w, "user", "tool:gated").await;
    let revoked = aw.start().await;
    let tools = tools_of(revoked).await;
    assert!(
        tools.contains("plain") && !tools.contains("gated"),
        "grant: {tools}"
    );
}

// ------------------------------------------------------------------------------------------------ harness helpers

const OPERATOR_DENIED: &str = "An operator declined this tool call.";

/// Polls `check` until it holds (generous cap, never a bare sleep for ordering).
async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(WAIT, async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// Starts the pending runs without waiting for them to end (a run held at the model stays in flight).
async fn begin(w: &W) {
    tokio::time::timeout(WAIT, kubeclaw_coordinator::task::agent_pass(&w.deps))
        .await
        .expect("the agent pass must not hang");
}

async fn idle(w: &W) {
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle())
        .await
        .expect("the runs drain");
}

impl ApprovalsWorld {
    /// `(approval id, arguments digest)` of the pending request of `run`.
    async fn pending_of(&self, run: Uuid) -> (Uuid, String) {
        let item = self
            .pending()
            .await
            .into_iter()
            .find(|i| i["agent_run"]["id"] == run.to_string())
            .unwrap_or_else(|| panic!("no pending request of run {run}"));
        (
            item["id"].as_str().unwrap().parse().unwrap(),
            item["arguments_sha256"].as_str().unwrap().to_string(),
        )
    }

    async fn post(&self, bearer: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self
            .http
            .post(format!("http://{}{path}", self.addr))
            .bearer_auth(bearer);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    /// A delegate's decision on `id`.
    async fn delegated_decide(
        &self,
        bearer: &str,
        id: Uuid,
        decision: &str,
        sha: &str,
    ) -> (u16, Value) {
        self.post(
            bearer,
            &format!("/v1/delegated/approvals/{id}/decision"),
            Some(json!({"decision": decision, "arguments_sha256": sha})),
        )
        .await
    }

    /// The run ids with status `status`.
    async fn runs_in(&self, status: &str) -> Vec<Uuid> {
        sqlx::query_scalar("SELECT id FROM agent_run WHERE status = $1 ORDER BY created_at")
            .bind(status)
            .fetch_all(&self.w.pool)
            .await
            .unwrap()
    }
}

/// Every model request's messages as one string (the refusal a run was shown is in the request after it).
fn all_requests_text(w: &W) -> String {
    (0..w.llm.requests().len())
        .map(|n| request_text(w, n))
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------------------------------------------ who decides

#[tokio::test]
async fn a_delegate_decides_and_an_operator_may_only_deny() {
    let aw = approvals_world(
        roomy(vec![
            gated_call("g1", json!({"to": "a"})),
            gated_call("g1", json!({"to": "b"})),
            reply("REPORT"),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let (r1, r2) = (aw.start().await, aw.start().await);
    aw.pass().await;
    let ((id1, sha1), (id2, sha2)) = (aw.pending_of(r1).await, aw.pending_of(r2).await);

    let bob = admin_with_addr(&w.pool, aw.addr, "bob", "").await;
    dh::grant(&w.pool, "bob", "alice", &[Scope::ApprovalsDecide], "alice").await;
    // A delegate decides only what his own grants cover (the tool and the agent profile the run uses).
    let bob_id = dh::uid(&w.pool, "bob").await;
    for resource in ["tool:gated", "agent:general"] {
        common::grant_role(&w.pool, "user", &bob_id.to_string(), "invoke", resource).await;
    }
    let op = admin_with_addr(&w.pool, aw.addr, "op", "admin").await;

    // The operator has no approve path: not on the admin routes, not on the owner's route (it is not his request).
    let (status, _) = aw
        .post(&op, &format!("/admin/approvals/{id2}/approve"), None)
        .await;
    assert!(
        status == 404 || status == 405,
        "no admin approve route: {status}"
    );
    let (status, v) = decide_as_addr(&aw.http, aw.addr, &op, id2, "approve", &sha2).await;
    assert_eq!(status, 404, "{v}");
    assert_eq!(aw.pending().await.len(), 2, "nothing was decided");

    // The delegate approves the first; the operator denies the second.
    let (_, shown) = aw.mine(&format!("/v1/approvals/{id1}")).await;
    let to = shown["arguments"]["to"].as_str().unwrap().to_string();
    let (status, v) = aw.delegated_decide(&bob, id1, "approve", &sha1).await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = aw
        .post(&op, &format!("/admin/approvals/{id2}/deny"), None)
        .await;
    assert_eq!(status, 200, "{v}");
    aw.pass().await;
    assert_eq!(run_status(&w.pool, r1).await, "completed");
    assert_eq!(run_status(&w.pool, r2).await, "completed");
    assert_eq!(
        w.jobs.received_for("gated").len(),
        1,
        "only the approved call ran"
    );
    assert!(
        w.jobs.fed_for("gated")[0]
            .to_string()
            .contains(&format!("\"to\":\"{to}\"")),
        "the approved arguments ran: {}",
        w.jobs.fed_for("gated")[0]
    );
    assert!(all_requests_text(w).contains(OPERATOR_DENIED));
    let by: Vec<(String, Option<String>)> = requests(&w.pool).await;
    assert_eq!(by.len(), 2, "{by:?}");
}

// ------------------------------------------------------------------------------------------------ denial memory

#[tokio::test]
async fn deny_is_remembered_across_siblings_at_start() {
    let aw = approvals_world(
        opts(vec![
            gated_call("g1", json!({"to": "a"})),
            reply("REPORT"),
            gated_call("g1", json!({"to": "a"})),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let (a, id, sha) = aw.parked().await;
    assert_eq!(aw.decide(id, "deny", &sha).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, a).await, "completed");
    assert!(
        request_text(w, 1).contains(DECLINED),
        "the owner's own run is told"
    );

    // A sibling of the same parent task started AFTER the denial: the identical call is refused from the loaded memory.
    let b = aw.start().await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, b).await, "completed", "the run goes on");
    assert_eq!(requests(&w.pool).await.len(), 1, "no new request row");
    assert!(
        request_text(w, 3).contains(DECLINED),
        "{}",
        request_text(w, 3)
    );
    let audit = approval_audit(&w.pool).await;
    assert_eq!(audit.last().unwrap().0, "repeat_declined", "{audit:?}");
    assert_eq!(w.jobs.received_for("gated").len(), 0, "the call never ran");
    assert!(aw.pending().await.is_empty());
}

#[tokio::test]
async fn sibling_denied_while_another_executes_is_caught_by_the_gate_pre_check() {
    let aw = approvals_world(
        Opts {
            hold_from: 2,
            ..roomy(vec![
                gated_call("g1", json!({"to": "a"})),
                gated_call("g1", json!({"to": "a"})),
                reply("REPORT"),
                reply("REPORT"),
            ])
        },
        true,
    )
    .await;
    let w = &aw.w;
    let (r1, r2) = (aw.start().await, aw.start().await);
    begin(w).await;
    w.gate.wait_entered(2).await;
    // The run that got the first answer parks; the other one is held at its model request, before its call is made.
    until("one run to park", || async {
        aw.runs_in("waiting").await.len() == 1
    })
    .await;
    let waiting = aw.runs_in("waiting").await[0];
    let held = if waiting == r1 { r2 } else { r1 };
    assert_eq!(run_status(&w.pool, held).await, "running");
    let (id, sha) = aw.pending_of(waiting).await;
    assert_eq!(aw.decide(id, "deny", &sha).await.0, 200);

    // The held run's identical call now reaches the gate: its pre-check finds the sibling's denial.
    w.gate.release();
    until("the held run to end", || async {
        run_status(&w.pool, held).await == "completed"
    })
    .await;
    assert_eq!(
        requests(&w.pool).await.len(),
        1,
        "no request was created for the refused call (the gate, not park_run, refused it)"
    );
    let audit = approval_audit(&w.pool).await;
    assert_eq!(
        audit.iter().filter(|(r, _)| r == "repeat_declined").count(),
        1,
        "{audit:?}"
    );
    assert!(
        request_text(w, 2).contains(DECLINED),
        "{}",
        request_text(w, 2)
    );
    assert_eq!(w.jobs.received_for("gated").len(), 0);
}

#[tokio::test]
async fn a_live_sibling_denial_is_refused_as_repeat_declined_through_the_gate() {
    // The gate-level carry of the pre-check: the refusal is `repeat_declined`, written by the gate's `refuse` (an audit row and a
    // metric) and no request is created. The sibling's denial is inserted straight into the store so the run under test starts clean
    // and is held until the denial exists.
    let aw = approvals_world(
        Opts {
            hold_from: 1,
            ..roomy(vec![gated_call("g1", json!({"to": "a"})), reply("REPORT")])
        },
        true,
    )
    .await;
    let w = &aw.w;
    let run = aw.start().await;
    begin(w).await;
    w.gate.wait_entered(1).await;
    // A sibling under the same parent, already denied the same tool: a second run row that never executes.
    let sibling = aw.start().await;
    sqlx::query("UPDATE agent_run SET status = 'cancelled' WHERE id = $1")
        .bind(sibling)
        .execute(&w.pool)
        .await
        .unwrap();
    seed_denied_request(w, sibling, "gated").await;
    w.gate.release();
    until("the run to end", || async {
        run_status(&w.pool, run).await == "completed"
    })
    .await;
    assert_eq!(
        requests(&w.pool).await,
        vec![("denied".to_string(), Some("api".to_string()))]
    );
    assert_eq!(
        approval_audit(&w.pool).await,
        vec![("repeat_declined".to_string(), "approval:gated".to_string())]
    );
    assert!(request_text(w, 1).contains(DECLINED));
}

/// A denied request of the static-gate shape for `tool`, attached to the run `run` (as an owner's denial leaves it).
async fn seed_denied_request(w: &W, run: Uuid, tool: &str) {
    let digest = "ab".repeat(32);
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, \
         state, resolution, expires_at, decided_at, parked, agent_run_id) \
         VALUES (gen_random_uuid(), $1, 't', 'chan-1', 'c1', $2, '{\"kind\":\"registry\"}', '[{\"kind\":\"requires_approval\"}]', $3, \
         'denied', 'api', now() + interval '1 hour', now(), true, $4)",
    )
    .bind(w.alice.0)
    .bind(tool)
    .bind(digest)
    .bind(run)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn another_parent_task_is_not_affected_and_a_call_key_denial_does_not_block_other_arguments()
{
    // `plain` is not statically gated: the guard asks for these calls, so they are keyed per call (tool and arguments digest).
    let q = |id: &str, n: i32| common::tool_call(id, "plain", json!({"n": n}));
    let aw = approvals_world(
        Opts {
            cap: Some(guard_asking(&["q1", "q2", "q3", "q4"])),
            ..roomy(vec![
                q("q1", 1),
                reply("REPORT"),
                q("q2", 2),
                q("q3", 1),
                reply("REPORT"),
                q("q4", 1),
            ])
        },
        true,
    )
    .await;
    let w = &aw.w;
    seed_guard(w).await;
    let (a, id, sha) = aw.parked().await;
    assert_eq!(aw.decide(id, "deny", &sha).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, a).await, "completed");

    // Other arguments are asked again: the Call key is the tool AND the digest.
    let b = aw.start().await;
    aw.pass().await;
    assert_eq!(
        run_status(&w.pool, b).await,
        "waiting",
        "a different call is not blocked"
    );
    // The identical call of a sibling is refused from the denial.
    let c = aw.start().await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, c).await, "completed");
    assert!(
        request_text(w, 4).contains(DECLINED),
        "{}",
        request_text(w, 4)
    );
    assert_eq!(
        requests(&w.pool).await.len(),
        2,
        "the sibling's call raised no request"
    );
    assert_eq!(aw.pending().await.len(), 1, "only b waits");

    // Another parent task of the same user: not affected by the denial under the first parent.
    let parent2 =
        common::create_task_row(&w.pool, w.alice, "chan-1", "c1", "echo", "parent-2", None).await;
    let token = common::task_token(&aw.h.ring, &parent2, "echo", 0);
    let (status, v) = aw.h.post(&token, None, &bg_body()).await;
    assert_eq!(status, 202, "{v}");
    let d: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    aw.pass().await;
    assert_eq!(
        run_status(&w.pool, d).await,
        "waiting",
        "the same call under another parent parks"
    );
    let item = aw
        .pending()
        .await
        .into_iter()
        .find(|i| i["agent_run"]["id"] == d.to_string())
        .unwrap();
    assert_attribution(&item, parent2.id.0, "parent-2");
}

#[tokio::test]
async fn the_race_denial_between_pre_check_and_park_gives_a_refused_request() {
    let aw = approvals_world(
        roomy(vec![
            gated_call("g1", json!({"to": "a"})),
            gated_call("g1", json!({"to": "a"})),
            reply("REPORT"),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let (a, id_a, sha_a) = aw.parked().await;
    // The second run is held at the first statement of its park transaction (the task row it locks), AFTER the gate's pre-check passed.
    let b = aw.start().await;
    let mut hold = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE")
        .bind(b)
        .execute(&mut *hold)
        .await
        .unwrap();
    begin(w).await;
    w.gate.wait_entered(2).await;
    until_park_blocked(&w.pool, 1).await;
    // The sibling's denial commits inside the window.
    assert_eq!(aw.decide(id_a, "deny", &sha_a).await.0, 200);
    hold.rollback().await.unwrap();
    idle(w).await;

    let rows = requests(&w.pool).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, "denied");
    assert_eq!(
        rows[1],
        ("refused".to_string(), Some("repeat_declined".to_string()))
    );
    let (status, approvals, parked): (String, i32, bool) = sqlx::query_as(
        "SELECT status, approvals, parked_call IS NOT NULL FROM agent_run WHERE id = $1",
    )
    .bind(b)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), approvals, parked), ("pending", 1, true));
    // The refused park is no wait: the run's entry ends `pending` (the row's status; the run resumes in a new execution), never `waiting`.
    assert_eq!(
        run_ended_statuses(w, b),
        vec!["pending".to_string()],
        "a refused park ends its activity entry `pending`, the status its row has"
    );
    let refused: Uuid =
        sqlx::query_scalar("SELECT id FROM approval_request WHERE state = 'refused'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let notices: i64 =
        sqlx::query_scalar("SELECT count(*) FROM approval_notice WHERE approval_id = $1")
            .bind(refused)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(notices, 0, "a refused request announces nothing");
    assert!(
        approval_audit(&w.pool)
            .await
            .iter()
            .any(|(r, _)| r == "repeat_declined"),
        "the refusal is audited"
    );
    // Not a question for the user: absent from the owner's API, visible to the operator.
    let (_, all) = aw.mine("/v1/approvals?limit=100").await;
    assert!(!all.to_string().contains(&refused.to_string()), "{all}");
    let op = admin_with_addr(&w.pool, aw.addr, "op", "read").await;
    let (status, listed) = aw.get(&op, "/admin/approvals?status=refused").await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["items"][0]["id"], refused.to_string());
    assert_eq!(listed["items"][0]["status"], "refused");
    assert_eq!(listed["items"][0]["resolution"], "repeat_declined");

    // The resume delivers the refusal to the model.
    aw.pass().await;
    assert_eq!(run_status(&w.pool, b).await, "completed");
    assert_eq!(run_status(&w.pool, a).await, "completed");
    let told = (0..w.llm.requests().len())
        .filter(|n| request_text(w, *n).contains(DECLINED))
        .count();
    assert_eq!(told, 2, "both runs were told the call was declined");
    assert_eq!(w.jobs.received_for("gated").len(), 0);
}

/// The `run.ended` statuses of the activity entries of run `run`, oldest entry first.
fn run_ended_statuses(w: &W, run: Uuid) -> Vec<String> {
    use kubeclaw_coordinator::activity::access::Reader;
    use kubeclaw_coordinator::activity::event::EventBody;
    let hub = w.deps.turn_control.activity();
    let owner = Reader {
        principal: w.alice,
        admin: false,
        members: std::collections::HashSet::new(),
    };
    let mut entries = hub.visible_summaries(&owner, None, None);
    entries.sort_by_key(|e| e.started_at);
    let mut out = Vec::new();
    for e in entries
        .iter()
        .filter(|e| e.run.as_ref().map(|r| r.id) == Some(run))
    {
        let view = hub
            .turn_view(&owner, &e.turn_id)
            .expect("the entry is readable");
        for ev in view.events {
            if let EventBody::RunEnded { status, .. } = &ev.body {
                out.push(status.clone());
            }
        }
    }
    out
}

/// Waits until `n` backends wait for a lock inside the park transaction (its first statement locks the child task row).
async fn until_park_blocked(pool: &PgPool, n: i64) {
    until("a park transaction to wait for its task row", || async {
        kubeclaw_test_support::locks::waiting(
            pool,
            kubeclaw_test_support::locks::LockWait::query("%FOR UPDATE OF t%"),
        )
        .await
            >= n
    })
    .await;
}

/// Two sibling runs whose park transactions are both held, then released together: under the per-task limit of 1 the second one to
/// take the principal lock is refused. Returns `(the run that waits, the run whose park was refused)`.
async fn race_two_siblings(aw: &ApprovalsWorld) -> (Uuid, Uuid) {
    let w = &aw.w;
    let (r1, r2) = (aw.start().await, aw.start().await);
    let mut hold = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM task WHERE id = ANY($1) FOR UPDATE")
        .bind(vec![r1, r2])
        .execute(&mut *hold)
        .await
        .unwrap();
    begin(w).await;
    w.gate.wait_entered(2).await;
    until_park_blocked(&w.pool, 2).await;
    hold.rollback().await.unwrap();
    idle(w).await;
    let waiting = aw.runs_in("waiting").await;
    let refused = aw.runs_in("pending").await;
    assert_eq!(
        (waiting.len(), refused.len()),
        (1, 1),
        "exactly one parked, one refused"
    );
    (waiting[0], refused[0])
}

#[tokio::test]
async fn two_siblings_park_concurrently_under_per_task_one() {
    let aw = approvals_world(
        opts(vec![
            gated_call("g1", json!({"to": "a"})),
            gated_call("g1", json!({"to": "a"})),
            reply("REPORT"),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let (waiting, refused) = race_two_siblings(&aw).await;
    let mut rows = requests(&w.pool).await;
    rows.sort();
    assert_eq!(
        rows,
        vec![
            ("pending".to_string(), None),
            ("refused".to_string(), Some("approval_backlog".to_string()))
        ]
    );
    // The engine never sees the refused run as waiting; the user never sees its request.
    let (_, _, view) = get_run(w, &aw.h, &run_path(refused)).await;
    assert_ne!(view["status"], "waiting", "{view}");
    assert!(view["pending_approval_id"].is_null(), "{view}");
    assert_eq!(
        view["last_approval"]["outcome"], "refused",
        "the refused park: {view}"
    );
    let (_, _, view) = get_run(w, &aw.h, &run_path(waiting)).await;
    assert!(view["last_approval"].is_null(), "still pending: {view}");
    assert_eq!(view["status"], "waiting", "{view}");
    assert_eq!(aw.pending().await.len(), 1);
    let (_, all) = aw.mine("/v1/approvals?limit=100").await;
    assert_eq!(all["items"].as_array().unwrap().len(), 1, "{all}");

    // The refused run resumes, is told the backlog text and completes; the other still waits. Its execution advanced past the park.
    aw.pass().await;
    assert_eq!(run_status(&w.pool, refused).await, "completed");
    assert_eq!(run_status(&w.pool, waiting).await, "waiting");
    assert!(all_requests_text(w).contains(BACKLOG));
    let (execution, resume_count, approvals): (i32, i32, i32) =
        sqlx::query_as("SELECT execution, resume_count, approvals FROM agent_run WHERE id = $1")
            .bind(refused)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((approvals, execution), (1, resume_count + approvals));
    let other: i32 = sqlx::query_scalar("SELECT execution FROM agent_run WHERE id = $1")
        .bind(waiting)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(other, 0, "the parked run keeps its own execution");
}

#[tokio::test]
async fn a_refused_request_is_not_a_denial() {
    let aw = approvals_world(
        opts(vec![
            gated_call("g1", json!({"to": "a"})),
            gated_call("g1", json!({"to": "a"})),
            reply("REPORT"),
            reply("REPORT"),
            gated_call("g1", json!({"to": "a"})),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let (waiting, refused) = race_two_siblings(&aw).await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, refused).await, "completed");
    // Free the slot: the waiting run's request is approved and the run completes.
    let (id, sha) = aw.pending_of(waiting).await;
    assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, waiting).await, "completed");
    // The refusal was not remembered as a denial: a later sibling's identical call parks.
    let (later, _, _) = aw.parked().await;
    assert_eq!(run_status(&w.pool, later).await, "waiting");
    assert!(
        !request_text(w, w.llm.requests().len() - 1).contains(BACKLOG),
        "the backlog refusal is in no run's memory"
    );
}

// ------------------------------------------------------------------------------------------------ limits

fn limits(
    per_task: u32,
    per_user: u32,
    per_hour: u32,
) -> Option<kubeclaw_coordinator::turn::control::AgentRunLimits> {
    Some(kubeclaw_coordinator::turn::control::AgentRunLimits {
        capability_parked_per_task: per_task,
        capability_parked_per_user: per_user,
        capability_parks_per_hour: per_hour,
        ..Default::default()
    })
}

fn with_limits(
    events: Vec<Vec<StreamEvent>>,
    limits: Option<kubeclaw_coordinator::turn::control::AgentRunLimits>,
) -> Opts {
    Opts {
        events,
        limits,
        ..Opts::default()
    }
}

#[tokio::test]
async fn per_task_per_user_and_hourly_limits_refuse_with_the_backlog_text() {
    let call = || gated_call("g1", json!({"to": "a"}));

    // Per task (the default of 1): a second run under the same parent is refused at the gate, exact text, no request.
    let aw = approvals_world(
        with_limits(
            vec![call(), call(), reply("REPORT"), reply("REPORT"), call()],
            None,
        ),
        true,
    )
    .await;
    let w = &aw.w;
    let (a, id, sha) = aw.parked().await;
    let b = aw.start().await;
    aw.pass().await;
    assert_eq!(
        run_status(&w.pool, b).await,
        "completed",
        "the refused run goes on"
    );
    assert_eq!(
        requests(&w.pool).await.len(),
        1,
        "no request for the refused call"
    );
    assert!(
        request_text(w, 2).contains(BACKLOG),
        "{}",
        request_text(w, 2)
    );
    assert!(
        !request_text(w, 2).contains(&id.to_string()) && !request_text(w, 2).contains("pending"),
        "the text reveals nothing about the other approval"
    );
    assert!(approval_audit(&w.pool)
        .await
        .contains(&("approval_backlog".to_string(), "approval:gated".to_string())));
    // After the pending request is decided, the next call parks.
    assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, a).await, "completed");
    let (c, _, _) = aw.parked().await;
    assert_eq!(run_status(&w.pool, c).await, "waiting");

    // Per user (2 here) across the user's capability runs; a parked request of a run that is not capability-started is not counted.
    let aw = approvals_world(
        with_limits(
            vec![call(), call(), call(), reply("REPORT")],
            limits(4, 2, 100),
        ),
        true,
    )
    .await;
    let w = &aw.w;
    dh::park_run_rows(&w.pool, "alice", "api-run-marker").await;
    let (a, _, _) = aw.parked().await;
    let (b, _, _) = aw.parked().await;
    assert_eq!(
        (run_status(&w.pool, a).await, run_status(&w.pool, b).await),
        ("waiting".into(), "waiting".into())
    );
    let c = aw.start().await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, c).await, "completed");
    assert!(
        request_text(w, 3).contains(BACKLOG),
        "{}",
        request_text(w, 3)
    );
    assert_eq!(
        requests(&w.pool).await.len(),
        3,
        "the API run's request and the two parks; none for the refused call"
    );

    // Per hour (2 here) counts requests created in the last hour, decided or not.
    let aw = approvals_world(
        with_limits(
            vec![
                call(),
                reply("REPORT"),
                call(),
                reply("REPORT"),
                call(),
                reply("REPORT"),
            ],
            limits(4, 20, 2),
        ),
        true,
    )
    .await;
    let w = &aw.w;
    for _ in 0..2 {
        let (run, id, sha) = aw.parked().await;
        assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
        aw.pass().await;
        assert_eq!(run_status(&w.pool, run).await, "completed");
    }
    let c = aw.start().await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, c).await, "completed");
    assert_eq!(
        requests(&w.pool).await.len(),
        2,
        "no third request in the hour"
    );
    assert!(
        request_text(w, 5).contains(BACKLOG),
        "{}",
        request_text(w, 5)
    );
}

/// Makes `run` a model-started run of the same user (the way a `start_agent` run is stored), before it executes.
async fn make_model_started(pool: &PgPool, run: Uuid) {
    sqlx::query("UPDATE agent_run SET started_by = 'model', started_via = NULL WHERE id = $1")
        .bind(run)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_model_started_run_is_never_limited_by_the_capability_limits() {
    let call = || gated_call("g1", json!({"to": "a"}));
    let aw = approvals_world(
        with_limits(vec![call(), call(), call(), reply("REPORT")], None),
        true,
    )
    .await;
    let w = &aw.w;
    // The capability limits are full: one pending capability park under the parent (per task 1).
    let (a, _, _) = aw.parked().await;
    // A model-started run of the same user parks all the same.
    let model = aw.start().await;
    make_model_started(&w.pool, model).await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, model).await, "waiting", "never limited");
    // The control: a capability sibling is refused by the same limit.
    let capability = aw.start().await;
    aw.pass().await;
    assert_eq!(
        run_status(&w.pool, capability).await,
        "completed",
        "refused, and the run went on"
    );
    assert!(
        request_text(w, 3).contains(BACKLOG),
        "{}",
        request_text(w, 3)
    );
    assert_eq!(run_status(&w.pool, a).await, "waiting");
    let rows = requests(&w.pool).await;
    assert_eq!(
        rows.len(),
        2,
        "the capability run's request and the model run's: {rows:?}"
    );
    assert!(rows.iter().all(|(s, _)| s == "pending"), "{rows:?}");
}

// ------------------------------------------------------------------------------------------------ refused rows

#[tokio::test]
async fn refused_row_visibility_matrix() {
    let aw = approvals_world(
        opts(vec![
            gated_call("g1", json!({"to": "a"})),
            gated_call("g1", json!({"to": "a"})),
            reply("REPORT"),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let mut sse = Sse::open(aw.addr, &aw.alice_token, "/v1/approval-events")
        .await
        .expect("the stream opens");
    assert_eq!(sse.next().await.name, "snapshot");
    let (waiting, _refused_run) = race_two_siblings(&aw).await;
    let refused: Uuid =
        sqlx::query_scalar("SELECT id FROM approval_request WHERE state = 'refused'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let sha: String =
        sqlx::query_scalar("SELECT arguments_sha256 FROM approval_request WHERE id = $1")
            .bind(refused)
            .fetch_one(&w.pool)
            .await
            .unwrap();

    // The owner: 404 on get and decide, absent from the list, `status=refused` is not a status of hers.
    let (status, v) = aw.mine(&format!("/v1/approvals/{refused}")).await;
    assert_eq!(
        (status, v["code"].as_str()),
        (404, Some("not_found")),
        "{v}"
    );
    let (status, v) = aw.decide(refused, "approve", &sha).await;
    assert_eq!(
        (status, v["code"].as_str()),
        (404, Some("not_found")),
        "{v}"
    );
    let (_, all) = aw.mine("/v1/approvals?limit=100").await;
    assert!(!all.to_string().contains(&refused.to_string()), "{all}");
    let (status, v) = aw.mine("/v1/approvals?status=refused").await;
    assert_eq!(
        (status, v["code"].as_str()),
        (400, Some("invalid_status")),
        "{v}"
    );

    // A delegate with the decide scope: the same.
    let bob = admin_with_addr(&w.pool, aw.addr, "bob", "").await;
    dh::grant(&w.pool, "bob", "alice", &[Scope::ApprovalsDecide], "alice").await;
    let (status, v) = aw
        .get(&bob, &format!("/v1/delegated/approvals/{refused}"))
        .await;
    assert_eq!(
        (status, v["code"].as_str()),
        (404, Some("not_found")),
        "{v}"
    );
    let (status, v) = aw.delegated_decide(&bob, refused, "approve", &sha).await;
    assert_eq!(
        (status, v["code"].as_str()),
        (404, Some("not_found")),
        "{v}"
    );
    let (status, v) = aw.get(&bob, "/v1/delegated/approvals?limit=100").await;
    assert_eq!(status, 200, "{v}");
    assert!(!v.to_string().contains(&refused.to_string()), "{v}");
    let (status, v) = aw.get(&bob, "/v1/delegated/approvals?status=refused").await;
    assert_eq!(
        (status, v["code"].as_str()),
        (400, Some("invalid_status")),
        "{v}"
    );

    // The stream carried the parked request and nothing of the refused one; no event was ever written for it.
    let mut seen = Vec::new();
    while let dh::Next::Frame(f) = sse.poll_next(Duration::from_millis(700)).await {
        seen.push(f);
    }
    let created: Vec<&Frame> = seen
        .iter()
        .filter(|f| f.name == "approval.created")
        .collect();
    assert_eq!(created.len(), 1, "only the parked request was announced");
    assert!(!seen
        .iter()
        .any(|f| f.data.to_string().contains(&refused.to_string())));
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM approval_event WHERE approval_id = $1")
            .bind(refused)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(events, 0);

    // An operator sees it, with its status; deny of a refused row is `not_pending`.
    let op = admin_with_addr(&w.pool, aw.addr, "op", "admin").await;
    let (status, v) = aw.get(&op, "/admin/approvals?limit=100").await;
    assert_eq!(status, 200, "{v}");
    assert!(v.to_string().contains(&refused.to_string()), "{v}");
    let (status, v) = aw.get(&op, &format!("/admin/approvals/{refused}")).await;
    assert_eq!(
        (status, v["status"].as_str()),
        (200, Some("refused")),
        "{v}"
    );
    let (status, v) = aw
        .post(&op, &format!("/admin/approvals/{refused}/deny"), None)
        .await;
    assert_eq!(
        (status, v["code"].as_str(), v["status"].as_str()),
        (409, Some("not_pending"), Some("refused")),
        "{v}"
    );
    assert_eq!(
        aw.pending_of(waiting).await.0.to_string().len(),
        36,
        "the parked request is untouched"
    );

    // The retention prunes it like any resolved request.
    let pruned =
        kubeclaw_store::approval_request::prune_resolved_older_than(&w.pool, Duration::ZERO)
            .await
            .unwrap();
    assert!(pruned >= 1);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request WHERE id = $1")
        .bind(refused)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

// ------------------------------------------------------------------------------------------------ end of the wait

#[tokio::test]
async fn expiry_cancel_parent_end_and_erasure_end_the_waiting_run() {
    for case in ["expiry", "cancel", "parent_end", "erasure"] {
        let aw = approvals_world(
            opts(vec![gated_call("g1", json!({"to": "a"})), reply("REPORT")]),
            true,
        )
        .await;
        let w = &aw.w;
        let (run, id, _sha) = aw.parked().await;
        assert_eq!(
            notice_texts(&w.pool).await.len(),
            1,
            "{case}: the park announced itself"
        );
        match case {
            "expiry" => {
                sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1")
                    .bind(id)
                    .execute(&w.pool)
                    .await
                    .unwrap();
                aw.pass().await;
                // The model is told, and the run goes on to the end.
                assert_eq!(run_status(&w.pool, run).await, "completed", "{case}");
                assert!(
                    request_text(w, 1).contains(EXPIRED),
                    "{case}: {}",
                    request_text(w, 1)
                );
                assert_eq!(requests(&w.pool).await[0].0, "expired");
                assert_eq!(w.jobs.received_for("gated").len(), 0, "{case}");
                continue;
            }
            "cancel" => {
                let (status, _, v) = call(
                    &aw.h,
                    "POST",
                    &format!("{}/cancel", run_path(run)),
                    &aw.h.token(w),
                    None,
                )
                .await;
                assert_eq!(status, 202, "{v}");
            }
            "parent_end" => {
                kubeclaw_store::task::admin_cancel_task(&w.pool, w.parent.id, w.alice)
                    .await
                    .unwrap();
            }
            _ => {
                kubeclaw_store::conversation::erase_by_id(&w.pool, w.conv.0, w.alice)
                    .await
                    .unwrap();
            }
        }
        aw.pass().await;
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
                .bind(run)
                .fetch_optional(&w.pool)
                .await
                .unwrap();
        assert_ne!(
            status.as_deref(),
            Some("waiting"),
            "{case}: the run is no longer waiting"
        );
        assert_ne!(status.as_deref(), Some("pending"), "{case}");
        let rows = requests(&w.pool).await;
        assert!(
            rows.iter().all(|(s, _)| s != "pending" && s != "approved"),
            "{case}: the request is cancelled: {rows:?}"
        );
        assert!(aw.pending().await.is_empty(), "{case}");
        assert!(
            notice_texts(&w.pool).await.is_empty(),
            "{case}: the notice is gone"
        );
        assert_eq!(w.jobs.received_for("gated").len(), 0, "{case}: nothing ran");
    }
}

// ------------------------------------------------------------------------------------------------ the engine cannot decide

#[tokio::test]
async fn the_engine_task_token_is_rejected_on_every_approval_surface() {
    let aw = approvals_world(opts(script(json!({"to": "a"}))), true).await;
    let w = &aw.w;
    let (run, id, sha) = aw.parked().await;
    let task_token = aw.h.token(w);
    let decision = json!({"decision": "approve", "arguments_sha256": sha});
    let deny = json!({"decision": "deny", "arguments_sha256": sha});
    let surfaces: Vec<(&str, String, Option<&Value>)> = vec![
        ("GET", "/v1/approvals".into(), None),
        ("GET", format!("/v1/approvals/{id}"), None),
        (
            "POST",
            format!("/v1/approvals/{id}/decision"),
            Some(&decision),
        ),
        ("GET", "/v1/approval-events".into(), None),
        ("GET", "/v1/delegated/approvals".into(), None),
        ("GET", format!("/v1/delegated/approvals/{id}"), None),
        (
            "POST",
            format!("/v1/delegated/approvals/{id}/decision"),
            Some(&deny),
        ),
        ("GET", "/v1/delegated/approval-events".into(), None),
        ("GET", "/admin/approvals".into(), None),
        ("GET", format!("/admin/approvals/{id}"), None),
        ("POST", format!("/admin/approvals/{id}/deny"), None),
    ];
    for (method, path, body) in &surfaces {
        for as_bearer in [true, false] {
            let mut req = aw
                .http
                .request(method.parse().unwrap(), format!("http://{}{path}", aw.addr));
            req = if as_bearer {
                req.bearer_auth(&task_token)
            } else {
                req.header("x-kubeclaw-delegation", &task_token)
            };
            if let Some(b) = body {
                req = req.json(b);
            }
            let status = req.send().await.unwrap().status().as_u16();
            assert!(
                status == 401 || status == 403,
                "{method} {path} (bearer: {as_bearer}) answered {status} to the engine's token"
            );
        }
    }
    // Nothing changed: the request is still pending and its run waits.
    assert_eq!(requests(&w.pool).await, vec![("pending".to_string(), None)]);
    assert_eq!(run_status(&w.pool, run).await, "waiting");
    assert_eq!(
        aw.pending().await.len(),
        1,
        "control: the owner still sees it"
    );
}

// ------------------------------------------------------------------------------------------------ the gateway view

#[tokio::test]
async fn gateway_view_shows_waiting_and_the_id_and_wait_semantics_end_to_end() {
    let aw = approvals_world(
        Opts {
            hold_from: 1,
            ..opts(script(json!({"to": "a"})))
        },
        true,
    )
    .await;
    let (w, h) = (&aw.w, &aw.h);
    let (status, started) = h.start(w, None).await;
    assert_eq!(status, 202, "{started}");
    assert_eq!(
        started.get("pending_approval_id"),
        Some(&Value::Null),
        "{started}"
    );
    assert_eq!(started["approvals"], true, "{started}");
    assert_eq!(
        started.get("last_approval"),
        Some(&Value::Null),
        "{started}"
    );
    let run: Uuid = started["id"].as_str().unwrap().parse().unwrap();
    begin(w).await;
    w.gate.wait_entered(1).await;
    assert_eq!(run_status(&w.pool, run).await, "running");

    // A wait that starts on a running run returns when it parks.
    let open = spawn_get(h, h.token(w), format!("{}?wait=25", run_path(run)));
    wait_waiters(h, 1).await;
    w.gate.release();
    let ((status, _, v), elapsed) = tokio::time::timeout(WAIT, open)
        .await
        .expect("the wait returns")
        .unwrap();
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["status"], "waiting", "{v}");
    assert!(
        elapsed < Duration::from_secs(20),
        "it returned on the park, not at its timeout: {elapsed:?}"
    );
    idle(w).await;
    let (id, sha) = aw.pending_of(run).await;
    assert_eq!(v["pending_approval_id"], id.to_string());
    assert!(!v.to_string().contains("\"to\""), "no arguments: {v}");

    // `get` and the list show the same, and nothing else of the approval.
    let (_, _, got) = get_run(w, h, &run_path(run)).await;
    assert_eq!(
        (got["status"].as_str(), got["pending_approval_id"].as_str()),
        (Some("waiting"), Some(id.to_string().as_str()))
    );
    assert_eq!(got["approval_count"], 1, "{got}");
    let (status, _, list) = get_run(w, h, "/v1/agent-runs").await;
    assert_eq!(status, 200, "{list}");
    let item = list["data"]
        .as_array()
        .or_else(|| list["items"].as_array())
        .unwrap_or_else(|| panic!("a list: {list}"))
        .iter()
        .find(|i| i["id"] == run.to_string())
        .unwrap_or_else(|| panic!("the run is listed: {list}"))
        .clone();
    assert_eq!(
        (
            item["status"].as_str(),
            item["pending_approval_id"].as_str()
        ),
        (Some("waiting"), Some(id.to_string().as_str()))
    );
    assert_eq!(
        item.get("last_approval"),
        Some(&Value::Null),
        "the list carries it too: {item}"
    );

    // A wait that starts on a waiting run does not return at once: it blocks until the run is terminal.
    let mut open = spawn_get(h, h.token(w), format!("{}?wait=25", run_path(run)));
    wait_waiters(h, 1).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), &mut open)
            .await
            .is_err(),
        "a wait that starts on a waiting run blocks"
    );
    assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
    aw.pass().await;
    let ((status, _, v), _) = tokio::time::timeout(WAIT, open)
        .await
        .expect("the wait returns")
        .unwrap();
    assert_eq!(
        (status, v["status"].as_str()),
        (200, Some("completed")),
        "{v}"
    );
    assert!(v["pending_approval_id"].is_null(), "{v}");
    assert_eq!(
        (
            v["last_approval"]["id"].as_str(),
            v["last_approval"]["outcome"].as_str()
        ),
        (Some(id.to_string().as_str()), Some("approved")),
        "{v}"
    );
}

// ------------------------------------------------------------------------------------------------ the API channel

#[tokio::test]
async fn an_api_channel_parent_gets_no_notice_and_the_owner_decides_on_the_api() {
    let aw = approvals_world(opts(script(json!({"to": "a"}))), true).await;
    let w = &aw.w;
    let api = kubeclaw_store::registry::API_CHANNEL_INSTANCE;
    kubeclaw_store::registry::ensure_api_channel(&w.pool)
        .await
        .unwrap();
    for resource in [
        "capability:echo",
        "tool:kubeclaw/run_agent",
        "agent:general",
        "tool:plain",
        "tool:gated",
    ] {
        common::grant_both(&w.pool, &w.alice, api, resource).await;
        // The API channel is unverified: the operator widens the ceiling for what a capability's runs may use there.
        kubeclaw_test_support::fixtures::widen_unverified_ceiling(&w.pool, resource).await;
    }
    let parent =
        common::create_task_row(&w.pool, w.alice, api, "api-ref", "echo", "api-parent", None).await;
    let token = common::task_token(&aw.h.ring, &parent, "echo", 0);
    let (status, v) = aw.h.post(&token, None, &bg_body()).await;
    assert_eq!(status, 202, "{v}");
    let run: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    aw.pass().await;
    assert_eq!(run_status(&w.pool, run).await, "waiting");
    // No adapter can show a notice of the system API channel.
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_notice")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(notices, 0);
    // The owner decides on the API.
    let (id, sha) = aw.pending_of(run).await;
    let (_, got) = aw.mine(&format!("/v1/approvals/{id}")).await;
    assert_attribution(&got, parent.id.0, "api-parent");
    assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, run).await, "completed");
    assert_eq!(w.jobs.received_for("gated").len(), 1);
}

// ------------------------------------------------------------------------------------------------ deadline and caps

#[tokio::test]
async fn expiry_never_outlives_the_child_deadline_and_a_waiting_run_counts_toward_the_run_caps() {
    // The child's deadline (120 s) is shorter than the approval timeout: the request expires with the run.
    let aw = approvals_world(opts(script(json!({"to": "a"}))), true).await;
    let w = &aw.w;
    let (status, v) = aw
        .h
        .post(&aw.h.token(w), None, &json!({"profile": "general", "task": "scan", "background": true, "deadline_seconds": 120}))
        .await;
    assert_eq!(status, 202, "{v}");
    let run: Uuid = v["id"].as_str().unwrap().parse().unwrap();
    aw.pass().await;
    let (expires_ok, gap): (bool, f64) = sqlx::query_as(
        "SELECT a.expires_at <= t.deadline_at, EXTRACT(EPOCH FROM (t.deadline_at - a.expires_at))::float8 \
           FROM approval_request a JOIN task t ON t.id = $1",
    )
    .bind(run)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(expires_ok, "the expiry never outlives the child's deadline");
    assert!(gap < 2.0, "it is the deadline that bounds it: {gap}");

    // A waiting run still counts toward the per-task run cap ...
    let capped = approvals_world(
        Opts {
            limits: Some(kubeclaw_coordinator::turn::control::AgentRunLimits {
                max_per_task: 1,
                ..Default::default()
            }),
            ..opts(script(json!({"to": "a"})))
        },
        true,
    )
    .await;
    let w = &capped.w;
    let mut req = request(w, "one");
    req.approvals = true;
    let first = started(start(w, req).await).run.row.id;
    capped.pass().await;
    assert_eq!(run_status(&w.pool, first).await, "waiting");
    let outcome = start(w, request(w, "two")).await;
    assert!(
        matches!(
            outcome,
            kubeclaw_coordinator::turn::agent::capability_bg::BackgroundRunOutcome::TooManyRuns
        ),
        "{outcome:?}"
    );

    // ... and toward the user's 20 running tasks (the parent, 18 fillers and the waiting run make 20).
    let full = approvals_world(opts(script(json!({"to": "a"}))), true).await;
    let w = &full.w;
    let mut fillers = Vec::new();
    for i in 0..18 {
        fillers.push(common::running_task(&w.pool, w.alice, "c1", &format!("filler-{i}")).await);
    }
    let mut req = request(w, "one");
    req.approvals = true;
    let first = started(start(w, req).await).run.row.id;
    full.pass().await;
    assert_eq!(run_status(&w.pool, first).await, "waiting");
    let kubeclaw_coordinator::turn::agent::capability_bg::BackgroundRunOutcome::Capacity(text) =
        start(w, request(w, "two")).await
    else {
        panic!("expected Capacity");
    };
    assert_eq!(text, "too many running background tasks (limit 20)");
    kubeclaw_store::task::admin_cancel_task(&w.pool, fillers[0].id, w.alice)
        .await
        .unwrap();
    started(start(w, request(w, "three")).await);
}

// ------------------------------------------------------------------------------------------------ resume

/// Changes what an approved parked call was bound to (its reasons), on the run and on the request, so the approval no longer covers
/// the call the resume re-derives.
async fn change_what_was_approved(pool: &PgPool, run: Uuid, approval: Uuid) {
    sqlx::query("UPDATE agent_run SET parked_call = jsonb_set(parked_call, '{reasons}', '[\"something_else\"]'::jsonb) WHERE id = $1")
        .bind(run)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE approval_request SET reasons = '[\"something_else\"]'::jsonb WHERE id = $1",
    )
    .bind(approval)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_approved_call_is_not_rechecked_against_a_later_sibling_denial_but_a_changed_digest_reparks_and_is_checked(
) {
    let call = || gated_call("g1", json!({"to": "a"}));

    // An approved call is not re-checked against a sibling denial made after it parked: its owner decided that exact call.
    let aw = approvals_world(
        roomy(vec![call(), call(), reply("REPORT"), reply("REPORT")]),
        true,
    )
    .await;
    let w = &aw.w;
    let (r, s) = (aw.start().await, aw.start().await);
    aw.pass().await;
    let ((id_r, sha_r), (id_s, sha_s)) = (aw.pending_of(r).await, aw.pending_of(s).await);
    assert_eq!(aw.decide(id_s, "deny", &sha_s).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, s).await, "completed");
    assert_eq!(aw.decide(id_r, "approve", &sha_r).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, r).await, "completed");
    assert_eq!(
        w.jobs.received_for("gated").len(),
        1,
        "the approved call ran despite the sibling's denial of the same tool"
    );

    // A changed call is not the approved one: it parks again, and the pre-check applies to it (limits clear here).
    let aw = approvals_world(roomy(vec![call(), reply("REPORT")]), true).await;
    let w = &aw.w;
    let (r, id, sha) = aw.parked().await;
    assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
    change_what_was_approved(&w.pool, r, id).await;
    aw.pass().await;
    assert_eq!(run_status(&w.pool, r).await, "waiting", "parked again");
    assert_eq!(
        w.jobs.received_for("gated").len(),
        0,
        "the approval does not cover the changed call"
    );
    let rows = requests(&w.pool).await;
    assert_eq!(
        (rows[0].0.as_str(), rows[1].0.as_str()),
        ("approved", "pending"),
        "{rows:?}"
    );

    // The same with the hourly limit reached by a sibling's park meanwhile: the new call is refused at the gate, not parked.
    let aw = approvals_world(
        with_limits(vec![call(), call(), reply("REPORT")], limits(4, 20, 2)),
        true,
    )
    .await;
    let w = &aw.w;
    let (r, id, sha) = aw.parked().await;
    let (sibling, _, _) = aw.parked().await;
    assert_eq!(aw.decide(id, "approve", &sha).await.0, 200);
    change_what_was_approved(&w.pool, r, id).await;
    aw.pass().await;
    assert_eq!(
        run_status(&w.pool, r).await,
        "completed",
        "the changed call was refused and the run went on"
    );
    assert!(
        request_text(w, 2).contains(BACKLOG),
        "{}",
        request_text(w, 2)
    );
    assert_eq!(requests(&w.pool).await.len(), 2, "no third request");
    assert_eq!(run_status(&w.pool, sibling).await, "waiting");
}

#[tokio::test]
async fn opt_in_removed_mid_run_keeps_the_run_and_its_request() {
    let call = |to: &str| gated_call("g1", json!({"to": to}));
    let aw = approvals_world(
        roomy(vec![
            call("x"),
            call("z"),
            reply("REPORT"),
            call("y"),
            reply("REPORT"),
        ]),
        true,
    )
    .await;
    let w = &aw.w;
    let (r, s) = (aw.start().await, aw.start().await);
    aw.pass().await;
    assert_eq!(
        (run_status(&w.pool, r).await, run_status(&w.pool, s).await),
        ("waiting".into(), "waiting".into())
    );

    // The operator removes the opt-in. The runs keep their stored flag and their pending requests; they stay decidable.
    set_uses(w, agents_uses(false)).await;
    for run in [r, s] {
        let reachable: bool =
            sqlx::query_scalar("SELECT approval_reachable FROM agent_run WHERE id = $1")
                .bind(run)
                .fetch_one(&w.pool)
                .await
                .unwrap();
        assert!(reachable, "the stored flag is read from the row");
        assert_eq!(run_status(&w.pool, run).await, "waiting");
        let (_, _, view) = get_run(w, &aw.h, &run_path(run)).await;
        assert_eq!(view["approvals"], true, "{view}");
    }
    assert_eq!(aw.pending().await.len(), 2);

    // A later execution of the same run still goes through the capability gate. The sibling is denied; the run's approved call runs
    // (it is not re-checked) and its NEXT gated call, in the later execution, is refused from the sibling's denial. A run that was not
    // gated by the stored `started_by` would have parked it instead.
    let ((id_s, sha_s), (id_r, sha_r)) = (aw.pending_of(s).await, aw.pending_of(r).await);
    assert_eq!(aw.decide(id_s, "deny", &sha_s).await.0, 200);
    aw.pass().await;
    assert_eq!(
        run_status(&w.pool, s).await,
        "completed",
        "a resume of an opted-out manifest still completes"
    );
    assert_eq!(aw.decide(id_r, "approve", &sha_r).await.0, 200);
    aw.pass().await;
    assert_eq!(run_status(&w.pool, r).await, "completed");
    assert_eq!(
        w.jobs.received_for("gated").len(),
        1,
        "only the approved call ran"
    );
    assert!(
        request_text(w, 4).contains(DECLINED),
        "the later call was refused: {}",
        request_text(w, 4)
    );
    assert_eq!(
        requests(&w.pool).await.len(),
        2,
        "the later call raised no request"
    );
    let audit = approval_audit(&w.pool).await;
    assert!(
        audit.iter().any(|(r, _)| r == "repeat_declined"),
        "{audit:?}"
    );
}

// ------------------------------------------------------------------------------------------------ gate store error

#[tokio::test]
async fn a_pre_check_store_error_is_refused_cannot_wait_and_creates_no_request() {
    // The pre-check reads `approval_request.arguments_sha256` (nothing else of a running run does). While the run is held at its
    // model request, that column is renamed: the pre-check's query fails, deterministically, and the call must be refused as
    // `cannot_wait` (fail closed) with no request row. The column is restored while the run is held at its next request.
    let aw = approvals_world(
        Opts {
            hold_from: 1,
            ..opts(script(json!({"to": "a"})))
        },
        true,
    )
    .await;
    let w = &aw.w;
    let run = aw.start().await;
    begin(w).await;
    w.gate.wait_entered(1).await;
    sqlx::query(
        "ALTER TABLE approval_request RENAME COLUMN arguments_sha256 TO arguments_sha256_poisoned",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    w.gate.hold_from(2);
    w.gate.wait_entered(2).await;
    sqlx::query(
        "ALTER TABLE approval_request RENAME COLUMN arguments_sha256_poisoned TO arguments_sha256",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    w.gate.release();
    idle(w).await;
    assert_eq!(
        run_status(&w.pool, run).await,
        "completed",
        "the refused call does not end the run"
    );
    assert!(requests(&w.pool).await.is_empty(), "no request row");
    assert_eq!(
        approval_audit(&w.pool).await,
        vec![("cannot_wait".to_string(), "approval:gated".to_string())]
    );
    assert!(
        request_text(w, 1).contains(CANNOT_WAIT),
        "{}",
        request_text(w, 1)
    );
    assert_eq!(w.jobs.received_for("gated").len(), 0);
}

// ------------------------------------------------------------------------------------------------ the key drift

#[test]
fn stored_key_agrees_with_live_key_for_every_reasons_shape() {
    use kubeclaw_coordinator::turn::approval::{arguments_sha256, canonical_args, ApprovalKey};
    let canon = canonical_args(&json!({"to": "a"}));
    let digest = arguments_sha256(&canon);
    let ask = json!({"kind": "guard_ask", "guard": "g"});
    // (what the live gate computes as `statically_gated`, the stored reasons of the request that call raised)
    let shapes: Vec<(bool, Value)> = vec![
        (true, json!([{"kind": "requires_approval"}])),
        (true, json!([{"kind": "approval_tools"}])),
        (
            true,
            json!([{"kind": "requires_approval"}, {"kind": "egress_profile"}]),
        ),
        (false, json!([ask.clone()])),
        (
            false,
            json!([ask.clone(), {"kind": "guard_ask", "guard": "h", "message": "m"}]),
        ),
        (true, json!([{"kind": "requires_approval"}, ask.clone()])),
        (true, json!([{"kind": "approval_tools"}, ask.clone()])),
    ];
    for (static_gate, reasons) in &shapes {
        assert_eq!(
            ApprovalKey::live(*static_gate, "gated", &canon),
            ApprovalKey::stored("gated", &digest, reasons),
            "{reasons}"
        );
    }
    // A sandbox call is always keyed per call, however it is gated (the live gate passes `false` for it).
    for reasons in [
        json!([{"kind": "sandbox_approval"}]),
        json!([{"kind": "sandbox_approval"}, {"kind": "egress_profile"}]),
        json!([{"kind": "sandbox_approval"}, ask.clone()]),
    ] {
        assert_eq!(
            ApprovalKey::live(false, "kubeclaw/sandbox_exec", &canon),
            ApprovalKey::stored("kubeclaw/sandbox_exec", &digest, &reasons),
            "{reasons}"
        );
    }
    // A rewritten call: the key follows the rewritten arguments' digest (the stored digest), never the model's.
    let rewritten = canonical_args(&json!({"to": "rewritten"}));
    assert_eq!(
        ApprovalKey::live(false, "gated", &rewritten),
        ApprovalKey::stored("gated", &arguments_sha256(&rewritten), &json!([ask])),
    );
    assert_ne!(
        ApprovalKey::live(false, "gated", &rewritten),
        ApprovalKey::stored(
            "gated",
            &digest,
            &json!([{"kind": "guard_ask", "guard": "g"}])
        ),
        "other arguments, other key"
    );
}
