//! `POST /v1/notices`: the real gateway router over a real Postgres, driven over HTTP. The capability is `echo` (declares
//! `uses.notices`), its service principal `svc:echo` holds the service token, and `alice` is the user who granted it.
mod common;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing, ScopeClaim};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::{notice_grant, PrincipalId};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);
const CAP: &str = "echo";

/// The notice counter is process-global: the tests of this binary take turns.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Gw {
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    alice: Uuid,
    svc: Uuid,
    svc_token: String,
    _g: kubeclaw_test_support::Guard,
    _s: tokio::sync::MutexGuard<'static, ()>,
}

fn claims(sub: Uuid, via: &str, mode: DelegationMode, depth: u8) -> DelegationClaims {
    let service = mode == DelegationMode::Service;
    DelegationClaims {
        tree: None,
        cid: (mode == DelegationMode::Turn).then(DelegationClaims::test_turn_cid),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: via.to_string(),
        mode,
        turn_id: (mode == DelegationMode::Turn).then(|| "t".to_string()),
        channel_instance: (!service).then(|| "chan".to_string()),
        conversation_ref: (!service).then(|| "conv".to_string()),
        depth,
        epoch: service.then_some(0),
        task_id: None,
        scope: ScopeClaim::Unscoped,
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

async fn serve_with(
    pool: &PgPool,
    ring: &KeyRing,
    policy: Arc<dyn PolicyEngine + Send + Sync>,
) -> std::net::SocketAddr {
    let state = Arc::new(
        GatewayState::try_new(
            pool.clone(),
            policy,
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
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn world() -> Gw {
    let s = SERIAL.lock().await;
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let addr = serve_with(&pool, &ring, Arc::new(SqlPolicyEngine::new(pool.clone()))).await;
    common::insert_channel(&pool, "chan").await;
    let alice = insert_user(&pool, "alice", "human").await;
    let svc = insert_user(&pool, "svc:echo", "service").await;
    insert_capability(&pool, CAP, json!({"notices": true})).await;
    load_or_create_conversation(&pool, "chan", "conv")
        .await
        .unwrap();
    common::grant_both(&pool, &PrincipalId(alice), "chan", "capability:echo").await;
    notice_grant::grant(&pool, alice, CAP, "chan", "conv")
        .await
        .unwrap();
    let svc_token = ring
        .mint_delegation(
            &claims(svc, "capability:echo", DelegationMode::Service, 1),
            Duration::from_secs(3600),
        )
        .unwrap();
    Gw {
        addr,
        pool,
        ring,
        alice,
        svc,
        svc_token,
        _g: g,
        _s: s,
    }
}

/// Status, headers and body of an answer, for byte-for-byte comparison.
type Seen = (u16, Vec<(String, String)>, String);

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn code(&self) -> String {
        common::gateway_code(&self.body)
    }
}

async fn post_raw(addr: std::net::SocketAddr, token: Option<&str>, body: Vec<u8>) -> Answer {
    let mut req = reqwest::Client::new()
        .post(format!("http://{addr}/v1/notices"))
        .header("content-type", "application/json")
        .body(body);
    if let Some(t) = token {
        req = req.header("x-kubeclaw-delegation", t);
    }
    let resp = tokio::time::timeout(HANG, req.send())
        .await
        .expect("no hang")
        .unwrap();
    let status = resp.status().as_u16();
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| k.as_str() != "date")
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string()))
        .collect();
    headers.sort();
    Answer {
        status,
        headers,
        body: resp.text().await.unwrap(),
    }
}

async fn post_with(gw: &Gw, token: Option<&str>, body: &str) -> Answer {
    post_raw(gw.addr, token, body.as_bytes().to_vec()).await
}

async fn send(gw: &Gw, principal: Uuid, text: &str, key: Option<&str>) -> Answer {
    let mut b = json!({"principal": principal.to_string(), "text": text});
    if let Some(k) = key {
        b["dedupe_key"] = json!(k);
    }
    post_with(gw, Some(&gw.svc_token), &b.to_string()).await
}

async fn audit_total(gw: &Gw) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&gw.pool)
        .await
        .unwrap()
}

async fn audit_reason(gw: &Gw, reason: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason = $1")
        .bind(reason)
        .fetch_one(&gw.pool)
        .await
        .unwrap()
}

async fn rows(gw: &Gw) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hook_notice")
        .fetch_one(&gw.pool)
        .await
        .unwrap()
}

fn counted(outcome: &str) -> u64 {
    let key = format!("kubeclaw_capability_notices_total{{outcome=\"{outcome}\"}} ");
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(key.as_str()))
        .unwrap_or_else(|| panic!("series {outcome} missing"))
        .parse()
        .unwrap()
}

/// A user with a role for the capability who granted notices to `chan`/`conv`.
async fn granted_user(gw: &Gw, name: &str) -> Uuid {
    let u = insert_user(&gw.pool, name, "human").await;
    common::grant_role(
        &gw.pool,
        "user",
        &u.to_string(),
        "invoke",
        "capability:echo",
    )
    .await;
    notice_grant::grant(&gw.pool, u, CAP, "chan", "conv")
        .await
        .unwrap();
    u
}

#[tokio::test]
async fn queued_notice_is_a_hook_notice_row_with_the_documented_key_and_audit_row() {
    let gw = world().await;
    let before = counted("queued");
    let a = send(&gw, gw.alice, "  build\n done ", Some("evt:1")).await;
    assert_eq!((a.status, a.json()), (202, json!({"status": "queued"})));
    assert_eq!(a.header("cache-control"), Some("no-store"));
    let (hook, instance, conv, text, key, turn): (String, String, String, String, String, Option<Uuid>) = sqlx::query_as(
        "SELECT hook, channel_instance, conversation_ref, text, dedupe_key, turn_id FROM hook_notice WHERE principal = $1",
    )
    .bind(gw.alice)
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(
        (
            hook.as_str(),
            instance.as_str(),
            conv.as_str(),
            text.as_str()
        ),
        ("direct", "chan", "conv", "build done")
    );
    assert_eq!(key, format!("direct:echo:{}:evt:1", gw.alice));
    assert_eq!(turn, None);
    assert_eq!(audit_reason(&gw, "notice_queued").await, 1);
    let resource: String =
        sqlx::query_scalar("SELECT resource FROM authz_audit WHERE reason = 'notice_queued'")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    assert_eq!(resource, "notice:echo");
    assert_eq!(counted("queued"), before + 1);
    // An upper-case principal is the same user and maps to the same key: a duplicate.
    let upper = json!({"principal": gw.alice.to_string().to_uppercase(), "text": "x", "dedupe_key": "evt:1"});
    let d = post_with(&gw, Some(&gw.svc_token), &upper.to_string()).await;
    assert_eq!((d.status, d.json()), (202, json!({"status": "duplicate"})));
    // A missing key is a fresh random one each time.
    assert_eq!(send(&gw, gw.alice, "a", None).await.status, 202);
    assert_eq!(send(&gw, gw.alice, "a", None).await.status, 202);
    assert_eq!(rows(&gw).await, 3);
}

#[tokio::test]
async fn refusal_order() {
    let gw = world().await;
    let good = json!({"principal": gw.alice.to_string(), "text": "t"}).to_string();
    // No token and a bad token.
    assert_eq!(post_with(&gw, None, &good).await.status, 401);
    assert_eq!(post_with(&gw, Some("not-a-token"), &good).await.status, 401);
    // Only the capability's own service token: a turn token, a task delegation and a child (depth 2) token are wrong_kind.
    let turn = gw
        .ring
        .mint_delegation(
            &claims(gw.alice, "capability:echo", DelegationMode::Turn, 1),
            Duration::from_secs(60),
        )
        .unwrap();
    let mut task_claims = claims(gw.alice, "capability:echo", DelegationMode::Task, 1);
    task_claims.task_id = Some(Uuid::new_v4().to_string());
    task_claims.epoch = Some(0);
    let task = gw
        .ring
        .mint_delegation(&task_claims, Duration::from_secs(60))
        .unwrap();
    let child = gw
        .ring
        .mint_delegation(
            &claims(gw.svc, "capability:echo", DelegationMode::Service, 2),
            Duration::from_secs(60),
        )
        .unwrap();
    for t in [&turn, &task, &child] {
        let a = post_with(&gw, Some(t), &good).await;
        assert_eq!(
            (a.status, a.code().as_str()),
            (403, "wrong_kind"),
            "{}",
            a.body
        );
    }
    // Every 400 text in its order, a granted user last.
    let p = gw.alice.to_string();
    let bad: Vec<(String, &str)> = vec![
        (
            "nope".into(),
            "invalid_request_error: body is not valid JSON",
        ),
        (
            "[]".into(),
            "invalid_request_error: body must be a JSON object",
        ),
        (
            format!(r#"{{"principal":"{p}","principal":"{p}","text":"a"}}"#),
            "invalid_request_error: duplicate keys in the request body",
        ),
        (
            r#"{"text":"a"}"#.into(),
            "invalid_request_error: principal must be a UUID string",
        ),
        (
            format!(r#"{{"principal":"{p}"}}"#),
            "invalid_request_error: text must be a string",
        ),
        (
            format!(r#"{{"principal":"{p}","text":"a","dedupe_key":"a b"}}"#),
            "invalid_request_error: dedupe_key must be 1 to 128 printable ASCII characters",
        ),
        (
            format!(r#"{{"principal":"{p}","text":"​"}}"#),
            "invalid_text: text is empty after cleaning",
        ),
    ];
    let before = counted("invalid");
    for (body, message) in &bad {
        let a = post_with(&gw, Some(&gw.svc_token), body).await;
        assert_eq!(a.status, 400, "{body}");
        assert_eq!(a.json()["error"]["message"], *message, "{body}");
    }
    assert_eq!(counted("invalid"), before + bad.len() as u64);
    assert_eq!(post_with(&gw, Some(&gw.svc_token), &good).await.status, 202);
    // Without `uses.notices` the flag answers before the body is read, even for a malformed body.
    sqlx::query("UPDATE capability_manifest SET uses = '{}'::jsonb WHERE name = 'echo'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let nd = counted("not_declared");
    let invalid = counted("invalid");
    for body in [good.as_str(), "nope"] {
        let a = post_with(&gw, Some(&gw.svc_token), body).await;
        assert_eq!(
            (a.status, a.code().as_str()),
            (403, "not_declared"),
            "{body}"
        );
    }
    assert_eq!(
        (counted("not_declared"), counted("invalid")),
        (nd + 2, invalid)
    );
    // The refusal is audited under the notice bucket, never the task bucket.
    let resources: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT resource FROM authz_audit WHERE reason = 'not_declared'",
    )
    .fetch_all(&gw.pool)
    .await
    .unwrap();
    assert_eq!(resources, ["notice-probe:echo"]);
}

#[tokio::test]
async fn every_no_grant_cause_is_one_empty_404() {
    let gw = world().await;
    let mut causes: Vec<(&str, Uuid)> = Vec::new();
    causes.push((
        "never granted",
        insert_user(&gw.pool, "never", "human").await,
    ));
    let u = granted_user(&gw, "expired").await;
    sqlx::query("UPDATE notice_grant SET created_at = now() - interval '2 days', expires_at = now() - interval '1 day' WHERE principal = $1")
        .bind(u).execute(&gw.pool).await.unwrap();
    causes.push(("expired", u));
    let u = granted_user(&gw, "revoked").await;
    notice_grant::revoke(&gw.pool, u, Some(CAP), "self")
        .await
        .unwrap();
    causes.push(("revoked", u));
    let u = insert_user(&gw.pool, "ghost-instance", "human").await;
    common::grant_role(
        &gw.pool,
        "user",
        &u.to_string(),
        "invoke",
        "capability:echo",
    )
    .await;
    notice_grant::grant(&gw.pool, u, CAP, "ghost", "conv")
        .await
        .unwrap();
    causes.push(("destination instance missing", u));
    let u = insert_user(&gw.pool, "ghost-conv", "human").await;
    common::grant_role(
        &gw.pool,
        "user",
        &u.to_string(),
        "invoke",
        "capability:echo",
    )
    .await;
    notice_grant::grant(&gw.pool, u, CAP, "chan", "gone")
        .await
        .unwrap();
    causes.push(("conversation missing", u));
    let u = granted_user(&gw, "disabled").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(u)
        .execute(&gw.pool)
        .await
        .unwrap();
    causes.push(("user disabled", u));
    let u = granted_user(&gw, "erased").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(u)
        .execute(&gw.pool)
        .await
        .unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(
        &gw.pool,
        u,
        PrincipalId(gw.alice),
        "admin",
    )
    .await
    .unwrap();
    causes.push(("user erased", u));
    let u = granted_user(&gw, "no-role").await;
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(u.to_string())
        .execute(&gw.pool)
        .await
        .unwrap();
    causes.push(("role removed", u));
    common::insert_channel(&gw.pool, "low").await;
    load_or_create_conversation(&gw.pool, "low", "conv")
        .await
        .unwrap();
    let u = insert_user(&gw.pool, "low-ceiling", "human").await;
    common::grant_role(
        &gw.pool,
        "user",
        &u.to_string(),
        "invoke",
        "capability:echo",
    )
    .await;
    notice_grant::grant(&gw.pool, u, CAP, "low", "conv")
        .await
        .unwrap();
    causes.push(("channel ceiling lowered", u));
    causes.push(("nil uuid", Uuid::nil()));
    causes.push(("the capability's own service principal", gw.svc));
    let before = counted("not_granted");
    let mut first: Option<Seen> = None;
    for (name, principal) in &causes {
        let audit = audit_total(&gw).await;
        let a = send(&gw, *principal, "hello", Some("k")).await;
        assert_eq!(a.status, 404, "{name}");
        assert_eq!(a.body, "", "{name}: empty body");
        assert_eq!(audit_total(&gw).await, audit, "{name}: no audit row");
        let seen = (a.status, a.headers, a.body);
        match &first {
            None => first = Some(seen),
            Some(f) => assert_eq!(*f, seen, "{name}: byte-identical to the first"),
        }
    }
    assert_eq!(rows(&gw).await, 0);
    assert_eq!(counted("not_granted"), before + causes.len() as u64);
    // Control: the granted user still queues.
    assert_eq!(send(&gw, gw.alice, "hello", Some("k")).await.status, 202);
}

#[tokio::test]
async fn a_duplicate_and_a_429_are_answered_only_with_a_grant() {
    let gw = world().await;
    let outsider = insert_user(&gw.pool, "outsider", "human").await;
    // The outsider has a queued row and a full hour of rows, but no grant: the same requests are the empty 404.
    for i in 0..20 {
        sqlx::query("INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, text, dedupe_key) VALUES ($1, 'echo', 'direct', 'chan', 'conv', 't', $2)")
            .bind(outsider).bind(format!("direct:echo:{outsider}:k{i}")).execute(&gw.pool).await.unwrap();
    }
    let audit = audit_total(&gw).await;
    let dup = send(&gw, outsider, "x", Some("k0")).await;
    let limited = send(&gw, outsider, "x", Some("fresh")).await;
    assert_eq!((dup.status, dup.body.as_str()), (404, ""));
    assert_eq!((limited.status, limited.body.as_str()), (404, ""));
    assert_eq!(audit_total(&gw).await, audit);
    // With the grant the same shapes answer duplicate and 429.
    notice_grant::grant(&gw.pool, outsider, CAP, "chan", "conv")
        .await
        .unwrap();
    common::grant_role(
        &gw.pool,
        "user",
        &outsider.to_string(),
        "invoke",
        "capability:echo",
    )
    .await;
    assert_eq!(
        send(&gw, outsider, "x", Some("k0")).await.json(),
        json!({"status": "duplicate"})
    );
    assert_eq!(send(&gw, outsider, "x", Some("fresh")).await.status, 429);
}

#[tokio::test]
async fn lost_scope_beats_duplicate_and_429_for_a_user_with_a_grant() {
    let gw = world().await;
    let u = granted_user(&gw, "scope-lost").await;
    // A queued key and a full hour of rows, then the role goes: the grant row stays.
    for i in 0..20 {
        sqlx::query("INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, text, dedupe_key) VALUES ($1, 'echo', 'direct', 'chan', 'conv', 't', $2)")
            .bind(u).bind(format!("direct:echo:{u}:k{i}")).execute(&gw.pool).await.unwrap();
    }
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(u.to_string())
        .execute(&gw.pool)
        .await
        .unwrap();
    let audit = audit_total(&gw).await;
    for key in ["k0", "fresh"] {
        let a = send(&gw, u, "x", Some(key)).await;
        assert_eq!((a.status, a.body.as_str()), (404, ""), "{key}");
    }
    assert_eq!(audit_total(&gw).await, audit, "no audit row");
}

#[tokio::test]
async fn duplicate_key_is_a_202_with_no_row_audit_or_count() {
    let gw = world().await;
    assert_eq!(send(&gw, gw.alice, "a", Some("same")).await.status, 202);
    let (rows_before, audit, queued, dup) = (
        rows(&gw).await,
        audit_total(&gw).await,
        counted("queued"),
        counted("duplicate"),
    );
    let a = send(&gw, gw.alice, "b", Some("same")).await;
    assert_eq!((a.status, a.json()), (202, json!({"status": "duplicate"})));
    assert_eq!(a.header("cache-control"), Some("no-store"));
    assert_eq!(
        (rows(&gw).await, audit_total(&gw).await, counted("queued")),
        (rows_before, audit, queued)
    );
    assert_eq!(counted("duplicate"), dup + 1);
    // The same key for another user is independent.
    let bob = granted_user(&gw, "bob").await;
    assert_eq!(
        send(&gw, bob, "b", Some("same")).await.json(),
        json!({"status": "queued"})
    );
}

#[tokio::test]
async fn the_21st_notice_in_the_hour_is_429_with_retry_after_and_one_audit_row() {
    let gw = world().await;
    // A mix: 5 hook rows and 15 direct rows.
    for i in 0..5 {
        sqlx::query("INSERT INTO hook_notice (principal, capability, hook, channel_instance, conversation_ref, text, dedupe_key) VALUES ($1, 'echo', 'kubeclaw/on_turn_post', 'chan', 'conv', 't', $2)")
            .bind(gw.alice).bind(format!("event:{i}")).execute(&gw.pool).await.unwrap();
    }
    for i in 0..15 {
        assert_eq!(
            send(&gw, gw.alice, "n", Some(&format!("k{i}")))
                .await
                .status,
            202,
            "{i}"
        );
    }
    let limited = counted("rate_limited");
    let a = send(&gw, gw.alice, "n", Some("k-over")).await;
    assert_eq!(a.status, 429, "{}", a.body);
    assert_eq!(a.json()["error"]["type"], "rate_limit_error");
    assert_eq!(
        a.json()["error"]["message"],
        "rate_limited: at most 20 notices per user per capability per hour; see retry-after"
    );
    let retry: u64 = a
        .header("retry-after")
        .expect("Retry-After")
        .parse()
        .unwrap();
    assert!((1..=3600).contains(&retry), "{retry}");
    assert_eq!(audit_reason(&gw, "notice_rate_limited").await, 1);
    assert_eq!(rows(&gw).await, 20);
    assert_eq!(counted("rate_limited"), limited + 1);
    // A duplicate of an existing key still answers duplicate (it is checked before the budget).
    assert_eq!(
        send(&gw, gw.alice, "n", Some("k3")).await.json(),
        json!({"status": "duplicate"})
    );
}

#[tokio::test]
async fn the_scope_check_writes_no_authz_audit_row() {
    let gw = world().await;
    let audit = audit_total(&gw).await;
    assert_eq!(send(&gw, gw.alice, "x", Some("one")).await.status, 202);
    // Exactly the queued row: no allow or deny row of the policy engine.
    assert_eq!(audit_total(&gw).await, audit + 1);
    assert_eq!(audit_reason(&gw, "notice_queued").await, 1);
    let others: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'capability:echo'")
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    assert_eq!(others, 0);
}

#[tokio::test]
async fn an_oversized_body_is_413() {
    let gw = world().await;
    let before = counted("invalid");
    let big = json!({"principal": gw.alice.to_string(), "text": "x".repeat(5000)}).to_string();
    let a = post_with(&gw, Some(&gw.svc_token), &big).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (413, "request_too_large"),
        "{}",
        a.body
    );
    assert_eq!(counted("invalid"), before + 1);
    assert_eq!(rows(&gw).await, 0);
    // Control: 4096 bytes exactly is accepted for parsing.
    let pad = 4096
        - json!({"principal": gw.alice.to_string(), "text": "", "dedupe_key": ""})
            .to_string()
            .len()
        - 1;
    let body =
        json!({"principal": gw.alice.to_string(), "text": "y".repeat(pad), "dedupe_key": "k"})
            .to_string();
    assert_eq!(body.len(), 4096);
    assert_eq!(post_with(&gw, Some(&gw.svc_token), &body).await.status, 202);
}

#[tokio::test]
async fn the_route_cap_answers_429_concurrency_cap() {
    use tokio::io::AsyncWriteExt;
    let gw = world().await;
    // Eight stalled bodies hold the capability's eight `other` permits.
    let mut held = Vec::new();
    for _ in 0..8 {
        let mut s = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
        let head = format!(
            "POST /v1/notices HTTP/1.1\r\nhost: x\r\nx-kubeclaw-delegation: {}\r\ncontent-type: application/json\r\ncontent-length: 200\r\nconnection: close\r\n\r\n{{\"pri",
            gw.svc_token
        );
        s.write_all(head.as_bytes()).await.unwrap();
        held.push(s);
    }
    let body = json!({"principal": gw.alice.to_string(), "text": "t"}).to_string();
    let seen = tokio::time::timeout(HANG, async {
        loop {
            let a = post_with(&gw, Some(&gw.svc_token), &body).await;
            if a.status == 429 {
                break a;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the cap was never reached");
    assert_eq!(seen.code(), "concurrency_cap");
    assert_eq!(seen.header("retry-after"), Some("1"));
    drop(held);
}

/// Delegates to the real engine except `decision_context`, which fails like a database outage.
struct DownContext(SqlPolicyEngine);

#[async_trait::async_trait]
impl PolicyEngine for DownContext {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.0.authorize(req).await
    }
    async fn effective_grants(&self, p: PrincipalId) -> anyhow::Result<PermissionSet> {
        self.0.effective_grants(p).await
    }
}

#[tokio::test]
async fn a_missing_policy_answer_is_a_500_and_writes_nothing() {
    let gw = world().await;
    let down = serve_with(
        &gw.pool,
        &gw.ring,
        Arc::new(DownContext(SqlPolicyEngine::new(gw.pool.clone()))),
    )
    .await;
    let audit = audit_total(&gw).await;
    let body = json!({"principal": gw.alice.to_string(), "text": "t"}).to_string();
    let a = post_raw(down, Some(&gw.svc_token), body.into_bytes()).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (500, "internal_error"),
        "{}",
        a.body
    );
    assert_eq!((rows(&gw).await, audit_total(&gw).await), (0, audit));
}

#[tokio::test]
async fn the_metric_counts_each_answer_once_and_has_six_series_at_zero() {
    let gw = world().await;
    let text = kubeclaw_coordinator::metrics::render_all();
    for o in [
        "queued",
        "duplicate",
        "rate_limited",
        "not_granted",
        "invalid",
        "not_declared",
    ] {
        assert!(
            text.contains(&format!(
                "kubeclaw_capability_notices_total{{outcome=\"{o}\"}} "
            )),
            "{o}"
        );
    }
    let series = text
        .lines()
        .filter(|l| l.starts_with("kubeclaw_capability_notices_total{"))
        .count();
    assert_eq!(series, 6);
    let all = [
        "queued",
        "duplicate",
        "rate_limited",
        "not_granted",
        "invalid",
        "not_declared",
    ];
    let snap = || all.map(counted);
    let s0 = snap();
    send(&gw, gw.alice, "a", Some("m1")).await;
    let s1 = snap();
    assert_eq!(
        s1.iter().zip(&s0).map(|(a, b)| a - b).collect::<Vec<_>>(),
        [1, 0, 0, 0, 0, 0]
    );
    send(&gw, gw.alice, "a", Some("m1")).await;
    let s2 = snap();
    assert_eq!(
        s2.iter().zip(&s1).map(|(a, b)| a - b).collect::<Vec<_>>(),
        [0, 1, 0, 0, 0, 0]
    );
    send(&gw, Uuid::nil(), "a", Some("m1")).await;
    let s3 = snap();
    assert_eq!(
        s3.iter().zip(&s2).map(|(a, b)| a - b).collect::<Vec<_>>(),
        [0, 0, 0, 1, 0, 0]
    );
    post_with(&gw, Some(&gw.svc_token), "nope").await;
    let s4 = snap();
    assert_eq!(
        s4.iter().zip(&s3).map(|(a, b)| a - b).collect::<Vec<_>>(),
        [0, 0, 0, 0, 1, 0]
    );
    // A shared-check refusal (no token) is not counted here.
    post_with(&gw, None, "{}").await;
    assert_eq!(snap(), s4);
    // No user, capability or text label.
    assert!(!kubeclaw_coordinator::metrics::render_all()
        .contains("kubeclaw_capability_notices_total{outcome=\"queued\",capability"));
}

#[tokio::test]
async fn two_gateway_states_on_one_database_agree() {
    let gw = world().await;
    let other = serve_with(
        &gw.pool,
        &gw.ring,
        Arc::new(SqlPolicyEngine::new(gw.pool.clone())),
    )
    .await;
    let body = |k: &str| {
        json!({"principal": gw.alice.to_string(), "text": "t", "dedupe_key": k})
            .to_string()
            .into_bytes()
    };
    assert_eq!(
        post_raw(gw.addr, Some(&gw.svc_token), body("x"))
            .await
            .json(),
        json!({"status": "queued"})
    );
    assert_eq!(
        post_raw(other, Some(&gw.svc_token), body("x")).await.json(),
        json!({"status": "duplicate"})
    );
    // A revoke through the database is seen by both at once.
    notice_grant::revoke(&gw.pool, gw.alice, Some(CAP), "self")
        .await
        .unwrap();
    for addr in [gw.addr, other] {
        assert_eq!(
            post_raw(addr, Some(&gw.svc_token), body("y")).await.status,
            404
        );
    }
}

#[tokio::test]
async fn the_task_routes_are_unchanged() {
    let gw = world().await;
    // A task route still audits its refusals under the task bucket and tests `uses.tasks`, not `uses.notices`.
    let r = reqwest::Client::new()
        .get(format!("http://{}/v1/tasks", gw.addr))
        .header("x-kubeclaw-delegation", &gw.svc_token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 403, "echo declares notices, not tasks");
    let body = r.text().await.unwrap();
    assert_eq!(common::gateway_code(&body), "not_declared");
    let resources: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT resource FROM authz_audit WHERE reason = 'not_declared'",
    )
    .fetch_all(&gw.pool)
    .await
    .unwrap();
    assert_eq!(resources, ["task-probe:echo"]);
    // And a capability that declares tasks only is refused by the notice route.
    sqlx::query(
        "UPDATE capability_manifest SET uses = '{\"tasks\": true}'::jsonb WHERE name = 'echo'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    let a = send(&gw, gw.alice, "t", Some("k")).await;
    assert_eq!((a.status, a.code().as_str()), (403, "not_declared"));
}
