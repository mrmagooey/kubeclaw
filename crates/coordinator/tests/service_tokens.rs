//! Service-principal admin routes and the password-login refusal (Task 6,
//! docs/specs/2026-10-02-v2-capability-composition.md §4.10). Fixture helpers
//! are copied from `admin_quota.rs` per this directory's convention.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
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

async fn spawn_admin_server_with_ring(pool: PgPool, ring: KeyRing) -> std::net::SocketAddr {
    let policy = Arc::new(SqlPolicyEngine::new(pool.clone()));
    spawn_admin_server_with_policy(pool, ring, policy).await
}

async fn spawn_admin_server_with_policy(
    pool: PgPool,
    ring: KeyRing,
    policy: Arc<dyn PolicyEngine>,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        policy,
        pool,
        Arc::new(Catalog { entries: vec![] }),
        Arc::new(ConnectionRegistry::new()),
        ring,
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

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({ "type": "local", "username": username, "password": password }))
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

/// Mutation 13: drop the `kind` filter in `LocalAuthenticator::authenticate`.
/// The DB CHECK normally makes a service password impossible; the test
/// drops the CHECK to prove the APPLICATION refusal stands alone.
#[tokio::test]
async fn local_login_refuses_a_service_principal_even_if_a_hash_were_planted() {
    let (pool, _c) = test_pool().await;
    let svc = kubeclaw_store::identity::create_service_principal(&pool, "rag")
        .await
        .unwrap();
    sqlx::query(r#"ALTER TABLE "user" DROP CONSTRAINT user_service_no_password"#)
        .execute(&pool)
        .await
        .unwrap();
    let hash = kubeclaw_store::rbac::hash_password("a very long password 1").unwrap();
    sqlx::query(r#"UPDATE "user" SET password_hash = $1 WHERE id = $2"#)
        .bind(hash)
        .bind(svc.id)
        .execute(&pool)
        .await
        .unwrap();
    let auth = kubeclaw_coordinator::LocalAuthenticator::new(pool.clone());
    use kubeclaw_coordinator::auth::{Authenticator, Credentials};
    let creds = |u: &str| Credentials::Local {
        username: u.into(),
        password: "a very long password 1".into(),
    };
    assert!(auth.authenticate(&creds("svc:rag")).await.is_err());
    // Positive control: a human with the same password logs in.
    let h = kubeclaw_store::rbac::hash_password("a very long password 1").unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ('hank', 'active', $1)"#,
    )
    .bind(h)
    .execute(&pool)
    .await
    .unwrap();
    assert!(auth.authenticate(&creds("hank")).await.is_ok());
}

async fn setup_admin_with_cap(pool: &PgPool, cap: &str) -> (std::net::SocketAddr, KeyRing, String) {
    let ring = KeyRing::generate("k1");
    let admin = seed_local_user(pool, "admin", "admin password 123").await;
    grant(pool, &admin, "admin", "admin:capabilities").await;
    let addr = spawn_admin_server_with_ring(pool.clone(), ring.clone()).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let put = client.put(format!("http://{addr}/admin/registry/capabilities/{cap}")).bearer_auth(&token)
        .json(&json!({"name": cap, "image": format!("ghcr.io/x/{cap}@sha256:{digest}"),
                      "endpoint": "http://x:8080/mcp", "credentials": [], "hooks": [], "uses": {"llm": true}}))
        .send().await.unwrap();
    assert_eq!(put.status(), 201);
    (addr, ring, token)
}

#[tokio::test]
async fn mint_creates_the_principal_with_default_buckets_once_and_returns_a_verifiable_service_token(
) {
    let (pool, _c) = test_pool().await;
    let (addr, ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/admin/registry/capabilities/rag/service-token");
    let resp = client
        .post(&url)
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let tok = resp.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let claims = ring
        .verify_delegation(&tok)
        .expect("a verifiable delegation token");
    assert_eq!(claims.via, "capability:rag");
    assert_eq!(claims.mode, kubeclaw_broker::DelegationMode::Service);
    assert_eq!((claims.depth, claims.epoch), (1, Some(0)));
    let svc_id: uuid::Uuid = sqlx::query_scalar(
        r#"SELECT id FROM "user" WHERE username = 'svc:rag' AND kind = 'service'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(claims.sub, svc_id.to_string());
    // Default buckets: embedding_call + llm_call + tool_invocation, capacity 60, refill 60/3600.
    let buckets: Vec<(String, f64, f64)> = sqlx::query_as(
        "SELECT kind, capacity::float8, refill_per_second::float8 FROM quota_bucket WHERE principal = $1 ORDER BY kind")
        .bind(svc_id).fetch_all(&pool).await.unwrap();
    assert_eq!(buckets.len(), 3, "{buckets:?}");
    assert_eq!(buckets[0].0, "embedding_call");
    assert_eq!(buckets[1].0, "llm_call");
    assert_eq!(buckets[2].0, "tool_invocation");
    for (_, cap, refill) in &buckets {
        assert_eq!(*cap, 60.0);
        assert!((refill - 60.0 / 3600.0).abs() < 1e-9);
    }
    // A second mint is idempotent: same principal, buckets NOT recreated (tamper one, it survives).
    sqlx::query("UPDATE quota_bucket SET capacity = 7 WHERE principal = $1 AND kind = 'llm_call'")
        .bind(svc_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        client
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    let cap_after: f64 = sqlx::query_scalar(
        "SELECT capacity::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_call'",
    )
    .bind(svc_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        cap_after, 7.0,
        "default buckets are created on principal creation ONLY"
    );
}

#[tokio::test]
async fn mint_enforces_the_ttl_bounds_requires_a_registered_capability_and_the_grant() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    let post = |cap: &str, body: Value, tok: String| {
        let client = client.clone();
        let url = format!("http://{addr}/admin/registry/capabilities/{cap}/service-token");
        async move {
            client
                .post(url)
                .bearer_auth(tok)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(
        post("rag", json!({"ttl_secs": 7_776_000}), token.clone()).await,
        201,
        "max TTL accepted (positive control)"
    );
    assert_eq!(
        post("rag", json!({"ttl_secs": 7_776_001}), token.clone()).await,
        400
    );
    assert_eq!(
        post("rag", json!({"ttl_secs": 0}), token.clone()).await,
        400
    );
    assert_eq!(
        post("ghost", json!({}), token.clone()).await,
        404,
        "capability must be registered"
    );
    // A caller without admin:capabilities is refused.
    seed_local_user(&pool, "nobody", "nobody password 123").await;
    let client2 = reqwest::Client::new();
    let ntok = login(&client2, addr, "nobody", "nobody password 123").await;
    assert_eq!(post("rag", json!({}), ntok).await, 403);
}

#[tokio::test]
async fn rotate_bumps_the_epoch_and_a_capability_delete_retires_the_principal() {
    let (pool, _c) = test_pool().await;
    let (addr, ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}/admin/registry/capabilities/rag/service-token");
    let first = client
        .post(&base)
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let rotated = client
        .post(format!("{base}/rotate"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(rotated.status(), 200);
    let new_tok = rotated.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(ring.verify_delegation(&first).unwrap().epoch, Some(0));
    assert_eq!(ring.verify_delegation(&new_tok).unwrap().epoch, Some(1));
    let epoch: i32 =
        sqlx::query_scalar(r#"SELECT token_epoch FROM "user" WHERE username = 'svc:rag'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(epoch, 1);
    // Rotating a capability with no principal yet is a 404 (no implicit create).
    assert_eq!(
        client
            .post(format!(
                "http://{addr}/admin/registry/capabilities/ghost/service-token/rotate"
            ))
            .bearer_auth(&token)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    // capability delete retires svc:rag: epoch bumped again and disabled.
    let del = client
        .delete(format!("http://{addr}/admin/registry/capabilities/rag"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 204);
    let (status, epoch): (String, i32) =
        sqlx::query_as(r#"SELECT status, token_epoch FROM "user" WHERE username = 'svc:rag'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((status.as_str(), epoch), ("disabled", 2));
}

#[tokio::test]
async fn svc_names_work_with_the_existing_username_keyed_admin_routes() {
    // role bind --user svc:x, user disable/enable svc:x, quota put --user svc:x.
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let admin = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &admin, "admin", "admin:*").await;
    let client = reqwest::Client::new();
    let rtok = login(&client, addr, "root", "root password 1234").await;
    let _ = token;
    client
        .post(format!(
            "http://{addr}/admin/registry/capabilities/rag/service-token"
        ))
        .bearer_auth(&rtok)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let put_role = client
        .put(format!("http://{addr}/admin/roles/svc-role"))
        .bearer_auth(&rtok)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "llm:messages"}]}))
        .send()
        .await
        .unwrap();
    assert!(put_role.status().is_success(), "{:?}", put_role.status());
    let bind = client
        .post(format!("http://{addr}/admin/bindings"))
        .bearer_auth(&rtok)
        .json(&json!({"role": "svc-role", "subject_kind": "user", "subject": "svc:rag"}))
        .send()
        .await
        .unwrap();
    assert!(
        bind.status().is_success(),
        "role bind to svc:rag: {:?}",
        bind.status()
    );
    let disable = client
        .post(format!("http://{addr}/admin/users/svc:rag/disable"))
        .bearer_auth(&rtok)
        .send()
        .await
        .unwrap();
    assert!(disable.status().is_success(), "{:?}", disable.status());
    let enable = client
        .post(format!("http://{addr}/admin/users/svc:rag/enable"))
        .bearer_auth(&rtok)
        .send()
        .await
        .unwrap();
    assert!(enable.status().is_success());
}

/// The admin routes map the store's typed refusal to 400 (never 500), on
/// every human auth path, with a human as the positive control for each; and
/// the existing quota route accepts an `svc:` subject.
#[tokio::test]
async fn admin_routes_map_service_principal_refusals_to_400_and_quota_accepts_svc_subjects() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, _token) = setup_admin_with_cap(&pool, "rag").await;
    let root = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &root, "admin", "admin:*").await;
    seed_local_user(&pool, "hank", "hank password 1234").await;
    let client = reqwest::Client::new();
    let rtok = login(&client, addr, "root", "root password 1234").await;
    let base = format!("http://{addr}/admin");
    let minted = client
        .post(format!("{base}/registry/capabilities/rag/service-token"))
        .bearer_auth(&rtok)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(minted.status(), 201);

    // set-password
    let pw = |u: &str| {
        client
            .post(format!("{base}/users/{u}/password"))
            .bearer_auth(&rtok)
            .json(&json!({"password": "a brand new password 1"}))
            .send()
    };
    assert_eq!(pw("svc:rag").await.unwrap().status(), 400);
    assert_eq!(pw("hank").await.unwrap().status(), 200, "positive control");

    // identity link
    let link = |u: &str, subj: &str| {
        client
            .post(format!("{base}/identities"))
            .bearer_auth(&rtok)
            .json(&json!({"provider": "channel:c1", "subject": subj, "username": u}))
            .send()
    };
    assert_eq!(link("svc:rag", "s1").await.unwrap().status(), 400);
    assert_eq!(
        link("hank", "s2").await.unwrap().status(),
        201,
        "positive control"
    );

    // group membership
    let mk = client
        .post(format!("{base}/groups"))
        .bearer_auth(&rtok)
        .json(&json!({"name": "g1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mk.status(), 201);
    let add = |u: &str| {
        client
            .put(format!("{base}/groups/g1/members/{u}"))
            .bearer_auth(&rtok)
            .send()
    };
    assert_eq!(add("svc:rag").await.unwrap().status(), 400);
    assert_eq!(add("hank").await.unwrap().status(), 201, "positive control");

    // quota for an svc: subject
    let quota = client
        .put(format!("{base}/quota"))
        .bearer_auth(&rtok)
        .json(&json!({"subject": {"user": "svc:rag"}, "kind": "llm_call", "capacity": 5.0, "refill_per_second": 1.0}))
        .send()
        .await
        .unwrap();
    assert!(
        quota.status().is_success(),
        "quota put for svc:rag: {:?}",
        quota.status()
    );
}

async fn mint_status(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    tok: &str,
    suffix: &str,
) -> u16 {
    client
        .post(format!(
            "http://{addr}/admin/registry/capabilities/rag/service-token{suffix}"
        ))
        .bearer_auth(tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Default buckets are insert-if-absent on EVERY mint and rotate: a lost row
/// is repaired (no bucket = unmetered), operator-tuned values survive.
#[tokio::test]
async fn mint_and_rotate_repair_a_missing_default_bucket_and_never_overwrite_tuned_ones() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:rag'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let bucket = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (f64, f64)>(
                "SELECT capacity::float8, refill_per_second::float8 FROM quota_bucket WHERE principal = $1 AND kind = $2")
                .bind(svc).bind(kind).fetch_optional(&pool).await.unwrap()
        }
    };
    // (a) delete one bucket, mint again (NOT the created path) -> recreated with defaults.
    sqlx::query("DELETE FROM quota_bucket WHERE principal = $1 AND kind = 'llm_call'")
        .bind(svc)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        bucket("llm_call").await.is_none(),
        "precondition: bucket is gone"
    );
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    assert_eq!(bucket("llm_call").await.unwrap().0, 60.0);
    // The G4 kind is repaired exactly like the others.
    sqlx::query("DELETE FROM quota_bucket WHERE principal = $1 AND kind = 'embedding_call'")
        .bind(svc)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        bucket("embedding_call").await.is_none(),
        "precondition: gone"
    );
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    assert_eq!(bucket("embedding_call").await.unwrap().0, 60.0);
    // (b) operator tunes; mint and rotate both leave the tuned values alone.
    sqlx::query("UPDATE quota_bucket SET capacity = 9, refill_per_second = 0.5 WHERE principal = $1 AND kind = 'llm_call'").bind(svc).execute(&pool).await.unwrap();
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    assert_eq!(bucket("llm_call").await.unwrap(), (9.0, 0.5));
    assert_eq!(mint_status(&client, addr, &token, "/rotate").await, 200);
    assert_eq!(bucket("llm_call").await.unwrap(), (9.0, 0.5));
    // rotate also repairs.
    sqlx::query("DELETE FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'")
        .bind(svc)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(mint_status(&client, addr, &token, "/rotate").await, 200);
    assert_eq!(bucket("tool_invocation").await.unwrap().0, 60.0);
}

/// A disabled principal must be deliberately re-enabled: 409, no token, no epoch bump.
#[tokio::test]
async fn mint_and_rotate_refuse_a_disabled_principal_until_it_is_enabled() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let root = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let client = reqwest::Client::new();
    let rtok = login(&client, addr, "root", "root password 1234").await;
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    let epoch = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i32>(
                r#"SELECT token_epoch FROM "user" WHERE username = 'svc:rag'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let e0 = epoch().await;
    let dis = client
        .post(format!("http://{addr}/admin/users/svc:rag/disable"))
        .bearer_auth(&rtok)
        .send()
        .await
        .unwrap();
    assert!(dis.status().is_success());
    assert_eq!(mint_status(&client, addr, &token, "").await, 409);
    assert_eq!(mint_status(&client, addr, &token, "/rotate").await, 409);
    assert_eq!(epoch().await, e0, "refused rotate must not bump the epoch");
    let en = client
        .post(format!("http://{addr}/admin/users/svc:rag/enable"))
        .bearer_auth(&rtok)
        .send()
        .await
        .unwrap();
    assert!(en.status().is_success());
    assert_eq!(
        mint_status(&client, addr, &token, "").await,
        201,
        "positive control"
    );
    assert_eq!(mint_status(&client, addr, &token, "/rotate").await, 200);
    assert_eq!(epoch().await, e0 + 1);
}

/// Delete retires first: a capability with no principal still deletes; a
/// retire failure leaves the manifest in place (500) and a retry succeeds.
#[tokio::test]
async fn capability_delete_retires_first_and_a_retire_failure_leaves_the_manifest() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    let del = |cap: &str| {
        client
            .delete(format!("http://{addr}/admin/registry/capabilities/{cap}"))
            .bearer_auth(&token)
            .send()
    };
    // No principal for "rag": delete succeeds.
    assert_eq!(del("rag").await.unwrap().status(), 204);

    // Re-register, mint, bind a role to svc:rag, then make binding deletes fail.
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let put = client.put(format!("http://{addr}/admin/registry/capabilities/rag")).bearer_auth(&token)
        .json(&json!({"name": "rag", "image": format!("ghcr.io/x/rag@sha256:{digest}"),
                      "endpoint": "http://x:8080/mcp", "credentials": [], "hooks": [], "uses": {"llm": true}}))
        .send().await.unwrap();
    assert_eq!(put.status(), 201);
    // The earlier delete found no principal, so mint now creates one (active).
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:rag'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let role: Uuid = sqlx::query_scalar("INSERT INTO role (name) VALUES ('svc-role') RETURNING id")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role)
    .bind(svc.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("CREATE FUNCTION boom() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$ LANGUAGE plpgsql").execute(&pool).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER boom BEFORE DELETE ON role_binding FOR EACH ROW EXECUTE FUNCTION boom()",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(del("rag").await.unwrap().status(), 500);
    let still: i64 =
        sqlx::query_scalar("SELECT count(*) FROM capability_manifest WHERE name = 'rag'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(still, 1, "retire failed -> manifest must remain");
    // Positive control: with the fault removed, the retry deletes and retires.
    sqlx::query("DROP TRIGGER boom ON role_binding")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(del("rag").await.unwrap().status(), 204);
    let (status, bindings): (String, i64) = sqlx::query_as(
        r#"SELECT u.status, (SELECT count(*) FROM role_binding WHERE subject_id = u.id::text) FROM "user" u WHERE u.username = 'svc:rag'"#)
        .fetch_one(&pool).await.unwrap();
    assert_eq!((status.as_str(), bindings), ("disabled", 0));
}

async fn post_service_token(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    tok: &str,
    cap: &str,
    suffix: &str,
    body: Value,
) -> (u16, Value) {
    let resp = client
        .post(format!(
            "http://{addr}/admin/registry/capabilities/{cap}/service-token{suffix}"
        ))
        .bearer_auth(tok)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json::<Value>().await.unwrap_or(Value::Null))
}

/// A service token acts as `svc:<cap>` with every grant that principal holds, so minting or rotating one needs the
/// actor's grants to dominate the principal's: 403 escalation_refused, no token, no epoch bump, no bucket repair,
/// one deny audit row per refusal. A principal without grants needs only `admin:capabilities`; `admin:*` dominates.
#[tokio::test]
async fn mint_and_rotate_need_the_actor_to_dominate_the_service_principals_grants() {
    let (pool, _c) = test_pool().await;
    let (addr, ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    let (s, v) = post_service_token(&client, addr, &token, "rag", "", json!({})).await;
    assert_eq!(
        s, 201,
        "a principal with no grants needs only admin:capabilities: {v}"
    );
    let svc_id: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:rag'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    let epoch = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i32>(
                r#"SELECT token_epoch FROM "user" WHERE username = 'svc:rag'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let llm_bucket = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM quota_bucket WHERE principal = $1 AND kind = 'llm_call'",
            )
            .bind(svc_id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let e0 = epoch().await;
    assert_eq!(e0, 0);
    grant(&pool, &PrincipalId(svc_id), "invoke", "credential:c00").await;
    sqlx::query("DELETE FROM quota_bucket WHERE principal = $1 AND kind = 'llm_call'")
        .bind(svc_id)
        .execute(&pool)
        .await
        .unwrap();

    // Malformed input is a 400 and never a permission probe: a bad ttl answers before the guard (no audit row).
    for suffix in ["", "/rotate"] {
        let (s, v) =
            post_service_token(&client, addr, &token, "rag", suffix, json!({"ttl_secs": 0})).await;
        assert_eq!(s, 400, "{suffix}: {v}");
        assert_eq!(v["code"], "invalid_ttl", "{suffix}: {v}");
    }
    for suffix in ["", "/rotate"] {
        let (s, v) = post_service_token(&client, addr, &token, "rag", suffix, json!({})).await;
        assert_eq!(s, 403, "{suffix}: {v}");
        assert_eq!(v["code"], "escalation_refused", "{suffix}: {v}");
        assert_eq!(
            v["message"], "actor does not hold invoke credential:c00",
            "{suffix}: {v}"
        );
        assert!(v.get("token").is_none(), "{suffix}: {v}");
    }
    assert_eq!(
        epoch().await,
        e0,
        "a refused rotate must not bump the epoch"
    );
    assert_eq!(llm_bucket().await, 0, "a refusal repairs no bucket");
    let denied: Vec<(String, String)> = sqlx::query_as(
        r#"SELECT resource, reason FROM authz_audit WHERE principal = (SELECT id FROM "user" WHERE username = 'admin') AND verdict = 'deny' AND via = 'admin' ORDER BY id"#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        denied,
        vec![
            (
                "capability:rag".to_string(),
                "escalation refused: action=mint_service_token missing=invoke credential:c00"
                    .to_string()
            ),
            (
                "capability:rag".to_string(),
                "escalation refused: action=rotate_service_token missing=invoke credential:c00"
                    .to_string()
            ),
        ]
    );

    // An actor who holds the grant may mint and rotate.
    let holder = seed_local_user(&pool, "holder", "holder password 123").await;
    grant(&pool, &holder, "admin", "admin:capabilities").await;
    grant(&pool, &holder, "invoke", "credential:c00").await;
    let htok = login(&client, addr, "holder", "holder password 123").await;
    let (s, v) = post_service_token(&client, addr, &htok, "rag", "", json!({})).await;
    assert_eq!(s, 201, "{v}");
    let (s, v) = post_service_token(&client, addr, &htok, "rag", "/rotate", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let claims = ring
        .verify_delegation(v["token"].as_str().expect("a token"))
        .unwrap();
    assert_eq!(claims.epoch, Some(e0 + 1));
    assert_eq!(
        llm_bucket().await,
        1,
        "the allowed mint repaired the bucket"
    );

    // admin:* always dominates.
    let root = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let rtok = login(&client, addr, "root", "root password 1234").await;
    let (s, v) = post_service_token(&client, addr, &rtok, "rag", "", json!({})).await;
    assert_eq!(s, 201, "{v}");
}

/// Precedence: a disabled principal answers 409 before the escalation guard runs.
#[tokio::test]
async fn a_disabled_granted_principal_answers_409_before_the_guard() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    let svc_id: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:rag'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    grant(&pool, &PrincipalId(svc_id), "invoke", "credential:c00").await;
    let root = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let rtok = login(&client, addr, "root", "root password 1234").await;
    let dis = client
        .post(format!("http://{addr}/admin/users/svc:rag/disable"))
        .bearer_auth(&rtok)
        .send()
        .await
        .unwrap();
    assert!(dis.status().is_success(), "{:?}", dis.status());
    for suffix in ["", "/rotate"] {
        let (s, v) = post_service_token(&client, addr, &token, "rag", suffix, json!({})).await;
        assert_eq!(s, 409, "{suffix}: {v}");
        assert_eq!(v["code"], "service_principal_disabled", "{suffix}: {v}");
    }
}

/// A name that cannot be a `svc:<name>` principal is a 400 invalid_name on both routes, before the ttl, the
/// registry lookup or any write -- also for a stored capability row whose name predates the name rule.
#[tokio::test]
async fn an_invalid_capability_name_is_400_invalid_name_on_mint_and_rotate() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, _token) = setup_admin_with_cap(&pool, "rag").await;
    let root = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let client = reqwest::Client::new();
    let rtok = login(&client, addr, "root", "root password 1234").await;
    for suffix in ["", "/rotate"] {
        let (s, v) = post_service_token(
            &client,
            addr,
            &rtok,
            "Bad-Name",
            suffix,
            json!({"ttl_secs": 0}),
        )
        .await;
        assert_eq!(s, 400, "{suffix}: {v}");
        assert_eq!(v["code"], "invalid_name", "{suffix}: {v}");
        assert_eq!(v["field"], "name", "{suffix}: {v}");
        assert_eq!(
            v["message"], "\"svc:Bad-Name\" is not a valid service principal name",
            "{suffix}: {v}"
        );
    }
    // A stored row with a name the PUT schema would refuse today (copied from `rag`).
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("CREATE TEMP TABLE legacy ON COMMIT DROP AS SELECT * FROM capability_manifest WHERE name = 'rag'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE legacy SET name = 'legacy-cap'")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO capability_manifest SELECT * FROM legacy")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for suffix in ["", "/rotate"] {
        let (s, v) =
            post_service_token(&client, addr, &rtok, "legacy-cap", suffix, json!({})).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (400, Some("invalid_name")),
            "{suffix}: {v}"
        );
    }
    let services: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE kind = 'service'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(services, 0, "no principal was created");
}

/// Rotating a capability that declares `workload` returns no token, but it revokes every token and forces a
/// re-exchange, so it is guarded too: 403, epoch unchanged.
#[tokio::test]
async fn a_refused_rotate_of_a_workload_capability_keeps_the_epoch() {
    let (pool, _c) = test_pool().await;
    let (addr, _ring, token) = setup_admin_with_cap(&pool, "rag").await;
    let client = reqwest::Client::new();
    assert_eq!(mint_status(&client, addr, &token, "").await, 201);
    let svc_id: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:rag'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    grant(&pool, &PrincipalId(svc_id), "invoke", "credential:c00").await;
    let root = seed_local_user(&pool, "root", "root password 1234").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let rtok = login(&client, addr, "root", "root password 1234").await;
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let put = client
        .put(format!("http://{addr}/admin/registry/capabilities/rag"))
        .bearer_auth(&rtok)
        .json(&json!({"name": "rag", "image": format!("ghcr.io/x/rag@sha256:{digest}"),
                      "endpoint": "https://rag.caps.svc.cluster.local:8080/mcp", "credentials": [], "hooks": [], "uses": {"llm": true},
                      "workload": {"namespace": "caps", "service_account": "rag"}}))
        .send()
        .await
        .unwrap();
    let put_status = put.status();
    assert!(
        put_status.is_success(),
        "{put_status:?} {}",
        put.text().await.unwrap()
    );
    let epoch = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i32>(
                r#"SELECT token_epoch FROM "user" WHERE username = 'svc:rag'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let e0 = epoch().await;
    let (s, v) = post_service_token(&client, addr, &token, "rag", "/rotate", json!({})).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (403, Some("escalation_refused")),
        "{v}"
    );
    assert_eq!(
        epoch().await,
        e0,
        "a refused rotate must not bump the epoch"
    );
    // Positive control: admin:* rotates and gets the epoch, no token.
    let (s, v) = post_service_token(&client, addr, &rtok, "rag", "/rotate", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v, json!({"rotated": true, "epoch": e0 + 1}));
}

/// Authorizes through the real engine, but every `effective_grants` read fails: the guard's own read.
struct FailingEffectiveGrants {
    inner: SqlPolicyEngine,
}

#[async_trait::async_trait]
impl PolicyEngine for FailingEffectiveGrants {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.inner.authorize(req).await
    }

    async fn effective_grants(&self, _principal: PrincipalId) -> anyhow::Result<PermissionSet> {
        anyhow::bail!("simulated effective_grants failure")
    }
}

/// The guard fails closed: a grant read that fails is a 500, no token, no epoch bump.
#[tokio::test]
async fn the_guard_fails_closed_when_the_grants_cannot_be_read() {
    let (pool, _c) = test_pool().await;
    let svc = kubeclaw_store::identity::create_service_principal(&pool, "rag")
        .await
        .unwrap();
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:capabilities").await;
    let policy: Arc<dyn PolicyEngine> = Arc::new(FailingEffectiveGrants {
        inner: SqlPolicyEngine::new(pool.clone()),
    });
    let addr = spawn_admin_server_with_policy(pool.clone(), KeyRing::generate("k1"), policy).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let put = client
        .put(format!("http://{addr}/admin/registry/capabilities/rag"))
        .bearer_auth(&token)
        .json(&json!({"name": "rag", "image": format!("ghcr.io/x/rag@sha256:{digest}"),
                      "endpoint": "http://x:8080/mcp", "credentials": [], "hooks": [], "uses": {"llm": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 201);
    for suffix in ["", "/rotate"] {
        let (s, v) = post_service_token(&client, addr, &token, "rag", suffix, json!({})).await;
        assert_eq!(s, 500, "{suffix}: {v}");
        assert!(v.get("token").is_none(), "{suffix}: {v}");
    }
    let epoch: i32 = sqlx::query_scalar(r#"SELECT token_epoch FROM "user" WHERE id = $1"#)
        .bind(svc.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        epoch, svc.token_epoch,
        "a failed guard must not bump the epoch"
    );
}
