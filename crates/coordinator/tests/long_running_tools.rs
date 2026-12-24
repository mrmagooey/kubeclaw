//! Long-running capability tools (docs/specs/2026-12-24-v2-long-running-tools.md): the admin surface (manifest `tool_timeouts`
//! on PUT and GET). A real admin REST server and a real Postgres. Fixture helpers follow `tests/admin_registry_warnings.rs`.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

const REAL_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

async fn spawn(pool: PgPool) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog {
            entries: Vec::new(),
        }),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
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
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('admin', 'active', $1) RETURNING id"#,
    )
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
        .json(&json!({ "type": "local", "username": "admin", "password": "admin password 123" }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

fn capability(name: &str) -> Value {
    json!({
        "name": name,
        "image": format!("ghcr.io/kubeclaw/{name}@sha256:{REAL_DIGEST}"),
        "endpoint": "https://capability-echo:8443/mcp",
        "credentials": [],
        "hooks": []
    })
}

async fn put(client: &reqwest::Client, url: &str, token: &str, body: &Value) -> (u16, Value) {
    let r = client
        .put(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn get(client: &reqwest::Client, url: &str, token: &str) -> Value {
    let r = client.get(url).bearer_auth(token).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    r.json().await.unwrap()
}

#[tokio::test]
async fn put_manifest_with_tool_timeouts_round_trips_and_warns() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let addr = spawn(pool.clone()).await;
    let client = reqwest::Client::new();
    let token = admin_token(&pool, addr, &client).await;
    let url = format!("http://{addr}/admin/registry/capabilities/slowcap");

    let mut m = capability("slowcap");
    m["tools"] = json!({"allow": ["slow", "fast"]});
    m["tool_timeouts"] = json!({"slow": 900, "fast": 30});
    let (s, b) = put(&client, &url, &token, &m).await;
    assert_eq!(s, 201, "{b}");
    assert_eq!(
        b["warnings"],
        json!(["tool_timeouts.slow is 900 s, above the operator ceiling 120 s; calls are limited to 120 s"]),
        "30 s is below the ceiling and warns nothing"
    );
    let got = get(&client, &url, &token).await;
    assert_eq!(got["tool_timeouts"], json!({"slow": 900, "fast": 30}));

    let mut plain = capability("plaincap");
    plain["tools"] = json!({"allow": ["a"]});
    let plain_url = format!("http://{addr}/admin/registry/capabilities/plaincap");
    let (s, b) = put(&client, &plain_url, &token, &plain).await;
    assert_eq!(s, 201, "{b}");
    assert!(b.get("warnings").is_none(), "no timeouts, no warning: {b}");
    let got = get(&client, &plain_url, &token).await;
    assert!(
        got.get("tool_timeouts").is_none(),
        "an empty set is omitted: {got}"
    );
}

#[tokio::test]
async fn put_refuses_a_timeout_for_a_tool_allow_omits() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let addr = spawn(pool.clone()).await;
    let client = reqwest::Client::new();
    let token = admin_token(&pool, addr, &client).await;
    let url = format!("http://{addr}/admin/registry/capabilities/slowcap");

    let mut m = capability("slowcap");
    m["tools"] = json!({"allow": ["a"]});
    m["tool_timeouts"] = json!({"zz": 5, "b": 5, "a": 5});
    let (s, b) = put(&client, &url, &token, &m).await;
    assert_eq!(s, 400, "{b}");
    assert_eq!(
        b["error"]["code"].as_str().or(b["code"].as_str()),
        Some("invalid_manifest"),
        "{b}"
    );
    assert!(
        b.to_string()
            .contains("tool_timeouts names b, which tools.allow does not list"),
        "{b}"
    );
    assert!(
        b.to_string().contains("\"tool_timeouts\""),
        "field named: {b}"
    );
}

/// Accepts `notifications/initialized` (202); a wiremock server would answer it 404 otherwise.
async fn slow_tool_server(delay: std::time::Duration) -> wiremock::MockServer {
    use wiremock::matchers::body_partial_json;
    struct Answer(std::time::Duration);
    impl wiremock::Respond for Answer {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            let v: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let result = if v["method"] == "tools/call" {
                json!({"content": [{"type": "text", "text": "done"}]})
            } else {
                json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "s", "version": "1"}})
            };
            let d = if v["method"] == "tools/call" {
                self.0
            } else {
                std::time::Duration::ZERO
            };
            wiremock::ResponseTemplate::new(200)
                .set_delay(d)
                .insert_header("Mcp-Session-Id", "s1")
                .set_body_json(json!({"jsonrpc": "2.0", "id": v["id"], "result": result}))
        }
    }
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(Answer(delay))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn slow_tool_with_manifest_value_succeeds_past_the_default() {
    use kubeclaw_coordinator::capability::CallContext;
    use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
    let server = slow_tool_server(std::time::Duration::from_secs(1)).await;
    let client = HttpMcpClient::new(std::time::Duration::from_millis(300));
    let call = CallContext {
        call_timeout: Some(std::time::Duration::from_secs(3)),
        ..CallContext::default()
    };
    let out = client
        .call_tool(&server.uri(), "t", "slow", json!({}), None, &call)
        .await
        .unwrap();
    assert_eq!(out.content[0]["text"], "done");
}

#[tokio::test]
async fn without_a_manifest_value_the_same_tool_times_out() {
    use kubeclaw_coordinator::capability::{classify, CallContext, ErrorClass};
    use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
    let server = slow_tool_server(std::time::Duration::from_secs(1)).await;
    let client = HttpMcpClient::new(std::time::Duration::from_millis(300));
    let err = client
        .call_tool(
            &server.uri(),
            "t",
            "slow",
            json!({}),
            None,
            &CallContext::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        classify(&err).map(|c| c.0),
        Some(ErrorClass::Timeout),
        "{err:#}"
    );
}

/// Answers `tools/call` after `delay` and records every request in order (the mock's own log).
async fn recording_server(delay: std::time::Duration) -> wiremock::MockServer {
    let server = slow_tool_server(delay).await;
    wiremock::Mock::given(wiremock::matchers::method("DELETE"))
        .respond_with(wiremock::ResponseTemplate::new(204))
        .mount(&server)
        .await;
    server
}

/// `(method or verb, params.reason)` of each request the server saw, in arrival order, minus the setup traffic.
async fn wire_sequence(server: &wiremock::MockServer) -> Vec<(String, Option<String>)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            let name = v["method"]
                .as_str()
                .map_or_else(|| r.method.to_string(), String::from);
            (name, v["params"]["reason"].as_str().map(String::from))
        })
        .filter(|(n, _)| n != "initialize" && n != "notifications/initialized")
        .collect()
}

#[tokio::test]
async fn timeout_sends_cancel_then_delete_with_the_timeout_reason() {
    use kubeclaw_coordinator::capability::CallContext;
    use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
    let server = recording_server(std::time::Duration::from_secs(2)).await;
    let client = HttpMcpClient::new(std::time::Duration::from_millis(300));
    client
        .call_tool(
            &server.uri(),
            "t",
            "slow",
            json!({}),
            None,
            &CallContext::default(),
        )
        .await
        .unwrap_err();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let seq = wire_sequence(&server).await;
    let names: Vec<&str> = seq.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["tools/call", "notifications/cancelled", "DELETE"],
        "{seq:?}"
    );
    assert_eq!(seq[1].1.as_deref(), Some("tool call timed out"));
    let reqs = server.received_requests().await.unwrap();
    let call: Value = reqs
        .iter()
        .find_map(|r| {
            serde_json::from_slice::<Value>(&r.body)
                .ok()
                .filter(|v| v["method"] == "tools/call")
        })
        .unwrap();
    let cancel: Value = reqs
        .iter()
        .find_map(|r| {
            serde_json::from_slice::<Value>(&r.body)
                .ok()
                .filter(|v| v["method"] == "notifications/cancelled")
        })
        .unwrap();
    assert_eq!(cancel["params"]["requestId"], call["id"]);
}

#[tokio::test]
async fn a_slow_answer_that_arrives_in_time_sends_no_cancel() {
    use kubeclaw_coordinator::capability::CallContext;
    use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
    let server = recording_server(std::time::Duration::from_millis(400)).await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    client
        .call_tool(
            &server.uri(),
            "t",
            "slow",
            json!({}),
            None,
            &CallContext::default(),
        )
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let names: Vec<String> = wire_sequence(&server)
        .await
        .into_iter()
        .map(|p| p.0)
        .collect();
    assert_eq!(names, ["tools/call", "DELETE"], "{names:?}");
}
