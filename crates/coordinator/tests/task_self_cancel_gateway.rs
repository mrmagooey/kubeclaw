//! `POST /v1/tasks/:external_id/cancel`: a capability cancels its own running task
//! (docs/specs/2026-12-29-v2-capability-self-cancel.md 4.1). The real gateway router over a real Postgres, driven over
//! HTTP. The world is the shared task world of `common` (alice granted `capability:echo` on `chan-1`, conversation `c1`,
//! capability `echo` declaring tasks, its service principal `svc:echo` holding the service token).
mod common;
use common::{
    completed_task, gateway_code, grant_both, rich_deps, running_task, seed_capability_with_uses,
    task_world, RecordingSink,
};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::activity::{
    ActivityConfig, ActivityHub, ActivityTurn, ConversationKind, EntryInfo, EntryKind, EventBody,
    PublishedItem,
};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::output_rules::{OutputRules, WITHHELD};
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::{task_header, task_tick_and_wait};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::{append_message, ConversationId};
use kubeclaw_store::task::{self, DeliveryStatus, ResultFiltered, TaskId, TaskRow, TaskStatus};
use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);

const READ_KEYS: [&str; 6] = [
    "actor",
    "deadline_at",
    "end_reason",
    "ended_at",
    "external_id",
    "status",
];

struct W {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    hub: Arc<ActivityHub>,
    user: PrincipalId,
    svc: PrincipalId,
    conv: ConversationId,
    token: String,
    _entry: ActivityTurn,
    _g: kubeclaw_test_support::Guard,
}

fn svc_claims(svc: Uuid, capability: &str) -> DelegationClaims {
    DelegationClaims {
        tree: None,
        cid: None,
        agent_run: None,
        guard_hops: None,
        sub: svc.to_string(),
        via: format!("capability:{capability}"),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(0),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

/// The world with the gateway's tool output rules set to `rules` (`None`: never set, the fail-closed handle).
async fn world_with(rules: Option<Arc<OutputRules>>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true, "llm": true}), true).await;
    let ring = KeyRing::generate("k1");
    let state = Arc::new(
        GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None)
                .unwrap()
                .with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap(),
    );
    if let Some(rules) = rules {
        state.set_output_rules(rules);
    }
    let hub = ActivityHub::new(ActivityConfig::default());
    state.set_activity(hub.clone());
    // The origin turn of every task `running_task` creates.
    let entry = hub.open(EntryInfo {
        turn_id: "turn-0".into(),
        kind: EntryKind::Inbound,
        parent_turn_id: None,
        run: None,
        owner: t.principal,
        owner_name: None,
        owner_integration: false,
        conversation_id: t.conv.0,
        channel_instance: "chan-1".into(),
        conversation_ref: "c1".into(),
        conversation_kind: ConversationKind::Direct,
        model: "m".into(),
        context_window_tokens: 1000,
        detail_allowed: true,
        members_allowed: false,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let token = ring
        .mint_delegation(&svc_claims(t.svc.0, "echo"), Duration::from_secs(3600))
        .unwrap();
    W {
        addr,
        pool,
        ring,
        hub,
        user: t.principal,
        svc: t.svc,
        conv: t.conv,
        token,
        _entry: entry,
        _g: g,
    }
}

async fn world() -> W {
    world_with(Some(OutputRules::empty())).await
}

async fn running(w: &W, ext: &str) -> TaskRow {
    running_task(&w.pool, w.user, "c1", ext).await
}

async fn row_of(w: &W, id: TaskId) -> TaskRow {
    task::get_task(&w.pool, id).await.unwrap().unwrap()
}

async fn send(
    w: &W,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&[u8]>,
) -> (u16, String, reqwest::header::HeaderMap) {
    let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut req = reqwest::Client::new().request(m, format!("http://{}{path}", w.addr));
    if let Some(t) = token {
        req = req.header("x-kubeclaw-delegation", t);
    }
    if let Some(b) = body {
        req = req
            .header("content-type", "application/json")
            .body(b.to_vec());
    }
    let resp = tokio::time::timeout(HANG, req.send())
        .await
        .expect("no hang")
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, resp.text().await.unwrap(), headers)
}

/// `POST /v1/tasks/<ext>/cancel` with the service token and `body`; a `200` must carry `Cache-Control: no-store`.
async fn cancel(w: &W, ext: &str, body: &str) -> (u16, String) {
    let (s, b, h) = send(
        w,
        "POST",
        &format!("/v1/tasks/{ext}/cancel"),
        Some(&w.token),
        Some(body.as_bytes()),
    )
    .await;
    if s == 200 {
        assert_eq!(h.get("cache-control").unwrap(), "no-store");
    }
    (s, b)
}

async fn complete(w: &W, ext: &str) -> (u16, String) {
    let body = json!({"content": [{"type": "text", "text": "done"}], "isError": false}).to_string();
    let (s, b, _) = send(
        w,
        "POST",
        &format!("/v1/tasks/{ext}/complete"),
        Some(&w.token),
        Some(body.as_bytes()),
    )
    .await;
    (s, b)
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn message(body: &str) -> String {
    serde_json::from_str::<Value>(body).unwrap()["error"]["message"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn count(w: &W, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&w.pool).await.unwrap()
}

async fn probes(w: &W) -> i64 {
    count(
        w,
        "SELECT count(*) FROM authz_audit WHERE resource = 'task-probe:echo' AND verdict = 'deny'",
    )
    .await
}

async fn cancel_audits(w: &W) -> i64 {
    count(
        w,
        "SELECT count(*) FROM authz_audit WHERE reason = 'task cancelled by capability'",
    )
    .await
}

/// An agent child task under `parent` (the shape the agent-runs route writes).
async fn agent_child(w: &W, parent: &TaskRow) -> (TaskId, String) {
    let id = Uuid::new_v4();
    let ext = format!("agent:{id}");
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'echo', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-0', 'child', now() + interval '1 hour', $5)",
    )
    .bind(id)
    .bind(&ext)
    .bind(w.user.0)
    .bind(w.conv.0)
    .bind(parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    (TaskId(id), ext)
}

/// The `400` texts in the order the parse judges them, each with a body that trips it (and, after the first, also a
/// later fault, which must lose).
const BAD_BODIES: [(&str, &str); 6] = [
    (
        "{\"reason\": ",
        "invalid_request_error: body is not valid JSON",
    ),
    (
        "[{\"reason\": \"x\"}]",
        "invalid_request_error: body must be a JSON object",
    ),
    (
        "{\"reason\": \"x\", \"reason\": 1}",
        "invalid_request_error: duplicate keys in the request body",
    ),
    (
        "{\"reason\": 1, \"why\": \"x\"}",
        "invalid_request_error: unknown field in the request body",
    ),
    (
        "{\"reason\": null}",
        "invalid_request_error: reason must be a string",
    ),
    (
        "{\"reason\": \"   \"}",
        "invalid_request_error: reason must be 1 to 200 characters with no control characters",
    ),
];

/// An audit row: principal, verb, resource, verdict, `via`.
type AuditRow = (Option<Uuid>, String, String, String, Option<String>);

#[tokio::test]
async fn cancel_with_and_without_a_reason_answers_the_read_object() {
    let w = world().await;
    let mut rx = w.hub.subscribe();
    let with = running(&w, "t-1").await;
    let (s, b) = cancel(&w, "t-1", r#"{"reason": "  upstream gone  "}"#).await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(keys(&v), READ_KEYS);
    assert_eq!(v["external_id"], "t-1");
    assert_eq!(v["status"], "cancelled");
    assert_eq!(v["end_reason"], "cancelled");
    assert_eq!(v["actor"], "capability");
    assert!(v["ended_at"].is_string(), "{v}");
    assert_eq!(v["deadline_at"], with.deadline_at.to_rfc3339());
    assert!(
        !b.contains("upstream"),
        "the answer never carries the reason: {b}"
    );
    let r = row_of(&w, with.id).await;
    assert_eq!(r.status, TaskStatus::Cancelled);
    assert_eq!(r.cancel_reason.as_deref(), Some("cancelled"));
    assert_eq!(r.cancelled_by.as_deref(), Some("capability-self:echo"));
    assert_eq!(r.cancel_note.as_deref(), Some("upstream gone"), "trimmed");
    assert_eq!(
        r.result_filtered,
        ResultFiltered::None,
        "no rule matched the reason"
    );
    assert_eq!(r.delivery, DeliveryStatus::Pending);
    assert!(r.next_attempt_at.is_some() && r.cap_notified_at.is_some());
    assert_eq!(v["ended_at"], r.ended_at.unwrap().to_rfc3339());
    // The one audit row, written by the store in the cancel's transaction.
    let audit: Vec<AuditRow> = sqlx::query_as(
        "SELECT principal, verb, resource, verdict, via FROM authz_audit WHERE reason = 'task cancelled by capability'",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        audit,
        vec![(
            Some(w.user.0),
            "invoke".to_string(),
            format!("task:{}", with.id.0),
            "allow".to_string(),
            Some("capability:echo".to_string())
        )]
    );
    // Without a reason: an empty body and an empty object.
    for (ext, body) in [("t-2", ""), ("t-3", "{}")] {
        let row = running(&w, ext).await;
        let (s, b) = cancel(&w, ext, body).await;
        assert_eq!(s, 200, "{ext}: {b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(
            (v["status"].as_str(), v["actor"].as_str()),
            (Some("cancelled"), Some("capability"))
        );
        let r = row_of(&w, row.id).await;
        assert_eq!(r.cancel_note, None, "{ext}");
        assert_eq!(r.result_filtered, ResultFiltered::None, "{ext}");
        assert_eq!(r.cancelled_by.as_deref(), Some("capability-self:echo"));
        assert_eq!(r.delivery, DeliveryStatus::Pending);
    }
    assert_eq!(cancel_audits(&w).await, 3);
    // The task's activity settles on its origin entry.
    let mut settled = Vec::new();
    while let Ok(p) = rx.try_recv() {
        if let PublishedItem::Event(e) = &p.item {
            if let EventBody::TaskSettled { task_id, status } = &e.body {
                settled.push((*task_id, status.clone()));
            }
        }
    }
    assert!(
        settled.contains(&(with.id.0, "cancelled".to_string())),
        "{settled:?}"
    );
    assert_eq!(settled.len(), 3, "{settled:?}");
}

#[tokio::test]
async fn cancel_refusals_match_extend() {
    let w = world().await;
    let t1 = running(&w, "t-1").await;
    let path = "/v1/tasks/t-1/cancel";
    let body = Some(&b"{}"[..]);
    assert_eq!(send(&w, "POST", path, None, body).await.0, 401, "no token");
    assert_eq!(send(&w, "POST", path, Some("garbage"), body).await.0, 401);
    let turn = w
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: Some(DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: w.user.0.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Turn,
                turn_id: Some("t".into()),
                channel_instance: Some("chan-1".into()),
                conversation_ref: Some("c1".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap();
    let (s, b, _) = send(&w, "POST", path, Some(&turn), body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let mut deep = svc_claims(w.svc.0, "echo");
    deep.depth = 2;
    let deep = w
        .ring
        .mint_delegation(&deep, Duration::from_secs(60))
        .unwrap();
    let (s, b, _) = send(&w, "POST", path, Some(&deep), body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let (s, b, _) = send(
        &w,
        "POST",
        "/v1/tasks/bad%20id/cancel",
        Some(&w.token),
        body,
    )
    .await;
    assert_eq!(s, 400, "{b}");
    for method in ["GET", "PUT", "DELETE"] {
        let (s, b, _) = send(&w, method, path, Some(&w.token), None).await;
        assert_eq!(
            (s, gateway_code(&b).as_str()),
            (405, "method_not_allowed"),
            "{method}: {b}"
        );
    }
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, b, _) = send(&w, "POST", path, Some(&w.token), body).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"));
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(row_of(&w, t1.id).await.status, TaskStatus::Running);
    // Control: restored, the same call succeeds.
    assert_eq!(cancel(&w, "t-1", "{}").await.0, 200);
}

#[tokio::test]
async fn the_400_table_writes_nothing_and_reads_no_row() {
    let w = world().await;
    let t = running(&w, "t-1").await;
    let audits = count(&w, "SELECT count(*) FROM authz_audit").await;
    for ext in ["t-1", "never-existed"] {
        for (body, text) in BAD_BODIES {
            let (s, b) = cancel(&w, ext, body).await;
            assert_eq!((s, message(&b).as_str()), (400, text), "{ext} {body}");
        }
        // Invalid UTF-8 inside a string is not JSON.
        let (s, b, _) = send(
            &w,
            "POST",
            &format!("/v1/tasks/{ext}/cancel"),
            Some(&w.token),
            Some(b"{\"reason\": \"\xff\xfe\"}"),
        )
        .await;
        assert_eq!((s, message(&b).as_str()), (400, BAD_BODIES[0].1), "{ext}");
        // Over the 4 KiB cap.
        let big = format!("{{\"reason\": \"{}\"}}", "x".repeat(5000));
        assert_eq!(cancel(&w, ext, &big).await.0, 413, "{ext}");
    }
    let r = row_of(&w, t.id).await;
    assert_eq!((r.status, r.cancel_note), (TaskStatus::Running, None));
    assert_eq!(r.delivery, DeliveryStatus::None);
    // No row was read: the unknown id never reached the 404 (no probe row) and nothing at all was audited.
    assert_eq!(probes(&w).await, 0);
    assert_eq!(count(&w, "SELECT count(*) FROM authz_audit").await, audits);
    // Control: a valid body cancels.
    assert_eq!(cancel(&w, "t-1", r#"{"reason": "x"}"#).await.0, 200);
}

#[tokio::test]
async fn foreign_job_child_erased_and_unknown_ids_are_one_empty_404() {
    let w = world().await;
    seed_capability_with_uses(
        &w.pool,
        "other",
        "http://other.test/mcp",
        json!({"tasks": true}),
    )
    .await;
    grant_both(&w.pool, &w.user, "chan-1", "capability:other").await;
    common::create_task_row(&w.pool, w.user, "chan-1", "c1", "other", "theirs", None).await;
    let job_id = Uuid::new_v4();
    let job_ext = task::job_external_id(job_id);
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'job', 'echo', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-0', 'job', now() + interval '1 hour')",
    )
    .bind(job_id)
    .bind(&job_ext)
    .bind(w.user.0)
    .bind(w.conv.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let parent = running(&w, "parent").await;
    let (_, child_ext) = agent_child(&w, &parent).await;
    let erased = running(&w, "erased-one").await;
    sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancel_reason = 'cancelled', \
         cancelled_by = 'system:principal_erased' WHERE id = $1",
    )
    .bind(erased.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let erased_ref = running(&w, "erased-two").await;
    sqlx::query("UPDATE task SET conversation_ref = 'erased:principal' WHERE id = $1")
        .bind(erased_ref.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let snapshot = || {
        let pool = w.pool.clone();
        async move {
            sqlx::query_as::<_, (String, String, String, Option<String>)>(
                "SELECT external_id, status, delivery_status, cancel_note FROM task ORDER BY external_id",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let before = snapshot().await;
    let pairs = |h: &reqwest::header::HeaderMap| {
        let mut n: Vec<(String, Vec<u8>)> = h
            .iter()
            .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
            .filter(|(k, _)| k != "date")
            .collect();
        n.sort();
        n
    };
    let mut seen = Vec::new();
    for ext in [
        "erased-one",
        "theirs",
        job_ext.as_str(),
        child_ext.as_str(),
        "erased-two",
        "never-existed",
        "self",
    ] {
        let (s, b, h) = send(&w, "GET", &format!("/v1/tasks/{ext}"), Some(&w.token), None).await;
        assert_eq!((s, b.as_str()), (404, ""), "read {ext}");
        seen.push(pairs(&h));
        for body in ["", r#"{"reason": "x"}"#] {
            let (s, b, h) = send(
                &w,
                "POST",
                &format!("/v1/tasks/{ext}/cancel"),
                Some(&w.token),
                Some(body.as_bytes()),
            )
            .await;
            assert_eq!((s, b.as_str()), (404, ""), "cancel {ext} {body}");
            seen.push(pairs(&h));
        }
        // The first probe took the capability's one slot of the minute; nothing after it writes a row.
        assert_eq!(probes(&w).await, 1, "one shared probe row after {ext}");
    }
    assert!(seen.windows(2).all(|p| p[0] == p[1]), "{seen:?}");
    assert_eq!(snapshot().await, before, "nothing was written");
    assert_eq!(cancel_audits(&w).await, 0);
    // Control: its own live id is 200.
    assert_eq!(cancel(&w, "parent", "{}").await.0, 200);
}

/// What a refused cancel must leave unchanged: id, status, cause, note, delivery, end time.
type EndedRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<chrono::DateTime<chrono::Utc>>,
);

#[tokio::test]
async fn an_ended_or_overdue_task_is_409_and_unchanged() {
    let w = world().await;
    completed_task(
        &w.pool,
        w.user,
        "c1",
        "done",
        json!([{"type": "text", "text": "r"}]),
        false,
    )
    .await;
    completed_task(
        &w.pool,
        w.user,
        "c1",
        "failed",
        json!([{"type": "text", "text": "r"}]),
        true,
    )
    .await;
    running(&w, "before").await;
    assert_eq!(cancel(&w, "before", r#"{"reason": "first"}"#).await.0, 200);
    let by_user = running(&w, "by-user").await;
    task::cancel_owned_task(&w.pool, w.user, "chan-1", "c1", by_user.id)
        .await
        .unwrap();
    let by_admin = running(&w, "by-admin").await;
    task::admin_cancel_task(&w.pool, by_admin.id, w.user)
        .await
        .unwrap();
    let swept = running(&w, "swept").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 minute' WHERE id = $1")
        .bind(swept.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    task::timeout_overdue(&w.pool, 10).await.unwrap();
    assert_eq!(row_of(&w, swept.id).await.status, TaskStatus::TimedOut);
    let late = running(&w, "late").await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(late.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let snapshot = || {
        let pool = w.pool.clone();
        async move {
            sqlx::query_as::<_, EndedRow>(
                "SELECT external_id, status, cancelled_by, cancel_note, delivery_status, ended_at FROM task ORDER BY external_id",
            )
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let before = snapshot().await;
    let audits = count(&w, "SELECT count(*) FROM authz_audit").await;
    // The complete route's 409 body on an ended row: the same refusal.
    let (cs, complete_body) = complete(&w, "by-user").await;
    assert_eq!(
        (cs, gateway_code(&complete_body).as_str()),
        (409, "task_not_running")
    );
    for ext in [
        "done", "failed", "before", "by-user", "by-admin", "swept", "late",
    ] {
        for body in ["", r#"{"reason": "again"}"#] {
            let (s, b) = cancel(&w, ext, body).await;
            assert_eq!(
                (s, b.as_str()),
                (409, complete_body.as_str()),
                "{ext} {body}"
            );
        }
    }
    assert_eq!(snapshot().await, before, "no write");
    assert_eq!(count(&w, "SELECT count(*) FROM authz_audit").await, audits);
    // The overdue row is still running (the sweep owns the deadline) and its read is timed out.
    assert_eq!(row_of(&w, late.id).await.status, TaskStatus::Running);
}

#[tokio::test]
async fn cancel_and_complete_race_over_http_has_one_winner() {
    let w = world().await;
    for i in 0..40u64 {
        let ext = format!("race-{i}");
        let row = running(&w, &ext).await;
        // The cancel's head start shrinks to a lag, so both orders are exercised.
        let lag = Duration::from_micros((i % 20) * 100);
        let ((cs, cb), (ps, pb)) = tokio::join!(
            async {
                tokio::time::sleep(lag).await;
                cancel(&w, &ext, r#"{"reason": "racing"}"#).await
            },
            complete(&w, &ext)
        );
        let r = row_of(&w, row.id).await;
        match (cs, ps) {
            (200, 409) => {
                assert_eq!(gateway_code(&pb), "task_not_running", "{pb}");
                assert_eq!(r.status, TaskStatus::Cancelled, "{ext}");
                assert_eq!(r.delivery, DeliveryStatus::Pending);
            }
            (409, 202) => {
                assert_eq!(gateway_code(&cb), "task_not_running", "{cb}");
                assert_eq!(r.status, TaskStatus::Completed, "{ext}");
                assert_eq!(r.cancel_note, None);
            }
            other => panic!("{ext}: exactly one winner, got {other:?}: {cb} / {pb}"),
        }
    }
    // A retry after a lost answer is the 409 too.
    assert_eq!(cancel(&w, "race-0", "{}").await.0, 409);
}

#[tokio::test]
async fn the_read_and_the_list_show_the_cancel() {
    let w = world().await;
    running(&w, "t-1").await;
    running(&w, "t-2").await;
    assert_eq!(
        cancel(&w, "t-1", r#"{"reason": "not needed"}"#).await.0,
        200
    );
    let (s, b, _) = send(&w, "GET", "/v1/tasks/t-1", Some(&w.token), None).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        (
            v["status"].as_str(),
            v["end_reason"].as_str(),
            v["actor"].as_str()
        ),
        (Some("cancelled"), Some("cancelled"), Some("capability"))
    );
    assert!(!b.contains("not needed"), "{b}");
    let (s, b, _) = send(
        &w,
        "GET",
        "/v1/tasks?status=cancelled",
        Some(&w.token),
        None,
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let v: Value = serde_json::from_str(&b).unwrap();
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{v}");
    assert_eq!(items[0]["external_id"], "t-1");
    assert_eq!(items[0]["actor"], "capability");
    let (_, b, _) = send(&w, "GET", "/v1/tasks?status=running", Some(&w.token), None).await;
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["items"][0]["external_id"], "t-2");
}

#[tokio::test]
async fn a_self_cancel_ends_the_childrens_runs_and_sends_the_asker_no_notice() {
    let w = world().await;
    let notices = || {
        let mut out = String::new();
        kubeclaw_coordinator::task::cap_notice::render(&mut out);
        out.lines()
            .filter(|l| l.starts_with("kubeclaw_capability_cancel_notices_total{"))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let parent = running(&w, "parent").await;
    let (kid, _) = agent_child(&w, &parent).await;
    assert_eq!(
        cancel(&w, "parent", r#"{"reason": "abandoned"}"#).await.0,
        200
    );
    let k = row_of(&w, kid).await;
    assert_eq!(k.status, TaskStatus::Cancelled);
    assert_eq!(k.cancel_reason.as_deref(), Some("parent_ended"));
    assert_eq!(k.delivery, DeliveryStatus::None);
    let p = row_of(&w, parent.id).await;
    assert!(p.cap_notified_at.is_some());
    assert_eq!(p.cap_notify_attempts, 0);
    assert!(task::pending_capability_notices(&w.pool, 10)
        .await
        .unwrap()
        .is_empty());
    // A notice pass sends the asker nothing and counts nothing.
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let deps = rich_deps(
        w.pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        cap.clone(),
        Arc::new(RecordingSink::default()),
    );
    let counted = notices();
    kubeclaw_coordinator::task::sweep::sweep(&deps)
        .await
        .unwrap();
    assert!(cap.task_notices().is_empty(), "{:?}", cap.task_notices());
    assert_eq!(notices(), counted);
    // Control: a task the user cancels is still noticed to its capability.
    let control = running(&w, "control").await;
    task::cancel_owned_task(&w.pool, w.user, "chan-1", "c1", control.id)
        .await
        .unwrap();
    kubeclaw_coordinator::task::sweep::sweep(&deps)
        .await
        .unwrap();
    let sent = cap.task_notices();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].2, "control");
}

fn rule(name: &str, kind: &str, value: &str, action: &str, tools: &[&str]) -> ToolOutputRule {
    ToolOutputRule {
        name: name.to_string(),
        matcher: Matcher {
            kind: kind.to_string(),
            value: value.to_string(),
        },
        action: action.to_string(),
        tools: tools.iter().map(|t| t.to_string()).collect(),
        label: Some("Key".to_string()),
        rich: "keep".to_string(),
        enabled: true,
        apply_to_nested: false,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

/// A running task of `echo` whose origin tool is `tool` (the rules select `echo__<tool>`).
async fn running_from(w: &W, ext: &str, tool: &str) -> TaskRow {
    let row = running(w, ext).await;
    sqlx::query("UPDATE task SET origin_tool = $2 WHERE id = $1")
        .bind(row.id.0)
        .bind(tool)
        .execute(&w.pool)
        .await
        .unwrap();
    row
}

async fn rule_audits(w: &W, id: TaskId) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT resource, verdict, reason FROM authz_audit WHERE resource LIKE 'tool_output_rule:%' AND reason LIKE $1 ORDER BY id",
    )
    .bind(format!("%(task:{})", id.0))
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn rules_redact_and_withhold_the_reason_before_it_is_stored() {
    let rules = OutputRules::empty();
    rules.install_rows(vec![
        rule(
            "key",
            "regex",
            "sk-live-[a-z0-9]+",
            "redact",
            &["echo__scan"],
        ),
        rule("block", "literal", "BLOCKME", "withhold", &["echo__scan"]),
        rule("short", "literal", "zq", "redact", &["echo__grow"]),
    ]);
    let w = world_with(Some(rules)).await;
    // Redacted: the stored note is the rules' text, never the raw one.
    let red = running_from(&w, "r-1", "scan").await;
    assert_eq!(
        cancel(&w, "r-1", r#"{"reason": "key sk-live-abc123 leaked"}"#)
            .await
            .0,
        200
    );
    let note = row_of(&w, red.id).await.cancel_note.unwrap();
    assert!(!note.contains("sk-live-abc123"), "{note}");
    assert!(
        note.starts_with("key ") && note.ends_with(" leaked"),
        "{note}"
    );
    assert_eq!(
        row_of(&w, red.id).await.result_filtered,
        ResultFiltered::Redacted
    );
    assert_eq!(
        rule_audits(&w, red.id).await,
        vec![(
            "tool_output_rule:key".to_string(),
            "allow".to_string(),
            format!("redact: echo__scan (task:{})", red.id.0)
        )]
    );
    // Withheld: the fixed text.
    let held = running_from(&w, "w-1", "scan").await;
    assert_eq!(
        cancel(&w, "w-1", r#"{"reason": "please BLOCKME now"}"#)
            .await
            .0,
        200
    );
    assert_eq!(
        row_of(&w, held.id).await.cancel_note.as_deref(),
        Some(WITHHELD)
    );
    assert_eq!(
        row_of(&w, held.id).await.result_filtered,
        ResultFiltered::Withheld
    );
    assert_eq!(
        rule_audits(&w, held.id).await,
        vec![(
            "tool_output_rule:block".to_string(),
            "deny".to_string(),
            format!("withhold: echo__scan (task:{})", held.id.0)
        )]
    );
    // A redaction that would grow the note past the stored shape is withheld, never stored raw.
    let grown = running_from(&w, "g-1", "grow").await;
    let many = vec!["zq"; 60].join(" ");
    assert_eq!(
        cancel(&w, "g-1", &json!({"reason": many}).to_string())
            .await
            .0,
        200
    );
    assert_eq!(
        row_of(&w, grown.id).await.cancel_note.as_deref(),
        Some(WITHHELD)
    );
    assert_eq!(
        row_of(&w, grown.id).await.result_filtered,
        ResultFiltered::Withheld
    );
    // The withhold is audited as a deny row, beside the redaction's own row.
    let withheld_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT resource, verdict FROM authz_audit WHERE resource = 'tool_output_rule:-' AND reason LIKE $1",
    )
    .bind(format!("scan overrun: echo__grow (task:{} %", grown.id.0))
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        withheld_rows,
        vec![("tool_output_rule:-".to_string(), "deny".to_string())]
    );
    // Control: a rule for another tool does not apply, and the note is stored as given.
    let other = running_from(&w, "o-1", "other").await;
    assert_eq!(
        cancel(&w, "o-1", r#"{"reason": "key sk-live-abc123 BLOCKME"}"#)
            .await
            .0,
        200
    );
    assert_eq!(
        row_of(&w, other.id).await.cancel_note.as_deref(),
        Some("key sk-live-abc123 BLOCKME")
    );
    assert!(rule_audits(&w, other.id).await.is_empty());
    // A store failure after the scan is a 500: nothing is written, nothing is audited, the task is still running.
    let failing = running_from(&w, "f-1", "scan").await;
    sqlx::query(
        "CREATE FUNCTION refuse_cancel() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_cancel BEFORE UPDATE ON task FOR EACH ROW \
         WHEN (NEW.status = 'cancelled' AND NEW.external_id = 'f-1') EXECUTE FUNCTION refuse_cancel()",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let (s, b) = cancel(&w, "f-1", r#"{"reason": "key sk-live-abc123"}"#).await;
    assert_eq!(s, 500, "{b}");
    let f = row_of(&w, failing.id).await;
    assert_eq!((f.status, f.cancel_note), (TaskStatus::Running, None));
    assert!(rule_audits(&w, failing.id).await.is_empty());
    assert_eq!(cancel_audits(&w).await, 4);
}

#[tokio::test]
async fn an_unwired_gateway_withholds_every_reason() {
    let w = world_with(None).await;
    let row = running(&w, "t-1").await;
    assert_eq!(
        cancel(&w, "t-1", r#"{"reason": "harmless words"}"#).await.0,
        200
    );
    assert_eq!(
        row_of(&w, row.id).await.cancel_note.as_deref(),
        Some(WITHHELD)
    );
    // No reason: nothing to scan, nothing stored.
    let quiet = running(&w, "t-2").await;
    assert_eq!(cancel(&w, "t-2", "").await.0, 200);
    assert_eq!(row_of(&w, quiet.id).await.cancel_note, None);
}

#[tokio::test]
async fn the_reason_is_delivered_through_the_whole_path() {
    let w = world().await;
    append_message(&w.pool, w.conv, "user", &json!("start a scan"), None)
        .await
        .unwrap();
    append_message(
        &w.pool,
        w.conv,
        "assistant",
        &json!([{"type": "text", "text": "started"}]),
        None,
    )
    .await
    .unwrap();
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta("noted".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]]));
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        w.pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    ));
    let row = running(&w, "sc-1").await;
    assert_eq!(
        cancel(&w, "sc-1", r#"{"reason": " the plan changed "}"#)
            .await
            .0,
        200
    );
    let outcomes = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .expect("a tick must not hang");
    assert_eq!(outcomes, vec![(row.id, DeliveryOutcome::Started)]);
    let id = row.id.0.to_string();
    let seen = common::result_text(
        &llm.requests()[0],
        &format!("toolu_task_{}", row.id.0.simple()),
    );
    assert_eq!(
        seen,
        format!(
            "{}\ntask {id} cancelled by echo\nreason: the plan changed",
            task_header(&id, "capability", "echo", "cancelled")
        )
    );
    assert_eq!(row_of(&w, row.id).await.delivery, DeliveryStatus::Delivered);
    assert_eq!(sink.ends().len(), 1);
    // Exactly once.
    assert!(task_tick_and_wait(&deps).await.is_empty());
}
