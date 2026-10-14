//! Integration tests for `POST /admin/channel-tokens`
//! (crates/coordinator/src/admin/channel_token_routes.rs, B5/B6/B8/B9): a
//! real admin REST server, a real Postgres (a database cloned from the shared `kubeclaw-test-support` template), and a real
//! `Catalog` built in-process -- same shape as `tests/admin_registry.rs`.
//!
//! This file is the migration of `tests/admin_tunnel_tokens.rs` (T18, piece
//! A) onto the unified route: every case that file had is present here
//! too, either unchanged, adapted for `allowed_entries`, or (in one case)
//! inverted because the rule it tested no longer holds. Fixture helpers are
//! copied from `tests/admin_auth.rs`/`admin_registry.rs`/
//! `admin_tunnel_tokens.rs` per those files' own stated convention.
//!
//! Old name -> new name / status:
//! - `mint_succeeds_for_a_local_channel_type_naming_only_tunnel_entries` ->
//!   unchanged name, `seed_channel_manifest` gains `allowed_entries`.
//! - `mint_refuses_a_brokered_channel_type` -> REPLACED (inverted) by
//!   `mint_succeeds_for_a_brokered_channel_type_naming_only_credentialled_entries`:
//!   B5 unifies brokered and local, so a brokered channel type is now a
//!   VALID path that mints TYP_BROKER.
//! - `mint_refuses_a_credentialled_entry_for_a_local_channel` ->
//!   `mint_refuses_a_credentialled_entry_named_by_a_local_channels_allowed_entries`:
//!   B4 already refuses this at registration, so this is now a
//!   hand-corrupted-row scenario proving B9's mint-time re-check is a real,
//!   independent gate.
//! - `mint_refuses_a_request_mixing_a_tunnel_and_a_credentialled_entry` ->
//!   unchanged name, same hand-corrupted-row scenario (B9 kind re-check,
//!   not a route-local rule (iii) any more).
//! - `mint_requires_admin_tunnel_tokens_grant` ->
//!   `mint_requires_admin_channel_tokens_grant`.
//! - `mint_refuses_an_unknown_entry_id`,
//!   `mint_refuses_an_unknown_channel_type`,
//!   `mint_bounds_ttl_secs_zero_over_ceiling_and_u64_max_are_refused_the_ceiling_itself_succeeds`,
//!   `mint_refuses_an_empty_entries_list`, `mint_refuses_duplicate_entries`,
//!   `mint_refuses_more_than_the_max_entries_cap_exactly_the_cap_succeeds` ->
//!   unchanged names/intent, `seed_channel_manifest` calls updated for the
//!   new `allowed_entries` parameter and the grant renamed.
//!
//! New, piece-B-specific cases:
//! - `mint_with_entries_omitted_mints_every_allowed_entry_control_a_subset_also_succeeds`
//!   (B8 default-to-whole-allow-list).
//! - `mint_refuses_an_entry_outside_allowed_entries_control_an_entry_inside_succeeds`
//!   (B8 subset check, distinct from B9's catalog-existence check).
//! - `mint_refuses_an_empty_allowed_entries_channel_type` (B2/B8 interaction;
//!   fix round 1 added a positive control to this one -- the same channel
//!   type re-seeded with a non-empty `allowed_entries` mints).
//! - `the_removed_tunnel_tokens_route_returns_404` (B5: the old route is gone).
//!
//! Fix round 1 (spec review + one controller ruling) additionally added:
//! - `mint_refuses_an_allowed_entry_absent_from_the_live_catalog_control_present_succeeds`:
//!   B9's unknown-entry branch was untested on its own -- every prior
//!   "absent from the catalog" case was ALSO absent from `allowed_entries`,
//!   so B8's subset check always fired first. This one names an id that
//!   IS in `allowed_entries` but is missing from the live `Catalog`
//!   (catalog drift after registration), isolating B9's own check.
//! - `mint_refused_by_the_b8_subset_check_emits_an_info_refusal_line`:
//!   every refusal branch after authn/the grant now logs at
//!   `tracing::info!` (piece A parity) instead of only the final B9 branch
//!   at debug; this asserts one such line for the B8 subset-check refusal
//!   specifically, using the same `CapturingWriter`/`shared_log_buf`
//!   pattern `tests/admin_channel_instances.rs`/`tests/admin_roles.rs` use.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- same pattern as
/// `tests/admin_channel_instances.rs`'s `CapturingWriter`/`shared_log_buf`
/// (see that file's doc comment for why this is a process-wide GLOBAL
/// default rather than a per-test scoped one).
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn shared_log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOG_BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
        std::sync::OnceLock::new();
    LOG_BUF
        .get_or_init(|| {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(CapturingWriter(buf.clone()))
                .with_ansi(false)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            buf
        })
        .clone()
}

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    shared_log_buf();
    kubeclaw_test_support::fresh_db().await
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
/// channel`) with the given `credential_mode` (`'local'` or `'brokered'`,
/// the only two the column's CHECK constraint allows) and `allowed_entries`
/// (B4/B8's authorization boundary).
async fn seed_channel_manifest(
    pool: &PgPool,
    type_: &str,
    credential_mode: &str,
    allowed_entries: &[&str],
) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ($1, $2, $3, 'none', '{}'::jsonb, $4)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .bind(credential_mode)
    .bind(allowed_entries)
    .execute(pool)
    .await
    .unwrap();
}

fn tunnel_entry(id: &str) -> CatalogEntry {
    CatalogEntry {
        websocket: false,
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
        websocket: false,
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
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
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
        .post(format!("http://{addr}/admin/channel-tokens"))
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
        .post(format!("http://{addr}/admin/channel-tokens"))
        .bearer_auth(token)
        .json(&mint_request_body_with_ttl(channel_type, entries, ttl_secs))
        .send()
        .await
        .unwrap()
}

/// T18 rule (i)'s positive path (migrated unchanged), plus the §4 "verify
/// the minted token" requirement: a `local` channel type naming only
/// `Tunnel` catalog entries succeeds, and the returned token is a genuine
/// `TYP_TUNNEL` token whose `creds` are EXACTLY the requested entries.
#[tokio::test]
async fn mint_succeeds_for_a_local_channel_type_naming_only_tunnel_entries() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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

/// REPLACES (inverts) the old `mint_refuses_a_brokered_channel_type`: B5
/// unifies brokered and local under the one route, so a brokered channel
/// type naming only credentialled entries now succeeds and mints a real
/// `TYP_BROKER` token (verified via `KeyRing::verify`), not `TYP_TUNNEL`.
#[tokio::test]
async fn mint_succeeds_for_a_brokered_channel_type_naming_only_credentialled_entries() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "matrix", "brokered", &["anthropic"]).await;
    let keyring = KeyRing::generate("k1");
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![host_entry("anthropic")],
        },
        keyring.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let resp = mint(&client, addr, &token, "matrix", &["anthropic"]).await;
    assert_eq!(
        resp.status(),
        200,
        "a brokered channel type naming a credentialled entry must succeed"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    let minted = body["token"].as_str().unwrap();
    let claims = keyring
        .verify(minted)
        .expect("must verify as a real TYP_BROKER token");
    assert_eq!(claims.creds, vec!["anthropic".to_string()]);
    assert_eq!(claims.typ, kubeclaw_broker::TYP_BROKER);
}

/// T18 rule (ii), migrated: a `local` channel may not be minted a
/// credentialled (`Host`) entry. B4 already refuses `allowed_entries`
/// naming a mismatched entry at registration time, so this scenario is now
/// reachable only via a hand-corrupted row (seeded with raw SQL, bypassing
/// B4) -- exactly the case B9's mint-time re-check exists to catch even so.
/// Positive control: the tunnel entry from the same (corrupted)
/// `allowed_entries` still succeeds.
#[tokio::test]
async fn mint_refuses_a_credentialled_entry_named_by_a_local_channels_allowed_entries() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo", "anthropic"]).await;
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
        "a local channel must never mint a credentialled entry, even if allowed_entries names it"
    );

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: the tunnel entry from the same allowed_entries succeeds"
    );
}

/// T18 rule (iii), migrated: a single request naming both a tunnel entry
/// and a credentialled entry is refused whole -- now via B9's kind re-check
/// rather than a route-local mixing rule, over the same hand-corrupted-row
/// scenario as the test above. Positive control: the tunnel-only half of
/// the same request, alone, succeeds.
#[tokio::test]
async fn mint_refuses_a_request_mixing_a_tunnel_and_a_credentialled_entry() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo", "anthropic"]).await;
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

/// Renamed from `mint_requires_admin_tunnel_tokens_grant`: the route
/// requires `admin:channel_tokens`; a per-kind grant it is not (e.g.
/// `admin:channels`) does not reach it, and neither does holding no admin
/// grant at all. Positive control: the same request with the grant
/// succeeds.
#[tokio::test]
async fn mint_requires_admin_channel_tokens_grant() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "nobody", "nobody password 123").await;
    let granted = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &granted, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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
        "a principal with no admin:channel_tokens grant must be refused"
    );

    let control = mint(&client, addr, &granted_token, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: a principal holding admin:channel_tokens must succeed"
    );
}

/// An entry id absent from the catalog is refused (here it is also outside
/// `allowed_entries`, so B8's subset check is what actually fires -- still
/// a 400, same observable outcome as piece A's route-local check).
/// Positive control: a known tunnel entry id, alone, succeeds.
#[tokio::test]
async fn mint_refuses_an_unknown_entry_id() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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

/// The route bounds `ttl_secs` before ever touching the keyring. `0` and
/// `MAX_CHANNEL_TOKEN_TTL_SECS + 1` are both refused; `u64::MAX` -- the
/// value that used to reach `KeyRing::expiry_secs` and panic on
/// `SystemTime`'s `Add<Duration>` overflow -- is refused with 400, not a
/// 500, and does not crash the handler task. Positive control: the ceiling
/// itself (86_400) succeeds, and the verified token's `exp` is at most
/// `now + 86_400` (+ a few seconds' slack).
#[tokio::test]
async fn mint_bounds_ttl_secs_zero_over_ceiling_and_u64_max_are_refused_the_ceiling_itself_succeeds(
) {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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

/// An explicit empty `entries` list is refused with 400 (the caller must
/// omit the field entirely to mint the whole allow-list, not send `[]`).
/// Positive control: the identical request naming one real tunnel entry
/// succeeds.
#[tokio::test]
async fn mint_refuses_an_empty_entries_list() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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

/// A request naming the same entry id twice is refused outright, not
/// silently deduped. Positive control: the same entry named once succeeds.
#[tokio::test]
async fn mint_refuses_duplicate_entries() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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

/// The 64-entry cap: 65 distinct tunnel entries is refused; exactly 64 (the
/// cap itself) succeeds. All 65 ids are named in `allowed_entries` too, so
/// B8's subset check is not what is under test here.
#[tokio::test]
async fn mint_refuses_more_than_the_max_entries_cap_exactly_the_cap_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;

    let entries: Vec<CatalogEntry> = (0..65)
        .map(|i| tunnel_entry(&format!("tunnel-{i}")))
        .collect();
    let entry_ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    let allowed: Vec<&str> = entry_ids.iter().map(|s| s.as_str()).collect();
    seed_channel_manifest(&pool, "signal", "local", &allowed).await;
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

/// New (piece B, B8): omitting `entries` entirely mints every entry in
/// `allowed_entries`. Positive control: an explicit subset also succeeds
/// and mints exactly that subset.
#[tokio::test]
async fn mint_with_entries_omitted_mints_every_allowed_entry_control_a_subset_also_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(
        &pool,
        "signal",
        "local",
        &["tunnel-echo", "tunnel-postgres-ip"],
    )
    .await;
    let keyring = KeyRing::generate("k1");
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![
                tunnel_entry("tunnel-echo"),
                CatalogEntry {
                    websocket: false,
                    id: "tunnel-postgres-ip".to_string(),
                    destination: Destination::Tunnel {
                        tunnel_host: "10.0.0.5".into(),
                        tunnel_port: 5432,
                    },
                    scheme: Default::default(),
                    position: CredentialPosition::Header,
                    base_url_envs: Default::default(),
                    credential_ref: None,
                },
            ],
        },
        keyring.clone(),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let resp = client
        .post(format!("http://{addr}/admin/channel-tokens"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "channel_type": "signal", "workload": "channel-local-1", "principal": "channel:signal-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "omitting entries must mint the whole allow-list"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    let claims = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap();
    let mut creds = claims.creds.clone();
    creds.sort();
    assert_eq!(
        creds,
        vec!["tunnel-echo".to_string(), "tunnel-postgres-ip".to_string()]
    );

    // Control: an explicit subset also succeeds and mints exactly that subset.
    let subset = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(subset.status(), 200);
    let subset_body: serde_json::Value = subset.json().await.unwrap();
    let subset_claims = keyring
        .verify_tunnel(subset_body["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(subset_claims.creds, vec!["tunnel-echo".to_string()]);
}

/// New (piece B, B8): an entry outside `allowed_entries` is refused even
/// though it is a REAL catalog entry -- proves B8's subset check is
/// distinct from B9's catalog-existence check. Positive control: an entry
/// inside `allowed_entries` succeeds.
#[tokio::test]
async fn mint_refuses_an_entry_outside_allowed_entries_control_an_entry_inside_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![
                tunnel_entry("tunnel-echo"),
                tunnel_entry("tunnel-postgres-ip"),
            ],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    // tunnel-postgres-ip is a REAL catalog entry, just not in this channel
    // type's own allowed_entries.
    let refused = mint(&client, addr, &token, "signal", &["tunnel-postgres-ip"]).await;
    assert_eq!(refused.status(), 400);

    let control = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(control.status(), 200);
}

/// New (piece B, B2/B8 interaction): a channel type with an empty
/// `allowed_entries` and `entries` omitted has nothing to mint, refused
/// with 400. Positive control (fix round 1): the SAME channel type,
/// re-seeded with a non-empty `allowed_entries` (and a catalog carrying
/// that entry), mints successfully -- proving the refusal above is
/// specific to the empty allow-list, not the route or channel type
/// generally.
#[tokio::test]
async fn mint_refuses_an_empty_allowed_entries_channel_type() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &[]).await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog { entries: vec![] },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let resp = client
        .post(format!("http://{addr}/admin/channel-tokens"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "channel_type": "signal", "workload": "channel-local-1", "principal": "channel:signal-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        400,
        "an empty allowed_entries with entries omitted has nothing to mint"
    );

    // Control: re-seed "signal" with a real, non-empty allowed_entries and
    // spawn a fresh server whose catalog carries that entry -- the same
    // channel type now mints.
    sqlx::query("UPDATE channel_manifest SET allowed_entries = $2 WHERE type = $1")
        .bind("signal")
        .bind(&["tunnel-echo"][..])
        .execute(&pool)
        .await
        .unwrap();
    let addr2 = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let token2 = login(&client, addr2, "admin", "admin password 123").await;
    let control = mint(&client, addr2, &token2, "signal", &["tunnel-echo"]).await;
    assert_eq!(
        control.status(),
        200,
        "control: the same channel type re-seeded with a non-empty allow-list must succeed"
    );
}

/// New (fix round 1, required finding #1): B9's unknown-entry branch was
/// untested on its own -- every prior "absent from the catalog" case was
/// ALSO absent from `allowed_entries`, so B8's subset check always fired
/// first. This names an entry that IS in `allowed_entries` (so B8 passes)
/// but is missing from the live `Catalog` the admin server was spawned
/// with, modelling catalog drift after registration: the manifest row is
/// fixed, only the live catalog served by each spawned instance differs.
/// Positive control: the identical request against a server whose catalog
/// DOES carry the entry succeeds.
#[tokio::test]
async fn mint_refuses_an_allowed_entry_absent_from_the_live_catalog_control_present_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;

    let addr_drifted = spawn_admin_server(
        pool.clone(),
        Catalog { entries: vec![] },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token_drifted = login(&client, addr_drifted, "admin", "admin password 123").await;
    let refused = mint(
        &client,
        addr_drifted,
        &token_drifted,
        "signal",
        &["tunnel-echo"],
    )
    .await;
    assert_eq!(
        refused.status(),
        400,
        "an allowed_entries id absent from the live catalog must be refused by B9's own re-check, even though B8's subset check passes"
    );

    let addr_present = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let token_present = login(&client, addr_present, "admin", "admin password 123").await;
    let control = mint(
        &client,
        addr_present,
        &token_present,
        "signal",
        &["tunnel-echo"],
    )
    .await;
    assert_eq!(
        control.status(),
        200,
        "control: the same entry with the catalog present must succeed"
    );
}

/// New (fix round 1, required finding #3, controller ruling): every
/// refusal branch after authn/the grant now logs at `tracing::info!`
/// (piece A parity). This asserts one such line for the B8 subset-check
/// refusal specifically, using the `CapturingWriter`/`shared_log_buf` this
/// file installs at the top (same pattern as
/// `tests/admin_channel_instances.rs`/`tests/admin_roles.rs`).
#[tokio::test]
async fn mint_refused_by_the_b8_subset_check_emits_an_info_refusal_line() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog {
            entries: vec![
                tunnel_entry("tunnel-echo"),
                tunnel_entry("tunnel-postgres-ip"),
            ],
        },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    // tunnel-postgres-ip is a real catalog entry, just not in "signal"'s
    // own allowed_entries -- the B8 subset check, not B9, must refuse it.
    let refused = mint(&client, addr, &token, "signal", &["tunnel-postgres-ip"]).await;
    assert_eq!(refused.status(), 400);

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        log_text.contains("admin channel-token mint refused")
            && log_text.contains("outside allowed_entries")
            // Keyed to THIS test's own admin: other tests in the binary emit
            // the same refusal line concurrently on the shared log buffer.
            && log_text.contains(&admin.0.to_string()),
        "a B8 subset-check refusal must emit an info-level log line naming the reason: {log_text}"
    );
}

/// B5: `/admin/tunnel-tokens` must no longer exist.
#[tokio::test]
async fn the_removed_tunnel_tokens_route_returns_404() {
    let (pool, _c) = test_pool().await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog { entries: vec![] },
        KeyRing::generate("k1"),
    )
    .await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/admin/tunnel-tokens"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        404,
        "B5: /admin/tunnel-tokens must no longer exist"
    );
}

/// forgejo #23: migration 0039 rewrites a stored `admin:channel-tokens`
/// grant, after which it still authorises the mint route.
#[tokio::test]
async fn migrated_channel_tokens_grant_still_authorises_mint() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel-tokens").await;
    sqlx::raw_sql(include_str!(
        "../../store/migrations/0039_admin_grant_names.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let stored: Vec<(String,)> = sqlx::query_as(
        "SELECT resource FROM role_permission WHERE resource LIKE 'admin:channel%tokens'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(stored, vec![("admin:channel_tokens".to_string(),)]);

    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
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
    let resp = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    assert_eq!(resp.status(), 200);
}
