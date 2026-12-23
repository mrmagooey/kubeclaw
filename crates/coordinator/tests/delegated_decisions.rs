//! Delegated access, cycle 3 (docs/specs/2026-12-05-v2-delegated-access.md D9, D10): `can_decide`, the arguments a deciding delegate is
//! shown, and `POST /v1/delegated/approvals/:id/decision`, for a foreground (registry) approval of alice's real gated turn and for a
//! parked (stored) one. bob is the delegate, carol another user, dave a user with no grant, op an operator who is no delegate.

mod common;

use std::time::Duration;

use common::approvals_world::*;
use common::delegated_http::{self as dh, Sse};
use common::{grant_role, insert_user, result_text};
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_store::access_grant::{self, Scope};
use serde_json::{json, Value};
use uuid::Uuid;

const MARKER: &str = "SECRET-ARG-MARKER-7742";
const DENIED_TEXT: &str = "The user's designated approver declined this tool call.";

fn marker_batch(id: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall {
            id: id.into(),
            name: "mail__send".into(),
            arguments: json!({"to": MARKER, "body": "b"}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ]
}

struct D {
    w: W,
    bob: String,
    carol: String,
    dave: String,
    op: String,
}

async fn add(w: &W, name: &str) -> String {
    let p = insert_user(&w.pool, name).await;
    seed_password(&w.pool, p).await;
    common::http_login(w.addr, name, PASSWORD).await
}

async fn world(script: Vec<Vec<StreamEvent>>) -> D {
    let w = world_with(script, Duration::from_secs(60), |s| {
        s.with_approval_keepalive(Duration::from_millis(300))
    })
    .await;
    let (bob, carol, dave) = (
        add(&w, "bob").await,
        add(&w, "carol").await,
        add(&w, "dave").await,
    );
    let op = admin_with(&w, "op", "admin").await;
    D {
        w,
        bob,
        carol,
        dave,
        op,
    }
}

impl D {
    async fn grant(&self, delegate: &str, target: &str, scopes: &[Scope]) -> Uuid {
        dh::grant(&self.w.pool, delegate, target, scopes, "alice").await
    }

    /// bob's own `invoke` on the tool resource (the capability level covers `capability:mail/send`).
    async fn tool_grant(&self, user: &str, resource: &str) {
        let id = dh::uid(&self.w.pool, user).await;
        grant_role(&self.w.pool, "user", &id.to_string(), "invoke", resource).await;
    }

    async fn get(&self, token: &str, path: &str) -> (u16, Value) {
        dh::get(self.w.addr, token, path).await
    }

    async fn decide(
        &self,
        token: &str,
        id: impl std::fmt::Display,
        decision: &str,
        sha: &str,
    ) -> (u16, Value) {
        decide_as_delegate(
            &self.w,
            token,
            &id.to_string(),
            json!({"decision": decision, "arguments_sha256": sha}),
        )
        .await
    }

    /// A parked approval of alice whose source names its capability (the stored form a real park writes).
    async fn parked(&self) -> (Uuid, Uuid) {
        self.parked_with(
            "mail__send",
            json!({"kind": "capability", "capability": "mail"}),
            Some(&["capability:mail/send"]),
        )
        .await
    }

    /// A parked approval of alice for `tool` with the stored `source` (a registry tool, an agent start, ...) and the resources the gate
    /// recorded for it (`None`: an old row without the record).
    async fn parked_with(
        &self,
        tool: &str,
        source: Value,
        required: Option<&[&str]>,
    ) -> (Uuid, Uuid) {
        let (run, id) = dh::park_run_rows(&self.w.pool, "alice", MARKER).await;
        let required: Option<Vec<String>> =
            required.map(|r| r.iter().map(|s| s.to_string()).collect());
        sqlx::query(
            "UPDATE approval_request SET source = $2, tool = $3, required_resources = $4 WHERE id = $1",
        )
            .bind(id)
            .bind(source)
            .bind(tool)
            .bind(required)
            .execute(&self.w.pool)
            .await
            .unwrap();
        (run, id)
    }
}

async fn decide_as_delegate(w: &W, token: &str, id: &str, body: Value) -> (u16, Value) {
    let r = w
        .http
        .post(url(w, &format!("/v1/delegated/approvals/{id}/decision")))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

fn items(v: &Value) -> Vec<Value> {
    v["items"].as_array().unwrap().clone()
}

/// Rows of the decision itself (`approval:<tool>`), `(principal, reason, via)`.
async fn decision_audit(d: &D) -> Vec<(Uuid, String, Option<String>)> {
    sqlx::query_as("SELECT principal, reason, via FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY id")
        .fetch_all(&d.w.pool)
        .await
        .unwrap()
}

/// Rows of the first argument delivery of approval `id`, `(principal, verb, verdict, via, reason)`.
async fn delivery_audit(d: &D, id: Uuid) -> Vec<(Uuid, String, String, Option<String>, String)> {
    sqlx::query_as("SELECT principal, verb, verdict, via, reason FROM authz_audit WHERE resource = $1 ORDER BY id")
        .bind(format!("approval:{id}"))
        .fetch_all(&d.w.pool)
        .await
        .unwrap()
}

async fn stored(d: &D, id: Uuid) -> (String, Option<String>, Option<Uuid>, Option<Uuid>) {
    sqlx::query_as("SELECT state, resolution, decided_by_delegate, decided_grant_id FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(&d.w.pool)
        .await
        .unwrap()
}

fn assert_read_only(v: &Value, sha: &str) {
    assert_eq!(v["can_decide"], false, "{v}");
    let text = v.to_string();
    for needle in [MARKER, sha, "\"arguments\"", "arguments_sha256"] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
}

async fn decider_world(script: Vec<Vec<StreamEvent>>) -> (D, Uuid) {
    let d = world(script).await;
    let g = d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    d.tool_grant("bob", "capability:mail").await;
    (d, g)
}

// ---- foreground ----

/// R8 fix wave I1: the `created` event fires when the row commits, so a reader that follows it asks while the prompt is still being
/// delivered. The entry is published before delivery: the owner's `GET` carries the arguments and the delegate's projection is
/// decidable at that point (before: both came back without, until delivery finished).
#[tokio::test]
async fn the_arguments_and_can_decide_are_served_while_the_prompt_is_still_being_delivered() {
    use kubeclaw_coordinator::turn::approval_row::set_test_prompt_hold;
    let (d, _g) = decider_world(vec![marker_batch("c-slow"), common::done()]).await;
    let hold = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    set_test_prompt_hold(Some(("c-slow".to_string(), hold.clone())));
    let run = spawn_turn(&d.w, "c-slow").await;
    // The row is inserted (the `created` event is out) and delivery is held.
    let id: Uuid = tokio::time::timeout(HANG, async {
        loop {
            let found: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM approval_request WHERE conversation_ref = 'c-slow'",
            )
            .fetch_optional(&d.w.pool)
            .await
            .unwrap();
            if let Some(id) = found {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the row was never inserted");
    tokio::time::timeout(HANG, async {
        while d.w.deps.turn_control.approvals().get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the entry was not published before the prompt was delivered");
    assert!(
        d.w.sink.requests.lock().unwrap().is_empty(),
        "the prompt has not been delivered yet"
    );

    let (status, own) = get(&d.w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200, "{own}");
    assert_eq!(
        own["arguments"],
        json!({"to": MARKER, "body": "b"}),
        "{own}"
    );
    let (status, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["can_decide"], json!(true), "{one}");
    assert_eq!(
        one["arguments"],
        json!({"to": MARKER, "body": "b"}),
        "{one}"
    );

    // Release the delivery and finish the turn as an owner's deny.
    hold.add_permits(1);
    set_test_prompt_hold(None);
    let sha = own["arguments_sha256"].as_str().unwrap().to_string();
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn a_delegate_with_decide_and_the_tool_grant_sees_the_arguments_and_approves_a_foreground_call(
) {
    let (d, g) = decider_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let bob = dh::uid(&d.w.pool, "bob").await;
    let alice = d.w.alice.0;
    // O3: the real gate recorded what the call needed, on the row.
    assert_eq!(
        kubeclaw_store::approval_request::required_resources(&d.w.pool, id)
            .await
            .unwrap(),
        Some(vec!["capability:mail/send".to_string()])
    );

    let (_, list) = d
        .get(&d.bob, "/v1/delegated/approvals?status=pending")
        .await;
    let item = &items(&list)[0];
    assert_eq!(item["can_decide"], true, "{item}");
    assert_eq!(item["arguments"], json!({"to": MARKER, "body": "b"}));
    assert_eq!(item["arguments_sha256"], json!(sha));
    assert_eq!(item["user"]["username"], "alice");
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(
        (one["can_decide"].clone(), one["arguments"].clone()),
        (json!(true), json!({"to": MARKER, "body": "b"}))
    );
    // Several more reads, a snapshot among them: still ONE delivery row.
    let _ = d.get(&d.bob, "/v1/delegated/approvals").await;
    let mut sse = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = sse.next().await;
    assert_eq!(
        snap.data["items"][0]["arguments_sha256"],
        json!(sha),
        "the snapshot is projected like the list"
    );
    let rows = delivery_audit(&d, id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (
            rows[0].0,
            rows[0].1.as_str(),
            rows[0].2.as_str(),
            rows[0].3.clone()
        ),
        (alice, "read", "allow", Some(format!("delegate:{bob}")))
    );
    assert!(
        rows[0].4.contains(&g.to_string()),
        "the reason names the grant: {}",
        rows[0].4
    );
    // The twin: the owner's own reads write no delivery row.
    assert_eq!(get(&d.w, &format!("/v1/approvals/{id}")).await.0, 200);
    assert_eq!(delivery_audit(&d, id).await.len(), 1);

    let (status, done) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(
        (done["status"].as_str(), done["resolution"].as_str()),
        (Some("approved"), Some("delegate"))
    );
    assert_eq!(
        (
            done["decided_by"]["username"].as_str(),
            done["user"]["username"].as_str()
        ),
        (Some("bob"), Some("alice"))
    );
    assert_read_only(&done, &sha);
    finish(&d.w, run).await;
    assert_eq!(
        sends(&d.w),
        1,
        "the call ran exactly as after an owner approve"
    );
    assert_eq!(
        decision_audit(&d).await,
        vec![(alice, "approved".into(), Some(format!("delegate:{bob}")))]
    );
    assert_eq!(
        settled_rows(&d.w.pool).await,
        vec![("approved".to_string(), Some("delegate".to_string()))]
    );
    assert_eq!(
        stored(&d, id).await,
        (
            "approved".into(),
            Some("delegate".into()),
            Some(bob),
            Some(g)
        )
    );

    // The owner and an operator see who decided; neither sees arguments after the fact.
    let (_, own) = get(&d.w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(
        (
            own["resolution"].as_str(),
            own["decided_by"]["username"].as_str()
        ),
        (Some("delegate"), Some("bob"))
    );
    assert_eq!(own["decided_by"]["id"], json!(bob));
    let (_, admin) = get_as(&d.w, &d.op, &format!("/admin/approvals/{id}")).await;
    assert_eq!(
        (
            admin["resolution"].as_str(),
            admin["decided_by"]["username"].as_str()
        ),
        (Some("delegate"), Some("bob"))
    );
    assert!(admin.get("arguments").is_none());
    // The state after the fact is not decidable and carries no arguments.
    let (_, after) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_read_only(&after, &sha);
}

#[tokio::test]
async fn a_delegate_denies_a_foreground_call_and_the_model_hears_the_designated_approver() {
    let two = vec![
        StreamEvent::ToolCall {
            id: "c1".into(),
            name: "mail__send".into(),
            arguments: json!({"to": MARKER}),
        },
        StreamEvent::ToolCall {
            id: "c2".into(),
            name: "mail__send".into(),
            arguments: json!({"to": MARKER}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ];
    let (d, g) = decider_world(vec![two, common::done()]).await;
    let (run, id, _sha) = start(&d.w, "c1").await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    let sha = one["arguments_sha256"].as_str().unwrap().to_string();
    let (status, done) = d.decide(&d.bob, id, "deny", &sha).await;
    assert_eq!(
        (status, done["status"].as_str(), done["resolution"].as_str()),
        (200, Some("denied"), Some("delegate")),
        "{done}"
    );
    finish(&d.w, run).await;
    assert_eq!(sends(&d.w), 0);
    let requests = d.w.llm.requests();
    assert_eq!(result_text(&requests[1], "c1"), DENIED_TEXT);
    assert!(!DENIED_TEXT.contains("bob"), "the model is not told who");
    assert_eq!(
        result_text(&requests[1], "c2"),
        DENIED_TEXT,
        "the repeat gets the same text"
    );
    let bob = dh::uid(&d.w.pool, "bob").await;
    let audit = decision_audit(&d).await;
    assert_eq!(
        (audit[0].0, audit[0].1.as_str(), audit[0].2.clone()),
        (
            d.w.alice.0,
            "delegate_denied",
            Some(format!("delegate:{bob}"))
        )
    );
    assert_eq!(
        stored(&d, id).await,
        ("denied".into(), Some("delegate".into()), Some(bob), Some(g))
    );
}

#[tokio::test]
async fn without_the_tool_grant_the_approval_is_read_only_and_the_decision_is_403() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let (_, list) = d
        .get(&d.bob, "/v1/delegated/approvals?status=pending")
        .await;
    assert_read_only(&items(&list)[0], &sha);
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_read_only(&one, &sha);
    let mut sse = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    assert_read_only(&items(&sse.next().await.data)[0], &sha);
    assert!(
        delivery_audit(&d, id).await.is_empty(),
        "nothing was delivered, so nothing is audited"
    );

    let (status, body) = d.decide_as(&d.bob, id, &sha).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("tool_grant_required")),
        "{body}"
    );
    assert!(
        d.w.deps.turn_control.approvals().get(id).is_some(),
        "still pending"
    );

    // Another tool is not this tool: `capability:mail/read` does not cover `capability:mail/send`.
    d.tool_grant("bob", "capability:mail/read").await;
    assert_eq!(d.decide_as(&d.bob, id, &sha).await.0, 403);
    // The twin: the matching grant (the capability level) lets the very same request through.
    d.tool_grant("bob", "capability:mail").await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(one["can_decide"], true);
    assert_eq!(d.decide(&d.bob, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

impl D {
    async fn decide_as(&self, token: &str, id: Uuid, sha: &str) -> (u16, Value) {
        self.decide(token, id, "approve", sha).await
    }
}

#[tokio::test]
async fn a_wildcard_tool_grant_decides_too_and_a_grant_of_another_kind_does_not() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    d.tool_grant("bob", "tool:*").await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(
        one["can_decide"], false,
        "tool:* never crosses into capability:"
    );
    d.tool_grant("bob", "capability:*").await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(one["can_decide"], true);
    assert_eq!(d.decide(&d.bob, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn a_read_only_delegate_gets_the_missing_id_404_and_no_arguments() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    d.tool_grant("bob", "capability:mail").await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_read_only(&one, &sha);
    let missing = d.decide(&d.bob, Uuid::new_v4(), "approve", &sha).await;
    assert_eq!(missing.0, 404);
    assert_eq!(
        d.decide(&d.bob, id, "approve", &sha).await,
        missing,
        "wrong scope: the same 404 body as a missing id"
    );
    assert_eq!(
        d.decide(&d.dave, id, "approve", &sha).await,
        missing,
        "no grant at all"
    );
    // A grant on another target does not reach alice.
    d.grant("bob", "carol", &[Scope::ApprovalsDecide]).await;
    assert_eq!(d.decide(&d.bob, id, "approve", &sha).await, missing);
    assert!(delivery_audit(&d, id).await.is_empty());
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn an_expired_a_revoked_and_an_integration_delegate_cannot_decide_and_an_api_key_is_session_required(
) {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    d.tool_grant("bob", "capability:mail").await;
    let missing = d.decide(&d.bob, Uuid::new_v4(), "approve", &sha).await;
    let g = d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    dh::expire(&d.w.pool, g).await;
    assert_eq!(
        d.decide(&d.bob, id, "approve", &sha).await,
        missing,
        "expired"
    );
    let g = d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    dh::revoke(&d.w.pool, g, "alice").await;
    assert_eq!(
        d.decide(&d.bob, id, "approve", &sha).await,
        missing,
        "revoked"
    );
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let key = dh::api_key(d.w.addr, &d.bob, "bob").await;
    let (status, body) = d.decide(&key, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("session_required"))
    );
    // The owner's own key stays the owner's route; on the delegated route it is refused too.
    let (_, own_key) = mint_key(&d.w, "k", true).await;
    assert_eq!(d.decide(&own_key, id, "approve", &sha).await.0, 403);
    assert!(
        access_grant::set_integration(&d.w.pool, dh::uid(&d.w.pool, "bob").await, true)
            .await
            .unwrap()
    );
    assert_eq!(
        d.decide(&d.bob, id, "approve", &sha).await,
        missing,
        "delegate flagged integration"
    );
    assert_eq!(stored(&d, id).await.0, "pending");
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn the_decision_is_bound_to_the_digest_and_validated_after_the_grant_checks() {
    let (d, _g) = decider_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let wrong = "00".repeat(32);
    let (status, body) = d.decide(&d.bob, id, "approve", &wrong).await;
    let owner = decide(&d.w, id, "approve", &wrong).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("arguments_mismatch")),
        "{body}"
    );
    assert_eq!(
        (owner.0, owner.1["code"].as_str()),
        (409, Some("arguments_mismatch")),
        "the owner route says the same"
    );
    let (status, body) = d.decide(&d.bob, id, "maybe", &sha).await;
    assert_eq!(
        (status, body["code"].as_str(), body["field"].as_str()),
        (400, Some("invalid_decision"), Some("decision"))
    );
    // A user with no grant gets the 404 even for a bad decision: validation cannot probe ids.
    assert_eq!(d.decide(&d.dave, id, "maybe", &sha).await.0, 404);
    assert!(d.w.deps.turn_control.approvals().get(id).is_some());
    assert_eq!(d.decide(&d.bob, id, "approve", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn the_first_decider_wins_in_both_orders() {
    let (d, _g) = decider_world(vec![
        marker_batch("c1"),
        common::done(),
        marker_batch("c2"),
        common::done(),
    ])
    .await;
    // The owner first: the delegate is told the state.
    let (run, id, sha) = start(&d.w, "c1").await;
    assert_eq!(decide(&d.w, id, "approve", &sha).await.0, 200);
    let (status, body) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str(), body["status"].as_str()),
        (409, Some("not_pending"), Some("approved")),
        "{body}"
    );
    finish(&d.w, run).await;
    // The delegate first: the owner is refused.
    let (run, id, sha) = start(&d.w, "c2").await;
    assert_eq!(d.decide(&d.bob, id, "deny", &sha).await.0, 200);
    let (status, body) = decide(&d.w, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str(), body["status"].as_str()),
        (409, Some("not_pending"), Some("denied")),
        "{body}"
    );
    finish(&d.w, run).await;
    assert_eq!(sends(&d.w), 1);
    assert_eq!(
        settled_rows(&d.w.pool).await,
        vec![
            ("approved".to_string(), Some("api".to_string())),
            ("denied".to_string(), Some("delegate".to_string()))
        ]
    );
}

#[tokio::test]
async fn an_operator_who_is_no_delegate_can_only_deny_through_the_operator_route_and_sees_no_arguments(
) {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let (_, view) = get_as(&d.w, &d.op, &format!("/admin/approvals/{id}")).await;
    assert!(
        !view.to_string().contains(MARKER) && view.get("arguments").is_none(),
        "{view}"
    );
    let (status, body) = d.decide(&d.op, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("not_found")),
        "an operator grant is not a delegation"
    );
    assert_eq!(
        d.get(&d.op, "/v1/delegated/approvals").await.1["items"],
        json!([])
    );
    let r =
        d.w.http
            .post(url(&d.w, &format!("/admin/approvals/{id}/deny")))
            .bearer_auth(&d.op)
            .send()
            .await
            .unwrap();
    assert_eq!(r.status(), 200);
    finish(&d.w, run).await;
    assert_eq!(
        settled_rows(&d.w.pool).await,
        vec![("denied".to_string(), Some("admin".to_string()))]
    );
}

// ---- parked ----

#[tokio::test]
async fn a_delegate_approves_and_denies_parked_requests_through_the_store() {
    let (d, g) = decider_world(vec![]).await;
    let bob = dh::uid(&d.w.pool, "bob").await;
    for (decision, want) in [("approve", "approved"), ("deny", "denied")] {
        let (run, id) = d.parked().await;
        let sha = "ef".repeat(32);
        let (_, list) = d
            .get(&d.bob, "/v1/delegated/approvals?status=pending")
            .await;
        let item = items(&list)
            .into_iter()
            .find(|i| i["id"] == json!(id))
            .unwrap();
        assert_eq!(
            (item["can_decide"].clone(), item["arguments"].clone()),
            (json!(true), json!({"to": MARKER})),
            "{item}"
        );
        assert_eq!(item["arguments_sha256"], json!(sha));
        let (_, one) = d
            .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
            .await;
        assert_eq!(one["arguments"], json!({"to": MARKER}));
        assert_eq!(
            delivery_audit(&d, id).await.len(),
            1,
            "one delivery row after the list and the get"
        );

        let (status, done) = d.decide(&d.bob, id, decision, &sha).await;
        assert_eq!(
            (status, done["status"].as_str(), done["resolution"].as_str()),
            (200, Some(want), Some("delegate")),
            "{done}"
        );
        assert_eq!(done["decided_by"]["username"], "bob");
        assert_read_only(&done, &sha);
        assert_eq!(
            stored(&d, id).await,
            (want.into(), Some("delegate".into()), Some(bob), Some(g))
        );
        let status: String = sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1")
            .bind(run)
            .fetch_one(&d.w.pool)
            .await
            .unwrap();
        assert_eq!(
            status, "pending",
            "the run resumes exactly as after an owner decision"
        );
        let (_, own) = get(&d.w, &format!("/v1/approvals/{id}")).await;
        assert_eq!(
            (
                own["resolution"].as_str(),
                own["decided_by"]["username"].as_str()
            ),
            (Some("delegate"), Some("bob"))
        );
        assert_eq!(
            d.decide(&d.bob, id, decision, &sha).await.1["code"],
            "not_pending"
        );
    }
    let audit = decision_audit(&d).await;
    assert_eq!(audit.len(), 2);
    for (principal, _, via) in &audit {
        assert_eq!(
            (*principal, via.clone()),
            (d.w.alice.0, Some(format!("delegate:{bob}")))
        );
    }
}

#[tokio::test]
async fn parked_requests_follow_the_same_checks() {
    let d = world(vec![]).await;
    let (_run, id) = d.parked().await;
    let sha = "ef".repeat(32);
    let g = d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_read_only(&one, &sha);
    let (status, body) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("tool_grant_required"))
    );
    d.tool_grant("bob", "capability:mail").await;
    let (status, body) = d.decide(&d.bob, id, "approve", &"00".repeat(32)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("arguments_mismatch")),
        "{body}"
    );
    assert_eq!(stored(&d, id).await.0, "pending");
    // Wrong scope and no grant: the missing id's 404.
    let missing = d.decide(&d.bob, Uuid::new_v4(), "approve", &sha).await;
    assert_eq!(d.decide(&d.dave, id, "approve", &sha).await, missing);
    assert_eq!(d.decide(&d.carol, id, "approve", &sha).await, missing);
    // The owner first, then the delegate: 409.
    assert_eq!(decide(&d.w, id, "approve", &sha).await.0, 200);
    let (status, body) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str(), body["status"].as_str()),
        (409, Some("not_pending"), Some("approved"))
    );
    // A revoked grant: the decision of a request raised later is the 404.
    let (_run2, id2) = d.parked().await;
    dh::revoke(&d.w.pool, g, "alice").await;
    assert_eq!(d.decide(&d.bob, id2, "approve", &sha).await, missing);
}

// ---- stream and the audit ----

#[tokio::test]
async fn the_stream_carries_the_arguments_per_delivery_and_stops_when_the_tool_grant_goes() {
    let (d, _g) = decider_world(vec![
        marker_batch("c1"),
        common::done(),
        marker_batch("c2"),
        common::done(),
    ])
    .await;
    let mut sse = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    assert_eq!(sse.next().await.name, "snapshot");
    let (run, id, sha) = start(&d.w, "c1").await;
    let created = sse.next().await;
    assert_eq!(created.name, "approval.created");
    assert_eq!(
        (
            created.data["can_decide"].clone(),
            created.data["arguments_sha256"].clone()
        ),
        (json!(true), json!(sha))
    );
    assert_eq!(
        created.data["arguments"],
        json!({"to": MARKER, "body": "b"})
    );
    assert_eq!(d.decide(&d.bob, id, "deny", &sha).await.0, 200);
    let resolved = sse.next().await;
    assert_eq!(
        (resolved.name.as_str(), resolved.data["resolution"].as_str()),
        ("approval.resolved", Some("delegate"))
    );
    assert_read_only(&resolved.data, &sha);
    finish(&d.w, run).await;
    assert_eq!(delivery_audit(&d, id).await.len(), 1);

    // The tool grant goes: the next frame is read-only (the rule is evaluated per delivery).
    sqlx::query("DELETE FROM role_binding WHERE subject_id = $1")
        .bind(dh::uid(&d.w.pool, "bob").await.to_string())
        .execute(&d.w.pool)
        .await
        .unwrap();
    let (run, id, sha) = start(&d.w, "c2").await;
    let created = sse.next().await;
    assert_eq!(created.data["id"], json!(id));
    assert_read_only(&created.data, &sha);
    assert!(delivery_audit(&d, id).await.is_empty());
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn when_the_delivery_audit_row_cannot_be_written_nothing_is_delivered() {
    let (d, _g) = decider_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    sqlx::query(
        "CREATE FUNCTION refuse_delivery_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$",
    )
    .execute(&d.w.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER refuse_delivery BEFORE INSERT ON authz_audit FOR EACH ROW WHEN (NEW.verb = 'read' AND NEW.via LIKE 'delegate:%' AND NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_delivery_audit()")
        .execute(&d.w.pool)
        .await
        .unwrap();
    let path = format!("/v1/delegated/approvals/{id}");
    let (status, one) = d.get(&d.bob, &path).await;
    assert_eq!(status, 200);
    assert_read_only(&one, &sha);
    let (_, list) = d
        .get(&d.bob, "/v1/delegated/approvals?status=pending")
        .await;
    assert_read_only(&items(&list)[0], &sha);
    sqlx::query("DROP TRIGGER refuse_delivery ON authz_audit")
        .execute(&d.w.pool)
        .await
        .unwrap();
    let (_, one) = d.get(&d.bob, &path).await;
    assert_eq!(one["can_decide"], true, "the next read retries the row");
    assert_eq!(one["arguments"], json!({"to": MARKER, "body": "b"}));
    assert_eq!(delivery_audit(&d, id).await.len(), 1);
    assert_eq!(d.decide(&d.bob, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

// ---- more sources and states ----

#[tokio::test]
async fn a_registry_tool_approval_is_decided_with_the_tool_resource_grant() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (_run, id) = d
        .parked_with(
            "kubeclaw/web_fetch",
            json!({"kind": "registry"}),
            Some(&["tool:kubeclaw/web_fetch"]),
        )
        .await;
    let sha = "ef".repeat(32);
    let path = format!("/v1/delegated/approvals/{id}");
    // A capability-level grant is another kind of resource.
    d.tool_grant("bob", "capability:*").await;
    assert_read_only(&d.get(&d.bob, &path).await.1, &sha);
    assert_eq!(d.decide(&d.bob, id, "approve", &sha).await.0, 403);
    d.tool_grant("bob", "tool:kubeclaw/web_fetch").await;
    let (_, one) = d.get(&d.bob, &path).await;
    assert_eq!(
        (one["can_decide"].clone(), one["arguments"].clone()),
        (json!(true), json!({"to": MARKER}))
    );
    let (status, done) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(
        (status, done["resolution"].as_str()),
        (200, Some("delegate")),
        "{done}"
    );
    assert_eq!(stored(&d, id).await.0, "approved");
}

#[tokio::test]
async fn an_agent_start_needs_the_tool_and_the_profile_grant() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let source = json!({"kind": "agent", "profile": "researcher"});
    let (_run, id) = d
        .parked_with(
            "kubeclaw/run_agent",
            source,
            Some(&["tool:kubeclaw/run_agent", "agent:researcher"]),
        )
        .await;
    let sha = "ef".repeat(32);
    let path = format!("/v1/delegated/approvals/{id}");
    d.tool_grant("bob", "tool:kubeclaw/run_agent").await;
    assert_read_only(&d.get(&d.bob, &path).await.1, &sha);
    let (status, body) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("tool_grant_required")),
        "the profile grant is missing: {body}"
    );
    d.tool_grant("bob", "agent:other").await;
    assert_eq!(
        d.decide(&d.bob, id, "approve", &sha).await.0,
        403,
        "another profile"
    );
    d.tool_grant("bob", "agent:researcher").await;
    assert_eq!(d.get(&d.bob, &path).await.1["can_decide"], true);
    assert_eq!(d.decide(&d.bob, id, "approve", &sha).await.0, 200);
    // A profile grant without the tool grant does not do either.
    let (_run, id2) = d
        .parked_with(
            "kubeclaw/start_agent",
            json!({"kind": "agent", "profile": "researcher"}),
            Some(&["tool:kubeclaw/start_agent", "agent:researcher"]),
        )
        .await;
    assert_eq!(
        d.decide(&d.bob, id2, "approve", &sha).await.0,
        403,
        "tool:kubeclaw/start_agent is not granted"
    );
    // An approval that records no resources (an old row) is not decidable by a delegate, whatever is granted.
    d.tool_grant("bob", "tool:*").await;
    let (_run, id3) = d
        .parked_with("kubeclaw/run_agent", json!({"kind": "agent"}), None)
        .await;
    assert_eq!(d.decide(&d.bob, id3, "approve", &sha).await.0, 403);
}

#[tokio::test]
async fn the_tool_grant_can_arrive_through_a_group_binding() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (_run, id) = d.parked().await;
    let sha = "ef".repeat(32);
    let bob = dh::uid(&d.w.pool, "bob").await;
    kubeclaw_test_support::fixtures::add_member(&d.w.pool, bob, "mailers", "local").await;
    assert_eq!(
        d.decide(&d.bob, id, "approve", &sha).await.0,
        403,
        "member of a group with no grant"
    );
    let gid: Uuid = sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = 'mailers'"#)
        .fetch_one(&d.w.pool)
        .await
        .unwrap();
    grant_role(
        &d.w.pool,
        "group",
        &gid.to_string(),
        "invoke",
        "capability:mail",
    )
    .await;
    let (_, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(one["can_decide"], true, "{one}");
    assert_eq!(d.decide(&d.bob, id, "approve", &sha).await.0, 200);
}

#[tokio::test]
async fn an_expired_parked_request_answers_as_the_owner_route_does() {
    let (d, _g) = decider_world(vec![]).await;
    let sha = "ef".repeat(32);
    let (_r1, a) = d.parked().await;
    let (_r2, b) = d.parked().await;
    for id in [a, b] {
        sqlx::query(
            "UPDATE approval_request SET expires_at = now() - interval '1 minute' WHERE id = $1",
        )
        .bind(id)
        .execute(&d.w.pool)
        .await
        .unwrap();
    }
    let (owner_status, owner_body) = decide(&d.w, a, "approve", &sha).await;
    let (status, body) = d.decide(&d.bob, b, "approve", &sha).await;
    assert_eq!(
        (
            owner_status,
            owner_body["code"].as_str(),
            owner_body["status"].as_str()
        ),
        (409, Some("not_pending"), Some("expired")),
        "{owner_body}"
    );
    assert_eq!(
        (status, body["code"].as_str(), body["status"].as_str()),
        (owner_status, Some("not_pending"), Some("expired")),
        "{body}"
    );
    assert_eq!(stored(&d, b).await.0, "pending", "nothing was decided");
}

#[tokio::test]
async fn a_pending_row_held_by_no_registry_is_decided_on_its_stored_record_and_one_past_its_deadline_is_not_pending(
) {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    // No tool grant at all, and a sandbox source (whose resource needs the arguments, which a gone gate no longer has).
    let id = Uuid::new_v4();
    kubeclaw_store::approval_request::insert(
        &d.w.pool,
        &kubeclaw_store::approval_request::NewApproval {
            id,
            principal: d.w.alice.0,
            turn_id: "gone".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "room".into(),
            tool: "kubeclaw/sandbox_exec".into(),
            source: json!({"kind": "sandbox"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ef".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    // The owner may be another replica, so the row is decidable; nothing was recorded of what it needs, so a delegate fails closed.
    let (status, body) = d.decide(&d.bob, id, "approve", &"ef".repeat(32)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("tool_grant_required")),
        "{body}"
    );
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .execute(&d.w.pool)
    .await
    .unwrap();
    let (status, body) = d.decide(&d.bob, id, "approve", &"ef".repeat(32)).await;
    assert_eq!(
        (status, body["code"].as_str(), body["status"].as_str()),
        (409, Some("not_pending"), Some("expired")),
        "{body}"
    );
    // A user with no grant still gets the missing id's 404.
    assert_eq!(
        d.decide(&d.dave, id, "approve", &"ef".repeat(32)).await.0,
        404
    );
}

#[tokio::test]
async fn a_revoke_between_the_checks_and_the_hand_off_wins_on_the_foreground_path() {
    let (d, g) = decider_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let (reached, go) = (
        std::sync::Arc::new(tokio::sync::Notify::new()),
        std::sync::Arc::new(tokio::sync::Notify::new()),
    );
    kubeclaw_coordinator::admin::set_test_pause_before_recheck(Some((
        id,
        reached.clone(),
        go.clone(),
    )));
    let request = {
        let (w_addr, token, sha) = (d.w.addr, d.bob.clone(), sha.clone());
        tokio::spawn(async move {
            let r = reqwest::Client::new()
                .post(format!(
                    "http://{w_addr}/v1/delegated/approvals/{id}/decision"
                ))
                .bearer_auth(token)
                .json(&json!({"decision": "approve", "arguments_sha256": sha}))
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        })
    };
    tokio::time::timeout(HANG, reached.notified())
        .await
        .expect("the decision never reached the re-check");
    dh::revoke(&d.w.pool, g, "alice").await;
    go.notify_one();
    let (status, body) = request.await.unwrap();
    kubeclaw_coordinator::admin::set_test_pause_before_recheck(None);
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("not_found")),
        "{body}"
    );
    assert!(
        d.w.deps.turn_control.approvals().get(id).is_some(),
        "still pending: nothing was handed to the gate"
    );
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
    assert_eq!(
        settled_rows(&d.w.pool).await,
        vec![("denied".to_string(), Some("api".to_string()))]
    );
}

#[tokio::test]
async fn another_delegate_never_learns_who_decided() {
    let (d, _g) = decider_world(vec![]).await;
    d.grant("carol", "alice", &[Scope::ApprovalsRead]).await;
    let (_run, id) = d.parked().await;
    let sha = "ef".repeat(32);
    let (status, done) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(status, 200);
    assert_eq!(
        done["decided_by"]["username"], "bob",
        "the deciding delegate sees themself"
    );
    let path = format!("/v1/delegated/approvals/{id}");
    let (_, bobs) = d.get(&d.bob, &path).await;
    assert_eq!(bobs["decided_by"]["username"], "bob");
    let (_, one) = d.get(&d.carol, &path).await;
    assert_eq!(
        (one["resolution"].as_str(), one["decided_by"].clone()),
        (Some("delegate"), Value::Null),
        "{one}"
    );
    let (_, list) = d
        .get(&d.carol, "/v1/delegated/approvals?status=approved")
        .await;
    assert_eq!(items(&list)[0]["decided_by"], Value::Null);
    assert!(
        !list.to_string().contains("bob"),
        "no trace of the deciding delegate: {list}"
    );
    let (_, own) = get(&d.w, &path.replace("/delegated", "")).await;
    assert_eq!(
        own["decided_by"]["username"], "bob",
        "the owner sees who decided"
    );
}

#[tokio::test]
async fn every_delegate_decision_has_its_delivery_row_and_is_refused_without_it() {
    let (d, _g) = decider_world(vec![]).await;
    let sha = "ef".repeat(32);
    let (_r1, a) = d.parked().await;
    assert!(delivery_audit(&d, a).await.is_empty());
    // Decided without ever reading the object: the decision itself writes the row.
    assert_eq!(d.decide(&d.bob, a, "deny", &sha).await.0, 200);
    assert_eq!(delivery_audit(&d, a).await.len(), 1);
    let (_r2, b) = d.parked().await;
    sqlx::query("CREATE FUNCTION refuse_delivery_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$")
        .execute(&d.w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_delivery BEFORE INSERT ON authz_audit FOR EACH ROW WHEN (NEW.verb = 'read' AND NEW.via LIKE 'delegate:%' AND NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_delivery_audit()")
        .execute(&d.w.pool)
        .await
        .unwrap();
    let (status, body) = d.decide(&d.bob, b, "approve", &sha).await;
    assert_eq!(status, 500, "{body}");
    assert_eq!(
        stored(&d, b).await.0,
        "pending",
        "no decision without the delivery row"
    );
    sqlx::query("DROP TRIGGER refuse_delivery ON authz_audit")
        .execute(&d.w.pool)
        .await
        .unwrap();
    assert_eq!(d.decide(&d.bob, b, "approve", &sha).await.0, 200);
}

#[tokio::test]
async fn the_stream_shows_decided_by_only_to_the_deciding_delegate() {
    let (d, _g) = decider_world(vec![marker_batch("c1"), common::done()]).await;
    d.grant("carol", "alice", &[Scope::ApprovalsRead]).await;
    let mut bobs = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let mut carols = Sse::open(d.w.addr, &d.carol, "/v1/delegated/approval-events")
        .await
        .unwrap();
    for s in [&mut bobs, &mut carols] {
        let snap = s.next().await;
        assert_eq!(snap.name, "snapshot");
        assert!(snap.data["items"].as_array().unwrap().is_empty());
    }
    let (run, id, sha) = start(&d.w, "c1").await;
    assert_eq!(bobs.next().await.name, "approval.created");
    assert_eq!(carols.next().await.name, "approval.created");
    // A snapshot opened while the approval is pending carries `decided_by` null for everyone.
    let mut late = Sse::open(d.w.addr, &d.carol, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = late.next().await;
    let item = &snap.data["items"][0];
    assert_eq!(item["id"], json!(id));
    assert_eq!(item["decided_by"], Value::Null, "{item}");
    assert_eq!(d.decide(&d.bob, id, "deny", &sha).await.0, 200);
    let mine = bobs.next().await;
    assert_eq!(mine.name, "approval.resolved");
    assert_eq!(mine.data["decided_by"]["username"], "bob", "{}", mine.data);
    let theirs = carols.next().await;
    assert_eq!(theirs.name, "approval.resolved");
    assert_eq!(theirs.data["resolution"], "delegate");
    assert_eq!(theirs.data["decided_by"], Value::Null, "{}", theirs.data);
    assert!(!theirs.data.to_string().contains("bob"), "{}", theirs.data);
    finish(&d.w, run).await;
}

/// F13 (docs/reviews/2026-12-06-rbac-review-triage.md): a user with no grant who posts a decision for another user's stale stored row
/// gets the missing id's 404 and writes nothing (the stale close happens only after the grant check); a delegate with the grant then
/// sees the row closed as the owner route would.
#[tokio::test]
async fn a_decision_without_a_grant_writes_nothing_before_its_404() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let id = Uuid::new_v4();
    kubeclaw_store::approval_request::insert(
        &d.w.pool,
        &kubeclaw_store::approval_request::NewApproval {
            id,
            principal: d.w.alice.0,
            turn_id: "gone".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "room".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability", "capability": "mail"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ef".repeat(32),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE approval_request SET expires_at = now() - interval '60 seconds' WHERE id = $1",
    )
    .bind(id)
    .execute(&d.w.pool)
    .await
    .unwrap();
    assert_eq!(
        d.decide(&d.dave, id, "approve", &"ef".repeat(32)).await.0,
        404
    );
    assert_eq!(
        stored(&d, id).await.0,
        "pending",
        "nothing was written for a caller without a grant"
    );
    // Twin: the delegate holding the grant is told the settled state; the answer writes nothing (the recovery pass closes the row).
    let (status, body) = d.decide(&d.bob, id, "approve", &"ef".repeat(32)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("not_pending")),
        "{body}"
    );
    assert_eq!(stored(&d, id).await.0, "pending");
}

// ---- O3: every grant the call needed ----

/// A parked approval of alice whose call needed `required`, and bob holding the decide scope.
async fn needing(required: &[&str]) -> (D, Uuid, String) {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (_run, id) = d
        .parked_with(
            "mail__send",
            json!({"kind": "capability", "capability": "mail"}),
            Some(required),
        )
        .await;
    (d, id, "ef".repeat(32))
}

/// The approval stays read-only and undecidable until bob holds each of `grants` in turn; the last one makes it decidable.
async fn needs_each(required: &[&str], grants: &[&str]) {
    let (d, id, sha) = needing(required).await;
    let path = format!("/v1/delegated/approvals/{id}");
    for (i, g) in grants.iter().enumerate() {
        let (status, body) = d.decide(&d.bob, id, "approve", &sha).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (403, Some("tool_grant_required")),
            "before {g}: {body}"
        );
        assert_read_only(&d.get(&d.bob, &path).await.1, &sha);
        d.tool_grant("bob", g).await;
        if i + 1 < grants.len() {
            assert_read_only(&d.get(&d.bob, &path).await.1, &sha);
        }
    }
    let (_, one) = d.get(&d.bob, &path).await;
    assert_eq!(
        (one["can_decide"].clone(), one["arguments"].clone()),
        (json!(true), json!({"to": MARKER}))
    );
    assert_eq!(d.decide(&d.bob, id, "approve", &sha).await.0, 200);
}

#[tokio::test]
async fn an_approval_that_needed_a_credential_is_decided_only_with_the_credential_grant() {
    needs_each(
        &["capability:mail/send", "credential:smtp"],
        &["capability:mail", "credential:smtp"],
    )
    .await;
}

#[tokio::test]
async fn an_approval_that_needed_a_volume_class_is_decided_only_with_the_volume_grant() {
    needs_each(
        &["tool:kubeclaw/web_fetch", "volume:scratch"],
        &["tool:kubeclaw/web_fetch", "volume:scratch"],
    )
    .await;
}

#[tokio::test]
async fn an_agent_start_with_attachments_is_decided_only_with_the_read_attachment_grant() {
    needs_each(
        &[
            "tool:kubeclaw/start_agent",
            "agent:general",
            "tool:kubeclaw/read_attachment",
        ],
        &[
            "tool:kubeclaw/start_agent",
            "agent:general",
            "tool:kubeclaw/read_attachment",
        ],
    )
    .await;
}

#[tokio::test]
async fn an_approval_with_no_record_is_not_decidable_by_a_delegate_but_by_its_owner() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    for g in [
        "tool:*",
        "capability:*",
        "credential:*",
        "volume:*",
        "agent:*",
        "sandbox:*",
    ] {
        d.tool_grant("bob", g).await;
    }
    let (_run, id) = d
        .parked_with(
            "mail__send",
            json!({"kind": "capability", "capability": "mail"}),
            None,
        )
        .await;
    let sha = "ef".repeat(32);
    assert_read_only(
        &d.get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
            .await
            .1,
        &sha,
    );
    let (status, body) = d.decide(&d.bob, id, "approve", &sha).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("tool_grant_required"))
    );
    assert_eq!(stored(&d, id).await.0, "pending");
    assert_eq!(decide(&d.w, id, "approve", &sha).await.0, 200);
    assert_eq!(stored(&d, id).await.0, "approved");
}

#[tokio::test]
async fn a_delegate_decision_on_b_needs_a_live_grant_and_a_revoked_grant_changes_nothing() {
    let (d, g) = decider_world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    // B: a second process on the same database with an empty registry; bob logs in there.
    let b = common::spawn_admin_server_tuned(
        d.w.pool.clone(),
        std::sync::Arc::new(Default::default()),
        |s| s,
    )
    .await;
    let token = common::http_login(b, "bob", PASSWORD).await;
    let on_b = |sha: String| {
        let token = token.clone();
        async move {
            let r = reqwest::Client::new()
                .post(format!("http://{b}/v1/delegated/approvals/{id}/decision"))
                .bearer_auth(token)
                .json(&json!({"decision": "approve", "arguments_sha256": sha}))
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let missing = {
        let r = reqwest::Client::new()
            .post(format!(
                "http://{b}/v1/delegated/approvals/{}/decision",
                Uuid::new_v4()
            ))
            .bearer_auth(&token)
            .json(&json!({"decision": "approve", "arguments_sha256": sha}))
            .send()
            .await
            .unwrap();
        (
            r.status().as_u16(),
            r.json::<Value>().await.unwrap_or(Value::Null),
        )
    };
    dh::revoke(&d.w.pool, g, "alice").await;
    assert_eq!(
        on_b(sha.clone()).await,
        missing,
        "a revoked grant is the answer for an unknown id"
    );
    assert_eq!(stored(&d, id).await.0, "pending", "nothing changed");
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (status, body) = on_b(sha.clone()).await;
    assert_eq!(
        (status, body["status"].as_str()),
        (200, Some("approved")),
        "{body}"
    );
    finish(&d.w, run).await;
    assert_eq!(sends(&d.w), 1);
}

#[tokio::test]
async fn a_delegate_decision_of_a_refused_row_is_404() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    d.tool_grant("bob", "capability:mail/send").await;
    let refused = dh::refused_row(&d.w.pool, "alice", "repeat_declined").await;
    for decision in ["approve", "deny"] {
        let (status, v) = d.decide(&d.bob, refused, decision, &"ef".repeat(32)).await;
        assert_eq!(
            (status, v["code"].as_str()),
            (404, Some("not_found")),
            "{decision}: {v}"
        );
    }
    assert!(decision_audit(&d).await.is_empty());
}
