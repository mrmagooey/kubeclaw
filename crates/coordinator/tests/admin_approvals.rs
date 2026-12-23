//! The admin approvals routes (docs/specs/2026-11-20-v2-structured-approvals.md section 4.6): `GET /admin/approvals`,
//! `GET /admin/approvals/:id` and `POST /admin/approvals/:id/deny`, driven against real gated turns. The admin server
//! shares the turn's `TurnControl`.

mod common;

use common::approvals_world::*;
use common::{done, insert_user, result_text};
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use serde_json::{json, Value};
use uuid::Uuid;

async fn deny_as(w: &W, bearer: &str, id: impl std::fmt::Display) -> (u16, Value) {
    let r = w.http.post(url(w, &format!("/admin/approvals/{id}/deny"))).bearer_auth(bearer).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

/// A stored, already denied approval of `principal` (no registry entry).
async fn seed_denied(w: &W, principal: Uuid, created_ago_secs: i64) -> Uuid {
    let id = Uuid::new_v4();
    ar::insert(
        &w.pool,
        &NewApproval {
            id,
            principal,
            turn_id: "t".into(),
            channel_instance: CHAN.into(),
            conversation_ref: "c".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "capability", "capability": "mail"}),
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "0".repeat(64),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(2),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE approval_request SET created_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(created_ago_secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(ar::resolve_row(&w.pool, id, "denied", "channel").await.unwrap());
    id
}

#[tokio::test]
async fn list_and_get_need_admin_approvals_read_and_never_show_arguments() {
    let w = world(vec![batch("c1"), done()]).await;
    let (r, id, sha) = start(&w, "c1").await;
    let nobody = admin_with(&w, "nobody", "").await;
    let reader = admin_with(&w, "reader", "read").await;
    for path in ["/admin/approvals".to_string(), format!("/admin/approvals/{id}")] {
        let (status, v) = get_as(&w, &nobody, &path).await;
        assert_eq!(status, 403, "{path}");
        assert!(v["message"].as_str().unwrap().contains("admin:approvals"), "{v}");
    }
    // Pending: the registry holds the arguments, the admin views must still not carry them.
    let (status, list) = get_as(&w, &reader, "/admin/approvals?status=pending").await;
    assert_eq!(status, 200, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let item = &list["items"][0];
    assert_eq!((item["id"].as_str(), item["user"]["username"].as_str(), item["status"].as_str()), (Some(id.to_string().as_str()), Some("alice"), Some("pending")));
    assert_eq!(item["arguments_sha256"], sha);
    assert!(item.get("arguments").is_none(), "{item}");
    let (status, got) = get_as(&w, &reader, &format!("/admin/approvals/{id}")).await;
    assert_eq!((status, got["user"]["username"].as_str(), got["status"].as_str()), (200, Some("alice"), Some("pending")));
    assert!(got.get("arguments").is_none(), "{got}");
    // The same object is `arguments`-free for the owner's list too; only her `GET :id` shows them.
    assert!(get(&w, &format!("/v1/approvals/{id}")).await.1.get("arguments").is_some());
    // Resolved (table path).
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    let (_, list) = get_as(&w, &reader, "/admin/approvals").await;
    assert_eq!(list["items"][0]["user"]["username"], "alice");
    assert!(list["items"][0].get("arguments").is_none());
    let (status, got) = get_as(&w, &reader, &format!("/admin/approvals/{id}")).await;
    assert_eq!((status, got["status"].as_str(), got["user"]["username"].as_str()), (200, Some("approved"), Some("alice")));
    assert!(got.get("arguments").is_none());
    // A missing id.
    assert_eq!(get_as(&w, &reader, &format!("/admin/approvals/{}", Uuid::new_v4())).await.0, 404);
    // A malformed id on an operator route names the input at fault (the owner's `/v1/approvals/:id` keeps its 404).
    assert_eq!(get_as(&w, &reader, "/admin/approvals/not-a-uuid").await.0, 400);
}

#[tokio::test]
async fn list_filters_by_user_and_state() {
    let w = world(vec![batch("c1"), done()]).await;
    let reader = admin_with(&w, "reader", "read").await;
    let bob = insert_user(&w.pool, "bob").await;
    let bob_denied = seed_denied(&w, bob.0, 60).await;
    let (r, id, sha) = start(&w, "c1").await;
    let ids = |v: &Value| -> Vec<String> {
        v["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap().to_string()).collect()
    };
    // Everyone's pending approvals, from the registry.
    let (_, v) = get_as(&w, &reader, "/admin/approvals?status=pending").await;
    assert_eq!(ids(&v), vec![id.to_string()]);
    // By user.
    let (_, v) = get_as(&w, &reader, "/admin/approvals?user=bob").await;
    assert_eq!(ids(&v), vec![bob_denied.to_string()]);
    assert_eq!(v["items"][0]["user"]["username"], "bob");
    let (_, v) = get_as(&w, &reader, "/admin/approvals?user=alice&status=pending").await;
    assert_eq!(ids(&v), vec![id.to_string()]);
    let (_, v) = get_as(&w, &reader, "/admin/approvals?user=bob&status=pending").await;
    assert!(ids(&v).is_empty());
    // By state, from the table.
    let (_, v) = get_as(&w, &reader, "/admin/approvals?status=denied").await;
    assert_eq!(ids(&v), vec![bob_denied.to_string()]);
    // Newest first, with a cursor.
    let (_, v) = get_as(&w, &reader, "/admin/approvals?limit=1").await;
    assert_eq!(ids(&v), vec![id.to_string()]);
    let cursor = v["next_cursor"].as_str().expect("a next page").to_string();
    let (_, v) = get_as(&w, &reader, &format!("/admin/approvals?limit=1&cursor={cursor}")).await;
    assert_eq!(ids(&v), vec![bob_denied.to_string()]);
    assert!(v["next_cursor"].is_null());
    // Unknown user and bad state.
    let (status, v) = get_as(&w, &reader, "/admin/approvals?user=ghost").await;
    assert_eq!((status, v["field"].as_str()), (404, Some("user")));
    let (status, v) = get_as(&w, &reader, "/admin/approvals?status=bogus").await;
    assert_eq!((status, v["code"].as_str(), v["field"].as_str()), (400, Some("invalid_status"), Some("status")));
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
}

#[tokio::test]
async fn deny_needs_admin_verb_and_reaches_the_model_as_operator_declined() {
    let call_twice = vec![call("c1"), call("c2"), StreamEvent::End { stop_reason: "tool_use".into() }];
    let w = world(vec![call_twice, done()]).await;
    let (r, id, _sha) = start(&w, "c1").await;
    let reader = admin_with(&w, "reader", "read").await;
    let nobody = admin_with(&w, "nobody", "").await;
    let denier = admin_with(&w, "denier", "admin").await;
    // Neither a read grant nor no grant may deny, and nothing changed.
    let (status, v) = deny_as(&w, &reader, id).await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(deny_as(&w, &nobody, id).await.0, 403);
    assert!(w.deps.turn_control.approvals().get(id).is_some(), "a refused deny left the approval pending");
    let (status, v) = deny_as(&w, &denier, id).await;
    assert_eq!((status, v["status"].as_str(), v["resolution"].as_str(), v["user"]["username"].as_str()), (200, Some("denied"), Some("admin"), Some("alice")));
    assert!(v.get("arguments").is_none());
    finish(&w, r).await;
    assert_eq!(sends(&w), 0);
    const OPERATOR: &str = "An operator declined this tool call.";
    let requests = w.llm.requests();
    assert_eq!(result_text(&requests[1], "c1"), OPERATOR);
    assert_eq!(result_text(&requests[1], "c2"), OPERATOR, "the repeat gets the same text");
    let denier_id: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'denier'"#).fetch_one(&w.pool).await.unwrap();
    assert_eq!(
        audit(&w.pool).await,
        vec![
            ("operator_denied".to_string(), Some(format!("admin:{denier_id}"))),
            // The repeat is the gate's own refusal, not a decision, so it carries the channel as its `via`.
            ("repeat_declined".to_string(), Some(format!("channel:{CHAN}"))),
        ]
    );
    assert_eq!(rows(&w.pool).await, vec![("denied".to_string(), Some("admin".to_string()))]);
}

#[tokio::test]
async fn deny_on_resolved_is_409_not_pending() {
    let w = world(vec![batch("c1"), done()]).await;
    let denier = admin_with(&w, "denier", "admin").await;
    let (r, id, sha) = start(&w, "c1").await;
    assert_eq!(decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    let (status, v) = deny_as(&w, &denier, id).await;
    assert_eq!((status, v["code"].as_str(), v["status"].as_str()), (409, Some("not_pending"), Some("approved")));
    // The state is the stored one: nothing about the approval changed.
    assert_eq!(rows(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
    // A missing id is a 404.
    assert_eq!(deny_as(&w, &denier, Uuid::new_v4()).await.0, 404);
    assert_eq!(deny_as(&w, &denier, "not-a-uuid").await.0, 400);
}

#[tokio::test]
async fn an_admin_deny_answers_200_with_the_committed_row_and_never_202() {
    let w = world(vec![batch("c1"), done()]).await;
    let denier = admin_with(&w, "denier", "admin").await;
    let (r, id, _sha) = start(&w, "c1").await;
    let (status, v) = deny_as(&w, &denier, id).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!((v["status"].as_str(), v["user"]["username"].as_str()), (Some("denied"), Some("alice")));
    assert_eq!(rows(&w.pool).await, vec![("denied".to_string(), Some("admin".to_string()))]);
    finish(&w, r).await;
    assert_eq!(sends(&w), 0);
}

#[tokio::test]
async fn the_admin_views_and_the_deny_response_carry_the_rationale_or_null() {
    let w = world(vec![batch_why("c1", "to send the weekly report"), batch("c2"), done(), done()]).await;
    let reader = admin_with(&w, "reader", "read").await;
    let denier = admin_with(&w, "denier", "admin").await;
    let (r1, id1, _) = start(&w, "c1").await;
    let (r2, id2, _) = start(&w, "c2").await;
    let (_, list) = get_as(&w, &reader, "/admin/approvals?status=pending").await;
    let by_id = |v: &Value, id: Uuid| {
        v["items"].as_array().unwrap().iter().find(|i| i["id"] == id.to_string()).cloned().expect("listed")
    };
    assert_eq!(by_id(&list, id1)["rationale"], "to send the weekly report");
    let none = by_id(&list, id2);
    assert!(none.as_object().unwrap().contains_key("rationale") && none["rationale"].is_null(), "{none}");
    let (_, got) = get_as(&w, &reader, &format!("/admin/approvals/{id1}")).await;
    assert_eq!(got["rationale"], "to send the weekly report");
    let (status, denied) = deny_as(&w, &denier, id1).await;
    assert_eq!(status, 200, "{denied}");
    assert_eq!(denied["rationale"], "to send the weekly report");
    assert_eq!(deny_as(&w, &denier, id2).await.0, 200);
    finish(&w, r1).await;
    finish(&w, r2).await;
    // Resolved rows come from the table and keep it.
    let (_, got) = get_as(&w, &reader, &format!("/admin/approvals/{id1}")).await;
    assert_eq!((got["status"].as_str(), got["rationale"].as_str()), (Some("denied"), Some("to send the weekly report")));
    // The admin deny's decision audit row carries it too.
    let rows: Vec<(Option<String>,)> =
        sqlx::query_as("SELECT rationale FROM authz_audit WHERE resource = 'approval:mail__send' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows.iter().filter(|(r,)| r.as_deref() == Some("to send the weekly report")).count(), 1, "{rows:?}");
    assert_eq!(rows.iter().filter(|(r,)| r.is_none()).count(), 1, "{rows:?}");
}

// ---- refused rows: operators see them, answer a deny with 409 ----

use common::delegated_http as dh;

#[tokio::test]
async fn admin_list_shows_a_refused_row_and_status_refused_is_200() {
    let w = world(vec![]).await;
    let reader = admin_with(&w, "reader", "read").await;
    let id = dh::refused_row(&w.pool, "alice", "approval_backlog").await;
    let (status, v) = get_as(&w, &reader, "/admin/approvals").await;
    assert_eq!(status, 200, "{v}");
    let item = &v["items"][0];
    assert_eq!((item["id"].as_str(), item["status"].as_str(), item["resolution"].as_str()), (Some(id.to_string().as_str()), Some("refused"), Some("approval_backlog")));
    let (status, v) = get_as(&w, &reader, "/admin/approvals?status=refused").await;
    assert_eq!((status, v["items"].as_array().map(Vec::len)), (200, Some(1)), "{v}");
    // The five lifecycle filters do not match it.
    let (_, v) = get_as(&w, &reader, "/admin/approvals?status=denied").await;
    assert!(v["items"].as_array().unwrap().is_empty());
    let (status, v) = get_as(&w, &reader, "/admin/approvals?status=bogus").await;
    assert_eq!((status, v["code"].as_str()), (400, Some("invalid_status")));
}

#[tokio::test]
async fn admin_get_returns_a_refused_row() {
    let w = world(vec![]).await;
    let reader = admin_with(&w, "reader", "read").await;
    let id = dh::refused_row(&w.pool, "alice", "repeat_declined").await;
    let (status, v) = get_as(&w, &reader, &format!("/admin/approvals/{id}")).await;
    assert_eq!((status, v["status"].as_str(), v["user"]["username"].as_str()), (200, Some("refused"), Some("alice")), "{v}");
    assert!(v.get("arguments").is_none());
}

#[tokio::test]
async fn operator_deny_of_a_refused_row_is_409_not_pending_with_status_refused() {
    let w = world(vec![]).await;
    let op = admin_with(&w, "op", "admin").await;
    let id = dh::refused_row(&w.pool, "alice", "approval_backlog").await;
    let (status, v) = deny_as(&w, &op, id).await;
    assert_eq!((status, v["code"].as_str(), v["status"].as_str()), (409, Some("not_pending"), Some("refused")), "{v}");
    let (_, got) = get_as(&w, &op, &format!("/admin/approvals/{id}")).await;
    assert_eq!(got["status"], "refused", "unchanged");
}
