//! Delegated access, cycle 1 (docs/specs/2026-12-05-v2-delegated-access.md): the operator routes `/admin/access-grants` and
//! `PUT /admin/users/:username/integration`, `GET /v1/access-grants`, `GET /v1/delegated/users`, and the own and delegated usage
//! reads, against a real admin listener on Postgres. Every refusal test has an accepted twin that differs only in the property tested.

mod common;

use common::{grant_role, http_login, spawn_admin_server_tuned};
use kubeclaw_store::usage::{self, Row, Source};
use reqwest::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-22";

struct W {
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    pool: PgPool,
    root: String,
    _guard: kubeclaw_test_support::Guard,
}

async fn add_user(pool: &PgPool, name: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PW.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(name)
        .bind(hash)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A server whose grants may last at most `max_ttl` seconds (`None`: no maximum), with the superuser `root`, the plain users
/// `alice`, `bob`, `carol` and the user `bot`.
async fn world(max_ttl: Option<u64>) -> W {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let root = add_user(&pool, "root").await;
    grant_role(&pool, "user", &root.to_string(), "admin", "admin:*").await;
    for n in ["alice", "bob", "carol", "bot"] {
        add_user(&pool, n).await;
    }
    let turns = std::sync::Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default());
    let addr = spawn_admin_server_tuned(pool.clone(), turns, |s| {
        s.with_access_grant_max_ttl_secs(max_ttl)
    })
    .await;
    W {
        addr,
        http: reqwest::Client::new(),
        pool,
        root: http_login(addr, "root", PW).await,
        _guard: guard,
    }
}

impl W {
    async fn login(&self, name: &str) -> String {
        http_login(self.addr, name, PW).await
    }

    async fn call(&self, m: Method, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self
            .http
            .request(m, format!("http://{}{path}", self.addr))
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str, token: &str) -> (u16, Value) {
        self.call(Method::GET, path, token, None).await
    }

    /// An operator holding `admin admin:access_grants` plus the given `(verb, resource)` rights.
    async fn operator(&self, name: &str, rights: &[(&str, &str)]) -> String {
        let id = add_user(&self.pool, name).await.to_string();
        grant_role(&self.pool, "user", &id, "admin", "admin:access_grants").await;
        for (verb, resource) in rights {
            grant_role(&self.pool, "user", &id, verb, resource).await;
        }
        self.login(name).await
    }

    async fn grant_as(
        &self,
        token: &str,
        delegate: &str,
        target: &str,
        scopes: &[&str],
    ) -> (u16, Value) {
        let body = json!({"delegate": delegate, "target": target, "scopes": scopes, "reason": "team lead"});
        self.call(Method::POST, "/admin/access-grants", token, Some(body))
            .await
    }

    async fn grant(&self, delegate: &str, target: &str, scopes: &[&str]) -> Value {
        let (status, v) = self.grant_as(&self.root, delegate, target, scopes).await;
        assert_eq!(status, 201, "{v}");
        v
    }

    async fn uid(&self, name: &str) -> Uuid {
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn spend(&self, user: &str, model: &str, output_tokens: i64) {
        let row = Row {
            principal: self.uid(user).await,
            channel_instance_id: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: Source::Turn,
            via: None,
            model: model.into(),
            input_tokens: 10,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens,
            cost_microusd: Some(1_500_000),
        };
        usage::record(&self.pool, &row).await.unwrap();
    }

    /// The detail audit rows of `operator` on `admin:access_grants`.
    async fn detail_rows(&self, operator: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT reason FROM authz_audit WHERE principal = $1 AND resource = 'admin:access_grants' AND reason LIKE 'access grant %' ORDER BY id",
        )
        .bind(self.uid(operator).await)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn api_key(&self, token: &str, user: &str, extra: Value) -> String {
        let mut body = json!({"name": Uuid::new_v4().to_string()});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (s, v) = self
            .call(
                Method::POST,
                &format!("/admin/users/{user}/api-keys"),
                token,
                Some(body),
            )
            .await;
        assert_eq!(s, 201, "{v}");
        v["key"].as_str().unwrap().to_string()
    }
}

fn code(v: &Value) -> &str {
    v["code"].as_str().unwrap_or_default()
}

// ------------------------------------------------------------------------------------------------ create

#[tokio::test]
async fn a_superuser_creates_a_grant_and_one_detail_audit_row_names_it() {
    let w = world(None).await;
    let exp = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339();
    let body = json!({"delegate": "alice", "target": "bob", "scopes": ["usage_read", "activity"], "reason": "covers bob", "expires_at": exp});
    let (s, g) = w
        .call(Method::POST, "/admin/access-grants", &w.root, Some(body))
        .await;
    assert_eq!(s, 201, "{g}");
    assert_eq!(g["delegate"]["username"], "alice");
    assert_eq!(g["target"]["username"], "bob");
    assert_eq!(g["target"]["integration"], false);
    assert_eq!(g["scopes"], json!(["activity", "usage_read"]));
    assert_eq!(g["reason"], "covers bob");
    assert_eq!(g["granted_by"]["username"], "root");
    assert_eq!(g["active"], true);
    assert!(g["expires_at"].is_string() && g["revoked_at"].is_null());
    let rows = w.detail_rows("root").await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let id = g["id"].as_str().unwrap();
    for part in [
        id,
        "delegate=alice",
        "target=bob",
        "scopes=activity,usage_read",
        "created",
    ] {
        assert!(rows[0].contains(part), "{part}: {}", rows[0]);
    }
    assert!(
        !rows[0].contains("covers bob"),
        "free text stays out of the audit row"
    );
}

#[tokio::test]
async fn every_scope_can_be_granted_by_a_superuser() {
    let w = world(None).await;
    let all = [
        "approvals_read",
        "approvals_decide",
        "activity",
        "runs_read",
        "usage_read",
        "audit_read",
    ];
    let g = w.grant("alice", "bob", &all).await;
    assert_eq!(g["scopes"].as_array().unwrap().len(), 6);
}

#[tokio::test]
async fn refusals_each_have_a_stable_code_and_write_nothing() {
    let w = world(None).await;
    let future = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let past = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let b = |d: &str, t: &str, scopes: Value, reason: &str| json!({"delegate": d, "target": t, "scopes": scopes, "reason": reason});
    let cases: Vec<(&str, Value, u16, &str)> = vec![
        (
            "unknown scope",
            b("alice", "bob", json!(["usage_read", "everything"]), "r"),
            400,
            "unknown_scope",
        ),
        (
            "no scopes",
            b("alice", "bob", json!([]), "r"),
            400,
            "no_scopes",
        ),
        (
            "empty reason",
            b("alice", "bob", json!(["usage_read"]), "  "),
            400,
            "empty_reason",
        ),
        (
            "same user",
            b("alice", "alice", json!(["usage_read"]), "r"),
            400,
            "same_user",
        ),
        (
            "grantor is delegate",
            b("root", "bob", json!(["usage_read"]), "r"),
            400,
            "grantor_is_delegate",
        ),
        (
            "unknown delegate",
            b("nobody", "bob", json!(["usage_read"]), "r"),
            404,
            "not_found",
        ),
        (
            "unknown target",
            b("alice", "nobody", json!(["usage_read"]), "r"),
            404,
            "not_found",
        ),
        (
            "past expiry",
            {
                let mut v = b("alice", "bob", json!(["usage_read"]), "r");
                v["expires_at"] = json!(past);
                v
            },
            400,
            "expiry_in_past",
        ),
        (
            "unknown field",
            {
                let mut v = b("alice", "bob", json!(["usage_read"]), "r");
                v["extra"] = json!(1);
                v
            },
            400,
            "unknown_field",
        ),
    ];
    for (label, body, status, want) in cases {
        let (s, v) = w
            .call(Method::POST, "/admin/access-grants", &w.root, Some(body))
            .await;
        assert_eq!(s, status, "{label}: {v}");
        assert_eq!(code(&v), want, "{label}: {v}");
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM access_grant")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "no refusal wrote a row");
    assert!(w.detail_rows("root").await.is_empty());
    // Twin: the same body with a valid expiry is accepted.
    let mut ok = b("alice", "bob", json!(["usage_read"]), "r");
    ok["expires_at"] = json!(future);
    assert_eq!(
        w.call(Method::POST, "/admin/access-grants", &w.root, Some(ok))
            .await
            .0,
        201
    );
}

#[tokio::test]
async fn an_integration_delegate_is_refused_and_a_second_grant_for_the_pair_is_a_conflict() {
    let w = world(None).await;
    let (s, _) = w
        .call(
            Method::PUT,
            "/admin/users/bot/integration",
            &w.root,
            Some(json!({"integration": true})),
        )
        .await;
    assert_eq!(s, 200);
    let (s, v) = w.grant_as(&w.root, "bot", "bob", &["usage_read"]).await;
    assert_eq!((s, code(&v)), (400, "delegate_is_integration"), "{v}");
    // Twin: an integration user can be a target.
    let g = w.grant("alice", "bot", &["usage_read"]).await;
    assert_eq!(g["target"]["integration"], true);
    let (s, v) = w.grant_as(&w.root, "alice", "bot", &["activity"]).await;
    assert_eq!((s, code(&v)), (409, "grant_exists"), "{v}");
}

#[tokio::test]
async fn an_operator_needs_the_install_wide_equivalent_of_every_scope() {
    let w = world(None).await;
    let op = w
        .operator(
            "op",
            &[("read", "admin:usage"), ("read", "admin:approvals")],
        )
        .await;
    // Held: usage_read needs read admin:usage; approvals_read needs read admin:approvals.
    assert_eq!(
        w.grant_as(&op, "alice", "bob", &["usage_read", "approvals_read"])
            .await
            .0,
        201
    );
    // Missing, one case per scope: the first missing scope is named, with the right the operator lacks.
    let missing = [
        ("approvals_decide", "admin:approvals", "admin"),
        ("activity", "admin:turns", "read"),
        ("runs_read", "admin:agent_runs", "read"),
        ("audit_read", "admin:audit", "read"),
    ];
    for (scope, resource, verb) in missing {
        let (s, v) = w
            .grant_as(&op, "alice", "carol", &["usage_read", scope])
            .await;
        assert_eq!((s, code(&v)), (403, "scope_not_held"), "{scope}: {v}");
        assert!(v["message"].as_str().unwrap().contains(scope), "{v}");
        assert_eq!(
            (
                v["required_permission"].as_str(),
                v["required_verb"].as_str()
            ),
            (Some(resource), Some(verb)),
            "{v}"
        );
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM access_grant WHERE target_id = (SELECT id FROM \"user\" WHERE username = 'carol')")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    // The scope check precedes the user lookup: an unknown user does not turn a missing right into a 404.
    let (s, v) = w.grant_as(&op, "nobody", "carol", &["audit_read"]).await;
    assert_eq!((s, code(&v)), (403, "scope_not_held"), "{v}");
    // approvals_decide needs the admin verb, not read.
    let admin_op = w.operator("op2", &[("admin", "admin:approvals")]).await;
    assert_eq!(
        w.grant_as(&admin_op, "alice", "carol", &["approvals_decide"])
            .await
            .0,
        201
    );
}

#[tokio::test]
async fn without_admin_access_grants_every_route_is_forbidden_and_a_reader_may_only_list() {
    let w = world(None).await;
    let plain = w.login("alice").await;
    assert_eq!(
        w.grant_as(&plain, "alice", "bob", &["usage_read"]).await.0,
        403
    );
    assert_eq!(w.get("/admin/access-grants", &plain).await.0, 403);
    let id = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        w.call(
            Method::DELETE,
            &format!("/admin/access-grants/{id}"),
            &plain,
            None
        )
        .await
        .0,
        403
    );
    let reader_id = add_user(&w.pool, "reader").await.to_string();
    grant_role(&w.pool, "user", &reader_id, "read", "admin:access_grants").await;
    let reader = w.login("reader").await;
    assert_eq!(w.get("/admin/access-grants", &reader).await.0, 200);
    assert_eq!(
        w.grant_as(&reader, "alice", "carol", &["usage_read"])
            .await
            .0,
        403
    );
    assert_eq!(
        w.call(
            Method::DELETE,
            &format!("/admin/access-grants/{id}"),
            &reader,
            None
        )
        .await
        .0,
        403
    );
}

#[tokio::test]
async fn the_maximum_ttl_fills_in_a_missing_expiry_and_refuses_a_longer_one() {
    let w = world(Some(3600)).await;
    let near = chrono::Utc::now() + chrono::Duration::seconds(3600);
    let g = w.grant("alice", "bob", &["usage_read"]).await;
    let exp: chrono::DateTime<chrono::Utc> = g["expires_at"].as_str().unwrap().parse().unwrap();
    assert!((exp - near).num_seconds().abs() < 30, "{exp} vs {near}");
    let long = (chrono::Utc::now() + chrono::Duration::days(2)).to_rfc3339();
    let body = json!({"delegate": "alice", "target": "carol", "scopes": ["usage_read"], "reason": "r", "expires_at": long});
    let (s, v) = w
        .call(Method::POST, "/admin/access-grants", &w.root, Some(body))
        .await;
    assert_eq!((s, code(&v)), (400, "expiry_too_long"), "{v}");
    // Twin: inside the maximum.
    let short = (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
    let body = json!({"delegate": "alice", "target": "carol", "scopes": ["usage_read"], "reason": "r", "expires_at": short});
    assert_eq!(
        w.call(Method::POST, "/admin/access-grants", &w.root, Some(body))
            .await
            .0,
        201
    );
    // No maximum: a missing expiry stays open.
    let open = world(None).await;
    assert!(open.grant("alice", "bob", &["usage_read"]).await["expires_at"].is_null());
}

// ------------------------------------------------------------------------------------------------ list and revoke

#[tokio::test]
async fn list_filters_by_delegate_target_and_active() {
    let w = world(None).await;
    let ab = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    w.grant("alice", "carol", &["activity"]).await;
    w.grant("carol", "bob", &["runs_read"]).await;
    let ids = |v: &Value| v["items"].as_array().unwrap().len();
    let list = |q: &'static str| {
        let w = &w;
        async move { w.get(&format!("/admin/access-grants{q}"), &w.root).await }
    };
    assert_eq!(ids(&list("").await.1), 3);
    assert_eq!(ids(&list("?delegate=alice").await.1), 2);
    assert_eq!(ids(&list("?target=bob").await.1), 2);
    assert_eq!(ids(&list("?delegate=alice&target=bob").await.1), 1);
    assert_eq!(
        (
            list("?delegate=nobody").await.0,
            list("?target=nobody").await.0
        ),
        (404, 404)
    );
    assert_eq!(list("?active=maybe").await.0, 400);
    // Revoke one: it leaves active=true and enters active=false.
    assert_eq!(
        w.call(
            Method::DELETE,
            &format!("/admin/access-grants/{ab}"),
            &w.root,
            None
        )
        .await
        .0,
        204
    );
    assert_eq!(ids(&list("?active=true").await.1), 2);
    let inactive = list("?active=false").await.1;
    assert_eq!(ids(&inactive), 1);
    assert_eq!(inactive["items"][0]["id"], ab.as_str());
    assert_eq!(inactive["items"][0]["active"], false);
    assert!(inactive["items"][0]["revoked_at"].is_string());
    assert_eq!(ids(&list("").await.1), 3, "history is kept");
}

#[tokio::test]
async fn revoke_answers_204_every_time_for_a_known_grant_and_audits_the_revoke_once() {
    let w = world(None).await;
    let id = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/admin/access-grants/{id}");
    assert_eq!(w.call(Method::DELETE, &path, &w.root, None).await.0, 204);
    let rows = w.detail_rows("root").await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows[1].contains("revoked") && rows[1].contains(&id),
        "{}",
        rows[1]
    );
    // Repeating a delete is 204 and writes no second detail row; only an id that never existed is 404.
    assert_eq!(w.call(Method::DELETE, &path, &w.root, None).await.0, 204);
    let (s, v) = w
        .call(
            Method::DELETE,
            "/admin/access-grants/00000000-0000-0000-0000-000000000000",
            &w.root,
            None,
        )
        .await;
    assert_eq!(
        (s, code(&v), v["field"].as_str()),
        (404, "not_found", Some("id"))
    );
    let (s, v) = w
        .call(
            Method::DELETE,
            "/admin/access-grants/not-a-uuid",
            &w.root,
            None,
        )
        .await;
    assert_eq!(
        (s, code(&v), v["field"].as_str()),
        (400, "invalid_id", Some("id"))
    );
    assert_eq!(
        w.detail_rows("root").await.len(),
        2,
        "a repeated or refused revoke writes no detail row"
    );
    // After the revoke the pair can be granted again.
    w.grant("alice", "bob", &["activity"]).await;
}

// ------------------------------------------------------------------------------------------------ user reads

#[tokio::test]
async fn mine_lists_active_and_past_grants_with_the_delegate_and_never_the_grantor() {
    let w = world(None).await;
    let first = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    w.call(
        Method::DELETE,
        &format!("/admin/access-grants/{first}"),
        &w.root,
        None,
    )
    .await;
    let second = w.grant("carol", "bob", &["activity", "usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let bob = w.login("bob").await;
    let (s, v) = w.get("/v1/access-grants", &bob).await;
    assert_eq!(s, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let by = |id: &str| items.iter().find(|i| i["id"] == id).unwrap();
    assert_eq!(
        (
            by(&second)["active"].clone(),
            by(&second)["delegate"]["username"].clone()
        ),
        (json!(true), json!("carol"))
    );
    assert_eq!(by(&second)["delegate"]["integration"], false);
    assert_eq!(by(&second)["scopes"], json!(["activity", "usage_read"]));
    assert_eq!(by(&first)["active"], false);
    assert!(by(&first)["revoked_at"].is_string() && by(&first)["created_at"].is_string());
    // The target's view is the operator's grant object minus `target`, `granted_by` and `grantor_qualifies`: keys are omitted, never renamed.
    for i in items {
        let mut keys: Vec<&str> = i.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "active",
                "created_at",
                "delegate",
                "expires_at",
                "id",
                "reason",
                "revoked_at",
                "scopes"
            ]
        );
        assert!(i["delegate"]["id"].is_string() && i["delegate"]["integration"].is_boolean());
    }
    // The delegate is not the target: carol sees nothing of this kind about alice's view.
    assert_eq!(
        w.get("/v1/access-grants", &w.login("carol").await).await.1["items"],
        json!([])
    );
    // An API key of the target may read it (D14).
    let key = w.api_key(&bob, "bob", json!({})).await;
    assert_eq!(w.get("/v1/access-grants", &key).await.0, 200);
    assert_eq!(w.get("/v1/access-grants", "").await.0, 401);
}

#[tokio::test]
async fn mine_marks_an_expired_grant_inactive() {
    let w = world(None).await;
    let id = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    sqlx::query(
        "UPDATE access_grant SET expires_at = now() - interval '1 minute' WHERE id = $1::uuid",
    )
    .bind(&id)
    .execute(&w.pool)
    .await
    .unwrap();
    let v = w.get("/v1/access-grants", &w.login("bob").await).await.1;
    assert_eq!(
        (
            v["items"][0]["active"].clone(),
            v["items"].as_array().unwrap().len()
        ),
        (json!(false), 1)
    );
}

#[tokio::test]
async fn delegated_users_lists_the_targets_of_active_grants_and_needs_a_session() {
    let w = world(None).await;
    let g = w
        .grant("alice", "bob", &["usage_read", "approvals_decide"])
        .await;
    w.grant("alice", "carol", &["activity"]).await;
    w.grant("bob", "carol", &["usage_read"]).await;
    let alice = w.login("alice").await;
    let (s, v) = w.get("/v1/delegated/users", &alice).await;
    assert_eq!(s, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i["user"]["username"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["bob", "carol"]
    );
    assert_eq!(
        items[0]["scopes"],
        json!(["approvals_decide", "usage_read"])
    );
    assert_eq!(items[0]["grant_id"], g["id"]);
    assert_eq!(items[0]["user"]["integration"], false);
    assert!(items[0]["user"]["id"].is_string() && items[0].get("expires_at").is_some());
    // A user with no grants sees an empty list, not an error.
    assert_eq!(
        w.get("/v1/delegated/users", &w.login("carol").await)
            .await
            .1["items"],
        json!([])
    );
    // An API key is refused, with or without a tool scope.
    let key = w.api_key(&alice, "alice", json!({})).await;
    let (s, v) = w.get("/v1/delegated/users", &key).await;
    assert_eq!((s, code(&v)), (403, "session_required"), "{v}");
    let scoped = w
        .api_key(&alice, "alice", json!({"tools": ["plain"]}))
        .await;
    let (s, v) = w.get("/v1/delegated/users", &scoped).await;
    assert_eq!((s, code(&v)), (403, "key_scope"), "{v}");
}

#[tokio::test]
async fn delegated_users_drops_revoked_expired_and_integration_delegates() {
    let w = world(None).await;
    let revoked = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    w.grant("alice", "carol", &["usage_read"]).await;
    w.grant("bot", "bob", &["usage_read"]).await;
    let alice = w.login("alice").await;
    let names = |v: &Value| {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["user"]["username"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&w.get("/v1/delegated/users", &alice).await.1),
        ["bob", "carol"]
    );
    w.call(
        Method::DELETE,
        &format!("/admin/access-grants/{revoked}"),
        &w.root,
        None,
    )
    .await;
    assert_eq!(
        names(&w.get("/v1/delegated/users", &alice).await.1),
        ["carol"]
    );
    sqlx::query("UPDATE access_grant SET expires_at = now() - interval '1 second' WHERE target_id = (SELECT id FROM \"user\" WHERE username = 'carol')")
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(names(&w.get("/v1/delegated/users", &alice).await.1).is_empty());
    // alice turned integration: all her grants go inactive at once.
    w.grant("alice", "bob", &["usage_read"]).await;
    assert_eq!(
        names(&w.get("/v1/delegated/users", &alice).await.1),
        ["bob"]
    );
    w.call(
        Method::PUT,
        "/admin/users/alice/integration",
        &w.root,
        Some(json!({"integration": true})),
    )
    .await;
    assert!(names(&w.get("/v1/delegated/users", &alice).await.1).is_empty());
}

// ------------------------------------------------------------------------------------------------ usage

#[tokio::test]
async fn own_usage_is_the_callers_rollup_by_model_and_day_for_a_session_or_a_key() {
    let w = world(None).await;
    w.spend("bob", "m1", 100).await;
    w.spend("bob", "m1", 50).await;
    w.spend("bob", "m2", 7).await;
    w.spend("carol", "m1", 999).await;
    let bob = w.login("bob").await;
    let (s, v) = w.get("/v1/usage", &bob).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["user"],
        json!({"id": w.uid("bob").await, "username": "bob", "integration": false}),
        "the own report names its user like the delegated one"
    );
    let models = v["by_model"].as_array().unwrap();
    assert_eq!(
        models
            .iter()
            .map(|r| r["key"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["m1", "m2"]
    );
    assert_eq!(
        (
            models[0]["calls"].clone(),
            models[0]["output_tokens"].clone(),
            models[0]["cost_usd"].clone()
        ),
        (json!(2), json!(150), json!("3.00"))
    );
    let days = v["by_day"].as_array().unwrap();
    assert_eq!((days.len(), days[0]["calls"].clone()), (1, json!(3)));
    assert_eq!(
        days[0]["key"],
        chrono::Utc::now().date_naive().to_string().as_str()
    );
    let key = w.api_key(&bob, "bob", json!({})).await;
    assert_eq!(w.get("/v1/usage", &key).await.1["by_day"][0]["calls"], 3);
    // The range: a window that excludes today is empty; a bad one is a 400.
    let (s, v) = w
        .get("/v1/usage?from_date=2020-01-01&to_date=2020-01-31", &bob)
        .await;
    assert_eq!(
        (s, v["by_model"].clone(), v["from_date"].clone()),
        (200, json!([]), json!("2020-01-01"))
    );
    for q in [
        "from_date=garbage",
        "from_date=2026-02-01&to_date=2026-01-01",
        "from_date=2020-01-01&to_date=2022-01-01",
        "user=alice",
        "days=3",
    ] {
        assert_eq!(w.get(&format!("/v1/usage?{q}"), &bob).await.0, 400, "{q}");
    }
    let scoped = w.api_key(&bob, "bob", json!({"tools": ["plain"]})).await;
    assert_eq!(w.get("/v1/usage", &scoped).await.1["code"], "key_scope");
}

#[tokio::test]
async fn delegated_usage_needs_a_usage_read_grant_on_that_user_and_labels_the_user() {
    let w = world(None).await;
    w.spend("bob", "m1", 100).await;
    w.spend("carol", "m1", 5).await;
    w.grant("alice", "bob", &["usage_read"]).await;
    let alice = w.login("alice").await;
    let (s, v) = w.get("/v1/delegated/usage?user=bob", &alice).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["user"]["username"], "bob");
    assert_eq!(
        (
            v["user"]["integration"].clone(),
            v["user"]["id"].is_string()
        ),
        (json!(false), true)
    );
    assert_eq!(
        v["by_model"][0]["output_tokens"], 100,
        "bob's usage, not carol's"
    );
    assert_eq!(v["by_day"][0]["calls"], 1);
    assert_eq!(
        w.get(
            "/v1/delegated/usage?user=bob&from_date=2020-01-01&to_date=2020-01-02",
            &alice
        )
        .await
        .1["by_model"],
        json!([])
    );
    assert_eq!(
        w.get("/v1/delegated/usage?user=bob&from_date=nope", &alice)
            .await
            .0,
        400
    );
    assert_eq!(
        w.get("/v1/delegated/usage", &alice).await.1["code"],
        "missing_parameter"
    );
    // approvals_decide alone does not cover usage; usage_read does not cover another target.
    assert_eq!(w.get("/v1/delegated/usage?user=carol", &alice).await.0, 404);
}

#[tokio::test]
async fn a_user_that_is_unknown_or_not_visible_answers_the_same_404_body() {
    let w = world(None).await;
    w.spend("bob", "m1", 100).await;
    w.grant("alice", "carol", &["activity"]).await; // wrong scope for usage
    let alice = w.login("alice").await;
    let unknown = w.get("/v1/delegated/usage?user=nobody", &alice).await;
    assert_eq!(unknown.0, 404);
    for user in ["bob", "carol", "alice", "root"] {
        let r = w
            .get(&format!("/v1/delegated/usage?user={user}"), &alice)
            .await;
        assert_eq!(
            r, unknown,
            "{user}: no grant or the wrong scope is indistinguishable from an unknown name"
        );
    }
    // Twin: the right scope on carol opens carol.
    w.grant("bob", "carol", &["usage_read"]).await;
    assert_eq!(
        w.get("/v1/delegated/usage?user=carol", &w.login("bob").await)
            .await
            .0,
        200
    );
}

#[tokio::test]
async fn delegated_usage_stops_when_the_grant_is_revoked_expired_or_its_delegate_becomes_an_integration(
) {
    let w = world(None).await;
    w.spend("bob", "m1", 1).await;
    let id = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let alice = w.login("alice").await;
    let read = || w.get("/v1/delegated/usage?user=bob", &alice);
    assert_eq!(read().await.0, 200);
    // Expired.
    sqlx::query(
        "UPDATE access_grant SET expires_at = now() - interval '1 second' WHERE id = $1::uuid",
    )
    .bind(&id)
    .execute(&w.pool)
    .await
    .unwrap();
    assert_eq!(read().await.0, 404);
    // A new grant works again (the expired row is replaced); then revoked.
    let id2 = w.grant("alice", "bob", &["usage_read"]).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(read().await.0, 200);
    w.call(
        Method::DELETE,
        &format!("/admin/access-grants/{id2}"),
        &w.root,
        None,
    )
    .await;
    assert_eq!(read().await.0, 404);
    // Delegate turned integration, then back.
    w.grant("alice", "bob", &["usage_read"]).await;
    assert_eq!(read().await.0, 200);
    w.call(
        Method::PUT,
        "/admin/users/alice/integration",
        &w.root,
        Some(json!({"integration": true})),
    )
    .await;
    assert_eq!(read().await.0, 404);
    w.call(
        Method::PUT,
        "/admin/users/alice/integration",
        &w.root,
        Some(json!({"integration": false})),
    )
    .await;
    assert_eq!(
        read().await.0,
        200,
        "the grant row was kept; clearing the flag restores it"
    );
    // A disabled delegate loses access too: its session ends, and the grant shows inactive to the target.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'alice'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(read().await.0, 401);
    assert_eq!(
        w.get("/v1/access-grants", &w.login("bob").await).await.1["items"][0]["active"],
        false
    );
}

#[tokio::test]
async fn delegated_usage_refuses_an_api_key_even_of_the_delegate() {
    let w = world(None).await;
    w.grant("alice", "bob", &["usage_read"]).await;
    let alice = w.login("alice").await;
    let key = w.api_key(&alice, "alice", json!({})).await;
    let (s, v) = w.get("/v1/delegated/usage?user=bob", &key).await;
    assert_eq!((s, code(&v)), (403, "session_required"), "{v}");
    // The refusal does not depend on the grant: a user without one gets the same 403 from a key.
    let bob_key = w.api_key(&w.login("bob").await, "bob", json!({})).await;
    assert_eq!(
        w.get("/v1/delegated/usage?user=alice", &bob_key).await.1["code"],
        "session_required"
    );
    assert_eq!(w.get("/v1/delegated/usage?user=bob", "").await.0, 401);
}

// ------------------------------------------------------------------------------------------------ integration and erase

#[tokio::test]
async fn the_integration_route_sets_the_flag_audits_it_and_needs_admin_users() {
    let w = world(None).await;
    let (s, v) = w
        .call(
            Method::PUT,
            "/admin/users/bot/integration",
            &w.root,
            Some(json!({"integration": true})),
        )
        .await;
    assert_eq!(
        (s, v["integration"].clone(), v["username"].clone()),
        (200, json!(true), json!("bot"))
    );
    assert_eq!(
        w.get("/admin/users/bot", &w.root).await.1["integration"],
        true
    );
    assert_eq!(
        w.get("/admin/users/bob", &w.root).await.1["integration"],
        false
    );
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'admin:users' AND reason = 'user integration flag set: user=bot integration=true'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
    let (s, v) = w
        .call(
            Method::PUT,
            "/admin/users/bot/integration",
            &w.root,
            Some(json!({"integration": false})),
        )
        .await;
    assert_eq!((s, v["integration"].clone()), (200, json!(false)));
    assert_eq!(
        w.call(
            Method::PUT,
            "/admin/users/nobody/integration",
            &w.root,
            Some(json!({"integration": true}))
        )
        .await
        .0,
        404
    );
    assert_eq!(
        w.call(
            Method::PUT,
            "/admin/users/bot/integration",
            &w.root,
            Some(json!({}))
        )
        .await
        .0,
        400
    );
    let alice = w.login("alice").await;
    assert_eq!(
        w.call(
            Method::PUT,
            "/admin/users/bot/integration",
            &alice,
            Some(json!({"integration": true}))
        )
        .await
        .0,
        403
    );
}

#[tokio::test]
async fn erasing_a_user_reports_and_removes_the_grants_on_both_sides() {
    let w = world(None).await;
    w.grant("alice", "bob", &["usage_read"]).await;
    w.grant("bob", "carol", &["usage_read"]).await;
    w.grant("carol", "alice", &["usage_read"]).await;
    assert_eq!(
        w.call(Method::POST, "/admin/users/bob/disable", &w.root, None)
            .await
            .0,
        200
    );
    let (s, v) = w
        .call(Method::POST, "/admin/users/bob/erase", &w.root, None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["access_grants_removed"], 2, "{v}");
    assert_eq!(
        v["delegate_decisions_cleared"], 0,
        "the count is always reported: {v}"
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM access_grant")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 1);
}

// ------------------------------------------------------------------------------------------------ review follow-ups

#[tokio::test]
async fn a_grant_on_another_target_or_of_another_scope_opens_nothing_and_looks_like_an_unknown_user(
) {
    let w = world(None).await;
    w.spend("bob", "m1", 100).await;
    add_user(&w.pool, "dave").await;
    w.spend("dave", "m1", 100).await;
    let unknown = w
        .get("/v1/delegated/usage?user=nobody", &w.login("carol").await)
        .await;
    assert_eq!(unknown.0, 404);
    // (a) carol holds usage_read on dave only: bob is another target.
    w.grant("carol", "dave", &["usage_read"]).await;
    let carol = w.login("carol").await;
    assert_eq!(w.get("/v1/delegated/usage?user=bob", &carol).await, unknown);
    assert_eq!(w.get("/v1/delegated/usage?user=dave", &carol).await.0, 200);
    // (b) alice holds an activity-only grant on bob: not usage_read.
    w.grant("alice", "bob", &["activity"]).await;
    let alice = w.login("alice").await;
    assert_eq!(w.get("/v1/delegated/usage?user=bob", &alice).await, unknown);
    let (_, users) = w.get("/v1/delegated/users", &alice).await;
    assert_eq!(users["items"].as_array().unwrap().len(), 1, "{users}");
}

#[tokio::test]
async fn mine_shows_a_grant_inactive_once_its_delegate_is_flagged_integration() {
    let w = world(None).await;
    w.grant("alice", "bob", &["usage_read"]).await;
    let bob = w.login("bob").await;
    let active = |v: &Value| v["items"][0]["active"].clone();
    assert_eq!(
        active(&w.get("/v1/access-grants", &bob).await.1),
        json!(true)
    );
    let (s, _) = w
        .call(
            Method::PUT,
            "/admin/users/alice/integration",
            &w.root,
            Some(json!({"integration": true})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, v) = w.get("/v1/access-grants", &bob).await;
    assert_eq!(
        (active(&v), v["items"].as_array().unwrap().len()),
        (json!(false), 1)
    );
}

#[tokio::test]
async fn an_erased_target_drops_out_of_the_delegates_view_and_the_integration_route_answers_404() {
    let w = world(None).await;
    w.spend("bob", "m1", 100).await;
    w.grant("alice", "bob", &["usage_read"]).await;
    let alice = w.login("alice").await;
    assert_eq!(w.get("/v1/delegated/usage?user=bob", &alice).await.0, 200);
    // The grant row stays (as if an erase had not removed it): the active rule alone must hide the target.
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE username = 'bob'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    let (_, users) = w.get("/v1/delegated/users", &alice).await;
    assert!(users["items"].as_array().unwrap().is_empty(), "{users}");
    assert_eq!(w.get("/v1/delegated/usage?user=bob", &alice).await.0, 404);
    let (s, v) = w
        .call(
            Method::PUT,
            "/admin/users/bob/integration",
            &w.root,
            Some(json!({"integration": true})),
        )
        .await;
    assert_eq!((s, code(&v)), (404, "not_found"), "{v}");
}

#[tokio::test]
async fn a_tool_scoped_api_key_is_refused_on_the_delegated_and_mine_routes() {
    let w = world(None).await;
    w.grant("alice", "bob", &["usage_read"]).await;
    let alice = w.login("alice").await;
    let scoped = w
        .api_key(&alice, "alice", json!({"tools": ["plain"]}))
        .await;
    for path in ["/v1/delegated/users", "/v1/access-grants"] {
        let (s, v) = w.get(path, &scoped).await;
        assert_eq!((s, code(&v)), (403, "key_scope"), "{path}: {v}");
        // Twin: the session of the same user passes.
        assert_eq!(w.get(path, &alice).await.0, 200, "{path}");
    }
}

// ------------------------------------------------------------------------------------------------ RBAC review fixes

/// An operator holding only `admin admin:users` plus `rights` (no `admin:access_grants`).
async fn users_admin(w: &W, name: &str, rights: &[(&str, &str)]) -> String {
    let id = add_user(&w.pool, name).await.to_string();
    grant_role(&w.pool, "user", &id, "admin", "admin:users").await;
    for (verb, resource) in rights {
        grant_role(&w.pool, "user", &id, verb, resource).await;
    }
    w.login(name).await
}

/// F1 (docs/reviews/2026-12-06-rbac-review-triage.md): taking over a delegate (password, enable, API key, identity link) needs
/// the install-wide operator right of every scope the delegate holds in force; a revoked grant no longer counts.
#[tokio::test]
async fn impersonating_a_delegate_needs_the_operator_right_of_each_of_its_scopes() {
    let w = world(None).await;
    let g = w
        .grant("alice", "bob", &["approvals_decide", "audit_read"])
        .await;
    let otto = users_admin(&w, "otto", &[]).await;
    let pw = json!({"password": "another-horse-battery-33"});
    let (s, v) = w
        .call(
            Method::POST,
            "/admin/users/alice/password",
            &otto,
            Some(pw.clone()),
        )
        .await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"), "{v}");
    assert!(v["message"].as_str().unwrap().contains("admin:"), "{v}");
    let (s, v) = w
        .call(
            Method::POST,
            "/admin/users/alice/api-keys",
            &otto,
            Some(json!({"name": "k"})),
        )
        .await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"), "{v}");
    let link = json!({"provider": "channel:irc", "subject": "alice-nick", "username": "alice"});
    let (s, v) = w
        .call(Method::POST, "/admin/identities", &otto, Some(link))
        .await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"), "{v}");
    // Enable revives dormant grants: guarded the same way.
    assert_eq!(
        w.call(Method::POST, "/admin/users/alice/disable", &w.root, None)
            .await
            .0,
        200
    );
    let (s, v) = w
        .call(Method::POST, "/admin/users/alice/enable", &otto, None)
        .await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"), "{v}");
    // Twin: an operator holding both operator rights passes.
    let olga = users_admin(
        &w,
        "olga",
        &[("admin", "admin:approvals"), ("read", "admin:audit")],
    )
    .await;
    assert_eq!(
        w.call(Method::POST, "/admin/users/alice/enable", &olga, None)
            .await
            .0,
        200
    );
    let (s, v) = w
        .call(
            Method::POST,
            "/admin/users/alice/password",
            &olga,
            Some(pw.clone()),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    // Twin: once the grant is revoked, the narrow operator passes too.
    let id = g["id"].as_str().unwrap();
    assert_eq!(
        w.call(
            Method::DELETE,
            &format!("/admin/access-grants/{id}"),
            &w.root,
            None
        )
        .await
        .0,
        204
    );
    let (s, v) = w
        .call(Method::POST, "/admin/users/alice/password", &otto, Some(pw))
        .await;
    assert_eq!(s, 200, "{v}");
}

/// F4: setting a password ends every session of that user issued before it (a fresh login works); other users keep theirs.
#[tokio::test]
async fn a_password_set_ends_the_users_earlier_sessions_only() {
    let w = world(None).await;
    let alice = w.login("alice").await;
    let bob = w.login("bob").await;
    assert_eq!(w.get("/admin/whoami", &alice).await.0, 200);
    let new_pw = "another-horse-battery-33";
    let (s, v) = w
        .call(
            Method::POST,
            "/admin/users/alice/password",
            &w.root,
            Some(json!({"password": new_pw})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        w.get("/admin/whoami", &alice).await.0,
        401,
        "the earlier session is over"
    );
    assert_eq!(
        w.get("/admin/whoami", &bob).await.0,
        200,
        "another user's session is untouched"
    );
    assert_eq!(
        w.get("/admin/whoami", &w.root).await.0,
        200,
        "the operator's own session is untouched"
    );
    let fresh = http_login(w.addr, "alice", new_pw).await;
    assert_eq!(w.get("/admin/whoami", &fresh).await.0, 200);
}

/// F7: the integration flag is guarded like a password reset, and clearing it on a user with in-force grants as delegate (which
/// revives them) also needs `admin admin:access_grants`.
#[tokio::test]
async fn the_integration_flag_is_escalation_guarded_and_reviving_grants_needs_admin_access_grants()
{
    let w = world(None).await;
    w.grant("alice", "bob", &["approvals_decide"]).await;
    let otto = users_admin(&w, "otto", &[]).await;
    let olga = users_admin(&w, "olga", &[("admin", "admin:approvals")]).await;
    let put = |flag: bool| Some(json!({"integration": flag}));
    let path = "/admin/users/alice/integration";
    let (s, v) = w.call(Method::PUT, path, &otto, put(true)).await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"), "{v}");
    let (s, v) = w.call(Method::PUT, path, &olga, put(true)).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = w.call(Method::PUT, path, &olga, put(false)).await;
    assert_eq!((s, code(&v)), (403, "escalation_refused"), "{v}");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("admin:access_grants"),
        "{v}"
    );
    assert_eq!(
        w.get("/admin/users/alice", &w.root).await.1["integration"],
        true,
        "unchanged"
    );
    // Twins: a superuser clears it; a user with no grants as delegate is flagged and cleared by the narrow operator.
    assert_eq!(w.call(Method::PUT, path, &w.root, put(false)).await.0, 200);
    for flag in [true, false] {
        let (s, v) = w
            .call(
                Method::PUT,
                "/admin/users/carol/integration",
                &otto,
                put(flag),
            )
            .await;
        assert_eq!(s, 200, "{v}");
    }
}

// ------------------------------------------------------------------------------------------------ O4: standing

#[tokio::test]
async fn a_grant_is_inactive_while_its_target_is_disabled_and_returns_when_it_is_enabled() {
    let w = world(None).await;
    w.spend("bob", "m1", 1).await;
    w.grant("alice", "bob", &["usage_read", "approvals_read"])
        .await;
    let alice = w.login("alice").await;
    let seen = || async {
        (
            w.get("/v1/delegated/usage?user=bob", &alice).await.0,
            w.get("/v1/delegated/approvals?user=bob", &alice).await.0,
            w.get("/v1/delegated/users", &alice).await.1["items"]
                .as_array()
                .unwrap()
                .len(),
        )
    };
    assert_eq!(seen().await, (200, 200, 1));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'bob'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        seen().await,
        (404, 404, 0),
        "a disabled target is not visible"
    );
    let listed = w.get("/admin/access-grants?active=false", &w.root).await.1;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE username = 'bob'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(seen().await, (200, 200, 1), "enabling restores the grant");
}

#[tokio::test]
async fn grantor_qualifies_follows_the_creators_current_rights_and_filters_but_never_deactivates() {
    let w = world(None).await;
    let op = w.operator("op", &[("read", "admin:usage")]).await;
    assert_eq!(
        w.grant_as(&op, "alice", "bob", &["usage_read"]).await.0,
        201
    );
    w.grant("carol", "bob", &["usage_read"]).await; // created by the superuser
    w.spend("bob", "m1", 1).await;
    let flags = || async {
        let v = w.get("/admin/access-grants", &w.root).await.1;
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["delegate"]["username"].as_str().unwrap().to_string(),
                    i["grantor_qualifies"].as_bool().unwrap(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let both = |a, c| [("alice".to_string(), a), ("carol".to_string(), c)].into();
    assert_eq!(flags().await, both(true, true));
    // The operator loses the usage right: the flag drops, the grant keeps working.
    let op_id = w.uid("op").await.to_string();
    sqlx::query("DELETE FROM role_binding WHERE subject_id = $1")
        .bind(&op_id)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(flags().await, both(false, true));
    let alice = w.login("alice").await;
    assert_eq!(w.get("/v1/delegated/usage?user=bob", &alice).await.0, 200);
    let only = |q: &'static str| {
        let w = &w;
        async move {
            let v = w.get(&format!("/admin/access-grants{q}"), &w.root).await;
            assert_eq!(v.0, 200, "{q}: {}", v.1);
            v.1["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["delegate"]["username"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(only("?grantor_qualifies=false").await, ["alice"]);
    assert_eq!(only("?grantor_qualifies=true").await, ["carol"]);
    assert_eq!(
        only("?grantor_qualifies=false&active=true").await,
        ["alice"]
    );
}

// ------------------------------------------------------------------------------------------------ conventions: paging, codes

/// The ids of one list response.
fn page_ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect()
}

impl W {
    /// Walks `path` (a path with a query, or without) with `limit` rows per page; the page sizes and every id in order.
    async fn walk(&self, token: &str, path: &str, limit: usize) -> (Vec<usize>, Vec<String>) {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (mut sizes, mut ids, mut cursor) = (Vec::new(), Vec::new(), None::<String>);
        loop {
            let url = match &cursor {
                Some(c) => format!("{path}{sep}limit={limit}&cursor={c}"),
                None => format!("{path}{sep}limit={limit}"),
            };
            let (s, v) = self.get(&url, token).await;
            assert_eq!(s, 200, "{url}: {v}");
            sizes.push(page_ids(&v).len());
            ids.extend(page_ids(&v));
            match v["next_cursor"].as_str() {
                Some(c) => cursor = Some(c.to_string()),
                None => return (sizes, ids),
            }
            assert!(sizes.len() < 50, "the walk does not end");
        }
    }
}

/// Seven grants over alice, bob, carol and bot, created in this order (newest last); the first two are then revoked.
async fn seven_grants(w: &W) -> Vec<String> {
    let pairs = [
        ("alice", "bob"),
        ("alice", "carol"),
        ("bob", "alice"),
        ("bob", "carol"),
        ("carol", "alice"),
        ("carol", "bob"),
        ("bot", "alice"),
    ];
    let mut ids = Vec::new();
    for (d, t) in pairs {
        ids.push(
            w.grant(d, t, &["usage_read"]).await["id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    ids
}

#[tokio::test]
async fn the_operator_list_pages_by_keyset_and_every_filter_holds_across_pages() {
    let w = world(None).await;
    let created = seven_grants(&w).await;
    for id in &created[..2] {
        let path = format!("/admin/access-grants/{id}");
        assert_eq!(w.call(Method::DELETE, &path, &w.root, None).await.0, 204);
    }
    let newest_first: Vec<String> = created.iter().rev().cloned().collect();
    let (sizes, ids) = w.walk(&w.root, "/admin/access-grants", 3).await;
    assert_eq!(
        (sizes, ids),
        (vec![3, 3, 1], newest_first.clone()),
        "three pages, newest first, every row once"
    );
    // The last page has no cursor; a page that exactly fits does not promise another.
    let (_, v) = w.get("/admin/access-grants?limit=7", &w.root).await;
    assert!(v["next_cursor"].is_null() && page_ids(&v).len() == 7, "{v}");
    // Filters are applied before the page is cut, so every page but the last is full and no row is skipped.
    let (sizes, ids) = w.walk(&w.root, "/admin/access-grants?active=true", 2).await;
    assert_eq!(sizes, vec![2, 2, 1]);
    assert_eq!(ids, newest_first[..5].to_vec());
    let (sizes, ids) = w
        .walk(&w.root, "/admin/access-grants?active=false", 1)
        .await;
    assert_eq!((sizes, ids), (vec![1, 1], newest_first[5..].to_vec()));
    let (sizes, ids) = w
        .walk(&w.root, "/admin/access-grants?delegate=bob", 1)
        .await;
    assert_eq!((sizes, ids.len()), (vec![1, 1], 2));
    let (_, ids) = w
        .walk(&w.root, "/admin/access-grants?target=alice&active=true", 2)
        .await;
    assert_eq!(ids.len(), 3, "bob, carol and bot onto alice");
    // Unknown usernames in a filter are 404 naming the field, on any page.
    let (s, v) = w
        .get("/admin/access-grants?target=nobody&limit=1", &w.root)
        .await;
    assert_eq!(
        (s, code(&v), v["field"].as_str()),
        (404, "not_found", Some("target"))
    );
}

#[tokio::test]
async fn there_is_no_silent_cap_a_list_of_more_than_500_rows_is_walked_to_its_end() {
    let w = world(None).await;
    let (alice, bob) = (w.uid("alice").await, w.uid("bob").await);
    sqlx::query(
        "INSERT INTO access_grant (delegate_id, target_id, scopes, granted_by, reason, created_at, revoked_at, revoked_by) \
         SELECT $1, $2, '{usage_read}', $3, 'churn', now() - make_interval(secs => i), now(), $3 FROM generate_series(1, 520) AS i",
    )
    .bind(alice)
    .bind(bob)
    .bind(w.uid("root").await)
    .execute(&w.pool)
    .await
    .unwrap();
    let (sizes, ids) = w.walk(&w.root, "/admin/access-grants", 500).await;
    assert_eq!((sizes, ids.len()), (vec![500, 20], 520));
    let bob_token = w.login("bob").await;
    let (sizes, ids) = w.walk(&bob_token, "/v1/access-grants", 500).await;
    assert_eq!(
        (sizes, ids.len()),
        (vec![500, 20], 520),
        "the target's own list is not capped either"
    );
    let (s, v) = w.get("/admin/access-grants?limit=501", &w.root).await;
    assert_eq!(
        (s, code(&v), v["field"].as_str()),
        (400, "invalid_limit", Some("limit"))
    );
}

#[tokio::test]
async fn the_target_and_delegate_lists_page_by_keyset_too() {
    let w = world(None).await;
    seven_grants(&w).await;
    let alice = w.login("alice").await;
    let (sizes, ids) = w.walk(&alice, "/v1/access-grants", 2).await;
    assert_eq!(
        (sizes, ids.len()),
        (vec![2, 1], 3),
        "bob, carol and bot onto alice"
    );
    let (sizes, _) = w
        .walk(&w.login("carol").await, "/v1/access-grants", 1)
        .await;
    assert_eq!(sizes, vec![1, 1], "alice and bob onto carol");
    // A delegate's targets, by username.
    let (s, v) = w
        .get("/v1/delegated/users?limit=1", &w.login("alice").await)
        .await;
    assert_eq!(s, 200);
    assert_eq!(v["items"][0]["user"]["username"], "bob");
    let cursor = v["next_cursor"].as_str().unwrap().to_string();
    let (_, v) = w
        .get(
            &format!("/v1/delegated/users?limit=1&cursor={cursor}"),
            &w.login("alice").await,
        )
        .await;
    assert_eq!(
        (
            v["items"][0]["user"]["username"].clone(),
            v["next_cursor"].clone()
        ),
        (json!("carol"), Value::Null)
    );
}

#[tokio::test]
async fn the_grantor_qualifies_filter_gives_full_pages_across_pages() {
    let w = world(None).await;
    let op = w.operator("op", &[("read", "admin:usage")]).await;
    // Created in this order: the operator's grants and the superuser's alternate, so a page of the filtered list must skip rows.
    let pairs = [
        ("alice", "bob", true),
        ("alice", "carol", false),
        ("bob", "alice", true),
        ("bob", "carol", false),
        ("carol", "alice", true),
        ("carol", "bob", false),
        ("bot", "alice", true),
    ];
    for (d, t, by_op) in pairs {
        let token = if by_op { &op } else { &w.root };
        assert_eq!(w.grant_as(token, d, t, &["usage_read"]).await.0, 201);
    }
    let op_id = w.uid("op").await.to_string();
    sqlx::query("DELETE FROM role_binding WHERE subject_id = $1")
        .bind(&op_id)
        .execute(&w.pool)
        .await
        .unwrap();
    let (sizes, ids) = w
        .walk(&w.root, "/admin/access-grants?grantor_qualifies=false", 3)
        .await;
    assert_eq!(
        (sizes, ids.len()),
        (vec![3, 1], 4),
        "the operator's four grants, pages full although superuser rows lie between"
    );
    let (sizes, ids) = w
        .walk(&w.root, "/admin/access-grants?grantor_qualifies=true", 2)
        .await;
    assert_eq!((sizes, ids.len()), (vec![2, 1], 3));
    let (_, all) = w.walk(&w.root, "/admin/access-grants", 7).await;
    assert_eq!(all.len(), 7);
    let (sizes, _) = w
        .walk(
            &w.root,
            "/admin/access-grants?grantor_qualifies=false&active=true",
            1,
        )
        .await;
    assert_eq!(sizes, vec![1, 1, 1, 1], "combined filters page too");
    let (_, v) = w
        .get(
            "/admin/access-grants?grantor_qualifies=false&limit=4",
            &w.root,
        )
        .await;
    assert!(
        v["next_cursor"].is_null(),
        "a page that holds the last match does not promise another: {v}"
    );
}

#[tokio::test]
async fn the_grantor_qualifies_scan_is_bounded_and_a_walk_of_the_cursor_still_finds_every_match() {
    let w = world(None).await;
    let op = w.operator("op", &[("read", "admin:usage")]).await;
    // Three qualifying grants (the superuser's), then 45 newer ones of an operator who is then stripped of every right: newest first,
    // a page of `grantor_qualifies=true` must scan past all 45 before it sees a match.
    for d in ["alice", "bob", "carol"] {
        w.grant(d, "bot", &["usage_read"]).await;
    }
    for i in 0..45 {
        sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ($1, 'active')"#)
            .bind(format!("d{i}"))
            .execute(&w.pool)
            .await
            .unwrap();
        assert_eq!(
            w.grant_as(&op, &format!("d{i}"), "alice", &["usage_read"])
                .await
                .0,
            201
        );
    }
    sqlx::query("DELETE FROM role_binding WHERE subject_id = $1")
        .bind(w.uid("op").await.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    let (s, first) = w
        .get(
            "/admin/access-grants?grantor_qualifies=true&limit=1",
            &w.root,
        )
        .await;
    assert_eq!(s, 200, "{first}");
    assert_eq!(
        first["items"].as_array().unwrap().len(),
        0,
        "the scan stops at its cap with a short page: {first}"
    );
    assert!(
        first["next_cursor"].is_string(),
        "and a cursor to continue from: {first}"
    );
    let (sizes, ids) = w
        .walk(&w.root, "/admin/access-grants?grantor_qualifies=true", 1)
        .await;
    assert_eq!(
        ids.len(),
        3,
        "every match is found by following next_cursor: {sizes:?}"
    );
    assert_eq!(sizes.iter().sum::<usize>(), 3);
    let (_, none) = w
        .walk(&w.root, "/admin/access-grants?grantor_qualifies=false", 20)
        .await;
    assert_eq!(
        none.len(),
        45,
        "the other side of the filter loses nothing either"
    );
}

#[tokio::test]
async fn without_read_admin_users_an_unavailable_user_looks_like_an_unknown_one_on_create() {
    let w = world(None).await;
    for (name, status) in [("dis", "disabled"), ("pen", "pending")] {
        add_user(&w.pool, name).await;
        sqlx::query(r#"UPDATE "user" SET status = $2 WHERE username = $1"#)
            .bind(name)
            .bind(status)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let erased = add_user(&w.pool, "gone").await;
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#)
        .bind(erased)
        .execute(&w.pool)
        .await
        .unwrap();
    let op = w.operator("op", &[("read", "admin:usage")]).await; // admin:access_grants, no read admin:users
    let reader = w
        .operator("rd", &[("read", "admin:users"), ("read", "admin:usage")])
        .await;
    for (slot, side) in [("delegate", "alice"), ("target", "bob")] {
        for name in ["nobody", "dis", "pen", "gone"] {
            let (delegate, target) = if slot == "delegate" {
                (name, side)
            } else {
                (side, name)
            };
            let (s, v) = w.grant_as(&op, delegate, target, &["usage_read"]).await;
            assert_eq!(
                (s, code(&v), v["field"].as_str(), v["message"].clone()),
                (
                    404,
                    "not_found",
                    Some(slot),
                    json!(format!("no user named `{name}`"))
                ),
                "{slot}={name} without read admin:users"
            );
            // The twin: a caller who can read the user directory is told what is wrong.
            let (s, v) = w.grant_as(&reader, delegate, target, &["usage_read"]).await;
            let want = if name == "nobody" {
                (404, "not_found")
            } else if slot == "delegate" {
                (409, "delegate_unavailable")
            } else {
                (409, "target_unavailable")
            };
            assert_eq!(
                (s, code(&v)),
                want,
                "{slot}={name} with read admin:users: {v}"
            );
        }
    }
}

#[tokio::test]
async fn every_refusal_has_its_own_code_one_status_a_field_and_a_message_that_says_what_to_change()
{
    let w = world(None).await;
    w.call(
        Method::PUT,
        "/admin/users/bot/integration",
        &w.root,
        Some(json!({"integration": true})),
    )
    .await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'carol'"#)
        .execute(&w.pool)
        .await
        .unwrap();
    let cases = [
        ("alice", "alice", "same_user", 400, "target"),
        ("root", "bob", "grantor_is_delegate", 400, "delegate"),
        ("bot", "bob", "delegate_is_integration", 400, "delegate"),
        ("carol", "bob", "delegate_unavailable", 409, "delegate"),
        ("alice", "carol", "target_unavailable", 409, "target"),
    ];
    for (delegate, target, want, status, field) in cases {
        let (s, v) = w.grant_as(&w.root, delegate, target, &["usage_read"]).await;
        assert_eq!(
            (s, code(&v), v["field"].as_str()),
            (status, want, Some(field)),
            "{v}"
        );
        let message = v["message"].as_str().unwrap();
        assert!(
            message.len() > 20 && !message.contains("was refused") && !message.contains(want),
            "{message}"
        );
    }
    let (s, v) = w.grant_as(&w.root, "alice", "bob", &["usage_read"]).await;
    assert_eq!(s, 201, "the twin without the fault is created: {v}");
    let (s, v) = w.grant_as(&w.root, "alice", "bob", &["activity"]).await;
    assert_eq!((s, code(&v)), (409, "grant_exists"));
    let body = json!({"delegate": "alice", "target": "bob", "scopes": ["usage_read"], "reason": "r", "expires_at": "tomorrow"});
    let (s, v) = w
        .call(Method::POST, "/admin/access-grants", &w.root, Some(body))
        .await;
    assert_eq!(
        (s, code(&v), v["field"].as_str()),
        (400, "invalid_body", Some("expires_at"))
    );
    let (s, v) = w
        .call(
            Method::POST,
            "/admin/access-grants",
            &w.root,
            Some(json!({"delegate": "a"})),
        )
        .await;
    assert_eq!((s, code(&v)), (400, "missing_field"));
}

#[tokio::test]
async fn create_answers_201_with_the_full_operator_object_and_one_user_reference_shape() {
    let w = world(None).await;
    let g = w.grant("alice", "bob", &["usage_read"]).await;
    let mut keys: Vec<&str> = g.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "active",
            "created_at",
            "delegate",
            "expires_at",
            "granted_by",
            "grantor_qualifies",
            "id",
            "reason",
            "revoked_at",
            "scopes",
            "target"
        ]
    );
    for who in ["delegate", "target", "granted_by"] {
        let mut k: Vec<&str> = g[who]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        k.sort_unstable();
        assert_eq!(k, ["id", "integration", "username"], "{who}");
    }
    assert_eq!(g["grantor_qualifies"], true);
    assert!(
        g["created_at"].as_str().unwrap().ends_with('Z')
            && g["created_at"].as_str().unwrap().len() == 24
    );
    // The listing shows the same object.
    let (_, v) = w.get("/admin/access-grants", &w.root).await;
    assert_eq!(v["items"][0], g);
}
