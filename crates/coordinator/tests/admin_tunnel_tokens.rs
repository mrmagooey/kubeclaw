//! Integration tests for `POST /admin/tunnel-tokens`
//! (crates/coordinator/src/admin/tunnel_routes.rs, T18): a real admin REST
//! server, a real (testcontainers) Postgres, and a real `Catalog` built
//! in-process -- same shape as `tests/admin_registry.rs`.
//!
//! Fixture helpers are copied from `tests/admin_auth.rs`/`admin_registry.rs`
//! per those files' own stated convention, with `spawn_admin_server` taking
//! a `KeyRing` parameter these tests need to hold onto (to verify a minted
//! token independently of the route that minted it) and `seed_channel_manifest`
//! taking a `credential_mode` these tests need to vary (`admin_cli.rs`'s own
//! helper of the same name always seeds `'brokered'`).
//!
//! §4's coordinator cases, each mapped to a test below: a `brokered` channel
//! type is refused (control: `local` succeeds) --
//! `mint_refuses_a_brokered_channel_type`; a credentialled entry for a
//! `local` channel is refused (control: a tunnel entry for the same channel
//! succeeds) -- `mint_refuses_a_credentialled_entry_for_a_local_channel`; a
//! mixed request is refused (control: the tunnel-only half alone succeeds)
//! -- `mint_refuses_a_request_mixing_a_tunnel_and_a_credentialled_entry`; the
//! route requires `admin:tunnel-tokens` (control: a principal holding it
//! succeeds) -- `mint_requires_admin_tunnel_tokens_grant`; an unknown entry
//! id is refused (control: a known id succeeds) --
//! `mint_refuses_an_unknown_entry_id`. `mint_succeeds_for_a_local_channel_
//! type_naming_only_tunnel_entries` additionally verifies the minted token
//! with the broker's own `KeyRing::verify_tunnel`, proving the route emits a
//! working `TYP_TUNNEL` token whose `creds` are exactly the requested
//! entries -- not just that the HTTP status was 200.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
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

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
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

/// Seeds a `channel_manifest` row directly (bypassing `registry put
/// channel`) with the given `credential_mode` -- `'local'` or `'brokered'`,
/// the only two the column's CHECK constraint allows.
async fn seed_channel_manifest(pool: &PgPool, type_: &str, credential_mode: &str) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, $3, 'none', '{}'::jsonb)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .bind(credential_mode)
    .execute(pool)
    .await
    .unwrap();
}

fn tunnel_entry(id: &str) -> CatalogEntry {
    CatalogEntry {
        id: id.to_string(),
        destination: Destination::Tunnel {
            tunnel_host: "tcp-echo".into(),
            tunnel_port: 9000,
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn host_entry(id: &str) -> CatalogEntry {
    CatalogEntry {
        id: id.to_string(),
        destination: Destination::Host {
            host: "example.com".into(),
            port: 443,
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

async fn spawn_admin_server(
    pool: PgPool,
    catalog: Catalog,
    keyring: KeyRing,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        keyring,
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
        .post(format!("http://{addr}/authenticate"))
        .json(&serde_json::json!({ "type": "local", "username": username, "password": password }))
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

fn mint_request_body(channel_type: &str, entries: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "channel_type": channel_type,
        "entries": entries,
        "workload": "channel-local-1",
        "principal": "channel:signal-1",
    })
}

async fn mint(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    channel_type: &str,
    entries: &[&str],
) -> reqwest::Response {
    client
        .post(format!("http://{addr}/admin/tunnel-tokens"))
        .bearer_auth(token)
        .json(&mint_request_body(channel_type, entries))
        .send()
        .await
        .unwrap()
}

fn mint_request_body_with_ttl(
    channel_type: &str,
    entries: &[&str],
    ttl_secs: u64,
) -> serde_json::Value {
    serde_json::json!({
        "channel_type": channel_type,
        "entries": entries,
        "workload": "channel-local-1",
        "principal": "channel:signal-1",
        "ttl_secs": ttl_secs,
    })
}

async fn mint_with_ttl(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    channel_type: &str,
    entries: &[&str],
    ttl_secs: u64,
) -> reqwest::Response {
    client
        .post(format!("http://{addr}/admin/tunnel-tokens"))
        .bearer_auth(token)
        .json(&mint_request_body_with_ttl(channel_type, entries, ttl_secs))
        .send()
        .await
        .unwrap()
}

/// T18 rule (i), positive path, plus the §4 "verify the minted token"
/// requirement: a `local` channel type naming only `Tunnel` catalog entries
/// succeeds, and the returned token is a genuine `TYP_TUNNEL` token whose
/// `creds` are EXACTLY the requested entries (checked via the broker's own
/// `KeyRing::verify_tunnel`, the same function the connect handler uses --
/// not just a 200 status).
#[tokio::test]
async fn mint_succeeds_for_a_local_channel_type_naming_only_tunnel_entries() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let keyring = KeyRing::generate("k1");
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        keyring.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let resp = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        resp.status(),
        200,
        "control: a local channel type naming a tunnel entry must succeed"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    let minted = body["token"].as_str().expect("response must carry a token");

    let claims = keyring
        .verify_tunnel(minted)
        .expect("the route must mint a token verify_tunnel accepts");
    assert_eq!(claims.creds, vec!["tunnel-echo".to_string()]);
    assert_eq!(claims.typ, kubeclaw_broker::TYP_TUNNEL);
    assert_eq!(claims.workload, "channel-local-1");
    assert_eq!(claims.sub, "channel:signal-1");
}

/// T18 rule (i): a `brokered` channel type must never get a `TYP_TUNNEL`
/// token, even naming an otherwise-valid tunnel entry. Positive control in
/// the same test: an identical request against a `local` channel type
/// succeeds.
#[tokio::test]
async fn mint_refuses_a_brokered_channel_type() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "matrix", "brokered").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let refused = mint(&client, addr, &token, "matrix", &["tunnel-echo"]).await;
    assert_eq!(
        refused.status(),
        400,
        "a brokered channel type must never get a TYP_TUNNEL token"
    );

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: the identical request against a local channel type must succeed"
    );
}

/// T18 rule (ii): a `local` channel may not be minted a credentialled
/// (`Host`) entry. Positive control: the same channel type naming a tunnel
/// entry instead succeeds.
#[tokio::test]
async fn mint_refuses_a_credentialled_entry_for_a_local_channel() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo"), host_entry("anthropic")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let refused = mint(&client, addr, &token, "signal", &["anthropic"]).await;
    assert_eq!(
        refused.status(),
        400,
        "a local channel must never be minted a credentialled entry"
    );

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: the same channel type naming a tunnel entry instead must succeed"
    );
}

/// T18 rule (iii): a single request naming both a tunnel entry and a
/// credentialled entry is refused whole. Positive control: the tunnel-only
/// half of the same request, alone, succeeds -- proving the refusal is
/// about the MIX, not about "anthropic" or "tunnel-echo" individually.
#[tokio::test]
async fn mint_refuses_a_request_mixing_a_tunnel_and_a_credentialled_entry() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo"), host_entry("anthropic")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let mixed = mint(
        &client,
        addr,
        &token,
        "signal",
        &["tunnel-echo", "anthropic"],
    )
    .await;
    assert_eq!(
        mixed.status(),
        400,
        "no single request may mix a tunnel entry and a credentialled entry"
    );

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: the tunnel-only half of the same request, alone, must succeed"
    );
}

/// The route requires `admin:tunnel-tokens`; a per-kind grant it is not
/// (e.g. `admin:channels`) does not reach it, and neither does holding no
/// admin grant at all. Positive control: the same request with the grant
/// succeeds.
#[tokio::test]
async fn mint_requires_admin_tunnel_tokens_grant() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "nobody", "nobody password 123").await;
    let granted = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &granted, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let no_grant_token = login(&client, addr, "nobody", "nobody password 123").await;
    let granted_token = login(&client, addr, "admin", "admin password 123").await;

    let refused = mint(&client, addr, &no_grant_token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        refused.status(),
        403,
        "a principal with no admin:tunnel-tokens grant must be refused"
    );

    let control = mint(&client, addr, &granted_token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: a principal holding admin:tunnel-tokens must succeed"
    );
}

/// An entry id that resolves to nothing in the catalog is refused exactly
/// like a credentialled entry is (rule ii/iii's "not a Tunnel entry"
/// bucket covers both "wrong kind" and "doesn't exist"). Positive control:
/// a known tunnel entry id, alone, succeeds.
#[tokio::test]
async fn mint_refuses_an_unknown_entry_id() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let refused = mint(&client, addr, &token, "signal", &["no-such-entry"]).await;
    assert_eq!(
        refused.status(),
        400,
        "an entry id absent from the catalog must be refused"
    );

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: a known tunnel entry id must succeed"
    );
}

/// Rule (i)'s "no such channel type" branch is distinct from "wrong
/// credential_mode" -- covered here rather than folded into the brokered
/// test, since it is a different code path (`None` vs `Some(m)` on the
/// `registry::get_channel` read).
#[tokio::test]
async fn mint_refuses_an_unknown_channel_type() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let refused = mint(&client, addr, &token, "no-such-channel", &["tunnel-echo"]).await;
    assert_eq!(
        refused.status(),
        400,
        "an unregistered channel type must be refused"
    );

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: a registered local channel type must succeed"
    );
}

/// BLOCKING fix, spec review round 2: the route bounds `ttl_secs` before
/// ever touching the keyring. `0` and `MAX_TUNNEL_TOKEN_TTL_SECS + 1` are
/// both refused; `u64::MAX` -- the value that used to reach
/// `KeyRing::expiry_secs` and panic on `SystemTime`'s `Add<Duration>`
/// overflow -- is refused with 400, not a 500, and does not crash the
/// handler task. Positive control: the ceiling itself (86_400) succeeds,
/// and the verified token's `exp` is at most `now + 86_400` (+ a few
/// seconds' slack for wall-clock time elapsed between minting and
/// checking here).
#[tokio::test]
async fn mint_bounds_ttl_secs_zero_over_ceiling_and_u64_max_are_refused_the_ceiling_itself_succeeds(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let keyring = KeyRing::generate("k1");
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        keyring.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let zero = mint_with_ttl(&client, addr, &token, "signal", &["tunnel-echo"], 0).await;
    assert_eq!(zero.status(), 400, "ttl_secs=0 must be refused");

    let over_ceiling =
        mint_with_ttl(&client, addr, &token, "signal", &["tunnel-echo"], 86_401).await;
    assert_eq!(
        over_ceiling.status(),
        400,
        "ttl_secs one over the ceiling must be refused"
    );

    let huge = mint_with_ttl(&client, addr, &token, "signal", &["tunnel-echo"], u64::MAX).await;
    assert_eq!(
        huge.status(),
        400,
        "ttl_secs=u64::MAX must be refused with 400, not crash into a 500"
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let control = mint_with_ttl(&client, addr, &token, "signal", &["tunnel-echo"], 86_400).await;
    assert_eq!(
        control.status(),
        200,
        "control: the ceiling itself (86_400) must succeed"
    );
    let body: serde_json::Value = control.json().await.unwrap();
    let minted = body["token"].as_str().expect("response must carry a token");
    let claims = keyring
        .verify_tunnel(minted)
        .expect("the minted token must verify");
    assert!(
        claims.exp <= now + 86_400 + 5,
        "exp ({}) must be at most now + ttl (+ small slack) ({})",
        claims.exp,
        now + 86_400 + 5
    );
}

/// An empty `entries` list is refused with 400. Positive control: the
/// identical request naming one real tunnel entry succeeds.
#[tokio::test]
async fn mint_refuses_an_empty_entries_list() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let empty = mint(&client, addr, &token, "signal", &[]).await;
    assert_eq!(empty.status(), 400, "an empty entries list must be refused");

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: a single real tunnel entry must succeed"
    );
}

/// Documented policy (BLOCKING fix, spec review round 2): a request naming
/// the same entry id twice is refused outright, not silently deduped.
/// Positive control: the same entry named once succeeds.
#[tokio::test]
async fn mint_refuses_duplicate_entries() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let dup = mint(
        &client,
        addr,
        &token,
        "signal",
        &["tunnel-echo", "tunnel-echo"],
    )
    .await;
    assert_eq!(dup.status(), 400, "a duplicate entry id must be refused");

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: the same entry named once must succeed"
    );
}

/// Not in the fix's explicit test list, but the 64-entry cap is a new
/// boundary this round introduces and deserves its own direct check rather
/// than staying implicit in the code: 65 distinct tunnel entries is
/// refused; exactly 64 (the cap itself) succeeds.
#[tokio::test]
async fn mint_refuses_more_than_the_max_entries_cap_exactly_the_cap_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:tunnel-tokens").await;
    seed_channel_manifest(&pool, "signal", "local").await;

    let entries: Vec<CatalogEntry> = (0..65)
        .map(|i| tunnel_entry(&format!("tunnel-{i}")))
        .collect();
    let entry_ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    let addr = spawn_admin_server(pool.clone(), Catalog { entries }, KeyRing::generate("k1")).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let ids: Vec<&str> = entry_ids.iter().map(|s| s.as_str()).collect();
    let over = mint(&client, addr, &token, "signal", &ids).await;
    assert_eq!(over.status(), 400, "65 entries must be refused (cap is 64)");

    let control = mint(&client, addr, &token, "signal", &ids[..64]).await;
    assert_eq!(
        control.status(),
        200,
        "control: exactly 64 entries (the cap) must succeed"
    );
}
