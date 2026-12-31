//! The capability's export routes (docs/specs/2026-12-30-v2-run-file-export.md 8.7, 8.8), driven over HTTP with the in-memory bucket.
//! Capability `echo` (service principal `svc:echo`) owns two running tasks of alice, `t1` and `t2`; capability `other` owns `o1`.
//! Exports are seeded through the store's reservation and commit, with their objects put in the bucket.
mod common;
use common::{create_task_row, gateway_code, seed_capability_with_uses, seed_service_principal};

use kubeclaw_broker::{DelegationClaims, DelegationMode, ExportAnchorClaim, KeyRing};
use kubeclaw_coordinator::export::memory::MemoryStore;
use kubeclaw_coordinator::export::{object_key, ExportConfig, Exports};
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::run_export::{self, Anchor, ExportCaps, NewExport, Reserved};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const PREFIX: &str = "pre";
const TTL: Duration = Duration::from_secs(3600);

struct Gw {
    base: String,
    pool: PgPool,
    ring: KeyRing,
    store: Arc<MemoryStore>,
    alice: Uuid,
    svc: Uuid,
    other_svc: Uuid,
    t1: Uuid,
    t2: Uuid,
    o1: Uuid,
    _g: kubeclaw_test_support::Guard,
}

fn config() -> ExportConfig {
    ExportConfig {
        endpoint: "http://garage:3900".into(),
        region: "garage".into(),
        bucket: "exports".into(),
        prefix: PREFIX.into(),
        access_key_id: "key".into(),
        secret_access_key: "secret".into(),
        file_max_bytes: 1 << 30,
        task_max_bytes: 1 << 30,
        principal_max_bytes: 0,
        total_max_bytes: 0,
        retain: Duration::from_secs(7200),
    }
}

/// The world; `no_progress` is the content routes' watchdog, `None` serves the gateway with exports off.
async fn world_with(no_progress: Option<Duration>) -> Gw {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let store = Arc::new(MemoryStore::new());
    let exports = no_progress.map(|d| Exports::with_no_progress(config(), store.clone(), d));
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
        .unwrap()
        .with_exports(exports),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    common::insert_channel(&pool, "chan-1").await;
    let alice = common::insert_user(&pool, "alice").await;
    let svc = seed_service_principal(&pool, "echo").await.0;
    let other_svc = seed_service_principal(&pool, "other").await.0;
    seed_capability_with_uses(
        &pool,
        "echo",
        "http://echo.test/mcp",
        json!({"tasks": true, "exports": true}),
    )
    .await;
    seed_capability_with_uses(
        &pool,
        "other",
        "http://other.test/mcp",
        json!({"tasks": true, "exports": true}),
    )
    .await;
    let task = |cap: &'static str, ext: &'static str| {
        let pool = pool.clone();
        async move {
            create_task_row(&pool, alice, "chan-1", "c1", cap, ext, None)
                .await
                .id
                .0
        }
    };
    let (t1, t2, o1) = (
        task("echo", "t1").await,
        task("echo", "t2").await,
        task("other", "o1").await,
    );
    Gw {
        base: format!("http://{addr}"),
        pool,
        ring,
        store,
        alice: alice.0,
        svc,
        other_svc,
        t1,
        t2,
        o1,
        _g: g,
    }
}

async fn world() -> Gw {
    world_with(Some(Duration::from_secs(30))).await
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 253) as u8).collect()
}

/// Reserves a file of `task`; `commit` false leaves it `uploading`. Returns its id.
async fn seed_state(gw: &Gw, task: Uuid, path: &str, data: &[u8], commit: bool) -> Uuid {
    let id = Uuid::new_v4();
    let anchor = Anchor::Task(task);
    let key = object_key(PREFIX, &anchor, id);
    let reserved = run_export::reserve(
        &gw.pool,
        &NewExport {
            id,
            anchor: &anchor,
            principal: gw.alice,
            conversation_id: None,
            run_id: None,
            sandbox: "sbx-1",
            path,
            size: data.len() as i64,
            object_key: &key,
        },
        ExportCaps {
            anchor_bytes: 1 << 40,
            principal_bytes: 0,
            total_bytes: 0,
        },
    )
    .await
    .unwrap();
    assert!(matches!(reserved, Reserved::Ok { .. }), "{reserved:?}");
    use kubeclaw_coordinator::export::ExportStore;
    gw.store
        .put(&key, bytes::Bytes::copy_from_slice(data))
        .await
        .unwrap();
    if commit {
        let digest: [u8; 32] = Sha256::digest(data).into();
        assert!(run_export::commit(&gw.pool, id, &digest).await.unwrap());
    }
    id
}

async fn seed(gw: &Gw, task: Uuid, path: &str, data: &[u8]) -> Uuid {
    seed_state(gw, task, path, data, true).await
}

fn key_of(task: Uuid, id: Uuid) -> String {
    object_key(PREFIX, &Anchor::Task(task), id)
}

fn token_for(gw: &Gw, sub: Uuid, cap: &str, task: Uuid, epoch: i32) -> String {
    gw.ring
        .mint_export_read(sub, cap, ExportAnchorClaim::Task(task), epoch, TTL)
        .unwrap()
}

/// `echo`'s token over `t1`.
fn token(gw: &Gw) -> String {
    token_for(gw, gw.svc, "echo", gw.t1, 0)
}

struct Got {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn code(&self) -> String {
        gateway_code(&String::from_utf8_lossy(&self.body))
    }
}

async fn send(gw: &Gw, method: reqwest::Method, path: &str, headers: &[(&str, &str)]) -> Got {
    let mut req = reqwest::Client::new().request(method, format!("{}{path}", gw.base));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    Got {
        status,
        headers,
        body: resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
    }
}

async fn get(gw: &Gw, path: &str, token: &str) -> Got {
    send(
        gw,
        reqwest::Method::GET,
        path,
        &[("authorization", &format!("Bearer {token}"))],
    )
    .await
}

async fn delete(gw: &Gw, path: &str, token: &str) -> Got {
    send(
        gw,
        reqwest::Method::DELETE,
        path,
        &[("x-kubeclaw-export-token", token)],
    )
    .await
}

async fn count(pool: &PgPool, sql: &str, arg: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(arg)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn state_of(gw: &Gw, id: Uuid) -> Option<String> {
    sqlx::query_scalar("SELECT state FROM run_export WHERE id = $1")
        .bind(id)
        .fetch_optional(&gw.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_owner_lists_reads_and_deletes() {
    let gw = world().await;
    let a = bytes(10);
    let b = bytes(300 * 1024);
    let first = seed(&gw, gw.t1, "report a.txt", &a).await;
    let second = seed(&gw, gw.t1, "dir/b.bin", &b).await;
    seed(&gw, gw.t2, "elsewhere.txt", b"x").await;
    let t = token(&gw);

    let listed = get(&gw, "/v1/exports", &t).await;
    assert_eq!(listed.status, 200, "{:?}", listed.json());
    assert_eq!(listed.headers["cache-control"], "no-store");
    let v = listed.json();
    let ids: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [first.to_string(), second.to_string()],
        "oldest first, only t1's"
    );
    assert!(v["next_cursor"].is_null());
    let item = &v["items"][0];
    assert_eq!(
        (
            item["path"].as_str(),
            item["size"].as_i64(),
            item["sandbox"].as_str()
        ),
        (Some("report a.txt"), Some(10), Some("sbx-1"))
    );
    assert_eq!(item["sha256"], hex::encode(Sha256::digest(&a)));
    assert!(item["expires_at"].is_null(), "the task still runs");
    // Paging: limit 1, then the cursor.
    let p1 = get(&gw, "/v1/exports?limit=1", &t).await.json();
    assert_eq!(p1["items"].as_array().unwrap().len(), 1);
    let cursor = p1["next_cursor"].as_str().expect("a next page");
    let p2 = get(&gw, &format!("/v1/exports?limit=1&cursor={cursor}"), &t)
        .await
        .json();
    assert_eq!(p2["items"][0]["id"], second.to_string());
    assert!(p2["next_cursor"].is_null());
    for bad in ["limit=0", "limit=101", "status=ready"] {
        let g = get(&gw, &format!("/v1/exports?{bad}"), &t).await;
        assert_eq!(
            (g.status, g.code().as_str()),
            (400, "invalid_request_error"),
            "{bad}"
        );
    }

    let got = get(&gw, &format!("/v1/exports/{second}"), &t).await;
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b);
    let h = &got.headers;
    assert_eq!(h["content-type"], "application/octet-stream");
    assert_eq!(h["content-length"], b.len().to_string().as_str());
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(
        h["x-kubeclaw-export-sha256"],
        hex::encode(Sha256::digest(&b)).as_str()
    );
    assert_eq!(h["x-kubeclaw-export-path"], "UTF-8''dir%2Fb.bin");
    let reads = count(&gw.pool, "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verb = 'read' AND verdict = 'allow'", &format!("export:{second}")).await;
    assert_eq!(reads, 1);
    let (via, reason): (String, String) = sqlx::query_as(
        "SELECT via, reason FROM authz_audit WHERE resource = $1 AND principal = $2",
    )
    .bind(format!("export:{second}"))
    .bind(gw.svc)
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(via, "capability:echo");
    let detail: Value = serde_json::from_str(&reason).unwrap();
    assert_eq!(
        detail,
        json!({"anchor": {"task": gw.t1}, "owner": gw.alice})
    );
    assert!(!reason.contains("b.bin"), "no path in the audit");

    let gone = delete(&gw, &format!("/v1/exports/{first}"), &t).await;
    assert_eq!(gone.status, 204);
    assert_eq!(state_of(&gw, first).await.as_deref(), Some("erasing"));
    assert_eq!(
        delete(&gw, &format!("/v1/exports/{first}"), &t)
            .await
            .status,
        204,
        "a repeated delete"
    );
    let deletes = count(
        &gw.pool,
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verb = 'delete'",
        &format!("export:{first}"),
    )
    .await;
    assert_eq!(deletes, 1);
    assert_eq!(
        get(&gw, &format!("/v1/exports/{first}"), &t).await.status,
        404
    );
    let left = get(&gw, "/v1/exports", &t).await.json();
    assert_eq!(left["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn another_capability_another_anchor_and_bad_ids_are_the_same_404() {
    let gw = world().await;
    let mine = seed(&gw, gw.t1, "a", b"abc").await;
    let other_anchor = seed(&gw, gw.t2, "b", b"abc").await;
    let uploading = seed_state(&gw, gw.t1, "c", b"abc", false).await;
    let erasing = seed(&gw, gw.t1, "d", b"abc").await;
    assert!(run_export::mark_erasing(&gw.pool, erasing).await.unwrap());
    let t = token(&gw);
    let reference = get(&gw, &format!("/v1/exports/{}", Uuid::new_v4()), &t).await;
    assert_eq!(
        (reference.status, reference.code().as_str()),
        (404, "not_found")
    );
    assert_eq!(reference.json()["error"]["type"], "not_found_error");
    assert_eq!(
        reference.json()["error"]["message"],
        "not_found: unknown export"
    );
    let other_own = token_for(&gw, gw.other_svc, "other", gw.o1, 0);
    let other_on_t1 = token_for(&gw, gw.other_svc, "other", gw.t1, 0);
    let cases = [
        (
            other_own.as_str(),
            format!("/v1/exports/{mine}"),
            reqwest::Method::GET,
        ),
        (
            other_on_t1.as_str(),
            format!("/v1/exports/{mine}"),
            reqwest::Method::GET,
        ),
        (
            other_on_t1.as_str(),
            format!("/v1/exports/{mine}"),
            reqwest::Method::DELETE,
        ),
        (
            t.as_str(),
            format!("/v1/exports/{other_anchor}"),
            reqwest::Method::GET,
        ),
        (
            t.as_str(),
            format!("/v1/exports/{other_anchor}"),
            reqwest::Method::DELETE,
        ),
        (
            t.as_str(),
            format!("/v1/exports/{uploading}"),
            reqwest::Method::GET,
        ),
        (
            t.as_str(),
            format!("/v1/exports/{uploading}"),
            reqwest::Method::DELETE,
        ),
        (
            t.as_str(),
            format!("/v1/exports/{erasing}"),
            reqwest::Method::GET,
        ),
        (
            t.as_str(),
            "/v1/exports/not-a-uuid".to_string(),
            reqwest::Method::GET,
        ),
        (
            t.as_str(),
            "/v1/exports/not-a-uuid".to_string(),
            reqwest::Method::DELETE,
        ),
    ];
    for (tok, path, method) in cases {
        let g = send(
            &gw,
            method.clone(),
            &path,
            &[("authorization", &format!("Bearer {tok}"))],
        )
        .await;
        assert_eq!(
            (g.status, &g.body),
            (reference.status, &reference.body),
            "{method} {path}"
        );
    }
    // Nothing of another anchor or capability was changed, and the other capability's list is empty.
    assert_eq!(state_of(&gw, mine).await.as_deref(), Some("ready"));
    assert_eq!(state_of(&gw, other_anchor).await.as_deref(), Some("ready"));
    assert_eq!(state_of(&gw, uploading).await.as_deref(), Some("uploading"));
    let listed = get(&gw, "/v1/exports", &other_on_t1).await.json();
    assert_eq!(listed["items"], json!([]));
}

#[tokio::test]
async fn a_probe_is_audited_at_most_once_a_minute() {
    let gw = world().await;
    let t = token(&gw);
    for _ in 0..3 {
        assert_eq!(
            get(&gw, &format!("/v1/exports/{}", Uuid::new_v4()), &t)
                .await
                .status,
            404
        );
    }
    let rows = count(
        &gw.pool,
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'deny'",
        "export-probe:echo",
    )
    .await;
    assert_eq!(rows, 1);
    let other = token_for(&gw, gw.other_svc, "other", gw.o1, 0);
    assert_eq!(get(&gw, "/v1/exports/x", &other).await.status, 404);
    let rows = count(
        &gw.pool,
        "SELECT count(*) FROM authz_audit WHERE resource = $1",
        "export-probe:other",
    )
    .await;
    assert_eq!(rows, 1, "a bucket per capability");
}

#[tokio::test]
async fn the_audit_row_is_written_before_the_first_byte() {
    let gw = world().await;
    let id = seed(&gw, gw.t1, "a", b"secret bytes").await;
    let calls_before = gw.store.calls().len();
    sqlx::query("ALTER TABLE authz_audit ADD CONSTRAINT no_export_reads CHECK (resource NOT LIKE 'export:%') NOT VALID")
        .execute(&gw.pool)
        .await
        .unwrap();
    let g = get(&gw, &format!("/v1/exports/{id}"), &token(&gw)).await;
    assert_eq!(g.status, 500);
    assert!(!String::from_utf8_lossy(&g.body).contains("secret"));
    assert!(
        !gw.store.calls()[calls_before..].contains(&"get"),
        "{:?}",
        gw.store.calls()
    );
    // A delete is refused the same way and leaves the row.
    assert_eq!(
        delete(&gw, &format!("/v1/exports/{id}"), &token(&gw))
            .await
            .status,
        500
    );
    assert_eq!(state_of(&gw, id).await.as_deref(), Some("ready"));
}

#[tokio::test]
async fn revocation_is_read_on_every_use() {
    let gw = world().await;
    let id = seed(&gw, gw.t1, "a", b"abc").await;
    let path = format!("/v1/exports/{id}");
    let t = token(&gw);
    assert_eq!(get(&gw, &path, &t).await.status, 200);
    let set = |sql: &'static str| {
        let pool = gw.pool.clone();
        async move { sqlx::query(sql).execute(&pool).await.unwrap() }
    };
    set(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'svc:echo'"#).await;
    for p in ["/v1/exports", path.as_str()] {
        let g = get(&gw, p, &t).await;
        assert_eq!((g.status, g.code().as_str()), (401, "token_revoked"), "{p}");
        assert_eq!(g.json()["error"]["type"], "authentication_error");
    }
    set(r#"UPDATE "user" SET status = 'active', token_epoch = 1 WHERE username = 'svc:echo'"#)
        .await;
    let g = get(&gw, &path, &t).await;
    assert_eq!(g.status, 401);
    assert!(g.json()["error"]["message"]
        .as_str()
        .unwrap()
        .starts_with("token_revoked:"));
    assert_eq!(delete(&gw, &path, &t).await.status, 401);
    // A token minted at the new epoch reads again.
    let fresh = token_for(&gw, gw.svc, "echo", gw.t1, 1);
    assert_eq!(get(&gw, &path, &fresh).await.status, 200);
    // A token whose `sub` is not the capability's service principal.
    let g = get(&gw, &path, &token_for(&gw, gw.other_svc, "echo", gw.t1, 1)).await;
    assert_eq!(
        (
            g.status,
            g.json()["error"]["message"]
                .as_str()
                .unwrap()
                .split(':')
                .next()
        ),
        (401, Some("invalid_token"))
    );
    let revoked = count(
        &gw.pool,
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = 'token_revoked'",
        "export-probe:echo",
    )
    .await;
    assert!(revoked >= 2, "every revoked use is audited");
    // Re-registered without `uses.exports`: an old, otherwise valid token is refused on every route.
    set(r#"UPDATE capability_manifest SET uses = '{"tasks": true}' WHERE name = 'echo'"#).await;
    for (method, p) in [
        (reqwest::Method::GET, "/v1/exports"),
        (reqwest::Method::GET, path.as_str()),
        (reqwest::Method::DELETE, path.as_str()),
    ] {
        let g = send(
            &gw,
            method.clone(),
            p,
            &[("authorization", &format!("Bearer {fresh}"))],
        )
        .await;
        assert_eq!(
            (g.status, g.code().as_str()),
            (403, "not_declared"),
            "{method} {p}"
        );
    }
    let undeclared = count(
        &gw.pool,
        "SELECT count(*) FROM authz_audit WHERE resource = $1 AND reason = 'not_declared' AND verdict = 'deny'",
        "export-probe:echo",
    )
    .await;
    assert!(undeclared >= 1, "the refusal is audited");
    assert_eq!(
        state_of(&gw, id).await.as_deref(),
        Some("ready"),
        "the delete was refused"
    );
    set(r#"UPDATE capability_manifest SET uses = '{"tasks": true, "exports": true}' WHERE name = 'echo'"#).await;
    assert_eq!(
        get(&gw, &path, &fresh).await.status,
        200,
        "declared again, it reads again"
    );
    set("DELETE FROM capability_manifest WHERE name = 'echo'").await;
    let g = get(&gw, &path, &fresh).await;
    assert_eq!(g.status, 403);
    assert!(g.json()["error"]["message"]
        .as_str()
        .unwrap()
        .starts_with("via_unknown:"));
    assert_eq!(state_of(&gw, id).await.as_deref(), Some("ready"));
}

#[tokio::test]
async fn header_conflicts_and_bad_tokens() {
    let gw = world().await;
    let t = token(&gw);
    let other = token_for(&gw, gw.svc, "echo", gw.t2, 0);
    let both = send(
        &gw,
        reqwest::Method::GET,
        "/v1/exports",
        &[
            ("authorization", &format!("Bearer {t}")),
            ("x-kubeclaw-export-token", &other),
        ],
    )
    .await;
    assert_eq!(both.status, 400);
    assert!(both.json()["error"]["message"]
        .as_str()
        .unwrap()
        .starts_with("conflicting_credentials:"));
    let same = send(
        &gw,
        reqwest::Method::GET,
        "/v1/exports",
        &[
            ("authorization", &format!("Bearer {t}")),
            ("x-kubeclaw-export-token", &t),
        ],
    )
    .await;
    assert_eq!(same.status, 200);
    let none = send(&gw, reqwest::Method::GET, "/v1/exports", &[]).await;
    assert_eq!(none.status, 401);
    assert!(none.json()["error"]["message"]
        .as_str()
        .unwrap()
        .starts_with("no_token:"));
    // A delegation (even the capability's own service token) is not a retrieval token.
    let delegation = gw
        .ring
        .mint_delegation(
            &DelegationClaims {
                tree: None,
                cid: None,
                agent_run: None,
                guard_hops: None,
                sub: gw.svc.to_string(),
                via: "capability:echo".into(),
                mode: DelegationMode::Service,
                turn_id: None,
                channel_instance: None,
                conversation_ref: None,
                depth: 1,
                epoch: Some(0),
                task_id: None,
                scope: kubeclaw_broker::ScopeClaim::Unscoped,
            },
            Duration::from_secs(600),
        )
        .unwrap();
    for tok in [delegation.as_str(), "garbage"] {
        let g = get(&gw, "/v1/exports", tok).await;
        assert_eq!(g.status, 401);
        assert!(g.json()["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("invalid_token:"));
    }
    // Another key ring's token.
    let foreign = KeyRing::generate("k1")
        .mint_export_read(gw.svc, "echo", ExportAnchorClaim::Task(gw.t1), 0, TTL)
        .unwrap();
    assert_eq!(get(&gw, "/v1/exports", &foreign).await.status, 401);
    // The method fallback.
    assert_eq!(
        send(&gw, reqwest::Method::POST, "/v1/exports", &[])
            .await
            .status,
        405
    );
}

/// Opens a read and returns the response without reading its body.
async fn open_read(gw: &Gw, id: Uuid) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{}/v1/exports/{id}", gw.base))
        .header("x-kubeclaw-export-token", token(gw))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn reads_beyond_the_permits_are_429_with_retry_after() {
    let gw = world().await;
    let id = seed(&gw, gw.t1, "big", &bytes(32 * 1024 * 1024)).await;
    let a = open_read(&gw, id).await;
    let b = open_read(&gw, id).await;
    assert_eq!((a.status().as_u16(), b.status().as_u16()), (200, 200));
    let third = get(&gw, &format!("/v1/exports/{id}"), &token(&gw)).await;
    assert_eq!(third.status, 429);
    assert_eq!(third.headers["retry-after"], "1");
    assert_eq!(
        third.json()["error"]["message"],
        "concurrency_cap: too many export reads in flight"
    );
    // Another capability has its own two.
    let other_id = seed(&gw, gw.o1, "o", b"o").await;
    let other = token_for(&gw, gw.other_svc, "other", gw.o1, 0);
    assert_eq!(
        get(&gw, &format!("/v1/exports/{other_id}"), &other)
            .await
            .status,
        200
    );
    drop((a, b));
}

#[tokio::test]
async fn a_stalled_reader_releases_its_permit() {
    let gw = world_with(Some(Duration::from_millis(500))).await;
    let data = bytes(32 * 1024 * 1024);
    let id = seed(&gw, gw.t1, "big", &data).await;
    let a = open_read(&gw, id).await;
    let b = open_read(&gw, id).await;
    assert_eq!((a.status().as_u16(), b.status().as_u16()), (200, 200));
    assert_eq!(
        get(&gw, &format!("/v1/exports/{id}"), &token(&gw))
            .await
            .status,
        429,
        "both permits are held"
    );
    // Neither body is ever read; after the no-progress window the producers give up and release their permits.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let g = get(&gw, &format!("/v1/exports/{id}"), &token(&gw)).await;
        if g.status == 200 {
            assert_eq!(g.body.len(), data.len());
            assert!(g.body == data);
            break;
        }
        assert_eq!(g.status, 429);
        assert!(
            std::time::Instant::now() < deadline,
            "the stalled reads never released their permits"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop((a, b));
}

#[tokio::test]
async fn a_store_error_before_the_first_byte_is_502() {
    let gw = world().await;
    let id = seed(&gw, gw.t1, "a", b"abc").await;
    gw.store.fail_next("get");
    let g = get(&gw, &format!("/v1/exports/{id}"), &token(&gw)).await;
    assert_eq!(g.status, 502);
    assert_eq!(
        g.json()["error"]["message"],
        "upstream_unavailable: export storage is unavailable"
    );
    // A missing object is the same answer.
    use kubeclaw_coordinator::export::ExportStore;
    gw.store.delete(&key_of(gw.t1, id)).await.unwrap();
    assert_eq!(
        get(&gw, &format!("/v1/exports/{id}"), &token(&gw))
            .await
            .status,
        502
    );
}

#[tokio::test]
async fn an_integrity_mismatch_aborts_the_response() {
    let gw = world().await;
    let data = bytes(1024 * 1024);
    let id = seed(&gw, gw.t1, "a", &data).await;
    gw.store.corrupt(&key_of(gw.t1, id), data.len() - 5);
    let mut resp = open_read(&gw, id).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.content_length(), Some(data.len() as u64));
    let mut got = 0usize;
    let mut failed = false;
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => got += c.len(),
            Ok(None) => break,
            Err(_) => {
                failed = true;
                break;
            }
        }
    }
    assert!(failed, "the transfer ends with an error");
    assert!(
        got < data.len(),
        "the reader got {got} of {} bytes",
        data.len()
    );
    // Small objects (all held back) never deliver a byte.
    let small = seed(&gw, gw.t1, "s", b"short object").await;
    gw.store.corrupt(&key_of(gw.t1, small), 0);
    let mut resp = open_read(&gw, small).await;
    let first = resp.chunk().await;
    assert!(!matches!(first, Ok(Some(_))), "{first:?}");
}

#[tokio::test]
async fn exports_off_answers_unknown_export() {
    let gw = world_with(None).await;
    let t = token(&gw);
    for (method, path) in [
        (reqwest::Method::GET, "/v1/exports".to_string()),
        (
            reqwest::Method::GET,
            format!("/v1/exports/{}", Uuid::new_v4()),
        ),
        (
            reqwest::Method::DELETE,
            format!("/v1/exports/{}", Uuid::new_v4()),
        ),
    ] {
        let g = send(
            &gw,
            method,
            &path,
            &[("authorization", &format!("Bearer {t}"))],
        )
        .await;
        assert_eq!(g.status, 404, "{path}");
        assert_eq!(g.json()["error"]["message"], "not_found: unknown export");
    }
}

/// Ends `task` (cancelled) `ago` in the past.
async fn end_task(gw: &Gw, task: Uuid, ago_secs: i64) {
    sqlx::query("UPDATE task SET status = 'cancelled', cancelled_by = 'system:test', ended_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(task)
        .bind(ago_secs as f64)
        .execute(&gw.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn expired_rows_are_unknown_and_never_fill_a_page() {
    let gw = world().await;
    let ids = [
        seed(&gw, gw.t1, "a", b"a").await,
        seed(&gw, gw.t1, "b", b"b").await,
        seed(&gw, gw.t1, "c", b"c").await,
    ];
    let t = token(&gw);
    // Ended an hour ago: within the two-hour retention, still listed and readable, with its expiry.
    end_task(&gw, gw.t1, 3600).await;
    let p1 = get(&gw, "/v1/exports?limit=2", &t).await.json();
    assert_eq!(p1["items"].as_array().unwrap().len(), 2);
    assert!(p1["items"][0]["expires_at"].is_string(), "{p1}");
    assert!(p1["next_cursor"].is_string());
    assert_eq!(
        get(&gw, &format!("/v1/exports/{}", ids[0]), &t)
            .await
            .status,
        200
    );
    // Ended three hours ago: past retention, before the sweep. The page is empty AND the last one.
    end_task(&gw, gw.t1, 3 * 3600).await;
    let listed = get(&gw, "/v1/exports?limit=2", &t).await.json();
    assert_eq!(listed, json!({"items": [], "next_cursor": null}));
    let reference = get(&gw, &format!("/v1/exports/{}", Uuid::new_v4()), &t).await;
    assert_eq!(reference.status, 404);
    for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
        let g = send(
            &gw,
            method.clone(),
            &format!("/v1/exports/{}", ids[1]),
            &[("authorization", &format!("Bearer {t}"))],
        )
        .await;
        assert_eq!(
            (g.status, &g.body),
            (reference.status, &reference.body),
            "{method}"
        );
    }
    assert_eq!(
        state_of(&gw, ids[1]).await.as_deref(),
        Some("ready"),
        "the sweep, not the reader, takes it"
    );
}

#[tokio::test]
async fn a_tampered_cursor_is_a_bad_request() {
    let gw = world().await;
    seed(&gw, gw.t1, "a", b"a").await;
    seed(&gw, gw.t1, "b", b"b").await;
    let t = token(&gw);
    let cursor = get(&gw, "/v1/exports?limit=1", &t).await.json()["next_cursor"]
        .as_str()
        .unwrap()
        .to_string();
    let mut flipped = cursor.clone().into_bytes();
    flipped[2] = if flipped[2] == b'A' { b'B' } else { b'A' };
    let flipped = String::from_utf8(flipped).unwrap();
    for bad in [
        format!("{cursor}x"),
        flipped,
        "e30".to_string(),
        "!!!".to_string(),
        String::new(),
    ] {
        let g = get(&gw, &format!("/v1/exports?cursor={bad}"), &t).await;
        assert_eq!(g.status, 400, "{bad}");
        assert_eq!(
            g.json()["error"]["message"],
            "invalid_request_error: the cursor is not valid",
            "{bad}"
        );
    }
}

#[tokio::test]
async fn head_is_refused_without_a_read() {
    let gw = world().await;
    let id = seed(&gw, gw.t1, "a", b"abc").await;
    let calls = gw.store.calls().len();
    let g = send(
        &gw,
        reqwest::Method::HEAD,
        &format!("/v1/exports/{id}"),
        &[("authorization", &format!("Bearer {}", token(&gw)))],
    )
    .await;
    assert_eq!(g.status, 405);
    assert!(!gw.store.calls()[calls..].contains(&"get"));
    let reads = count(
        &gw.pool,
        "SELECT count(*) FROM authz_audit WHERE resource = $1",
        &format!("export:{id}"),
    )
    .await;
    assert_eq!(reads, 0, "no read audit row");
    // The permits are untouched: two GETs still go through.
    assert_eq!(
        get(&gw, &format!("/v1/exports/{id}"), &token(&gw))
            .await
            .status,
        200
    );
    assert_eq!(
        get(&gw, &format!("/v1/exports/{id}"), &token(&gw))
            .await
            .status,
        200
    );
}
