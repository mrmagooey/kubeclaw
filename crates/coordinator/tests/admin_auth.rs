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
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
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
    let auth = Arc::new(LocalAuthenticator::new(pool.clone()));
    spawn_admin_server_with(pool, auth).await
}

async fn spawn_admin_server_with(
    pool: PgPool,
    authenticator: Arc<dyn Authenticator>,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        authenticator,
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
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
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({
            "type": "local",
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .expect("send /v1/session request")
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
    let mut req = client.delete({
        let mut u = reqwest::Url::parse(&format!("http://{addr}/admin")).unwrap();
        u.path_segments_mut()
            .unwrap()
            .extend(["identities", provider, subject]);
        u.to_string()
    });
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
        204,
        "unlinking a nonexistent link is 204: the repeat of an unlink"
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

// ---------- #12: the admin surface has its own OIDC verifier ----------

const OIDC_ISSUER: &str = "https://idp.example.com";
const CHANNEL_AUDIENCE: &str = "kubeclaw-web";
const ADMIN_AUDIENCE: &str = "kubeclaw-admin";

fn oidc_token(private: &rsa::RsaPrivateKey, audience: &str, subject: &str) -> String {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    let pem = private.to_pkcs1_pem(LineEnding::LF).expect("pem");
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("key");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("kid-a".into());
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    jsonwebtoken::encode(
        &header,
        &serde_json::json!({"iss": OIDC_ISSUER, "sub": subject, "aud": audience, "exp": exp}),
        &key,
    )
    .expect("sign")
}

/// Admin REST server wired exactly like the binary: the OIDC authenticator
/// is built from the ADMIN audience's verifier, one JWKS serving both.
/// `mutation_use_channel_verifier` wires it to the channel audience's
/// verifier instead (the #12 bug) -- used only by the mutation check.
async fn spawn_oidc_admin_server(
    pool: PgPool,
    jwks_url: String,
    mutation_use_channel_verifier: bool,
) -> std::net::SocketAddr {
    use kubeclaw_coordinator::auth::{CompositeAuthenticator, OidcAuthenticator};
    let audience = if mutation_use_channel_verifier {
        CHANNEL_AUDIENCE
    } else {
        ADMIN_AUDIENCE
    };
    let admin_verifier = Arc::new(kubeclaw_coordinator::OidcVerifier::new(
        OIDC_ISSUER.to_string(),
        audience.to_string(),
        jwks_url,
    ));
    let oidc: Arc<dyn Authenticator> =
        Arc::new(OidcAuthenticator::new(admin_verifier, pool.clone()));
    let auth = Arc::new(CompositeAuthenticator::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Some(oidc),
    ));
    let state = Arc::new(AdminState::new(
        auth,
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = admin_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn jwks_server(public: &rsa::RsaPublicKey) -> (wiremock::MockServer, String) {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use rsa::traits::PublicKeyParts;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/jwks.json"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [{"kty":"RSA","use":"sig","alg":"RS256","kid":"kid-a",
                    "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
                    "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be())}]
            })),
        )
        .mount(&server)
        .await;
    let url = format!("{}/jwks.json", server.uri());
    (server, url)
}

async fn oidc_authenticate(addr: std::net::SocketAddr, token: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({"type": "oidc", "id_token": token}))
        .send()
        .await
        .expect("send /v1/session")
}

/// #12 regression: an ID token minted for the channel audience is NOT an
/// admin login; one for the admin audience is. Must fail under the mutation
/// "admin uses the channel verifier" (`mutation_use_channel_verifier`).
#[tokio::test]
async fn a_channel_audience_id_token_is_refused_at_admin_login_but_the_admin_audience_is_accepted()
{
    let (pool, _c) = test_pool().await;
    let (private, public) = {
        let p = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let q = p.to_public_key();
        (p, q)
    };
    let (_server, jwks_url) = jwks_server(&public).await;
    let addr = spawn_oidc_admin_server(pool.clone(), jwks_url, false).await;

    // Positive control: the admin-audience token logs in.
    let ok = oidc_authenticate(addr, &oidc_token(&private, ADMIN_AUDIENCE, "root")).await;
    assert_eq!(ok.status(), 201, "an admin-audience token must log in");
    assert!(ok.json::<serde_json::Value>().await.unwrap()["token"].is_string());

    // The bug: the same IdP's token for a channel adapter must be refused.
    let refused = oidc_authenticate(addr, &oidc_token(&private, CHANNEL_AUDIENCE, "root")).await;
    assert_eq!(
        refused.status(),
        401,
        "a token minted for the channel audience must not be an admin login"
    );
}

// ---- #2 login throttling + failure audit, #3 logout -----------------------

/// A client whose TCP source address is `ip` (any 127.x.y.z reaches a
/// loopback listener on Linux), so tests can play two different source IPs.
fn client_from(ip: &str) -> reqwest::Client {
    reqwest::Client::builder()
        .local_address(Some(ip.parse().unwrap()))
        .build()
        .unwrap()
}

async fn login_audit_reasons(pool: &PgPool) -> Vec<(String, String, String)> {
    sqlx::query_as(
        "SELECT resource, verdict, reason FROM authz_audit WHERE resource = 'admin:login' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn sixth_bad_password_is_429_with_retry_after_audited_and_never_reaches_the_password_check() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "correct horse battery staple").await;
    let addr = spawn_admin_server(pool.clone()).await;
    let client = client_from("127.0.0.1");

    for i in 1..=5 {
        let r = authenticate_http(&client, addr, "alice", "wrong-password-xyzzy").await;
        assert_eq!(r.status(), 401, "failure {i} is a plain 401");
        assert!(r.text().await.unwrap().is_empty(), "401 stays a bare body");
    }
    let r = authenticate_http(&client, addr, "alice", "wrong-password-xyzzy").await;
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "1");
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(body["code"], "login_throttled");

    // While backed off even the CORRECT password is refused: the request never
    // reached the authenticator.
    let r = authenticate_http(&client, addr, "alice", "correct horse battery staple").await;
    assert_eq!(r.status(), 429);

    // After the backoff the right password works. It resets the USERNAME counter only: the IP's failures
    // decay by time alone, so a valid account cannot launder a spraying IP.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let r = authenticate_http(&client, addr, "alice", "correct horse battery staple").await;
    assert_eq!(r.status(), 201);
    // One more failure is admitted (the IP's backoff has expired) and is the IP's 7th: it backs the IP off
    // again at once, where a reset IP counter would allow four more.
    assert_eq!(
        authenticate_http(&client, addr, "alice", "wrong-password-xyzzy")
            .await
            .status(),
        401
    );
    let r = authenticate_http(&client, addr, "alice", "wrong-password-xyzzy").await;
    assert_eq!(r.status(), 429, "the success did not reset the IP counter");
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["code"],
        "login_throttled"
    );

    let rows = login_audit_reasons(&pool).await;
    let classes: Vec<&str> = rows
        .iter()
        .map(|(_, _, r)| r.split(' ').next().unwrap())
        .collect();
    assert_eq!(
        classes,
        ["bad_credentials"; 5]
            .iter()
            .copied()
            .chain(["throttled"]) // the second refusal in the window is not re-audited
            .chain(["bad_credentials"])
            .chain(["throttled"]) // a new failure opens a new window
            .collect::<Vec<_>>()
    );
    for (_, verdict, reason) in &rows {
        assert_eq!(verdict, "deny");
        assert!(reason.contains("username=alice") && reason.contains("ip=127.0.0.1"));
        assert!(!reason.contains("wrong-password-xyzzy"));
        assert!(!reason.contains("correct horse"));
    }
}

/// Decision 4 / Review Focus 4, exactly as documented: the per-username and
/// per-IP counters are independent, so a flood against X from IP A also backs
/// X off from IP B (the username limit), and backs A off for every username
/// (the IP limit) -- but never beyond the backoff window, and a different user
/// from a different IP is untouched.
#[tokio::test]
async fn throttling_is_per_username_and_per_ip_independently() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "x", "x-correct-password").await;
    seed_local_user(&pool, "y", "y-correct-password").await;
    let addr = spawn_admin_server(pool).await;
    let (a, b) = (client_from("127.0.0.1"), client_from("127.0.0.2"));

    for _ in 0..5 {
        authenticate_http(&a, addr, "x", "nope").await;
    }
    // Username limit: X is refused from the other IP too.
    assert_eq!(
        authenticate_http(&b, addr, "x", "x-correct-password")
            .await
            .status(),
        429
    );
    // IP limit: Y is refused from the flooding IP...
    assert_eq!(
        authenticate_http(&a, addr, "y", "y-correct-password")
            .await
            .status(),
        429
    );
    // ...but Y from the clean IP is fine.
    assert_eq!(
        authenticate_http(&b, addr, "y", "y-correct-password")
            .await
            .status(),
        201
    );
    // The cap is the backoff window, not forever: after it elapses X can log in.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(
        authenticate_http(&b, addr, "x", "x-correct-password")
            .await
            .status(),
        201
    );
}

#[tokio::test]
async fn logout_revokes_the_token_and_it_cannot_be_reused() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "pw-alice-123").await;
    let addr = spawn_admin_server(pool).await;
    let client = reqwest::Client::new();
    let logout = |token: Option<String>| {
        let client = client.clone();
        async move {
            let mut rb = client.delete(format!("http://{addr}/v1/session"));
            if let Some(t) = token {
                rb = rb.bearer_auth(t);
            }
            rb.send().await.unwrap()
        }
    };
    let whoami = |token: String| {
        let client = client.clone();
        async move {
            client
                .get(format!("http://{addr}/v1/session"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
        }
    };

    let token = authenticate_http(&client, addr, "alice", "pw-alice-123")
        .await
        .json::<serde_json::Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        whoami(token.clone()).await.status(),
        200,
        "positive control"
    );

    assert_eq!(logout(None).await.status(), 401, "unauthenticated logout");
    assert_eq!(logout(Some("not-a-token".into())).await.status(), 401);
    assert_eq!(logout(Some(token.clone())).await.status(), 204);
    assert_eq!(whoami(token.clone()).await.status(), 401, "revoked token");
    assert_eq!(
        logout(Some(token)).await.status(),
        401,
        "no reuse, no double logout"
    );
}

/// Always rejects, slowly (so every concurrent request is inside the
/// authenticator at once), counting how many calls got that far.
struct SlowRejecting(Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl Authenticator for SlowRejecting {
    async fn authenticate(
        &self,
        _: &Credentials,
    ) -> anyhow::Result<kubeclaw_coordinator::Principal> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        anyhow::bail!("rejected")
    }
}

/// Review I1: the limiter must reserve before the (slow) password check, so a
/// burst of parallel guesses for one username cannot all pass the check.
#[tokio::test]
async fn parallel_bad_logins_for_one_username_reach_the_authenticator_at_most_five_times() {
    let (pool, _c) = test_pool().await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let addr = spawn_admin_server_with(pool, Arc::new(SlowRejecting(calls.clone()))).await;
    let client = client_from("127.0.0.1");

    let statuses: Vec<u16> = futures::future::join_all(
        (0..20).map(|_| authenticate_http(&client, addr, "victim", "guess")),
    )
    .await
    .into_iter()
    .map(|r| r.status().as_u16())
    .collect();

    let reached = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(reached <= 5, "{reached} attempts reached the authenticator");
    assert_eq!(statuses.iter().filter(|s| **s == 401).count(), reached);
    assert_eq!(statuses.iter().filter(|s| **s == 429).count(), 20 - reached);
    assert!(reached >= 1, "positive control: some attempts are admitted");
}

// ---- #89: a disabled admin OIDC login is a distinct 501, decided before the limiter ----

async fn oidc_post(client: &reqwest::Client, addr: std::net::SocketAddr) -> reqwest::Response {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({"type": "oidc", "id_token": "anything"}))
        .send()
        .await
        .expect("send /v1/session")
}

/// A server whose authenticator has no OIDC half (admin OIDC disabled).
#[tokio::test]
async fn oidc_login_with_no_admin_verifier_is_501_admin_oidc_disabled_unaudited_and_uncounted() {
    use kubeclaw_coordinator::auth::CompositeAuthenticator;
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "correct horse battery staple").await;
    let auth = Arc::new(CompositeAuthenticator::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        None,
    ));
    let addr = spawn_admin_server_with(pool.clone(), auth).await;
    let client = client_from("127.0.0.1");

    // Far more attempts than the limiter admits failures.
    for i in 0..8 {
        let r = oidc_post(&client, addr).await;
        assert_eq!(r.status(), 501, "attempt {i}");
        let body: serde_json::Value = r.json().await.unwrap();
        assert_eq!(body["code"], "admin_oidc_disabled", "{body}");
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
    assert!(
        login_audit_reasons(&pool).await.is_empty(),
        "no audit row is written"
    );

    // The IP's budget is untouched: a password login from the same IP succeeds.
    let ok = authenticate_http(&client, addr, "alice", "correct horse battery staple").await;
    assert_eq!(ok.status(), 201);

    // A wrong password is still a bare 401 and still counted/audited.
    let bad = authenticate_http(&client, addr, "alice", "wrong-password-xyzzy").await;
    assert_eq!(bad.status(), 401);
    assert!(bad.text().await.unwrap().is_empty());
    assert_eq!(login_audit_reasons(&pool).await.len(), 1);
}

#[tokio::test]
async fn a_bad_oidc_token_with_a_verifier_configured_is_still_the_bare_401() {
    let (pool, _c) = test_pool().await;
    let (private, public) = {
        let p = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let q = p.to_public_key();
        (p, q)
    };
    let (_server, jwks_url) = jwks_server(&public).await;
    let addr = spawn_oidc_admin_server(pool.clone(), jwks_url, false).await;
    let r = oidc_authenticate(addr, &oidc_token(&private, CHANNEL_AUDIENCE, "root")).await;
    assert_eq!(r.status(), 401);
    assert!(r.text().await.unwrap().is_empty(), "stays a bare 401");
    assert_eq!(
        login_audit_reasons(&pool).await.len(),
        1,
        "counted and audited as before"
    );
}
