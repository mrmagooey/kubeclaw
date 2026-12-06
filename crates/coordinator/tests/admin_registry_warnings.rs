//! R1 (docs/specs/2026-12-02-v2-runtime-safety.md section 5; sandbox PUT: SR4 S2-4): tool, capability and sandbox PUT warn, never refuse, when a manifest names
//! one of the coordinator's own model credentials (the `anthropic` catalog entry or a configured gateway upstream id), and log
//! one INFO audit line per match. Through the real admin router and a real Postgres.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

mod common;
use common::shared_log_buf;

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const WARNING: &str = "calls made through it bypass usage accounting and budgets; use uses.llm and the workload gateway instead";

fn warning(id: &str) -> String {
    format!("credential {id} is the coordinator's model credential: {WARNING}")
}

fn catalog() -> Catalog {
    Catalog {
        entries: ["anthropic", "embed-up", "chat-up", "github"]
            .iter()
            .map(|id| CatalogEntry {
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

async fn spawn(pool: PgPool, llm_ids: &[&str]) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(catalog()),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_llm_credential_ids(llm_ids.iter().map(|s| s.to_string()).collect()),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn admin_token(
    pool: &PgPool,
    addr: std::net::SocketAddr,
    client: &reqwest::Client,
) -> String {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(b"admin password 123", &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ('admin', 'active', $1) RETURNING id"#)
        .bind(&hash)
        .fetch_one(pool)
        .await
        .unwrap();
    let role = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, 'r')")
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role)
    .bind(id.to_string())
    .execute(pool)
    .await
    .unwrap();
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({ "type": "local", "username": "admin", "password": "admin password 123" }))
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

fn tool(name: &str, credentials: &[&str], uses_llm: bool) -> serde_json::Value {
    let mut t = serde_json::json!({
        "name": name,
        "image": format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        "description": "a test tool",
        "args_json_schema": {"type": "object"},
        "credentials": credentials,
        "resources": {},
        "timeout_seconds": 30,
        "needs_workspace": false
    });
    if uses_llm {
        t["uses"] = serde_json::json!({"llm": true});
    }
    t
}

fn capability(name: &str, credentials: &[&str], upstream: Option<&str>) -> serde_json::Value {
    let mut c = serde_json::json!({
        "name": name,
        "image": format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        "endpoint": "https://capability-echo:8443/mcp",
        "credentials": credentials,
        "hooks": []
    });
    if let Some(u) = upstream {
        c["upstream"] = serde_json::json!({"credential": u});
        // an upstream-routed capability's endpoint must sit on the credential's destination
        c["endpoint"] = serde_json::json!("https://example.com:443/mcp");
    }
    c
}

async fn put(
    client: &reqwest::Client,
    url: String,
    token: &str,
    body: &serde_json::Value,
) -> (u16, serde_json::Value) {
    let r = client
        .put(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn a_tool_naming_a_model_credential_is_stored_and_warned_with_or_without_uses_llm() {
    let log = shared_log_buf();
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let addr = spawn(pool.clone(), &["anthropic", "embed-up", "chat-up"]).await;
    let client = reqwest::Client::new();
    let token = admin_token(&pool, addr, &client).await;
    let url = |n: &str| format!("http://{addr}/admin/registry/tools/{n}");

    let (s, b) = put(
        &client,
        url("greedy"),
        &token,
        &tool("greedy", &["github", "embed-up", "anthropic"], false),
    )
    .await;
    assert_eq!(s, 201, "stored, not refused: {b}");
    assert_eq!(
        b["warnings"],
        serde_json::json!([warning("anthropic"), warning("embed-up")])
    );
    let (s, b) = put(
        &client,
        url("both"),
        &token,
        &tool("both", &["chat-up"], true),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert_eq!(
        b["warnings"],
        serde_json::json!([warning("chat-up")]),
        "uses.llm does not change it"
    );
    let (s, b) = put(
        &client,
        url("plain"),
        &token,
        &tool("plain", &["github"], false),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert!(
        b["warnings"] == serde_json::json!([]),
        "an ordinary credential draws none: {b}"
    );

    let text = String::from_utf8_lossy(&log.lock().unwrap()).to_string();
    assert!(
        text.lines().any(
            |l| l.contains("manifest declares the coordinator's model credential")
                && l.contains("credential=anthropic")
                && l.contains("greedy")
        ),
        "the INFO audit line is logged"
    );
}

#[tokio::test]
async fn a_capability_naming_a_model_credential_in_credentials_or_upstream_is_warned() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let addr = spawn(pool.clone(), &["anthropic", "embed-up"]).await;
    let client = reqwest::Client::new();
    let token = admin_token(&pool, addr, &client).await;
    let url = |n: &str| format!("http://{addr}/admin/registry/capabilities/{n}");

    let (s, b) = put(
        &client,
        url("direct"),
        &token,
        &capability("direct", &["anthropic"], None),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert_eq!(b["warnings"], serde_json::json!([warning("anthropic")]));
    let (s, b) = put(
        &client,
        url("routed"),
        &token,
        &capability("routed", &[], Some("embed-up")),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert_eq!(
        b["warnings"],
        serde_json::json!([warning("embed-up")]),
        "upstream.credential counts"
    );
    let (s, b) = put(
        &client,
        url("fine"),
        &token,
        &capability("fine", &[], Some("github")),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert!(b["warnings"] == serde_json::json!([]), "{b}");
}

#[tokio::test]
async fn with_no_configured_ids_nothing_is_warned() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let addr = spawn(pool.clone(), &[]).await;
    let client = reqwest::Client::new();
    let token = admin_token(&pool, addr, &client).await;
    let (s, b) = put(
        &client,
        format!("http://{addr}/admin/registry/tools/t"),
        &token,
        &tool("t", &["anthropic"], false),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert!(b["warnings"] == serde_json::json!([]), "{b}");
}

#[tokio::test]
async fn a_sandbox_naming_a_model_credential_is_stored_and_warned() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let addr = spawn(pool.clone(), &["anthropic", "embed-up"]).await;
    let client = reqwest::Client::new();
    let token = admin_token(&pool, addr, &client).await;
    let url = format!("http://{addr}/admin/sandboxes/box");
    let sandbox = |credentials: &[&str]| {
        serde_json::json!({
            "name": "box",
            "image": format!("ghcr.io/kubeclaw/box@sha256:{REAL_DIGEST}"),
            "description": "a test sandbox",
            "commands": {"mode": "allowlist", "allow": ["/bin/cat"]},
            "network": "broker",
            "approval": "always",
            "credentials": credentials,
        })
    };
    let (s, b) = put(
        &client,
        url.clone(),
        &token,
        &sandbox(&["github", "embed-up", "anthropic"]),
    )
    .await;
    assert_eq!(s, 201, "stored, not refused: {b}");
    assert_eq!(
        b["warnings"],
        serde_json::json!([warning("anthropic"), warning("embed-up")])
    );
    let (s, b) = put(&client, url, &token, &sandbox(&["github"])).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        b["warnings"],
        serde_json::json!([]),
        "an unrelated credential is not warned"
    );
}
