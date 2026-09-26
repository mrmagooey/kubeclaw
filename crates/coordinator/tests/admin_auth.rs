//! Local-account authentication (spec §2) and the admin REST surface
//! (architecture §8): `LocalAuthenticator` verifies a username/password
//! against `user.password_hash`, and `GET /admin/users` is gated by the
//! same ceiling RBAC every other resource in this system goes through --
//! no second authorization mechanism.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{
    admin_router, AdminState, Authenticator, ConnectionRegistry, Credentials, LocalAuthenticator,
};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::sync::Arc;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

/// Inserts a `user` row with a real argon2 hash of `password` -- the same
/// `Argon2::default()` params `kubeclaw_store::seed_admin` and
/// `LocalAuthenticator` both use, so this fixture is exactly what a real
/// install's local-account creation would have produced.
async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("hash test password")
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

/// Grants `verb` on `resource` to `principal` directly (subject_kind =
/// 'user') -- no channel ceiling, since the admin REST surface authorizes
/// with `channel: None` (there is no channel instance behind an admin API
/// call).
async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .expect("insert role_binding");
}

/// Starts a real admin REST server on an ephemeral loopback port it binds
/// itself, the same "bind, then spawn `axum::serve` on the listener"
/// pattern `crates/coordinator/tests/channel_service.rs`'s `spawn_server`
/// already uses for the gRPC side, so two suites started at the same
/// instant never race for the same port.
async fn spawn_admin_server(pool: PgPool) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn authenticate_http(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> reqwest::Response {
    client
        .post(format!("http://{addr}/authenticate"))
        .json(&serde_json::json!({
            "type": "local",
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .expect("send /authenticate request")
}

async fn get_admin_users(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
) -> reqwest::Response {
    client
        .get(format!("http://{addr}/admin/users"))
        .bearer_auth(token)
        .send()
        .await
        .expect("send GET /admin/users request")
}

#[tokio::test]
async fn a_correct_local_password_authenticates_and_a_wrong_one_does_not() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "correct horse battery staple").await;
    let auth = LocalAuthenticator::new(pool.clone());

    // Positive control first: the mechanism works at all.
    assert!(auth
        .authenticate(&Credentials::Local {
            username: "alice".into(),
            password: "correct horse battery staple".into(),
        })
        .await
        .is_ok());

    assert!(
        auth.authenticate(&Credentials::Local {
            username: "alice".into(),
            password: "wrong".into(),
        })
        .await
        .is_err(),
        "a wrong password must not authenticate"
    );
}

/// A user created through `kubeclaw_store::rbac::create_user` (Task 8) must
/// be indistinguishable, from `LocalAuthenticator`'s point of view, from
/// one this file's own `seed_local_user` fixture inserts directly -- both
/// go through the same shared `hash_password`, so the login path must
/// verify either one.
#[tokio::test]
async fn a_user_created_via_rbac_authenticates_through_the_local_authenticator() {
    let (pool, _c) = test_pool().await;
    let outcome = kubeclaw_store::rbac::create_user(&pool, "erin", Some("correct-horse-battery"))
        .await
        .expect("create_user must succeed");
    assert!(matches!(
        outcome,
        kubeclaw_store::rbac::CreateUserOutcome::Created(_)
    ));

    let auth = LocalAuthenticator::new(pool.clone());

    assert!(auth
        .authenticate(&Credentials::Local {
            username: "erin".into(),
            password: "correct-horse-battery".into(),
        })
        .await
        .is_ok());

    assert!(
        auth.authenticate(&Credentials::Local {
            username: "erin".into(),
            password: "wrong".into(),
        })
        .await
        .is_err(),
        "a wrong password must not authenticate"
    );
}

#[tokio::test]
async fn an_unknown_username_fails_without_revealing_which_part_was_wrong() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "correct horse battery staple").await;
    let auth = LocalAuthenticator::new(pool.clone());

    // Positive control: this mechanism can and does succeed for the right
    // credentials -- without this, "the two failure cases look the same"
    // could trivially hold for the wrong reason (everything always fails).
    assert!(auth
        .authenticate(&Credentials::Local {
            username: "alice".into(),
            password: "correct horse battery staple".into(),
        })
        .await
        .is_ok());

    let unknown_user_err = auth
        .authenticate(&Credentials::Local {
            username: "nobody".into(),
            password: "x".into(),
        })
        .await
        .unwrap_err();
    let wrong_password_err = auth
        .authenticate(&Credentials::Local {
            username: "alice".into(),
            password: "wrong".into(),
        })
        .await
        .unwrap_err();

    let unknown_msg = unknown_user_err.to_string();
    let wrong_msg = wrong_password_err.to_string();
    assert!(
        !unknown_msg.to_lowercase().contains("user"),
        "must not distinguish unknown-user from wrong-password: {unknown_msg}"
    );
    // The stronger property: not merely "no telltale word", but the exact
    // same message for both cases -- so no future wording change can leak
    // the distinction back in by accident.
    assert_eq!(
        unknown_msg, wrong_msg,
        "unknown-user and wrong-password must be indistinguishable to the caller"
    );
    assert!(!unknown_msg.contains("correct horse battery staple"));
    assert!(!wrong_msg.contains("correct horse battery staple"));
}

#[tokio::test]
async fn an_admin_endpoint_requires_an_admin_grant() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    seed_local_user(&pool, "bob", "bob password 123").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let alice_token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();
    let bob_token: String = authenticate_http(&client, addr, "bob", "bob password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    grant(&pool, &alice, "admin", "admin:users").await;

    // Positive control: WITH the grant it succeeds, so the assertion below
    // is not passing because the endpoint is broken for everyone.
    assert_eq!(
        get_admin_users(&client, addr, &alice_token).await.status(),
        200
    );
    // The assertion under test.
    assert_eq!(
        get_admin_users(&client, addr, &bob_token).await.status(),
        403,
        "a principal without admin:users must be refused"
    );
}

#[tokio::test]
async fn an_admin_endpoint_without_any_bearer_token_is_unauthorized() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let alice_token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    // Positive control: a real token from a granted principal succeeds.
    assert_eq!(
        get_admin_users(&client, addr, &alice_token).await.status(),
        200
    );

    // The assertion under test: no `Authorization` header at all.
    let resp = client
        .get(format!("http://{addr}/admin/users"))
        .send()
        .await
        .expect("send unauthenticated GET /admin/users request");
    assert_eq!(
        resp.status(),
        401,
        "a request with no bearer token must be rejected"
    );
}

#[tokio::test]
#[ignore]
async fn timing_probe_unknown_user_vs_wrong_password() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "correct horse battery staple").await;
    let auth = LocalAuthenticator::new(pool.clone());

    // Warm up (DB connection, first-call overhead).
    for _ in 0..5 {
        let _ = auth
            .authenticate(&Credentials::Local {
                username: "alice".into(),
                password: "wrong".into(),
            })
            .await;
        let _ = auth
            .authenticate(&Credentials::Local {
                username: "nobody".into(),
                password: "x".into(),
            })
            .await;
    }

    const N: u32 = 200;
    let mut wrong_password_ns = Vec::with_capacity(N as usize);
    let mut unknown_user_ns = Vec::with_capacity(N as usize);
    for _ in 0..N {
        let t0 = std::time::Instant::now();
        let _ = auth
            .authenticate(&Credentials::Local {
                username: "alice".into(),
                password: "wrong".into(),
            })
            .await;
        wrong_password_ns.push(t0.elapsed().as_nanos() as f64);

        let t0 = std::time::Instant::now();
        let _ = auth
            .authenticate(&Credentials::Local {
                username: "nobody".into(),
                password: "x".into(),
            })
            .await;
        unknown_user_ns.push(t0.elapsed().as_nanos() as f64);
    }
    wrong_password_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
    unknown_user_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = |v: &Vec<f64>| v[v.len() / 2] / 1e6;
    println!(
        "median wrong-password: {:.3}ms  median unknown-user: {:.3}ms  ratio: {:.2}",
        median(&wrong_password_ns),
        median(&unknown_user_ns),
        median(&wrong_password_ns) / median(&unknown_user_ns)
    );
}

/// The admin surface must accept BOTH credential types, per spec §1:
/// "authenticating local accounts and OIDC alike... gives OIDC a consumer
/// independent of any channel."
///
/// The M2c whole-branch review found that false as shipped: `Authenticator`
/// was built as a seam for two implementations, `OidcVerifier` was built to
/// be the second, and nothing ever wrote the impl or wired it in. The gap
/// was untested because it was unreachable — `admin_auth.rs` never sent a
/// `Credentials::Oidc` at all, so a reviewer skimming test *names* would
/// reasonably assume the seam was covered.
///
/// This test exists so that assumption becomes true.
#[tokio::test]
async fn the_composite_authenticator_routes_each_credential_type_to_its_own_half() {
    use kubeclaw_coordinator::auth::{
        Authenticator, CompositeAuthenticator, Credentials, LocalAuthenticator, Principal,
    };

    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "correct horse battery staple").await;

    // No OIDC configured: an Oidc credential must fail CLOSED, and must not
    // be answered by the local half.
    let local_only = CompositeAuthenticator::new(
        std::sync::Arc::new(LocalAuthenticator::new(pool.clone())),
        None,
    );
    assert!(
        local_only
            .authenticate(&Credentials::Oidc {
                id_token: "anything".into()
            })
            .await
            .is_err(),
        "an OIDC credential must fail closed when no IdP is configured"
    );

    // Positive control on the same composite: the local half still works, so
    // the rejection above is about routing and not about the composite being
    // broken for everything.
    let who = local_only
        .authenticate(&Credentials::Local {
            username: "alice".into(),
            password: "correct horse battery staple".into(),
        })
        .await
        .expect("the local half must still authenticate");
    assert!(matches!(who, Principal::User(_)));

    // And the error must not reveal whether OIDC is configured at all —
    // that is deployment topology, not something an unauthenticated caller
    // should be able to probe.
    let err = local_only
        .authenticate(&Credentials::Oidc {
            id_token: "anything".into(),
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        !err.to_lowercase().contains("oidc") && !err.to_lowercase().contains("configur"),
        "the failure must not disclose whether OIDC is configured: {err}"
    );
}

async fn post_admin_identities(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: Option<&str>,
    provider: &str,
    subject: &str,
    username: &str,
) -> reqwest::Response {
    let mut req = client
        .post(format!("http://{addr}/admin/identities"))
        .json(&serde_json::json!({
            "provider": provider,
            "subject": subject,
            "username": username,
        }));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    req.send()
        .await
        .expect("send POST /admin/identities request")
}

async fn delete_admin_identities(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: Option<&str>,
    provider: &str,
    subject: &str,
) -> reqwest::Response {
    let mut req = client
        .delete(format!("http://{addr}/admin/identities"))
        .json(&serde_json::json!({
            "provider": provider,
            "subject": subject,
        }));
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    req.send()
        .await
        .expect("send DELETE /admin/identities request")
}

/// `POST /admin/identities` with no bearer token is 401 -- same posture as
/// every other `admin:*` endpoint. Control: WITH a token (and the grant)
/// it succeeds, so the assertion below is about the missing token and not
/// about the endpoint being broken for everyone.
#[tokio::test]
async fn link_identity_without_a_bearer_token_is_unauthorized() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let alice_token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    // Positive control: WITH a token and the grant, linking succeeds.
    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&alice_token),
            "channel:matrix",
            "@alice:example.org",
            "alice"
        )
        .await
        .status(),
        201
    );

    // The assertion under test: no bearer token at all.
    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            None,
            "channel:matrix",
            "@bob:example.org",
            "alice"
        )
        .await
        .status(),
        401,
        "a request with no bearer token must be rejected"
    );
}

/// A principal without `admin:users` is refused with 403; the SAME
/// principal, same password, same token, with only the grant added in
/// between, then succeeds with 201 -- matching
/// `users_is_refused_without_the_admin_grant_and_succeeds_once_it_is_added`
/// in `admin_cli.rs`, so the refusal is attributable to the grant alone.
#[tokio::test]
async fn link_identity_succeeds_once_the_admin_users_grant_is_added() {
    let (pool, _c) = test_pool().await;
    let bob = seed_local_user(&pool, "bob", "bob password 123").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let bob_token: String = authenticate_http(&client, addr, "bob", "bob password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&bob_token),
            "channel:matrix",
            "@carol:example.org",
            "bob"
        )
        .await
        .status(),
        403,
        "control: refused before the grant"
    );

    grant(&pool, &bob, "admin", "admin:users").await;

    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&bob_token),
            "channel:matrix",
            "@carol:example.org",
            "bob"
        )
        .await
        .status(),
        201,
        "the same token must succeed once the grant exists"
    );
}

/// Linking an already-linked `(provider, subject)` is 409, and a fresh one
/// is 201 -- the create-only property (spec M15) surfaced at the REST
/// layer, not just the store layer.
#[tokio::test]
async fn linking_an_existing_identity_is_409() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    // Positive control: a fresh link is 201.
    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@alice:example.org",
            "alice"
        )
        .await
        .status(),
        201
    );

    // The assertion under test: linking the same pair again is 409.
    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@alice:example.org",
            "alice"
        )
        .await
        .status(),
        409
    );
}

/// Linking to an unknown username is 404.
#[tokio::test]
async fn linking_to_an_unknown_username_is_404() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@nobody:example.org",
            "does-not-exist"
        )
        .await
        .status(),
        404
    );
}

/// `DELETE /admin/identities` is 204 for an existing link, then 404 the
/// second time (nothing left to unlink).
#[tokio::test]
async fn unlink_identity_is_204_then_404() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@alice:example.org",
            "alice"
        )
        .await
        .status(),
        201
    );

    assert_eq!(
        delete_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@alice:example.org"
        )
        .await
        .status(),
        204
    );
    assert_eq!(
        delete_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@alice:example.org"
        )
        .await
        .status(),
        404,
        "unlinking a nonexistent link must be 404"
    );
}

/// Manual linking is scoped to `channel:<instance>` providers (spec M15
/// fix round 1, CRITICAL): an `oidc:` provider is 400 at the REST layer,
/// not just the store layer. Control: a `channel:` provider still works.
#[tokio::test]
async fn linking_an_oidc_provider_is_400_control_channel_provider_is_201() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    // The assertion under test: an oidc: provider must be rejected.
    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&token),
            "oidc:https://idp/x",
            "victim-sub",
            "alice"
        )
        .await
        .status(),
        400,
        "manual linking of an oidc: provider must be rejected"
    );

    // Positive control: a channel: provider, everything else identical,
    // succeeds.
    assert_eq!(
        post_admin_identities(
            &client,
            addr,
            Some(&token),
            "channel:matrix",
            "@alice:example.org",
            "alice"
        )
        .await
        .status(),
        201
    );
}

/// Unlinking an `oidc:` identity is 400 too, and the row survives.
#[tokio::test]
async fn unlinking_an_oidc_provider_is_400_and_the_row_survives() {
    let (pool, _c) = test_pool().await;
    let alice = seed_local_user(&pool, "alice", "alice password 123").await;
    grant(&pool, &alice, "admin", "admin:users").await;
    // Seed an oidc: row directly, bypassing the (rejecting) link route, to
    // prove the row really does survive the rejected unlink.
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind("oidc:https://idp/x")
        .bind("victim-sub")
        .bind(alice.0)
        .execute(&pool)
        .await
        .expect("seed oidc row");
    let addr = spawn_admin_server(pool.clone()).await;
    let client = reqwest::Client::new();

    let token: String = authenticate_http(&client, addr, "alice", "alice password 123")
        .await
        .json::<serde_json::Value>()
        .await
        .expect("authenticate response body")["token"]
        .as_str()
        .expect("token field")
        .to_string();

    assert_eq!(
        delete_admin_identities(
            &client,
            addr,
            Some(&token),
            "oidc:https://idp/x",
            "victim-sub"
        )
        .await
        .status(),
        400,
        "manual unlinking of an oidc: provider must be rejected"
    );

    let survives: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT user_id FROM identity WHERE provider = $1 AND subject = $2")
            .bind("oidc:https://idp/x")
            .bind("victim-sub")
            .fetch_optional(&pool)
            .await
            .expect("query identity row");
    assert_eq!(
        survives,
        Some(alice.0),
        "the row must survive a rejected unlink"
    );
}
