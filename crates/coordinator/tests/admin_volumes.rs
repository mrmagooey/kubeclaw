//! Integration tests for the volume admin routes and the `volumes` rules of tool and sandbox manifests
//! (crates/coordinator/src/admin/volume_routes.rs; docs/specs/2026-11-26-v2-managed-volumes.md V3, V4, V14, V16): a real admin REST server
//! and a real Postgres. Fixture helpers are copied from `tests/admin_sandboxes.rs`.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user");
    PrincipalId(id)
}

async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

fn catalog_with(ids: &[&str]) -> Catalog {
    Catalog {
        entries: ids
            .iter()
            .map(|id| CatalogEntry {
                requests: None,
                websocket: false,
                id: id.to_string(),
                destination: Destination::Host {
                    host: "example.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            })
            .collect(),
    }
}

/// A runner that only answers `volume_claim_info` (the claims the test registered); every other method is the trait default.
struct ClaimRunner {
    claims: std::collections::HashMap<String, kubeclaw_coordinator::jobs::ClaimInfo>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::jobs::JobRunner for ClaimRunner {
    async fn run(
        &self,
        _tool: &kubeclaw_coordinator::jobs::ToolManifestRow,
        _inv: &kubeclaw_coordinator::jobs::ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[kubeclaw_coordinator::jobs::WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
    ) -> anyhow::Result<kubeclaw_coordinator::jobs::JobResult> {
        anyhow::bail!("not used")
    }

    async fn volume_claim_info(
        &self,
        name: &str,
    ) -> anyhow::Result<Option<kubeclaw_coordinator::jobs::ClaimInfo>> {
        Ok(self.claims.get(name).cloned())
    }
}

async fn spawn(
    pool: PgPool,
    jobs: Option<Arc<dyn kubeclaw_coordinator::jobs::JobRunner>>,
) -> std::net::SocketAddr {
    let mut state = AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog_with(&[])),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )
    .with_volume_max_mib(2048);
    if let Some(j) = jobs {
        state = state.with_jobs(j);
    }
    let app = admin_router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn image() -> String {
    format!("ghcr.io/kubeclaw/box@sha256:{REAL_DIGEST}")
}

fn tool_json(name: &str, volumes: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "name": name, "image": image(), "description": "a tool", "args_json_schema": {"type": "object"},
        "credentials": [], "timeout_seconds": 30, "needs_workspace": false, "volumes": volumes
    })
}

fn box_json(name: &str, volumes: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "name": name, "image": image(), "description": "a box",
        "commands": {"mode": "allowlist", "allow": ["/bin/cat"]}, "volumes": volumes
    })
}

fn claim(modes: &[&str], labels: &[(&str, &str)]) -> kubeclaw_coordinator::jobs::ClaimInfo {
    kubeclaw_coordinator::jobs::ClaimInfo {
        access_modes: modes.iter().map(|s| s.to_string()).collect(),
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

struct Fixture {
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    /// `admin:volumes`, `admin:tools`, `admin:sandboxes` (all admin).
    token: String,
    /// `admin:tools` and `admin:sandboxes` only.
    tools_token: String,
    /// read `admin:volumes` only.
    reader_token: String,
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
}

impl Fixture {
    async fn new() -> Self {
        let mut claims = std::collections::HashMap::new();
        claims.insert("shared-ref".to_string(), claim(&["ReadOnlyMany"], &[]));
        claims.insert(
            "shared-rwx".to_string(),
            claim(&["ReadWriteMany", "ReadWriteOnce"], &[("app", "x")]),
        );
        claims.insert("rwo-only".to_string(), claim(&["ReadWriteOnce"], &[]));
        claims.insert(
            "ours".to_string(),
            claim(&["ReadWriteMany"], &[("kubeclaw.io/volume", "true")]),
        );
        Self::with(Some(Arc::new(ClaimRunner { claims }))).await
    }

    async fn with(jobs: Option<Arc<dyn kubeclaw_coordinator::jobs::JobRunner>>) -> Self {
        let (pool, guard) = test_pool().await;
        let admin = seed_local_user(&pool, "admin", "admin password 123").await;
        for r in ["admin:volumes", "admin:tools", "admin:sandboxes"] {
            grant(&pool, &admin, "admin", r).await;
        }
        let tools = seed_local_user(&pool, "tools", "tools password 123").await;
        for r in ["admin:tools", "admin:sandboxes"] {
            grant(&pool, &tools, "admin", r).await;
        }
        let reader = seed_local_user(&pool, "reader", "reader password 123").await;
        grant(&pool, &reader, "read", "admin:volumes").await;
        let addr = spawn(pool.clone(), jobs).await;
        let client = reqwest::Client::new();
        let token = login(&client, addr, "admin", "admin password 123").await;
        let tools_token = login(&client, addr, "tools", "tools password 123").await;
        let reader_token = login(&client, addr, "reader", "reader password 123").await;
        Self {
            addr,
            client,
            token,
            tools_token,
            reader_token,
            pool,
            _guard: guard,
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        token: &str,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        let mut r = self
            .client
            .request(method, format!("http://{}{path}", self.addr))
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.json(b);
        }
        let r = r.send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or_default())
    }

    async fn put_class(&self, name: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
        self.send(
            reqwest::Method::PUT,
            &self.token,
            &format!("/admin/volumes/{name}"),
            Some(body),
        )
        .await
    }

    async fn get(&self, path: &str) -> (u16, serde_json::Value) {
        self.send(reqwest::Method::GET, &self.token, path, None)
            .await
    }

    async fn delete(&self, path: &str) -> (u16, serde_json::Value) {
        self.send(reqwest::Method::DELETE, &self.token, path, None)
            .await
    }

    async fn put_tool(&self, token: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
        let name = body["name"].as_str().unwrap().to_string();
        self.send(
            reqwest::Method::PUT,
            token,
            &format!("/admin/registry/tools/{name}"),
            Some(body),
        )
        .await
    }

    async fn put_box(&self, token: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
        let name = body["name"].as_str().unwrap().to_string();
        self.send(
            reqwest::Method::PUT,
            token,
            &format!("/admin/sandboxes/{name}"),
            Some(body),
        )
        .await
    }

    async fn seed_classes(&self) {
        for (n, b) in [
            (
                "scratch",
                serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256}),
            ),
            (
                "notes",
                serde_json::json!({"name": "notes", "scope": "conversation", "size_mib": 64}),
            ),
            (
                "ref",
                serde_json::json!({"name": "ref", "scope": "deployment", "claim": "shared-ref"}),
            ),
        ] {
            let (s, v) = self.put_class(n, &b).await;
            assert_eq!(s, 201, "{v}");
        }
    }
}

#[tokio::test]
async fn class_put_get_list_delete_round_trip() {
    let f = Fixture::new().await;
    let (s, v) = f.put_class("scratch", &serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256, "description": "d"})).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["idle_days"], 30, "the default");
    assert_eq!(v["size_mib"], 256);
    assert!(v.get("claim").is_none() && v.get("storage_class").is_none());
    let (s, v) = f.put_class("scratch", &serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256, "idle_days": 5})).await;
    assert_eq!((s, v["idle_days"].as_u64()), (200, Some(5)), "{v}");
    let (s, v) = f
        .put_class(
            "ref",
            &serde_json::json!({"name": "ref", "scope": "deployment", "claim": "shared-ref"}),
        )
        .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["claim"], "shared-ref");
    assert!(v.get("size_mib").is_none());

    let (s, got) = f.get("/admin/volumes/scratch").await;
    assert_eq!((s, got["scope"].as_str()), (200, Some("principal")));
    let (s, list) = f.get("/admin/volumes").await;
    assert_eq!(s, 200);
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["ref", "scratch"]);

    assert_eq!(f.delete("/admin/volumes/scratch").await.0, 204);
    assert_eq!(f.get("/admin/volumes/scratch").await.0, 404);
    // The repeat of a delete is 204.
    assert_eq!(f.delete("/admin/volumes/scratch").await.0, 204);
}

#[tokio::test]
async fn class_validation_refusals() {
    let f = Fixture::new().await;
    let refused = |body: serde_json::Value, field: &'static str| {
        let f = &f;
        async move {
            let name = body["name"].as_str().unwrap_or("x").to_string();
            let (s, v) = f.put_class(&name, &body).await;
            assert_eq!(s, 400, "{body}: {v}");
            assert_eq!(v["code"], "invalid_volume", "{v}");
            assert_eq!(v["field"], field, "{body}: {v}");
        }
    };
    refused(
        serde_json::json!({"name": "Bad", "scope": "principal", "size_mib": 256}),
        "name",
    )
    .await;
    refused(
        serde_json::json!({"name": "s", "scope": "tool", "size_mib": 256}),
        "scope",
    )
    .await;
    refused(
        serde_json::json!({"name": "s", "scope": "principal"}),
        "size_mib",
    )
    .await;
    refused(
        serde_json::json!({"name": "s", "scope": "principal", "size_mib": 63}),
        "size_mib",
    )
    .await;
    refused(
        serde_json::json!({"name": "s", "scope": "principal", "size_mib": 2049}),
        "size_mib",
    )
    .await; // ceiling 2048
    refused(
        serde_json::json!({"name": "s", "scope": "principal", "size_mib": 256, "idle_days": 366}),
        "idle_days",
    )
    .await;
    refused(
        serde_json::json!({"name": "s", "scope": "principal", "size_mib": 256, "claim": "c"}),
        "claim",
    )
    .await;
    refused(
        serde_json::json!({"name": "s", "scope": "deployment"}),
        "claim",
    )
    .await;
    refused(serde_json::json!({"name": "s", "scope": "deployment", "claim": "shared-ref", "size_mib": 64}), "size_mib").await;
    refused(
        serde_json::json!({"name": "s", "scope": "deployment", "claim": "kc-vol-abcdef012345"}),
        "claim",
    )
    .await;
    let (s, v) = f
        .put_class(
            "other",
            &serde_json::json!({"name": "s", "scope": "principal", "size_mib": 256}),
        )
        .await;
    assert_eq!(
        (s, v["field"].as_str()),
        (400, Some("name")),
        "URL name mismatch: {v}"
    );
    let (s, v) = f
        .put_class(
            "s",
            &serde_json::json!({"name": "s", "scope": "principal", "size_mib": 256, "bogus": 1}),
        )
        .await;
    assert_eq!(s, 400, "{v}");
    assert_eq!(
        f.get("/admin/volumes").await.1["items"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "refusals store nothing"
    );
}

#[tokio::test]
async fn deployment_claims_are_checked_against_the_cluster() {
    let f = Fixture::new().await;
    let dep =
        |claim: &str| serde_json::json!({"name": "ref", "scope": "deployment", "claim": claim});
    let (s, v) = f.put_class("ref", &dep("missing")).await;
    assert_eq!(
        (s, v["field"].as_str()),
        (400, Some("claim")),
        "a missing claim is a 400: {v}"
    );
    assert!(v["message"].as_str().unwrap().contains("names no PersistentVolumeClaim"), "{v}");
    let (s, v) = f.put_class("ref", &dep("rwo-only")).await;
    assert_eq!((s, v["field"].as_str()), (400, Some("claim")), "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("ReadWriteOnce"),
        "{v}"
    );
    let (s, v) = f.put_class("ref", &dep("ours")).await;
    assert_eq!(
        (s, v["field"].as_str()),
        (400, Some("claim")),
        "a labelled coordinator PVC: {v}"
    );
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("kubeclaw.io/volume"),
        "{v}"
    );
    assert_eq!(f.put_class("ref", &dep("shared-ref")).await.0, 201);
    assert_eq!(
        f.put_class(
            "ref2",
            &serde_json::json!({"name": "ref2", "scope": "deployment", "claim": "shared-rwx"})
        )
        .await
        .0,
        201,
        "RWX with other modes and labels"
    );
    // principal classes never touch the cluster
    assert_eq!(
        f.put_class(
            "s",
            &serde_json::json!({"name": "s", "scope": "principal", "size_mib": 64})
        )
        .await
        .0,
        201
    );
}

#[tokio::test]
async fn a_deployment_class_without_a_runner_is_a_503_and_other_classes_still_work() {
    let f = Fixture::with(None).await;
    let (s, v) = f
        .put_class(
            "ref",
            &serde_json::json!({"name": "ref", "scope": "deployment", "claim": "shared-ref"}),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str(), v["field"].as_str()),
        (503, Some("volumes_unavailable"), Some("claim")),
        "{v}"
    );
    assert_eq!(f.get("/admin/volumes/ref").await.0, 404);
    // the default runner method refuses too
    struct Plain;
    #[async_trait::async_trait]
    impl kubeclaw_coordinator::jobs::JobRunner for Plain {
        async fn run(
            &self,
            _: &kubeclaw_coordinator::jobs::ToolManifestRow,
            _: &kubeclaw_coordinator::jobs::ToolInvocation,
            _: &PrincipalId,
            _: &[kubeclaw_coordinator::jobs::WorkspaceAttachment],
            _: Option<&str>,
            _: Option<&str>,
        ) -> anyhow::Result<kubeclaw_coordinator::jobs::JobResult> {
            anyhow::bail!("unused")
        }
    }
    let f = Fixture::with(Some(Arc::new(Plain))).await;
    let (s, v) = f
        .put_class(
            "ref",
            &serde_json::json!({"name": "ref", "scope": "deployment", "claim": "shared-ref"}),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str()),
        (503, Some("volumes_unavailable")),
        "{v}"
    );
    assert_eq!(
        f.put_class(
            "s",
            &serde_json::json!({"name": "s", "scope": "principal", "size_mib": 64})
        )
        .await
        .0,
        201
    );
}

#[tokio::test]
async fn permissions_read_for_gets_admin_for_writes_and_the_resource_is_canonical() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let r = &f.reader_token;
    for path in [
        "/admin/volumes",
        "/admin/volumes/scratch",
        "/admin/volumes/scratch/instances",
    ] {
        assert_eq!(
            f.send(reqwest::Method::GET, r, path, None).await.0,
            200,
            "{path}"
        );
        assert_eq!(
            f.send(reqwest::Method::GET, &f.tools_token, path, None)
                .await
                .0,
            403,
            "{path}: no admin:volumes"
        );
    }
    let v = serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256});
    let (s, e) = f
        .send(reqwest::Method::PUT, r, "/admin/volumes/scratch", Some(&v))
        .await;
    assert_eq!(
        (
            s,
            e["required_permission"].as_str(),
            e["required_verb"].as_str()
        ),
        (403, Some("admin:volumes"), Some("admin")),
        "{e}"
    );
    assert_eq!(
        f.send(reqwest::Method::DELETE, r, "/admin/volumes/scratch", None)
            .await
            .0,
        403
    );
    assert_eq!(
        f.send(
            reqwest::Method::DELETE,
            r,
            "/admin/volumes/scratch/instances",
            None
        )
        .await
        .0,
        403
    );
    let id = Uuid::new_v4();
    assert_eq!(
        f.send(
            reqwest::Method::DELETE,
            r,
            &format!("/admin/volumes/scratch/instances/{id}"),
            None
        )
        .await
        .0,
        403
    );
}

async fn insert_user_and_instance(
    f: &Fixture,
    class: &str,
    state: &str,
    conversation: Option<Uuid>,
) -> (Uuid, Uuid) {
    let user = seed_local_user(&f.pool, &format!("u-{}", Uuid::new_v4()), "pw pw pw pw 123")
        .await
        .0;
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, pvc_name, size_mib, state) \
         VALUES ($1, $2, CASE WHEN $3::uuid IS NULL THEN 'principal' ELSE 'conversation' END, $4, $3, $5, 64, $6)",
    )
    .bind(id)
    .bind(class)
    .bind(conversation)
    .bind(user)
    .bind(kubeclaw_store::volume::pvc_name(id))
    .bind(state)
    .execute(&f.pool)
    .await
    .unwrap();
    (user, id)
}

#[tokio::test]
async fn instances_list_and_operator_erase() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    assert_eq!(f.get("/admin/volumes/nope/instances").await.0, 404);
    let (u1, a) = insert_user_and_instance(&f, "scratch", "ready", None).await;
    let (_u2, b) = insert_user_and_instance(&f, "scratch", "busy", None).await;
    let (_u3, c) = insert_user_and_instance(&f, "scratch", "erasing", None).await;
    let (s, list) = f.get("/admin/volumes/scratch/instances").await;
    assert_eq!(s, 200, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let first = items.iter().find(|i| i["id"] == a.to_string()).unwrap();
    assert_eq!(first["user"]["id"], u1.to_string());
    assert_eq!(first["pvc_name"], kubeclaw_store::volume::pvc_name(a));
    assert_eq!(
        (first["status"].as_str(), first["size_mib"].as_u64()),
        (Some("ready"), Some(64))
    );
    assert!(first.get("last_used_at").is_some() && first["conversation_id"].is_null());

    // one instance; a stranger's id or another class's id is 404; a bad id is 400
    assert_eq!(
        f.delete(&format!("/admin/volumes/scratch/instances/{a}"))
            .await
            .0,
        204
    );
    assert_eq!(
        f.delete(&format!("/admin/volumes/scratch/instances/{a}"))
            .await
            .0,
        204,
        "idempotent"
    );
    assert_eq!(
        f.delete(&format!("/admin/volumes/notes/instances/{b}"))
            .await
            .0,
        204,
        "wrong class: no such instance under that class, so the delete is the repeat of a delete (nothing is touched)"
    );
    assert_eq!(
        f.delete(&format!(
            "/admin/volumes/scratch/instances/{}",
            Uuid::new_v4()
        ))
        .await
        .0,
        204
    );
    assert_eq!(
        f.delete("/admin/volumes/scratch/instances/not-a-uuid")
            .await
            .0,
        400
    );
    let state_of = |id: Uuid| {
        let pool = f.pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT state, stop_reason FROM managed_volume WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        state_of(a).await,
        ("erasing".to_string(), Some("operator".to_string()))
    );
    assert_eq!(state_of(b).await.0, "busy");

    // all of them
    let (s, v) = f.delete("/admin/volumes/scratch/instances").await;
    // 204: the count of the old answer is read from the instances that now erase.
    assert_eq!((s, v), (204, serde_json::Value::Null));
    assert_eq!(
        state_of(b).await,
        ("erasing".to_string(), Some("operator".to_string()))
    );
    assert_eq!(state_of(c).await.0, "erasing");
    assert_eq!(f.delete("/admin/volumes/nope/instances").await.0, 404);
}

#[tokio::test]
async fn immutable_fields_and_delete_conflicts() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let (_, id) = insert_user_and_instance(&f, "scratch", "ready", None).await;
    let (s, v) = f
        .put_class(
            "scratch",
            &serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 512}),
        )
        .await;
    assert_eq!(
        (s, v["code"].as_str(), v["field"].as_str()),
        (409, Some("volume_immutable"), Some("size_mib")),
        "{v}"
    );
    let (s, v) = f.put_class("scratch", &serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256, "storage_class": "fast"})).await;
    assert_eq!(
        (s, v["field"].as_str()),
        (409, Some("storage_class")),
        "{v}"
    );
    let (s, v) = f.put_class("scratch", &serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256, "idle_days": 9, "description": "x"})).await;
    assert_eq!(
        (s, v["idle_days"].as_u64()),
        (200, Some(9)),
        "idle_days and description may change: {v}"
    );
    let (s, v) = f.delete("/admin/volumes/scratch").await;
    assert_eq!(
        (s, v["code"].as_str()),
        (409, Some("volume_has_instances")),
        "{v}"
    );
    f.delete(&format!("/admin/volumes/scratch/instances/{id}"))
        .await;
    let (s, v) = f.delete("/admin/volumes/scratch").await;
    assert_eq!(
        (s, v["code"].as_str()),
        (409, Some("volume_has_instances")),
        "an erasing row still has its PVC: {v}"
    );
    sqlx::query("DELETE FROM managed_volume")
        .execute(&f.pool)
        .await
        .unwrap();

    // referenced by a manifest
    assert_eq!(
        f.put_tool(
            &f.token,
            &tool_json(
                "t1",
                serde_json::json!([{"class": "scratch", "path": "/data"}])
            )
        )
        .await
        .0,
        201
    );
    let (s, v) = f.delete("/admin/volumes/scratch").await;
    assert_eq!((s, v["code"].as_str()), (409, Some("volume_in_use")), "{v}");
    assert!(v["message"].as_str().unwrap().contains("tool:t1"), "{v}");
    assert_eq!(
        f.send(
            reqwest::Method::DELETE,
            &f.token,
            "/admin/registry/tools/t1",
            None
        )
        .await
        .0,
        204
    );
    assert_eq!(
        f.put_box(
            &f.token,
            &box_json(
                "b1",
                serde_json::json!([{"class": "scratch", "path": "/work"}])
            )
        )
        .await
        .0,
        201
    );
    let (s, v) = f.delete("/admin/volumes/scratch").await;
    assert_eq!(s, 409, "{v}");
    assert!(v["message"].as_str().unwrap().contains("sandbox:b1"), "{v}");
    assert_eq!(
        f.send(
            reqwest::Method::DELETE,
            &f.token,
            "/admin/sandboxes/b1",
            None
        )
        .await
        .0,
        204
    );
    assert_eq!(f.delete("/admin/volumes/scratch").await.0, 204);
}

// ---------- tool manifests ----------

#[tokio::test]
async fn tool_volume_rules() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let ok = serde_json::json!([{"class": "scratch", "path": "/data"}, {"class": "notes", "path": "/notes", "read_only": true}, {"class": "ref", "path": "/ref"}]);
    let (s, v) = f.put_tool(&f.token, &tool_json("t", ok)).await;
    assert_eq!(s, 201, "{v}");
    let vols = v["volumes"].as_array().unwrap();
    assert_eq!(
        vols[2]["read_only"], true,
        "a deployment class is stored read-only: {v}"
    );
    assert!(vols[0].get("read_only").is_none());
    let (_, got) = f
        .send(
            reqwest::Method::GET,
            &f.token,
            "/admin/registry/tools/t",
            None,
        )
        .await;
    assert_eq!(got["volumes"], v["volumes"], "GET returns the stored list");
    // a tool without volumes does not serialise the member
    let (_, plain) = f
        .put_tool(&f.token, &tool_json("p", serde_json::json!([])))
        .await;
    assert!(plain.get("volumes").is_none(), "{plain}");

    let refused = |volumes: serde_json::Value, needle: &'static str| {
        let f = &f;
        async move {
            let (s, v) = f.put_tool(&f.token, &tool_json("r", volumes.clone())).await;
            assert_eq!(s, 400, "{volumes}: {v}");
            assert_eq!(v["code"], "invalid_volume", "{volumes}: {v}");
            assert!(v["field"].as_str().is_some(), "a field is named: {v}");
            let msg = v["message"].as_str().unwrap_or_default().to_string()
                + v["field"].as_str().unwrap_or_default();
            assert!(
                msg.contains(needle),
                "{volumes}: {msg:?} should contain {needle:?}"
            );
            assert_eq!(
                f.send(
                    reqwest::Method::GET,
                    &f.token,
                    "/admin/registry/tools/r",
                    None
                )
                .await
                .0,
                404,
                "a refused PUT stores nothing"
            );
        }
    };
    for bad in [
        "/",
        "data",
        "/tmp",
        "/tmp/x",
        "/dev/shm",
        "/.kubeclaw",
        "/.kubeclaw/exec",
        "/var/run/kubeclaw/token",
        "/workspace",
        "/workspace/t1",
        "/work",
        "/work/x",
        "/a/../b",
        "/a//b",
        "/d/",
        "/var",
        "/var/run",
        "/run",
    ] {
        refused(
            serde_json::json!([{"class": "scratch", "path": bad}]),
            "volumes[0].path",
        )
        .await;
    }
    refused(
        serde_json::json!([{"class": "nope", "path": "/x"}]),
        "is not registered",
    )
    .await;
    refused(
        serde_json::json!([{"class": "scratch", "path": "/x"}, {"class": "scratch", "path": "/y"}]),
        "listed twice",
    )
    .await;
    refused(
        serde_json::json!([{"class": "scratch", "path": "/x"}, {"class": "notes", "path": "/x"}]),
        "listed twice",
    )
    .await;
    refused(
        serde_json::json!([{"class": "ref", "path": "/x", "read_only": false}]),
        "read-only",
    )
    .await;
    let five: Vec<serde_json::Value> = (0..5)
        .map(|i| serde_json::json!({"class": "scratch", "path": format!("/p{i}")}))
        .collect();
    let (s, _) = f
        .put_tool(&f.token, &tool_json("r", serde_json::Value::Array(five)))
        .await;
    assert_eq!(s, 400, "at most 4");
}

#[tokio::test]
async fn background_and_parallel_safe_tools_refuse_writable_volumes() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let vols = serde_json::json!([{"class": "scratch", "path": "/data"}]);
    let mut bg = tool_json("bg", vols.clone());
    bg["background"] = serde_json::json!({"deadline_seconds": 600});
    let (s, v) = f.put_tool(&f.token, &bg).await;
    assert_eq!(s, 400, "{v}");
    assert!(v["message"].as_str().unwrap().contains("background"), "{v}");
    let mut ps = tool_json("ps", vols);
    ps["parallel_safe"] = true.into();
    let (s, v) = f.put_tool(&f.token, &ps).await;
    assert_eq!(s, 400, "{v}");
    assert!(
        v["message"].as_str().unwrap().contains("parallel_safe"),
        "{v}"
    );
    // read-only and deployment volumes are fine in a parallel_safe tool
    ps["volumes"] = serde_json::json!([{"class": "scratch", "path": "/data", "read_only": true}, {"class": "ref", "path": "/ref"}]);
    assert_eq!(f.put_tool(&f.token, &ps).await.0, 201);
    // a background tool without volumes is unaffected
    let mut bg2 = tool_json("bg2", serde_json::json!([]));
    bg2["background"] = serde_json::json!({"deadline_seconds": 600});
    assert_eq!(f.put_tool(&f.token, &bg2).await.0, 201);
}

#[tokio::test]
async fn naming_a_new_class_needs_admin_volumes_but_keeping_or_removing_does_not() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let one = serde_json::json!([{"class": "scratch", "path": "/data"}]);
    // tools-only admin: cannot register a manifest naming a class
    let (s, v) = f
        .put_tool(&f.tools_token, &tool_json("t", one.clone()))
        .await;
    assert_eq!(
        (
            s,
            v["required_permission"].as_str(),
            v["required_verb"].as_str()
        ),
        (403, Some("admin:volumes"), Some("admin")),
        "{v}"
    );
    assert_eq!(
        f.send(
            reqwest::Method::GET,
            &f.token,
            "/admin/registry/tools/t",
            None
        )
        .await
        .0,
        404,
        "nothing stored"
    );
    // the full admin registers it
    assert_eq!(
        f.put_tool(&f.token, &tool_json("t", one.clone())).await.0,
        201
    );
    // the tools-only admin may change anything else and keep the entry as it is ...
    let mut changed = tool_json("t", one.clone());
    changed["description"] = "new text".into();
    let (s, v) = f.put_tool(&f.tools_token, &changed).await;
    assert_eq!(s, 200, "{v}");
    // ... may tighten it to read-only ...
    let ro = serde_json::json!([{"class": "scratch", "path": "/data", "read_only": true}]);
    assert_eq!(f.put_tool(&f.tools_token, &tool_json("t", ro)).await.0, 200);
    // ... but not move the path or make it writable again
    let moved = serde_json::json!([{"class": "scratch", "path": "/elsewhere", "read_only": true}]);
    assert_eq!(f.put_tool(&f.tools_token, &tool_json("t", moved)).await.0, 403, "a changed path needs admin:volumes");
    assert_eq!(f.put_tool(&f.tools_token, &tool_json("t", one.clone())).await.0, 403, "read_only true -> writable needs admin:volumes");
    assert_eq!(f.put_tool(&f.token, &tool_json("t", one.clone())).await.0, 200);
    // ... nor add a second class
    let two = serde_json::json!([{"class": "scratch", "path": "/data"}, {"class": "notes", "path": "/n"}]);
    assert_eq!(
        f.put_tool(&f.tools_token, &tool_json("t", two)).await.0,
        403
    );
    // ... and may remove the volumes entirely
    let (s, v) = f
        .put_tool(&f.tools_token, &tool_json("t", serde_json::json!([])))
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(v.get("volumes").is_none());
    // once removed, naming it again is "new"
    assert_eq!(
        f.put_tool(&f.tools_token, &tool_json("t", one)).await.0,
        403
    );

    // the same rule for sandboxes
    let sb = serde_json::json!([{"class": "scratch", "path": "/work"}]);
    let (s, v) = f.put_box(&f.tools_token, &box_json("b", sb.clone())).await;
    assert_eq!(
        (s, v["required_permission"].as_str()),
        (403, Some("admin:volumes")),
        "{v}"
    );
    assert_eq!(f.put_box(&f.token, &box_json("b", sb.clone())).await.0, 201);
    let mut b = box_json(
        "b",
        serde_json::json!([{"class": "scratch", "path": "/work"}]),
    );
    b["description"] = "again".into();
    assert_eq!(
        f.put_box(&f.tools_token, &b).await.0,
        200,
        "keeping the class"
    );
    assert_eq!(
        f.put_box(&f.tools_token, &box_json("b", serde_json::json!([])))
            .await
            .0,
        200,
        "removing it"
    );
    assert_eq!(f.put_box(&f.tools_token, &box_json("b", sb)).await.0, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_puts_cannot_slip_a_class_past_the_permission_check() {
    // Two puts of the same tool race: the full admin adds the class, the tools-only admin keeps/removes. Whatever the interleaving,
    // a tools-only put never leaves a class the previously stored manifest did not already name.
    let f = Arc::new(Fixture::new().await);
    f.seed_classes().await;
    for round in 0..6 {
        let name = format!("race{round}");
        let with = tool_json(
            &name,
            serde_json::json!([{"class": "scratch", "path": "/data"}]),
        );
        let without = tool_json(&name, serde_json::json!([]));
        f.put_tool(&f.token, &without).await;
        let (f1, f2, w1, w2) = (f.clone(), f.clone(), with.clone(), with.clone());
        let a = tokio::spawn(async move { f1.put_tool(&f1.tools_token, &w1).await.0 });
        let b = tokio::spawn(async move { f2.put_tool(&f2.token, &w2).await.0 });
        let (sa, sb) = (a.await.unwrap(), b.await.unwrap());
        assert_eq!(sb, 200, "the permitted put always succeeds");
        // the tools-only put is refused when it ran first (403) or kept the class the permitted put had stored (200)
        assert!(sa == 403 || sa == 200, "{sa}");
    }
}

// ---------- sandbox manifests ----------

#[tokio::test]
async fn sandbox_volume_rules() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let (s, v) = f.put_box(&f.token, &box_json("b", serde_json::json!([{"class": "scratch", "path": "/work"}, {"class": "ref", "path": "/ref"}]))).await;
    assert_eq!(s, 201, "/work exactly is allowed for a sandbox: {v}");
    assert_eq!(v["volumes"][1]["read_only"], true);
    for (volumes, field) in [
        (
            serde_json::json!([{"class": "scratch", "path": "/work/x"}]),
            "volumes[0].path",
        ),
        (
            serde_json::json!([{"class": "scratch", "path": "/tmp"}]),
            "volumes[0].path",
        ),
        (
            serde_json::json!([{"class": "scratch", "path": "/workspace"}]),
            "volumes[0].path",
        ),
        (
            serde_json::json!([{"class": "nope", "path": "/x"}]),
            "volumes[0].class",
        ),
        (
            serde_json::json!([{"class": "ref", "path": "/x", "read_only": false}]),
            "volumes[0].read_only",
        ),
        (
            serde_json::json!([{"class": "scratch", "path": "/x"}, {"class": "scratch", "path": "/y"}]),
            "volumes[1].class",
        ),
    ] {
        let (s, v) = f.put_box(&f.token, &box_json("r", volumes.clone())).await;
        assert_eq!(
            (s, v["field"].as_str()),
            (400, Some(field)),
            "{volumes}: {v}"
        );
    }
    // not with warm
    let mut w = box_json(
        "w",
        serde_json::json!([{"class": "scratch", "path": "/work"}]),
    );
    w["warm"] = serde_json::json!({});
    let (s, v) = f.put_box(&f.token, &w).await;
    assert_eq!((s, v["field"].as_str()), (400, Some("volumes")), "{v}");
    assert!(v["message"].as_str().unwrap().contains("warm.scope is task"), "{v}");
    // a sandbox without volumes serialises exactly as before
    let (s, v) = f
        .put_box(&f.token, &box_json("plain", serde_json::json!([])))
        .await;
    assert_eq!(s, 201, "{v}");
    assert!(v.get("volumes").is_none());
}

#[tokio::test]
async fn the_manifest_schemas_cap_volumes_at_four_and_refuse_unknown_members() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let (s, v) = f
        .put_tool(
            &f.token,
            &tool_json(
                "t",
                serde_json::json!([{"class": "scratch", "path": "/d", "extra": 1}]),
            ),
        )
        .await;
    assert_eq!(s, 400, "{v}");
    let (s, v) = f
        .put_box(
            &f.token,
            &box_json("t", serde_json::json!([{"class": "scratch"}])),
        )
        .await;
    assert_eq!(s, 400, "{v}");
    let (s, v) = f
        .put_box(&f.token, &box_json("t", serde_json::json!("nope")))
        .await;
    assert_eq!(s, 400, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_put_racing_a_class_delete_answers_with_the_volume_error_shape() {
    let f = Arc::new(Fixture::new().await);
    for round in 0..6 {
        let (c, v) = f.put_class("scratch", &serde_json::json!({"name": "scratch", "scope": "principal", "size_mib": 256})).await;
        assert!(c == 200 || c == 201, "{v}");
        let body = tool_json(&format!("rc{round}"), serde_json::json!([{"class": "scratch", "path": "/data"}]));
        let (f1, f2) = (f.clone(), f.clone());
        let put = tokio::spawn(async move { f1.put_tool(&f1.token, &body).await });
        let del = tokio::spawn(async move { f2.delete("/admin/volumes/scratch").await.0 });
        let (s, v) = put.await.unwrap();
        let d = del.await.unwrap();
        match s {
            200 | 201 => assert_eq!(d, 409, "round {round}: the delete must see the manifest"),
            400 => {
                // `volumes` (the store saw the class vanish) or `volumes[0].class` (it was gone before the lookup)
                assert_eq!(v["code"].as_str(), Some("invalid_volume"), "{v}");
                assert!(v["field"].as_str().is_some_and(|f| f.starts_with("volumes")), "{v}");
                assert_eq!(d, 204);
            }
            other => panic!("round {round}: {other} {v}"),
        }
        // reset for the next round: drop the tool, then the class when it is still there
        f.send(reqwest::Method::DELETE, &f.token, &format!("/admin/registry/tools/rc{round}"), None).await;
        f.delete("/admin/volumes/scratch").await;
    }
}

/// The `authz_audit` rows (resource, verb, verdict) of `username`, oldest first.
async fn audit_of(pool: &PgPool, username: &str) -> Vec<(String, String, String)> {
    sqlx::query_as(
        r#"SELECT a.resource, a.verb, a.verdict FROM authz_audit a JOIN "user" u ON u.id = a.principal WHERE u.username = $1 ORDER BY a.id"#,
    )
    .bind(username)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The second check (`volume_routes::may_add_classes`) after the middleware's primary grant: it never refuses by itself, it decides
/// whether new classes may be added, and the store then answers 403 `admin:volumes`. Each decision is one audit row after the
/// primary allow row; a manifest without volumes makes no second check.
#[tokio::test(flavor = "multi_thread")]
async fn the_volume_second_check_writes_its_own_audit_row_after_the_primary_allow() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let row = |r: &str, v: &str| (r.to_string(), "admin".to_string(), v.to_string());
    let one = serde_json::json!([{"class": "scratch", "path": "/data"}]);

    async fn put(f: &Fixture, kind: &str, token: &str, name: &str, vols: serde_json::Value) -> (u16, serde_json::Value) {
        if kind == "tool" {
            f.put_tool(token, &tool_json(name, vols)).await
        } else {
            f.put_box(token, &box_json(name, vols)).await
        }
    }
    for (kind, primary) in [("tool", "admin:tools"), ("box", "admin:sandboxes")] {
        // No volumes: only the primary row.
        let before = audit_of(&f.pool, "tools").await.len();
        let (s, v) = put(&f, kind, &f.tools_token, "novol", serde_json::json!([])).await;
        assert_eq!(s, 201, "{kind}: {v}");
        let rows = audit_of(&f.pool, "tools").await;
        assert_eq!(&rows[before..], [row(primary, "allow")], "{kind}: no second check without volume classes");

        // New class, primary grant only: primary allow, then the admin:volumes deny; the store refuses with 403.
        let before = audit_of(&f.pool, "tools").await.len();
        let (s, v) = put(&f, kind, &f.tools_token, "withvol", one.clone()).await;
        assert_eq!(
            (s, v["required_permission"].as_str(), v["required_verb"].as_str()),
            (403, Some("admin:volumes"), Some("admin")),
            "{kind}: {v}"
        );
        let rows = audit_of(&f.pool, "tools").await;
        assert_eq!(&rows[before..], [row(primary, "allow"), row("admin:volumes", "deny")], "{kind}");

        // The same manifest from a holder of both grants: allow, allow, stored.
        let before = audit_of(&f.pool, "admin").await.len();
        let (s, v) = put(&f, kind, &f.token, "withvol", one.clone()).await;
        assert_eq!(s, 201, "{kind}: {v}");
        let rows = audit_of(&f.pool, "admin").await;
        assert_eq!(&rows[before..], [row(primary, "allow"), row("admin:volumes", "allow")], "{kind}");
    }
}

#[tokio::test]
async fn task_class_validation() {
    let f = Fixture::new().await;
    let (s, v) = f
        .put_class("tmp", &serde_json::json!({"name": "tmp", "scope": "task", "size_mib": 64, "retain_seconds": 3600}))
        .await;
    assert_eq!((s, v["scope"].as_str(), v["retain_seconds"].as_u64()), (201, Some("task"), Some(3600)), "{v}");
    assert!(v.get("idle_days").is_none(), "a task class has no idle_days: {v}");
    let (s, v) = f.put_class("plain", &serde_json::json!({"name": "plain", "scope": "task", "size_mib": 64, "storage_class": "fast"})).await;
    assert_eq!(s, 201, "{v}");
    assert!(v.get("retain_seconds").is_none(), "an absent retain_seconds stores 0 and is not echoed: {v}");
    assert_eq!(f.get("/admin/volumes/plain").await.1.get("retain_seconds"), None);
    let refused = |body: serde_json::Value, field: &'static str| {
        let f = &f;
        async move {
            let name = body["name"].as_str().unwrap().to_string();
            let (s, v) = f.put_class(&name, &body).await;
            assert_eq!((s, v["code"].as_str(), v["field"].as_str()), (400, Some("invalid_volume"), Some(field)), "{body}: {v}");
        }
    };
    refused(serde_json::json!({"name": "t1", "scope": "task", "size_mib": 64, "idle_days": 3}), "idle_days").await;
    refused(serde_json::json!({"name": "t1", "scope": "task", "size_mib": 64, "claim": "c"}), "claim").await;
    refused(serde_json::json!({"name": "t1", "scope": "task"}), "size_mib").await;
    refused(serde_json::json!({"name": "t1", "scope": "task", "size_mib": 64, "retain_seconds": 86401}), "retain_seconds").await;
    refused(serde_json::json!({"name": "t1", "scope": "task", "size_mib": 64, "retain_seconds": -1}), "retain_seconds").await;
    refused(serde_json::json!({"name": "t1", "scope": "principal", "size_mib": 64, "retain_seconds": 5}), "retain_seconds").await;
    refused(serde_json::json!({"name": "t1", "scope": "conversation", "size_mib": 64, "retain_seconds": 5}), "retain_seconds").await;
    refused(serde_json::json!({"name": "t1", "scope": "deployment", "claim": "shared-ref", "retain_seconds": 5}), "retain_seconds").await;
    let (s, v) = f.put_class("tmp", &serde_json::json!({"name": "tmp", "scope": "task", "size_mib": 64, "retain_seconds": 86400})).await;
    assert_eq!((s, v["retain_seconds"].as_u64()), (200, Some(86400)), "{v}");

    // With instances the scope stays immutable (409), retain_seconds does not.
    let (_u, _id) = {
        let user = seed_local_user(&f.pool, &format!("u-{}", Uuid::new_v4()), "pw pw pw pw 123").await.0;
        let id = Uuid::new_v4();
        let holder = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO managed_volume (id, class, scope, principal, conversation_id, task_id, holder_warm_id, pvc_name, size_mib, state) \
             VALUES ($1, 'tmp', 'task', $2, $3, $4, $5, $6, 64, 'busy')",
        )
        .bind(id)
        .bind(user)
        .bind(Uuid::new_v4())
        .bind(Uuid::new_v4())
        .bind(holder)
        .bind(kubeclaw_store::volume::pvc_name(id))
        .execute(&f.pool)
        .await
        .unwrap();
        let (s, list) = f.get("/admin/volumes/tmp/instances").await;
        assert_eq!(s, 200, "{list}");
        let row = &list["items"][0];
        assert_eq!((row["scope"].as_str(), row["task_id"].is_string(), row["holder_warm_id"].as_str()), (Some("task"), true, Some(holder.to_string().as_str())), "{row}");
        (user, id)
    };
    let (s, v) = f.put_class("tmp", &serde_json::json!({"name": "tmp", "scope": "principal", "size_mib": 64})).await;
    assert_eq!((s, v["code"].as_str()), (409, Some("volume_immutable")), "{v}");
    let (s, v) = f.put_class("tmp", &serde_json::json!({"name": "tmp", "scope": "task", "size_mib": 64, "retain_seconds": 10})).await;
    assert_eq!((s, v["retain_seconds"].as_u64()), (200, Some(10)), "{v}");

    // Other scopes show null task fields.
    f.seed_classes().await;
    insert_user_and_instance(&f, "scratch", "ready", None).await;
    let (_, list) = f.get("/admin/volumes/scratch/instances").await;
    let row = &list["items"][0];
    assert!(row["task_id"].is_null() && row["holder_warm_id"].is_null(), "{row}");
}

#[tokio::test]
async fn a_task_warm_sandbox_may_declare_only_task_and_deployment_classes() {
    let f = Fixture::new().await;
    f.seed_classes().await;
    let (s, v) = f.put_class("tmp", &serde_json::json!({"name": "tmp", "scope": "task", "size_mib": 64})).await;
    assert_eq!(s, 201, "{v}");
    let task_box = |name: &str, volumes: serde_json::Value| {
        let mut b = box_json(name, volumes);
        b["warm"] = serde_json::json!({"scope": "task"});
        b
    };
    let (s, v) = f
        .put_box(&f.token, &task_box("tw", serde_json::json!([{"class": "tmp", "path": "/work"}, {"class": "ref", "path": "/ref"}])))
        .await;
    assert_eq!(s, 201, "a task class at /work and a deployment class: {v}");
    assert_eq!((v["volumes"][1]["read_only"].as_bool(), v["warm"]["scope"].as_str()), (Some(true), Some("task")), "{v}");
    for (class, field) in [("scratch", "volumes[0].class"), ("notes", "volumes[0].class")] {
        let (s, v) = f.put_box(&f.token, &task_box("tx", serde_json::json!([{"class": class, "path": "/x"}]))).await;
        assert_eq!((s, v["field"].as_str()), (400, Some(field)), "{class}: {v}");
        assert_eq!(f.get("/admin/sandboxes/tx").await.0, 404, "a refused PUT stores nothing");
    }
    // A conversation-scoped warm sandbox still refuses volumes, with the new message.
    let mut conv = box_json("cw", serde_json::json!([{"class": "tmp", "path": "/work"}]));
    conv["warm"] = serde_json::json!({"scope": "conversation"});
    let (s, v) = f.put_box(&f.token, &conv).await;
    assert_eq!((s, v["field"].as_str()), (400, Some("volumes")), "{v}");
    assert_eq!(v["message"], "volumes can be combined with warm only when warm.scope is task");
    // A plain (non-warm) sandbox may declare a task class.
    let (s, v) = f.put_box(&f.token, &box_json("pl", serde_json::json!([{"class": "tmp", "path": "/work"}]))).await;
    assert_eq!(s, 201, "{v}");
}
