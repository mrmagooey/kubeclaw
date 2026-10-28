//! `GET /v1/attachments/:handle` (docs/specs/2026-10-28-v2-attachment-handles.md 4.5, A12-A16), driven over HTTP.
//! Capability `echo` declares `uses.attachments` (and `tasks`, for the task-mode test), capability `plain` declares nothing,
//! tool `fetcher` declares `uses.attachments`; human `u` and service principal `svc:echo` exist; the conversation is `chan`/`conv`.
mod common;
use common::{create_task_row, gateway_code, seed_capability_with_uses, seed_service_principal};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::attachment::insert_blob;
use kubeclaw_store::conversation::{append_message, append_user_message_with_attachments, erase, load_or_create_conversation};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    state: Arc<GatewayState>,
    user: Uuid,
    svc: Uuid,
    _g: kubeclaw_test_support::Guard,
}

async fn world() -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let state = Arc::new(
        GatewayState::try_new(
            pool.clone(),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            Some(ring.clone()),
            Arc::new(LiveTurns::default()),
            GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::insert_channel(&pool, "chan").await;
    let user = common::insert_user(&pool, "u").await.0;
    let svc = seed_service_principal(&pool, "echo").await.0;
    seed_capability_with_uses(&pool, "echo", "http://echo.test/mcp", json!({"attachments": true, "tasks": true})).await;
    seed_capability_with_uses(&pool, "plain", "http://plain.test/mcp", json!({"llm": true})).await;
    sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses) \
                 VALUES ('fetcher', $1, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $2)")
        .bind(format!("registry.example/fetcher@sha256:{}", "0".repeat(64)))
        .bind(json!({"attachments": true}))
        .execute(&pool)
        .await
        .unwrap();
    load_or_create_conversation(&pool, "chan", "conv").await.unwrap();
    Gw { addr, pool, ring, state, user, svc, _g: g }
}

fn sha(prefix: &str, fill: char) -> String {
    let mut s = prefix.to_string();
    while s.len() < 64 {
        s.push(fill);
    }
    s
}

/// Stores the blob and sends it as a user message of `conv_ref`; returns the sending message id.
async fn send(gw: &Gw, conv_ref: &str, sha256: &str, name: &str, mime: &str, bytes: &[u8]) -> i64 {
    let conv = load_or_create_conversation(&gw.pool, "chan", conv_ref).await.unwrap();
    insert_blob(&gw.pool, "chan", sha256, mime, bytes.len() as i64, bytes).await.unwrap();
    let content = json!([
        {"type": "text", "text": "see"},
        {"type": "kubeclaw_attachment", "sha256": sha256, "mime": mime, "size": bytes.len(), "name": name},
    ]);
    append_user_message_with_attachments(&gw.pool, conv, &content, "chan", &[sha256.to_string()], None).await.unwrap()
}

fn claims(sub: Uuid, via: &str, mode: DelegationMode) -> DelegationClaims {
    DelegationClaims {
        sub: sub.to_string(),
        via: via.into(),
        mode,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: None,
        task_id: None,
    }
}
fn turn_token(gw: &Gw, sub: Uuid, via: &str, turn: &str, conv_ref: &str) -> String {
    let mut c = claims(sub, via, DelegationMode::Turn);
    c.turn_id = Some(turn.into());
    c.channel_instance = Some("chan".into());
    c.conversation_ref = Some(conv_ref.into());
    gw.ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()
}

struct Got {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}
impl Got {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    fn code(&self) -> String {
        gateway_code(&self.text())
    }
}
async fn get(gw: &Gw, handle: &str, token: Option<&str>) -> Got {
    let mut req = reqwest::Client::new().get(format!("http://{}/v1/attachments/{handle}", gw.addr));
    if let Some(t) = token {
        req = req.header("x-kubeclaw-delegation", t);
    }
    let resp = tokio::time::timeout(Duration::from_secs(30), req.send()).await.expect("no hang").unwrap();
    Got { status: resp.status().as_u16(), headers: resp.headers().clone(), body: resp.bytes().await.unwrap().to_vec() }
}

type AuditRow = (Option<Uuid>, String, String, String, String, Option<String>);
async fn audit(gw: &Gw) -> Vec<AuditRow> {
    sqlx::query_as("SELECT principal, verb, resource, verdict, reason, via FROM authz_audit WHERE resource LIKE 'attachment:%' ORDER BY id")
        .fetch_all(&gw.pool)
        .await
        .unwrap()
}

const PDF: &[u8] = b"%PDF-1.7 pretend report body";

#[tokio::test]
async fn a_turn_delegation_fetches_an_earlier_turns_attachment_with_exact_bytes_headers_and_one_allow_row() {
    let gw = world().await;
    let s = sha("0123456789ab", 'c');
    let msg = send(&gw, "conv", &s, "report final.pdf", "application/pdf", PDF).await;
    append_message(&gw.pool, load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap(), "user", &json!("later"), None).await.unwrap();
    let _live = gw.state.live_turns.register("t1").unwrap();
    let token = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!(got.status, 200, "{}", got.text());
    assert_eq!(got.body, PDF);
    let h = &got.headers;
    assert_eq!(h["content-type"], "application/pdf");
    assert_eq!(h["content-length"], PDF.len().to_string());
    assert_eq!(h["x-kubeclaw-attachment-name"], "UTF-8''report%20final.pdf");
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["x-content-type-options"], "nosniff");
    let rows = audit(&gw).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0],
        (
            Some(gw.user), "read".to_string(), "attachment:chan:conv:att_0123456789ab".to_string(), "allow".to_string(),
            format!("message_id={msg}"), Some("capability:echo".to_string()),
        )
    );
    // A tool Job's delegation works the same way (via tool:fetcher).
    let tool_token = turn_token(&gw, gw.user, "tool:fetcher", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&tool_token)).await.status, 200);
    assert_eq!(audit(&gw).await[1].5.as_deref(), Some("tool:fetcher"));
}

#[tokio::test]
async fn a_task_mode_delegation_of_a_background_task_in_the_conversation_fetches_the_same_attachment() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let task = create_task_row(&gw.pool, PrincipalId(gw.user), "chan", "conv", "echo", "ext-1", None).await.id;
    let mut c = claims(gw.user, "capability:echo", DelegationMode::Task);
    c.channel_instance = Some("chan".into());
    c.conversation_ref = Some("conv".into());
    c.epoch = Some(0);
    c.task_id = Some(task.0.to_string());
    let token = gw.ring.mint_delegation(&c, Duration::from_secs(120)).unwrap();
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((got.status, got.body), (200, PDF.to_vec()));
}

#[tokio::test]
async fn a_service_mode_delegation_has_no_conversation_and_is_refused_and_audited() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let mut c = claims(gw.svc, "capability:echo", DelegationMode::Service);
    c.epoch = Some(0);
    let token = gw.ring.mint_delegation(&c, Duration::from_secs(120)).unwrap();
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((got.status, got.code().as_str()), (403, "no_conversation"));
    let rows = audit(&gw).await;
    assert_eq!((rows[0].1.as_str(), rows[0].3.as_str(), rows[0].4.as_str()), ("read", "deny", "no_conversation"));
}

#[tokio::test]
async fn undeclared_is_refused_before_quota_is_charged_and_an_exhausted_bucket_refuses_with_retry_after() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    // One token, no refill.
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'attachment_fetch', 1, 1, 0)")
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let _live = gw.state.live_turns.register("t1").unwrap();
    let plain = turn_token(&gw, gw.user, "capability:plain", "t1", "conv");
    let refused = get(&gw, "att_0123456789ab", Some(&plain)).await;
    assert_eq!((refused.status, refused.code().as_str()), (403, "not_declared"));
    // The refused call left the single token intact (positive control: the declared caller still gets its one fetch).
    let echo = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&echo)).await.status, 200);
    let out = get(&gw, "att_0123456789ab", Some(&echo)).await;
    assert_eq!((out.status, out.code().as_str()), (429, "quota_exceeded"));
    assert!(out.headers.contains_key("retry-after"));
    let verdicts: Vec<(String, String)> = audit(&gw).await.into_iter().map(|r| (r.3, r.4)).collect();
    assert_eq!(
        verdicts,
        [("deny".into(), "not_declared".into()), ("allow".into(), verdicts[1].1.clone()), ("deny".into(), "quota_exceeded".into())]
    );
    // An unregistered caller is via_unknown.
    let ghost = turn_token(&gw, gw.user, "capability:ghost", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&ghost)).await.code(), "via_unknown");
}

#[tokio::test]
async fn an_anonymous_principal_with_no_bucket_is_refused() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1").unwrap();
    let anon = turn_token(&gw, kubeclaw_store::ANONYMOUS_PRINCIPAL, "capability:echo", "t1", "conv");
    let got = get(&gw, "att_0123456789ab", Some(&anon)).await;
    assert_eq!((got.status, got.code().as_str()), (403, "anonymous_denied"));
}

#[tokio::test]
async fn unknown_foreign_and_malformed_handles_are_one_identical_404_and_a_prefix_collision_is_409() {
    let gw = world().await;
    let shared = sha("feedfacecafe", '2');
    send(&gw, "A", &shared, "f.png", "image/png", b"shared").await;
    send(&gw, "B", &shared, "f.png", "image/png", b"shared").await;
    let _live = gw.state.live_turns.register("t1").unwrap();
    // Positive controls: A and B own it.
    for conv in ["A", "B"] {
        let t = turn_token(&gw, gw.user, "capability:echo", "t1", conv);
        assert_eq!(get(&gw, "att_feedfacecafe", Some(&t)).await.body, b"shared", "{conv}");
    }
    // C exists but never had it.
    send(&gw, "C", &sha("111111111111", '3'), "other.png", "image/png", b"other").await;
    let c = turn_token(&gw, gw.user, "capability:echo", "t1", "C");
    let foreign = get(&gw, "att_feedfacecafe", Some(&c)).await;
    let unknown = get(&gw, "att_000000000000", Some(&c)).await;
    assert_eq!((foreign.status, foreign.code().as_str()), (404, "attachment_not_found"));
    assert_eq!(foreign.body, unknown.body, "a foreign handle and an unknown one are indistinguishable");
    // Malformed handles, including a 3 KB one, are the same 404 and the audit resource stays bounded.
    let long = format!("att_{}", "0".repeat(3000));
    for bad in ["att_", "ATT_feedfacecafe", "att_FEEDFACECAFE", "att_feedfacecaf", "att_feedfacecafe0", "att_..%2F..%2Fetc", long.as_str()] {
        let got = get(&gw, bad, Some(&c)).await;
        assert_eq!((got.status, got.code().as_str()), (404, "attachment_not_found"), "{bad:.40}");
    }
    for row in audit(&gw).await {
        assert!(row.2.chars().count() <= "attachment:chan:C:".len() + 64, "resource is bounded: {}", row.2);
    }
    // Ambiguity: two DIFFERENT blobs of one conversation share a prefix.
    send(&gw, "D", &sha("abcabcabcabc", '0'), "x.png", "image/png", b"x").await;
    send(&gw, "D", &sha("abcabcabcabc", '1'), "y.png", "image/png", b"y").await;
    let d = turn_token(&gw, gw.user, "capability:echo", "t1", "D");
    let amb = get(&gw, "att_abcabcabcabc", Some(&d)).await;
    assert_eq!((amb.status, amb.code().as_str()), (409, "ambiguous_handle"));
}

#[tokio::test]
async fn erasing_the_conversation_makes_the_handle_a_404() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1").unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&t)).await.status, 200, "control: fetchable before");
    erase(&gw.pool, "chan", "conv").await.unwrap().expect("existed");
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((got.status, got.code().as_str()), (404, "attachment_not_found"));
}

#[tokio::test]
async fn the_maximum_five_mib_blob_is_served_intact_with_the_exact_content_length() {
    let gw = world().await;
    let big: Vec<u8> = (0..5 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    send(&gw, "conv", &sha("0123456789ab", 'c'), "big.pdf", "application/pdf", &big).await;
    let _live = gw.state.live_turns.register("t1").unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!(got.status, 200);
    assert_eq!(got.headers["content-length"], (5 * 1024 * 1024).to_string());
    assert!(got.body == big, "bytes differ");
}

#[tokio::test]
async fn auth_failures_are_the_gateways_own_refusals_and_a_post_is_a_405() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    assert_eq!(get(&gw, "att_0123456789ab", None).await.code(), "no_token");
    assert_eq!(get(&gw, "att_0123456789ab", Some("garbage")).await.code(), "invalid_token");
    // A turn that is not live: the token is refused (turn_ended), before any lookup.
    let ended = turn_token(&gw, gw.user, "capability:echo", "not-live", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&ended)).await.code(), "turn_ended");
    let resp = reqwest::Client::new().post(format!("http://{}/v1/attachments/att_0123456789ab", gw.addr)).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 405);
}

#[tokio::test]
async fn a_failed_audit_write_serves_nothing() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1").unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&t)).await.status, 200, "control: served while auditing works");
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_hidden").execute(&gw.pool).await.unwrap();
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    sqlx::query("ALTER TABLE authz_audit_hidden RENAME TO authz_audit").execute(&gw.pool).await.unwrap();
    assert_eq!(got.status, 500, "{}", got.text());
    assert!(!got.body.windows(PDF.len()).any(|w| w == PDF), "no bytes in a failed-audit response");
}
