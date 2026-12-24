//! Long-running capability tools (docs/specs/2026-12-24-v2-long-running-tools.md): the admin surface (manifest `tool_timeouts`
//! on PUT and GET). A real admin REST server and a real Postgres. Fixture helpers follow `tests/admin_registry_warnings.rs`.
//! The turn and run call sites (the effective timeout, its bounds, the model texts and the timeout counter) follow below.

mod common;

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

/// Polls the server's log until `n` requests of the call (setup traffic excluded) arrived; the best-effort cancel and `DELETE` are
/// sent from a spawned task. Gives up after 10 s and returns what there is.
async fn wire_sequence_of(
    server: &wiremock::MockServer,
    n: usize,
) -> Vec<(String, Option<String>)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let seq = wire_sequence(server).await;
        if seq.len() >= n || std::time::Instant::now() >= deadline {
            return seq;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// The `Mcp-Session-Id` header of every request whose method (or verb) is `name`.
async fn session_ids_of(server: &wiremock::MockServer, name: &str) -> Vec<Option<String>> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| {
            let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
            v["method"].as_str().unwrap_or(r.method.as_str()) == name
        })
        .map(|r| {
            r.headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        })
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
    let seq = wire_sequence_of(&server, 3).await;
    let names: Vec<&str> = seq.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["tools/call", "notifications/cancelled", "DELETE"],
        "{seq:?}"
    );
    assert_eq!(seq[1].1.as_deref(), Some("tool call timed out"));
    for name in ["notifications/cancelled", "DELETE"] {
        assert_eq!(
            session_ids_of(&server, name).await,
            [Some("s1".to_string())],
            "{name} names the session the call ran in"
        );
    }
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
    assert!(
        call["params"]["_meta"]["progressToken"].is_u64(),
        "every tools/call carries a numeric progress token: {call}"
    );
    assert_eq!(
        call["params"]["_meta"]["progressToken"], call["id"],
        "and the token is the request id"
    );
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
    let names: Vec<String> = wire_sequence_of(&server, 2)
        .await
        .into_iter()
        .map(|p| p.0)
        .collect();
    assert_eq!(names, ["tools/call", "DELETE"], "{names:?}");
}

// ------------------------------------------------------------------------------------------------ turn and run call sites

mod call_sites {
    use super::common::cbr_world::{self, Opts};
    use super::common::{
        self, grant_both, insert_channel, insert_user, rich_deps, seed_capability_with_uses,
        RecordingSink,
    };
    use async_trait::async_trait;
    use kubeclaw_coordinator::capability::{within, CallContext, CallResult};
    use kubeclaw_coordinator::llm::FakeLlm;
    use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
    use kubeclaw_coordinator::turn::run_turn;
    use kubeclaw_coordinator::{CapabilityClient, McpTool};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    /// What the capability saw of one `tools/call`.
    #[derive(Clone, Debug)]
    struct Seen {
        call_timeout: Option<Duration>,
        progress_task: Option<Uuid>,
        delegation_exp: Option<i64>,
        unix_now: i64,
    }
    fn unix_now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// A capability whose one tool `slow` answers after `answer_after` and honours the call's timeout the way the HTTP client does:
    /// `call_timeout` when the caller set one, else the client default.
    struct Slow {
        default: Duration,
        answer_after: Duration,
        keyring: Mutex<Option<kubeclaw_broker::KeyRing>>,
        seen: Mutex<Vec<Seen>>,
        /// When the capability was built: before any delegation of the turn is minted.
        created: i64,
    }

    impl Slow {
        fn new(default: Duration, answer_after: Duration) -> Arc<Self> {
            Arc::new(Slow {
                default,
                answer_after,
                keyring: Mutex::new(None),
                seen: Mutex::new(Vec::new()),
                created: unix_now(),
            })
        }
        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CapabilityClient for Slow {
        fn default_call_timeout(&self) -> Duration {
            self.default
        }
        async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
            Ok(vec![common::tool("slow")])
        }
        async fn call_tool(
            &self,
            _endpoint: &str,
            _token: &str,
            _tool: &str,
            _arguments: serde_json::Value,
            delegation: Option<&str>,
            call: &CallContext,
        ) -> anyhow::Result<CallResult> {
            let keyring = self.keyring.lock().unwrap().clone();
            let delegation_exp = match (delegation, keyring) {
                (Some(t), Some(k)) => Some(
                    k.verify_delegation_with_exp(t)
                        .expect("a valid delegation")
                        .1,
                ),
                _ => None,
            };
            self.seen.lock().unwrap().push(Seen {
                call_timeout: call.call_timeout,
                progress_task: call.progress_task,
                delegation_exp,
                unix_now: chrono::Utc::now().timestamp(),
            });
            let after = self.answer_after;
            within(call.call_timeout.unwrap_or(self.default), async move {
                tokio::time::sleep(after).await;
                Ok(CallResult {
                    content: serde_json::json!([{"type": "text", "text": "slept"}]),
                    is_error: false,
                    structured_content: None,
                })
            })
            .await
        }
    }

    const PLAIN_TIMEOUT: &str = "capability tool {C}__slow failed: timeout";

    fn extended_text(capability: &str, seconds: u64) -> String {
        format!("capability tool {capability}__slow failed: timeout after {seconds} s; the call may or may not have completed. Check before repeating it.")
    }

    fn counter(capability: &str, extended: bool) -> i64 {
        let mut out = String::new();
        kubeclaw_coordinator::capability::metrics::render(&mut out);
        let prefix = format!("kubeclaw_capability_call_timeouts_total{{capability=\"{capability}\",extended=\"{extended}\"}} ");
        out.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .map_or(0, |n| n.trim().parse().unwrap())
    }

    /// One turn that calls `<capability>__slow` once. `declared` is the manifest's `tool_timeouts.slow` in seconds. Returns the capability,
    /// the text the model got back and how long the turn took.
    async fn turn(
        capability: &str,
        declared: Option<u32>,
        ceiling: Duration,
        max_turn: Duration,
        slow: Arc<Slow>,
    ) -> (Arc<Slow>, String, Duration) {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let principal = insert_user(&pool, "alice").await;
        insert_channel(&pool, "chan-1").await;
        seed_capability_with_uses(
            &pool,
            capability,
            "http://slow.test/mcp",
            serde_json::json!({"llm": true}),
        )
        .await;
        if let Some(d) = declared {
            sqlx::query("UPDATE capability_manifest SET tool_timeouts = $2 WHERE name = $1")
                .bind(capability)
                .bind(serde_json::json!({ "slow": d }))
                .execute(&pool)
                .await
                .unwrap();
        }
        grant_both(
            &pool,
            &principal,
            "chan-1",
            &format!("capability:{capability}"),
        )
        .await;
        let llm = Arc::new(FakeLlm::scripted(vec![
            common::tool_call("c1", &format!("{capability}__slow"), serde_json::json!({})),
            common::done(),
        ]));
        let mut deps = rich_deps(
            pool.clone(),
            llm.clone(),
            slow.clone(),
            Arc::new(RecordingSink::default()),
        );
        deps.turn_control =
            Arc::new(TurnControl::new(max_turn).with_capability_tool_timeout_max(ceiling));
        *slow.keyring.lock().unwrap() = deps.keyring.clone();
        let ctx = common::turn_ctx(&pool, principal, "chan-1", "thread-1").await;
        let started = Instant::now();
        let _ = tokio::time::timeout(
            Duration::from_secs(20),
            run_turn(&deps, ctx, Some("go".into()), Vec::new()),
        )
        .await
        .expect("the turn ends");
        let took = started.elapsed();
        let text = llm
            .requests()
            .last()
            .map(|r| common::result_text(r, "c1"))
            .unwrap_or_default();
        (slow, text, took)
    }

    #[tokio::test]
    async fn ceiling_below_the_declared_value_clamps() {
        let slow = Slow::new(Duration::from_millis(300), Duration::from_secs(10));
        let (slow, text, took) = turn(
            "lrt-clamp",
            Some(3),
            Duration::from_secs(1),
            Duration::from_secs(30),
            slow,
        )
        .await;
        assert_eq!(
            slow.seen()[0].call_timeout,
            Some(Duration::from_secs(1)),
            "the ceiling wins over the declared 3 s"
        );
        assert_eq!(text, extended_text("lrt-clamp", 1));
        assert!(
            took < Duration::from_secs(8),
            "the call was cut at the ceiling, not run to its 10 s answer: {took:?}"
        );
    }

    #[tokio::test]
    async fn extended_timeout_text_and_counter() {
        let before = counter("lrt-ext", true);
        let slow = Slow::new(Duration::from_millis(300), Duration::from_secs(4));
        let (_, text, _) = turn(
            "lrt-ext",
            Some(1),
            Duration::from_secs(5),
            Duration::from_secs(30),
            slow,
        )
        .await;
        assert_eq!(text, extended_text("lrt-ext", 1));
        assert_eq!(
            counter("lrt-ext", true) - before,
            1,
            "one extended timeout counted"
        );
        assert_eq!(counter("lrt-ext", false), 0, "and no default one");
    }

    #[tokio::test]
    async fn default_timeout_text_is_unchanged() {
        let before = counter("lrt-def", false);
        let slow = Slow::new(Duration::from_millis(300), Duration::from_secs(2));
        let (slow, text, _) = turn(
            "lrt-def",
            None,
            Duration::from_secs(5),
            Duration::from_secs(30),
            slow,
        )
        .await;
        assert_eq!(text, PLAIN_TIMEOUT.replace("{C}", "lrt-def"));
        assert_eq!(
            slow.seen()[0].call_timeout,
            Some(Duration::from_millis(300)),
            "the client default, not clamped or lengthened"
        );
        assert_eq!(counter("lrt-def", false) - before, 1);
        assert_eq!(counter("lrt-def", true), 0);
    }

    #[tokio::test]
    async fn turn_clamps_an_extended_call_to_the_turn_deadline() {
        let slow = Slow::new(Duration::from_millis(300), Duration::ZERO);
        let (slow, _, _) = turn(
            "lrt-turn",
            Some(20),
            Duration::from_secs(60),
            Duration::from_secs(5),
            slow,
        )
        .await;
        let t = slow.seen()[0]
            .call_timeout
            .expect("a timeout is always set");
        assert!(
            t > Duration::from_millis(300) && t <= Duration::from_secs(5),
            "cut to what the turn has left, not 20 s: {t:?}"
        );
    }

    #[tokio::test]
    async fn a_call_with_no_declared_value_is_not_clamped_by_the_turn_deadline() {
        // The client default (2 s) is above what the 1.2 s turn has left: a default call is never shortened.
        let slow = Slow::new(Duration::from_secs(2), Duration::ZERO);
        let (slow, _, _) = turn(
            "lrt-noclamp",
            None,
            Duration::from_secs(60),
            Duration::from_millis(1200),
            slow,
        )
        .await;
        assert_eq!(slow.seen()[0].call_timeout, Some(Duration::from_secs(2)));
    }

    #[tokio::test]
    async fn a_turn_call_carries_no_progress_task() {
        let slow = Slow::new(Duration::from_millis(300), Duration::ZERO);
        let (slow, _, _) = turn(
            "lrt-fg",
            Some(2),
            Duration::from_secs(60),
            Duration::from_secs(30),
            slow,
        )
        .await;
        assert_eq!(slow.seen()[0].progress_task, None);
    }

    #[tokio::test]
    async fn delegation_outlives_the_extended_call() {
        let slow = Slow::new(Duration::from_millis(300), Duration::ZERO);
        let (slow, _, _) = turn(
            "lrt-del",
            Some(4),
            Duration::from_secs(60),
            Duration::from_secs(30),
            slow,
        )
        .await;
        let seen = slow.seen().remove(0);
        assert_eq!(seen.call_timeout, Some(Duration::from_secs(4)));
        let exp = seen
            .delegation_exp
            .expect("the capability uses the llm gateway, so it gets a delegation");
        // `exp` has whole-second resolution (one second of truncation). The token was minted after the capability was built and before the
        // call saw it, so its lifetime from the mint lies between these two bounds: at least the call timeout + 5 s, and (the upper
        // bound proves the TTL is derived from the effective timeout, not the 120 s default) at most the call timeout + 5 s.
        assert!(
            exp - slow.created >= 4 + 5 - 1,
            "the delegation lives at least the call timeout + 5 s: {}",
            exp - slow.created
        );
        assert!(
            exp - seen.unix_now <= 4 + 5,
            "and not for the default 125 s: {}",
            exp - seen.unix_now
        );
    }

    /// A background run (deadline 30 s, the shortest allowed) whose model calls `echo__slow` once.
    async fn background_run(declared: u32) -> (Arc<Slow>, Uuid) {
        let slow = Slow::new(Duration::from_millis(300), Duration::ZERO);
        let w = cbr_world::world_opts(Opts {
            events: vec![
                common::tool_call("c1", "echo__slow", serde_json::json!({})),
                cbr_world::reply("REPORT"),
            ],
            limits: Some(AgentRunLimits::default()),
            client: Some(slow.clone()),
            tool_timeout_max: Some(Duration::from_secs(600)),
            ..Opts::default()
        })
        .await;
        *slow.keyring.lock().unwrap() = w.deps.keyring.clone();
        sqlx::query("UPDATE capability_manifest SET tool_timeouts = $1 WHERE name = 'echo'")
            .bind(serde_json::json!({ "slow": declared }))
            .execute(&w.pool)
            .await
            .unwrap();
        let mut request = cbr_world::request(&w, "go");
        request.deadline_seconds = Some(30);
        let run_id = cbr_world::started(cbr_world::start(&w, request).await)
            .run
            .row
            .id;
        cbr_world::run_pending(&w).await;
        (slow, run_id)
    }

    #[tokio::test]
    async fn background_run_clamps_to_the_run_deadline() {
        let (slow, run_id) = background_run(500).await;
        let seen = slow.seen();
        assert_eq!(seen.len(), 1, "the run called the tool once");
        let t = seen[0].call_timeout.expect("a timeout is always set");
        assert!(
            t > Duration::from_secs(5) && t <= Duration::from_secs(30),
            "cut to what the run has left, not 500 s: {t:?}"
        );
        assert_eq!(
            seen[0].progress_task,
            Some(run_id),
            "a background run's call carries its run as the progress task"
        );
    }

    #[tokio::test]
    async fn parallel_capability_calls_each_get_the_timeout_and_the_progress_task() {
        let slow = Slow::new(Duration::from_millis(300), Duration::ZERO);
        let batch = vec![
            kubeclaw_coordinator::llm::StreamEvent::ToolCall {
                id: "c1".into(),
                name: "echo__slow".into(),
                arguments: serde_json::json!({"n": 1}),
            },
            kubeclaw_coordinator::llm::StreamEvent::ToolCall {
                id: "c2".into(),
                name: "echo__slow".into(),
                arguments: serde_json::json!({"n": 2}),
            },
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "tool_use".into(),
            },
        ];
        let w = cbr_world::world_opts(Opts {
            events: vec![batch, cbr_world::reply("REPORT")],
            limits: Some(AgentRunLimits::default()),
            client: Some(slow.clone()),
            tool_timeout_max: Some(Duration::from_secs(600)),
            ..Opts::default()
        })
        .await;
        *slow.keyring.lock().unwrap() = w.deps.keyring.clone();
        sqlx::query("UPDATE capability_manifest SET tool_timeouts = $1, parallel_tools = '[\"slow\"]' WHERE name = 'echo'")
            .bind(serde_json::json!({ "slow": 500 }))
            .execute(&w.pool)
            .await
            .unwrap();
        let mut request = cbr_world::request(&w, "go");
        request.deadline_seconds = Some(30);
        let run_id = cbr_world::started(cbr_world::start(&w, request).await)
            .run
            .row
            .id;
        cbr_world::run_pending(&w).await;
        let seen = slow.seen();
        assert_eq!(seen.len(), 2, "both calls of the batch were made");
        for s in &seen {
            let t = s.call_timeout.expect("a timeout is always set");
            assert!(
                t > Duration::from_secs(5) && t <= Duration::from_secs(30),
                "each call is cut to what the run has left: {t:?}"
            );
            assert_eq!(
                s.progress_task,
                Some(run_id),
                "each carries the run as its progress task"
            );
        }
    }

    #[tokio::test]
    async fn a_resumed_parked_call_keeps_its_clamp_and_its_progress_task() {
        let slow = Slow::new(Duration::from_millis(300), Duration::ZERO);
        let aw = cbr_world::approvals_world(
            Opts {
                events: vec![
                    common::tool_call("g1", "echo__slow", serde_json::json!({})),
                    cbr_world::reply("REPORT"),
                ],
                limits: Some(AgentRunLimits {
                    capability_parked_per_task: 4,
                    capability_parked_per_user: 20,
                    ..Default::default()
                }),
                client: Some(slow.clone()),
                tool_timeout_max: Some(Duration::from_secs(600)),
                ..Opts::default()
            },
            true,
        )
        .await;
        let w = &aw.w;
        *slow.keyring.lock().unwrap() = w.deps.keyring.clone();
        sqlx::query("UPDATE capability_manifest SET tool_timeouts = '{\"slow\": 500}', approval_tools = '[\"slow\"]' WHERE name = 'echo'")
            .execute(&w.pool)
            .await
            .unwrap();
        let body = serde_json::json!({"profile": "general", "task": "scan", "background": true, "deadline_seconds": 30});
        let (status, v) = aw.h.post(&aw.h.token(w), None, &body).await;
        assert_eq!(status, 202, "{v}");
        let run: Uuid = v["id"].as_str().unwrap().parse().unwrap();
        cbr_world::run_pending(w).await;
        let (status, pending) = common::approvals_world::get_as_addr(
            &aw.http,
            aw.addr,
            &aw.alice_token,
            "/v1/approvals?status=pending",
        )
        .await;
        assert_eq!(status, 200, "{pending}");
        let item = &pending["items"][0];
        assert!(slow.seen().is_empty(), "nothing ran before the decision");
        let (status, decided) = common::approvals_world::decide_as_addr(
            &aw.http,
            aw.addr,
            &aw.alice_token,
            item["id"].as_str().unwrap(),
            "approve",
            item["arguments_sha256"].as_str().unwrap(),
        )
        .await;
        assert_eq!(status, 200, "{decided}");
        cbr_world::run_pending(w).await;
        let seen = slow.seen();
        assert_eq!(seen.len(), 1, "the approved call ran once");
        let t = seen[0].call_timeout.expect("a timeout is always set");
        assert!(
            t > Duration::from_secs(10) && t <= Duration::from_secs(30),
            "cut to what the run has left, not 500 s: {t:?}"
        );
        assert_eq!(
            seen[0].progress_task,
            Some(run),
            "the resumed call reports to its run"
        );
    }
}

/// Progress a capability streams during a `tools/call` reaches the run's own task note, through a real `HttpMcpClient` and a streaming
/// capability. The progress counters are process-wide, so every test here holds `SERIAL` and asserts deltas.
mod progress {
    use super::common::cbr_world::{self, Opts};
    use super::common::{
        self, grant_both, insert_channel, insert_user, rich_deps, seed_capability_with_uses,
        RecordingSink,
    };
    use async_trait::async_trait;
    use axum::body::{Body, Bytes};
    use axum::extract::State;
    use axum::http::{header, HeaderValue, Method, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::Router;
    use kubeclaw_coordinator::capability::progress::{DbProgressSink, ProgressSink, ProgressWrite};
    use kubeclaw_coordinator::llm::FakeLlm;
    use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
    use kubeclaw_coordinator::turn::run_turn;
    use kubeclaw_coordinator::HttpMcpClient;
    use serde_json::{json, Value};
    use sqlx::PgPool;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Clone)]
    enum Ev {
        /// A progress notification; `token_shift` moves its token away from the request id.
        Progress {
            message: Option<&'static str>,
            progress: f64,
            total: Option<f64>,
            token_shift: u64,
        },
        Sleep(Duration),
        Answer,
    }

    fn note(message: &'static str, progress: f64) -> Ev {
        Ev::Progress {
            message: Some(message),
            progress,
            total: None,
            token_shift: 0,
        }
    }

    fn frame(v: &Value) -> Bytes {
        Bytes::from(format!("data: {v}\n\n"))
    }

    fn json_response(v: Value) -> Response {
        ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
    }

    async fn handle(State(script): State<Arc<Vec<Ev>>>, method: Method, body: Bytes) -> Response {
        if method == Method::DELETE {
            return StatusCode::OK.into_response();
        }
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let id = v.get("id").cloned().unwrap_or(Value::Null);
        match v.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                let mut r = json_response(json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                    "serverInfo": {"name": "stub", "version": "1"}}}));
                r.headers_mut()
                    .insert("mcp-session-id", HeaderValue::from_static("sess-1"));
                r
            }
            Some(m) if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
            Some("tools/list") => {
                json_response(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                {"name": "scan", "description": "scan tool", "inputSchema": {"type": "object"}}]}}))
            }
            Some("tools/call") => {
                let token = v["params"]["_meta"]["progressToken"].as_u64().unwrap_or(0);
                let stream = futures::stream::unfold(0usize, move |mut i| {
                    let script = script.clone();
                    let id = id.clone();
                    async move {
                        while i < script.len() {
                            let ev = script[i].clone();
                            i += 1;
                            match ev {
                                Ev::Sleep(d) => tokio::time::sleep(d).await,
                                Ev::Progress {
                                    message,
                                    progress,
                                    total,
                                    token_shift,
                                } => {
                                    let mut params = json!({"progressToken": token + token_shift, "progress": progress});
                                    if let Some(t) = total {
                                        params["total"] = json!(t);
                                    }
                                    if let Some(m) = message {
                                        params["message"] = json!(m);
                                    }
                                    let n = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": params});
                                    return Some((Ok::<_, std::io::Error>(frame(&n)), i));
                                }
                                Ev::Answer => {
                                    let r = json!({"jsonrpc": "2.0", "id": id, "result": {
                                        "content": [{"type": "text", "text": "scan-done"}], "isError": false}});
                                    return Some((Ok(frame(&r)), i));
                                }
                            }
                        }
                        None
                    }
                });
                let mut r = Response::new(Body::from_stream(stream));
                r.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                r
            }
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    async fn stub(script: Vec<Ev>) -> String {
        let app = Router::new().fallback(handle).with_state(Arc::new(script));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        format!("http://{addr}/mcp")
    }

    /// The client is built before the world (which owns the pool): the sink finds the pool once it exists.
    struct Deferred(Arc<tokio::sync::OnceCell<PgPool>>);

    #[async_trait]
    impl ProgressSink for Deferred {
        async fn record(&self, task: Uuid, note: &str) -> ProgressWrite {
            let pool = self.0.get().expect("the world exists").clone();
            DbProgressSink { pool }.record(task, note).await
        }
    }

    fn counter(outcome: &str) -> i64 {
        let mut out = String::new();
        kubeclaw_coordinator::capability::metrics::render(&mut out);
        let prefix = format!("kubeclaw_capability_progress_total{{outcome=\"{outcome}\"}} ");
        out.lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .map_or(0, |n| n.trim().parse().unwrap())
    }

    struct Counts(i64, i64, i64);

    impl Counts {
        fn now() -> Self {
            Counts(
                counter("recorded"),
                counter("debounced"),
                counter("dropped"),
            )
        }
        /// (recorded, debounced, dropped) since `self`.
        fn since(&self) -> (i64, i64, i64) {
            let n = Counts::now();
            (n.0 - self.0, n.1 - self.1, n.2 - self.2)
        }
    }

    struct Scan {
        w: cbr_world::W,
        run: Uuid,
        took: Duration,
    }

    /// A background run whose model calls `echo__scan` once against a capability that plays `script`.
    async fn scan_run(script: Vec<Ev>, client_timeout: Duration) -> Scan {
        scan_run_with(script, client_timeout, None, None).await
    }

    /// `scan_run` with its own sink (default: the database) and debounce window (default: 10 s).
    async fn scan_run_with(
        script: Vec<Ev>,
        client_timeout: Duration,
        sink: Option<Arc<dyn ProgressSink>>,
        window: Option<Duration>,
    ) -> Scan {
        let endpoint = stub(script).await;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        let sink = sink.unwrap_or_else(|| Arc::new(Deferred(cell.clone())));
        let mut client = HttpMcpClient::new(client_timeout).with_progress_sink(sink);
        if let Some(window) = window {
            client = client.with_progress_window(window);
        }
        let client = Arc::new(client);
        let w = cbr_world::world_opts(Opts {
            events: vec![
                common::tool_call("c1", "echo__scan", json!({})),
                cbr_world::reply("REPORT"),
            ],
            limits: Some(AgentRunLimits::default()),
            client: Some(client),
            ..Opts::default()
        })
        .await;
        let _ = cell.set(w.pool.clone());
        sqlx::query("UPDATE capability_manifest SET endpoint = $1 WHERE name = 'echo'")
            .bind(&endpoint)
            .execute(&w.pool)
            .await
            .unwrap();
        let mut request = cbr_world::request(&w, "go");
        request.deadline_seconds = Some(30);
        let run = cbr_world::started(cbr_world::start(&w, request).await)
            .run
            .row
            .id;
        let started = Instant::now();
        cbr_world::run_pending(&w).await;
        Scan {
            w,
            run,
            took: started.elapsed(),
        }
    }

    async fn stored_note(w: &cbr_world::W, run: Uuid) -> Option<String> {
        sqlx::query_scalar("SELECT progress_note FROM task WHERE id = $1")
            .bind(run)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    }

    fn tool_result(w: &cbr_world::W) -> String {
        w.llm
            .requests()
            .last()
            .map(|r| common::result_text(r, "c1"))
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn progress_reaches_the_run_task_note() {
        let _s = SERIAL.lock().await;
        let s = scan_run(
            vec![
                note("step 1", 1.0),
                note("step 2", 2.0),
                note("step 3", 3.0),
                Ev::Answer,
            ],
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            stored_note(&s.w, s.run).await.as_deref(),
            Some("scan: step 1")
        );
        let at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT progress_at FROM task WHERE id = $1")
                .bind(s.run)
                .fetch_one(&s.w.pool)
                .await
                .unwrap();
        assert!(at.is_some());
        let h = cbr_world::serve(&s.w, |st| st, true).await;
        let (status, _, v) = cbr_world::get_run(&s.w, &h, &cbr_world::run_path(s.run)).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["progress"]["note"], "scan: step 1", "{v}");
        assert!(v["progress"]["at"].is_string(), "{v}");
        let seen = tool_result(&s.w);
        assert!(seen.contains("scan-done"), "the run got the answer: {seen}");
        assert!(
            !seen.contains("step"),
            "the model never sees progress: {seen}"
        );
    }

    /// A capability-started run without `approvals: true` (so it can park nothing): the progress note is written AND a registry
    /// background tool runs in-line, in the same run.
    #[tokio::test]
    async fn background_run_without_approvals_still_records_progress_and_runs_inline_tools() {
        let _s = SERIAL.lock().await;
        let endpoint = stub(vec![note("only", 1.0), Ev::Answer]).await;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        let client = Arc::new(
            HttpMcpClient::new(Duration::from_secs(5))
                .with_progress_sink(Arc::new(Deferred(cell.clone()))),
        );
        let w = cbr_world::world_opts(Opts {
            events: vec![
                common::tool_call("c1", "echo__scan", json!({})),
                common::tool_call("c2", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            limits: Some(AgentRunLimits::default()),
            client: Some(client),
            ..Opts::default()
        })
        .await;
        let _ = cell.set(w.pool.clone());
        sqlx::query("UPDATE capability_manifest SET endpoint = $1 WHERE name = 'echo'")
            .bind(&endpoint)
            .execute(&w.pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE tool_manifest SET background_deadline_seconds = 900 WHERE name = 'plain'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        let mut request = cbr_world::request(&w, "go");
        request.deadline_seconds = Some(1800);
        assert!(!request.approvals, "a capability start without approvals");
        let run = cbr_world::started(cbr_world::start(&w, request).await)
            .run
            .row
            .id;
        cbr_world::run_pending(&w).await;
        let approvals = cbr_world::count(&w.pool, "SELECT count(*) FROM approval_request").await;
        assert_eq!(approvals, 0, "no approval was involved");
        assert_eq!(
            stored_note(&w, run).await.as_deref(),
            Some("scan: only"),
            "the progress half"
        );
        assert_eq!(
            w.jobs.timeouts_for("plain"),
            [900],
            "the in-line half: the Job ran"
        );
        let last = w.llm.requests().last().cloned().unwrap();
        assert_eq!(common::result_text(&last, "c2"), "ok");
    }

    #[tokio::test]
    async fn progress_is_debounced_to_one_write_per_window() {
        let _s = SERIAL.lock().await;
        let before = Counts::now();
        let s = scan_run(
            vec![note("a", 1.0), note("b", 2.0), note("c", 3.0), Ev::Answer],
            Duration::from_secs(5),
        )
        .await;
        let (recorded, debounced, dropped) = before.since();
        assert_eq!(recorded, 1, "the first is written at once");
        assert_eq!(
            debounced, 2,
            "b is replaced by c, and c is held at call end: each is counted debounced (LT17)"
        );
        assert_eq!(dropped, 0);
        assert_eq!(
            recorded + debounced + dropped,
            3,
            "every message is counted exactly once"
        );
        assert_eq!(stored_note(&s.w, s.run).await.as_deref(), Some("scan: a"));
    }

    #[tokio::test]
    async fn progress_for_another_token_is_ignored() {
        let _s = SERIAL.lock().await;
        let before = Counts::now();
        let other = Ev::Progress {
            message: Some("foreign"),
            progress: 1.0,
            total: None,
            token_shift: 1000,
        };
        let s = scan_run(vec![other, Ev::Answer], Duration::from_secs(5)).await;
        assert_eq!(
            before.since(),
            (0, 0, 1),
            "an ignored notification is counted dropped, never written"
        );
        assert_eq!(stored_note(&s.w, s.run).await, None);
    }

    #[tokio::test]
    async fn progress_note_is_cleared_of_control_characters() {
        let _s = SERIAL.lock().await;
        let s = scan_run(
            vec![note("a\nb\u{85}c\u{2028}d", 1.0), Ev::Answer],
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            stored_note(&s.w, s.run).await.as_deref(),
            Some("scan: a b c d")
        );
    }

    #[tokio::test]
    async fn progress_without_a_message_uses_the_numbers() {
        let _s = SERIAL.lock().await;
        let n = Ev::Progress {
            message: None,
            progress: 3.0,
            total: Some(10.0),
            token_shift: 0,
        };
        let s = scan_run(vec![n, Ev::Answer], Duration::from_secs(5)).await;
        assert_eq!(
            stored_note(&s.w, s.run).await.as_deref(),
            Some("scan: 3 of 10")
        );
    }

    /// Records every note with the time it arrived; optionally takes `delay` to answer.
    struct Recording {
        seen: std::sync::Mutex<Vec<(String, Instant)>>,
        delay: Duration,
    }

    #[async_trait]
    impl ProgressSink for Recording {
        async fn record(&self, _task: Uuid, note: &str) -> ProgressWrite {
            self.seen
                .lock()
                .unwrap()
                .push((note.to_string(), Instant::now()));
            tokio::time::sleep(self.delay).await;
            ProgressWrite::Recorded
        }
    }

    fn recording(delay: Duration) -> Arc<Recording> {
        Arc::new(Recording {
            seen: Default::default(),
            delay,
        })
    }

    #[tokio::test]
    async fn a_held_note_is_written_while_the_call_runs_not_at_its_end() {
        let _s = SERIAL.lock().await;
        let before = Counts::now();
        let sink = recording(Duration::ZERO);
        // a at once, b held; the answer comes 6 s later, well past a 1 s window (plus the 0.5 s margin).
        let script = vec![
            note("a", 1.0),
            note("b", 2.0),
            Ev::Sleep(Duration::from_secs(6)),
            Ev::Answer,
        ];
        scan_run_with(
            script,
            Duration::from_secs(10),
            Some(sink.clone()),
            Some(Duration::from_secs(1)),
        )
        .await;
        let seen = sink.seen.lock().unwrap().clone();
        let notes: Vec<&str> = seen.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            notes,
            ["scan: a", "scan: b"],
            "the latest held note was flushed before the call ended"
        );
        let gap = seen[1].1 - seen[0].1;
        assert!(
            gap >= Duration::from_millis(1400) && gap < Duration::from_secs(4),
            "b came about one window (and the margin) after a, not at the answer: {gap:?}"
        );
        assert_eq!(before.since(), (2, 0, 0));
    }

    #[tokio::test]
    async fn a_slow_sink_drops_the_note_and_the_call_still_completes() {
        let _s = SERIAL.lock().await;
        let before = Counts::now();
        let sink = recording(Duration::from_secs(25));
        let s = scan_run_with(
            vec![note("a", 1.0), Ev::Answer],
            Duration::from_secs(10),
            Some(sink),
            None,
        )
        .await;
        assert!(
            tool_result(&s.w).contains("scan-done"),
            "the call completed"
        );
        assert!(
            s.took >= Duration::from_secs(2),
            "the write was waited for up to 2 s: {:?}",
            s.took
        );
        assert!(
            s.took < Duration::from_secs(12),
            "and no longer, not the sink's 25 s: {:?}",
            s.took
        );
        assert_eq!(before.since(), (0, 0, 1), "counted dropped");
    }

    #[tokio::test]
    async fn a_foreground_agent_run_drops_progress_and_writes_no_note() {
        let _s = SERIAL.lock().await;
        let endpoint = stub(vec![note("alpha", 1.0), note("beta", 2.0), Ev::Answer]).await;
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let principal = insert_user(&pool, "alice").await;
        insert_channel(&pool, "chan-1").await;
        seed_capability_with_uses(&pool, "echo", &endpoint, json!({"llm": true})).await;
        for r in [
            "capability:echo",
            "tool:kubeclaw/run_agent",
            "agent:general",
        ] {
            grant_both(&pool, &principal, "chan-1", r).await;
        }
        let client = Arc::new(
            HttpMcpClient::new(Duration::from_secs(5))
                .with_progress_sink(Arc::new(DbProgressSink { pool: pool.clone() })),
        );
        let llm = Arc::new(FakeLlm::scripted(vec![
            common::tool_call(
                "p1",
                "kubeclaw/run_agent",
                json!({"profile": "general", "task": "scan"}),
            ),
            common::tool_call("r1", "echo__scan", json!({})),
            common::done(),
            common::done(),
        ]));
        let mut deps = rich_deps(
            pool.clone(),
            llm.clone(),
            client,
            Arc::new(RecordingSink::default()),
        );
        deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(30)));
        let ctx = common::turn_ctx(&pool, principal, "chan-1", "thread-1").await;
        let before = Counts::now();
        let _ = tokio::time::timeout(
            Duration::from_secs(20),
            run_turn(&deps, ctx, Some("go".into()), Vec::new()),
        )
        .await
        .expect("the turn ends");
        let runs: i64 =
            sqlx::query_scalar("SELECT count(*) FROM agent_run WHERE mode = 'foreground'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(runs, 1, "the foreground run ran and called the tool");
        assert_eq!(before.since(), (0, 0, 2), "both progress messages dropped");
        let notes: i64 =
            sqlx::query_scalar("SELECT count(*) FROM task WHERE progress_note IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(notes, 0);
    }

    #[tokio::test]
    async fn progress_does_not_extend_the_timeout() {
        let _s = SERIAL.lock().await;
        // Progress every 100 ms for 12 s and no answer; the call's timeout is the client's 1 s.
        let mut script = Vec::new();
        for i in 0..120 {
            script.push(note("tick", i as f64));
            script.push(Ev::Sleep(Duration::from_millis(100)));
        }
        let s = scan_run(script, Duration::from_secs(1)).await;
        assert_eq!(
            tool_result(&s.w),
            "capability tool echo__scan failed: timeout"
        );
        assert!(
            s.took < Duration::from_secs(8),
            "cut at the call timeout, not at the end of the 12 s stream: {:?}",
            s.took
        );
    }

    #[tokio::test]
    async fn foreground_run_and_turn_drop_progress_and_count_it() {
        let _s = SERIAL.lock().await;
        let endpoint = stub(vec![note("alpha", 1.0), note("beta", 2.0), Ev::Answer]).await;
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let principal = insert_user(&pool, "alice").await;
        insert_channel(&pool, "chan-1").await;
        seed_capability_with_uses(&pool, "echo", &endpoint, json!({"llm": true})).await;
        grant_both(&pool, &principal, "chan-1", "capability:echo").await;
        let cell = Arc::new(tokio::sync::OnceCell::new());
        cell.set(pool.clone()).unwrap();
        let client = Arc::new(
            HttpMcpClient::new(Duration::from_secs(5)).with_progress_sink(Arc::new(Deferred(cell))),
        );
        let llm = Arc::new(FakeLlm::scripted(vec![
            common::tool_call("c1", "echo__scan", json!({})),
            common::done(),
        ]));
        let mut deps = rich_deps(
            pool.clone(),
            llm.clone(),
            client,
            Arc::new(RecordingSink::default()),
        );
        deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(30)));
        let ctx = common::turn_ctx(&pool, principal, "chan-1", "thread-1").await;
        let before = Counts::now();
        let _ = tokio::time::timeout(
            Duration::from_secs(20),
            run_turn(&deps, ctx, Some("go".into()), Vec::new()),
        )
        .await
        .expect("the turn ends");
        assert_eq!(
            before.since(),
            (0, 0, 2),
            "two progress messages dropped, nothing written"
        );
        let seen = llm
            .requests()
            .last()
            .map(|r| common::result_text(r, "c1"))
            .unwrap_or_default();
        assert!(
            seen.contains("scan-done") && !seen.contains("alpha"),
            "{seen}"
        );
        let notes: i64 =
            sqlx::query_scalar("SELECT count(*) FROM task WHERE progress_note IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(notes, 0);
    }

    #[tokio::test]
    async fn the_db_sink_maps_store_outcomes() {
        let w = cbr_world::world(vec![]).await;
        let run = cbr_world::child(&w, "scan").await;
        let sink = DbProgressSink {
            pool: w.pool.clone(),
        };
        // A note the table refuses (201 characters) is a failure, not a panic or a silent success.
        assert_eq!(
            sink.record(run, &"x".repeat(201)).await,
            ProgressWrite::Failed
        );
        assert_eq!(
            sink.record(run, "scan: 1 of 2").await,
            ProgressWrite::Recorded
        );
        assert_eq!(
            sink.record(run, "scan: 2 of 2").await,
            ProgressWrite::RateLimited
        );
        assert_eq!(
            sink.record(Uuid::new_v4(), "scan: 1").await,
            ProgressWrite::NotRunning
        );
    }
}

/// A background registry tool runs in-line in a background run, through the fake runner, which records the timeout of each call and
/// whether its future was dropped (the real runner deletes the Job then).
mod inline {
    use super::common::cbr_world::{self, Opts};
    use super::common::{self, grant_both, insert_background_tool, insert_tool};
    use kubeclaw_coordinator::capability::health::CapabilityHealth;
    use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
    use kubeclaw_coordinator::turn::agent::{effective_tools, tool_call_profile, EffectiveRules};
    use kubeclaw_coordinator::turn::control::AgentRunLimits;
    use kubeclaw_coordinator::turn::run_turn;
    use kubeclaw_coordinator::turn::tools::visible_tool_list;
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use uuid::Uuid;

    const SUFFIX: &str =
        " (runs in the background: returns a task id now; the result arrives later as a follow-up)";
    const REFUSAL: &str = "This tool needs more run time than is left; it was not started.";

    fn answer(text: &str) -> JobResult {
        JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
    }

    fn jobs(extra: &[(&str, JobResult)]) -> Arc<FakeJobRunner> {
        let mut canned = HashMap::from([("plain".to_string(), answer("ok"))]);
        for (n, r) in extra {
            canned.insert((*n).to_string(), r.clone());
        }
        Arc::new(FakeJobRunner::new(canned))
    }

    async fn bg_world(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Arc<FakeJobRunner>,
        poll: Option<Duration>,
    ) -> cbr_world::W {
        bg_world_with(
            events,
            jobs,
            Opts {
                poll,
                ..Opts::default()
            },
        )
        .await
    }

    /// `bg_world` with more options (`events`, `limits` and `jobs` are set here).
    async fn bg_world_with(
        events: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>,
        jobs: Arc<FakeJobRunner>,
        opts: Opts,
    ) -> cbr_world::W {
        let w = cbr_world::world_opts(Opts {
            events,
            limits: Some(AgentRunLimits::default()),
            jobs: Some(jobs),
            ..opts
        })
        .await;
        sqlx::query(
            "UPDATE tool_manifest SET background_deadline_seconds = 900 WHERE name = 'plain'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        w
    }

    /// Starts a background run (`approvals` false) with `deadline` seconds and returns its id.
    async fn start(w: &cbr_world::W, deadline: u64) -> Uuid {
        let mut request = cbr_world::request(w, "go");
        request.deadline_seconds = Some(deadline);
        cbr_world::started(cbr_world::start(w, request).await)
            .run
            .row
            .id
    }

    fn result(w: &cbr_world::W, id: &str) -> String {
        common::result_text(w.llm.requests().last().unwrap(), id)
    }

    fn offered(w: &cbr_world::W) -> Vec<(String, String)> {
        w.llm.requests()[0]
            .tools
            .iter()
            .map(|t| (t.name.clone(), t.description.clone()))
            .collect()
    }

    async fn task_rows(w: &cbr_world::W) -> i64 {
        cbr_world::count(&w.pool, "SELECT count(*) FROM task").await
    }

    #[tokio::test]
    async fn background_tool_runs_in_line_in_a_background_run() {
        let w = bg_world(
            vec![
                common::tool_call("c1", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[]),
            None,
        )
        .await;
        let run = start(&w, 1800).await;
        let tasks = task_rows(&w).await;
        cbr_world::run_pending(&w).await;
        assert_eq!(result(&w, "c1"), "ok", "the run received the tool result");
        assert_eq!(
            w.jobs.timeouts_for("plain"),
            [900],
            "the Job ran with the manifest deadline, not the 30 s of the row"
        );
        assert!(
            w.jobs.started().is_empty(),
            "task::background::start was not called"
        );
        assert_eq!(task_rows(&w).await, tasks, "no task row was created");
        let status: String = sqlx::query_scalar("SELECT status FROM task WHERE id = $1")
            .bind(run)
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(status, "completed");
        let plain = offered(&w)
            .into_iter()
            .find(|(n, _)| n == "plain")
            .expect("the tool is offered to the run");
        assert!(
            !plain.1.contains("runs in the background") && !plain.1.ends_with(SUFFIX),
            "{}",
            plain.1
        );
    }

    #[tokio::test]
    async fn inline_tool_is_bounded_by_the_run_time_left() {
        let w = bg_world(
            vec![
                common::tool_call("c1", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[]),
            None,
        )
        .await;
        sqlx::query(
            "UPDATE tool_manifest SET background_deadline_seconds = 3600 WHERE name = 'plain'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        start(&w, 60).await;
        cbr_world::run_pending(&w).await;
        let t = w.jobs.timeouts_for("plain");
        assert_eq!(t.len(), 1);
        assert!((50..=60).contains(&t[0]), "cut to the run time left: {t:?}");
    }

    #[tokio::test]
    async fn reporting_background_tool_stays_excluded() {
        let w = bg_world(
            vec![
                common::tool_call("c1", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[]),
            None,
        )
        .await;
        sqlx::query("UPDATE tool_manifest SET background_reporting = true WHERE name = 'plain'")
            .execute(&w.pool)
            .await
            .unwrap();
        start(&w, 1800).await;
        cbr_world::run_pending(&w).await;
        assert!(
            offered(&w).iter().all(|(n, _)| n != "plain"),
            "a reporting tool is not offered"
        );
        assert!(w.jobs.timeouts_for("plain").is_empty(), "no Job ran");
        assert!(w.jobs.started().is_empty(), "no background Job started");
    }

    #[tokio::test]
    async fn foreground_run_never_gets_a_background_tool() {
        let w = bg_world(
            vec![
                common::tool_call(
                    "p1",
                    "kubeclaw/run_agent",
                    json!({"profile": "general", "task": "scan"}),
                ),
                cbr_world::reply("REPORT"),
                common::done(),
            ],
            jobs(&[]),
            None,
        )
        .await;
        for r in ["tool:kubeclaw/run_agent", "agent:general"] {
            grant_both(&w.pool, &w.alice, "chan-1", r).await;
        }
        let llm = w.llm.clone();
        let ctx = common::turn_ctx(&w.pool, w.alice, "chan-1", "thread-9").await;
        let _ = tokio::time::timeout(
            Duration::from_secs(20),
            run_turn(&w.deps, ctx, Some("go".into()), Vec::new()),
        )
        .await
        .expect("the turn ends");
        let requests = llm.requests();
        // The turn's own request offers the tool; the foreground run's request (the second) does not.
        assert!(
            requests[0].tools.iter().any(|t| t.name == "plain"),
            "the turn is offered it as a background tool"
        );
        let child = requests
            .iter()
            .find(|r| r.tools.iter().all(|t| t.name != "kubeclaw/run_agent"))
            .expect("the run's request");
        assert!(
            child.tools.iter().all(|t| t.name != "plain"),
            "a foreground run is never offered a background tool"
        );
        assert!(w.jobs.timeouts_for("plain").is_empty());
    }

    #[tokio::test]
    async fn direct_tool_call_never_gets_a_background_tool() {
        let w = bg_world(vec![], jobs(&[]), None).await;
        let ctx = common::turn_ctx(&w.pool, w.alice, "chan-1", "thread-9").await;
        let listed = visible_tool_list(
            &w.pool,
            w.deps.policy.as_ref(),
            &ctx,
            &w.deps.builtins,
            w.deps.capabilities.as_ref(),
            w.deps.keyring.as_ref(),
            Duration::from_secs(60),
            &CapabilityHealth::disabled(),
        )
        .await
        .expect("visible tools");
        assert!(
            listed.iter().any(|t| t.name == "plain"),
            "the caller can see the tool"
        );
        let profile = tool_call_profile("plain");
        for approvals in [false, true] {
            let rules = EffectiveRules {
                approval_reachable: approvals,
                ..EffectiveRules::default()
            };
            assert!(
                effective_tools(&listed, w.jobs.as_ref(), &profile, rules).is_empty(),
                "a direct call is not offered it (approvals {approvals})"
            );
        }
        let rules = EffectiveRules {
            inline_background: true,
            ..EffectiveRules::default()
        };
        assert_eq!(
            effective_tools(&listed, w.jobs.as_ref(), &profile, rules),
            ["plain"],
            "twin: only the in-line flag brings it back"
        );
    }

    #[tokio::test]
    async fn inline_tool_with_little_run_time_is_refused_fixed_text() {
        let w = bg_world(
            vec![
                common::tool_call("c1", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[]),
            None,
        )
        .await;
        let run = start(&w, 1800).await;
        // Only the run's own time bounds the call: just under the 10 s minimum is left when it begins (and not so little that the run itself expires first).
        sqlx::query("UPDATE task SET deadline_at = now() + interval '9 seconds' WHERE id = $1")
            .bind(run)
            .execute(&w.pool)
            .await
            .unwrap();
        cbr_world::run_pending(&w).await;
        assert_eq!(result(&w, "c1"), REFUSAL);
        assert!(
            w.jobs.timeouts_for("plain").is_empty(),
            "the runner saw no Job"
        );
        assert!(w.jobs.started().is_empty());
    }

    #[tokio::test]
    async fn a_background_tool_that_mounts_volumes_is_not_offered_and_creates_nothing() {
        let w = bg_world(
            vec![
                common::tool_call("c1", "vol", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[("vol", answer("never"))]),
            None,
        )
        .await;
        insert_background_tool(&w.pool, "vol", 600, json!([])).await;
        sqlx::query("UPDATE tool_manifest SET volumes = $1 WHERE name = 'vol'")
            .bind(json!([{"class": "scratch", "path": "/data"}]))
            .execute(&w.pool)
            .await
            .unwrap();
        grant_both(&w.pool, &w.alice, "chan-1", "tool:vol").await;
        start(&w, 1800).await;
        let tasks = task_rows(&w).await;
        cbr_world::run_pending(&w).await;
        let names: Vec<String> = offered(&w).into_iter().map(|(n, _)| n).collect();
        assert!(
            names.contains(&"plain".to_string()) && !names.contains(&"vol".to_string()),
            "a background tool with volumes is not offered in-line: {names:?}"
        );
        assert!(w.jobs.timeouts_for("vol").is_empty(), "no Job ran");
        assert!(w.jobs.started().is_empty(), "no background Job started");
        assert_eq!(task_rows(&w).await, tasks, "no task row was created");
        assert_eq!(
            cbr_world::count(&w.pool, "SELECT count(*) FROM managed_volume").await,
            0,
            "no volume lease was taken"
        );
    }

    #[tokio::test]
    async fn an_inline_tool_is_not_counted_against_the_background_job_cap() {
        // One running background Job fills a cap of 1; the in-line call still runs and creates no Job row.
        let w = bg_world_with(
            vec![
                common::tool_call("c1", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[]),
            Opts {
                max_jobs: Some(1),
                ..Opts::default()
            },
        )
        .await;
        common::create_job_row(&w.pool, w.alice, "chan-1", "thread-9", "plain", None).await;
        start(&w, 1800).await;
        let tasks = task_rows(&w).await;
        cbr_world::run_pending(&w).await;
        assert_eq!(
            result(&w, "c1"),
            "ok",
            "the in-line call ran although the cap is full"
        );
        assert_eq!(w.jobs.timeouts_for("plain"), [900]);
        assert_eq!(task_rows(&w).await, tasks, "and created no task row");
    }

    #[tokio::test]
    async fn a_tool_registered_after_admission_is_not_offered_to_the_run() {
        let w = bg_world(
            vec![
                common::tool_call("c1", "late", json!({})),
                cbr_world::reply("REPORT"),
            ],
            jobs(&[("late", answer("late-ok"))]),
            None,
        )
        .await;
        start(&w, 1800).await;
        // Registered and granted after admission: the run's stored names do not list it.
        insert_background_tool(&w.pool, "late", 600, json!([])).await;
        grant_both(&w.pool, &w.alice, "chan-1", "tool:late").await;
        cbr_world::run_pending(&w).await;
        let names: Vec<String> = offered(&w).into_iter().map(|(n, _)| n).collect();
        assert!(
            names.contains(&"plain".to_string()) && !names.contains(&"late".to_string()),
            "{names:?}"
        );
        assert!(w.jobs.timeouts_for("late").is_empty());
    }

    /// Tool output rules matching both `plain` (the in-line background tool) and `twin` (a plain foreground tool).
    fn output_rules() -> Arc<kubeclaw_coordinator::output_rules::OutputRules> {
        use kubeclaw_store::tool_output_rule::{Matcher, ToolOutputRule};
        let rule = |name: &str, kind: &str, value: &str, action: &str, label: Option<&str>| {
            ToolOutputRule {
                name: name.to_string(),
                matcher: Matcher {
                    kind: kind.to_string(),
                    value: value.to_string(),
                },
                action: action.to_string(),
                tools: vec!["*".to_string()],
                label: label.map(str::to_string),
                rich: "keep".to_string(),
                enabled: true,
                apply_to_nested: false,
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            }
        };
        let rules = kubeclaw_coordinator::output_rules::OutputRules::empty();
        rules.install_rows(vec![
            rule("key", "regex", "sk-live-[a-z0-9]+", "redact", Some("Key")),
            rule("block", "literal", "FORBIDDEN", "withhold", None),
        ]);
        rules
    }

    /// The in-line call goes through the same runner and result handling as a foreground one: the same canned output, a timeout and an exit
    /// failure give the model the same text from the background tool (in-line) and from a plain tool, and the output rules apply to it.
    /// (The 8 MiB log cap lives in the Job runner's log reader, which the fake runner does not have; the shared code path is the point here.)
    #[tokio::test]
    async fn inline_tool_output_and_failures_are_handled_like_a_foreground_tool() {
        let text = |t: &str| {
            JobResult::Ok(json!({"content": [{"type": "text", "text": t}], "isError": false}))
        };
        let cases = [
            (JobResult::Ok(json!({"value": 1})), None),
            (JobResult::Timeout, None),
            (
                JobResult::Error {
                    exit_code: 3,
                    stderr_tail: "boom".into(),
                },
                None,
            ),
            (
                text("key sk-live-abc123def456 end"),
                Some("[redacted: Key]"),
            ),
            (
                text("FORBIDDEN data"),
                Some(kubeclaw_coordinator::output_rules::WITHHELD),
            ),
        ];
        for (canned, expect) in cases {
            let w = cbr_world::world_opts(Opts {
                events: vec![
                    common::tool_call("c1", "plain", json!({})),
                    common::tool_call("c2", "twin", json!({})),
                    cbr_world::reply("REPORT"),
                ],
                limits: Some(AgentRunLimits::default()),
                jobs: Some(jobs(&[("plain", canned.clone()), ("twin", canned)])),
                output_rules: Some(output_rules()),
                ..Opts::default()
            })
            .await;
            sqlx::query(
                "UPDATE tool_manifest SET background_deadline_seconds = 900 WHERE name = 'plain'",
            )
            .execute(&w.pool)
            .await
            .unwrap();
            insert_tool(&w.pool, "twin").await;
            grant_both(&w.pool, &w.alice, "chan-1", "tool:twin").await;
            start(&w, 1800).await;
            cbr_world::run_pending(&w).await;
            let reqs = w.llm.requests();
            let inline = common::result_text(&reqs[1], "c1");
            let foreground = common::result_text(&reqs[2], "c2");
            assert_eq!(inline, foreground);
            assert!(!inline.is_empty());
            if let Some(marker) = expect {
                assert!(
                    inline.contains(marker),
                    "the rule applied to the in-line output: {inline}"
                );
                assert!(
                    !inline.contains("sk-live-abc123def456") && !inline.contains("FORBIDDEN data"),
                    "{inline}"
                );
            }
        }
    }

    #[tokio::test]
    async fn run_cancelled_mid_job_deletes_the_job() {
        let held = Arc::new(
            FakeJobRunner::new(HashMap::from([("plain".to_string(), answer("ok"))]))
                .with_hold("plain", Duration::from_secs(120)),
        );
        let w = bg_world(
            vec![
                common::tool_call("c1", "plain", json!({})),
                cbr_world::reply("REPORT"),
            ],
            held,
            Some(Duration::from_millis(100)),
        )
        .await;
        let run = start(&w, 1800).await;
        let deps = w.deps.clone();
        let pass = tokio::spawn(async move { kubeclaw_coordinator::task::agent_pass(&deps).await });
        let started = std::time::Instant::now();
        while w.jobs.timeouts_for("plain").is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the Job never started"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(w.jobs.dropped_for("plain"), 0, "still in flight");
        kubeclaw_store::task::cancel_task_system(
            &w.pool,
            kubeclaw_store::task::TaskId(run),
            "test",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(20), pass)
            .await
            .expect("the run ends")
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            w.deps.background.wait_agents_idle(),
        )
        .await
        .expect("idle");
        assert_eq!(
            w.jobs.dropped_for("plain"),
            1,
            "the call's future was dropped, which deletes the Job"
        );
    }
}

mod iterations {
    use super::common::cbr_world::{self, Opts};
    use super::common::{self, shared_log_buf};
    use super::{admin_token, get, put, spawn};
    use kubeclaw_coordinator::turn::control::AgentRunLimits;
    use kubeclaw_coordinator::turn::run_turn;
    use kubeclaw_store::agent_profile::{self, AgentProfile};
    use serde_json::json;
    use uuid::Uuid;

    async fn world(max_iterations: i32, ceiling: u32, tool_calls: usize) -> cbr_world::W {
        let mut events: Vec<_> = (0..tool_calls)
            .map(|i| common::tool_call(&format!("c{i}"), "plain", json!({})))
            .collect();
        events.push(cbr_world::reply("REPORT"));
        let w = cbr_world::world_opts(Opts {
            events,
            limits: Some(AgentRunLimits {
                max_iterations: ceiling,
                ..AgentRunLimits::default()
            }),
            ..Opts::default()
        })
        .await;
        let profile = AgentProfile {
            max_iterations,
            ..cbr_world::general()
        };
        agent_profile::put(&w.pool, &profile).await.unwrap();
        w
    }

    async fn start(w: &cbr_world::W) -> Uuid {
        let mut request = cbr_world::request(w, "go");
        request.deadline_seconds = Some(1800);
        cbr_world::started(cbr_world::start(w, request).await)
            .run
            .row
            .id
    }

    async fn status(w: &cbr_world::W) -> String {
        sqlx::query_scalar("SELECT status FROM agent_run")
            .fetch_one(&w.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn iteration_ceiling_raises_a_runs_limit() {
        let w = world(40, 50, 45).await;
        start(&w).await;
        cbr_world::run_pending(&w).await;
        let requests = w.llm.requests();
        assert_eq!(
            requests.len(),
            41,
            "40 model calls with tools, one report call"
        );
        assert!(!requests[0].tools.is_empty());
        assert!(
            requests[40].tools.is_empty(),
            "the report call offers no tools"
        );
        assert_eq!(status(&w).await, "max_iterations");
    }

    #[tokio::test]
    async fn profile_above_a_lowered_ceiling_is_clamped_with_one_warn() {
        let log = shared_log_buf();
        let w = world(40, 25, 45).await;
        let run = start(&w).await;
        cbr_world::run_pending(&w).await;
        assert_eq!(
            w.llm.requests().len(),
            26,
            "25 iterations then the report call"
        );
        assert_eq!(status(&w).await, "max_iterations");
        let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
        let warns = text
            .lines()
            .filter(|l| l.contains("above the operator ceiling") && l.contains(&run.to_string()))
            .count();
        assert_eq!(warns, 1, "one WARN for the run");
    }

    #[tokio::test]
    async fn profile_put_refuses_above_the_ceiling_and_the_view_shows_effective_max_iterations() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let addr = spawn(pool.clone()).await;
        let client = reqwest::Client::new();
        let token = admin_token(&pool, addr, &client).await;
        let url = format!("http://{addr}/admin/agent-profiles/p");
        let body = |n: i64| json!({"description": "d", "system_prompt": "s", "tools": ["*"], "max_iterations": n});
        let (s, b) = put(&client, &url, &token, &body(26)).await;
        assert_eq!(s, 400, "{b}");
        assert!(
            b.to_string()
                .contains("max_iterations must be an integer from 1 to 25"),
            "{b}"
        );
        let (s, b) = put(&client, &url, &token, &body(25)).await;
        assert_eq!(s, 201, "{b}");
        assert_eq!(b["effective_max_iterations"], 25);
        // A profile stored above the ceiling (a lowered ceiling) shows what a run would use.
        let high = AgentProfile {
            name: "p".into(),
            max_iterations: 40,
            ..cbr_world::general()
        };
        agent_profile::put(&pool, &high).await.unwrap();
        let got = get(&client, &url, &token).await;
        assert_eq!(got["max_iterations"], 40);
        assert_eq!(got["effective_max_iterations"], 25);
        let low = AgentProfile {
            max_iterations: 7,
            ..high
        };
        agent_profile::put(&pool, &low).await.unwrap();
        assert_eq!(
            get(&client, &url, &token).await["effective_max_iterations"],
            7
        );
    }

    #[tokio::test]
    async fn conversation_turn_cap_stays_25() {
        let w = world(10, 100, 30).await;
        let ctx = common::turn_ctx(&w.pool, w.alice, "chan-1", "thread-cap").await;
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_turn(&w.deps, ctx, Some("go".into()), Vec::new()),
        )
        .await
        .expect("the turn ends");
        assert_eq!(
            w.llm.requests().len(),
            kubeclaw_coordinator::turn::MAX_TURN_ITERATIONS,
            "a conversation turn stops at its own cap while the run ceiling is 100"
        );
    }
}
