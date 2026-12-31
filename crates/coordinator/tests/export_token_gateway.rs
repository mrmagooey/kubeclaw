//! The file retrieval token (docs/specs/2026-12-30-v2-run-file-export.md 8.6): issued in the answer of a capability's run start and by
//! `POST /v1/tasks/:external_id/export-token`, only for a capability whose live manifest declares `uses.exports` and only for an anchor
//! it owns; refused by every other gateway route. The world is the background-run harness (`echo`, alice, the running task `parent-1`).

mod common;

use common::cbr_world::*;
use kubeclaw_broker::{DelegationClaims, DelegationMode, ExportAnchorClaim, ExportReadClaims};
use kubeclaw_coordinator::export::memory::MemoryStore;
use kubeclaw_coordinator::export::{ExportConfig, Exports};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The retention of the test installation.
const RETAIN: Duration = Duration::from_secs(7200);
/// `exp - iat` of every retrieval token: 30 days plus the retention.
const LIFETIME: i64 = 30 * 86_400 + 7200;
fn exports_uses() -> Value {
    json!({"tasks": true, "exports": true, "agents": ["general"]})
}

fn exports() -> Arc<Exports> {
    Exports::new(
        ExportConfig {
            endpoint: "http://garage:3900".into(),
            region: "garage".into(),
            bucket: "exports".into(),
            prefix: "kubeclaw-exports".into(),
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            file_max_bytes: 1 << 20,
            task_max_bytes: 1 << 20,
            principal_max_bytes: 0,
            total_max_bytes: 0,
            retain: RETAIN,
        },
        Arc::new(MemoryStore::new()),
    )
}

/// The world with `uses` and the gateway served with exports on (`on`) or off.
async fn world_on(replies: Vec<&str>, uses: Value, on: bool) -> (W, Http) {
    let w = world(replies).await;
    set_uses(&w, uses).await;
    let h = serve(&w, move |s| s.with_exports(on.then(exports)), true).await;
    (w, h)
}

async fn svc_id(w: &W) -> Uuid {
    kubeclaw_store::identity::service_principal_id(&w.pool, "echo")
        .await
        .unwrap()
        .expect("svc:echo")
}

async fn set_svc_epoch(w: &W, epoch: i32) {
    sqlx::query(r#"UPDATE "user" SET token_epoch = $1 WHERE username = 'svc:echo'"#)
        .bind(epoch)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// `echo`'s own service token at `epoch`.
fn svc_token(h: &Http, svc: Uuid, epoch: i32) -> String {
    h.ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: svc.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(epoch),
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(600),
        )
        .unwrap()
}

/// The verified claims of the `export_token` in `v`.
fn token_claims(h: &Http, v: &Value) -> ExportReadClaims {
    let token = v["export_token"]
        .as_str()
        .unwrap_or_else(|| panic!("no export_token: {v}"));
    h.ring
        .verify_export_read(token)
        .expect("the token verifies")
}

fn export_path(ext: &str) -> String {
    format!("/v1/tasks/{ext}/export-token")
}

/// A POST of an empty body to the task route with `token`: status, headers, raw body.
async fn mint_raw(h: &Http, ext: &str, token: &str) -> (u16, reqwest::header::HeaderMap, String) {
    let resp = reqwest::Client::new()
        .post(format!("{}{}", h.base, export_path(ext)))
        .header("x-kubeclaw-delegation", token)
        .send()
        .await
        .unwrap();
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    (status, headers, resp.text().await.unwrap())
}

async fn post_json(
    h: &Http,
    path: &str,
    token: &str,
    body: &Value,
) -> (u16, reqwest::header::HeaderMap, String) {
    let resp = reqwest::Client::new()
        .post(format!("{}{path}", h.base))
        .header("x-kubeclaw-delegation", token)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    (status, headers, resp.text().await.unwrap())
}

async fn audit_rows(w: &W, resource: &str, reason: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = $2")
        .bind(resource)
        .bind(reason)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// A foreground start of `general` with a live Turn token of `echo`.
async fn foreground(w: &W, h: &Http) -> (u16, Value) {
    let token = turn_token(w, h, "capability:echo", None).await;
    let body = json!({"profile": "general", "task": "go"});
    let (status, _, v) = call_post(h, &token, &body.to_string()).await;
    (status, v)
}

#[tokio::test]
async fn a_background_start_carries_a_token_for_the_capability_task() {
    let (w, h) = world_on(vec![], exports_uses(), true).await;
    set_svc_epoch(&w, 3).await;
    let token = common::task_token(&h.ring, &w.parent, "echo", 3);
    let (status, v) = h.post(&token, None, &bg_body()).await;
    assert_eq!(status, 202, "{v}");
    let c = token_claims(&h, &v);
    assert_eq!(
        (c.sub.clone(), c.cap.as_str(), c.anchor.clone(), c.epoch),
        (
            svc_id(&w).await.to_string(),
            "echo",
            ExportAnchorClaim::Task(w.parent.id.0),
            3
        )
    );
    assert_eq!(c.exp - c.iat, LIFETIME);
    // The token is a field of the run view, which is otherwise unchanged.
    assert_eq!(v["started_via"], "capability:echo");
    assert!(v["result"].is_null(), "{v}");
}

#[tokio::test]
async fn a_replayed_start_carries_a_token_too() {
    let (w, h) = world_on(vec![], exports_uses(), true).await;
    let (first, a) = h.start(&w, Some("key-1")).await;
    let (second, b) = h.start(&w, Some("key-1")).await;
    assert_eq!((first, second), (202, 200), "{a} {b}");
    assert_eq!(a["id"], b["id"]);
    let (ca, cb) = (token_claims(&h, &a), token_claims(&h, &b));
    assert_eq!(cb.anchor, ExportAnchorClaim::Task(w.parent.id.0));
    assert_eq!((ca.anchor, ca.cap), (cb.anchor, cb.cap));
    assert_ne!(ca.jti, cb.jti, "a replay mints a fresh token");
}

#[tokio::test]
async fn a_foreground_start_carries_a_token_for_its_anchor() {
    let (w, h) = world_on(vec!["REPORT"], exports_uses(), true).await;
    let (status, v) = foreground(&w, &h).await;
    assert_eq!(status, 200, "{v}");
    let run: Uuid = v["run_id"].as_str().unwrap().parse().unwrap();
    // A capability's foreground run outside any task: the anchor is the run, which the capability started.
    let c = token_claims(&h, &v);
    assert_eq!(
        (
            c.sub.clone(),
            c.cap.as_str(),
            c.anchor.clone(),
            c.epoch,
            c.exp - c.iat
        ),
        (
            svc_id(&w).await.to_string(),
            "echo",
            ExportAnchorClaim::Run(run),
            0,
            LIFETIME
        )
    );
    assert_eq!(v["status"], "completed", "{v}");
}

#[tokio::test]
async fn no_token_without_uses_exports() {
    let (w, h) = world_on(
        vec!["REPORT"],
        json!({"tasks": true, "agents": ["general"]}),
        true,
    )
    .await;
    let (status, v) = h.start(&w, Some("k")).await;
    assert_eq!(status, 202, "{v}");
    assert!(v.get("export_token").is_none(), "{v}");
    let (status, v) = h.start(&w, Some("k")).await;
    assert_eq!(status, 200, "{v}");
    assert!(v.get("export_token").is_none(), "{v}");
    let (status, v) = foreground(&w, &h).await;
    assert_eq!(status, 200, "{v}");
    assert!(v.get("export_token").is_none(), "{v}");
}

#[tokio::test]
async fn no_token_when_exports_are_off() {
    let (w, h) = world_on(vec!["REPORT"], exports_uses(), false).await;
    let (status, v) = h.start(&w, None).await;
    assert_eq!(status, 202, "{v}");
    assert!(v.get("export_token").is_none(), "{v}");
    let (status, v) = foreground(&w, &h).await;
    assert_eq!(status, 200, "{v}");
    assert!(v.get("export_token").is_none(), "{v}");
    // The task route has nothing to mint either.
    let (status, _, body) = mint_raw(&h, "parent-1", &svc_token(&h, svc_id(&w).await, 0)).await;
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("operation_not_configured"), "{body}");
}

#[tokio::test]
async fn the_task_route_mints_for_a_running_or_ended_own_task() {
    let (w, h) = world_on(vec![], exports_uses(), true).await;
    set_svc_epoch(&w, 2).await;
    let svc = svc_id(&w).await;
    let token = svc_token(&h, svc, 2);
    let (status, headers, body) = mint_raw(&h, "parent-1", &token).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v.as_object().unwrap().len(), 2, "{v}");
    let c = token_claims(&h, &v);
    assert_eq!(
        (
            c.sub.clone(),
            c.cap.as_str(),
            c.anchor.clone(),
            c.epoch,
            c.exp - c.iat
        ),
        (
            svc.to_string(),
            "echo",
            ExportAnchorClaim::Task(w.parent.id.0),
            2,
            LIFETIME
        )
    );
    let expires_at =
        chrono::DateTime::parse_from_rfc3339(v["expires_at"].as_str().unwrap()).unwrap();
    assert_eq!(expires_at.timestamp(), c.exp, "{v}");
    assert_eq!(
        audit_rows(
            &w,
            &format!("task:{}", w.parent.id.0),
            "export token minted"
        )
        .await,
        1
    );
    // An ended task: the route still mints (its exports stay readable until retention), and refreshes give fresh tokens.
    let (status, _, body) = post_json(
        &h,
        "/v1/tasks/parent-1/complete",
        &token,
        &json!({"content": [{"type": "text", "text": "done"}], "isError": false}),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let ended: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
        .bind(w.parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_ne!(ended, "running", "the task ended");
    let (status, _, body) = mint_raw(&h, "parent-1", &token).await;
    assert_eq!(status, 201, "{body}");
    let again = token_claims(&h, &serde_json::from_str(&body).unwrap());
    assert_eq!(again.anchor, ExportAnchorClaim::Task(w.parent.id.0));
    assert_ne!(again.jti, c.jti);
}

#[tokio::test]
async fn the_task_route_is_the_empty_404_for_a_foreign_or_unknown_task() {
    let (w, h) = world_on(vec![], exports_uses(), true).await;
    common::seed_capability_with_uses(&w.pool, "other", "http://other.test/mcp", exports_uses())
        .await;
    common::create_task_row(&w.pool, w.alice, "chan-1", "c1", "other", "foreign-1", None).await;
    let token = svc_token(&h, svc_id(&w).await, 0);
    let mut answers = vec![];
    for ext in ["foreign-1", "never-1"] {
        let (status, _, body) = mint_raw(&h, ext, &token).await;
        answers.push((status, body));
    }
    assert_eq!(answers, vec![(404, String::new()), (404, String::new())]);
    // One probe row a minute, under the caller's own bucket; nothing in the other task's trail.
    assert_eq!(audit_rows(&w, "task-probe:echo", "not_found").await, 1);
    let foreign: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'task:%'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(foreign, 0);
    // A malformed id is refused before any lookup.
    let (status, _, body) = mint_raw(&h, "bad%20id", &token).await;
    assert_eq!(status, 400, "{body}");
    // An erased own task is the same empty 404.
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:principal_erased' WHERE id = $1")
        .bind(w.parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, _, body) = mint_raw(&h, "parent-1", &token).await;
    assert_eq!((status, body.as_str()), (404, ""));
}

#[tokio::test]
async fn the_task_route_needs_the_own_service_token_and_uses_exports() {
    let (w, h) = world_on(vec![], exports_uses(), true).await;
    let svc = svc_id(&w).await;
    let code_of = |body: &str| -> String {
        let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        code(&v)
    };
    // A Turn token and a Task token are not the service token.
    let turn = turn_token(&w, &h, "capability:echo", None).await;
    let (status, _, body) = mint_raw(&h, "parent-1", &turn).await;
    assert_eq!(
        (status, code_of(&body).as_str()),
        (403, "wrong_kind"),
        "{body}"
    );
    let task = h.token(&w);
    let (status, _, body) = mint_raw(&h, "parent-1", &task).await;
    assert_eq!(
        (status, code_of(&body).as_str()),
        (403, "wrong_kind"),
        "{body}"
    );
    // A service token whose sub is not the capability's own service principal.
    let (status, _, body) = mint_raw(&h, "parent-1", &svc_token(&h, w.alice.0, 0)).await;
    assert_eq!(
        (status, code_of(&body).as_str()),
        (403, "wrong_kind"),
        "{body}"
    );
    // No token, a garbage token, and a retrieval token are refused before a principal is known.
    let resp = reqwest::Client::new()
        .post(format!("{}{}", h.base, export_path("parent-1")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    let (status, _, _) = mint_raw(&h, "parent-1", "garbage").await;
    assert_eq!(status, 401);
    let own = svc_token(&h, svc, 0);
    let (status, _, body) = mint_raw(&h, "parent-1", &own).await;
    assert_eq!(status, 201, "positive control: {body}");
    let retrieval = serde_json::from_str::<Value>(&body).unwrap()["export_token"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _, body) = mint_raw(&h, "parent-1", &retrieval).await;
    assert_eq!(
        (status, code_of(&body).as_str()),
        (401, "invalid_token"),
        "{body}"
    );
    // Undeclared: the live manifest decides.
    set_uses(&w, json!({"tasks": true, "agents": ["general"]})).await;
    let (status, _, body) = mint_raw(&h, "parent-1", &own).await;
    assert_eq!(
        (status, code_of(&body).as_str()),
        (403, "not_declared"),
        "{body}"
    );
    set_uses(&w, exports_uses()).await;
    // A rotated or disabled service principal.
    set_svc_epoch(&w, 1).await;
    let (status, _, body) = mint_raw(&h, "parent-1", &own).await;
    assert_eq!(
        (status, code_of(&body).as_str()),
        (401, "token_revoked"),
        "{body}"
    );
    let rotated = svc_token(&h, svc, 1);
    let (status, _, body) = mint_raw(&h, "parent-1", &rotated).await;
    assert_eq!(status, 201, "{body}");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:echo'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    let (status, _, body) = mint_raw(&h, "parent-1", &rotated).await;
    assert_eq!(status, 403, "{body}");
    // Only POST.
    let resp = reqwest::Client::new()
        .get(format!("{}{}", h.base, export_path("parent-1")))
        .header("x-kubeclaw-delegation", &rotated)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 405);
}

#[tokio::test]
async fn a_retrieval_token_is_refused_by_every_other_route() {
    let (w, h) = world_on(vec![], exports_uses(), true).await;
    let (_, _, body) = mint_raw(&h, "parent-1", &svc_token(&h, svc_id(&w).await, 0)).await;
    let retrieval = serde_json::from_str::<Value>(&body).unwrap()["export_token"]
        .as_str()
        .unwrap()
        .to_string();
    let routes: Vec<(&str, &str, Option<String>)> = vec![
        (
            "POST",
            "/v1/messages",
            Some(json!({"model": "m", "max_tokens": 1, "messages": []}).to_string()),
        ),
        (
            "POST",
            "/mcp",
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string()),
        ),
        ("POST", "/v1/agent-runs", Some(bg_body().to_string())),
        ("GET", "/v1/agent-runs", None),
        ("POST", "/v1/tasks/parent-1/delegation", Some("{}".into())),
        (
            "POST",
            "/v1/tasks/parent-1/complete",
            Some(json!({"content": [], "isError": false}).to_string()),
        ),
        (
            "POST",
            "/v1/tasks/parent-1/progress",
            Some(json!({"note": "n"}).to_string()),
        ),
        ("GET", "/v1/tasks", None),
        ("GET", "/v1/tasks/parent-1", None),
        (
            "POST",
            "/v1/notices",
            Some(json!({"text": "n"}).to_string()),
        ),
        (
            "POST",
            "/v1/tasks/self/progress",
            Some(json!({"note": "n"}).to_string()),
        ),
    ];
    for (method, path, body) in routes {
        let (status, _, v) = call(&h, method, path, &retrieval, body.as_deref()).await;
        assert_eq!(status, 401, "{method} {path}: {v}");
    }
    // As `x-api-key` too.
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/tasks/parent-1/delegation", h.base))
        .header("x-api-key", &retrieval)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    // Nothing was started or delegated with it.
    assert_eq!(agent_tasks(&w.pool).await, 0);
    // A channel credential check never accepts it either.
    assert!(
        !kubeclaw_coordinator::channel::auth::verify_channel_credential(
            &w.pool, "chan-1", &retrieval
        )
        .await
        .unwrap()
    );
}
