//! Admin API keys (forgejo #1): create/list/get/revoke routes, `kcak_` bearer authentication, and the cross-user
//! authorization matrix. Fixture helpers are copied per this crate's convention (each `tests/*.rs` is its own crate).

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

async fn seed_user(pool: &PgPool, username: &str, password: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2::Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn grant(pool: &PgPool, user: Uuid, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user.to_string())
    .execute(pool)
    .await
    .unwrap();
}

struct Env {
    /// Bearer -> username of every token this test logged in or minted: a call on `/admin/users/<owner>/api-keys...` with the owner's own
    /// credential goes to the owner's route `/v1/api-keys...` (cycle C moved self-service there).
    owners: std::sync::Mutex<std::collections::HashMap<String, String>>,
    pool: PgPool,
    addr: std::net::SocketAddr,
    client: reqwest::Client,
    _guard: kubeclaw_test_support::Guard,
}

async fn env() -> Env {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool.clone(),
        Arc::new(Catalog::default()),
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
    Env {
        owners: Default::default(),
        pool,
        addr,
        client: reqwest::Client::new(),
        _guard: guard,
    }
}

impl Env {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    async fn login(&self, username: &str, password: &str) -> String {
        let token = self
            .client
            .post(self.url("/v1/session"))
            .json(&json!({ "type": "local", "username": username, "password": password }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        self.owners
            .lock()
            .unwrap()
            .insert(token.clone(), username.to_string());
        token
    }

    /// The path a call really takes: the owner's own key routes are `/v1/api-keys`, the rest stays as given.
    fn route(&self, method: &reqwest::Method, path: &str, bearer: &str) -> String {
        let owner = self.owners.lock().unwrap().get(bearer).cloned();
        let Some(owner) = owner else {
            return path.to_string();
        };
        let Some(rest) = path.strip_prefix(&format!("/admin/users/{owner}/api-keys")) else {
            return path.to_string();
        };
        // Revoke-all (`DELETE` with no id) has no own route.
        if rest.is_empty() && method == reqwest::Method::DELETE {
            return path.to_string();
        }
        format!("/v1/api-keys{rest}")
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        bearer: &str,
        body: Option<Value>,
    ) -> reqwest::Response {
        let mut r = self
            .client
            .request(method.clone(), self.url(&self.route(&method, path, bearer)))
            .bearer_auth(bearer);
        if let Some(b) = body {
            r = r.json(&b);
        }
        r.send().await.unwrap()
    }

    async fn create_key(&self, bearer: &str, user: &str, name: &str) -> reqwest::Response {
        self.call(
            reqwest::Method::POST,
            &format!("/admin/users/{user}/api-keys"),
            bearer,
            Some(json!({ "name": name })),
        )
        .await
    }

    /// Creates a key via `bearer` and returns (id, plaintext).
    async fn mint(&self, bearer: &str, user: &str, name: &str) -> (String, String) {
        let resp = self.create_key(bearer, user, name).await;
        assert_eq!(resp.status(), 201);
        let v: Value = resp.json().await.unwrap();
        let key: String = v["key"].as_str().unwrap().into();
        let owner = self.owners.lock().unwrap().get(bearer).cloned();
        if let Some(owner) = owner.filter(|o| o == user) {
            self.owners.lock().unwrap().insert(key.clone(), owner);
        }
        (v["id"].as_str().unwrap().into(), key)
    }

    async fn status(&self, method: reqwest::Method, path: &str, bearer: &str) -> u16 {
        self.call(method, path, bearer, None)
            .await
            .status()
            .as_u16()
    }
}

use reqwest::Method;

#[tokio::test]
async fn create_returns_plaintext_once_and_list_and_get_never_do() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", "pw").await;
    let session = e.login("alice", "pw").await;

    let resp = e.create_key(&session, "alice", "ci").await;
    assert_eq!(resp.status(), 201);
    let created: Value = resp.json().await.unwrap();
    let key = created["key"].as_str().unwrap();
    assert!(key.starts_with("kcak_"));
    assert_eq!(created["name"], "ci");
    assert_eq!(created["prefix"], &key[5..13]);
    assert!(created["expires_at"].is_null());
    assert!(created["created_at"].is_string());
    let id = created["id"].as_str().unwrap();

    let list = e
        .call(Method::GET, "/admin/users/alice/api-keys", &session, None)
        .await
        .text()
        .await
        .unwrap();
    let get = e
        .call(
            Method::GET,
            &format!("/admin/users/alice/api-keys/{id}"),
            &session,
            None,
        )
        .await
        .text()
        .await
        .unwrap();
    for body in [&list, &get] {
        assert!(!body.contains(key), "plaintext leaked: {body}");
        assert!(!body.contains("key_hash"));
        assert!(body.contains(created["prefix"].as_str().unwrap()));
    }
    let list: Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(list["next_cursor"].is_null());

    // Only the hash is stored.
    let stored: String =
        sqlx::query_scalar("SELECT key_hash FROM admin_api_key WHERE user_id = $1")
            .bind(alice)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(stored, kubeclaw_store::api_key::hash_key(key));
    assert_ne!(stored, key);
}

#[tokio::test]
async fn key_authenticates_as_its_owner_with_exactly_the_owners_grants() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", "pw").await;
    grant(&e.pool, alice, "admin:users").await;
    let session = e.login("alice", "pw").await;
    let (_, key) = e.mint(&session, "alice", "ci").await;

    let who: Value = e
        .call(Method::GET, "/v1/session", &key, None)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(who["user"]["username"], "alice");
    assert_eq!(e.status(Method::GET, "/admin/users", &key).await, 200);
    // alice holds admin:users and nothing else.
    assert_eq!(e.status(Method::GET, "/admin/roles", &key).await, 403);
}

#[tokio::test]
async fn revoked_expired_disabled_owner_and_unknown_keys_are_401() {
    let e = env().await;
    seed_user(&e.pool, "alice", "pw").await;
    let session = e.login("alice", "pw").await;

    // Baseline: a good key works.
    let (id_ok, ok) = e.mint(&session, "alice", "ok").await;
    assert_eq!(e.status(Method::GET, "/v1/session", &ok).await, 200);

    // Revoked.
    let (id_rev, rev) = e.mint(&session, "alice", "rev").await;
    assert_eq!(
        e.status(
            Method::DELETE,
            &format!("/admin/users/alice/api-keys/{id_rev}"),
            &session
        )
        .await,
        204
    );
    assert_eq!(e.status(Method::GET, "/v1/session", &rev).await, 401);

    // Expired.
    let (id_exp, exp) = e.mint(&session, "alice", "exp").await;
    sqlx::query("UPDATE admin_api_key SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(Uuid::parse_str(&id_exp).unwrap())
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(e.status(Method::GET, "/v1/session", &exp).await, 401);

    // Malformed kcak_ tokens are refused before any lookup.
    for malformed in ["kcak_", "kcak_short", &format!("kcak_{}", "A".repeat(44))] {
        assert_eq!(e.status(Method::GET, "/v1/session", malformed).await, 401);
    }

    // Unknown / malformed kcak_ keys: the same bare 401 as any other bad token.
    let bad = e.call(Method::GET, "/v1/session", "kcak_nope", None).await;
    let other = e.call(Method::GET, "/v1/session", "nope", None).await;
    assert_eq!(bad.status(), 401);
    assert_eq!(bad.text().await.unwrap(), other.text().await.unwrap());

    // Disabled owner: refused while disabled, and the still-valid key works again once re-enabled.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'alice'"#)
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(e.status(Method::GET, "/v1/session", &ok).await, 401);
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE username = 'alice'"#)
        .execute(&e.pool)
        .await
        .unwrap();
    assert_eq!(e.status(Method::GET, "/v1/session", &ok).await, 200);
    let _ = id_ok;
}

#[tokio::test]
async fn cross_user_authorization_matrix() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", "pw").await;
    grant(&e.pool, alice, "admin:users").await;
    seed_user(&e.pool, "bob", "pw").await;
    let dave = seed_user(&e.pool, "dave", "pw").await;
    grant(&e.pool, dave, "admin:roles").await;

    let alice_s = e.login("alice", "pw").await;
    let bob_s = e.login("bob", "pw").await;
    let (alice_key_id, _) = e.mint(&alice_s, "alice", "a1").await;

    // bob (no grants): own keys yes, via session or via his own key.
    let (_, bob_key) = e.mint(&bob_s, "bob", "b1").await;
    assert_eq!(
        e.status(Method::GET, "/admin/users/bob/api-keys", &bob_s)
            .await,
        200
    );
    assert_eq!(
        e.status(Method::GET, "/admin/users/bob/api-keys", &bob_key)
            .await,
        200
    );
    // A key cannot mint keys, even for its own owner; list and revoke remain allowed.
    let denied = e.create_key(&bob_key, "bob", "b2").await;
    assert_eq!(denied.status(), 403);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["code"],
        "api_key_cannot_mint"
    );

    // bob may not touch alice's keys, by session or by key; unknown users look the same (no existence oracle).
    for bearer in [&bob_s, &bob_key] {
        assert_eq!(e.create_key(bearer, "alice", "x").await.status(), 403);
        assert_eq!(e.create_key(bearer, "ghost", "x").await.status(), 403);
        assert_eq!(
            e.status(Method::GET, "/admin/users/alice/api-keys", bearer)
                .await,
            403
        );
        let item = format!("/admin/users/alice/api-keys/{alice_key_id}");
        assert_eq!(e.status(Method::GET, &item, bearer).await, 403);
        assert_eq!(e.status(Method::DELETE, &item, bearer).await, 403);
    }
    // ...and alice's key is untouched.
    let revoked: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM admin_api_key WHERE id = $1")
            .bind(Uuid::parse_str(&alice_key_id).unwrap())
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert!(revoked.is_none());

    // alice (admin:users): can list and manage bob's keys, and mint one for bob (bob has no grants to dominate).
    assert_eq!(
        e.status(Method::GET, "/admin/users/bob/api-keys", &alice_s)
            .await,
        200
    );
    let (bob_k_by_alice, _) = e.mint(&alice_s, "bob", "from-alice").await;
    assert_eq!(
        e.status(
            Method::DELETE,
            &format!("/admin/users/bob/api-keys/{bob_k_by_alice}"),
            &alice_s
        )
        .await,
        204
    );
    // An admin:users holder gets 404 (not 403) for a user that does not exist.
    assert_eq!(e.create_key(&alice_s, "ghost", "x").await.status(), 404);
    // ...but cannot mint a key for a user holding grants she lacks (impersonation).
    assert_eq!(e.create_key(&alice_s, "dave", "x").await.status(), 403);

    // A key owned by an admin:users holder carries that right; a key of a non-holder does not.
    let (_, alice_key) = e.mint(&alice_s, "alice", "a2").await;
    let via_key = e.create_key(&alice_key, "bob", "via-key").await;
    assert_eq!(
        via_key.status(),
        403,
        "even an admin:users holder's key cannot mint"
    );
    assert_eq!(
        via_key.json::<Value>().await.unwrap()["code"],
        "api_key_cannot_mint"
    );
    assert_eq!(
        e.status(Method::GET, "/admin/users/bob/api-keys", &alice_key)
            .await,
        200
    );
    assert_eq!(
        e.status(Method::GET, "/admin/users/alice/api-keys", &bob_key)
            .await,
        403
    );

    // A key id under the wrong user is 404.
    let (bob_id, _) = e.mint(&bob_s, "bob", "b3").await;
    assert_eq!(
        e.status(
            Method::GET,
            &format!("/admin/users/alice/api-keys/{bob_id}"),
            &alice_s
        )
        .await,
        404
    );
}

#[tokio::test]
async fn create_validation_and_revoke_semantics() {
    let e = env().await;
    seed_user(&e.pool, "alice", "pw").await;
    let s = e.login("alice", "pw").await;
    let path = "/admin/users/alice/api-keys";
    let post = |body: Value| e.call(Method::POST, path, &s, Some(body));

    assert_eq!(post(json!({"name": ""})).await.status(), 400);
    assert_eq!(
        post(json!({"name": "n", "expires_in_secs": 59}))
            .await
            .status(),
        400
    );
    assert_eq!(
        post(json!({"name": "n", "expires_in_secs": 315_360_001u64}))
            .await
            .status(),
        400
    );
    let ok = post(json!({"name": "n", "expires_in_secs": 3600})).await;
    assert_eq!(ok.status(), 201);
    let ok: Value = ok.json().await.unwrap();
    assert!(ok["expires_at"].is_string());
    let max = post(json!({"name": "m", "expires_in_secs": 315_360_000u64})).await;
    assert_eq!(max.status(), 201);
    // Name unique per user.
    assert_eq!(post(json!({"name": "n"})).await.status(), 409);

    // DELETE is idempotent; the row stays, marked revoked; unknown id is 404.
    let item = format!("/admin/users/alice/api-keys/{}", ok["id"].as_str().unwrap());
    assert_eq!(e.status(Method::DELETE, &item, &s).await, 204);
    assert_eq!(e.status(Method::DELETE, &item, &s).await, 204);
    let got: Value = e
        .call(Method::GET, &item, &s, None)
        .await
        .json()
        .await
        .unwrap();
    assert!(got["revoked_at"].is_string());
    assert_eq!(
        e.status(
            Method::DELETE,
            &format!("/admin/users/alice/api-keys/{}", Uuid::new_v4()),
            &s
        )
        .await,
        404
    );

    // Unauthenticated.
    assert_eq!(
        e.client.get(e.url(path)).send().await.unwrap().status(),
        401
    );
    // A key is not a session: logout refuses it and leaves it working.
    let (_, key) = e.mint(&s, "alice", "lo").await;
    assert_eq!(e.status(Method::DELETE, "/v1/session", &key).await, 400);
    assert_eq!(e.status(Method::GET, "/v1/session", &key).await, 200);
}

#[tokio::test]
async fn last_used_is_recorded_at_most_once_a_minute() {
    let e = env().await;
    seed_user(&e.pool, "alice", "pw").await;
    let s = e.login("alice", "pw").await;
    let (id, key) = e.mint(&s, "alice", "lu").await;
    let id = Uuid::parse_str(&id).unwrap();
    let last = || async {
        sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT last_used_at FROM admin_api_key WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&e.pool)
        .await
        .unwrap()
    };
    assert!(last().await.is_none());
    e.status(Method::GET, "/v1/session", &key).await;
    let first = last().await.expect("first use recorded");

    // Within the minute: no further write.
    e.status(Method::GET, "/v1/session", &key).await;
    assert_eq!(last().await, Some(first));

    // Older than a minute: refreshed.
    sqlx::query(
        "UPDATE admin_api_key SET last_used_at = now() - interval '2 minutes' WHERE id = $1",
    )
    .bind(id)
    .execute(&e.pool)
    .await
    .unwrap();
    let stale = last().await.unwrap();
    e.status(Method::GET, "/v1/session", &key).await;
    assert!(last().await.unwrap() > stale);
}

#[tokio::test]
async fn create_and_revoke_are_audited_without_the_key() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", "pw").await;
    let s = e.login("alice", "pw").await;
    let (id, key) = e.mint(&s, "alice", "aud").await;
    e.status(
        Method::DELETE,
        &format!("/admin/users/alice/api-keys/{id}"),
        &s,
    )
    .await;
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE principal = $1 AND resource = 'admin:users' AND reason LIKE '% api key %' ORDER BY created_at, id",
    )
    .bind(alice)
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert!(reasons[0].starts_with("create api key") && reasons[0].contains(&id));
    assert!(reasons[1].starts_with("revoke api key") && reasons[1].contains(&id));
    assert!(reasons.iter().all(|r| !r.contains(&key)));
}

async fn grant_read(pool: &PgPool, user: Uuid, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("read-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'read', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user.to_string())
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_read_only_users_grant_can_list_and_get_but_not_create_or_revoke() {
    let e = env().await;
    seed_user(&e.pool, "bob", "pw").await;
    let ro = seed_user(&e.pool, "ro", "pw").await;
    grant_read(&e.pool, ro, "admin:users").await;
    let bob_s = e.login("bob", "pw").await;
    let ro_s = e.login("ro", "pw").await;
    let (id, _) = e.mint(&bob_s, "bob", "b1").await;

    assert_eq!(
        e.status(Method::GET, "/admin/users/bob/api-keys", &ro_s)
            .await,
        200
    );
    let item = format!("/admin/users/bob/api-keys/{id}");
    assert_eq!(e.status(Method::GET, &item, &ro_s).await, 200);

    let denied = e.create_key(&ro_s, "bob", "x").await;
    assert_eq!(denied.status(), 403);
    let body: Value = denied.json().await.unwrap();
    assert_eq!(body["required_permission"], "admin:users");
    assert_eq!(body["required_verb"], "admin");
    assert_eq!(e.status(Method::DELETE, &item, &ro_s).await, 403);

    // A holder with no grant at all is told the READ verb is missing on a GET.
    seed_user(&e.pool, "nobody", "pw").await;
    let n_s = e.login("nobody", "pw").await;
    let denied = e
        .call(Method::GET, "/admin/users/bob/api-keys", &n_s, None)
        .await;
    assert_eq!(denied.status(), 403);
    assert_eq!(
        denied.json::<Value>().await.unwrap()["required_verb"],
        "read"
    );
}

#[tokio::test]
async fn the_key_list_is_keyset_paginated_and_rejects_bad_limit_and_cursor() {
    let e = env().await;
    seed_user(&e.pool, "alice", "pw").await;
    let s = e.login("alice", "pw").await;
    let mut want = Vec::new();
    for n in 0..5 {
        want.push(e.mint(&s, "alice", &format!("k{n}")).await.0);
    }

    let mut got = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut path = "/admin/users/alice/api-keys?limit=2".to_string();
        if let Some(c) = &cursor {
            path.push_str(&format!("&cursor={c}"));
        }
        let page: Value = e
            .call(Method::GET, &path, &s, None)
            .await
            .json()
            .await
            .unwrap();
        pages += 1;
        for it in page["items"].as_array().unwrap() {
            got.push(it["id"].as_str().unwrap().to_string());
        }
        match page["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(got, want, "every key once, in creation order");

    for q in ["limit=0", "limit=501", "cursor=not-a-cursor"] {
        let r = e
            .call(
                Method::GET,
                &format!("/admin/users/alice/api-keys?{q}"),
                &s,
                None,
            )
            .await;
        assert_eq!(r.status(), 400, "{q}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["field"], q.split('=').next().unwrap(), "{body}");
    }
}

// ---------- O2: revoke all keys of a user ----------

#[tokio::test]
async fn revoke_all_stops_every_key_of_the_user_is_repeatable_guarded_and_audited() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", "pw").await;
    grant(&e.pool, alice, "admin:users").await;
    seed_user(&e.pool, "bob", "pw").await;
    seed_user(&e.pool, "carol", "pw").await;
    let erin = seed_user(&e.pool, "erin", "pw").await;
    grant(&e.pool, erin, "admin:roles").await;
    let (alice_s, bob_s, carol_s, erin_s) = (
        e.login("alice", "pw").await,
        e.login("bob", "pw").await,
        e.login("carol", "pw").await,
        e.login("erin", "pw").await,
    );
    let (_, bob1) = e.mint(&bob_s, "bob", "b1").await;
    let (revoked_id, bob2) = e.mint(&bob_s, "bob", "b2").await;
    let (_, carol1) = e.mint(&carol_s, "carol", "c1").await;
    let (_, erin1) = e.mint(&erin_s, "erin", "e1").await;
    // One key already revoked: it is not counted again.
    e.status(
        Method::DELETE,
        &format!("/admin/users/bob/api-keys/{revoked_id}"),
        &bob_s,
    )
    .await;
    let whoami = |key: &str| {
        let (e, key) = (&e, key.to_string());
        async move { e.status(Method::GET, "/v1/session", &key).await }
    };
    assert_eq!((whoami(&bob1).await, whoami(&carol1).await), (200, 200));

    assert_eq!(
        e.status(Method::DELETE, "/admin/users/bob/api-keys", &alice_s)
            .await,
        204
    );
    assert_eq!((whoami(&bob1).await, whoami(&bob2).await), (401, 401));
    assert_eq!(
        whoami(&carol1).await,
        200,
        "another user's keys are untouched"
    );
    let listed: Value = e
        .call(Method::GET, "/admin/users/bob/api-keys", &alice_s, None)
        .await
        .json()
        .await
        .unwrap();
    assert!(listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|k| k["revoked_at"].is_string()));
    // Repeating is 204; the keys keep their first revocation time.
    assert_eq!(
        e.status(Method::DELETE, "/admin/users/bob/api-keys", &alice_s)
            .await,
        204
    );
    // An unknown user is 404; a caller without admin:users is 403 first (also for their own keys).
    assert_eq!(
        e.status(Method::DELETE, "/admin/users/ghost/api-keys", &alice_s)
            .await,
        404
    );
    for (user, bearer) in [("carol", &carol_s), ("ghost", &carol_s)] {
        assert_eq!(
            e.status(
                Method::DELETE,
                &format!("/admin/users/{user}/api-keys"),
                bearer
            )
            .await,
            403
        );
    }
    assert_eq!(whoami(&carol1).await, 200);
    // The escalation guard of creating a key for erin: alice does not dominate admin:roles.
    let refused = e
        .call(Method::DELETE, "/admin/users/erin/api-keys", &alice_s, None)
        .await;
    assert_eq!(refused.status(), 403);
    assert_eq!(
        refused.json::<Value>().await.unwrap()["code"],
        "escalation_refused"
    );
    assert_eq!(whoami(&erin1).await, 200, "a refused call revokes nothing");
    // Audit: one detail row per call naming the user and how many keys went (1 live key, then 0).
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE principal = $1 AND resource = 'user:bob' AND verb = 'admin' ORDER BY id",
    )
    .bind(alice)
    .fetch_all(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            "revoked 1 api keys of \"bob\"",
            "revoked 0 api keys of \"bob\""
        ]
    );
}

#[tokio::test]
async fn revoke_all_by_an_api_key_of_an_admin_works_and_revoking_ones_own_keys_skips_the_guard() {
    let e = env().await;
    let alice = seed_user(&e.pool, "alice", "pw").await;
    grant(&e.pool, alice, "admin:users").await;
    grant(&e.pool, alice, "admin:roles").await;
    let s = e.login("alice", "pw").await;
    let (_, k1) = e.mint(&s, "alice", "a1").await;
    let (_, k2) = e.mint(&s, "alice", "a2").await;
    assert_eq!(
        e.status(Method::DELETE, "/admin/users/alice/api-keys", &k1)
            .await,
        204
    );
    assert_eq!(e.status(Method::GET, "/v1/session", &k2).await, 401);
    assert_eq!(
        e.status(Method::GET, "/v1/session", &s).await,
        200,
        "the session stays"
    );
}
