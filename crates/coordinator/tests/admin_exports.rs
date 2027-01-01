//! The user and operator export routes (docs/specs/2026-12-30-v2-run-file-export.md 8.7, 8.8) over HTTP with the in-memory bucket.
//! `alice` owns the exports; `bob` is another user; `nobody` has no grant, `reader` holds `read admin:exports`, `boss` `admin admin:exports`.
mod common;
use common::approvals_world::{seed_password, PASSWORD};
use common::{
    create_task_row, grant_role, http_login, insert_user, seed_capability_with_uses,
    seed_service_principal,
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{BoxStream, StreamExt};
use kubeclaw_broker::{ExportAnchorClaim, KeyRing};
use kubeclaw_coordinator::export::memory::MemoryStore;
use kubeclaw_coordinator::export::{
    object_key, ExportConfig, ExportStore, Exports, PartTag, StoreError,
};
use kubeclaw_coordinator::gateway::{router as gateway_router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::access_grant::ALL_SCOPES;
use kubeclaw_store::run_export::{self, Anchor, ExportCaps, NewExport, Reserved};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const PREFIX: &str = "pre";

/// A store that sits between the routes and the in-memory bucket: it delays each chunk of a read, and records how many `read` audit
/// rows of the object's export existed when GetObject was called.
struct Probe {
    inner: Arc<MemoryStore>,
    pool: PgPool,
    delay: Duration,
    audited_at_get: AtomicUsize,
}

#[async_trait]
impl ExportStore for Probe {
    async fn put(&self, key: &str, body: Bytes) -> Result<(), StoreError> {
        self.inner.put(key, body).await
    }
    async fn create_multipart(&self, key: &str) -> Result<String, StoreError> {
        self.inner.create_multipart(key).await
    }
    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        index: usize,
        body: Bytes,
    ) -> Result<PartTag, StoreError> {
        self.inner.upload_part(key, upload_id, index, body).await
    }
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<PartTag>,
    ) -> Result<(), StoreError> {
        self.inner.complete_multipart(key, upload_id, parts).await
    }
    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StoreError> {
        self.inner.abort_multipart(key, upload_id).await
    }
    async fn get(
        &self,
        key: &str,
    ) -> Result<BoxStream<'static, Result<Bytes, StoreError>>, StoreError> {
        let id = key.rsplit('/').next().unwrap_or_default();
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM authz_audit WHERE resource = $1 AND verb = 'read' AND verdict = 'allow'",
        )
        .bind(format!("export:{id}"))
        .fetch_one(&self.pool)
        .await
        .unwrap();
        self.audited_at_get.store(rows as usize, Ordering::SeqCst);
        let delay = self.delay;
        let body = self.inner.get(key).await?;
        Ok(body
            .then(move |chunk| async move {
                tokio::time::sleep(delay).await;
                chunk
            })
            .boxed())
    }
    async fn delete(&self, key: &str) -> Result<(), StoreError> {
        self.inner.delete(key).await
    }
}

struct World {
    admin: String,
    gateway: String,
    pool: PgPool,
    ring: KeyRing,
    mem: Arc<MemoryStore>,
    probe: Arc<Probe>,
    alice: Uuid,
    bob: Uuid,
    svc: Uuid,
    task: Uuid,
    sessions: std::collections::HashMap<&'static str, String>,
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

async fn world() -> World {
    world_with(
        Duration::ZERO,
        Duration::from_secs(30),
        Duration::from_secs(30),
    )
    .await
}

/// `delay` is the pause before each chunk of a read, `request_timeout` the admin listener's, `no_progress` the content routes'.
async fn world_with(delay: Duration, request_timeout: Duration, no_progress: Duration) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let mem = Arc::new(MemoryStore::new());
    let probe = Arc::new(Probe {
        inner: mem.clone(),
        pool: pool.clone(),
        delay,
        audited_at_get: AtomicUsize::new(0),
    });
    let exports = Exports::with_no_progress(config(), probe.clone(), no_progress);

    let admin_state = AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool.clone(),
        Arc::new(kubeclaw_broker::Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        ring.clone(),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )
    .with_request_timeout(request_timeout)
    .with_exports(Some(exports.clone()));
    let admin_app = admin_router(Arc::new(admin_state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, admin_app).await.unwrap() });
    let admin_addr: std::net::SocketAddr = admin.trim_start_matches("http://").parse().unwrap();

    let gw_state = Arc::new(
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
        .with_exports(Some(exports)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = format!("http://{}", listener.local_addr().unwrap());
    let gw_app = gateway_router(gw_state);
    tokio::spawn(async move { axum::serve(listener, gw_app).await.unwrap() });

    common::insert_channel(&pool, "chan-1").await;
    let alice = insert_user(&pool, "alice").await;
    let bob = insert_user(&pool, "bob").await;
    let mut sessions = std::collections::HashMap::new();
    for (name, grants) in [
        ("alice", vec![]),
        ("bob", vec![]),
        ("nobody", vec![]),
        ("reader", vec![("read", "admin:exports")]),
        ("boss", vec![("admin", "admin:exports")]),
    ] {
        let id = match name {
            "alice" => alice,
            "bob" => bob,
            other => insert_user(&pool, other).await,
        };
        seed_password(&pool, id).await;
        for (verb, resource) in grants {
            grant_role(&pool, "user", &id.0.to_string(), verb, resource).await;
        }
        sessions.insert(name, http_login(admin_addr, name, PASSWORD).await);
    }
    let svc = seed_service_principal(&pool, "echo").await.0;
    seed_capability_with_uses(
        &pool,
        "echo",
        "http://echo.test/mcp",
        serde_json::json!({"tasks": true, "exports": true}),
    )
    .await;
    let task = create_task_row(&pool, alice, "chan-1", "c1", "echo", "t1", None)
        .await
        .id
        .0;
    World {
        admin,
        gateway,
        pool,
        ring,
        mem,
        probe,
        alice: alice.0,
        bob: bob.0,
        svc,
        task,
        sessions,
        _g: g,
    }
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

/// Reserves (and, with `commit`, commits) a file of `owner` on `anchor`; the object is put in the bucket. Returns its id.
async fn seed(
    w: &World,
    owner: Uuid,
    anchor: Anchor,
    path: &str,
    data: &[u8],
    commit: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    let key = object_key(PREFIX, &anchor, id);
    let reserved = run_export::reserve(
        &w.pool,
        &NewExport {
            id,
            anchor: &anchor,
            principal: owner,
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
    w.mem.put(&key, Bytes::copy_from_slice(data)).await.unwrap();
    if commit {
        let digest: [u8; 32] = Sha256::digest(data).into();
        assert!(run_export::commit(&w.pool, id, &digest).await.unwrap());
    }
    id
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
        self.json()["code"].as_str().unwrap_or_default().to_string()
    }
}

async fn call(w: &World, method: reqwest::Method, path: &str, who: Option<&str>) -> Got {
    let mut req = reqwest::Client::new().request(method, format!("{}{path}", w.admin));
    if let Some(who) = who {
        req = req.bearer_auth(&w.sessions[who]);
    }
    let resp = req.send().await.unwrap();
    let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
    Got {
        status,
        headers,
        body: resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default(),
    }
}

async fn get(w: &World, path: &str, who: &str) -> Got {
    call(w, reqwest::Method::GET, path, Some(who)).await
}

async fn delete(w: &World, path: &str, who: &str) -> Got {
    call(w, reqwest::Method::DELETE, path, Some(who)).await
}

fn ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

async fn audit_rows(w: &World, id: Uuid, verb: &str) -> Vec<(Uuid, Option<String>)> {
    sqlx::query_as(
        "SELECT principal, via FROM authz_audit WHERE resource = $1 AND verb = $2 AND verdict = 'allow'",
    )
    .bind(format!("export:{id}"))
    .bind(verb)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_user_lists_and_reads_only_their_own() {
    let w = world().await;
    let big = bytes(300 * 1024);
    let live = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-1".into()),
        "live.bin",
        &big,
        true,
    )
    .await;
    let on_task = seed(
        &w,
        w.alice,
        Anchor::Task(w.task),
        "dir/a b.txt",
        b"hello",
        true,
    )
    .await;
    let _pending = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-2".into()),
        "p.txt",
        b"x",
        false,
    )
    .await;
    let theirs = seed(
        &w,
        w.bob,
        Anchor::Turn("turn-b".into()),
        "b.txt",
        b"bob",
        true,
    )
    .await;

    let listed = get(&w, "/v1/exports", "alice").await;
    assert_eq!(listed.status, 200, "{:?}", listed.json());
    let v = listed.json();
    assert_eq!(
        ids(&v),
        [on_task.to_string(), live.to_string()],
        "newest first, ready only, alice's only"
    );
    let item = &v["items"][1];
    assert_eq!(item["path"], "live.bin");
    assert_eq!(item["anchor"], serde_json::json!({"turn": "turn-1"}));
    assert!(item["capability"].is_null());
    assert_eq!(item["sha256"], hex::encode(Sha256::digest(&big)));
    assert_eq!(v["items"][0]["anchor"], serde_json::json!({"task": w.task}));
    assert_eq!(v["items"][0]["capability"], "echo");
    assert!(item.get("state").is_none() && item.get("principal").is_none());

    // Filters: the live turn's export, the task's, a run nobody ran, and the faults.
    let by_turn = get(&w, "/v1/exports?turn=turn-1", "alice").await.json();
    assert_eq!(ids(&by_turn), [live.to_string()]);
    let by_task = get(&w, &format!("/v1/exports?task={}", w.task), "alice")
        .await
        .json();
    assert_eq!(ids(&by_task), [on_task.to_string()]);
    let by_run = get(&w, &format!("/v1/exports?run={}", Uuid::new_v4()), "alice")
        .await
        .json();
    assert!(ids(&by_run).is_empty());
    let both = get(
        &w,
        &format!("/v1/exports?task={}&turn=turn-1", w.task),
        "alice",
    )
    .await
    .json();
    assert!(ids(&both).is_empty(), "two anchors match nothing");
    for (q, code) in [
        ("task=x", "invalid_task"),
        ("run=x", "invalid_run"),
        ("limit=0", "invalid_limit"),
        ("state=ready", "unknown_parameter"),
    ] {
        let g = get(&w, &format!("/v1/exports?{q}"), "alice").await;
        assert_eq!((g.status, g.code().as_str()), (400, code), "{q}");
    }
    let p1 = get(&w, "/v1/exports?limit=1", "alice").await.json();
    let cursor = p1["next_cursor"].as_str().expect("a next page");
    let p2 = get(&w, &format!("/v1/exports?limit=1&cursor={cursor}"), "alice")
        .await
        .json();
    assert_eq!(ids(&p2), [live.to_string()]);
    assert!(p2["next_cursor"].is_null());

    // The item and the bytes.
    let one = get(&w, &format!("/v1/exports/{live}"), "alice").await;
    assert_eq!(
        (one.status, one.json()["id"].as_str()),
        (200, Some(live.to_string().as_str()))
    );
    let bytes_got = get(&w, &format!("/v1/exports/{live}/content"), "alice").await;
    assert_eq!(bytes_got.status, 200);
    assert_eq!(bytes_got.body, big);
    let h = &bytes_got.headers;
    assert_eq!(h["content-type"], "application/octet-stream");
    assert_eq!(h["content-length"], big.len().to_string().as_str());
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(
        h["x-kubeclaw-export-sha256"],
        hex::encode(Sha256::digest(&big)).as_str()
    );
    assert_eq!(h["x-kubeclaw-export-path"], "UTF-8''live.bin");
    let reads = audit_rows(&w, live, "read").await;
    assert_eq!(reads, [(w.alice, Some("user".to_string()))]);

    // Another user's id, an uploading row and an unknown id are the one 404; nothing is audited for them.
    for id in [
        theirs.to_string(),
        _pending.to_string(),
        Uuid::new_v4().to_string(),
    ] {
        for path in [
            format!("/v1/exports/{id}"),
            format!("/v1/exports/{id}/content"),
        ] {
            let g = get(&w, &path, "alice").await;
            assert_eq!((g.status, g.code().as_str()), (404, "not_found"), "{path}");
        }
    }
    assert!(audit_rows(&w, theirs, "read").await.is_empty());
    assert_eq!(
        ids(&get(&w, "/v1/exports", "bob").await.json()),
        [theirs.to_string()]
    );

    let bad = get(&w, "/v1/exports/not-an-id/content", "alice").await;
    assert_eq!((bad.status, bad.code().as_str()), (400, "invalid_id"));
    // No credential: 401. Users have no delete, and HEAD never reads.
    assert_eq!(
        call(&w, reqwest::Method::GET, "/v1/exports", None)
            .await
            .status,
        401
    );
    let d = delete(&w, &format!("/v1/exports/{live}"), "alice").await;
    assert_eq!(d.status, 405, "{:?}", d.json());
    let head = call(
        &w,
        reqwest::Method::HEAD,
        &format!("/v1/exports/{live}/content"),
        Some("alice"),
    )
    .await;
    assert_eq!(head.status, 405);
    assert_eq!(
        audit_rows(&w, live, "read").await.len(),
        1,
        "HEAD took no permit and wrote no row"
    );
}

#[tokio::test]
async fn an_operator_needs_read_to_read_and_admin_to_delete() {
    let w = world().await;
    let ready = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-1".into()),
        "keep.txt",
        b"abc",
        true,
    )
    .await;
    let doomed = seed(
        &w,
        w.alice,
        Anchor::Task(w.task),
        "doomed.txt",
        b"gone",
        true,
    )
    .await;
    let pending = seed(
        &w,
        w.bob,
        Anchor::Turn("turn-b".into()),
        "up.txt",
        b"u",
        false,
    )
    .await;

    for path in [
        "/admin/exports".to_string(),
        format!("/admin/exports/{ready}"),
        format!("/admin/exports/{ready}/content"),
    ] {
        let g = get(&w, &path, "nobody").await;
        assert_eq!(g.status, 403, "{path}");
        assert_eq!(
            call(&w, reqwest::Method::GET, &path, None).await.status,
            401,
            "{path}"
        );
    }
    assert_eq!(
        delete(&w, &format!("/admin/exports/{doomed}"), "nobody")
            .await
            .status,
        403
    );

    // `read` lists every status with the owner, filters, reads, and cannot delete.
    let listed = get(&w, "/admin/exports", "reader").await;
    assert_eq!(listed.status, 200, "{:?}", listed.json());
    let v = listed.json();
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    let first = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == pending.to_string())
        .unwrap();
    assert_eq!(first["status"], "uploading");
    assert_eq!(first["user"]["username"], "bob");
    assert!(first.get("state").is_none() && first.get("principal").is_none());
    let only_ready = get(&w, "/admin/exports?status=ready", "reader")
        .await
        .json();
    assert_eq!(only_ready["items"].as_array().unwrap().len(), 2);
    let alices = get(&w, "/admin/exports?user=alice&capability=echo", "reader")
        .await
        .json();
    assert_eq!(ids(&alices), [doomed.to_string()]);
    assert_eq!(
        get(&w, "/admin/exports?user=ghost", "reader").await.status,
        404
    );
    assert_eq!(
        get(&w, "/admin/exports?status=state", "reader")
            .await
            .code(),
        "invalid_status"
    );
    assert_eq!(
        get(&w, "/admin/exports?task=x", "reader").await.code(),
        "invalid_task"
    );
    let one = get(&w, &format!("/admin/exports/{pending}"), "reader").await;
    assert_eq!(
        (one.status, one.json()["status"].as_str()),
        (200, Some("uploading"))
    );
    let content = get(&w, &format!("/admin/exports/{ready}/content"), "reader").await;
    assert_eq!(
        (content.status, content.body.as_slice()),
        (200, b"abc".as_slice())
    );
    assert_eq!(
        audit_rows(&w, ready, "read").await,
        [(
            common::delegated_http::uid(&w.pool, "reader").await,
            Some("admin".to_string())
        )]
    );
    let up = get(&w, &format!("/admin/exports/{pending}/content"), "reader").await;
    assert_eq!(
        (up.status, up.code().as_str()),
        (404, "not_found"),
        "ready only"
    );
    assert_eq!(
        delete(&w, &format!("/admin/exports/{doomed}"), "reader")
            .await
            .status,
        403
    );

    // `admin` deletes: 204, repeated 204, unknown 204; the row is `erasing` with its path scrubbed; audited once.
    let boss = common::delegated_http::uid(&w.pool, "boss").await;
    for _ in 0..2 {
        assert_eq!(
            delete(&w, &format!("/admin/exports/{doomed}"), "boss")
                .await
                .status,
            204
        );
    }
    assert_eq!(
        delete(&w, &format!("/admin/exports/{}", Uuid::new_v4()), "boss")
            .await
            .status,
        204
    );
    let bad = delete(&w, "/admin/exports/not-an-id", "boss").await;
    assert_eq!(
        (bad.status, bad.code().as_str()),
        (400, "invalid_id"),
        "a malformed id is the convention's 400"
    );
    let (state, path): (String, String) =
        sqlx::query_as("SELECT state, path FROM run_export WHERE id = $1")
            .bind(doomed)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((state.as_str(), path.as_str()), ("erasing", "[erased]"));
    assert_eq!(
        audit_rows(&w, doomed, "delete").await,
        [(boss, Some("admin".to_string()))]
    );
    let erasing = get(&w, "/admin/exports?status=erasing", "reader")
        .await
        .json();
    assert_eq!(ids(&erasing), [doomed.to_string()]);
    let gone = get(&w, &format!("/admin/exports/{doomed}/content"), "reader").await;
    assert_eq!(gone.status, 404);
}

#[tokio::test]
async fn content_routes_stream_outside_the_request_timeout() {
    // The request timeout also covers the logins `world_with` makes (password hashing): it is long enough for them on a loaded
    // runner, and the five delayed chunks (5 x 2 s) still outlast it.
    let w = world_with(
        Duration::from_secs(2),
        Duration::from_secs(8),
        Duration::from_secs(30),
    )
    .await;
    let data = bytes(5 * 64 * 1024);
    let id = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-1".into()),
        "slow.bin",
        &data,
        true,
    )
    .await;
    // The same request-timeout window times out an ordinary route that is slow; the content routes are exempt.
    for (path, who) in [
        (format!("/v1/exports/{id}/content"), "alice"),
        (format!("/admin/exports/{id}/content"), "reader"),
    ] {
        let started = Instant::now();
        let got = get(&w, &path, who).await;
        assert_eq!(got.status, 200, "{path}");
        assert_eq!(got.body, data, "{path}");
        assert!(
            started.elapsed() > Duration::from_secs(8),
            "{path} took {:?}",
            started.elapsed()
        );
    }
}

#[tokio::test]
async fn delegated_routes_expose_no_exports() {
    let w = world().await;
    assert!(
        !kubeclaw_coordinator::admin::route_table()
            .iter()
            .any(|r| r.path.starts_with("/v1/delegated/") && r.path.contains("export")),
        "delegated access has no export route"
    );
    let id = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-1".into()),
        "a.txt",
        b"secret",
        true,
    )
    .await;
    common::delegated_http::grant(&w.pool, "bob", "alice", &ALL_SCOPES, "alice").await;
    for path in [
        format!("/v1/exports/{id}"),
        format!("/v1/exports/{id}/content"),
    ] {
        let g = get(&w, &path, "bob").await;
        assert_eq!((g.status, g.code().as_str()), (404, "not_found"), "{path}");
    }
    assert!(get(&w, "/v1/exports", "bob").await.json()["items"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn the_read_audit_row_precedes_the_bytes() {
    let w = world().await;
    let id = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-1".into()),
        "a.txt",
        b"hello",
        true,
    )
    .await;
    for (path, who, expect) in [
        (format!("/v1/exports/{id}/content"), "alice", 1),
        (format!("/admin/exports/{id}/content"), "reader", 2),
    ] {
        let got = get(&w, &path, who).await;
        assert_eq!(got.status, 200);
        assert_eq!(
            w.probe.audited_at_get.load(Ordering::SeqCst),
            expect,
            "the allow row existed when the bucket was asked for the object ({path})"
        );
    }
}

#[tokio::test]
async fn a_deleted_export_is_404_for_user_and_capability_at_once() {
    let w = world().await;
    let id = seed(&w, w.alice, Anchor::Task(w.task), "r.txt", b"report", true).await;
    let token = w
        .ring
        .mint_export_read(
            w.svc,
            "echo",
            ExportAnchorClaim::Task(w.task),
            0,
            Duration::from_secs(3600),
        )
        .unwrap();
    let cap = |method: reqwest::Method| {
        let url = format!("{}/v1/exports/{id}", w.gateway);
        let token = token.clone();
        async move {
            reqwest::Client::new()
                .request(method, url)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(cap(reqwest::Method::GET).await, 200);
    assert_eq!(
        get(&w, &format!("/v1/exports/{id}/content"), "alice")
            .await
            .status,
        200
    );
    assert_eq!(
        delete(&w, &format!("/admin/exports/{id}"), "boss")
            .await
            .status,
        204
    );
    assert_eq!(
        cap(reqwest::Method::GET).await,
        404,
        "the capability finds nothing"
    );
    for path in [
        format!("/v1/exports/{id}"),
        format!("/v1/exports/{id}/content"),
    ] {
        assert_eq!(get(&w, &path, "alice").await.status, 404, "{path}");
    }
    assert!(get(&w, "/v1/exports", "alice").await.json()["items"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn one_person_holds_two_read_slots_across_the_user_and_admin_routes() {
    let w = world_with(
        Duration::ZERO,
        Duration::from_secs(30),
        Duration::from_secs(30),
    )
    .await;
    // `reader` owns an export and may also read every export as an operator.
    let reader = common::delegated_http::uid(&w.pool, "reader").await;
    // Larger than the loopback socket buffers (several MiB): a held response must not be able to finish into the buffers and release
    // its read slot before the next request arrives.
    let big = bytes(32 * 1024 * 1024);
    let id = seed(
        &w,
        reader,
        Anchor::Turn("turn-r".into()),
        "big.bin",
        &big,
        true,
    )
    .await;
    let mine = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-a".into()),
        "big.bin",
        &big,
        true,
    )
    .await;
    let client = reqwest::Client::new();
    let mut held = Vec::new();
    for path in [
        format!("/v1/exports/{id}/content"),
        format!("/admin/exports/{id}/content"),
    ] {
        let r = client
            .get(format!("{}{path}", w.admin))
            .bearer_auth(&w.sessions["reader"])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        held.push(r);
    }
    for path in [
        format!("/admin/exports/{id}/content"),
        format!("/v1/exports/{id}/content"),
    ] {
        let third = get(&w, &path, "reader").await;
        assert_eq!(
            (third.status, third.code().as_str()),
            (429, "rate_limited"),
            "{path}"
        );
    }
    // Another person is not held up by them.
    assert_eq!(
        get(&w, &format!("/v1/exports/{mine}/content"), "alice")
            .await
            .status,
        200
    );
    drop(held);
}

#[tokio::test]
async fn a_third_read_is_429_and_a_store_failure_is_502() {
    let w = world_with(
        Duration::ZERO,
        Duration::from_secs(30),
        Duration::from_secs(30),
    )
    .await;
    // Larger than the loopback socket buffers (several MiB): a held response must not be able to finish into the buffers and release
    // its read slot before the next request arrives.
    let big = bytes(32 * 1024 * 1024);
    let id = seed(
        &w,
        w.alice,
        Anchor::Turn("turn-1".into()),
        "big.bin",
        &big,
        true,
    )
    .await;
    let path = format!("/v1/exports/{id}/content");
    // Two reads that are opened and not read hold their permits (the producer blocks on its full channel).
    let client = reqwest::Client::new();
    let mut held = Vec::new();
    for _ in 0..2 {
        let r = client
            .get(format!("{}{path}", w.admin))
            .bearer_auth(&w.sessions["alice"])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        held.push(r);
    }
    let third = get(&w, &path, "alice").await;
    assert_eq!((third.status, third.code().as_str()), (429, "rate_limited"));
    assert_eq!(third.headers["retry-after"], "1");
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.mem.fail_next("get");
    let failed = get(&w, &path, "alice").await;
    assert_eq!(
        (failed.status, failed.code().as_str()),
        (502, "bad_gateway")
    );
    assert_eq!(
        get(&w, &path, "alice").await.status,
        200,
        "the permit of the failed read was released"
    );
}
