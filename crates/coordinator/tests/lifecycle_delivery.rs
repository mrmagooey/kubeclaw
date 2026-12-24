//! #99: the lifecycle worker against an in-process MCP server (wiremock, the pattern of `capability_mcp.rs`) and a real database.

use chrono::{DateTime, Duration as Cd, Utc};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::lifecycle::{
    deliver_pass, spawn_lifecycle_worker, LifecycleDeps, PassReport,
};
use kubeclaw_coordinator::HttpMcpClient;
use kubeclaw_store::lifecycle_outbox::enqueue_in_tx;
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wiremock::matchers::body_partial_json;

const TOOL: &str = "kubeclaw/on_principal_disabled";
const ALL: [&str; 2] = [
    "kubeclaw/on_principal_disabled",
    "kubeclaw/on_principal_enabled",
];

/// Answers with `body` carrying the REQUEST'S OWN id (the client rejects a canned id).
struct EchoId(serde_json::Value);
impl wiremock::Respond for EchoId {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let mut body = self.0.clone();
        body["id"] = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        wiremock::ResponseTemplate::new(200).set_body_json(body)
    }
}

async fn mcp_server(call_result: serde_json::Value) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(EchoId(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": call_result}),
    ))
    .mount(&server)
    .await;
    server
}

fn ok_result() -> serde_json::Value {
    serde_json::json!({"content": [{"type": "text", "text": "ok"}], "isError": false})
}

struct World {
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
    ring: Arc<KeyRing>,
    deps: LifecycleDeps,
}

async fn world() -> World {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let ring = Arc::new(KeyRing::generate("k1"));
    let deps = LifecycleDeps {
        pool: pool.clone(),
        client: Arc::new(HttpMcpClient::new(Duration::from_secs(5))),
        keyring: ring.clone(),
    };
    World {
        pool,
        _guard: guard,
        ring,
        deps,
    }
}

async fn insert_cap(pool: &PgPool, name: &str, endpoint: &str, hooks: &[&str]) {
    let hooks: Vec<String> = hooks.iter().map(|h| h.to_string()).collect();
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ($1, $2, $3, '{}'::text[], $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(endpoint)
    .bind(&hooks)
    .execute(pool)
    .await
    .unwrap();
}

async fn enqueue(pool: &PgPool, who: Uuid, event: &str, occurred_at: DateTime<Utc>) {
    let mut tx = pool.begin().await.unwrap();
    enqueue_in_tx(&mut tx, who, event, occurred_at)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Makes the (only) pending row due again and clears any lease.
async fn make_due(pool: &PgPool) {
    sqlx::query("UPDATE principal_lifecycle_outbox SET next_attempt_at = now() - interval '1 second', leased_until = NULL WHERE delivered_at IS NULL AND gave_up_at IS NULL")
        .execute(pool)
        .await
        .unwrap();
}

async fn tool_calls(
    server: &wiremock::MockServer,
) -> Vec<(serde_json::Value, wiremock::http::HeaderMap)> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| {
            let b = serde_json::from_slice::<serde_json::Value>(&r.body).ok()?;
            (b["method"] == "tools/call").then(|| (b, r.headers.clone()))
        })
        .collect()
}

async fn audits(pool: &PgPool, who: Uuid) -> Vec<(String, String, String, String, Option<String>)> {
    sqlx::query_as(
        "SELECT verb, resource, verdict, reason, via FROM authz_audit WHERE principal = $1 ORDER BY id",
    )
    .bind(who)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn delivered_with_the_right_arguments_a_lifecycle_token_and_one_audit_row() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    let occurred = Utc::now() - Cd::seconds(3);
    enqueue(&w.pool, u, "disabled", occurred).await;

    let report = deliver_pass(&w.deps).await.unwrap();
    assert_eq!(
        report,
        PassReport {
            delivered: 1,
            ..Default::default()
        }
    );

    let calls = tool_calls(&server).await;
    assert_eq!(calls.len(), 1);
    let (body, headers) = &calls[0];
    assert_eq!(body["params"]["name"], TOOL);
    let (event_id, delivered_at): (Uuid, Option<DateTime<Utc>>) =
        sqlx::query_as("SELECT event_id, delivered_at FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(delivered_at.is_some());
    let args = &body["params"]["arguments"];
    assert_eq!(args["principal"], u.to_string());
    assert_eq!(args["event"], "disabled");
    assert_eq!(args["event_id"], event_id.to_string());
    let sent: DateTime<Utc> = args["occurred_at"].as_str().unwrap().parse().unwrap();
    assert!(
        (sent - occurred).num_milliseconds().abs() <= 1,
        "{sent} vs {occurred}"
    );
    assert_eq!(
        args.as_object().unwrap().len(),
        4,
        "exactly the four documented keys: {args}"
    );
    assert_eq!(
        body["params"]["_meta"],
        serde_json::json!({"progressToken": body["id"].clone()}),
        "only the progress token in _meta, no kubeclaw/* key"
    );
    assert!(
        headers.get("x-kubeclaw-delegation").is_none(),
        "no delegation"
    );
    assert!(headers.get("x-kubeclaw-user-credentials").is_none());

    let auth = headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let token = auth.strip_prefix("Bearer ").unwrap();
    let claims = w
        .ring
        .verifying_only()
        .verify_identity(token, "echo")
        .unwrap();
    assert_eq!(claims.purpose.as_deref(), Some("lifecycle"));
    assert_eq!(claims.principal, "kubeclaw-lifecycle");
    assert!(claims.username.is_none() && claims.email.is_none() && claims.groups.is_none());

    let a = audits(&w.pool, u).await;
    assert_eq!(a.len(), 1, "exactly one terminal audit row: {a:?}");
    assert_eq!(
        (a[0].0.as_str(), a[0].1.as_str(), a[0].2.as_str()),
        ("admin", "capability:echo", "allow")
    );
    assert_eq!(
        a[0].3,
        format!("lifecycle:disabled event_id={event_id} outcome=delivered attempts=1")
    );
    assert_eq!(a[0].4.as_deref(), Some("lifecycle"));
    // a second pass has nothing to do
    assert_eq!(deliver_pass(&w.deps).await.unwrap(), PassReport::default());
    assert_eq!(tool_calls(&server).await.len(), 1);
}

#[tokio::test]
async fn a_500_is_retried_with_backoff_and_audited_only_when_it_finally_succeeds() {
    let w = world().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "initialize"})))
        .respond_with(EchoId(serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}})))
        .mount(&server)
        .await;
    // the first tools/call is a 500 (higher priority = lower number), every later one succeeds
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(500))
    .up_to_n_times(1)
    .with_priority(1)
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(EchoId(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": ok_result()}),
    ))
    .with_priority(5)
    .mount(&server)
    .await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;

    let r1 = deliver_pass(&w.deps).await.unwrap();
    assert_eq!(
        r1,
        PassReport {
            retried: 1,
            ..Default::default()
        }
    );
    type RetryRow = (
        i32,
        DateTime<Utc>,
        Option<String>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );
    let (attempts, next, err, delivered, lease): RetryRow =
        sqlx::query_as("SELECT attempts, next_attempt_at, last_error, delivered_at, leased_until FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        (attempts, err.as_deref(), delivered, lease),
        (1, Some("http_500"), None, None)
    );
    let wait = (next - Utc::now()).num_milliseconds();
    assert!(
        (3_000..=5_500).contains(&wait),
        "first retry is ~5 s out, got {wait} ms"
    );
    assert!(
        audits(&w.pool, u).await.is_empty(),
        "a retry is not terminal: no audit row yet"
    );
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport::default(),
        "not due yet"
    );

    make_due(&w.pool).await;
    let r2 = deliver_pass(&w.deps).await.unwrap();
    assert_eq!(
        r2,
        PassReport {
            delivered: 1,
            ..Default::default()
        }
    );
    let a = audits(&w.pool, u).await;
    assert_eq!(a.len(), 1);
    assert!(
        a[0].3.ends_with("outcome=delivered attempts=2"),
        "{}",
        a[0].3
    );
}

#[tokio::test]
async fn an_is_error_result_is_a_retry_not_a_delivery() {
    let w = world().await;
    let server = mcp_server(
        serde_json::json!({"content": [{"type": "text", "text": "SECRET"}], "isError": true}),
    )
    .await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            retried: 1,
            ..Default::default()
        }
    );
    let err: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        err.as_deref(),
        Some("tool_error"),
        "never the capability's body"
    );
}

#[tokio::test]
async fn a_deleted_capability_is_given_up_without_a_request_and_audited() {
    // The counter is process-global and other tests here also give up rows: assert it rose by at least this row.
    let before = kubeclaw_coordinator::outbox_metrics::gave_up_total("lifecycle");
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'echo'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            gave_up: 1,
            ..Default::default()
        }
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no request to a gone capability"
    );
    let (gave_up, err): (Option<DateTime<Utc>>, Option<String>) =
        sqlx::query_as("SELECT gave_up_at, last_error FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(gave_up.is_some());
    assert!(
        kubeclaw_coordinator::outbox_metrics::gave_up_total("lifecycle") > before,
        "kubeclaw_outbox_gave_up_total{{outbox=lifecycle}} counts the give-up"
    );
    assert_eq!(err.as_deref(), Some("capability_unregistered"));
    let a = audits(&w.pool, u).await;
    assert_eq!(a.len(), 1);
    assert!(
        a[0].3
            .ends_with("outcome=gave_up:capability_unregistered attempts=0"),
        "{}",
        a[0].3
    );
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport::default(),
        "terminal"
    );
}

#[tokio::test]
async fn a_capability_that_stopped_declaring_the_hook_is_given_up() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    sqlx::query("UPDATE capability_manifest SET hooks = '{}' WHERE name = 'echo'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            gave_up: 1,
            ..Default::default()
        }
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let a = audits(&w.pool, u).await;
    assert!(
        a[0].3
            .ends_with("outcome=gave_up:hook_not_declared attempts=0"),
        "{}",
        a[0].3
    );
}

#[tokio::test]
async fn a_failing_row_older_than_seven_days_gets_one_attempt_then_is_given_up() {
    let w = world().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now() - Cd::days(8)).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            gave_up: 1,
            ..Default::default()
        }
    );
    let posts = server.received_requests().await.unwrap().len();
    assert!(posts >= 1, "the row was attempted before the decision");
    let a = audits(&w.pool, u).await;
    assert!(
        a[0].3.ends_with("outcome=gave_up:max_age attempts=1"),
        "{}",
        a[0].3
    );
    let err: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(err.as_deref(), Some("max_age"));
}

#[tokio::test]
async fn an_enabled_waits_behind_a_failing_disabled() {
    let w = world().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let u = insert_user(&w.pool, "u1", None, "active").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    enqueue(&w.pool, u, "enabled", Utc::now()).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            retried: 1,
            ..Default::default()
        }
    );
    let rows: Vec<(String, i32)> =
        sqlx::query_as("SELECT event, attempts FROM principal_lifecycle_outbox ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![("disabled".to_string(), 1), ("enabled".to_string(), 0)],
        "the enabled was never attempted"
    );
    make_due(&w.pool).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            retried: 1,
            ..Default::default()
        }
    );
    let events: Vec<serde_json::Value> = tool_calls(&server)
        .await
        .into_iter()
        .map(|c| c.0["params"]["name"].clone())
        .collect();
    assert!(
        events.iter().all(|e| e == TOOL),
        "only the disabled hook was ever called: {events:?}"
    );
}

#[tokio::test]
async fn the_spawned_worker_delivers_without_a_manual_pass() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    let handle = spawn_lifecycle_worker(w.deps.clone(), Duration::from_millis(50));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM principal_lifecycle_outbox WHERE delivered_at IS NOT NULL",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        if n == 1 && audits(&w.pool, u).await.len() == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the worker never delivered"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    handle.abort();
    let _ = handle.await; // the cancellation JoinError is expected
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(audits(&w.pool, u).await.len(), 1, "audited exactly once");
    assert_eq!(tool_calls(&server).await.len(), 1, "called exactly once");
}

#[tokio::test]
async fn a_delivered_mark_and_its_audit_row_commit_together() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    // Make the audit insert fail: the mark must roll back with it.
    sqlx::query("ALTER TABLE authz_audit ADD CONSTRAINT no_lifecycle CHECK (via IS DISTINCT FROM 'lifecycle')")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            errors: 1,
            ..Default::default()
        }
    );
    let delivered: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT delivered_at FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(delivered.is_none(), "an audit failure rolls the mark back");
    assert!(audits(&w.pool, u).await.is_empty());
    // With the audit working again and the lease expired, the row is delivered and audited together.
    sqlx::query("ALTER TABLE authz_audit DROP CONSTRAINT no_lifecycle")
        .execute(&w.pool)
        .await
        .unwrap();
    make_due(&w.pool).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            delivered: 1,
            ..Default::default()
        }
    );
    assert_eq!(audits(&w.pool, u).await.len(), 1);
}

#[tokio::test]
async fn a_lost_lease_drops_the_result_and_writes_no_audit_row() {
    let w = world().await;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(serde_json::json!({"method": "initialize"})))
        .respond_with(EchoId(serde_json::json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}})))
        .mount(&server)
        .await;
    // a slow tools/call, so the lease can be overwritten while it is in flight
    struct Slow(serde_json::Value);
    impl wiremock::Respond for Slow {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            let mut body = self.0.clone();
            body["id"] = serde_json::from_slice::<serde_json::Value>(&req.body)
                .map(|v| v["id"].clone())
                .unwrap_or_default();
            wiremock::ResponseTemplate::new(200)
                .set_body_json(body)
                .set_delay(Duration::from_millis(1200))
        }
    }
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(Slow(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "result": ok_result()}),
    ))
    .mount(&server)
    .await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    let steal = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        sqlx::query(
            "UPDATE principal_lifecycle_outbox SET leased_until = now() + interval '1 hour'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
    };
    let (report, _) = tokio::join!(deliver_pass(&w.deps), steal);
    assert_eq!(
        report.unwrap(),
        PassReport {
            dropped: 1,
            ..Default::default()
        }
    );
    assert!(
        audits(&w.pool, u).await.is_empty(),
        "no audit row for a dropped result"
    );
    let delivered: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT delivered_at FROM principal_lifecycle_outbox")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(delivered.is_none());
}

#[tokio::test]
async fn several_principals_for_one_capability_are_all_delivered_in_one_pass() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    insert_cap(&w.pool, "echo", &server.uri(), &ALL).await;
    let mut users = vec![];
    for n in 0..3 {
        let u = insert_user(&w.pool, &format!("u{n}"), None, "disabled").await;
        enqueue(&w.pool, u, "disabled", Utc::now()).await;
        users.push(u);
    }
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            delivered: 3,
            ..Default::default()
        }
    );
    assert_eq!(tool_calls(&server).await.len(), 3);
    for u in users {
        assert_eq!(audits(&w.pool, u).await.len(), 1);
    }
}

/// #130: a dotted declaration is enqueued for and delivered with the dotted tool name.
#[tokio::test]
async fn a_dotted_declaration_is_enqueued_and_delivered_with_the_dotted_name() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(
        &w.pool,
        "echo",
        &server.uri(),
        &["kubeclaw.on_principal_disabled"],
    )
    .await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            delivered: 1,
            ..Default::default()
        }
    );
    let calls = tool_calls(&server).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0["params"]["name"],
        "kubeclaw.on_principal_disabled"
    );
}

/// #130: the outbox row stores no hook string, so a manifest re-declared in the other spelling between enqueue and delivery is
/// called with the NEW spelling, and does not count as `hook_not_declared`.
#[tokio::test]
async fn a_spelling_changed_between_enqueue_and_delivery_is_called_with_the_new_one() {
    let w = world().await;
    let server = mcp_server(ok_result()).await;
    let u = insert_user(&w.pool, "u1", None, "disabled").await;
    insert_cap(
        &w.pool,
        "echo",
        &server.uri(),
        &["kubeclaw/on_principal_disabled"],
    )
    .await;
    enqueue(&w.pool, u, "disabled", Utc::now()).await;
    sqlx::query("UPDATE capability_manifest SET hooks = '{kubeclaw.on_principal_disabled}' WHERE name = 'echo'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        deliver_pass(&w.deps).await.unwrap(),
        PassReport {
            delivered: 1,
            ..Default::default()
        }
    );
    let calls = tool_calls(&server).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0["params"]["name"],
        "kubeclaw.on_principal_disabled"
    );
}
