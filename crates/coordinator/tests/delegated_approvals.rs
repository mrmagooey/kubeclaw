//! Delegated access, cycle 2 (docs/specs/2026-12-05-v2-delegated-access.md D4-D6, D13): `GET /v1/delegated/approvals`,
//! `GET /v1/delegated/approvals/:id` and `GET /v1/delegated/approval-events` against real gated turns of alice. bob is the delegate,
//! carol another user, dave a user with no grant at all. Every refusal has an accepted twin that differs only in the tested property.

mod common;

use std::time::Duration;

use common::approvals_world::*;
use common::delegated_http::{self as dh, Sse};
use common::insert_user;
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalView};
use kubeclaw_store::access_grant::{self, Scope};
use serde_json::{json, Value};
use uuid::Uuid;

/// A token of the arguments that must never reach a delegate.
const MARKER: &str = "SECRET-ARG-MARKER-5531";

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
}

async fn add(w: &W, name: &str) -> String {
    let p = insert_user(&w.pool, name).await;
    seed_password(&w.pool, p).await;
    common::http_login(w.addr, name, PASSWORD).await
}

async fn world_tuned(script: Vec<Vec<StreamEvent>>, keepalive: Option<Duration>) -> D {
    let w = world_with(script, Duration::from_secs(60), move |s| match keepalive {
        Some(k) => s.with_approval_keepalive(k),
        None => s,
    })
    .await;
    let (bob, carol, dave) = (
        add(&w, "bob").await,
        add(&w, "carol").await,
        add(&w, "dave").await,
    );
    D {
        w,
        bob,
        carol,
        dave,
    }
}

async fn world(script: Vec<Vec<StreamEvent>>) -> D {
    world_tuned(script, None).await
}

impl D {
    async fn grant(&self, delegate: &str, target: &str, scopes: &[Scope]) -> Uuid {
        dh::grant(&self.w.pool, delegate, target, scopes, "alice").await
    }

    async fn get(&self, token: &str, path: &str) -> (u16, Value) {
        dh::get(self.w.addr, token, path).await
    }
}

fn items(v: &Value) -> Vec<Value> {
    v["items"].as_array().unwrap().clone()
}

/// No part of the body may carry the arguments, their digest or the field names.
fn assert_no_arguments(body: &Value, sha: &str) {
    let text = body.to_string();
    for needle in [MARKER, sha, "\"arguments\"", "arguments_sha256"] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
}

#[tokio::test]
async fn a_delegate_with_approvals_read_sees_the_pending_approval_with_the_owners_label() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let (run, id, sha) = start(&d.w, "c1").await;

    let (status, list) = d
        .get(&d.bob, "/v1/delegated/approvals?status=pending")
        .await;
    assert_eq!(status, 200, "{list}");
    let got = items(&list);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["id"], id.to_string());
    assert_eq!(
        (got[0]["tool"].as_str(), got[0]["status"].as_str()),
        (Some("mail__send"), Some("pending"))
    );
    assert_eq!(got[0]["user"]["username"], "alice");
    assert_eq!(got[0]["user"]["integration"], false);
    assert!(got[0]["user"]["id"].is_string());
    assert_eq!(got[0]["can_decide"], false);
    assert_no_arguments(&list, &sha);

    let (status, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(
        (
            one["id"].as_str(),
            one["user"]["username"].as_str(),
            one["can_decide"].clone()
        ),
        (Some(id.to_string().as_str()), Some("alice"), json!(false))
    );
    assert_no_arguments(&one, &sha);

    // `?user=` narrows; the all-targets list is the same.
    let (_, named) = d
        .get(&d.bob, "/v1/delegated/approvals?user=alice&status=pending")
        .await;
    assert_eq!(items(&named).len(), 1);
    let (_, all) = d.get(&d.bob, "/v1/delegated/approvals").await;
    assert_eq!(items(&all).len(), 1);

    // The owner decides; the delegate then sees it resolved in the stored list, still without arguments.
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
    let (_, resolved) = d.get(&d.bob, "/v1/delegated/approvals?status=denied").await;
    assert_eq!(items(&resolved).len(), 1);
    assert_eq!(items(&resolved)[0]["user"]["username"], "alice");
    assert_no_arguments(&resolved, &sha);
    let (_, gone) = d
        .get(&d.bob, "/v1/delegated/approvals?status=pending")
        .await;
    assert!(items(&gone).is_empty());
}

#[tokio::test]
async fn a_grant_with_approvals_decide_also_reads_and_the_owners_own_routes_stay_own() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsDecide]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let (status, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["can_decide"], false, "cycle 2: constant");
    // The owner route is unchanged: alice sees her own with arguments and digest, bob sees none of hers there.
    let (_, own) = get(&d.w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(own["arguments"]["to"], MARKER);
    let (_, bobs) = d.get(&d.bob, "/v1/approvals?status=pending").await;
    assert!(items(&bobs).is_empty());
    assert_eq!(d.get(&d.bob, &format!("/v1/approvals/{id}")).await.0, 404);
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn without_an_active_covering_grant_everything_is_the_missing_id_404() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    let missing = Uuid::new_v4();
    let wrong_scope = d
        .grant(
            "bob",
            "alice",
            &[Scope::Activity, Scope::RunsRead, Scope::UsageRead],
        )
        .await;
    d.grant("carol", "bob", &[Scope::ApprovalsRead]).await; // a grant on ANOTHER target
    let (run, id, sha) = start(&d.w, "c1").await;

    let reference = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{missing}"))
        .await;
    assert_eq!(reference.0, 404);
    for (who, token) in [
        ("wrong scope", &d.bob),
        ("other target", &d.carol),
        ("no grant", &d.dave),
    ] {
        let got = d.get(token, &format!("/v1/delegated/approvals/{id}")).await;
        assert_eq!(
            got, reference,
            "{who}: a foreign id is indistinguishable from a missing one"
        );
        let (status, list) = d.get(token, "/v1/delegated/approvals").await;
        assert_eq!((status, items(&list).len()), (200, 0), "{who}");
        let (_, pending) = d.get(token, "/v1/delegated/approvals?status=pending").await;
        assert!(items(&pending).is_empty(), "{who}");
        let (status, body) = d.get(token, "/v1/delegated/approvals?user=alice").await;
        assert_eq!(
            (status, body["code"].as_str(), body["field"].as_str()),
            (404, Some("not_found"), Some("user")),
            "{who}"
        );
    }
    // `?user=` that does not exist answers like one that is not visible.
    let unknown = d.get(&d.dave, "/v1/delegated/approvals?user=nobody").await;
    assert_eq!(
        unknown,
        d.get(&d.dave, "/v1/delegated/approvals?user=alice").await
    );
    // The twin: widening the scope makes the same read succeed.
    access_grant::revoke(&d.w.pool, wrong_scope, dh::uid(&d.w.pool, "alice").await)
        .await
        .unwrap();
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    assert_eq!(
        d.get(&d.bob, &format!("/v1/delegated/approvals/{id}"))
            .await
            .0,
        200
    );
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn an_expired_a_revoked_and_an_integration_delegates_grant_read_nothing() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let missing = d
        .get(
            &d.bob,
            &format!("/v1/delegated/approvals/{}", Uuid::new_v4()),
        )
        .await;
    let path = format!("/v1/delegated/approvals/{id}");

    let g = d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    assert_eq!(d.get(&d.bob, &path).await.0, 200);
    dh::expire(&d.w.pool, g).await;
    assert_eq!(d.get(&d.bob, &path).await, missing, "expired");
    assert!(items(
        &d.get(&d.bob, "/v1/delegated/approvals?status=pending")
            .await
            .1
    )
    .is_empty());

    let g = d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    assert_eq!(d.get(&d.bob, &path).await.0, 200);
    dh::revoke(&d.w.pool, g, "alice").await;
    assert_eq!(d.get(&d.bob, &path).await, missing, "revoked");

    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    assert_eq!(d.get(&d.bob, &path).await.0, 200);
    assert!(
        access_grant::set_integration(&d.w.pool, dh::uid(&d.w.pool, "bob").await, true)
            .await
            .unwrap()
    );
    assert_eq!(
        d.get(&d.bob, &path).await,
        missing,
        "delegate flagged integration"
    );
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn an_api_key_is_session_required_on_every_route() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let key = dh::api_key(d.w.addr, &d.bob, "bob").await;
    for path in [
        "/v1/delegated/approvals",
        "/v1/delegated/approvals/00000000-0000-0000-0000-000000000000",
    ] {
        let (status, body) = d.get(&key, path).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (403, Some("session_required")),
            "{path}"
        );
    }
    let refused = Sse::open(d.w.addr, &key, "/v1/delegated/approval-events")
        .await
        .err()
        .unwrap();
    assert_eq!(
        (refused.0, refused.1["code"].as_str()),
        (403, Some("session_required"))
    );
    // The twin: the same user's session passes.
    assert_eq!(d.get(&d.bob, "/v1/delegated/approvals").await.0, 200);
}

#[tokio::test]
async fn a_delegates_own_approvals_are_not_on_the_delegated_routes() {
    let d = world(vec![marker_batch("c1"), common::done()]).await;
    // alice is the DELEGATE of bob here, and has a pending approval of her own.
    dh::grant(&d.w.pool, "alice", "bob", &[Scope::ApprovalsRead], "carol").await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let (status, list) = get(&d.w, "/v1/delegated/approvals").await;
    assert_eq!((status, items(&list).len()), (200, 0), "no self view");
    assert_eq!(
        get(&d.w, &format!("/v1/delegated/approvals/{id}")).await.0,
        404
    );
    assert_eq!(
        get(&d.w, "/v1/delegated/approvals?user=alice").await.1["code"],
        "not_found"
    );
    assert_eq!(
        items(&get(&d.w, "/v1/approvals?status=pending").await.1).len(),
        1,
        "her own route still lists it"
    );
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

#[tokio::test]
async fn the_state_filter_and_the_paging_follow_the_owner_route() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let alice = dh::uid(&d.w.pool, "alice").await;
    for i in 0..3 {
        let a = kubeclaw_store::approval_request::NewApproval {
            id: Uuid::new_v4(),
            principal: alice,
            turn_id: format!("t{i}"),
            channel_instance: CHAN.into(),
            conversation_ref: "c".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: Some("because".into()),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        };
        kubeclaw_store::approval_request::insert(&d.w.pool, &a)
            .await
            .unwrap();
    }
    let (status, bad) = d.get(&d.bob, "/v1/delegated/approvals?status=bogus").await;
    assert_eq!(
        (status, bad["code"].as_str(), bad["field"].as_str()),
        (400, Some("invalid_status"), Some("status"))
    );
    // The owner's name for the filter is not accepted here: strict input, with the parameter named.
    let (status, bad) = d.get(&d.bob, "/v1/delegated/approvals?state=pending").await;
    assert_eq!(
        (status, bad["code"].as_str(), bad["field"].as_str()),
        (400, Some("unknown_parameter"), Some("state"))
    );
    let (_, first) = d.get(&d.bob, "/v1/delegated/approvals?limit=2").await;
    assert_eq!(items(&first).len(), 2);
    let cursor = first["next_cursor"].as_str().unwrap();
    let (_, second) = d
        .get(
            &d.bob,
            &format!("/v1/delegated/approvals?limit=2&cursor={cursor}"),
        )
        .await;
    assert_eq!(items(&second).len(), 1);
    assert!(second["next_cursor"].is_null());
    assert_eq!(items(&first)[0]["rationale"], "because");
    assert!(items(&first)[0].get("arguments_sha256").is_none());
}

#[tokio::test]
async fn a_parked_stored_approval_is_listed_and_read_like_a_live_one_without_its_arguments() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let (run, approval) = dh::park_run_rows(&d.w.pool, "alice", MARKER).await;
    let key_label = |v: &Value| {
        (
            v["agent_run"]["id"].clone(),
            v["agent_run"]["api_key"]["name"].clone(),
        )
    };
    let expected = (json!(run), json!(dh::PARKED_KEY_NAME));

    let (_, pending) = d
        .get(&d.bob, "/v1/delegated/approvals?status=pending")
        .await;
    assert_eq!(items(&pending).len(), 1, "{pending}");
    let item = &items(&pending)[0];
    assert_eq!(
        (item["parked"].clone(), item["user"]["username"].clone()),
        (json!(true), json!("alice"))
    );
    assert_eq!(key_label(item), expected, "{item}");
    let (status, one) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{approval}"))
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(key_label(&one), expected, "{one}");
    let mut sse = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    assert_eq!(key_label(&snap.data["items"][0]), expected, "{}", snap.data);
    for (what, body) in [("list", &pending), ("get", &one), ("snapshot", &snap.data)] {
        assert_no_arguments(body, &"ef".repeat(32));
        assert!(
            !body.to_string().contains("canonical_args"),
            "{what}: {body}"
        );
    }
    // The twin: the owner reads her own parked approval with its arguments.
    let (_, own) = get(&d.w, &format!("/v1/approvals/{approval}")).await;
    assert!(
        own.to_string().contains(MARKER),
        "the owner route is unchanged: {own}"
    );
    assert_eq!(
        d.get(&d.carol, &format!("/v1/delegated/approvals/{approval}"))
            .await
            .0,
        404
    );
}

/// A pending approval of `owner` published on the registry, as a real turn would: the event a stream must deliver, or filter.
async fn publish(d: &D, owner: &str) -> String {
    let id = Uuid::new_v4();
    let a = kubeclaw_store::approval_request::NewApproval {
        id,
        principal: dh::uid(&d.w.pool, owner).await,
        turn_id: "t".into(),
        channel_instance: CHAN.into(),
        conversation_ref: "c".into(),
        tool: "mail__send".into(),
        source: json!({"kind": "capability"}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    kubeclaw_store::approval_request::insert(&d.w.pool, &a)
        .await
        .unwrap();
    let row = kubeclaw_store::approval_request::get(&d.w.pool, id)
        .await
        .unwrap()
        .unwrap();
    let view = ApprovalView::from(&row);
    d.w.deps
        .turn_control
        .approvals()
        .emit(ApprovalEvent::Created(view));
    id.to_string()
}

async fn open_events(d: &D, token: &str) -> Sse {
    let mut sse = Sse::open(d.w.addr, token, "/v1/delegated/approval-events")
        .await
        .unwrap();
    assert_eq!(sse.next().await.name, "snapshot");
    sse
}

/// The filtered event came first, then the sentinel of carol (visible): the sentinel must be the NEXT frame.
async fn assert_sentinel_next(d: &D, sse: &mut Sse, filtered: &str, why: &str) {
    let _ = publish(d, filtered).await;
    let sentinel = publish(d, "carol").await;
    let f = sse.next().await;
    assert_eq!(
        (f.name.as_str(), f.data["id"].as_str()),
        ("approval.created", Some(sentinel.as_str())),
        "{why}: the filtered event must not arrive before the sentinel"
    );
}

#[tokio::test]
async fn the_stream_drops_a_wrong_scope_and_an_other_target_grant() {
    let d = world(vec![]).await;
    d.grant("bob", "carol", &[Scope::ApprovalsRead]).await;
    // Another target: bob holds no grant on alice at all.
    let mut sse = open_events(&d, &d.bob).await;
    assert_sentinel_next(&d, &mut sse, "alice", "other target").await;
    // Wrong scope: a grant on alice that does not cover approvals_read (alice is a candidate, the per-event check refuses her).
    d.grant("bob", "alice", &[Scope::Activity, Scope::RunsRead])
        .await;
    let mut sse = open_events(&d, &d.bob).await;
    assert_sentinel_next(&d, &mut sse, "alice", "wrong scope").await;
}

#[tokio::test]
async fn the_stream_drops_an_expired_grant_and_a_delegate_flagged_integration() {
    let d = world(vec![]).await;
    d.grant("bob", "carol", &[Scope::ApprovalsRead]).await;
    let g = d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let mut sse = open_events(&d, &d.bob).await;
    let _ = publish(&d, "alice").await;
    assert_eq!(
        sse.next().await.data["user"]["username"],
        "alice",
        "the twin: the grant delivers"
    );
    dh::expire(&d.w.pool, g).await;
    assert_sentinel_next(&d, &mut sse, "alice", "expired").await;

    // An integration delegate has no active grant at all, so there is no visible sentinel while the flag is set: the filtered event
    // is published, given time to be consumed (a late consumer would deliver it once the flag is cleared and fail the test), the flag
    // is cleared, and the sentinel must be the next frame.
    let d = world(vec![]).await;
    d.grant("bob", "carol", &[Scope::ApprovalsRead]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let mut sse = open_events(&d, &d.bob).await;
    let bob = dh::uid(&d.w.pool, "bob").await;
    assert!(access_grant::set_integration(&d.w.pool, bob, true)
        .await
        .unwrap());
    let _ = publish(&d, "alice").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(access_grant::set_integration(&d.w.pool, bob, false)
        .await
        .unwrap());
    let sentinel = publish(&d, "carol").await;
    let f = sse.next().await;
    assert_eq!(
        f.data["id"].as_str(),
        Some(sentinel.as_str()),
        "integration delegate"
    );
}

#[tokio::test]
async fn a_grant_created_while_the_stream_is_open_delivers_after_the_next_keepalive() {
    let d = world_tuned(vec![], Some(Duration::from_millis(150))).await;
    let mut sse = open_events(&d, &d.bob).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    // The second keepalive began after the grant was committed, so its reload saw it.
    sse.keepalives(2).await;
    let id = publish(&d, "alice").await;
    let f = sse.next().await;
    assert_eq!(
        (
            f.name.as_str(),
            f.data["id"].as_str(),
            f.data["user"]["username"].as_str()
        ),
        ("approval.created", Some(id.as_str()), Some("alice"))
    );
}

#[tokio::test]
async fn the_stream_delivers_a_visible_owners_events_and_stops_after_a_revoke() {
    let d = world(vec![
        marker_batch("c1"),
        common::done(),
        marker_batch("c2"),
        common::done(),
    ])
    .await;
    let g = d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    d.grant("bob", "carol", &[Scope::ApprovalsRead]).await;
    let mut sse = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = sse.next().await;
    assert_eq!(
        (
            snap.name.as_str(),
            snap.data["items"].as_array().unwrap().len()
        ),
        ("snapshot", 0)
    );

    let (run, id, sha) = start(&d.w, "c1").await;
    let created = sse.next().await;
    assert_eq!(created.name, "approval.created");
    assert_eq!(
        (
            created.data["id"].as_str(),
            created.data["user"]["username"].as_str()
        ),
        (Some(id.to_string().as_str()), Some("alice"))
    );
    assert_eq!(created.data["can_decide"], false);
    assert_no_arguments(&created.data, &sha);
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    let resolved = sse.next().await;
    assert_eq!(
        (resolved.name.as_str(), resolved.data["status"].as_str()),
        ("approval.resolved", Some("denied"))
    );
    finish(&d.w, run).await;

    dh::revoke(&d.w.pool, g, "alice").await;
    let (run, id, sha) = start(&d.w, "c2").await;
    let sentinel = publish(&d, "carol").await;
    let f = sse.next().await;
    assert_eq!(
        f.data["id"].as_str(),
        Some(sentinel.as_str()),
        "no event of alice after the revoke"
    );
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
    let sentinel = publish(&d, "carol").await;
    let f = sse.next().await;
    assert_eq!(
        f.data["id"].as_str(),
        Some(sentinel.as_str()),
        "nor her resolution"
    );
}

#[tokio::test]
async fn the_stream_snapshot_lists_only_visible_pending_approvals_and_a_dead_session_ends_it() {
    let d = world_tuned(
        vec![marker_batch("c1"), common::done()],
        Some(Duration::from_millis(150)),
    )
    .await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let (run, id, sha) = start(&d.w, "c1").await;
    let mut seen = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = seen.next().await;
    assert_eq!(snap.data["items"].as_array().unwrap().len(), 1);
    assert_eq!(snap.data["items"][0]["user"]["username"], "alice");
    assert_no_arguments(&snap.data, &sha);
    let mut other = Sse::open(d.w.addr, &d.dave, "/v1/delegated/approval-events")
        .await
        .unwrap();
    assert_eq!(
        other.next().await.data["items"].as_array().unwrap().len(),
        0
    );
    // A session that ended closes the stream at a keepalive.
    let r = reqwest::Client::new()
        .delete(format!("http://{}/v1/session", d.w.addr))
        .bearer_auth(&d.bob)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    assert!(
        seen.closed_within(Duration::from_secs(5)).await,
        "the stream ended with its session"
    );
    assert_eq!(decide(&d.w, id, "deny", &sha).await.0, 200);
    finish(&d.w, run).await;
}

// ---- refused rows (a capability run's park refused at the gate): invisible to a delegate ----

#[tokio::test]
async fn delegate_get_list_stream_and_status_refused_never_show_a_refused_row() {
    let d = world(vec![]).await;
    d.grant("bob", "alice", &[Scope::ApprovalsRead]).await;
    let refused = dh::refused_row(&d.w.pool, "alice", "approval_backlog").await;
    let (status, v) = d
        .get(&d.bob, &format!("/v1/delegated/approvals/{refused}"))
        .await;
    assert_eq!(
        (status, v["code"].as_str()),
        (404, Some("not_found")),
        "{v}"
    );
    let (status, list) = d.get(&d.bob, "/v1/delegated/approvals").await;
    assert_eq!(status, 200, "{list}");
    assert!(items(&list).is_empty(), "{list}");
    let (status, v) = d
        .get(&d.bob, "/v1/delegated/approvals?status=refused")
        .await;
    assert_eq!(
        (status, v["code"].as_str(), v["field"].as_str()),
        (400, Some("invalid_status"), Some("status")),
        "{v}"
    );
    let mut sse = Sse::open(d.w.addr, &d.bob, "/v1/delegated/approval-events")
        .await
        .unwrap();
    let snap = sse.next().await;
    assert_eq!(snap.name, "snapshot");
    assert!(items(&snap.data).is_empty(), "{}", snap.data);
}
