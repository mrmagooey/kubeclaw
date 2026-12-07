//! API programme cycle C: `POST/GET/DELETE /v1/session`, the caller's own keys `/v1/api-keys`, `POST /v1/password` and `GET /v1/audit`
//! (docs/specs/2026-12-06-v2-api-consistency.md O9, O11, O12). Fixture helpers are copied per this crate's convention.

use std::sync::Arc;

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::activity::{ActivityConfig, ActivityHub};
use kubeclaw_coordinator::admin::pagination::encode_cursor;
use kubeclaw_coordinator::admin::route_table;
use kubeclaw_coordinator::auth::{Authenticator, Credentials, Principal};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::PrincipalId;
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct horse battery";

async fn seed_user(pool: &PgPool, username: &str, password: Option<&str>) -> Uuid {
    kubeclaw_store::rbac::create_user(pool, username, password)
        .await
        .unwrap();
    kubeclaw_store::rbac::user_id_by_username(pool, username)
        .await
        .unwrap()
        .unwrap()
}

/// A role holding `(verb, resource)` pairs, bound to a user or a group.
async fn role(pool: &PgPool, subject_kind: &str, subject: &str, perms: &[(&str, &str)]) {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("r-{id}"))
        .execute(pool)
        .await
        .unwrap();
    for (verb, resource) in perms {
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(verb)
            .bind(resource)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(subject_kind)
        .bind(subject)
        .execute(pool)
        .await
        .unwrap();
}

/// The local authenticator that also says it can verify OIDC (a world with the second login method on).
struct WithOidc(LocalAuthenticator);

#[async_trait::async_trait]
impl Authenticator for WithOidc {
    async fn authenticate(&self, c: &Credentials) -> anyhow::Result<Principal> {
        self.0.authenticate(c).await
    }
    fn supports_oidc(&self) -> bool {
        true
    }
}

struct Env {
    pool: PgPool,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    _guard: kubeclaw_test_support::Guard,
}

#[derive(Clone, Copy, Default)]
struct Switches {
    agent_run_api: bool,
    activity_off: bool,
    oidc: bool,
    /// The policy engine fails `effective_grants` (and delegates `authorize`).
    broken_grants: bool,
}

/// Delegates `authorize` to the real engine but cannot read effective grants.
struct FailingEffectiveGrants(SqlPolicyEngine);

#[async_trait::async_trait]
impl PolicyEngine for FailingEffectiveGrants {
    async fn authorize(
        &self,
        req: &kubeclaw_policy::AuthzRequest,
    ) -> anyhow::Result<kubeclaw_policy::Decision> {
        self.0.authorize(req).await
    }
    async fn effective_grants(
        &self,
        _principal: PrincipalId,
    ) -> anyhow::Result<kubeclaw_policy::PermissionSet> {
        anyhow::bail!("simulated effective_grants failure")
    }
}

async fn env_with(sw: Switches) -> Env {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let auth: Arc<dyn Authenticator> = if sw.oidc {
        Arc::new(WithOidc(LocalAuthenticator::new(pool.clone())))
    } else {
        Arc::new(LocalAuthenticator::new(pool.clone()))
    };
    let mut turns = kubeclaw_coordinator::turn::control::TurnControl::default();
    if sw.activity_off {
        turns = turns.with_activity(ActivityHub::new(ActivityConfig {
            enabled: false,
            ..Default::default()
        }));
    }
    let policy: Arc<dyn PolicyEngine> = if sw.broken_grants {
        Arc::new(FailingEffectiveGrants(SqlPolicyEngine::new(pool.clone())))
    } else {
        Arc::new(SqlPolicyEngine::new(pool.clone()))
    };
    let state = AdminState::new(
        auth,
        policy,
        pool.clone(),
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(turns),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    )
    .with_agent_run_api_enabled(sw.agent_run_api);
    let app = admin_router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Env {
        pool,
        addr,
        http: reqwest::Client::new(),
        _guard: guard,
    }
}

async fn env() -> Env {
    env_with(Switches::default()).await
}

impl Env {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    async fn login_raw(&self, username: &str, password: &str) -> reqwest::Response {
        self.http
            .post(self.url("/v1/session"))
            .json(&json!({"type": "local", "username": username, "password": password}))
            .send()
            .await
            .unwrap()
    }

    async fn login(&self, username: &str, password: &str) -> String {
        let r = self.login_raw(username, password).await;
        assert_eq!(r.status(), 201);
        r.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value, reqwest::header::HeaderMap) {
        let mut r = self.http.request(method, self.url(path));
        if let Some(b) = bearer {
            r = r.bearer_auth(b);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::Null),
            headers,
        )
    }

    async fn get(&self, path: &str, bearer: &str) -> (u16, Value) {
        let (s, v, _) = self.call(Method::GET, path, Some(bearer), None).await;
        (s, v)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let (s, v, _) = self.call(method, path, Some(bearer), body).await;
        (s, v)
    }

    /// Logs in until the limiter's backoff has passed (the answer is no longer `429`): polls with a generous deadline instead of sleeping
    /// for the backoff, which this loaded host can stretch. Returns the final status.
    async fn login_eventually(&self, username: &str, password: &str) -> u16 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let r = self.login_raw(username, password).await;
            let status = r.status().as_u16();
            if status != 429 || std::time::Instant::now() > deadline {
                return status;
            }
            let wait = r
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1);
            tokio::time::sleep(std::time::Duration::from_millis(250 * wait.clamp(1, 4))).await;
        }
    }

    /// A key of the caller through `/v1/api-keys`; `(id, plaintext)`.
    async fn own_key(&self, session: &str, body: Value) -> (String, String) {
        let (s, v) = self
            .send(Method::POST, "/v1/api-keys", session, Some(body))
            .await;
        assert_eq!(s, 201, "{v}");
        (
            v["id"].as_str().unwrap().into(),
            v["key"].as_str().unwrap().into(),
        )
    }
}

fn code(v: &Value) -> &str {
    v["code"].as_str().unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------- login, logout, describe

#[tokio::test]
async fn login_answers_201_with_the_token_and_the_session_object_that_get_describes() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let r = e.login_raw("alice", PW).await;
    assert_eq!(r.status(), 201);
    let login: Value = r.json().await.unwrap();
    let token = login["token"].as_str().unwrap();
    let (s, got) = e.get("/v1/session", token).await;
    assert_eq!(s, 200);
    assert_eq!(
        login["session"], got,
        "the login's `session` is the object of GET /v1/session"
    );

    let user = &got["user"];
    assert_eq!(
        (user["username"].as_str(), user["integration"].as_bool()),
        (Some("alice"), Some(false))
    );
    assert!(Uuid::parse_str(user["id"].as_str().unwrap()).is_ok());
    assert_eq!(got["credential"]["kind"], "session");
    // `credential` has the same keys for every kind; a session leaves the key's own ones `null`.
    assert_eq!(
        got["credential"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>(),
        ["approvals", "created_at", "id", "kind", "name", "tools"].into()
    );
    for k in ["id", "name", "approvals", "tools"] {
        assert!(got["credential"][k].is_null(), "{k}");
    }
    assert!(got["credential"]["created_at"]
        .as_str()
        .unwrap()
        .ends_with('Z'));
    assert_eq!(got["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        (got["is_operator"].clone(), got["permissions"].clone()),
        (json!(false), json!([]))
    );

    // `expires_at` is the session's own deadline: an hour after it was issued, RFC 3339 with millisecond precision.
    let (issued, expires) = (
        chrono::DateTime::parse_from_rfc3339(got["credential"]["created_at"].as_str().unwrap())
            .unwrap(),
        chrono::DateTime::parse_from_rfc3339(got["expires_at"].as_str().unwrap()).unwrap(),
    );
    assert_eq!((expires - issued).num_seconds(), 3600);
    assert_eq!(
        got["expires_at"].as_str().unwrap().len(),
        "2026-12-06T09:30:00.123Z".len()
    );
}

#[tokio::test]
async fn logout_is_204_and_not_repeatable_the_second_call_is_401() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let token = e.login("alice", PW).await;
    let (s, _, _) = e
        .call(Method::DELETE, "/v1/session", Some(&token), None)
        .await;
    assert_eq!(s, 204);
    let (s, v, _) = e
        .call(Method::DELETE, "/v1/session", Some(&token), None)
        .await;
    assert_eq!((s, code(&v)), (401, "unauthorized"));
    assert_eq!(e.get("/v1/session", &token).await.0, 401);
    // A key is not a session.
    let t2 = e.login("alice", PW).await;
    let (_, key) = e.own_key(&t2, json!({"name": "k"})).await;
    let (s, v) = e.send(Method::DELETE, "/v1/session", &key, None).await;
    assert_eq!((s, code(&v)), (403, "session_required"));
    assert_eq!(
        e.get("/v1/session", &key).await.0,
        200,
        "the refused logout leaves the key alone"
    );
}

#[tokio::test]
async fn a_failed_login_is_still_the_bodiless_401_and_the_old_paths_are_gone() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let r = e.login_raw("alice", "wrong").await;
    assert_eq!(r.status(), 401);
    assert!(r.bytes().await.unwrap().is_empty());
    for (method, path) in [
        (Method::POST, "/authenticate"),
        (Method::POST, "/admin/logout"),
        (Method::GET, "/admin/whoami"),
    ] {
        for bearer in [None, Some("anything")] {
            let (s, v, _) = e.call(method.clone(), path, bearer, Some(json!({}))).await;
            assert_eq!((s, code(&v)), (404, "not_found"), "{method} {path}");
        }
    }
}

#[tokio::test]
async fn an_api_key_is_described_with_its_own_credential_and_every_kind_works() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", Some(PW)).await;
    role(
        &e.pool,
        "user",
        &alice.to_string(),
        &[("invoke", "tool:echo")],
    )
    .await;
    let s = e.login("alice", PW).await;
    let (plain_id, plain) = e
        .own_key(&s, json!({"name": "plain", "expires_in_secs": 7200}))
        .await;
    let (_, approvals) = e
        .own_key(&s, json!({"name": "appr", "approvals": true}))
        .await;
    let (scoped_id, scoped) = e
        .own_key(&s, json!({"name": "scoped", "tools": ["echo", "other"]}))
        .await;

    let (st, v) = e.get("/v1/session", &plain).await;
    assert_eq!(st, 200, "{v}");
    let c = &v["credential"];
    assert_eq!(
        (
            c["kind"].as_str(),
            c["id"].as_str(),
            c["name"].as_str(),
            c["approvals"].as_bool(),
            c["tools"].clone()
        ),
        (
            Some("api_key"),
            Some(plain_id.as_str()),
            Some("plain"),
            Some(false),
            Value::Null
        )
    );
    assert!(c["created_at"].as_str().unwrap().ends_with('Z'));
    assert!(
        v["expires_at"].as_str().is_some(),
        "a key with a lifetime reports it: {v}"
    );
    assert_eq!(
        v["permissions"],
        json!([{"resource": "tool:echo", "verb": "invoke"}])
    );
    assert_eq!(v["is_operator"], json!(false));
    assert_eq!(
        c.as_object().unwrap().len(),
        6,
        "a key's credential has the same six keys as a session's"
    );

    let (_, v) = e.get("/v1/session", &approvals).await;
    assert!(
        v["permissions"].is_array() && v["is_operator"].is_boolean(),
        "an approvals key keeps the full view: {v}"
    );
    assert_eq!(
        (
            v["credential"]["approvals"].clone(),
            v["expires_at"].clone()
        ),
        (json!(true), Value::Null)
    );

    let (st, v) = e.get("/v1/session", &scoped).await;
    assert_eq!(st, 200, "a tool-scoped key may describe itself: {v}");
    assert_eq!(
        (
            v["credential"]["id"].as_str(),
            v["credential"]["tools"].clone()
        ),
        (Some(scoped_id.as_str()), json!(["echo", "other"]))
    );
    // A tool-scoped key gets the restricted view: no `permissions`, no `is_operator`; everything else is there.
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["credential", "expires_at", "features", "user", "version"],
        "{v}"
    );
    assert_eq!(v["credential"].as_object().unwrap().len(), 6);

    // A revoked key describes nothing.
    assert_eq!(
        e.send(
            Method::DELETE,
            &format!("/v1/api-keys/{plain_id}"),
            &s,
            None
        )
        .await
        .0,
        204
    );
    assert_eq!(e.get("/v1/session", &plain).await.0, 401);
}

/// A tool-scoped key reaches `/v1/tool-calls*`, `GET /v1/session`, `GET /v1/tools` (cycle F) and `GET /v1/openapi.json` (cycle G: the static API description), deliberately, and NOTHING else: every other route of the table, every method, answers
/// `403 key_scope` before the route's own checks (the one public route, login, needs no credential at all).
#[tokio::test]
async fn a_tool_scoped_key_reaches_only_its_routes_and_get_session() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let s = e.login("alice", PW).await;
    let (_, scoped) = e
        .own_key(&s, json!({"name": "scoped", "tools": ["echo"]}))
        .await;
    let id = Uuid::new_v4();
    let (mut refused, mut reached) = (0, Vec::new());
    for spec in route_table() {
        let path = spec
            .path
            .split('/')
            .map(|seg| {
                if seg.starts_with(':') {
                    id.to_string()
                } else {
                    seg.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        let method = Method::from_bytes(spec.method.as_str().as_bytes()).unwrap();
        if spec.access == kubeclaw_coordinator::admin::access::Access::Public {
            continue;
        }
        let (status, v, _) = e.call(method, &path, Some(&scoped), Some(json!({}))).await;
        let name = format!("{} {}", spec.method, spec.path);
        if status == 403 && code(&v) == "key_scope" {
            refused += 1;
        } else {
            reached.push(name);
        }
    }
    reached.sort();
    assert_eq!(
        reached,
        vec![
            "DELETE /v1/tool-calls/:id".to_string(),
            "GET /v1/openapi.json".to_string(),
            "GET /v1/session".to_string(),
            "GET /v1/tool-calls".to_string(),
            "GET /v1/tool-calls/:id".to_string(),
            "GET /v1/tool-calls/:id/approval".to_string(),
            "GET /v1/tool-calls/:id/events".to_string(),
            "GET /v1/tools".to_string(),
            "POST /v1/tool-calls".to_string(),
            "POST /v1/tool-calls/:id/cancel".to_string(),
        ],
        "the routes a tool-scoped key was not refused on"
    );
    assert!(refused > 100, "{refused}");
}

#[tokio::test]
async fn permissions_are_the_engines_effective_grants_sorted_and_is_operator_follows_admin_resources(
) {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", Some(PW)).await;
    let bob = seed_user(&e.pool, "bob", Some(PW)).await;
    // Direct roles, and a group role that repeats one grant.
    role(
        &e.pool,
        "user",
        &alice.to_string(),
        &[("invoke", "tool:b"), ("read", "capability:rag")],
    )
    .await;
    let group: Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('team') RETURNING id"#)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group)
        .bind(alice)
        .execute(&e.pool)
        .await
        .unwrap();
    role(
        &e.pool,
        "group",
        &group.to_string(),
        &[("invoke", "tool:a"), ("invoke", "tool:b")],
    )
    .await;
    role(
        &e.pool,
        "user",
        &bob.to_string(),
        &[("read", "admin:users")],
    )
    .await;

    let session = e.login("alice", PW).await;
    let (_, v) = e.get("/v1/session", &session).await;
    assert_eq!(
        v["permissions"],
        json!([
            {"resource": "capability:rag", "verb": "read"},
            {"resource": "tool:a", "verb": "invoke"},
            {"resource": "tool:b", "verb": "invoke"},
        ])
    );
    assert_eq!(v["is_operator"], false);
    // The same set the policy engine computes (the function cycle F reuses).
    let engine = SqlPolicyEngine::new(e.pool.clone());
    let mut want: Vec<(String, String)> = engine
        .effective_grants(PrincipalId(alice))
        .await
        .unwrap()
        .0
        .iter()
        .map(|g| (g.resource.0.clone(), format!("{:?}", g.verb).to_lowercase()))
        .collect();
    want.sort();
    want.dedup();
    let got: Vec<(String, String)> = v["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["resource"].as_str().unwrap().into(),
                p["verb"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(got, want);

    // A read-only operator is an operator.
    let b = e.login("bob", PW).await;
    let (_, v) = e.get("/v1/session", &b).await;
    assert_eq!(
        (v["is_operator"].clone(), v["permissions"].clone()),
        (
            json!(true),
            json!([{"resource": "admin:users", "verb": "read"}])
        )
    );
    // ...and a key of alice carries exactly alice's grants.
    let (_, key) = e.own_key(&session, json!({"name": "k"})).await;
    assert_eq!(
        e.get("/v1/session", &key).await.1["permissions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn features_follow_the_switches_of_the_coordinator() {
    let off = env().await;
    seed_user(&off.pool, "alice", Some(PW)).await;
    let t = off.login("alice", PW).await;
    let (_, v) = off.get("/v1/session", &t).await;
    assert_eq!(
        v["features"],
        json!({
            "agent_run_api": false,
            "tool_call_api": true,
            "run_events": true,
            "activity": true,
            "delegated_access": true,
            "local_login": true,
            "oidc_login": false,
        })
    );
    // Three switches turned the other way: the run API on, the activity hub off, a second login method.
    let on = env_with(Switches {
        agent_run_api: true,
        activity_off: true,
        oidc: true,
        broken_grants: false,
    })
    .await;
    seed_user(&on.pool, "alice", Some(PW)).await;
    let t = on.login("alice", PW).await;
    let (_, v) = on.get("/v1/session", &t).await;
    assert_eq!(
        (
            v["features"]["agent_run_api"].clone(),
            v["features"]["activity"].clone(),
            v["features"]["oidc_login"].clone()
        ),
        (json!(true), json!(false), json!(true)),
        "{v}"
    );
}

#[tokio::test]
async fn the_session_routes_refuse_unknown_input() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let t = e.login("alice", PW).await;
    let (s, v) = e.get("/v1/session?x=1", &t).await;
    assert_eq!((s, code(&v)), (400, "unknown_parameter"));
    let (s, v, _) = e.call(Method::GET, "/v1/session", None, None).await;
    assert_eq!((s, code(&v)), (401, "unauthorized"));
}

// ---------------------------------------------------------------------------------------------------------- own keys

#[tokio::test]
async fn own_keys_are_listed_created_read_and_revoked_and_another_users_key_id_is_404() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    seed_user(&e.pool, "bob", Some(PW)).await;
    let (a, b) = (e.login("alice", PW).await, e.login("bob", PW).await);
    let (a_id, _) = e.own_key(&a, json!({"name": "a1"})).await;
    let (b_id, _) = e.own_key(&b, json!({"name": "b1"})).await;

    let (s, list) = e.get("/v1/api-keys", &a).await;
    assert_eq!(s, 200);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(list["next_cursor"].is_null());
    assert_eq!(list["items"][0]["id"], a_id.as_str());
    let (s, one) = e.get(&format!("/v1/api-keys/{a_id}"), &a).await;
    assert_eq!((s, one["name"].clone()), (200, json!("a1")));
    // Another user's key id is the 404 of a missing one, on read and on revoke; it stays untouched.
    for (m, st) in [(Method::GET, 404), (Method::DELETE, 404)] {
        let (s, v) = e.send(m, &format!("/v1/api-keys/{b_id}"), &a, None).await;
        assert_eq!(
            (s, code(&v), v["field"].as_str()),
            (st, "not_found", Some("id"))
        );
    }
    assert!(e.get(&format!("/v1/api-keys/{b_id}"), &b).await.1["revoked_at"].is_null());
    // Revoke is repeatable (204), the row stays.
    for _ in 0..2 {
        assert_eq!(
            e.send(Method::DELETE, &format!("/v1/api-keys/{a_id}"), &a, None)
                .await
                .0,
            204
        );
    }
    assert!(e.get(&format!("/v1/api-keys/{a_id}"), &a).await.1["revoked_at"].is_string());
    let (s, v) = e.get("/v1/api-keys/not-a-uuid", &a).await;
    assert_eq!((s, code(&v)), (400, "invalid_id"));
    // Paging and strict input.
    let (s, v) = e.get("/v1/api-keys?limit=0", &a).await;
    assert_eq!((s, code(&v)), (400, "invalid_limit"));
    let (s, v) = e.get("/v1/api-keys?zzz=1", &a).await;
    assert_eq!((s, code(&v)), (400, "unknown_parameter"));
    let (s, v) = e
        .send(
            Method::POST,
            "/v1/api-keys",
            &a,
            Some(json!({"name": "x", "zzz": 1})),
        )
        .await;
    assert_eq!((s, code(&v)), (400, "unknown_field"));
}

#[tokio::test]
async fn every_creation_rule_holds_on_the_own_route() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let a = e.login("alice", PW).await;
    let post = |body: Value, who: String| {
        let e = &e;
        async move { e.send(Method::POST, "/v1/api-keys", &who, Some(body)).await }
    };
    let (s, v) = post(json!({"name": ""}), a.clone()).await;
    assert_eq!((s, code(&v)), (400, "invalid_name"));
    let (s, v) = post(json!({"name": "n", "expires_in_secs": 59}), a.clone()).await;
    assert_eq!((s, code(&v)), (400, "invalid_expiry"));
    let (s, v) = post(
        json!({"name": "n", "approvals": true, "tools": ["t"]}),
        a.clone(),
    )
    .await;
    assert_eq!((s, code(&v)), (400, "invalid_tools"));
    let (s, v) = post(json!({"name": "n", "tools": []}), a.clone()).await;
    assert_eq!((s, code(&v)), (400, "invalid_tools"));
    let (s, v) = post(json!({"name": "ok", "expires_in_secs": 3600}), a.clone()).await;
    assert_eq!(s, 201, "{v}");
    assert!(v["expires_at"].is_string() && v["key"].as_str().unwrap().starts_with("kcak_"));
    let (s, v) = post(json!({"name": "ok"}), a.clone()).await;
    assert_eq!((s, code(&v)), (409, "api_key_name_taken"));
    // A key never mints a key, but may list and describe.
    let (_, key) = e.own_key(&a, json!({"name": "k2"})).await;
    let (s, v) = post(json!({"name": "k3"}), key.clone()).await;
    assert_eq!((s, code(&v)), (403, "api_key_cannot_mint"));
    assert_eq!(e.get("/v1/api-keys", &key).await.0, 200);
}

/// `/admin/users/:username/api-keys*` is for operators acting on a user: `admin:users` is needed even for one's own keys, the escalation guard
/// and the approvals-key rule are unchanged, and the key objects have the same keys on both routes.
#[tokio::test]
async fn the_operator_key_routes_refuse_the_self_service_path_without_the_grant_and_keep_their_guards(
) {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", Some(PW)).await;
    let bob = seed_user(&e.pool, "bob", Some(PW)).await;
    let dave = seed_user(&e.pool, "dave", Some(PW)).await;
    role(
        &e.pool,
        "user",
        &alice.to_string(),
        &[("admin", "admin:users")],
    )
    .await;
    role(
        &e.pool,
        "user",
        &dave.to_string(),
        &[("admin", "admin:roles")],
    )
    .await;
    let _ = bob;
    let (a, b) = (e.login("alice", PW).await, e.login("bob", PW).await);
    let (b_id, _) = e.own_key(&b, json!({"name": "b1"})).await;

    // bob holds no grant: 403 on his own name and on others, for every method, whatever the user's existence.
    for name in ["bob", "alice", "ghost"] {
        for (m, path, body) in [
            (Method::GET, format!("/admin/users/{name}/api-keys"), None),
            (
                Method::POST,
                format!("/admin/users/{name}/api-keys"),
                Some(json!({"name": "x"})),
            ),
            (
                Method::GET,
                format!("/admin/users/{name}/api-keys/{b_id}"),
                None,
            ),
            (
                Method::DELETE,
                format!("/admin/users/{name}/api-keys/{b_id}"),
                None,
            ),
            (
                Method::DELETE,
                format!("/admin/users/{name}/api-keys"),
                None,
            ),
        ] {
            let (s, v) = e.send(m.clone(), &path, &b, body).await;
            assert_eq!((s, code(&v)), (403, "forbidden"), "{m} {path}");
        }
    }
    assert!(e.get(&format!("/v1/api-keys/{b_id}"), &b).await.1["revoked_at"].is_null());

    // alice (admin:users) acts on bob: list, get, create, revoke; the objects have the same keys as bob's own.
    let (s, theirs) = e.get("/admin/users/bob/api-keys", &a).await;
    assert_eq!(s, 200);
    let (_, mine) = e.get("/v1/api-keys", &b).await;
    let keys =
        |v: &Value| -> Vec<String> { v["items"][0].as_object().unwrap().keys().cloned().collect() };
    assert_eq!(keys(&theirs), keys(&mine));
    let (s, made) = e
        .send(
            Method::POST,
            "/admin/users/bob/api-keys",
            &a,
            Some(json!({"name": "from-alice"})),
        )
        .await;
    assert_eq!(s, 201, "{made}");
    let (s, v) = e
        .send(
            Method::POST,
            "/admin/users/bob/api-keys",
            &a,
            Some(json!({"name": "appr", "approvals": true})),
        )
        .await;
    assert_eq!((s, code(&v)), (403, "approvals_key_self_only"));
    let (s, _) = e
        .send(
            Method::DELETE,
            &format!("/admin/users/bob/api-keys/{}", made["id"].as_str().unwrap()),
            &a,
            None,
        )
        .await;
    assert_eq!(s, 204);
    let (s, v) = e
        .send(
            Method::POST,
            "/admin/users/ghost/api-keys",
            &a,
            Some(json!({"name": "x"})),
        )
        .await;
    assert_eq!(
        (s, code(&v), v["field"].as_str()),
        (404, "not_found", Some("username"))
    );
    // The escalation guard: dave holds a grant alice lacks.
    let (s, v) = e
        .send(
            Method::POST,
            "/admin/users/dave/api-keys",
            &a,
            Some(json!({"name": "x"})),
        )
        .await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"));
    // An operator acting on themselves is fine, and an approvals key for oneself too.
    let (s, v) = e
        .send(
            Method::POST,
            "/admin/users/alice/api-keys",
            &a,
            Some(json!({"name": "self", "approvals": true})),
        )
        .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(e.get("/admin/users/alice/api-keys", &a).await.0, 200);
}

// ---------------------------------------------------------------------------------------------------------- password

#[tokio::test]
async fn a_password_change_ends_every_session_and_the_new_password_works() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", Some(PW)).await;
    let (s1, s2) = (e.login("alice", PW).await, e.login("alice", PW).await);
    let (_, key) = e.own_key(&s1, json!({"name": "k"})).await;
    let new = "an entirely new password";
    let (s, v, _) = e
        .call(
            Method::POST,
            "/v1/password",
            Some(&s1),
            Some(json!({"current_password": PW, "new_password": new})),
        )
        .await;
    assert_eq!((s, v), (204, Value::Null));
    // Every session ends, the caller's included; keys are kept (O2).
    for t in [&s1, &s2] {
        assert_eq!(e.get("/v1/session", t).await.0, 401);
    }
    assert_eq!(e.get("/v1/session", &key).await.0, 200);
    // The old password no longer logs in (the bodiless 401), the new one does.
    assert_eq!(e.login_raw("alice", PW).await.status(), 401);
    let fresh = e.login("alice", new).await;
    assert_eq!(e.get("/v1/session", &fresh).await.0, 200);
    // One audit row: principal the user, resource `user:alice`, reason "changed own password"; never the password.
    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT verb, resource, verdict, reason FROM authz_audit WHERE principal = $1 AND reason LIKE '%password%'")
            .bind(alice)
            .fetch_all(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![(
            "admin".to_string(),
            "user:alice".to_string(),
            "allow".to_string(),
            "changed own password".to_string()
        )]
    );
}

#[tokio::test]
async fn the_password_rules_are_the_operators_and_a_refused_change_changes_nothing() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let s = e.login("alice", PW).await;
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(json!({"current_password": PW, "new_password": "short"})),
        )
        .await;
    assert_eq!(
        (st, code(&v), v["field"].clone()),
        (400, "invalid_password", json!("new_password")),
        "{v}"
    );
    // The operator's route says the same code, on its own field (`password`).
    let root = seed_user(&e.pool, "root", Some(PW)).await;
    role(&e.pool, "user", &root.to_string(), &[("admin", "admin:*")]).await;
    let r = e.login("root", PW).await;
    let (st, ov) = e
        .send(
            Method::POST,
            "/admin/users/alice/password",
            &r,
            Some(json!({"password": "short"})),
        )
        .await;
    assert_eq!(
        (st, code(&ov), ov["field"].clone()),
        (400, code(&v), json!("password"))
    );
    assert_eq!(
        e.get("/v1/session", &s).await.0,
        200,
        "the session survives a refused change"
    );
    assert_eq!(
        e.login_raw("alice", PW).await.status(),
        201,
        "the password is unchanged"
    );
    // Unknown fields and a missing field.
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(json!({"current_password": PW, "new_password": "x", "zzz": 1})),
        )
        .await;
    assert_eq!((st, code(&v)), (400, "unknown_field"));
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(json!({"current_password": PW})),
        )
        .await;
    assert_eq!((st, code(&v)), (400, "missing_field"));
}

#[tokio::test]
async fn a_key_is_session_required_and_an_account_without_a_local_password_is_409() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let s = e.login("alice", PW).await;
    let (_, key) = e.own_key(&s, json!({"name": "k"})).await;
    // The session check comes first: a key with a bad body is still 403.
    for body in [
        json!({"current_password": PW, "new_password": "another good password"}),
        json!({"zzz": 1}),
    ] {
        let (st, v) = e.send(Method::POST, "/v1/password", &key, Some(body)).await;
        assert_eq!((st, code(&v)), (403, "session_required"));
    }
    // A session of an account that has no local password (it signed in another way).
    sqlx::query(r#"UPDATE "user" SET password_hash = NULL WHERE username = 'alice'"#)
        .execute(&e.pool)
        .await
        .unwrap();
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(json!({"current_password": PW, "new_password": "another good password"})),
        )
        .await;
    assert_eq!((st, code(&v)), (409, "no_local_password"));
}

/// A wrong current password counts as a failed login for that user (and address): after five, the next attempt, even with the right
/// password, is `429 login_throttled` with `Retry-After` before any password check, and a login is throttled too.
#[tokio::test]
async fn a_wrong_current_password_is_403_and_counts_against_the_login_throttle() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let s = e.login("alice", PW).await;
    let body =
        |p: &str| Some(json!({"current_password": p, "new_password": "another good password"}));
    for _ in 0..5 {
        let (st, v, _) = e
            .call(Method::POST, "/v1/password", Some(&s), body("nope"))
            .await;
        assert_eq!((st, code(&v)), (403, "wrong_password"));
    }
    let (st, v, h) = e
        .call(Method::POST, "/v1/password", Some(&s), body(PW))
        .await;
    assert_eq!((st, code(&v)), (429, "login_throttled"), "{v}");
    assert!(h.get("retry-after").is_some());
    assert_eq!(
        e.login_raw("alice", PW).await.status(),
        429,
        "the same counter backs login off"
    );
    // Nothing was changed: the old password still works once the backoff has passed.
    assert_eq!(e.login_eventually("alice", PW).await, 201);
    // The wrong attempts are in the user's own audit as denials.
    let (_, a) = e
        .get("/v1/audit?verdict=deny&resource=user:alice", &s)
        .await;
    assert_eq!(a["items"].as_array().unwrap().len(), 5, "{a}");
}

/// The new password names `new_password` when it is refused, an unchanged one is `password_unchanged`, and both passwords are capped.
#[tokio::test]
async fn an_unchanged_or_over_long_password_is_refused_with_its_field() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let s = e.login("alice", PW).await;
    let long = "x".repeat(1025);
    let change = |cur: String, new: String| json!({"current_password": cur, "new_password": new});
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(change(PW.into(), PW.into())),
        )
        .await;
    assert_eq!(
        (st, code(&v), v["field"].clone()),
        (400, "password_unchanged", json!("new_password")),
        "{v}"
    );
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(change(PW.into(), long.clone())),
        )
        .await;
    assert_eq!(
        (st, code(&v), v["field"].clone()),
        (400, "invalid_password", json!("new_password")),
        "{v}"
    );
    let (st, v) = e
        .send(
            Method::POST,
            "/v1/password",
            &s,
            Some(change(long.clone(), "another good password".into())),
        )
        .await;
    assert_eq!(
        (st, code(&v), v["field"].clone()),
        (400, "invalid_password", json!("current_password")),
        "{v}"
    );
    // The cap itself (1024 bytes) is accepted by the rule, the operator's route refuses one byte more.
    let root = seed_user(&e.pool, "root", Some(PW)).await;
    role(&e.pool, "user", &root.to_string(), &[("admin", "admin:*")]).await;
    let r = e.login("root", PW).await;
    let (st, v) = e
        .send(
            Method::POST,
            "/admin/users/alice/password",
            &r,
            Some(json!({"password": long})),
        )
        .await;
    assert_eq!(
        (st, code(&v), v["field"].clone()),
        (400, "invalid_password", json!("password")),
        "{v}"
    );
    assert_eq!(e.get("/v1/session", &s).await.0, 200, "nothing was changed");
}

/// An over-long password is a failed login: the bodiless `401`, counted by the limiter (five of them throttle the next, correct one).
#[tokio::test]
async fn an_over_long_login_password_is_a_counted_bodiless_401() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let long = "x".repeat(100_000);
    for _ in 0..5 {
        let r = e.login_raw("alice", &long).await;
        assert_eq!(r.status(), 401);
        assert!(r.bytes().await.unwrap().is_empty());
    }
    assert_eq!(e.login_raw("alice", PW).await.status(), 429);
    assert_eq!(e.login_eventually("alice", PW).await, 201);
}

/// Two concurrent changes with the same current password: exactly one wins. The loser either lost the compare-and-swap (`409
/// password_changed`) or verified after the winner committed (`403 wrong_password`, or `401` once the winner's stamp ended its session).
#[tokio::test]
async fn two_concurrent_password_changes_never_both_succeed() {
    let e = env().await;
    seed_user(&e.pool, "alice", Some(PW)).await;
    let s = e.login("alice", PW).await;
    let (a, b) = ("first brand new password", "second brand new password");
    let body = |n: &str| Some(json!({"current_password": PW, "new_password": n}));
    let ((sa, va, _), (sb, vb, _)) = tokio::join!(
        e.call(Method::POST, "/v1/password", Some(&s), body(a)),
        e.call(Method::POST, "/v1/password", Some(&s), body(b)),
    );
    let outcomes = [(sa, code(&va).to_string()), (sb, code(&vb).to_string())];
    assert_eq!(
        outcomes.iter().filter(|(st, _)| *st == 204).count(),
        1,
        "exactly one change succeeds: {outcomes:?}"
    );
    let loser = outcomes.iter().find(|(st, _)| *st != 204).unwrap();
    assert!(
        matches!(
            (loser.0, loser.1.as_str()),
            (409, "password_changed") | (403, "wrong_password") | (401, _)
        ),
        "{outcomes:?}"
    );
    // Whichever won, exactly its password logs in, and the old one does not.
    assert_eq!(e.login_raw("alice", PW).await.status(), 401);
    let winner = if sa == 204 { a } else { b };
    assert_eq!(e.login_raw("alice", winner).await.status(), 201);
}

/// The login does not depend on the session object: with a policy engine that cannot read grants an operator still logs in
/// (`201 {token, session: null}`), `GET /v1/session` answers the `500` itself, and the routes that need the grants fail closed.
#[tokio::test]
async fn a_login_survives_a_broken_grant_read_and_the_guarded_routes_fail_closed() {
    let e = env_with(Switches {
        broken_grants: true,
        ..Default::default()
    })
    .await;
    let root = seed_user(&e.pool, "root", Some(PW)).await;
    role(&e.pool, "user", &root.to_string(), &[("admin", "admin:*")]).await;
    seed_user(&e.pool, "bob", Some(PW)).await;
    let r = e.login_raw("root", PW).await;
    assert_eq!(r.status(), 201);
    let login: Value = r.json().await.unwrap();
    assert!(login["session"].is_null(), "{login}");
    let token = login["token"].as_str().unwrap();
    let (st, v) = e.get("/v1/session", token).await;
    assert_eq!((st, code(&v)), (500, "internal_error"), "{v}");
    // The escalation guard needs the caller's grants: it fails closed and writes nothing.
    let before: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'bob'"#)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    let (st, v) = e
        .send(
            Method::POST,
            "/admin/users/bob/password",
            token,
            Some(json!({"password": "a brand new password"})),
        )
        .await;
    assert_eq!((st, code(&v)), (500, "internal_error"), "{v}");
    let after: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'bob'"#)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(before, after);
}

// ---------------------------------------------------------------------------------------------------------- own audit

async fn audit_row(pool: &PgPool, principal: Option<Uuid>, resource: &str, verdict: &str) {
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) VALUES ($1, 'invoke', $2, $3, 'r', now())")
        .bind(principal)
        .bind(resource)
        .bind(verdict)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn own_audit_lists_only_the_callers_rows_with_filters_paging_and_no_row_for_the_read() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", Some(PW)).await;
    let bob = seed_user(&e.pool, "bob", Some(PW)).await;
    for i in 0..5 {
        audit_row(
            &e.pool,
            Some(alice),
            &format!("tool:a{i}"),
            if i % 2 == 0 { "allow" } else { "deny" },
        )
        .await;
    }
    audit_row(&e.pool, Some(bob), "tool:bobs", "allow").await;
    audit_row(&e.pool, None, "admin:login", "deny").await;
    let s = e.login("alice", PW).await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&e.pool)
        .await
        .unwrap();

    let (st, v) = e.get("/v1/audit", &s).await;
    assert_eq!(st, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    for it in items {
        assert_eq!(it["user"]["username"], "alice");
        assert_eq!(it["user"]["id"], alice.to_string());
        assert!(it.get("user_id").is_none() && it.get("username").is_none());
        assert!(it["created_at"].as_str().unwrap().ends_with('Z'));
        assert_ne!(it["resource"], "tool:bobs");
    }
    let ids: Vec<i64> = items.iter().map(|i| i["id"].as_i64().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] > w[1]), "newest first");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(before, after, "reading one's own audit writes no row");

    // Filters.
    let (_, v) = e.get("/v1/audit?verdict=deny", &s).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    let (_, v) = e.get("/v1/audit?resource=tool:a3", &s).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let (_, v) = e.get("/v1/audit?since=2999-01-01T00:00:00Z", &s).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 0);
    let (_, v) = e.get("/v1/audit?until=2000-01-01T00:00:00Z", &s).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 0);
    for (q, c) in [
        ("verdict=maybe", "invalid_verdict"),
        ("since=yesterday", "invalid_since"),
        ("until=x", "invalid_until"),
        ("user=bob", "unknown_parameter"),
        ("limit=0", "invalid_limit"),
        ("cursor=zz", "invalid_cursor"),
    ] {
        let (st, v) = e.get(&format!("/v1/audit?{q}"), &s).await;
        assert_eq!((st, code(&v)), (400, c), "{q}");
    }

    // Paging: two at a time, no row twice, none missing.
    let (mut seen, mut cursor) = (Vec::new(), None::<String>);
    loop {
        let q = cursor
            .as_ref()
            .map_or("limit=2".to_string(), |c| format!("limit=2&cursor={c}"));
        let (_, v) = e.get(&format!("/v1/audit?{q}"), &s).await;
        seen.extend(
            v["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_i64().unwrap()),
        );
        match v["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(seen, ids);

    // A forged cursor positioned above every row still shows only the caller's rows (the principal is not a request value).
    let forged = encode_cursor(&[(i64::MAX).to_string()]);
    let (_, v) = e.get(&format!("/v1/audit?cursor={forged}"), &s).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 5);
    assert!(v["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["user"]["username"] == "alice"));

    // A key sees the same rows; a tool-scoped key is refused.
    let (_, key) = e.own_key(&s, json!({"name": "k"})).await;
    assert_eq!(
        e.get("/v1/audit?resource=tool:a1", &key).await.1["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (_, scoped) = e.own_key(&s, json!({"name": "sc", "tools": ["t"]})).await;
    let (st, v) = e.get("/v1/audit", &scoped).await;
    assert_eq!((st, code(&v)), (403, "key_scope"));
    assert_eq!(e.call(Method::GET, "/v1/audit", None, None).await.0, 401);
}
