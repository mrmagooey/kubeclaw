//! Integration tests for the sandbox admin routes (crates/coordinator/src/admin/sandbox_routes.rs; docs/specs/2026-11-26-v2-sandbox-exec.md
//! S1, S4, S5, S6, S9, S10, S18): a real admin REST server and a real Postgres. Fixture helpers are copied from `tests/admin_registry.rs`.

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

fn catalog_with_a_tunnel_entry() -> Catalog {
    Catalog {
        entries: vec![
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: Destination::Tunnel {
                    tunnel_host: "tcp-echo".to_string(),
                    tunnel_port: 9000,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "echo-passthrough".to_string(),
                destination: Destination::Host {
                    host: "example.com".to_string(),
                    port: 443,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            },
        ],
    }
}

async fn spawn_with_profiles(
    pool: PgPool,
    catalog: Catalog,
    profiles: kubeclaw_coordinator::egress::EgressProfiles,
) -> std::net::SocketAddr {
    let state = AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )
    .with_egress_profiles(Arc::new(profiles))
    .with_tool_scratch_max_mib(512)
    .with_sandbox_warm_max_seconds(1800);
    let state = Arc::new(state);
    let app = admin_router(state);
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

fn box_json(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "image": image(),
        "description": "a test sandbox",
        "commands": {"mode": "allowlist", "allow": ["/bin/cat", "/usr/bin/jq"]}
    })
}

struct Fixture {
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    token: String,
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
}

impl Fixture {
    async fn new() -> Self {
        Self::with(catalog_with(&["echo-passthrough"]), Default::default()).await
    }

    async fn with(catalog: Catalog, profiles: kubeclaw_coordinator::egress::EgressProfiles) -> Self {
        let (pool, guard) = test_pool().await;
        let admin = seed_local_user(&pool, "admin", "admin password 123").await;
        grant(&pool, &admin, "admin", "admin:sandboxes").await;
        let addr = spawn_with_profiles(pool.clone(), catalog, profiles).await;
        let client = reqwest::Client::new();
        let token = login(&client, addr, "admin", "admin password 123").await;
        Self { addr, client, token, pool, _guard: guard }
    }

    async fn put(&self, name: &str, body: &serde_json::Value) -> (u16, serde_json::Value) {
        let r = self
            .client
            .put(format!("http://{}/admin/sandboxes/{name}", self.addr))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or_default())
    }

    async fn get(&self, path: &str) -> (u16, serde_json::Value) {
        let r = self.client.get(format!("http://{}{path}", self.addr)).bearer_auth(&self.token).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or_default())
    }

    /// PUT expecting a 400 whose `field` and message contain the given text.
    async fn refused(&self, body: serde_json::Value, field: &str, needle: &str) {
        let name = body["name"].as_str().unwrap().to_string();
        let (status, v) = self.put(&name, &body).await;
        assert_eq!(status, 400, "{body}: {v}");
        assert_eq!(v["field"], field, "{v}");
        let msg = v["message"].as_str().unwrap();
        assert!(msg.contains(needle), "{msg:?} should contain {needle:?}");
        assert_eq!(self.get(&format!("/admin/sandboxes/{name}")).await.0, 404, "a refused PUT stores nothing");
    }
}

#[tokio::test]
async fn put_get_list_delete_round_trip_with_defaults_applied() {
    let f = Fixture::new().await;
    let (status, v) = f.put("box", &box_json("box")).await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(v["warnings"], serde_json::json!([]), "warnings is present even when empty");
    assert_eq!(v["network"], "none");
    assert_eq!(v["approval"], "always");
    assert_eq!(v["credentials"], serde_json::json!([]));
    assert_eq!(
        v["limits"],
        serde_json::json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256})
    );
    assert!(v.get("runtime_class").is_none() && v.get("run_as").is_none());

    let (status, got) = f.get("/admin/sandboxes/box").await;
    assert_eq!(status, 200);
    assert_eq!(got["name"], "box");
    assert_eq!(got["commands"], box_json("box")["commands"]);
    assert!(got.get("warnings").is_none(), "GET carries no warnings");

    f.put("alpha", &box_json("alpha")).await;
    let (status, list) = f.get("/admin/sandboxes").await;
    assert_eq!(status, 200);
    let names: Vec<&str> = list["items"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["alpha", "box"]);

    let del = f.client.delete(format!("http://{}/admin/sandboxes/box", f.addr)).bearer_auth(&f.token).send().await.unwrap();
    assert_eq!(del.status(), 204);
    assert_eq!(f.get("/admin/sandboxes/box").await.0, 404);
    let del = f.client.delete(format!("http://{}/admin/sandboxes/box", f.addr)).bearer_auth(&f.token).send().await.unwrap();
    assert_eq!(del.status(), 204, "deleting a missing sandbox is the repeat of a delete");
}

/// docs/specs/2026-12-30-v2-run-file-export.md 9: `export: false` opts a sandbox out; true is the default and is not echoed.
#[tokio::test]
async fn export_false_is_accepted_stored_and_shown_and_a_non_boolean_is_refused() {
    let f = Fixture::new().await;
    let mut b = box_json("box");
    b["export"] = false.into();
    let (status, v) = f.put("box", &b).await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(v["export"], false);
    assert_eq!(f.get("/admin/sandboxes/box").await.1["export"], false);
    let stored: bool = sqlx::query_scalar("SELECT export FROM sandbox_manifest WHERE name = 'box'").fetch_one(&f.pool).await.unwrap();
    assert!(!stored);
    b["export"] = true.into();
    assert_eq!(f.put("box", &b).await.0, 200);
    assert!(f.get("/admin/sandboxes/box").await.1.get("export").is_none(), "the default is not echoed");
    let again: bool = sqlx::query_scalar("SELECT export FROM sandbox_manifest WHERE name = 'box'").fetch_one(&f.pool).await.unwrap();
    assert!(again);
    let mut bad = box_json("bad");
    bad["export"] = "no".into();
    let (status, v) = f.put("bad", &bad).await;
    assert_eq!(status, 400, "{v}");
    assert_eq!(f.get("/admin/sandboxes/bad").await.0, 404);
}

#[tokio::test]
async fn put_again_updates_with_200_and_replaces_the_row() {
    let f = Fixture::new().await;
    assert_eq!(f.put("box", &box_json("box")).await.0, 201);
    let mut b = box_json("box");
    b["description"] = "changed".into();
    b["limits"] = serde_json::json!({"timeout_seconds": 120, "cpu": "500m", "memory": "1Gi", "output_max_bytes": 1000, "work_mib": 64});
    b["run_as"] = serde_json::json!({"uid": 1000, "gid": 1000});
    b["runtime_class"] = "gvisor".into();
    b["approval"] = "never".into();
    let (status, v) = f.put("box", &b).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["description"], "changed");
    assert_eq!(v["limits"]["cpu"], "500m");
    assert_eq!(v["run_as"], serde_json::json!({"uid": 1000, "gid": 1000}));
    assert_eq!(v["runtime_class"], "gvisor");
    assert_eq!(f.get("/admin/sandboxes").await.1["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn name_image_and_shape_rules() {
    let f = Fixture::new().await;
    let (status, v) = f.put("other", &box_json("box")).await;
    assert_eq!((status, v["field"].as_str()), (400, Some("name")), "{v}");
    for bad in ["Box", "-box", "box-", "box_", "has.dot", &"a".repeat(41)] {
        let (status, v) = f.put("x", &box_json(bad)).await;
        assert_eq!((status, v["field"].as_str()), (400, Some("name")), "{bad}: {v}");
    }
    for ok in ["a", "a_b-c", &"a".repeat(40)] {
        let (status, v) = f.put(ok, &box_json(ok)).await;
        assert!(status == 200 || status == 201, "{ok}: {status} {v}");
    }
    let mut b = box_json("box");
    b["image"] = "ghcr.io/kubeclaw/box:latest".into();
    f.refused(b, "image", "").await;
    let mut b = box_json("box");
    b["extra"] = true.into();
    let (status, v) = f.put("box", &b).await;
    assert_eq!(status, 400, "additionalProperties false: {v}");
    let mut b = box_json("box");
    b["description"] = "".into();
    f.refused(b, "description", "").await;
    let mut b = box_json("box");
    b["description"] = "x".repeat(1001).into();
    f.refused(b, "description", "").await;
}

#[tokio::test]
async fn command_rules() {
    let f = Fixture::new().await;
    for (commands, why, field, needle) in [
        (serde_json::json!({"mode": "allowlist", "allow": []}), "empty allowlist", "commands.allow", "at least one command"),
        (serde_json::json!({"mode": "allowlist", "allow": ["cat"]}), "relative path", "commands.allow", "must be absolute paths"),
        (serde_json::json!({"mode": "allowlist", "allow": (0..257).map(|i| format!("/bin/c{i}")).collect::<Vec<_>>()}), "257 entries", "commands.allow", "at most 256"),
        (serde_json::json!({"mode": "allowlist"}), "no allow", "commands.allow", "requires an allow array"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/cat", "/bin/cat"]}), "duplicate", "commands.allow", "twice"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/../bin/cat"]}), "dotdot", "commands.allow", "`..` segment"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/"]}), "trailing slash", "commands.allow", "trailing slash"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/ca\nt"]}), "newline", "commands.allow", "control"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/ca\tt"]}), "tab", "commands.allow", "control"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/my prog"]}), "space", "commands.allow", "whitespace"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/my\u{a0}prog"]}), "nbsp", "commands.allow", "whitespace"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/ca\u{202e}t"]}), "bidi override", "commands.allow", "formatting"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/ca\u{200b}t"]}), "zero width space", "commands.allow", "formatting"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/./cat"]}), "dot segment", "commands.allow", "`.` or `..` segment"),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin//cat"]}), "empty segment", "commands.allow", "empty"),
        (serde_json::json!({"mode": "any", "allow": ["/bin/cat"]}), "any with allow", "commands.allow", "takes no allow list"),
        (serde_json::json!({"mode": "regex"}), "unknown mode", "commands.mode", "must be \"allowlist\" or \"any\""),
        (serde_json::json!({"mode": "allowlist", "allow": ["/bin/cat"], "extra": 1}), "unknown key", "commands.extra", "takes only"),
        (serde_json::json!("any"), "not an object", "commands", ""),
    ] {
        let mut b = box_json("box");
        b["commands"] = commands;
        let (status, v) = f.put("box", &b).await;
        assert_eq!(status, 400, "{why}: {v}");
        assert_eq!(v["field"], field, "{why}: {v}");
        let msg = v["message"].as_str().unwrap_or("");
        assert!(msg.contains(needle), "{why}: {msg:?} should contain {needle:?}");
    }
    // 256 entries is the boundary and passes.
    let mut b = box_json("box");
    b["commands"] = serde_json::json!({"mode": "allowlist", "allow": (0..256).map(|i| format!("/bin/c{i}")).collect::<Vec<_>>()});
    assert_eq!(f.put("box", &b).await.0, 201);
}

#[tokio::test]
async fn any_mode_needs_approval_always_or_a_runtime_class() {
    let f = Fixture::new().await;
    let mut b = box_json("anybox");
    b["commands"] = serde_json::json!({"mode": "any"});
    assert_eq!(f.put("anybox", &b).await.0, 201, "any + default approval (always)");
    let mut refused = b.clone();
    refused["name"] = "anybox2".into();
    refused["approval"] = "never".into();
    f.refused(refused.clone(), "commands", "approval \"always\" or a runtime_class").await;
    refused["runtime_class"] = "gvisor".into();
    assert_eq!(f.put("anybox2", &refused).await.0, 201, "any + never + runtime_class");
    b["approval"] = "never".into();
    let (status, v) = f.put("anybox", &b).await;
    assert_eq!(status, 400, "an update that drops the guard is refused too: {v}");
    assert_eq!(f.get("/admin/sandboxes/anybox").await.1["approval"], "always", "the stored row is unchanged");
}

#[tokio::test]
async fn interpreters_are_refused_under_never_and_warned_under_always() {
    let f = Fixture::new().await;
    for interp in ["/bin/sh", "/usr/bin/bash", "/bin/dash", "/bin/ash", "/bin/zsh", "/bin/busybox", "/usr/bin/python", "/usr/bin/python3", "/usr/bin/perl", "/usr/bin/ruby", "/usr/bin/node", "/usr/bin/lua", "/usr/bin/php", "/usr/bin/python3.11", "/usr/bin/perl5.36", "/usr/bin/node18", "/usr/bin/lua5.4", "/usr/bin/pypy3", "/usr/bin/ruby3.2", "/usr/bin/env", "/usr/bin/xargs", "/bin/dash", "/bin/ksh", "/bin/mksh", "/bin/csh", "/bin/tcsh", "/usr/bin/fish", "/bin/rbash", "/usr/bin/nodejs", "/usr/bin/deno", "/usr/bin/bun", "/usr/bin/tclsh", "/usr/bin/pwsh", "/usr/bin/awk", "/usr/bin/gawk", "/usr/bin/mawk", "/usr/bin/nohup", "/usr/bin/timeout", "/bin/nice", "/usr/bin/sudo", "/bin/su", "/usr/sbin/chroot", "/usr/bin/setsid", "/usr/bin/stdbuf"] {
        let mut b = box_json("shells");
        b["commands"] = serde_json::json!({"mode": "allowlist", "allow": ["/bin/cat", interp]});
        b["approval"] = "never".into();
        f.refused(b.clone(), "commands.allow", "shell or interpreter").await;
        b["approval"] = "always".into();
        let (status, v) = f.put("shells", &b).await;
        assert!(status == 201 || status == 200, "{interp}: {v}");
        let w = v["warnings"].as_array().unwrap();
        assert_eq!(w.len(), 1, "{interp}: {v}");
        assert!(w[0].as_str().unwrap().contains(interp), "{w:?}");
        b["approval"] = "never".into();
        b["runtime_class"] = "gvisor".into();
        let (status, v) = f.put("shells", &b).await;
        assert_eq!(status, 200, "{interp} with a runtime_class under never: {v}");
        assert_eq!(v["warnings"], serde_json::json!([]), "no interpreter warning under never");
        f.client.delete(format!("http://{}/admin/sandboxes/shells", f.addr)).bearer_auth(&f.token).send().await.unwrap();
    }
}

#[tokio::test]
async fn non_interpreters_are_not_caught_by_the_version_normalisation() {
    let f = Fixture::new().await;
    let mut b = box_json("plain");
    b["commands"] = serde_json::json!({"mode": "allowlist", "allow": ["/usr/bin/jq", "/bin/cat", "/usr/bin/python-config", "/usr/bin/find"]});
    b["approval"] = "never".into();
    let (status, v) = f.put("plain", &b).await;
    assert_eq!(status, 201, "{v}");
    b["approval"] = "always".into();
    let (_, v) = f.put("plain", &b).await;
    assert_eq!(v["warnings"], serde_json::json!([]));
}

#[tokio::test]
async fn network_and_credential_rules() {
    let f = Fixture::new().await;
    let mut b = box_json("net");
    b["network"] = "open".into();
    f.refused(b, "network", "").await;

    let mut b = box_json("net");
    b["credentials"] = serde_json::json!(["echo-passthrough"]);
    f.refused(b.clone(), "credentials", "network").await; // default network none
    b["network"] = "broker".into();
    b["approval"] = "never".into();
    f.refused(b.clone(), "credentials", "approval").await;
    b["approval"] = "always".into();
    assert_eq!(f.put("net", &b).await.0, 201, "broker + credentials + always");
    b["network"] = "profile".into();
    assert_eq!(f.put("net", &b).await.0, 200, "profile + credentials + always");

    let mut b = box_json("net2");
    b["network"] = "broker".into();
    b["credentials"] = serde_json::json!(["nope"]);
    f.refused(b, "credentials", "not in the broker catalog").await;

    // broker without credentials and never approval is fine
    let mut b = box_json("net3");
    b["network"] = "broker".into();
    b["approval"] = "never".into();
    assert_eq!(f.put("net3", &b).await.0, 201);
}

#[tokio::test]
async fn a_tunnel_catalog_entry_is_refused_as_a_sandbox_credential() {
    let f = Fixture::with(catalog_with_a_tunnel_entry(), Default::default()).await;
    let mut b = box_json("net");
    b["network"] = "broker".into();
    b["credentials"] = serde_json::json!(["tunnel-echo"]);
    f.refused(b, "credentials", "tunnel or verify-only").await;
}

#[tokio::test]
async fn runtime_class_and_limit_rules() {
    let f = Fixture::new().await;
    for rc in ["Gvisor", "-x", "a_b", "", &"a".repeat(254)] {
        let mut b = box_json("lim");
        b["runtime_class"] = rc.into();
        let (status, v) = f.put("lim", &b).await;
        assert_eq!(status, 400, "{rc:?}: {v}");
        assert_eq!(v["field"], "runtime_class", "{rc:?}: {v}");
    }
    let mut b = box_json("lim");
    b["runtime_class"] = "kata-qemu.v2".into();
    assert_eq!(f.put("lim", &b).await.0, 201);

    for (limits, field) in [
        (serde_json::json!({"timeout_seconds": 0}), "limits.timeout_seconds"),
        (serde_json::json!({"timeout_seconds": 3601}), "limits.timeout_seconds"),
        (serde_json::json!({"output_max_bytes": 0}), "limits.output_max_bytes"),
        (serde_json::json!({"output_max_bytes": 1048577}), "limits.output_max_bytes"),
        (serde_json::json!({"work_mib": 0}), "limits.work_mib"),
        (serde_json::json!({"work_mib": 65537}), "limits.work_mib"),
        (serde_json::json!({"cpu": "lots"}), "limits.cpu"),
        (serde_json::json!({"cpu": "0"}), "limits.cpu"),
        (serde_json::json!({"memory": "512 MB"}), "limits.memory"),
        (serde_json::json!({"memory": "-1Gi"}), "limits.memory"),
        (serde_json::json!({"cpu": 1}), "limits.cpu"),
        (serde_json::json!({"cpu": "65"}), "limits.cpu"),
        (serde_json::json!({"cpu": "65000m"}), "limits.cpu"),
        (serde_json::json!({"memory": "257Gi"}), "limits.memory"),
        (serde_json::json!({"memory": "300000000000k"}), "limits.memory"),
        (serde_json::json!({"timeout_seconds": 300.0}), "limits.timeout_seconds"),
        (serde_json::json!({"timeout_seconds": "300"}), "limits.timeout_seconds"),
        (serde_json::json!({"work_mib": 64.5}), "limits.work_mib"),
        (serde_json::json!({"gpu": "1"}), "limits.gpu"),
    ] {
        let mut b = box_json("bad");
        b["limits"] = limits.clone();
        let (status, v) = f.put("bad", &b).await;
        assert_eq!(status, 400, "{limits}: {v}");
        assert_eq!(v["field"], field, "{limits}: {v}");
    }
    let mut b = box_json("edge");
    b["limits"] = serde_json::json!({"timeout_seconds": 3600, "cpu": "250m", "memory": "2Gi", "output_max_bytes": 1048576, "work_mib": 65536});
    let (status, v) = f.put("edge", &b).await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(v["limits"]["timeout_seconds"], 3600);
    assert!(
        v["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("work_mib 65536 exceeds the operator ceiling 512")),
        "{v}"
    );
    for bad in [serde_json::json!(300.0), serde_json::json!("300")] {
        let mut b = box_json("flt");
        b["limits"] = serde_json::json!({"timeout_seconds": bad});
        f.refused(b, "limits.timeout_seconds", "limits.timeout_seconds must be an integer").await;
    }
    let mut b = box_json("flt");
    b["limits"] = serde_json::json!({"cpu": "65"});
    f.refused(b, "limits.cpu", "exceeds the maximum of 64 cores").await;
    let mut b = box_json("flt");
    b["limits"] = serde_json::json!({"memory": "257Gi"});
    f.refused(b, "limits.memory", "exceeds the maximum of 256Gi").await;
    let mut b = box_json("bounds");
    b["limits"] = serde_json::json!({"cpu": "64", "memory": "256Gi"});
    assert_eq!(f.put("bounds", &b).await.0, 201);
    let mut b = box_json("blank");
    b["description"] = "  \n ".into();
    f.refused(b, "description", "must not be blank").await;
    let mut b = box_json("part");
    b["limits"] = serde_json::json!({"cpu": "2"});
    let (_, v) = f.put("part", &b).await;
    assert_eq!(v["limits"], serde_json::json!({"timeout_seconds": 60, "cpu": "2", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256}));
}

#[tokio::test]
async fn run_as_and_approval_rules() {
    let f = Fixture::new().await;
    for run_as in [serde_json::json!({"uid": 0, "gid": 1}), serde_json::json!({"uid": 1}), serde_json::json!({"uid": 1, "gid": 1, "x": 1})] {
        let mut b = box_json("ra");
        b["run_as"] = run_as.clone();
        let (status, v) = f.put("ra", &b).await;
        assert_eq!(status, 400, "{run_as}: {v}");
        assert!(v["field"].as_str().unwrap().starts_with("run_as"), "{v}");
    }
    let mut b = box_json("ra");
    b["approval"] = "sometimes".into();
    f.refused(b, "approval", "").await;
}

#[tokio::test]
async fn registering_more_than_sixteen_sandboxes_warns() {
    let f = Fixture::new().await;
    for i in 0..16 {
        let name = format!("box{i:02}");
        let (status, v) = f.put(&name, &box_json(&name)).await;
        assert_eq!(status, 201, "{v}");
        assert_eq!(v["warnings"], serde_json::json!([]), "the 16th is still fine: {v}");
    }
    let (status, v) = f.put("box16", &box_json("box16")).await;
    assert_eq!(status, 201);
    let w = v["warnings"].as_array().unwrap();
    assert_eq!(w.len(), 1, "{v}");
    assert!(w[0].as_str().unwrap().contains("only 16 sandboxes are offered per turn"), "{w:?}");
}

#[tokio::test]
async fn a_sandbox_egress_binding_with_another_image_warns() {
    let other = format!("ghcr.io/kubeclaw/other@sha256:{REAL_DIGEST}");
    let profiles = kubeclaw_coordinator::egress::EgressProfiles::parse(&format!(
        r#"{{"profiles":[{{"name":"scan","tools":[{{"name":"sandbox:box","image":"{other}"}}]}}]}}"#
    ))
    .unwrap();
    let f = Fixture::with(catalog_with(&[]), profiles).await;
    let profile_box = |name: &str| {
        let mut b = box_json(name);
        b["network"] = "profile".into();
        b
    };
    // network none: the binding is irrelevant, no warning
    let (_, v) = f.put("box", &box_json("box")).await;
    assert_eq!(v["warnings"], serde_json::json!([]));
    let (_, v) = f.put("box", &profile_box("box")).await;
    let w = v["warnings"].as_array().unwrap();
    assert_eq!(w.len(), 1, "{v}");
    let w = w[0].as_str().unwrap();
    assert!(w.contains("sandbox 'box' is bound to egress profile 'scan'") && w.contains(&other), "{w}");
    // another name is unaffected; the bound image is silent
    let (_, v) = f.put("tool_like", &profile_box("tool_like")).await;
    let w = v["warnings"].as_array().unwrap();
    assert_eq!(w.len(), 1, "{v}");
    assert!(w[0].as_str().unwrap().contains("no egress profile binds sandbox:tool_like"), "{w:?}");
    let mut b = profile_box("box");
    b["image"] = other.into();
    let (_, v) = f.put("box", &b).await;
    assert_eq!(v["warnings"], serde_json::json!([]));
}

/// A sandbox binding listing several images (a rollout overlap) is silent for any listed image and names every image otherwise.
#[tokio::test]
async fn a_sandbox_images_binding_warns_only_for_an_unlisted_image() {
    let old = format!("ghcr.io/kubeclaw/old@sha256:{REAL_DIGEST}");
    let profiles = kubeclaw_coordinator::egress::EgressProfiles::parse(
        &serde_json::json!({"profiles": [{"name": "scan", "tools": [{"name": "sandbox:box", "images": [old, image()]}]}]}).to_string(),
    )
    .unwrap();
    let f = Fixture::with(catalog_with(&[]), profiles).await;
    let mut b = box_json("box");
    b["network"] = "profile".into();
    let (_, v) = f.put("box", &b).await;
    assert_eq!(v["warnings"], serde_json::json!([]), "the second listed image");
    b["image"] = format!("ghcr.io/kubeclaw/other@sha256:{REAL_DIGEST}").into();
    let (_, v) = f.put("box", &b).await;
    let w = v["warnings"].as_array().unwrap();
    assert_eq!(w.len(), 1, "{v}");
    let w = w[0].as_str().unwrap();
    assert!(w.contains(&format!("with images '{old}', '{}'; this", image())), "{w}");
    assert!(w.contains("a running coordinator picks it up within about a minute"), "{w}");
}

#[tokio::test]
async fn admin_sandboxes_gates_every_route_and_is_not_invoke_sandbox() {
    let f = Fixture::new().await;
    f.put("box", &box_json("box")).await;
    let reader = seed_local_user(&f.pool, "reader", "reader password 123").await;
    grant(&f.pool, &reader, "read", "admin:sandboxes").await;
    let tools_admin = seed_local_user(&f.pool, "toolsadmin", "tools password 1234").await;
    grant(&f.pool, &tools_admin, "admin", "admin:tools").await;
    let invoker = seed_local_user(&f.pool, "invoker", "invoker password 123").await;
    grant(&f.pool, &invoker, "invoke", "sandbox:*").await;
    grant(&f.pool, &invoker, "invoke", "tool:*").await;

    let rt = login(&f.client, f.addr, "reader", "reader password 123").await;
    let url = |p: &str| format!("http://{}{p}", f.addr);
    assert_eq!(f.client.get(url("/admin/sandboxes")).bearer_auth(&rt).send().await.unwrap().status(), 200, "read verb lists");
    assert_eq!(f.client.get(url("/admin/sandboxes/box")).bearer_auth(&rt).send().await.unwrap().status(), 200);
    let put = f.client.put(url("/admin/sandboxes/box")).bearer_auth(&rt).json(&box_json("box")).send().await.unwrap();
    assert_eq!(put.status(), 403, "read does not write");
    let body: serde_json::Value = put.json().await.unwrap();
    assert_eq!(body["required_permission"], "admin:sandboxes");
    assert_eq!(f.client.delete(url("/admin/sandboxes/box")).bearer_auth(&rt).send().await.unwrap().status(), 403);

    for (user, pw) in [("toolsadmin", "tools password 1234"), ("invoker", "invoker password 123")] {
        let t = login(&f.client, f.addr, user, pw).await;
        assert_eq!(f.client.get(url("/admin/sandboxes")).bearer_auth(&t).send().await.unwrap().status(), 403, "{user}");
        assert_eq!(f.client.get(url("/admin/sandboxes/box")).bearer_auth(&t).send().await.unwrap().status(), 403, "{user}");
        let put = f.client.put(url("/admin/sandboxes/box")).bearer_auth(&t).json(&box_json("box")).send().await.unwrap();
        assert_eq!(put.status(), 403, "{user}");
        assert_eq!(f.client.delete(url("/admin/sandboxes/box")).bearer_auth(&t).send().await.unwrap().status(), 403, "{user}");
    }
    // and a sandbox-only admin cannot register tools
    let t = f.token.clone();
    assert_eq!(f.client.get(url("/admin/registry/tools")).bearer_auth(&t).send().await.unwrap().status(), 403);
    // the box is still there
    assert_eq!(f.get("/admin/sandboxes/box").await.0, 200);
    // unauthenticated
    assert_eq!(f.client.get(url("/admin/sandboxes")).send().await.unwrap().status(), 401);
}

#[tokio::test]
async fn a_role_can_hold_admin_sandboxes_and_invoke_sandbox_and_the_admin_wildcard_covers_it() {
    let f = Fixture::new().await;
    let root = seed_local_user(&f.pool, "root", "root password 12345").await;
    grant(&f.pool, &root, "admin", "admin:*").await;
    let t = login(&f.client, f.addr, "root", "root password 12345").await;
    let r = f.client.get(format!("http://{}/admin/sandboxes", f.addr)).bearer_auth(&t).send().await.unwrap();
    assert_eq!(r.status(), 200, "admin:* covers admin:sandboxes");
}

#[tokio::test]
async fn warm_block_ranges_and_defaults() {
    let f = Fixture::new().await; // ceiling 1800
    let mut b = box_json("w");
    b["warm"] = serde_json::json!({});
    let (status, v) = f.put("w", &b).await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 900, "max_seconds": 1800}), "an unset max defaults to 3600 capped at the ceiling");
    b["warm"] = serde_json::json!({"idle_seconds": 120});
    let (_, v) = f.put("w", &b).await;
    assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 120, "max_seconds": 1800}));
    b["warm"] = serde_json::json!({"max_seconds": 600});
    let (_, v) = f.put("w", &b).await;
    assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 600, "max_seconds": 600}), "the idle default is capped at max_seconds");
    let (_, v) = f.get("/admin/sandboxes/w").await;
    assert_eq!(v["warm"]["max_seconds"], 600);
    // a sandbox without a block has no `warm` field
    assert!(f.put("plain", &box_json("plain")).await.1.get("warm").is_none());

    for (warm, field) in [
        (serde_json::json!({"idle_seconds": 59}), "warm.idle_seconds"),
        (serde_json::json!({"idle_seconds": 700, "max_seconds": 600}), "warm.idle_seconds"),
        (serde_json::json!({"max_seconds": 299}), "warm.max_seconds"),
        (serde_json::json!({"max_seconds": 1801}), "warm.max_seconds"),
        (serde_json::json!({"max_seconds": 600.5}), "warm.max_seconds"),
        (serde_json::json!({"idle_seconds": "60"}), "warm.idle_seconds"),
        (serde_json::json!({"nope": 1}), "warm"),
    ] {
        let mut b = box_json("wr");
        b["warm"] = warm.clone();
        let (status, v) = f.put("wr", &b).await;
        assert_eq!(status, 400, "{warm}: {v}");
        // An unknown member is `unknown_field` like everywhere else; any other refusal is `invalid_sandbox`.
        let want = if field == "warm" { "unknown_field" } else { "invalid_sandbox" };
        assert_eq!(v["code"].as_str().or(v["error"].as_str()), Some(want), "{v}");
        assert!(v["field"].as_str().unwrap().starts_with(field), "{warm}: {v}");
    }
    let mut b = box_json("wr");
    b["warm"] = serde_json::json!({"idle_seconds": 60, "max_seconds": 300});
    assert_eq!(f.put("wr", &b).await.0, 201, "the lower bounds are valid");
    b["warm"] = serde_json::json!({"idle_seconds": 1800, "max_seconds": 1800});
    assert_eq!(f.put("wr", &b).await.0, 200, "the ceiling is valid");
}

#[tokio::test]
async fn warm_with_credentials_is_refused() {
    let f = Fixture::new().await;
    let mut b = box_json("wc");
    b["network"] = "broker".into();
    b["credentials"] = serde_json::json!(["echo-passthrough"]);
    b["warm"] = serde_json::json!({});
    f.refused(b.clone(), "warm", "credentials").await;
    b.as_object_mut().unwrap().remove("warm");
    assert_eq!(f.put("wc", &b).await.0, 201, "the same sandbox is fine per call");
}

#[tokio::test]
async fn first_use_needs_warm_an_allowlist_and_no_interpreter() {
    let f = Fixture::new().await;
    let mut b = box_json("fu");
    b["approval"] = "first_use".into();
    f.refused(b.clone(), "approval", "warm").await;

    b["warm"] = serde_json::json!({});
    let (status, v) = f.put("fu", &b).await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(v["approval"], "first_use");
    f.client.delete(format!("http://{}/admin/sandboxes/fu", f.addr)).bearer_auth(&f.token).send().await.unwrap();

    let mut any = b.clone();
    any["commands"] = serde_json::json!({"mode": "any"});
    f.refused(any, "approval", "allowlist").await;

    let mut sh = b.clone();
    sh["commands"] = serde_json::json!({"mode": "allowlist", "allow": ["/bin/cat", "/bin/sh"]});
    f.refused(sh.clone(), "commands.allow", "first_use").await;
    sh["commands"] = serde_json::json!({"mode": "allowlist", "allow": ["/usr/bin/python3.11"]});
    f.refused(sh, "commands.allow", "first_use").await;
}

#[tokio::test]
async fn warm_scope_validation_matrix() {
    let f = Fixture::new().await; // conversation ceiling 1800, task ceiling 86400
    let put = |warm: serde_json::Value| {
        let f = &f;
        async move {
            let mut b = box_json("ws");
            b["warm"] = warm;
            f.put("ws", &b).await
        }
    };
    // task scope is stored with its scope; a conversation block never carries one
    let (s, v) = put(serde_json::json!({"scope": "task"})).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 900, "max_seconds": 86400, "scope": "task"}), "an unset task max is the task ceiling");
    let (_, v) = put(serde_json::json!({"scope": "task", "max_seconds": 600})).await;
    assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 600, "max_seconds": 600, "scope": "task"}), "the idle default is capped at max_seconds");
    let (_, v) = put(serde_json::json!({"scope": "task", "idle_seconds": 120, "max_seconds": 86400})).await;
    assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 120, "max_seconds": 86400, "scope": "task"}));
    for w in [serde_json::json!({"scope": "conversation"}), serde_json::json!({})] {
        let (s, v) = put(w.clone()).await;
        assert_eq!(s, 200, "{w}: {v}");
        assert_eq!(v["warm"], serde_json::json!({"idle_seconds": 900, "max_seconds": 1800}), "{w}");
    }
    assert_eq!(f.get("/admin/sandboxes/ws").await.1["warm"], serde_json::json!({"idle_seconds": 900, "max_seconds": 1800}));
    // refusals
    for (warm, field) in [
        (serde_json::json!({"scope": "pod"}), "warm.scope"),
        (serde_json::json!({"scope": "Task"}), "warm.scope"),
        (serde_json::json!({"scope": "conversation", "max_seconds": 14401}), "warm.max_seconds"),
        (serde_json::json!({"max_seconds": 86400}), "warm.max_seconds"),
        (serde_json::json!({"scope": "task", "max_seconds": 86401}), "warm.max_seconds"),
        (serde_json::json!({"scope": "task", "max_seconds": 299}), "warm.max_seconds"),
        (serde_json::json!({"scope": "task", "idle_seconds": 59}), "warm.idle_seconds"),
        (serde_json::json!({"scope": "task", "idle_seconds": 700, "max_seconds": 600}), "warm.idle_seconds"),
    ] {
        let mut b = box_json("wz");
        b["warm"] = warm.clone();
        let (s, v) = f.put("wz", &b).await;
        assert_eq!(s, 400, "{warm}: {v}");
        assert!(v["field"].as_str().unwrap().starts_with(field), "{warm}: {v}");
    }
    // credentials stay refused for a task sandbox
    let mut c = box_json("wc");
    c["network"] = "broker".into();
    c["credentials"] = serde_json::json!(["echo-passthrough"]);
    c["warm"] = serde_json::json!({"scope": "task"});
    f.refused(c, "warm", "credentials").await;
    // volumes: only with a task scope
    for w in [serde_json::json!({}), serde_json::json!({"scope": "conversation"})] {
        let mut b = box_json("wv");
        b["warm"] = w;
        b["volumes"] = serde_json::json!([{"class": "tmp", "path": "/work"}]);
        f.refused(b, "volumes", "volumes can be combined with warm only when warm.scope is task").await;
    }
}
