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
    // The `workload` every mint body below names must be a real channel instance (B5/#8). The first manifest
    // seeded owns it; later calls (re-seeds, a second type) leave it alone.
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('channel-local-1', $1, '{}'::jsonb) \
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(type_)
    .execute(pool)
    .await
    .unwrap();
}

fn tunnel_entry(id: &str) -> CatalogEntry {
    CatalogEntry {
        requests: None,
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
        requests: None,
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
        201,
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
    // Convention 9: the admin answer's expiry is an RFC 3339 instant (the blob listener's renewal answer to an adapter keeps unix
    // seconds, the channel protocol's wire format), and it is the token's own expiry to the second.
    let at = body["expires_at"].as_str().expect("expires_at is a string");
    assert!(
        at.len() == 24 && at.ends_with('Z') && at.as_bytes()[19] == b'.',
        "{at}"
    );
    let at = chrono::DateTime::parse_from_rfc3339(at)
        .unwrap()
        .timestamp();
    assert!((at - claims.exp).abs() <= 2, "{at} vs {}", claims.exp);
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
        201,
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
        201,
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
        201,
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
        201,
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
        201,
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
        201,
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
        201,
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
        201,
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
        201,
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
        201,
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
                    requests: None,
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
        201,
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
    assert_eq!(subset.status(), 201);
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
    assert_eq!(control.status(), 201);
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
        201,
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
        201,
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
    assert_eq!(resp.status(), 201);
}

// ---------- B5 (#8): configurable max TTL, validated workload/principal, renewal ----------

async fn spawn_admin_server_with_max_ttl(
    pool: PgPool,
    catalog: Catalog,
    keyring: KeyRing,
    max_ttl_secs: u64,
) -> std::net::SocketAddr {
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool,
            Arc::new(catalog),
            Arc::new(ConnectionRegistry::new()),
            keyring,
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_channel_token_max_ttl_secs(max_ttl_secs),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// The blob listener (9001) with `POST /v1/channel-token` enabled.
async fn spawn_blob_server_with_minting(
    pool: PgPool,
    catalog: Catalog,
    keyring: KeyRing,
    max_ttl_secs: u64,
) -> String {
    let state = Arc::new(
        kubeclaw_coordinator::BlobState::new(pool).with_channel_token_minting(
            keyring,
            Arc::new(catalog),
            max_ttl_secs,
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = kubeclaw_coordinator::blob_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn set_instance_credential(pool: &PgPool, id: &str, credential: &str) {
    sqlx::query("UPDATE channel_instance SET credential_ref = $2 WHERE id = $1")
        .bind(id)
        .bind(kubeclaw_store::registry::hash_credential(credential))
        .execute(pool)
        .await
        .unwrap();
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn mint_ttl_above_the_configured_max_is_400_naming_ttl_secs_and_the_max_itself_succeeds() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "admin", "admin password 123").await;
    grant(&pool, &admin, "admin", "admin:channel_tokens").await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
    let keyring = KeyRing::generate("k1");
    let addr = spawn_admin_server_with_max_ttl(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        keyring.clone(),
        3600,
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "admin", "admin password 123").await;

    // 86_400 is no longer legal once the operator lowered the ceiling.
    let over = mint_with_ttl(&client, addr, &token, "signal", &["tunnel-echo"], 3601).await;
    assert_eq!(over.status(), 400);
    let body: serde_json::Value = over.json().await.unwrap();
    assert_eq!(body["field"], "ttl_secs", "{body}");
    assert!(body["message"].as_str().unwrap().contains("3600"), "{body}");

    let ok = mint_with_ttl(&client, addr, &token, "signal", &["tunnel-echo"], 3600).await;
    assert_eq!(ok.status(), 201);
    let body: serde_json::Value = ok.json().await.unwrap();
    let exp = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap()
        .exp;
    assert!((exp - (now_secs() + 3600)).abs() <= 5);
    let at =
        chrono::DateTime::parse_from_rfc3339(body["expires_at"].as_str().expect("RFC 3339 string"))
            .unwrap()
            .timestamp();
    assert!((at - exp).abs() <= 2, "{body}");

    // Omitting ttl_secs means the configured max, not a hard-coded day.
    let default = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    let body: serde_json::Value = default.json().await.unwrap();
    let exp = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap()
        .exp;
    assert!(
        (exp - (now_secs() + 3600)).abs() <= 5,
        "default TTL must follow the max"
    );
}

#[tokio::test]
async fn mint_refuses_an_unknown_workload_and_a_bad_principal_naming_the_field() {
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
    let post = |workload: &str, principal: &str| {
        let body = serde_json::json!({
            "channel_type": "signal", "entries": ["tunnel-echo"],
            "workload": workload, "principal": principal,
        });
        let req = client
            .post(format!("http://{addr}/admin/channel-tokens"))
            .bearer_auth(&token)
            .json(&body);
        async move { req.send().await.unwrap() }
    };

    let r = post("no-such-instance", "p").await;
    assert_eq!(r.status(), 400);
    let b: serde_json::Value = r.json().await.unwrap();
    assert_eq!(b["field"], "workload", "{b}");
    assert_eq!(b["code"], "unknown_workload", "{b}");

    for bad in ["", "line\nbreak", &"x".repeat(129)] {
        let r = post("channel-local-1", bad).await;
        assert_eq!(r.status(), 400, "principal {bad:?}");
        let b: serde_json::Value = r.json().await.unwrap();
        assert_eq!(b["field"], "principal", "{b}");
    }
    // Control: both valid.
    assert_eq!(
        post("channel-local-1", "channel:signal-1").await.status(),
        201
    );
}

#[tokio::test]
async fn mint_writes_an_audit_row_that_never_contains_the_token() {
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
    let resp = mint(&client, addr, &token, "signal", &["tunnel-echo"]).await;
    let minted = resp.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let rows: Vec<(Option<uuid::Uuid>, String, String)> = sqlx::query_as(
        "SELECT principal, reason, verdict FROM authz_audit WHERE resource = 'channel-token:channel-local-1'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, Some(admin.0));
    assert_eq!(rows[0].2, "allow");
    assert!(!rows[0].1.contains(&minted));
}

async fn renew(
    client: &reqwest::Client,
    base: &str,
    instance: Option<&str>,
    credential: Option<&str>,
    body: Option<serde_json::Value>,
) -> reqwest::Response {
    let mut req = client.post(format!("{base}/v1/channel-token"));
    if let Some(i) = instance {
        req = req.header("x-kubeclaw-channel-instance", i);
    }
    if let Some(c) = credential {
        req = req.header("x-kubeclaw-channel-credential", c);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    req.send().await.unwrap()
}

#[tokio::test]
async fn renewal_with_a_valid_credential_mints_a_token_for_that_instance_only() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('other-inst', 'signal', '{}'::jsonb)")
        .execute(&pool)
        .await
        .unwrap();
    set_instance_credential(&pool, "channel-local-1", "cred-one").await;
    set_instance_credential(&pool, "other-inst", "cred-two").await;
    let keyring = KeyRing::generate("k1");
    let base = spawn_blob_server_with_minting(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        keyring.clone(),
        7200,
    )
    .await;
    let client = reqwest::Client::new();

    // No body: TTL defaults to the max.
    let r = renew(
        &client,
        &base,
        Some("channel-local-1"),
        Some("cred-one"),
        None,
    )
    .await;
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    let claims = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        claims.workload, "channel-local-1",
        "renewal is for THAT instance only"
    );
    assert_eq!(claims.creds, vec!["tunnel-echo".to_string()]);
    assert_eq!(claims.typ, kubeclaw_broker::TYP_TUNNEL);
    assert!((claims.exp - (now_secs() + 7200)).abs() <= 5);
    assert_eq!(body["expires_at"].as_i64().unwrap(), claims.exp);

    // Explicit shorter TTL.
    let r = renew(
        &client,
        &base,
        Some("other-inst"),
        Some("cred-two"),
        Some(serde_json::json!({"ttl_secs": 120})),
    )
    .await;
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    let claims = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(claims.workload, "other-inst");
    assert!((claims.exp - (now_secs() + 120)).abs() <= 5);

    // Audit: one renewal row, via the instance, no admin principal.
    let rows: Vec<(Option<uuid::Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT principal, via FROM authz_audit WHERE resource = 'channel-token:other-inst'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![(None, Some("channel:other-inst".to_string()))]);
}

#[tokio::test]
async fn renewal_refuses_bad_missing_or_foreign_credentials_with_401_and_never_mints() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('other-inst', 'signal', '{}'::jsonb)")
        .execute(&pool)
        .await
        .unwrap();
    set_instance_credential(&pool, "channel-local-1", "cred-one").await;
    set_instance_credential(&pool, "other-inst", "cred-two").await;
    let base = spawn_blob_server_with_minting(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
        3600,
    )
    .await;
    let client = reqwest::Client::new();
    for (inst, cred) in [
        (Some("channel-local-1"), Some("wrong")),
        (Some("channel-local-1"), None),
        (None, Some("cred-one")),
        (None, None),
        (Some("no-such-instance"), Some("cred-one")),
        // instance B's credential does not renew instance A.
        (Some("channel-local-1"), Some("cred-two")),
    ] {
        let r = renew(&client, &base, inst, cred, None).await;
        assert_eq!(r.status(), 401, "{inst:?} {cred:?}");
        let b: serde_json::Value = r.json().await.unwrap();
        assert_eq!(b["code"], "unauthorized", "{b}");
        assert!(b.get("token").is_none());
    }
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource LIKE 'channel-token:%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 0, "a refused renewal must not look like a mint");
}

#[tokio::test]
async fn renewal_refuses_ttl_over_max_and_junk_bodies_and_is_503_when_minting_is_not_configured() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo"]).await;
    set_instance_credential(&pool, "channel-local-1", "cred-one").await;
    let base = spawn_blob_server_with_minting(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo")],
        },
        KeyRing::generate("k1"),
        3600,
    )
    .await;
    let client = reqwest::Client::new();
    for ttl in [0u64, 3601] {
        let r = renew(
            &client,
            &base,
            Some("channel-local-1"),
            Some("cred-one"),
            Some(serde_json::json!({"ttl_secs": ttl})),
        )
        .await;
        assert_eq!(r.status(), 400, "ttl {ttl}");
        let b: serde_json::Value = r.json().await.unwrap();
        assert_eq!(b["field"], "ttl_secs", "{b}");
    }
    let r = renew(
        &client,
        &base,
        Some("channel-local-1"),
        Some("cred-one"),
        Some(serde_json::json!({"ttl_secs": "soon"})),
    )
    .await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        renew(
            &client,
            &base,
            Some("channel-local-1"),
            Some("cred-one"),
            Some(serde_json::json!({"ttl_secs": 3600}))
        )
        .await
        .status(),
        200
    );

    // A blob server built without keyring/catalog never mints.
    let state = Arc::new(kubeclaw_coordinator::BlobState::new(pool.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = kubeclaw_coordinator::blob_router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let r = renew(
        &client,
        &format!("http://{addr}"),
        Some("channel-local-1"),
        Some("cred-one"),
        None,
    )
    .await;
    assert_eq!(r.status(), 503);
}

#[tokio::test]
async fn renewal_honours_an_entries_subset_and_refuses_anything_outside_the_allowed_set() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "signal", "local", &["tunnel-echo", "tunnel-echo-2"]).await;
    set_instance_credential(&pool, "channel-local-1", "cred-one").await;
    let keyring = KeyRing::generate("k1");
    let base = spawn_blob_server_with_minting(
        pool.clone(),
        Catalog {
            entries: vec![tunnel_entry("tunnel-echo"), tunnel_entry("tunnel-echo-2")],
        },
        keyring.clone(),
        3600,
    )
    .await;
    let client = reqwest::Client::new();
    let go = |body: serde_json::Value| {
        renew(
            &client,
            &base,
            Some("channel-local-1"),
            Some("cred-one"),
            Some(body),
        )
    };

    let r = go(serde_json::json!({"entries": ["tunnel-echo-2"]})).await;
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = r.json().await.unwrap();
    let claims = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        claims.creds,
        vec!["tunnel-echo-2".to_string()],
        "the subset, not the full set"
    );

    // Control: no entries means every allowed entry.
    let r = renew(
        &client,
        &base,
        Some("channel-local-1"),
        Some("cred-one"),
        None,
    )
    .await;
    let body: serde_json::Value = r.json().await.unwrap();
    let claims = keyring
        .verify_tunnel(body["token"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        claims.creds,
        vec!["tunnel-echo".to_string(), "tunnel-echo-2".to_string()]
    );

    for bad in [
        serde_json::json!({"entries": ["tunnel-echo", "not-allowed"]}),
        serde_json::json!({"entries": ["not-allowed"]}),
        serde_json::json!({"entries": []}),
        serde_json::json!({"entries": ["tunnel-echo", "tunnel-echo"]}),
    ] {
        let r = go(bad.clone()).await;
        assert_eq!(r.status(), 400, "{bad}");
        let b: serde_json::Value = r.json().await.unwrap();
        assert_eq!(b["field"], "entries", "{b}");
    }
}
