//! `GET /v1/tasks`: a capability lists its own tasks. The real gateway router over a real Postgres, driven over HTTP.
//! The capability is `echo` (declares tasks), its service principal `svc:echo` holds the service token.
mod common;
use common::{create_task_row, gateway_code};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::permits::Pool;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::task::{self, ResultFiltered, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);

struct Gw {
    addr: std::net::SocketAddr,
    state: Arc<GatewayState>,
    pool: PgPool,
    ring: KeyRing,
    user: Uuid,
    svc: Uuid,
    svc_token: String,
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

async fn insert_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind, status) VALUES ($1, $2, 'active') RETURNING id"#,
    )
    .bind(name)
    .bind(kind)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn insert_capability(pool: &PgPool, name: &str, uses: Value) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp"))
        .bind(&uses)
        .execute(pool)
        .await
        .unwrap();
}

/// A gateway over `pool`: its address and state.
async fn serve(pool: &PgPool, ring: &KeyRing) -> (std::net::SocketAddr, Arc<GatewayState>) {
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, state)
}

async fn world() -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let (addr, state) = serve(&pool, &ring).await;
    common::insert_channel(&pool, "chan").await;
    let user = insert_user(&pool, "u", "human").await;
    let svc = insert_user(&pool, "svc:echo", "service").await;
    insert_capability(&pool, "echo", json!({"tasks": true, "llm": true})).await;
    load_or_create_conversation(&pool, "chan", "conv")
        .await
        .unwrap();
    common::grant_both(&pool, &PrincipalId(user), "chan", "capability:echo").await;
    let svc_token = ring
        .mint_delegation(&svc_claims(svc, "echo"), Duration::from_secs(3600))
        .unwrap();
    Gw {
        addr,
        state,
        pool,
        ring,
        user,
        svc,
        svc_token,
        _g: g,
    }
}

/// A second capability that declares tasks, with its own service principal; returns its token.
async fn second_capability(gw: &Gw, name: &str) -> String {
    insert_capability(&gw.pool, name, json!({"tasks": true})).await;
    let svc = insert_user(&gw.pool, &format!("svc:{name}"), "service").await;
    gw.ring
        .mint_delegation(&svc_claims(svc, name), Duration::from_secs(3600))
        .unwrap()
}

async fn new_task(gw: &Gw, capability: &str, ext: &str) -> TaskId {
    create_task_row(
        &gw.pool,
        PrincipalId(gw.user),
        "chan",
        "conv",
        capability,
        ext,
        None,
    )
    .await
    .id
}

async fn get(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
    method: &str,
) -> (u16, String, reqwest::header::HeaderMap) {
    let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut req = reqwest::Client::new().request(m, format!("http://{addr}{path}"));
    if let Some(t) = token {
        req = req.header("x-kubeclaw-delegation", t);
    }
    let resp = tokio::time::timeout(HANG, req.send())
        .await
        .expect("no hang")
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, resp.text().await.unwrap(), headers)
}

async fn send(
    gw: &Gw,
    method: &str,
    path: &str,
    token: Option<&str>,
) -> (u16, String, reqwest::header::HeaderMap) {
    get(gw.addr, path, token, method).await
}

/// The list with a query string, as `(status, body)`.
async fn list_with(gw: &Gw, token: &str, query: &str) -> (u16, Value) {
    let path = if query.is_empty() {
        "/v1/tasks".to_string()
    } else {
        format!("/v1/tasks?{query}")
    };
    let (s, b, h) = send(gw, "GET", &path, Some(token)).await;
    if s == 200 {
        assert_eq!(h.get("cache-control").unwrap(), "no-store");
    }
    (s, serde_json::from_str(&b).unwrap_or(Value::String(b)))
}

async fn list(gw: &Gw, query: &str) -> Value {
    let (s, v) = list_with(gw, &gw.svc_token, query).await;
    assert_eq!(s, 200, "{query}: {v}");
    v
}

fn exts(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["external_id"].as_str().unwrap().to_string())
        .collect()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

const ITEM_KEYS: [&str; 6] = [
    "actor",
    "deadline_at",
    "end_reason",
    "ended_at",
    "external_id",
    "status",
];

async fn audit_rows(gw: &Gw) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&gw.pool)
        .await
        .unwrap()
}

async fn complete(gw: &Gw, ext: &str, is_error: bool) {
    task::complete_task(
        &gw.pool,
        "capability",
        "echo",
        ext,
        &json!([{"type": "text", "text": "done"}]),
        is_error,
        ResultFiltered::None,
    )
    .await
    .unwrap();
}

/// Rows of another source named like a capability (the list never shows them).
async fn insert_other_source(gw: &Gw, source: &str, capability: &str) {
    let id = Uuid::new_v4();
    let ext = format!("{source}:{id}");
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, origin_turn_id, description, deadline_at) \
         VALUES ($1, $2, $3, $4, $4, $5, 'chan', 'conv', 't', 'd', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(source)
    .bind(capability)
    .bind(&ext)
    .bind(gw.user)
    .execute(&gw.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_capability_lists_only_its_own_tasks() {
    let gw = world().await;
    let other = second_capability(&gw, "other").await;
    new_task(&gw, "echo", "shared").await;
    new_task(&gw, "echo", "mine-1").await;
    new_task(&gw, "other", "shared").await;
    new_task(&gw, "other", "theirs-1").await;
    insert_other_source(&gw, "job", "echo").await;
    insert_other_source(&gw, "agent", "echo").await;
    let page = list(&gw, "").await;
    assert_eq!(sorted(exts(&page)), ["mine-1", "shared"]);
    assert!(page["next_cursor"].is_null());
    let (s, theirs) = list_with(&gw, &other, "").await;
    assert_eq!(s, 200);
    assert_eq!(sorted(exts(&theirs)), ["shared", "theirs-1"]);
    // No parameter names another capability, a user or an id.
    for q in [
        "capability=other",
        "capability=other&status=running",
        "user=u",
        "id=x",
    ] {
        let (s, _) = list_with(&gw, &gw.svc_token, q).await;
        assert_eq!(s, 400, "{q}");
    }
    // Control: the second capability's list does not change when the first one's rows change.
    new_task(&gw, "echo", "mine-2").await;
    complete(&gw, "mine-1", false).await;
    let (_, again) = list_with(&gw, &other, "").await;
    assert_eq!(again, theirs);
    assert_eq!(
        sorted(exts(&list(&gw, "").await)),
        ["mine-1", "mine-2", "shared"]
    );
}

#[tokio::test]
async fn a_self_cancelled_task_lists_actor_capability() {
    let gw = world().await;
    new_task(&gw, "echo", "sc-1").await;
    assert!(matches!(
        task::cancel_by_capability(
            &gw.pool,
            "echo",
            "sc-1",
            Some("secret reason text"),
            task::ResultFiltered::None
        )
        .await
        .unwrap(),
        task::CapabilityCancelOutcome::Cancelled(_)
    ));
    let page = list(&gw, "").await;
    let item = &page["items"][0];
    assert_eq!(item["external_id"], "sc-1");
    assert_eq!(item["end_reason"], "cancelled");
    assert_eq!(item["actor"], "capability");
    assert!(!page.to_string().contains("secret reason"), "{page}");
}

#[tokio::test]
async fn a_capability_with_no_tasks_gets_an_empty_page() {
    let gw = world().await;
    assert_eq!(
        list(&gw, "").await,
        json!({"items": [], "next_cursor": null})
    );
    // Another capability's rows do not leak into it.
    insert_capability(&gw.pool, "other", json!({"tasks": true})).await;
    new_task(&gw, "other", "theirs").await;
    assert_eq!(
        list(&gw, "status=running").await,
        json!({"items": [], "next_cursor": null})
    );
}

#[tokio::test]
async fn paging_walks_every_task_once_newest_first() {
    let gw = world().await;
    for i in 0..9 {
        new_task(&gw, "echo", &format!("t-{i}")).await;
    }
    // Ties: three rows share one `created_at`; the id breaks them.
    sqlx::query(
        "UPDATE task SET created_at = now() - interval '10 minutes' WHERE external_key IN ('t-3', 't-4', 't-5')",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT external_id FROM task WHERE capability = 'echo' ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(&gw.pool)
    .await
    .unwrap();
    assert_eq!(expected.len(), 9);
    let mut seen: Vec<String> = vec![];
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let q = match &cursor {
            Some(c) => format!("limit=2&cursor={c}"),
            None => "limit=2".to_string(),
        };
        let page = list(&gw, &q).await;
        seen.extend(exts(&page));
        pages += 1;
        // Between pages: a newer row appears and an unseen row changes status. Neither repeats nor skips a row.
        if pages == 1 {
            new_task(&gw, "echo", "late-arrival").await;
            complete(&gw, &expected[5], false).await;
        }
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
        assert!(pages < 20);
    }
    assert_eq!(seen, expected);
    assert_eq!(
        pages, 5,
        "9 rows at 2 per page; the last page has no cursor"
    );
    // A page that ends exactly at the end has no cursor, one more row has one.
    let all = list(&gw, "limit=10").await;
    assert!(all["next_cursor"].is_null());
    assert_eq!(exts(&all).len(), 10);
    let nine = list(&gw, "limit=5").await;
    assert!(nine["next_cursor"].is_string());
}

#[tokio::test]
async fn status_filters_use_the_effective_status() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    new_task(&gw, "echo", "written-out").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 minute' WHERE external_key = 'written-out'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    task::timeout_overdue(&gw.pool, 10).await.unwrap();
    new_task(&gw, "echo", "live").await;
    new_task(&gw, "echo", "overdue").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 minute' WHERE external_key = 'overdue'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    new_task(&gw, "echo", "done").await;
    complete(&gw, "done", false).await;
    new_task(&gw, "echo", "broke").await;
    complete(&gw, "broke", true).await;
    let cancelled = new_task(&gw, "echo", "stopped").await;
    task::admin_cancel_task(&gw.pool, cancelled, principal)
        .await
        .unwrap();
    let expect = [
        ("running", vec!["live"]),
        ("timed_out", vec!["overdue", "written-out"]),
        ("completed", vec!["done"]),
        ("failed", vec!["broke"]),
        ("cancelled", vec!["stopped"]),
    ];
    for pass in 0..2 {
        for (status, want) in &expect {
            let page = list(&gw, &format!("status={status}")).await;
            assert_eq!(sorted(exts(&page)), *want, "{status} (pass {pass})");
            for item in page["items"].as_array().unwrap() {
                assert_eq!(item["status"], *status);
            }
        }
        // The sweep writes the overdue row; no filter changes.
        task::timeout_overdue(&gw.pool, 10).await.unwrap();
    }
    // The read and the list agree for every row, item by item.
    let all = list(&gw, "").await;
    assert_eq!(exts(&all).len(), 6);
    for item in all["items"].as_array().unwrap() {
        let ext = item["external_id"].as_str().unwrap();
        let (s, b, _) = send(&gw, "GET", &format!("/v1/tasks/{ext}"), Some(&gw.svc_token)).await;
        assert_eq!(s, 200);
        let read: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(&read, item, "{ext}");
        assert_eq!(read.to_string(), item.to_string(), "{ext}");
    }
}

#[tokio::test]
async fn erased_rows_are_never_listed() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    let other_user = insert_user(&gw.pool, "u2", "human").await;
    let by_principal = new_task(&gw, "echo", "erased-principal").await;
    task::admin_cancel_task(&gw.pool, by_principal, principal)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET cancelled_by = 'system:principal_erased' WHERE id = $1")
        .bind(by_principal.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let by_self = new_task(&gw, "echo", "erased-self").await;
    task::admin_cancel_task(&gw.pool, by_self, principal)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET cancelled_by = 'self:u' WHERE id = $1")
        .bind(by_self.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    let by_conv = new_task(&gw, "echo", "erased-conversation").await;
    complete(&gw, "erased-conversation", false).await;
    sqlx::query("UPDATE task SET conversation_ref = 'erased:principal' WHERE id = $1")
        .bind(by_conv.0)
        .execute(&gw.pool)
        .await
        .unwrap();
    new_task(&gw, "echo", "mine").await;
    // A different user's task of the same capability is still listed.
    create_task_row(
        &gw.pool,
        PrincipalId(other_user),
        "chan",
        "conv",
        "echo",
        "their-user",
        None,
    )
    .await;
    for q in ["", "status=cancelled", "status=completed", "status=running"] {
        let page = list(&gw, q).await;
        for gone in ["erased-principal", "erased-self", "erased-conversation"] {
            assert!(!exts(&page).contains(&gone.to_string()), "{q}: {gone}");
        }
    }
    assert_eq!(sorted(exts(&list(&gw, "").await)), ["mine", "their-user"]);
    for gone in ["erased-principal", "erased-self", "erased-conversation"] {
        let (s, b, _) = send(
            &gw,
            "GET",
            &format!("/v1/tasks/{gone}"),
            Some(&gw.svc_token),
        )
        .await;
        assert_eq!(
            (s, b.as_str()),
            (404, ""),
            "the read still answers the empty 404: {gone}"
        );
    }
}

#[tokio::test]
async fn the_item_never_carries_internal_fields() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    new_task(&gw, "echo", "a-running").await;
    new_task(&gw, "echo", "an-overdue").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 minute' WHERE external_key = 'an-overdue'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    new_task(&gw, "echo", "a-done").await;
    complete(&gw, "a-done", false).await;
    new_task(&gw, "echo", "a-failure").await;
    complete(&gw, "a-failure", true).await;
    let id = new_task(&gw, "echo", "a-cancel").await;
    task::cancel_owned_task(&gw.pool, principal, "chan", "conv", id)
        .await
        .unwrap();
    new_task(&gw, "echo", "a-swept").await;
    sqlx::query(
        "UPDATE task SET deadline_at = now() - interval '1 minute' WHERE external_key = 'a-swept'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    task::timeout_overdue(&gw.pool, 10).await.unwrap();
    let page = list(&gw, "").await;
    let statuses: std::collections::BTreeSet<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["status"].as_str().unwrap())
        .collect();
    assert_eq!(
        statuses.into_iter().collect::<Vec<_>>(),
        ["cancelled", "completed", "failed", "running", "timed_out"]
    );
    for item in page["items"].as_array().unwrap() {
        assert_eq!(keys(item), ITEM_KEYS, "{item}");
    }
    assert_eq!(keys(&page), ["items", "next_cursor"]);
}

fn turn_token(gw: &Gw) -> String {
    gw.ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: Some(DelegationClaims::test_turn_cid()),
                agent_run: None,
                guard_hops: None,
                sub: gw.user.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Turn,
                turn_id: Some("t".into()),
                channel_instance: Some("chan".into()),
                conversation_ref: Some("conv".into()),
                depth: 1,
                epoch: None,
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(60),
        )
        .unwrap()
}

async fn set_uses(gw: &Gw, uses: &str) {
    sqlx::query("UPDATE capability_manifest SET uses = $1::jsonb WHERE name = 'echo'")
        .bind(uses)
        .execute(&gw.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn refusals_match_the_read() {
    let gw = world().await;
    new_task(&gw, "echo", "t-1").await;
    let path = "/v1/tasks";
    assert_eq!(send(&gw, "GET", path, None).await.0, 401, "no token");
    assert_eq!(send(&gw, "GET", path, Some("garbage")).await.0, 401);
    let (s, b, _) = send(&gw, "GET", path, Some(&turn_token(&gw))).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let mut deep = svc_claims(gw.svc, "echo");
    deep.depth = 2;
    let deep = gw
        .ring
        .mint_delegation(&deep, Duration::from_secs(60))
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&deep)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"));
    let (s, _, _) = send(&gw, "POST", path, Some(&gw.svc_token)).await;
    assert_eq!(s, 405);
    set_uses(&gw, r#"{"llm": true}"#).await;
    let (s, b, _) = send(&gw, "GET", path, Some(&gw.svc_token)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"));
    set_uses(&gw, r#"{"tasks": true}"#).await;
    // A capability that no manifest names.
    let ghost = insert_user(&gw.pool, "svc:ghost", "service").await;
    let ghost = gw
        .ring
        .mint_delegation(&svc_claims(ghost, "ghost"), Duration::from_secs(60))
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&ghost)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "via_unknown"), "{b}");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, b, _) = send(&gw, "GET", path, Some(&gw.svc_token)).await;
    assert_eq!((s, gateway_code(&b).as_str()), (403, "principal_disabled"));
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(gw.svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    // A rotated epoch revokes the outstanding token.
    let before = send(&gw, "GET", path, Some(&gw.svc_token)).await.0;
    assert_eq!(before, 200, "control: the token works before the rotation");
    kubeclaw_store::identity::rotate_service_token_epoch(&gw.pool, "echo")
        .await
        .unwrap()
        .expect("rotated");
    let (s, b, _) = send(&gw, "GET", path, Some(&gw.svc_token)).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (401, "token_revoked"),
        "{b}"
    );
    // The concurrency cap: with the capability's per-caller permits all held the list answers 429 with Retry-After.
    let fresh = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                epoch: Some(1),
                ..svc_claims(gw.svc, "echo")
            },
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(send(&gw, "GET", path, Some(&fresh)).await.0, 200);
    let mut held = vec![];
    while let Some(p) = gw.state.hold_route_permit(Pool::Other, "capability:echo") {
        held.push(p);
    }
    assert!(!held.is_empty());
    let (s, b, h) = send(&gw, "GET", path, Some(&fresh)).await;
    assert_eq!(
        (s, gateway_code(&b).as_str()),
        (429, "concurrency_cap"),
        "{b}"
    );
    assert!(h.get("retry-after").is_some());
    drop(held);
    assert_eq!(send(&gw, "GET", path, Some(&fresh)).await.0, 200);
    // Nothing on this route answers 404.
    for t in [None, Some("garbage"), Some(fresh.as_str())] {
        assert_ne!(send(&gw, "GET", path, t).await.0, 404);
    }
}

#[tokio::test]
async fn query_errors_come_after_auth_and_use_the_fixed_texts() {
    let gw = world().await;
    let bad: [(&str, &str); 14] = [
        (
            "capability=x",
            "invalid_request_error: the query string is not valid",
        ),
        (
            "user=x",
            "invalid_request_error: the query string is not valid",
        ),
        (
            "since=x",
            "invalid_request_error: the query string is not valid",
        ),
        (
            "id=x",
            "invalid_request_error: the query string is not valid",
        ),
        (
            "status=running&status=failed",
            "invalid_request_error: the query string is not valid",
        ),
        (
            "limit=1&limit=2",
            "invalid_request_error: the query string is not valid",
        ),
        (
            "status=bogus",
            "invalid_request_error: status must be a task status",
        ),
        (
            "status=",
            "invalid_request_error: status must be a task status",
        ),
        (
            "status=Running",
            "invalid_request_error: status must be a task status",
        ),
        (
            "limit=0",
            "invalid_request_error: limit must be an integer from 1 to 500",
        ),
        (
            "limit=501",
            "invalid_request_error: limit must be an integer from 1 to 500",
        ),
        (
            "limit=abc",
            "invalid_request_error: limit must be an integer from 1 to 500",
        ),
        (
            "cursor=!!!",
            "invalid_request_error: the cursor is not valid",
        ),
        (
            "limit=0&cursor=!!!&status=x",
            "invalid_request_error: status must be a task status",
        ),
    ];
    let turn = turn_token(&gw);
    for (q, text) in bad {
        let path = format!("/v1/tasks?{q}");
        let (s, b, _) = send(&gw, "GET", &path, Some(&gw.svc_token)).await;
        assert_eq!(s, 400, "{q}: {b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["error"]["message"], text, "{q}");
        assert_eq!(v["error"]["type"], "invalid_request_error", "{q}");
        // The same query without a token is a 401, with a turn token a 403, never a 400.
        assert_eq!(send(&gw, "GET", &path, None).await.0, 401, "{q}");
        let (s, b, _) = send(&gw, "GET", &path, Some(&turn)).await;
        assert_eq!((s, gateway_code(&b).as_str()), (403, "wrong_kind"), "{q}");
    }
    set_uses(&gw, r#"{"llm": true}"#).await;
    for (q, _) in bad {
        let (s, b, _) = send(&gw, "GET", &format!("/v1/tasks?{q}"), Some(&gw.svc_token)).await;
        assert_eq!((s, gateway_code(&b).as_str()), (403, "not_declared"), "{q}");
    }
}

#[tokio::test]
async fn a_cursor_from_one_capability_lists_only_the_replayers_rows() {
    let gw = world().await;
    let other = second_capability(&gw, "other").await;
    for i in 0..4 {
        new_task(&gw, "echo", &format!("e-{i}")).await;
        new_task(&gw, "other", &format!("o-{i}")).await;
    }
    let first = list(&gw, "limit=2").await;
    let cursor = first["next_cursor"].as_str().unwrap().to_string();
    let (s, replayed) = list_with(&gw, &other, &format!("cursor={cursor}")).await;
    assert_eq!(s, 200);
    for ext in exts(&replayed) {
        assert!(ext.starts_with("o-"), "{ext}");
    }
    assert!(!exts(&replayed).is_empty());
}

#[tokio::test]
async fn a_cursor_issued_for_one_status_pages_another_status_from_that_position() {
    let gw = world().await;
    for i in 0..4 {
        new_task(&gw, "echo", &format!("r-{i}")).await;
    }
    for i in 0..3 {
        let ext = format!("d-{i}");
        new_task(&gw, "echo", &ext).await;
        complete(&gw, &ext, false).await;
    }
    let first = list(&gw, "status=completed&limit=1").await;
    let cursor = first["next_cursor"].as_str().unwrap().to_string();
    let position: Vec<String> = sqlx::query_scalar(
        "SELECT external_id FROM task WHERE capability = 'echo' AND status = 'running' \
         AND (created_at, id) < (SELECT created_at, id FROM task WHERE external_key = $1) \
         ORDER BY created_at DESC, id DESC",
    )
    .bind(&exts(&first)[0])
    .fetch_all(&gw.pool)
    .await
    .unwrap();
    let running = list(&gw, &format!("status=running&cursor={cursor}")).await;
    assert_eq!(exts(&running), position);
}

#[tokio::test]
async fn no_audit_row_is_written_by_a_list() {
    let gw = world().await;
    new_task(&gw, "echo", "t-1").await;
    let before = audit_rows(&gw).await;
    list(&gw, "").await;
    list(&gw, "status=running&limit=1").await;
    for q in ["status=nope", "limit=0", "cursor=!", "x=1"] {
        let (s, _) = list_with(&gw, &gw.svc_token, q).await;
        assert_eq!(s, 400);
    }
    assert_eq!(
        audit_rows(&gw).await,
        before,
        "a list and a bad query write no row"
    );
    let probes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'task-probe:%'")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    assert_eq!(probes, 0);
    // A refusal before the principal is known writes nothing either.
    assert_eq!(send(&gw, "GET", "/v1/tasks", None).await.0, 401);
    assert_eq!(audit_rows(&gw).await, before);
    // A refused kind is audited by the shared admission step, exactly as on the read.
    let read_before = audit_rows(&gw).await;
    send(&gw, "GET", "/v1/tasks/t-1", Some(&turn_token(&gw))).await;
    let read_rows = audit_rows(&gw).await - read_before;
    send(&gw, "GET", "/v1/tasks", Some(&turn_token(&gw))).await;
    assert_eq!(audit_rows(&gw).await - read_before, 2 * read_rows);
}

#[tokio::test]
async fn the_list_works_from_a_second_coordinator() {
    let gw = world().await;
    let (addr2, _state2) = serve(&gw.pool, &gw.ring).await;
    for i in 0..3 {
        let ext = format!("ha-{i}");
        new_task(&gw, "echo", &ext).await;
        let (s, b, _) = get(addr2, "/v1/tasks", Some(&gw.svc_token), "GET").await;
        assert_eq!(s, 200);
        let page: Value = serde_json::from_str(&b).unwrap();
        assert!(
            exts(&page).contains(&ext),
            "{ext} listed at once by the other replica"
        );
        assert_eq!(page, list(&gw, "").await);
    }
}

#[tokio::test]
async fn a_large_capability_pages_correctly() {
    let gw = world().await;
    let other = second_capability(&gw, "other").await;
    for (capability, prefix, n) in [("echo", "bulk", 3200), ("other", "few", 4)] {
        sqlx::query(
            "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, \
             conversation_ref, origin_turn_id, description, created_at, deadline_at) \
             SELECT 'capability', $1, $2 || i, $2 || i, $3, 'chan', 'conv', 't', 'd', \
             now() - (i || ' seconds')::interval, now() + interval '1 hour' FROM generate_series(1, $4::int) i",
        )
        .bind(capability)
        .bind(prefix)
        .bind(gw.user)
        .bind(n)
        .execute(&gw.pool)
        .await
        .unwrap();
    }
    let expected: Vec<String> = (1..=3200).map(|i| format!("bulk{i}")).collect();
    let mut seen: Vec<String> = vec![];
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let q = match &cursor {
            Some(c) => format!("limit=500&cursor={c}"),
            None => "limit=500".to_string(),
        };
        let page = list(&gw, &q).await;
        let got = exts(&page);
        assert!(got.len() <= 500);
        pages += 1;
        match page["next_cursor"].as_str() {
            Some(c) => {
                assert_eq!(got.len(), 500);
                cursor = Some(c.to_string());
            }
            None => {
                seen.extend(got);
                break;
            }
        }
        seen.extend(got);
        assert!(pages < 20);
    }
    assert_eq!(pages, 7);
    assert_eq!(seen, expected);
    // The default page is 100 rows with a cursor.
    let default = list(&gw, "").await;
    assert_eq!(exts(&default).len(), 100);
    assert!(default["next_cursor"].is_string());
    let (_, theirs) = list_with(&gw, &other, "").await;
    assert_eq!(exts(&theirs), ["few1", "few2", "few3", "few4"]);
}

#[tokio::test]
async fn the_read_is_unchanged() {
    let gw = world().await;
    let principal = PrincipalId(gw.user);
    let id = new_task(&gw, "echo", "live").await;
    let (s, b, _) = send(&gw, "GET", "/v1/tasks/live", Some(&gw.svc_token)).await;
    assert_eq!(s, 200);
    let read: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(keys(&read), ITEM_KEYS);
    let row = task::get_task(&gw.pool, id).await.unwrap().unwrap();
    assert_eq!(
        read,
        json!({
            "external_id": "live",
            "status": "running",
            "deadline_at": row.deadline_at.to_rfc3339(),
            "ended_at": null,
            "end_reason": null,
            "actor": null,
        })
    );
    new_task(&gw, "echo", "stopped").await;
    let stopped =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM task WHERE external_key = 'stopped'")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    task::admin_cancel_task(&gw.pool, TaskId(stopped), principal)
        .await
        .unwrap();
    for ext in ["live", "stopped"] {
        let (_, b, _) = send(&gw, "GET", &format!("/v1/tasks/{ext}"), Some(&gw.svc_token)).await;
        let read: Value = serde_json::from_str(&b).unwrap();
        let page = list(&gw, "").await;
        let item = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["external_id"] == ext)
            .unwrap();
        assert_eq!(&read, item, "{ext}");
    }
    let (_, b, _) = send(&gw, "GET", "/v1/tasks/stopped", Some(&gw.svc_token)).await;
    let read: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        (
            read["status"].as_str(),
            read["end_reason"].as_str(),
            read["actor"].as_str()
        ),
        (Some("cancelled"), Some("cancelled"), Some("operator"))
    );
}
