//! `GET /v1/attachments/:handle` (docs/specs/2026-10-28-v2-attachment-handles.md 4.5, A12-A16), driven over HTTP.
//! Capability `echo` declares `uses.attachments` (and `tasks`, for the task-mode test), capability `plain` declares nothing,
//! tool `fetcher` declares `uses.attachments`; human `u` and service principal `svc:echo` exist; the conversation is `chan`/`conv`.
mod common;
use common::{create_task_row, gateway_code, seed_capability_with_uses, seed_service_principal};

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::{LiveTurns, PendingGuard, PendingItem};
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
    DelegationClaims { tree: None, cid: (mode == DelegationMode::Turn).then(DelegationClaims::test_turn_cid),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: via.into(),
        mode,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}
fn turn_token(gw: &Gw, sub: Uuid, via: &str, turn: &str, conv_ref: &str) -> String {
    let mut c = claims(sub, via, DelegationMode::Turn);
    c.turn_id = Some(turn.into());
    c.channel_instance = Some("chan".into());
    c.conversation_ref = Some(conv_ref.into());
    common::bind_call(&gw.state.live_turns, &mut c);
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
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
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
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let plain = turn_token(&gw, gw.user, "capability:plain", "t1", "conv");
    let refused = get(&gw, "att_0123456789ab", Some(&plain)).await;
    assert_eq!((refused.status, refused.code().as_str()), (403, "not_declared"));
    // The refused call left the single token intact (positive control: the declared caller still gets its one fetch).
    let echo = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&echo)).await.status, 200);
    let out = get(&gw, "att_0123456789ab", Some(&echo)).await;
    assert_eq!((out.status, out.code().as_str()), (429, "quota_exceeded"));
    assert!(out.headers.contains_key("retry-after"));
    let msg = sqlx::query_scalar::<_, i64>("SELECT message_id FROM message_attachment WHERE sha256 = $1").bind(sha("0123456789ab", 'c')).fetch_one(&gw.pool).await.unwrap();
    let verdicts: Vec<(String, String)> = audit(&gw).await.into_iter().map(|r| (r.3, r.4)).collect();
    assert_eq!(
        verdicts,
        [("deny".into(), "not_declared".into()), ("allow".into(), format!("message_id={msg}")), ("deny".into(), "quota_exceeded".into())]
    );
    // An unregistered caller is via_unknown.
    let ghost = turn_token(&gw, gw.user, "capability:ghost", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&ghost)).await.code(), "via_unknown");
}

#[tokio::test]
async fn an_anonymous_principal_with_no_bucket_is_refused() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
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
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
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
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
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
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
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
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&t)).await.status, 200, "control: served while auditing works");
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_hidden").execute(&gw.pool).await.unwrap();
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    sqlx::query("ALTER TABLE authz_audit_hidden RENAME TO authz_audit").execute(&gw.pool).await.unwrap();
    assert_eq!(got.status, 500, "{}", got.text());
    assert!(!got.body.windows(PDF.len()).any(|w| w == PDF), "no bytes in a failed-audit response");
}

/// The newest `authz_audit` row (any resource), as (principal, verb, resource, verdict, reason, via).
async fn last_row(gw: &Gw) -> AuditRow {
    sqlx::query_as("SELECT principal, verb, resource, verdict, reason, via FROM authz_audit ORDER BY id DESC LIMIT 1")
        .fetch_one(&gw.pool)
        .await
        .unwrap()
}
async fn deny_count(gw: &Gw) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE verdict = 'deny'").fetch_one(&gw.pool).await.unwrap()
}

/// Fetches `handle` with `token`, expects `(status, code)`, and asserts exactly ONE new deny row of the given shape.
async fn refused_with_row(gw: &Gw, handle: &str, token: &str, status: u16, code: &str, verb: &str, resource: &str, via: &str) {
    let before = deny_count(gw).await;
    let got = get(gw, handle, Some(token)).await;
    assert_eq!((got.status, got.code().as_str()), (status, code), "{handle:.40}");
    assert_eq!(deny_count(gw).await, before + 1, "{code}: exactly one new deny row");
    let row = last_row(gw).await;
    assert_eq!((row.1.as_str(), row.2.as_str(), row.3.as_str(), row.4.as_str(), row.5.as_deref()), (verb, resource, "deny", code, Some(via)), "{code}");
    assert_eq!(row.0, Some(gw.user), "{code}: principal is the delegation sub");
}

#[tokio::test]
async fn every_refusal_after_authenticate_writes_one_deny_row_with_the_code() {
    let gw = world().await;
    let shared = sha("feedfacecafe", '2');
    send(&gw, "A", &shared, "f.png", "image/png", b"shared").await;
    send(&gw, "C", &sha("111111111111", '3'), "o.png", "image/png", b"other").await;
    send(&gw, "D", &sha("abcabcabcabc", '0'), "x.png", "image/png", b"x").await;
    send(&gw, "D", &sha("abcabcabcabc", '1'), "y.png", "image/png", b"y").await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let a = turn_token(&gw, gw.user, "capability:echo", "t1", "A");
    let c = turn_token(&gw, gw.user, "capability:echo", "t1", "C");
    let d = turn_token(&gw, gw.user, "capability:echo", "t1", "D");
    // Positive control: the audit probe sees an allow row for the fetch that works.
    assert_eq!(get(&gw, "att_feedfacecafe", Some(&a)).await.status, 200);
    let ok = last_row(&gw).await;
    assert_eq!((ok.3.as_str(), ok.1.as_str()), ("allow", "read"), "control: the probe sees rows");
    let via = "capability:echo";
    // unknown, foreign, malformed: attachment_not_found
    refused_with_row(&gw, "att_000000000000", &a, 404, "attachment_not_found", "read", "attachment:chan:A:att_000000000000", via).await;
    refused_with_row(&gw, "att_feedfacecafe", &c, 404, "attachment_not_found", "read", "attachment:chan:C:att_feedfacecafe", via).await;
    refused_with_row(&gw, "att_FEEDFACECAFE", &a, 404, "attachment_not_found", "read", "attachment:chan:A:att_FEEDFACECAFE", via).await;
    // ambiguous
    refused_with_row(&gw, "att_abcabcabcabc", &d, 409, "ambiguous_handle", "read", "attachment:chan:D:att_abcabcabcabc", via).await;
    // via_unknown
    let ghost = turn_token(&gw, gw.user, "capability:ghost", "t1", "A");
    refused_with_row(&gw, "att_feedfacecafe", &ghost, 403, "via_unknown", "read", "attachment:chan:A:att_feedfacecafe", "capability:ghost").await;
    // anonymous_denied
    let anon = turn_token(&gw, kubeclaw_store::ANONYMOUS_PRINCIPAL, "capability:echo", "t1", "A");
    let before = deny_count(&gw).await;
    let got = get(&gw, "att_feedfacecafe", Some(&anon)).await;
    assert_eq!((got.status, got.code().as_str()), (403, "anonymous_denied"));
    assert_eq!(deny_count(&gw).await, before + 1);
    let row = last_row(&gw).await;
    assert_eq!((row.1.as_str(), row.2.as_str(), row.3.as_str(), row.4.as_str()), ("read", "attachment:chan:A:att_feedfacecafe", "deny", "anonymous_denied"));
    assert_eq!(row.0, Some(kubeclaw_store::ANONYMOUS_PRINCIPAL));
    // turn_ended is raised inside admit_session: the gateway's `invoke` deny row, with the attachment resource.
    let ended = turn_token(&gw, gw.user, "capability:echo", "not-live", "A");
    refused_with_row(&gw, "att_feedfacecafe", &ended, 401, "turn_ended", "invoke", "attachment:chan:A:att_feedfacecafe", via).await;
}

#[tokio::test]
async fn the_attachment_name_header_carries_the_sanitised_name_and_is_absent_when_nothing_is_left() {
    let gw = world().await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    // (stored raw name, expected header or None)
    let cases: [(&str, Option<&str>); 3] = [
        ("a/b.pdf", Some("UTF-8''b.pdf")),
        ("ev\u{202E}il\u{7}\u{1b}.exe", Some("UTF-8''evil.exe")),
        ("///", None),
    ];
    for (i, (raw, expected)) in cases.iter().enumerate() {
        let conv = format!("N{i}");
        let s = sha(&format!("{:012x}", 0xaaa000 + i), 'd');
        send(&gw, &conv, &s, raw, "application/pdf", PDF).await;
        let t = turn_token(&gw, gw.user, "capability:echo", "t1", &conv);
        let got = get(&gw, &format!("att_{}", &s[..12]), Some(&t)).await;
        assert_eq!(got.status, 200, "{raw:?}");
        assert_eq!(got.body, PDF);
        assert_eq!(got.headers.get("x-kubeclaw-attachment-name").map(|v| v.to_str().unwrap().to_string()).as_deref(), *expected, "{raw:?}");
    }
}

// ===================================================================== C17: pending (in-flight) handles

/// Stores the blob (owned by `chan`) WITHOUT binding it to a message, as the turn does before the hooks, and registers it for `turn`.
async fn pend(gw: &Gw, turn: &str, conv_ref: &str, sha256: &str, name: Option<&str>, mime: &str, bytes: &[u8]) -> PendingGuard {
    insert_blob(&gw.pool, "chan", sha256, mime, bytes.len() as i64, bytes).await.unwrap();
    let conv = load_or_create_conversation(&gw.pool, "chan", conv_ref).await.unwrap();
    let item = PendingItem {
        channel_instance_id: "chan".into(),
        sha256: sha256.into(),
        mime: mime.into(),
        name: name.map(str::to_string),
    };
    gw.state.pending_attachments.register(turn, conv, vec![item]).unwrap()
}

#[tokio::test]
async fn a_pending_attachment_of_the_live_turn_is_served_with_the_bound_headers_and_a_pending_allow_row() {
    let gw = world().await;
    let s = sha("0123456789ab", 'c');
    let guard = pend(&gw, "t1", "conv", &s, Some("report final.pdf"), "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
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
    assert_eq!(
        audit(&gw).await,
        vec![(
            Some(gw.user), "read".to_string(), "attachment:chan:conv:att_0123456789ab".to_string(), "allow".to_string(),
            "message_id=pending".to_string(), Some("capability:echo".to_string()),
        )]
    );
    // control: nameless -> no name header, never an empty one
    drop(guard);
    let _g2 = pend(&gw, "t1", "conv", &s, None, "application/pdf", PDF).await;
    let nameless = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!(nameless.status, 200, "control: served before asserting the header is absent");
    assert!(nameless.headers.get("x-kubeclaw-attachment-name").is_none());
}

#[tokio::test]
async fn the_pending_path_is_closed_to_other_turns_other_conversations_task_tokens_and_ended_turns() {
    let gw = world().await;
    let s = sha("0123456789ab", 'c');
    let guard = pend(&gw, "t1", "conv", &s, Some("r.pdf"), "application/pdf", PDF).await;
    let _live1 = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let _live2 = gw.state.live_turns.register("t2", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    load_or_create_conversation(&gw.pool, "chan", "other").await.unwrap();
    // control: the owning turn is served
    let own = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&own)).await.status, 200);
    // a DIFFERENT live turn in the same conversation finds nothing
    let other_turn = turn_token(&gw, gw.user, "capability:echo", "t2", "conv");
    let got = get(&gw, "att_0123456789ab", Some(&other_turn)).await;
    assert_eq!((got.status, got.code().as_str()), (404, "attachment_not_found"));
    // the owning turn but another conversation (the token's conversation is what is consulted)
    let other_conv = turn_token(&gw, gw.user, "capability:echo", "t1", "other");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&other_conv)).await.code(), "attachment_not_found");
    // a task-mode token never consults the registry
    let task = create_task_row(&gw.pool, PrincipalId(gw.user), "chan", "conv", "echo", "ext-1", None).await.id;
    let mut c = claims(gw.user, "capability:echo", DelegationMode::Task);
    c.channel_instance = Some("chan".into());
    c.conversation_ref = Some("conv".into());
    c.epoch = Some(0);
    c.task_id = Some(task.0.to_string());
    // (a task-mode token cannot even carry a turn_id: the mint refuses it, so the registry has no key to be consulted with)
    let task_token = gw.ring.mint_delegation(&c, Duration::from_secs(120)).unwrap();
    assert_eq!(get(&gw, "att_0123456789ab", Some(&task_token)).await.code(), "attachment_not_found");
    // a handle that is neither bound nor pending stays 404
    assert_eq!(get(&gw, "att_ffffffffffff", Some(&own)).await.code(), "attachment_not_found");
    // after the guard is gone (the turn ended) the pending entry no longer answers
    drop(guard);
    assert_eq!(get(&gw, "att_0123456789ab", Some(&own)).await.code(), "attachment_not_found");
    // every refusal wrote a deny row and the single allow row is the owning turn's
    let verdicts: Vec<String> = audit(&gw).await.into_iter().map(|r| r.3).collect();
    assert_eq!(verdicts.iter().filter(|v| v.as_str() == "allow").count(), 1, "{verdicts:?}");
    assert_eq!(verdicts.iter().filter(|v| v.as_str() == "deny").count(), 5, "{verdicts:?}");
}

#[tokio::test]
async fn the_pending_path_keeps_every_other_gateway_step_declared_quota_audit_and_ambiguity() {
    let gw = world().await;
    let s = sha("0123456789ab", 'c');
    let _g = pend(&gw, "t1", "conv", &s, Some("r.pdf"), "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    // a capability that does not declare uses.attachments: 403 not_declared, no bytes
    let plain = turn_token(&gw, gw.user, "capability:plain", "t1", "conv");
    let refused = get(&gw, "att_0123456789ab", Some(&plain)).await;
    assert_eq!((refused.status, refused.code().as_str()), (403, "not_declared"));
    assert!(!refused.body.windows(PDF.len()).any(|w| w == PDF));
    // an exhausted attachment_fetch bucket: 429 quota_exceeded with retry-after, no bytes
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'attachment_fetch', 1, 1, 0)")
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let echo = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&echo)).await.status, 200, "the one token buys one pending fetch");
    let out = get(&gw, "att_0123456789ab", Some(&echo)).await;
    assert_eq!((out.status, out.code().as_str()), (429, "quota_exceeded"));
    assert!(out.headers.contains_key("retry-after") && !out.body.windows(PDF.len()).any(|w| w == PDF));
    let verdicts: Vec<(String, String)> = audit(&gw).await.into_iter().map(|r| (r.3, r.4)).collect();
    assert_eq!(
        verdicts,
        [("deny".into(), "not_declared".into()), ("allow".into(), "message_id=pending".into()), ("deny".into(), "quota_exceeded".into())]
    );
}

#[tokio::test]
async fn two_pending_items_with_one_prefix_are_a_409_and_a_bound_handle_wins_over_a_pending_one() {
    let gw = world().await;
    let a = sha("0123456789ab", 'c');
    let b = sha("0123456789ab", 'd');
    insert_blob(&gw.pool, "chan", &b, "application/pdf", 4, b"BBBB").await.unwrap();
    insert_blob(&gw.pool, "chan", &a, "application/pdf", PDF.len() as i64, PDF).await.unwrap();
    let conv = load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap();
    let item = |sha256: &String| PendingItem {
        channel_instance_id: "chan".into(), sha256: sha256.clone(), mime: "application/pdf".into(), name: None,
    };
    let _g = gw.state.pending_attachments.register("t1", conv, vec![item(&a), item(&b)]).unwrap();
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let token = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((got.status, got.code().as_str()), (409, "ambiguous_handle"));
    // now bind ONE of them in the conversation: the bound result wins, the pending entry is never consulted
    let msg = send(&gw, "conv", &b, "bound.pdf", "application/pdf", b"BBBB").await;
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((got.status, got.body), (200, b"BBBB".to_vec()));
    assert_eq!(audit(&gw).await.last().unwrap().4, format!("message_id={msg}"));
}

#[tokio::test]
async fn a_failed_audit_write_serves_nothing_on_the_pending_path_too() {
    let gw = world().await;
    let _g = pend(&gw, "t1", "conv", &sha("0123456789ab", 'c'), Some("r.pdf"), "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&t)).await.status, 200, "control");
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_hidden").execute(&gw.pool).await.unwrap();
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    sqlx::query("ALTER TABLE authz_audit_hidden RENAME TO authz_audit").execute(&gw.pool).await.unwrap();
    assert_eq!(got.status, 500, "{}", got.text());
    assert!(!got.body.windows(PDF.len()).any(|w| w == PDF));
}

#[tokio::test]
async fn a_fetch_of_a_large_bound_blob_is_counted_against_the_attachment_fetch_quota_like_any_other() {
    let gw = world().await;
    // One token, no refill; the blob is over the 5 MiB inline cap (a "large" attachment, stored and bound).
    let large: Vec<u8> = (0..5 * 1024 * 1024u32 + 4096).map(|i| (i % 251) as u8).collect();
    let msg = send(&gw, "conv", &sha("0123456789ab", 'c'), "large.pdf", "application/pdf", &large).await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'attachment_fetch', 1, 1, 0)")
        .bind(gw.user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let tokens = |gw: &Gw| {
        let pool = gw.pool.clone();
        let user = gw.user;
        async move {
            sqlx::query_scalar::<_, f64>("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'attachment_fetch'")
                .bind(user)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(tokens(&gw).await, 1.0, "control: the probe sees the untouched bucket");
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((got.status, got.body.len()), (200, large.len()));
    assert_eq!(tokens(&gw).await, 0.0, "the large fetch consumed the token");
    let out = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((out.status, out.code().as_str()), (429, "quota_exceeded"));
    let verdicts: Vec<(String, String)> = audit(&gw).await.into_iter().map(|r| (r.3, r.4)).collect();
    assert_eq!(verdicts, [("allow".into(), format!("message_id={msg}")), ("deny".into(), "quota_exceeded".into())]);
}

#[tokio::test]
async fn a_pending_item_whose_blob_was_swept_in_the_meantime_is_a_404_with_a_deny_row() {
    let gw = world().await;
    let s = sha("0123456789ab", 'c');
    let _g = pend(&gw, "t1", "conv", &s, Some("r.pdf"), "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let token = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    // control: while the blob row exists the same request is served, with its allow row
    let ok = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((ok.status, ok.body.as_slice()), (200, PDF));
    assert_eq!(audit(&gw).await.len(), 1, "control: the probe sees the allow row");
    // the sweeper deletes the blob row while the registry entry is still there
    let deleted = sqlx::query("DELETE FROM blob WHERE channel_instance_id = 'chan' AND sha256 = $1").bind(&s).execute(&gw.pool).await.unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((got.status, got.code().as_str()), (404, "attachment_not_found"));
    assert!(!got.body.windows(PDF.len()).any(|w| w == PDF));
    let rows = audit(&gw).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[1].3.as_str(), rows[1].4.as_str()), ("deny", "attachment_not_found"));
}

// ===================================================================== F1: bounded large READS (gateway)

fn large_bytes() -> Vec<u8> {
    vec![5u8; kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES + 1]
}

async fn hold_all_read_permits(gw: &Gw) -> tokio::sync::OwnedSemaphorePermit {
    let n = kubeclaw_coordinator::blob::MAX_LARGE_READS as u32;
    gw.state.large_reads.clone().acquire_many_owned(n).await.unwrap()
}

#[tokio::test]
async fn a_large_bound_fetch_is_a_503_with_a_deny_row_while_every_read_permit_is_held_and_served_after_a_release() {
    let gw = world().await;
    let large = large_bytes();
    let msg = send(&gw, "conv", &sha("0123456789ab", 'c'), "large.pdf", "application/pdf", &large).await;
    send(&gw, "conv", &sha("abcdef012345", 'd'), "small.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let held = hold_all_read_permits(&gw).await;
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((got.status, got.text().as_str()), (503, "too many concurrent large downloads"));
    let rows = audit(&gw).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].3.as_str(), rows[0].4.as_str()), ("deny", "large_download_cap"));
    let small = get(&gw, "att_abcdef012345", Some(&t)).await;
    assert_eq!((small.status, small.body.as_slice()), (200, PDF), "a small blob never touches the semaphore");
    drop(held);
    let one = gw.state.large_reads.clone().acquire_many_owned(kubeclaw_coordinator::blob::MAX_LARGE_READS as u32 - 1).await.unwrap();
    let ok = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((ok.status, ok.body.len()), (200, large.len()), "positive control: one permit free");
    drop(one);
    let last = audit(&gw).await.pop().unwrap();
    assert_eq!((last.3.as_str(), last.4), ("allow", format!("message_id={msg}")));
}

#[tokio::test]
async fn a_large_pending_fetch_is_a_503_while_every_read_permit_is_held_and_served_after_a_release() {
    let gw = world().await;
    let large = large_bytes();
    let (big, little) = (sha("0123456789ab", 'c'), sha("abcdef012345", 'd'));
    insert_blob(&gw.pool, "chan", &big, "application/pdf", large.len() as i64, &large).await.unwrap();
    insert_blob(&gw.pool, "chan", &little, "application/pdf", PDF.len() as i64, PDF).await.unwrap();
    let conv = load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap();
    let item = |sha: &String| PendingItem { channel_instance_id: "chan".into(), sha256: sha.clone(), mime: "application/pdf".into(), name: None };
    let _g = gw.state.pending_attachments.register("t1", conv, vec![item(&big), item(&little)]).unwrap();
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let held = hold_all_read_permits(&gw).await;
    let got = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((got.status, got.text().as_str()), (503, "too many concurrent large downloads"));
    let rows = audit(&gw).await;
    assert_eq!((rows.len(), rows[0].3.as_str(), rows[0].4.as_str()), (1, "deny", "large_download_cap"), "{rows:?}");
    let small = get(&gw, "att_abcdef012345", Some(&t)).await;
    assert_eq!((small.status, small.body.as_slice()), (200, PDF));
    drop(held);
    let ok = get(&gw, "att_0123456789ab", Some(&t)).await;
    assert_eq!((ok.status, ok.body.len()), (200, large.len()), "positive control");
}

#[tokio::test]
async fn the_gateway_read_permit_is_released_after_each_large_read() {
    let gw = world().await;
    let large = large_bytes();
    send(&gw, "conv", &sha("0123456789ab", 'c'), "large.pdf", "application/pdf", &large).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    for i in 0..=kubeclaw_coordinator::blob::MAX_LARGE_READS {
        let got = get(&gw, "att_0123456789ab", Some(&t)).await;
        assert_eq!((got.status, got.body.len()), (200, large.len()), "read {i}");
    }
    assert_eq!(gw.state.large_reads.available_permits(), kubeclaw_coordinator::blob::MAX_LARGE_READS);
}

#[tokio::test]
async fn the_gateway_read_permit_lives_in_the_response_body_until_it_is_dropped() {
    use tower::ServiceExt;
    let gw = world().await;
    let large = large_bytes();
    send(&gw, "conv", &sha("0123456789ab", 'c'), "large.pdf", "application/pdf", &large).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let t = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    let app = router(gw.state.clone());
    let max = kubeclaw_coordinator::blob::MAX_LARGE_READS;
    // In-process and never polled: nothing is sent, so no socket buffer or timing is involved.
    let mut held = Vec::new();
    for i in 0..max {
        let req = axum::http::Request::builder()
            .uri("/v1/attachments/att_0123456789ab")
            .header("x-kubeclaw-delegation", &t)
            .body(axum::body::Body::empty())
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), 200);
        held.push(r);
        assert_eq!(gw.state.large_reads.available_permits(), max - 1 - i, "each unread body holds its permit");
    }
    drop(held.pop());
    assert_eq!(gw.state.large_reads.available_permits(), 1, "a dropped body returns its permit");
    let first = held.remove(0);
    assert_eq!(axum::body::to_bytes(first.into_body(), usize::MAX).await.unwrap().len(), large.len());
    assert_eq!(gw.state.large_reads.available_permits(), 2, "a consumed body returns its permit");
    drop(held);
    assert_eq!(gw.state.large_reads.available_permits(), max);
}

/// Subagents D3: a fetch under a Turn token minted inside a run audits the run id on the allow row (stored, pending and refusal
/// paths); the same fetch under an ordinary parent-turn token (the twin) records none.
const RUN_ID: &str = "55555555-5555-5555-5555-555555555555";
fn run_turn_token(gw: &Gw, run: Option<&str>) -> String {
    let mut c = claims(gw.user, "capability:echo", DelegationMode::Turn);
    c.turn_id = Some("t1".into());
    c.channel_instance = Some("chan".into());
    c.conversation_ref = Some("conv".into());
    c.agent_run = run.map(str::to_string);
    common::bind_call(&gw.state.live_turns, &mut c);
    gw.ring.mint_delegation(&c, Duration::from_secs(120)).unwrap()
}
async fn run_ids(gw: &Gw) -> Vec<(String, String, Option<Uuid>)> {
    sqlx::query_as("SELECT verdict, reason, agent_run_id FROM authz_audit WHERE resource LIKE 'attachment:%' ORDER BY id")
        .fetch_all(&gw.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn attachment_fetch_under_a_run_audits_its_id() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let run: Uuid = RUN_ID.parse().unwrap();
    let token = run_turn_token(&gw, Some(RUN_ID));
    assert_eq!(get(&gw, "att_0123456789ab", Some(&token)).await.status, 200);
    let missing = get(&gw, "att_ffffffffffff", Some(&token)).await;
    assert_eq!(missing.status, 404, "{}", missing.text());
    let rows = run_ids(&gw).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!((rows[0].0.as_str(), rows[0].2), ("allow", Some(run)), "the allow row");
    assert_eq!((rows[1].0.as_str(), rows[1].2), ("deny", Some(run)), "the deny row written by deny()");
}

#[tokio::test]
async fn attachment_fetch_by_the_parent_turn_carries_no_run_id() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let token = run_turn_token(&gw, None);
    assert_eq!(get(&gw, "att_0123456789ab", Some(&token)).await.status, 200);
    assert_eq!(get(&gw, "att_ffffffffffff", Some(&token)).await.status, 404);
    let rows = run_ids(&gw).await;
    assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["allow", "deny"], "positive control: both rows exist");
    assert!(rows.iter().all(|r| r.2.is_none()), "{rows:?}");
}

#[tokio::test]
async fn a_disabled_user_is_refused_on_attachments_with_a_turn_token() {
    let gw = world().await;
    send(&gw, "conv", &sha("0123456789ab", 'c'), "r.pdf", "application/pdf", PDF).await;
    let _live = gw.state.live_turns.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let token = turn_token(&gw, gw.user, "capability:echo", "t1", "conv");
    assert_eq!(get(&gw, "att_0123456789ab", Some(&token)).await.status, 200, "positive control");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(gw.user).execute(&gw.pool).await.unwrap();
    let got = get(&gw, "att_0123456789ab", Some(&token)).await;
    assert_eq!((got.status, got.code().as_str()), (403, "principal_disabled"));
    let rows = audit(&gw).await;
    let last = rows.last().unwrap();
    assert_eq!((last.3.as_str(), last.4.as_str()), ("deny", "principal_disabled"));
}
