use argon2::password_hash::PasswordVerifier;
use kubeclaw_store::run_migrations;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

thread_local! {
    /// Formatted tracing output emitted on THIS thread since the last
    /// `begin_capture()`. A `#[tokio::test]` runs its whole future on its own
    /// thread, so this isolates each test's capture from its parallel peers.
    static CAPTURED: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `MakeWriter` that appends formatted log lines to the calling thread's
/// `CAPTURED` buffer. Used to assert on sqlx's relayed NOTICE text (sqlx logs
/// `NoticeResponse` at target `"sqlx::postgres::notice"`, `tracing::Level::INFO`
/// for a plain `RAISE NOTICE`) rather than on nothing -- the alternative would
/// be unable to prove a secret was NOT logged.
#[derive(Clone, Copy)]
struct ThreadLocalWriter;

impl std::io::Write for ThreadLocalWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURED.with(|c| c.borrow_mut().extend_from_slice(buf));
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ThreadLocalWriter {
    type Writer = ThreadLocalWriter;
    fn make_writer(&'a self) -> Self::Writer {
        *self
    }
}

/// Installs, once per process, a GLOBAL tracing subscriber that feeds
/// `CAPTURED`. Every DB helper below calls this before any connection exists.
///
/// Why global, not `tracing::subscriber::set_default` per test: tracing
/// caches each callsite's `Interest` process-wide. These tests run in
/// parallel threads, and sqlx's NOTICE callsites are first hit on whichever
/// thread gets there first (including the shared-fixture threads, which have
/// no subscriber). A callsite registered while the capturing test's
/// thread-local subscriber is not (yet) visible caches `never`, and the
/// scoped `set_default`'s interest rebuild can miss a callsite that is
/// mid-registration on another thread -- so the capture intermittently came
/// back EMPTY (even for a probe NOTICE raised after installing it). With a
/// global subscriber installed before the first connection, every callsite
/// registers against it and the cache can never go stale.
fn install_notice_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(ThreadLocalWriter)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other global tracing subscriber in this test binary");
    });
}

/// Starts a fresh capture window on this thread.
fn begin_capture() {
    CAPTURED.with(|c| c.borrow_mut().clear());
}

/// Returns everything logged on this thread since `begin_capture()`.
fn end_capture() -> String {
    CAPTURED
        .with(|c| String::from_utf8(std::mem::take(&mut *c.borrow_mut())).expect("utf8 log output"))
}

/// Returns the connection URL of a fresh, entirely EMPTY (un-migrated)
/// database on the shared fixture server, without opening an in-process
/// connection. Used by tests that need to hand the URL to a *subprocess*
/// (the `kubeclaw-store` binary) or that apply migrations themselves.
async fn test_database_url() -> (String, kubeclaw_test_support::Guard) {
    install_notice_capture();
    kubeclaw_test_support::empty_db_url().await
}

/// A pool on a fresh, fully migrated database.
async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    install_notice_capture();
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(5)).await
}

/// A connected pool against a fresh, entirely un-migrated database -- used
/// only by tests that need to apply a deliberately partial prefix of the
/// migration set themselves rather than the full, current set `test_pool()`
/// applies.
async fn test_pool_without_migrating() -> (PgPool, kubeclaw_test_support::Guard) {
    install_notice_capture();
    kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await
}

#[tokio::test]
async fn migrations_apply_and_identity_constraints_hold() {
    let (pool, _container) = test_pool().await;

    // duplicate username is rejected
    sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('alice', 'active')"#)
        .execute(&pool)
        .await
        .expect("insert first alice");
    let dup = sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('alice', 'active')"#)
        .execute(&pool)
        .await;
    assert!(
        dup.is_err(),
        "duplicate username must violate the unique constraint"
    );

    // identity's composite PK rejects a duplicate (provider, subject) pair
    let user_id: uuid::Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'alice'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('oidc:okta', 'sub-1', $1)",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .expect("insert first identity link");
    let dup_identity = sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('oidc:okta', 'sub-1', $1)",
    )
    .bind(user_id)
    .execute(&pool)
    .await;
    assert!(
        dup_identity.is_err(),
        "duplicate (provider, subject) must violate the composite PK"
    );

    // group_member cascades when the user is deleted
    let group_id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('ops') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group_id)
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("insert group member");
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .execute(&pool)
        .await
        .expect("delete user");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM group_member WHERE group_id = $1")
            .bind(group_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining, 0,
        "group_member row must cascade-delete with its user"
    );
}

#[tokio::test]
async fn rbac_allow_only_constraints_hold() {
    let (pool, _container) = test_pool().await;

    let role_id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO role (name) VALUES ('operator') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();

    // a valid grant is accepted
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:web_search')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .expect("insert valid permission");

    // there is no 'deny' verb and no effect/polarity column -- RBAC here is
    // allow-only by construction, not by convention
    let bad_verb = sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'deny', 'tool:web_search')",
    )
    .bind(role_id)
    .execute(&pool)
    .await;
    assert!(
        bad_verb.is_err(),
        "'deny' is not a valid verb; there is no deny primitive"
    );

    // role_binding.subject_kind is restricted to user | group | channel_instance
    let bad_binding = sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'robot', 'x')",
    )
    .bind(role_id)
    .execute(&pool)
    .await;
    assert!(
        bad_binding.is_err(),
        "subject_kind must be one of user | group | channel_instance"
    );

    // a channel_instance binding is how a channel's ceiling (spec §4.2) is expressed
    let good_binding = sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', 'slack-prod')",
    )
    .bind(role_id)
    .execute(&pool)
    .await;
    assert!(
        good_binding.is_ok(),
        "a channel_instance ceiling binding must be accepted"
    );
}

#[tokio::test]
async fn role_permission_has_no_effect_column() {
    let (pool, _container) = test_pool().await;
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns WHERE table_name = 'role_permission'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        !columns
            .iter()
            .any(|c| c == "effect" || c == "polarity" || c == "deny"),
        "role_permission must stay allow-only; no deny/effect/polarity column: {columns:?}"
    );
}

#[tokio::test]
async fn registry_tables_enforce_digest_pinned_images() {
    let (pool, _container) = test_pool().await;

    let ok = sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('web_search',
                   'ghcr.io/kubeclaw/web-search@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                   'search the web', '{}'::jsonb, 30)"#,
    )
    .execute(&pool)
    .await;
    assert!(ok.is_ok(), "a digest-pinned image must be accepted: {ok:?}");

    let rejected = sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('bad_tool', 'ghcr.io/kubeclaw/bad-tool:latest', 'no digest', '{}'::jsonb, 30)"#,
    )
    .execute(&pool)
    .await;
    assert!(
        rejected.is_err(),
        "a floating tag without @sha256 must be rejected"
    );

    // capability_manifest and channel_manifest carry the identical
    // image CHECK -- cover both, not just tool_manifest.
    let capability_rejected = sqlx::query(
        r#"INSERT INTO capability_manifest (name, image, endpoint)
           VALUES ('bad_capability', 'ghcr.io/x:latest', 'https://example.com')"#,
    )
    .execute(&pool)
    .await;
    assert!(
        capability_rejected.is_err(),
        "capability_manifest must reject a floating tag without @sha256"
    );

    let channel_rejected = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('bad_channel', 'ghcr.io/x:latest', 'brokered', 'oidc_jwt')"#,
    )
    .execute(&pool)
    .await;
    assert!(
        channel_rejected.is_err(),
        "channel_manifest must reject a floating tag without @sha256"
    );
}

#[tokio::test]
async fn no_egress_hosts_column_anywhere_in_registry() {
    let (pool, _container) = test_pool().await;
    for table in [
        "tool_manifest",
        "capability_manifest",
        "channel_manifest",
        "channel_instance",
    ] {
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns WHERE table_name = $1",
        )
        .bind(table)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            !columns.iter().any(|c| c.contains("egress")),
            "{table} must not carry an egress_hosts column (spec §3.1/§6.4): {columns:?}"
        );
    }
}

#[tokio::test]
async fn channel_instance_requires_a_registered_channel_type() {
    let (pool, _container) = test_pool().await;

    let rejected = sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('slack-prod', 'slack', '{}'::jsonb)",
    )
    .execute(&pool)
    .await;
    assert!(
        rejected.is_err(),
        "channel_instance.type must FK to a registered channel_manifest"
    );

    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('slack',
                   'ghcr.io/kubeclaw/slack@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
                   'brokered', 'oidc_jwt')"#,
    )
    .execute(&pool)
    .await
    .expect("insert channel_manifest");

    let accepted = sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('slack-prod', 'slack', '{}'::jsonb)",
    )
    .execute(&pool)
    .await;
    assert!(
        accepted.is_ok(),
        "channel_instance must be accepted once its type is registered: {accepted:?}"
    );
}

/// Migration 0014 (risk 13, M2d spec §3): `verification` must accept exactly
/// the three declared schemes and reject anything else via
/// `channel_manifest_verification_check`. `matrix_event` is included even
/// though M2d's Matrix adapter doesn't exist yet -- the constraint's job is
/// to fence the *column*, not to gate on what's implemented.
#[tokio::test]
async fn channel_manifest_verification_check_accepts_the_enum_and_rejects_anything_else() {
    let (pool, _container) = test_pool().await;

    for (name, verification) in [
        ("chan-none", "none"),
        ("chan-oidc", "oidc_jwt"),
        ("chan-matrix", "matrix_event"),
    ] {
        let ok = sqlx::query(
            r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
               VALUES ($1, $2, 'brokered', $3)"#,
        )
        .bind(name)
        .bind(format!("ghcr.io/kubeclaw/{name}@sha256:{}", "1".repeat(64)))
        .bind(verification)
        .execute(&pool)
        .await;
        assert!(
            ok.is_ok(),
            "verification = {verification:?} must be accepted: {ok:?}"
        );
    }

    // The negative case: anything outside the enum is a CHECK violation, not
    // a silently-accepted free-text value.
    let rejected = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('chan-bogus', $1, 'brokered', 'bogus')"#,
    )
    .bind(format!(
        "ghcr.io/kubeclaw/chan-bogus@sha256:{}",
        "2".repeat(64)
    ))
    .execute(&pool)
    .await;
    assert!(
        rejected.is_err(),
        "an unrecognized verification value must violate channel_manifest_verification_check"
    );
}

/// Migration 0014's backfill (M2d spec §3/M4): every pre-existing
/// `verified_identity` boolean must map to exactly one new scheme --
/// `false` to `none`, `true` to `oidc_jwt` -- with no row left null or
/// pointing at the not-yet-possible `matrix_event`.
///
/// This runs migrations 0001-0013 only (by filtering the compile-time
/// embedded `Migrator`'s public `migrations` field -- `sqlx::migrate!`'s
/// `Migrator::migrations` is `#[doc(hidden)]` but genuinely `pub`, exactly
/// for this kind of "run a prefix of the set" use), inserts fixtures while
/// `verified_identity` still exists, then runs the rest (0014 onward) via
/// the crate's normal `run_migrations` and asserts the backfilled column.
#[tokio::test]
async fn migration_0014_backfills_verified_identity_into_verification() {
    let (pool, _container) = test_pool_without_migrating().await;

    let mut up_to_0013 = sqlx::migrate!("./migrations");
    up_to_0013.migrations = up_to_0013
        .migrations
        .iter()
        .filter(|m| m.version <= 13)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0013
        .run(&pool)
        .await
        .expect("run migrations 0001-0013");

    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verified_identity)
           VALUES ('chan-was-true', $1, 'brokered', true)"#,
    )
    .bind(format!(
        "ghcr.io/kubeclaw/was-true@sha256:{}",
        "3".repeat(64)
    ))
    .execute(&pool)
    .await
    .expect("insert pre-0014 fixture (verified_identity = true)");
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verified_identity)
           VALUES ('chan-was-false', $1, 'brokered', false)"#,
    )
    .bind(format!(
        "ghcr.io/kubeclaw/was-false@sha256:{}",
        "4".repeat(64)
    ))
    .execute(&pool)
    .await
    .expect("insert pre-0014 fixture (verified_identity = false)");

    run_migrations(&pool)
        .await
        .expect("run remaining migrations (0014 onward)");

    let was_true: String = sqlx::query_scalar(
        "SELECT verification FROM channel_manifest WHERE type = 'chan-was-true'",
    )
    .fetch_one(&pool)
    .await
    .expect("chan-was-true must still exist after the backfill");
    assert_eq!(
        was_true, "oidc_jwt",
        "verified_identity = true must backfill to oidc_jwt"
    );

    let was_false: String = sqlx::query_scalar(
        "SELECT verification FROM channel_manifest WHERE type = 'chan-was-false'",
    )
    .fetch_one(&pool)
    .await
    .expect("chan-was-false must still exist after the backfill");
    assert_eq!(
        was_false, "none",
        "verified_identity = false must backfill to none"
    );
}

/// `kubeclaw_store::channel_verification` (risk 13's replacement for
/// `channel_requires_verified_identity`): returns each `Verification`
/// variant for the matching fixture, and fails closed (`Err`, never a
/// default) for an instance that doesn't resolve to any manifest.
#[tokio::test]
async fn channel_verification_returns_each_variant_and_errs_for_an_unknown_instance() {
    let (pool, _container) = test_pool().await;

    for (verification_str, expect) in [
        ("none", kubeclaw_store::Verification::None),
        ("oidc_jwt", kubeclaw_store::Verification::OidcJwt),
        ("matrix_event", kubeclaw_store::Verification::MatrixEvent),
    ] {
        let ty = format!("chan-{verification_str}-type");
        let instance_id = format!("chan-{verification_str}-instance");
        sqlx::query(
            r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
               VALUES ($1, $2, 'brokered', $3)"#,
        )
        .bind(&ty)
        .bind(format!(
            "ghcr.io/kubeclaw/{verification_str}@sha256:{}",
            "5".repeat(64)
        ))
        .bind(verification_str)
        .execute(&pool)
        .await
        .expect("insert channel_manifest fixture");
        sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ($1, $2, '{}'::jsonb)")
            .bind(&instance_id)
            .bind(&ty)
            .execute(&pool)
            .await
            .expect("insert channel_instance fixture");

        let got = kubeclaw_store::channel_verification(&pool, &instance_id)
            .await
            .expect("a registered instance must resolve its manifest's verification");
        assert_eq!(got, expect, "verification = {verification_str:?}");
    }

    let err = kubeclaw_store::channel_verification(&pool, "no-such-instance").await;
    assert!(
        err.is_err(),
        "an instance with no manifest row must fail closed (Err), never a default variant"
    );
}

#[tokio::test]
async fn authz_audit_records_allow_and_deny_but_nothing_else() {
    let (pool, _container) = test_pool().await;

    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id)
         VALUES (NULL, 'tool:web_search', 'invoke', 'allow', 'granted via role operator', 'turn-1')",
    )
    .execute(&pool)
    .await
    .expect("allow row must insert");

    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id)
         VALUES (NULL, 'tool:web_search', 'invoke', 'deny', 'no grant', 'turn-2')",
    )
    .execute(&pool)
    .await
    .expect("deny row must insert");

    let bad_verdict = sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id)
         VALUES (NULL, 'tool:web_search', 'invoke', 'maybe', 'no grant', 'turn-3')",
    )
    .execute(&pool)
    .await;
    assert!(
        bad_verdict.is_err(),
        "verdict must be constrained to allow|deny -- there is no third state"
    );
}

#[tokio::test]
async fn quota_bucket_requires_a_principal_or_a_channel_instance() {
    let (pool, _container) = test_pool().await;
    let rejected = sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second)
         VALUES (NULL, NULL, 'llm_turn', 10, 10, 1)",
    )
    .execute(&pool)
    .await;
    assert!(
        rejected.is_err(),
        "a quota_bucket row scoped to neither a principal nor a channel instance is meaningless (spec §4.4)"
    );
}

#[test]
fn seed_refuses_to_run_without_explicit_admin_credential() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_kubeclaw-store"))
        .args(["--database-url", "postgres://ignored/ignored", "seed"])
        .output()
        .expect("run kubeclaw-store binary");

    assert!(
        !output.status.success(),
        "seed must fail when no admin credential is supplied, got exit status {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--admin-username") && stderr.contains("--admin-password"),
        "clap must report both missing required admin-credential flags, got: {stderr}"
    );
}

#[tokio::test]
async fn seed_admin_creates_a_working_local_admin_and_is_not_silently_repeatable() {
    let (pool, _container) = test_pool().await;

    let principal = kubeclaw_store::seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .expect("seed_admin must succeed with an explicit credential");

    // the password is stored hashed, never in plaintext
    let stored_hash: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE id = $1"#)
            .bind(principal.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!stored_hash.contains("correct horse battery staple"));
    let parsed = argon2::password_hash::PasswordHash::new(&stored_hash)
        .expect("stored hash must be a valid argon2 hash string");
    assert!(
        argon2::Argon2::default()
            .verify_password(b"correct horse battery staple", &parsed)
            .is_ok(),
        "the stored hash must verify against the seeded password"
    );

    // resolve_principal finds the seeded admin under the 'local' provider
    let resolved = kubeclaw_store::resolve_principal(&pool, "local", "admin")
        .await
        .unwrap();
    assert_eq!(resolved, Some(principal));

    // the seeded admin actually holds admin:* -- an admin with zero grants
    // would satisfy "an admin account exists" while still being useless
    let grant_count: i64 = sqlx::query_scalar(
        r#"
        SELECT count(*) FROM role_permission rp
        JOIN role_binding rb ON rb.role_id = rp.role_id
        WHERE rb.subject_kind = 'user' AND rb.subject_id = $1
          AND rp.verb = 'admin' AND rp.resource = 'admin:*'
        "#,
    )
    .bind(principal.0.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grant_count, 1);

    // re-seeding the same username does not silently overwrite the existing admin
    let second = kubeclaw_store::seed_admin(&pool, "admin", "a different password").await;
    assert!(
        second.is_err(),
        "seeding an existing username must fail, not silently reset the password"
    );
}

#[tokio::test]
async fn seed_if_missing_fails_when_the_existing_user_is_not_an_admin() {
    use std::io::Write;
    use std::process::Stdio;

    let (url, _container) = test_database_url().await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to postgres");
    run_migrations(&pool).await.expect("run migrations");
    // a user that signed in before the hook ran: same name, no admin role
    sqlx::query(r#"INSERT INTO "user" (username, status) VALUES ('admin', 'active')"#)
        .execute(&pool)
        .await
        .unwrap();

    let seed = |username: &str| {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_kubeclaw-store"))
            .args(["--database-url", &url, "seed", "--admin-username", username])
            .args(["--admin-password-stdin", "--if-missing"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn kubeclaw-store");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"correct horse battery staple\n")
            .unwrap();
        child.wait_with_output().expect("wait for kubeclaw-store")
    };

    let refused = seed("admin");
    assert!(!refused.status.success(), "a non-admin 'admin' must fail");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("does not hold the admin role"),
        "the message must say why, got: {stderr}"
    );

    // a real admin seeded earlier: --if-missing stays a no-op success
    assert!(seed("root").status.success());
    let again = seed("root");
    assert!(again.status.success(), "an existing admin is not an error");
    assert!(String::from_utf8_lossy(&again.stdout).contains("already exists"));

    // a disabled admin is not a working admin
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE username = 'root'"#)
        .execute(&pool)
        .await
        .unwrap();
    let disabled = seed("root");
    assert!(!disabled.status.success(), "a disabled admin must fail");
    assert!(String::from_utf8_lossy(&disabled.stderr).contains("is disabled"));

    // an enabled admin without a local password still passes, with a warning
    sqlx::query(r#"UPDATE "user" SET status = 'active', password_hash = NULL WHERE username = 'root'"#)
        .execute(&pool)
        .await
        .unwrap();
    let nopw = seed("root");
    assert!(nopw.status.success());
    assert!(String::from_utf8_lossy(&nopw.stderr).contains("has no local password"));
}

#[test]
fn seed_rejects_both_password_flags_at_once() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_kubeclaw-store"))
        .args([
            "--database-url",
            "postgres://ignored/ignored",
            "seed",
            "--admin-username",
            "admin",
            "--admin-password",
            "correct horse battery staple",
            "--admin-password-stdin",
        ])
        .output()
        .expect("run kubeclaw-store binary");

    assert!(
        !output.status.success(),
        "seed must fail when both password flags are given, got exit status {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--admin-password") && stderr.contains("--admin-password-stdin"),
        "clap must report the conflicting password flags, got: {stderr}"
    );
}

#[tokio::test]
async fn seed_admin_password_stdin_seeds_a_working_admin_without_touching_argv() {
    use std::io::Write;
    use std::process::Stdio;

    let (url, _container) = test_database_url().await;

    // The binary itself owns running migrations against a fresh database;
    // here we only need a pool afterwards to inspect what it stored.
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to postgres");
    run_migrations(&pool).await.expect("run migrations");

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_kubeclaw-store"))
        .args([
            "--database-url",
            &url,
            "seed",
            "--admin-username",
            "admin",
            "--admin-password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kubeclaw-store");

    child
        .stdin
        .take()
        .expect("child stdin must be piped")
        .write_all(b"correct horse battery staple\n")
        .expect("write password to child stdin");

    let output = child
        .wait_with_output()
        .expect("wait for kubeclaw-store to exit");
    assert!(
        output.status.success(),
        "seed via --admin-password-stdin must succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // this is the assertion that proves the leak-free path is real: the
    // password piped over stdin actually made it into the stored hash,
    // never having appeared in this process's argv.
    let stored_hash: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'admin'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let parsed = argon2::password_hash::PasswordHash::new(&stored_hash)
        .expect("stored hash must be a valid argon2 hash string");
    assert!(
        argon2::Argon2::default()
            .verify_password(b"correct horse battery staple", &parsed)
            .is_ok(),
        "the stored hash must verify against the password piped via stdin"
    );
}

#[tokio::test]
async fn tool_manifest_requires_a_real_digest_and_rejects_every_floating_tag() {
    // 0003_registry.sql's supply-chain control: a registered tool image must
    // name a real `@sha256:` digest, so what a Job actually runs cannot be
    // swapped underneath a manifest by re-pushing a tag.
    //
    // Task 10 originally widened this CHECK, in a migration, to also accept
    // the `:e2e` suffix, because `seed-e2e-fixture` registers locally-built
    // digest-less images. That was the wrong trade: it put a permanent hole
    // in EVERY real install -- anything tagged `:e2e` bypasses the digest
    // requirement -- to spare a test fixture. The widening now lives in the
    // e2e harness (`relax_tool_image_check_for_local_images` in
    // e2e/tests/support/mod.rs), applied to the throwaway e2e database
    // alone, and the shipped constraint stays strict. This test is what
    // holds that line.
    let (pool, _container) = test_pool().await;

    // Positive control first: a genuine digest is accepted, so the
    // rejections below cannot pass merely because the table rejects
    // everything.
    let digest_ok = sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('http_get',
                   'ghcr.io/kubeclaw/http-get@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855',
                   'fetches a URL', '{}'::jsonb, 30)"#,
    )
    .execute(&pool)
    .await;
    assert!(
        digest_ok.is_ok(),
        "a digest-pinned image must be accepted: {digest_ok:?}"
    );

    for image in [
        "tool-http-get:e2e",
        "ghcr.io/kubeclaw/other:latest",
        "ghcr.io/kubeclaw/other",
    ] {
        let rejected = sqlx::query(
            r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
               VALUES ('other_tool', $1, 'no digest', '{}'::jsonb, 30)"#,
        )
        .bind(image)
        .execute(&pool)
        .await;
        assert!(
            rejected.is_err(),
            "a digest-less image must be rejected by the shipped constraint: {image:?}"
        );
    }
}

/// Architecture §4.2: the built-in anonymous principal must exist as a real
/// `user` row (so conversations/audit rows keep their foreign keys) and
/// hold ZERO grants (so "a conversation and zero tools" falls out of
/// ceiling RBAC with no special case in the turn loop).
#[tokio::test]
async fn the_anonymous_principal_exists_and_holds_no_grants() {
    let (pool, _c) = test_pool().await;

    let status: String = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(kubeclaw_store::ANONYMOUS_PRINCIPAL)
        .fetch_one(&pool)
        .await
        .expect("the anonymous principal must exist as a real user row");
    assert_eq!(status, "active");

    let grants: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1",
    )
    .bind(kubeclaw_store::ANONYMOUS_PRINCIPAL.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(grants, 0, "anonymous must ship with zero grants");

    // Positive control: a role bound to some OTHER user shows up in this
    // same count query, proving the zero above is really "no grants for
    // anonymous specifically", not "role_binding is unreadable / always
    // empty in this fixture".
    let other_user: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('grantee', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let role_id: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('some-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(other_user.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let other_grants: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1",
    )
    .bind(other_user.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        other_grants, 1,
        "the query itself must see real grants when they exist"
    );

    // Idempotency: re-running the migrations (already run once by
    // `test_pool` -- this simulates a second startup against the same
    // database) must not error or duplicate the row.
    run_migrations(&pool)
        .await
        .expect("re-running migrations must be a no-op, not an error");
    let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE id = $1"#)
        .bind(kubeclaw_store::ANONYMOUS_PRINCIPAL)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 1,
        "the anonymous row must not be duplicated by a re-run"
    );
}

/// Risk 17 (PROJECT-STATE.md #17), closed by migration 0018: a
/// well-formed-LOOKING image reference with a short or non-hex "digest"
/// passed the OLD `image LIKE '%@sha256:%'` substring check. Positive
/// control (a real 64-hex digest) first, so the rejections below cannot
/// pass merely because the tightened constraint rejects everything.
/// Mutation that must make this test fail: revert 0018's three
/// `ADD CONSTRAINT ... CHECK (image ~ ...)` back to
/// `CHECK (image LIKE '%@sha256:%')`.
#[tokio::test]
async fn migration_0018_rejects_a_short_or_non_hex_digest_that_the_old_substring_check_accepted() {
    let (pool, _container) = test_pool().await;

    let real_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    let ok = sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('real_digest_tool', $1, 'x', '{}'::jsonb, 30)"#,
    )
    .bind(format!("ghcr.io/kubeclaw/x@sha256:{real_digest}"))
    .execute(&pool)
    .await;
    assert!(ok.is_ok(), "a real 64-hex digest must be accepted: {ok:?}");

    for bad_image in [
        // 63 hex chars -- one short of a real digest, and exactly the shape
        // the old substring check could not distinguish from a real one.
        format!("ghcr.io/kubeclaw/x@sha256:{}", &real_digest[..63]),
        // Well-formed length, but contains a non-hex character.
        "ghcr.io/kubeclaw/x@sha256:g3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b85"
            .to_string(),
        // The exact case cited in accepted risk 17's own wording.
        "ghcr.io/kubeclaw/x@sha256:not-hex".to_string(),
    ] {
        let rejected = sqlx::query(
            r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
               VALUES ('bad_digest_tool', $1, 'x', '{}'::jsonb, 30)"#,
        )
        .bind(&bad_image)
        .execute(&pool)
        .await;
        assert!(
            rejected.is_err(),
            "a short/non-hex digest must now be rejected: {bad_image:?}"
        );
    }

    // capability_manifest and channel_manifest carry the identical
    // tightened CHECK -- cover both, not just tool_manifest. Positive
    // control on each table first (differing from the rejected insert only
    // in the image), so the rejection below cannot pass merely because the
    // table rejects every insert.
    let capability_ok = sqlx::query(
        r#"INSERT INTO capability_manifest (name, image, endpoint)
           VALUES ('good_capability', $1, 'https://example.com')"#,
    )
    .bind(format!("ghcr.io/x@sha256:{real_digest}"))
    .execute(&pool)
    .await;
    assert!(
        capability_ok.is_ok(),
        "a real 64-hex digest must be accepted by capability_manifest: {capability_ok:?}"
    );

    let capability_rejected = sqlx::query(
        r#"INSERT INTO capability_manifest (name, image, endpoint)
           VALUES ('bad_capability', 'ghcr.io/x@sha256:not-hex', 'https://example.com')"#,
    )
    .execute(&pool)
    .await;
    assert!(capability_rejected.is_err());

    let channel_ok = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('good_channel', $1, 'brokered', 'oidc_jwt')"#,
    )
    .bind(format!("ghcr.io/x@sha256:{real_digest}"))
    .execute(&pool)
    .await;
    assert!(
        channel_ok.is_ok(),
        "a real 64-hex digest must be accepted by channel_manifest: {channel_ok:?}"
    );

    let channel_rejected = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('bad_channel', 'ghcr.io/x@sha256:not-hex', 'brokered', 'oidc_jwt')"#,
    )
    .execute(&pool)
    .await;
    assert!(channel_rejected.is_err());
}

/// Migration 0018's DO block (risk 17 follow-up): an installation that
/// already holds a non-conforming row (the old substring check let it in)
/// must fail the upgrade with a named error, not crash-loop on an opaque
/// `ADD CONSTRAINT` violation or silently widen with `NOT VALID`. Runs
/// migrations 0001-0017 only (same `Migrator::migrations` filtering trick
/// `migration_0014_backfills_verified_identity_into_verification` already
/// uses), inserts a row the shipped 0003 substring CHECK accepts but the
/// tightened 0018 regex would not, then applies the remainder via a SECOND
/// filtered `Migrator` (`version <= 18`), not the crate's unfiltered
/// `run_migrations` -- so this test is pinned to exactly "0001-0017, then
/// 0018" and stays that way even once a future 0019+ migration exists on
/// disk, and asserts it fails and names the table, the row and the image.
/// Positive control: the identical flow with a conforming row applies 0018
/// successfully. Mutation that must make this test fail: delete 0018's
/// `DO $$ ... $$` pre-check block.
#[tokio::test]
async fn migration_0018_fails_closed_and_names_a_preexisting_nonconforming_row() {
    let (pool, _container) = test_pool_without_migrating().await;

    let mut up_to_0017 = sqlx::migrate!("./migrations");
    up_to_0017.migrations = up_to_0017
        .migrations
        .iter()
        .filter(|m| m.version <= 17)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0017
        .run(&pool)
        .await
        .expect("run migrations 0001-0017");

    // Accepted by 0003's loose `image LIKE '%@sha256:%'` substring check,
    // but not by 0018's tightened regex -- exactly the pre-existing row
    // shape 0018 must refuse to silently ignore.
    sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('kubeclaw-e2e-nonexistent-image:e2e', 'kubeclaw-e2e-nonexistent-image:e2e@sha256:not-hex', 'x', '{}'::jsonb, 30)"#,
    )
    .execute(&pool)
    .await
    .expect("insert pre-0018 non-conforming fixture (accepted by the old substring check)");

    // Apply the remaining migration (0018) through the SAME filtered-
    // `Migrator` trick used above for 0001-0017, filtered to <= 18 rather
    // than the crate's normal, unfiltered `run_migrations` -- so this test
    // stays pinned to exactly "0001-0017, then 0018" even once a future
    // 0019 (or later) migration exists on disk; the unfiltered path would
    // silently start applying that too. A migrator resolved to JUST
    // version 18 refuses to run at all -- sqlx validates that every
    // already-applied version is present in the resolved set, and 1-17
    // would be missing from a version-18-only list, hence <= 18 rather
    // than == 18.
    let mut up_to_0018 = sqlx::migrate!("./migrations");
    up_to_0018.migrations = up_to_0018
        .migrations
        .iter()
        .filter(|m| m.version <= 18)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    let result = up_to_0018.run(&pool).await;

    let err = result.expect_err(
        "migration 0018 must refuse to apply while a non-conforming row exists in tool_manifest",
    );
    let message = err.to_string();
    assert!(
        message.contains("tool_manifest"),
        "the error must name the offending table: {message}"
    );
    assert!(
        message.contains("kubeclaw-e2e-nonexistent-image:e2e"),
        "the error must name the offending row: {message}"
    );
    assert!(
        message.contains("kubeclaw-e2e-nonexistent-image:e2e@sha256:not-hex"),
        "the error must name the offending image: {message}"
    );

    // The constraint must not have been touched by the aborted migration --
    // still the old loose substring check, so a floating tag with no digest
    // at all is still (wrongly, but unchanged) accepted.
    let still_loose = sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('still-loose', 'ghcr.io/kubeclaw/x@sha256:not-hex-either', 'x', '{}'::jsonb, 30)"#,
    )
    .execute(&pool)
    .await;
    assert!(
        still_loose.is_ok(),
        "a failed 0018 must leave the OLD constraint in force, not a half-applied NEW one: {still_loose:?}"
    );

    // Positive control: the identical flow with a conforming row applies
    // 0018 successfully and the tightened constraint is now live.
    let (pool2, _container2) = test_pool_without_migrating().await;
    let mut up_to_0017_again = sqlx::migrate!("./migrations");
    up_to_0017_again.migrations = up_to_0017_again
        .migrations
        .iter()
        .filter(|m| m.version <= 17)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0017_again
        .run(&pool2)
        .await
        .expect("run migrations 0001-0017 (positive control)");
    sqlx::query(
        r#"INSERT INTO tool_manifest (name, image, description, args_json_schema, timeout_seconds)
           VALUES ('conforming-tool', 'ghcr.io/kubeclaw/x@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'x', '{}'::jsonb, 30)"#,
    )
    .execute(&pool2)
    .await
    .expect("insert a conforming pre-0018 fixture");
    let mut up_to_0018_control = sqlx::migrate!("./migrations");
    up_to_0018_control.migrations = up_to_0018_control
        .migrations
        .iter()
        .filter(|m| m.version <= 18)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0018_control
        .run(&pool2)
        .await
        .expect("0018 must apply cleanly when every existing row already conforms");
}

/// A3, the security property under test, exercised against a REAL
/// pre-existing non-conforming row (not just the end-state CHECK): using
/// the same filtered-`Migrator` partial-apply trick as
/// `migration_0018_fails_closed_and_names_a_preexisting_nonconforming_row`
/// above, this seeds a plaintext (non-hex-64) `credential_ref` row under
/// migrations 0001-0018 (which enforce no shape on it at all -- see
/// 0003_registry.sql), then applies 0019 and asserts the row survived with
/// `credential_ref` set to NULL, while a hashed row seeded alongside it is
/// untouched. Positive control (the hashed row) is asserted first, so the
/// nulling assertion below cannot pass merely because everything got
/// nulled. Mutation that must make this fail: change the migration's
/// UPDATE to a no-op (leave non-conforming credential_ref rows untouched
/// instead of nulling them) -- confirmed by hand: with the UPDATE removed,
/// `inst-plaintext`'s `credential_ref` stays `'not-a-hash-at-all'` instead
/// of becoming `NULL`, and this test's `assert_eq!` fails.
#[tokio::test]
async fn migration_0019_nulls_a_preexisting_plaintext_credential_and_keeps_a_hashed_one() {
    let (pool, _container) = test_pool_without_migrating().await;

    let mut up_to_0018 = sqlx::migrate!("./migrations");
    up_to_0018.migrations = up_to_0018
        .migrations
        .iter()
        .filter(|m| m.version <= 18)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0018
        .run(&pool)
        .await
        .expect("run migrations 0001-0018");

    let real_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('hashcred', $1, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/hashcred@sha256:{real_digest}"))
    .execute(&pool)
    .await
    .expect("insert channel_manifest (pre-0019)");

    // Pre-0019, credential_ref carries no shape CHECK at all (0003_registry.sql),
    // so both a hashed and a plaintext value insert cleanly here.
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ('inst-hashed', 'hashcred', '{}'::jsonb, $1)",
    )
    .bind(real_digest)
    .execute(&pool)
    .await
    .expect("insert pre-0019 hashed channel_instance");

    // A distinctive, grep-able stand-in for a live bearer secret -- never a
    // string that could plausibly appear in the migration's OWN literal
    // text (unlike, say, "not-a-hash-at-all"), so the assertion below
    // proves the value is absent from the log for the right reason.
    let live_plaintext_secret = "super-secret-live-bearer-credential-must-never-be-logged";
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ('inst-plaintext', 'hashcred', '{}'::jsonb, $1)",
    )
    .bind(live_plaintext_secret)
    .execute(&pool)
    .await
    .expect("insert pre-0019 plaintext channel_instance (accepted -- no CHECK exists yet)");

    // Fix round 1 (security): migration 0019's nulling loop must never
    // write the plaintext credential_ref into the Postgres server log.
    // sqlx relays every NOTICE through `tracing` at target
    // "sqlx::postgres::notice"; `install_notice_capture()` routes that into
    // this thread's `CAPTURED` buffer, so capturing for the duration of the
    // migration run and
    // asserting the secret is absent from it directly observes what would
    // otherwise land in the server log -- not just an inference from the
    // SQL text. Mutation that must make this fail: put `offender.credential_ref`
    // (or any bound variable carrying it) back into the `RAISE NOTICE`
    // format string.
    begin_capture();

    let mut up_to_0019 = sqlx::migrate!("./migrations");
    up_to_0019.migrations = up_to_0019
        .migrations
        .iter()
        .filter(|m| m.version <= 19)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0019.run(&pool).await.expect(
        "migration 0019 must apply cleanly, nulling the offending row rather than aborting",
    );

    let log = end_capture();
    assert!(
        !log.contains(live_plaintext_secret),
        "migration 0019's NOTICE must never contain the plaintext credential_ref -- it is a live \
         bearer secret, not safe to write to the Postgres server log; captured log: {log}"
    );

    // Positive control (fu-2, review follow-up): the assertion above only
    // proves the secret is ABSENT from `log`, which would pass just as
    // well if `ThreadLocalWriter` silently stopped capturing anything at all
    // (e.g. sqlx's NOTICE relay stopped reaching this subscriber, or the
    // subscriber's writer got swapped/dropped) -- an empty `log` contains
    // no secret either. This proves capture is actually live: the NOTICE's
    // own text and the offending row's id must BOTH be present. Mutation
    // that must make this fail: filter out target "sqlx::postgres::notice"
    // from the subscriber above (e.g. via an `EnvFilter`/`with_max_level`
    // that drops that target) -- the NOTICE would then never reach
    // the capture at all, `log` would be empty, the secret-absence assertion
    // above would keep passing vacuously, and this assertion would fail.
    assert!(
        log.contains("migration 0019") && log.contains("inst-plaintext"),
        "captured log must contain migration 0019's NOTICE text and the offending instance id \
         (inst-plaintext) -- an empty or unrelated log would make the secret-absence assertion \
         above pass vacuously; captured log: {log}"
    );

    // Positive control first: the hashed row must be untouched.
    let hashed_after: Option<String> =
        sqlx::query_scalar("SELECT credential_ref FROM channel_instance WHERE id = 'inst-hashed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        hashed_after,
        Some(real_digest.to_string()),
        "a conforming (hashed) credential_ref must survive migration 0019 unchanged"
    );

    // The security property: the plaintext row's credential_ref is nulled,
    // not left comparable in the clear.
    let plaintext_after: Option<String> = sqlx::query_scalar(
        "SELECT credential_ref FROM channel_instance WHERE id = 'inst-plaintext'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        plaintext_after, None,
        "a non-conforming (plaintext) credential_ref must be NULLED by migration 0019, never left \
         comparable in the clear"
    );
}

/// A3, the END STATE the migration leaves behind: the CHECK constraint
/// itself, on a fresh database with no pre-existing rows to null. A hashed
/// value is accepted, a raw plaintext secret is rejected outright by the
/// same constraint a pre-existing row would have been nulled to satisfy.
#[tokio::test]
async fn migration_0019_nulls_a_plaintext_credential_and_keeps_a_hashed_one() {
    let (pool, _container) = test_pool().await;

    let real_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    let hashed_ok = sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('hashcred', $1, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/hashcred@sha256:{real_digest}"))
    .execute(&pool)
    .await;
    assert!(hashed_ok.is_ok());

    let insert_hashed = sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ('inst-hashed', 'hashcred', '{}'::jsonb, $1)",
    )
    .bind(real_digest)
    .execute(&pool)
    .await;
    assert!(
        insert_hashed.is_ok(),
        "a 64-lowercase-hex credential_ref must be accepted: {insert_hashed:?}"
    );

    let insert_plaintext = sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ('inst-plaintext', 'hashcred', '{}'::jsonb, 'not-a-hash-at-all')",
    )
    .execute(&pool)
    .await;
    assert!(
        insert_plaintext.is_err(),
        "a plaintext (non-hex-64) credential_ref must be rejected by the post-0019 CHECK, the \
         same shape a pre-existing plaintext row would have been nulled to reach"
    );

    // A1, same migration: ceiling_role_id no longer exists at all.
    let ceiling_col_query = sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref, ceiling_role_id) \
         VALUES ('inst-old-shape', 'hashcred', '{}'::jsonb, $1, NULL)",
    )
    .bind(real_digest)
    .execute(&pool)
    .await;
    assert!(
        ceiling_col_query.is_err(),
        "ceiling_role_id must no longer exist as a column after migration 0019"
    );
}

/// B1/B2, the migration's own end state: a `channel_manifest` row inserted
/// BEFORE 0020 existed (with no `allowed_entries` column named at all, the
/// only shape possible pre-0020) is backfilled to an empty list by the
/// unconditional `ALTER TABLE ... DEFAULT '{}'`, not left NULL and not an
/// error. Positive control (asserted first, same reasoning as 0019's
/// hashed/plaintext pairing above): a row inserted AFTER 0020, carrying an
/// explicit `allowed_entries` list, reads that exact list back -- so the
/// pre-existing row's empty result below cannot pass merely because
/// `allowed_entries` reads back empty for every row regardless of what was
/// written. `NOT NULL` is exercised directly: a raw `UPDATE ... SET
/// allowed_entries = NULL` must be rejected by Postgres. Mutation that must
/// make this fail: drop `NOT NULL` from 0020, or change its `DEFAULT` to
/// something other than `'{}'`.
#[tokio::test]
async fn migration_0020_backfills_allowed_entries_to_empty_for_a_preexisting_row_and_keeps_not_null(
) {
    let (pool, _container) = test_pool_without_migrating().await;

    let mut up_to_0019 = sqlx::migrate!("./migrations");
    up_to_0019.migrations = up_to_0019
        .migrations
        .iter()
        .filter(|m| m.version <= 19)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0019
        .run(&pool)
        .await
        .expect("run migrations 0001-0019");

    let real_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    // Pre-0020, `allowed_entries` doesn't exist as a column at all -- this
    // INSERT is the only shape a pre-existing row could ever have had.
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('legacy-signal', $1, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/legacy-signal@sha256:{real_digest}"))
    .execute(&pool)
    .await
    .expect("insert channel_manifest (pre-0020)");

    let mut up_to_0020 = sqlx::migrate!("./migrations");
    up_to_0020.migrations = up_to_0020
        .migrations
        .iter()
        .filter(|m| m.version <= 20)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0020
        .run(&pool)
        .await
        .expect("migration 0020 must apply cleanly, backfilling the new column");

    // Positive control first: a row inserted AFTER 0020, with an explicit
    // allowed_entries list, reads that exact list back.
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('post-0020', $1, 'brokered', 'none', '{}'::jsonb, ARRAY['tunnel-echo', 'tool-http-get'])",
    )
    .bind(format!("ghcr.io/x/post-0020@sha256:{real_digest}"))
    .execute(&pool)
    .await
    .expect("insert channel_manifest with explicit allowed_entries (post-0020)");

    let explicit: Vec<String> =
        sqlx::query_scalar("SELECT allowed_entries FROM channel_manifest WHERE type = 'post-0020'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        explicit,
        vec!["tunnel-echo".to_string(), "tool-http-get".to_string()],
        "an explicit allowed_entries list must round-trip through a row written after 0020"
    );

    // The migration's own property: the pre-existing row backfills to an
    // empty list, not NULL.
    let backfilled: Vec<String> = sqlx::query_scalar(
        "SELECT allowed_entries FROM channel_manifest WHERE type = 'legacy-signal'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        backfilled,
        Vec::<String>::new(),
        "a pre-existing row must backfill allowed_entries to an empty list, not NULL"
    );

    // NOT NULL is enforced going forward, not just satisfied by the
    // DEFAULT: a later write cannot null the column out again.
    let null_update = sqlx::query(
        "UPDATE channel_manifest SET allowed_entries = NULL WHERE type = 'legacy-signal'",
    )
    .execute(&pool)
    .await;
    assert!(
        null_update.is_err(),
        "allowed_entries must be NOT NULL -- an UPDATE setting it to NULL must be rejected"
    );
}

/// Migration 0024 (risk 97 gap-closure, docs/specs/2026-10-01-v2-signed-
/// webhook.md): `verification` widens to accept `signed_webhook` too, and
/// the new `channel_manifest_verification_config_check` enforces
/// `verification_config` is present IFF `verification = 'signed_webhook'`
/// -- in both directions. Mutation that must make this test fail: drop
/// `channel_manifest_verification_config_check` (or replace it with a
/// one-directional check).
#[tokio::test]
async fn signed_webhook_verification_config_check_is_required_iff_the_scheme_is_signed_webhook() {
    let (pool, _container) = test_pool().await;
    let real_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    // Positive control: signed_webhook WITH a config is accepted.
    let ok = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification, verification_config)
           VALUES ('chan-signed-ok', $1, 'brokered', 'signed_webhook', '{"signature_header": "x-sig"}'::jsonb)"#,
    )
    .bind(format!("ghcr.io/kubeclaw/chan-signed-ok@sha256:{real_digest}"))
    .execute(&pool)
    .await;
    assert!(
        ok.is_ok(),
        "signed_webhook with a non-null verification_config must be accepted: {ok:?}"
    );

    // Negative: signed_webhook WITHOUT a config is rejected.
    let missing_config = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('chan-signed-missing-config', $1, 'brokered', 'signed_webhook')"#,
    )
    .bind(format!(
        "ghcr.io/kubeclaw/chan-signed-missing-config@sha256:{real_digest}"
    ))
    .execute(&pool)
    .await;
    assert!(
        missing_config.is_err(),
        "signed_webhook with no verification_config must violate channel_manifest_verification_config_check"
    );

    // Negative: a non-signed_webhook scheme WITH a config is rejected (the
    // CHECK's other direction -- config is forbidden everywhere else).
    let unwanted_config = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification, verification_config)
           VALUES ('chan-none-with-config', $1, 'brokered', 'none', '{"x": 1}'::jsonb)"#,
    )
    .bind(format!(
        "ghcr.io/kubeclaw/chan-none-with-config@sha256:{real_digest}"
    ))
    .execute(&pool)
    .await;
    assert!(
        unwanted_config.is_err(),
        "verification = 'none' with a non-null verification_config must violate channel_manifest_verification_config_check"
    );

    // Positive control, repeated for the ordinary schemes: `none` with NO
    // config still works exactly as before 0024.
    let none_ok = sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('chan-none-ok', $1, 'brokered', 'none')"#,
    )
    .bind(format!(
        "ghcr.io/kubeclaw/chan-none-ok@sha256:{real_digest}"
    ))
    .execute(&pool)
    .await;
    assert!(
        none_ok.is_ok(),
        "verification = 'none' with no verification_config must still be accepted: {none_ok:?}"
    );
}

/// Migration 0024, V20: `channel_instance_verification_credential_idx` is a
/// PARTIAL unique index -- it rejects a second row naming an
/// already-claimed `verification_credential`, but every row with a NULL
/// `verification_credential` is exempt (the ordinary, non-signed_webhook
/// case). Both checked directly against real Postgres, not just read off
/// the migration file. Mutation that must make this test fail: drop
/// `WHERE verification_credential IS NOT NULL` from the index (making it a
/// plain unique index), or drop the index entirely.
#[tokio::test]
async fn channel_instance_verification_credential_idx_rejects_duplicates_and_allows_many_nulls() {
    let (pool, _container) = test_pool().await;
    let real_digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('idx-chan', $1, 'brokered', 'none')"#,
    )
    .bind(format!("ghcr.io/kubeclaw/idx-chan@sha256:{real_digest}"))
    .execute(&pool)
    .await
    .expect("seed channel_manifest");

    // Positive control: many NULL verification_credential rows are all
    // allowed -- the partial index does not apply to them at all.
    for id in ["idx-null-1", "idx-null-2"] {
        sqlx::query(
            "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'idx-chan', '{}'::jsonb)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("a NULL verification_credential row must be allowed: {e:?}"));
    }

    // The property under test: a second instance naming the SAME
    // verification_credential is refused.
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, verification_credential) \
         VALUES ('idx-claimed-1', 'idx-chan', '{}'::jsonb, 'shared-secret')",
    )
    .execute(&pool)
    .await
    .expect("the first claim of a verification_credential must succeed");

    let dup = sqlx::query(
        "INSERT INTO channel_instance (id, type, config, verification_credential) \
         VALUES ('idx-claimed-2', 'idx-chan', '{}'::jsonb, 'shared-secret')",
    )
    .execute(&pool)
    .await;
    assert!(
        dup.is_err(),
        "a second instance naming an already-claimed verification_credential must violate the partial unique index"
    );
}

/// Migration 0025 (D9): every role that already grants ANY `tool:`/
/// `capability:` invoke gets `invoke llm:messages`, one NOTICE per seeded
/// role; a role with only `admin:users` (or only a `read`, or only a
/// `credential:` invoke) is NOT seeded. Mutation that must make this fail:
/// drop the `p.verb = 'invoke'` or the `LIKE` filter in the migration's DO block.
#[tokio::test]
async fn migration_0025_seeds_llm_messages_only_into_roles_with_a_tool_or_capability_invoke() {
    let (url, _container) = test_database_url().await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .unwrap();

    // Bring the schema to 0024 first so the roles below are "pre-existing".
    let mut up_to_0024 = sqlx::migrate!("./migrations");
    up_to_0024.migrations = up_to_0024
        .migrations
        .iter()
        .filter(|m| m.version <= 24)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0024
        .run(&pool)
        .await
        .expect("migrations through 0024");

    async fn role_with(pool: &PgPool, name: &str, verb: &str, resource: &str) -> uuid::Uuid {
        let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO role (name) VALUES ($1) RETURNING id")
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(verb)
            .bind(resource)
            .execute(pool)
            .await
            .unwrap();
        id
    }
    let r_tool = role_with(&pool, "r-tool", "invoke", "tool:echo").await;
    let r_cap = role_with(&pool, "r-cap", "invoke", "capability:rag").await;
    let r_wild = role_with(&pool, "r-wild", "invoke", "tool:*").await;
    let r_admin = role_with(&pool, "r-admin", "admin", "admin:users").await;
    let r_read = role_with(&pool, "r-read", "read", "tool:echo").await;
    let r_cred = role_with(&pool, "r-cred", "invoke", "credential:anthropic").await;
    // Already holds the grant: the seed's INSERT conflicts and inserts nothing,
    // so it must NOT claim (via NOTICE) to have granted it.
    let r_pre = role_with(&pool, "r-pre", "invoke", "tool:echo").await;
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'llm:messages')",
    )
    .bind(r_pre)
    .execute(&pool)
    .await
    .unwrap();

    begin_capture();
    run_migrations(&pool)
        .await
        .expect("migration 0025 applies on a populated database");
    let log = end_capture();

    let has_llm = |role: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM role_permission WHERE role_id = $1 \
                 AND verb = 'invoke' AND resource = 'llm:messages')",
            )
            .bind(role)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    for seeded in [r_tool, r_cap, r_wild] {
        assert!(
            has_llm(seeded).await,
            "a role with a tool:/capability: invoke must be seeded"
        );
    }
    assert!(has_llm(r_pre).await, "pre-existing grant is untouched");
    for not_seeded in [r_admin, r_read, r_cred] {
        assert!(
            !has_llm(not_seeded).await,
            "a role without a tool:/capability: invoke must NOT be seeded"
        );
    }
    // One NOTICE per seeded role (positive control: capture is live).
    for name in ["r-tool", "r-cap", "r-wild"] {
        assert!(
            log.contains(&format!("D9: granted invoke llm:messages to role {name}")),
            "missing NOTICE for {name}: {log}"
        );
    }
    for name in ["r-admin", "r-read", "r-cred", "r-pre"] {
        assert!(
            !log.contains(&format!("to role {name}")),
            "unexpected NOTICE for {name}: {log}"
        );
    }
    // The empty `unverified-ceiling` role (0023) stays empty. Guard: the role
    // row must exist, or the zero-permission assertion below is vacuous.
    let ceiling_role: i64 =
        sqlx::query_scalar("SELECT count(*) FROM role WHERE name = 'unverified-ceiling'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ceiling_role, 1, "unverified-ceiling role row must exist");
    let ceiling_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM role_permission rp JOIN role r ON r.id = rp.role_id WHERE r.name = 'unverified-ceiling'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ceiling_rows, 0);
}

/// Migration 0025: DB-level defence in depth for service principals.
#[tokio::test]
async fn migration_0025_service_principal_checks_and_triggers_refuse_human_auth_rows() {
    let (pool, _container) = test_pool().await;

    // Positive control: a well-formed service principal is accepted.
    let svc: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:rag', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .expect("a well-formed service principal must insert");
    let epoch: i32 = sqlx::query_scalar(r#"SELECT token_epoch FROM "user" WHERE id = $1"#)
        .bind(svc)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(epoch, 0, "token_epoch defaults to 0");

    // A service principal with a password hash violates user_service_no_password.
    let with_pw = sqlx::query(
        r#"INSERT INTO "user" (username, kind, password_hash) VALUES ('svc:pw', 'service', 'x')"#,
    )
    .execute(&pool)
    .await;
    let err = with_pw.expect_err("service principal with a password must be refused");
    assert!(
        err.to_string().contains("user_service_no_password"),
        "{err}"
    );
    // Malformed names violate user_service_name.
    for bad in ["svc:Bad-Name", "svc:", "nosvc"] {
        let r = sqlx::query(r#"INSERT INTO "user" (username, kind) VALUES ($1, 'service')"#)
            .bind(bad)
            .execute(&pool)
            .await;
        let err = r.expect_err(&format!("{bad:?} must be refused for kind=service"));
        assert!(
            err.to_string().contains("user_service_name"),
            "{bad:?}: {err}"
        );
    }
    // kind outside the enum is refused.
    assert!(
        sqlx::query(r#"INSERT INTO "user" (username, kind) VALUES ('x1', 'robot')"#)
            .execute(&pool)
            .await
            .is_err()
    );

    // identity / group_member triggers: refused for the service principal ...
    let human: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('hank') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let ident_svc = sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c', 's1', $1)",
    )
    .bind(svc)
    .execute(&pool)
    .await;
    let err = ident_svc.expect_err("identity row for a service principal must be refused");
    assert!(
        err.to_string()
            .contains("service principals cannot have identity rows"),
        "{err}"
    );
    // ... and accepted for a human (positive control).
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c', 's2', $1)")
        .bind(human)
        .execute(&pool)
        .await
        .expect("identity row for a human must still insert");

    let group: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('g1') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let gm_svc = sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group)
        .bind(svc)
        .execute(&pool)
        .await;
    let err = gm_svc.expect_err("group_member row for a service principal must be refused");
    assert!(
        err.to_string()
            .contains("service principals cannot have group_member rows"),
        "{err}"
    );
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group)
        .bind(human)
        .execute(&pool)
        .await
        .expect("group_member row for a human must still insert");
}

/// Migration 0025: `uses` defaults, `authz_audit.via` is nullable, and the
/// quota CHECK was widened to `llm_call` without losing the old kinds.
#[tokio::test]
async fn migration_0025_adds_uses_via_and_the_llm_call_quota_kind() {
    let (pool, _container) = test_pool().await;
    let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ('t1', $1, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(format!("ghcr.io/x/t1@sha256:{digest}"))
    .execute(&pool)
    .await
    .unwrap();
    let uses: serde_json::Value =
        sqlx::query_scalar("SELECT uses FROM tool_manifest WHERE name = 't1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(uses, serde_json::json!({"llm": false, "capabilities": []}));
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) \
         VALUES ('c1', $1, 'http://c1:8080/mcp', '{}', '{}')",
    )
    .bind(format!("ghcr.io/x/c1@sha256:{digest}"))
    .execute(&pool)
    .await
    .unwrap();
    let cuses: serde_json::Value =
        sqlx::query_scalar("SELECT uses FROM capability_manifest WHERE name = 'c1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cuses, serde_json::json!({"llm": false, "capabilities": []}));

    // via is nullable: an old-style audit insert (no `via`) still works.
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) VALUES (NULL, 'invoke', 'tool:x', 'deny', 'r')")
        .execute(&pool)
        .await
        .unwrap();
    let via: Option<String> = sqlx::query_scalar("SELECT via FROM authz_audit LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(via, None);

    // quota kinds: llm_call accepted (positive), an unknown kind still refused,
    // and a pre-existing kind (llm_turn) still accepted.
    let user: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('q') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    for kind in ["llm_call", "llm_turn"] {
        sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, $2, 1, 1, 0)")
            .bind(user)
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("kind {kind} must be accepted: {e}"));
    }
    assert!(sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'bogus', 1, 1, 0)")
        .bind(user)
        .execute(&pool)
        .await
        .is_err());
}

/// Migration 0025: `user.kind` is immutable; UPDATEs that move an existing
/// identity / group_member row onto a service principal are refused.
#[tokio::test]
async fn migration_0025_kind_is_immutable_and_updates_onto_a_service_principal_are_refused() {
    let (pool, _container) = test_pool().await;
    let svc: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:rag', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let human: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('hank') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();

    // kind immutable (both directions); positive control: status still updates.
    let e = sqlx::query(r#"UPDATE "user" SET kind = 'human' WHERE id = $1"#)
        .bind(svc)
        .execute(&pool)
        .await
        .expect_err("service -> human must be refused");
    assert!(e.to_string().contains("user.kind is immutable"), "{e}");
    let e = sqlx::query(r#"UPDATE "user" SET kind = 'service' WHERE id = $1"#)
        .bind(human)
        .execute(&pool)
        .await
        .expect_err("human -> service must be refused");
    assert!(e.to_string().contains("user.kind is immutable"), "{e}");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(human)
        .execute(&pool)
        .await
        .expect("positive control: updating status on the same row works");

    // UPDATE moving an existing identity row onto the service principal.
    let other: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('ivy') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ('channel:c', 's1', $1)")
        .bind(human)
        .execute(&pool)
        .await
        .unwrap();
    let e = sqlx::query("UPDATE identity SET user_id = $1 WHERE subject = 's1'")
        .bind(svc)
        .execute(&pool)
        .await
        .expect_err("moving an identity row onto a service principal must be refused");
    assert!(
        e.to_string()
            .contains("service principals cannot have identity rows"),
        "{e}"
    );
    sqlx::query("UPDATE identity SET user_id = $1 WHERE subject = 's1'")
        .bind(other)
        .execute(&pool)
        .await
        .expect("positive control: moving it onto another human works");

    let group: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('g1') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group)
        .bind(human)
        .execute(&pool)
        .await
        .unwrap();
    let e = sqlx::query("UPDATE group_member SET user_id = $1 WHERE user_id = $2")
        .bind(svc)
        .bind(human)
        .execute(&pool)
        .await
        .expect_err("moving a group_member row onto a service principal must be refused");
    assert!(
        e.to_string()
            .contains("service principals cannot have group_member rows"),
        "{e}"
    );
    sqlx::query("UPDATE group_member SET user_id = $1 WHERE user_id = $2")
        .bind(other)
        .bind(human)
        .execute(&pool)
        .await
        .expect("positive control: moving it onto another human works");
}

/// Migration 0028 (G4): the quota kind CHECK accepts `embedding_call` without losing a
/// kind, and EVERY existing service principal (and no human) gets one default
/// embedding_call bucket (60 / 60 per h); a tuned pre-existing bucket is untouched.
#[tokio::test]
async fn migration_0028_widens_the_quota_kind_and_backfills_service_buckets() {
    let (url, _container) = test_database_url().await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .unwrap();
    // Bring the schema to 0027 first so the principals below are "pre-existing".
    let mut up_to_0027 = sqlx::migrate!("./migrations");
    up_to_0027.migrations = up_to_0027
        .migrations
        .iter()
        .filter(|m| m.version <= 27)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    up_to_0027
        .run(&pool)
        .await
        .expect("migrations through 0027");

    let svc_a: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:a', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let svc_b: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:b', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let human: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('h') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    // The pre-0028 constraint refuses the new kind (positive control for the widening below).
    assert!(sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'embedding_call', 1, 1, 0)")
        .bind(human)
        .execute(&pool)
        .await
        .is_err());
    // Tune svc:b's llm_call bucket to prove buckets of other kinds are untouched.
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'llm_call', 3, 7, 0.5)")
        .bind(svc_b)
        .execute(&pool)
        .await
        .unwrap();

    run_migrations(&pool)
        .await
        .expect("migration 0028 applies on a populated database");

    let buckets = |p: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, f64, f64, f64)>(
                "SELECT kind, tokens::float8, capacity::float8, refill_per_second::float8 \
                 FROM quota_bucket WHERE principal = $1 ORDER BY kind",
            )
            .bind(p)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    for svc in [svc_a, svc_b] {
        let rows = buckets(svc).await;
        let emb: Vec<_> = rows.iter().filter(|r| r.0 == "embedding_call").collect();
        assert_eq!(
            emb.len(),
            1,
            "exactly one embedding_call bucket per service principal: {rows:?}"
        );
        assert_eq!((emb[0].1, emb[0].2), (60.0, 60.0));
        assert!((emb[0].3 - 60.0 / 3600.0).abs() < 1e-9);
    }
    let llm = buckets(svc_b)
        .await
        .into_iter()
        .find(|r| r.0 == "llm_call")
        .unwrap();
    assert_eq!(
        (llm.1, llm.2),
        (3.0, 7.0),
        "an existing bucket of another kind is untouched"
    );
    assert!(
        buckets(human).await.is_empty(),
        "a human gets no backfilled bucket"
    );
    // The widened CHECK: the new kind and the old kinds are accepted, an unknown kind refused.
    for kind in ["embedding_call", "llm_call", "llm_turn"] {
        sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, $2, 1, 1, 0)")
            .bind(human)
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("kind {kind} must be accepted: {e}"));
    }
    assert!(sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'bogus', 1, 1, 0)")
        .bind(human)
        .execute(&pool)
        .await
        .is_err());
}
// ---------- migration 0029 (G5b): background tasks ----------

async fn task_world(pool: &PgPool) -> (uuid::Uuid, uuid::Uuid) {
    let user: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('task-owner', 'active') RETURNING id"#,
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('t-type', $1, 'brokered', 'none', '{}'::jsonb)")
        .bind(format!("registry.example/c@sha256:{}", "0".repeat(64)))
        .execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ('chan-t', 't-type', '{}'::jsonb)",
    )
    .execute(pool)
    .await
    .unwrap();
    let conv: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('chan-t', 'c1') RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (user, conv)
}

async fn raw_task(
    pool: &PgPool,
    user: uuid::Uuid,
    conv: Option<uuid::Uuid>,
    capability: &str,
    external_id: &str,
    description: &str,
) -> Result<uuid::Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ('capability', $1, $2, $6, $3, 'chan-t', 'c1', $4, 't-1', $5, now() + interval '1 hour') \
         RETURNING id",
    )
    .bind(capability)
    .bind(external_id)
    .bind(user)
    .bind(conv)
    .bind(description)
    .bind(external_id.to_ascii_lowercase())
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn migration_0029_task_table_checks_unique_index_quota_kind_and_conversation_trigger() {
    let (pool, _g) = test_pool().await;
    let (user, conv) = task_world(&pool).await;

    // Positive control: a well-formed row is accepted.
    let ok = raw_task(&pool, user, Some(conv), "echo", "Scan-1", "d")
        .await
        .unwrap();

    // The external_id CHECK: the same charset as the Rust validator (a leading '.', a slash, a space,
    // 129 characters and non-ASCII are all refused).
    for bad in [
        ".",
        "..",
        ".x",
        "a/b",
        "a b",
        "é",
        &"a".repeat(129),
        "-x",
        "",
    ] {
        assert!(
            raw_task(&pool, user, Some(conv), "echo", bad, "d")
                .await
                .is_err(),
            "external_id {bad:?} must be refused by the table"
        );
    }
    assert!(
        raw_task(&pool, user, Some(conv), "echo", &"a".repeat(128), "d")
            .await
            .is_ok()
    );

    // Case-insensitive, per-capability permanent uniqueness (R3).
    assert!(
        raw_task(&pool, user, Some(conv), "echo", "scan-1", "d")
            .await
            .is_err(),
        "scan-1 collides with Scan-1 case-insensitively"
    );
    assert!(
        raw_task(&pool, user, Some(conv), "other", "scan-1", "d")
            .await
            .is_ok(),
        "positive control: the same id under another capability is a different task"
    );

    // description CHECK: 1..=200 characters, no control character.
    for bad in ["", &"x".repeat(201), "a\nb", "a\u{0}b"] {
        assert!(
            raw_task(
                &pool,
                user,
                Some(conv),
                "echo",
                &format!("d-{}", bad.len()),
                bad
            )
            .await
            .is_err(),
            "description {bad:?}"
        );
    }
    assert!(
        raw_task(&pool, user, Some(conv), "echo", "d-ok", &"é".repeat(200))
            .await
            .is_ok(),
        "200 multi-byte characters are within the limit"
    );

    // Shape CHECKs: a running row has no ended_at; a cancelled row must name who cancelled it;
    // delivery_status 'none' exactly for running/cancelled; deadline within 7 days.
    assert!(
        sqlx::query("UPDATE task SET ended_at = now() WHERE id = $1")
            .bind(ok)
            .execute(&pool)
            .await
            .is_err(),
        "running + ended_at"
    );
    assert!(
        sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now() WHERE id = $1")
            .bind(ok)
            .execute(&pool)
            .await
            .is_err(),
        "cancelled without cancelled_by"
    );
    assert!(
        sqlx::query("UPDATE task SET status = 'completed', ended_at = now() WHERE id = $1")
            .bind(ok)
            .execute(&pool)
            .await
            .is_err(),
        "completed without result / delivery pending"
    );
    assert!(
        sqlx::query("UPDATE task SET deadline_at = created_at + interval '8 days' WHERE id = $1")
            .bind(ok)
            .execute(&pool)
            .await
            .is_err(),
        "deadline beyond 7 days"
    );

    // The FK action on conversation_id needs a NON-partial index (review C1).
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'task_conversation_running_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!def.contains("WHERE"), "{def}");

    // The quota kind: task_create accepted, an unknown kind still refused, the old kinds intact.
    for kind in [
        "llm_turn",
        "tool_invocation",
        "schedule_create",
        "schedule_fire",
        "llm_call",
        "embedding_call",
        "task_create",
    ] {
        let r = sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, $2, 1, 1, 0)")
            .bind(user).bind(kind).execute(&pool).await;
        assert!(r.is_ok(), "{kind}: {r:?}");
        sqlx::query("DELETE FROM quota_bucket WHERE principal = $1 AND kind = $2")
            .bind(user)
            .bind(kind)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert!(sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'bogus', 1, 1, 0)")
        .bind(user).execute(&pool).await.is_err());

    // The conversation trigger (R6): deleting a conversation cancels ITS running tasks only.
    let conv2: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('chan-t', 'c2') RETURNING id",
    ).fetch_one(&pool).await.unwrap();
    let doomed = raw_task(&pool, user, Some(conv), "echo", "doomed", "d")
        .await
        .unwrap();
    let survivor = raw_task(&pool, user, Some(conv2), "echo", "survivor", "d")
        .await
        .unwrap();
    // A finished task of the doomed conversation must stay as it is.
    let finished = raw_task(&pool, user, Some(conv), "echo", "finished", "d")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE task SET status = 'completed', ended_at = now(), delivery_status = 'delivered', \
                 result_is_error = false, result_preview = 'p' WHERE id = $1",
    )
    .bind(finished)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();
    let state = |id: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>, Option<uuid::Uuid>)>(
                "SELECT status, cancelled_by, conversation_id FROM task WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let d = state(doomed).await;
    assert_eq!(
        (d.0.as_str(), d.1.as_deref(), d.2),
        ("cancelled", Some("system:conversation_deleted"), None)
    );
    let s = state(survivor).await;
    assert_eq!(
        (s.0.as_str(), s.1.as_deref(), s.2),
        ("running", None, Some(conv2))
    );
    assert_eq!(
        state(finished).await.0,
        "completed",
        "a finished task is not rewritten"
    );
    // R9: the trigger audits the system cancellation (principal NULL = the coordinator), for the cancelled task only.
    let audited = |id: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task cancelled by system: conversation_deleted'")
                .bind(format!("task:{id}")).fetch_one(&pool).await.unwrap()
        }
    };
    assert_eq!((audited(doomed).await, audited(finished).await), (1, 0));

    // A channel-instance delete cascades to its conversations and so cancels the rest.
    sqlx::query("DELETE FROM channel_instance WHERE id = 'chan-t'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(state(survivor).await.0, "cancelled");
}
// ---------- migration 0030 (G5c): background registry tool Jobs ----------

/// A raw `source = 'job'` row. The key shape is the caller's to get right or wrong.
async fn raw_job(
    pool: &PgPool,
    user: uuid::Uuid,
    conv: Option<uuid::Uuid>,
    tool: &str,
    id: uuid::Uuid,
    external_id: &str,
) -> Result<uuid::Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'job', $2, $3, lower($3), $4, 'chan-t', 'c1', $5, 't-1', 'background tool x', \
         now() + interval '1 hour') RETURNING id",
    )
    .bind(id)
    .bind(tool)
    .bind(external_id)
    .bind(user)
    .bind(conv)
    .fetch_one(pool)
    .await
}

async fn job_ok(
    pool: &PgPool,
    user: uuid::Uuid,
    conv: Option<uuid::Uuid>,
    tool: &str,
) -> uuid::Uuid {
    let id = uuid::Uuid::new_v4();
    raw_job(pool, user, conv, tool, id, &format!("job:{id}"))
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0030_swaps_the_unique_index_and_guards_the_job_key_shape() {
    let (pool, _g) = test_pool().await;
    let (user, conv) = task_world(&pool).await;

    // The index swap: the 0029 index is gone, the source-qualified one exists.
    let defs: Vec<(String, String)> =
        sqlx::query_as("SELECT indexname, indexdef FROM pg_indexes WHERE tablename = 'task'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(!defs
        .iter()
        .any(|(n, _)| n == "task_capability_external_id_idx"));
    let new_idx = defs
        .iter()
        .find(|(n, _)| n == "task_source_capability_external_id_idx")
        .expect("the source-qualified unique index");
    assert!(
        new_idx.1.contains("UNIQUE") && new_idx.1.contains("(source, capability, external_key)"),
        "{}",
        new_idx.1
    );

    // A job row must carry the job:<id> key; any other key is refused (positive control: the right one is accepted).
    let id = uuid::Uuid::new_v4();
    assert!(
        raw_job(&pool, user, Some(conv), "slow", id, &format!("job:{id}"))
            .await
            .is_ok()
    );
    let other = uuid::Uuid::new_v4();
    for bad in [
        "scan-1",
        &format!("job:{id}"),
        "job:",
        &format!("JOB:{other}x"),
        "",
    ] {
        assert!(
            raw_job(&pool, user, Some(conv), "slow", other, bad)
                .await
                .is_err(),
            "job external_id {bad:?} must be refused by task_job_key_shape"
        );
    }
    // The uppercase form of the right key is refused: the id is lowercase hex and the CHECK compares exactly.
    let up = uuid::Uuid::new_v4();
    assert!(
        raw_job(&pool, user, Some(conv), "slow", up, &format!("JOB:{up}"))
            .await
            .is_err(),
        "external_id must equal 'job:' || id exactly (the id is lowercase hex)"
    );

    // A NEW capability row may not use the reserved prefix (any case: the key is lowercased by the application).
    for bad in ["job:x", "JOB:x", "Job:abc"] {
        assert!(
            raw_task(&pool, user, Some(conv), "echo", bad, "d")
                .await
                .is_err(),
            "{bad}"
        );
    }
    for ok in ["jobs:x", "job-1", "xjob:1", "jo:b"] {
        assert!(
            raw_task(&pool, user, Some(conv), "echo", ok, "d")
                .await
                .is_ok(),
            "{ok}"
        );
    }
    // NOT VALID (SD12): an upgrade never fails on a legacy row; new rows are still checked.
    let validated: bool = sqlx::query_scalar(
        "SELECT convalidated FROM pg_constraint WHERE conname = 'task_capability_key_not_reserved'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !validated,
        "task_capability_key_not_reserved must be NOT VALID"
    );
}

#[tokio::test]
async fn migration_0030_the_key_space_is_qualified_by_source() {
    // Scratch DB: drop the NOT VALID guard so a capability row can hold a `job:` key (the situation a legacy row
    // would be in), then prove the unique index keeps the two sources apart and still conflicts within one source.
    let (pool, _g) = test_pool().await;
    let (user, conv) = task_world(&pool).await;
    sqlx::query("ALTER TABLE task DROP CONSTRAINT task_capability_key_not_reserved")
        .execute(&pool)
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4();
    let key = format!("job:{id}");
    assert!(
        raw_task(&pool, user, Some(conv), "slow", &key, "d")
            .await
            .is_ok(),
        "a capability row with that key"
    );
    assert!(
        raw_job(&pool, user, Some(conv), "slow", id, &key)
            .await
            .is_ok(),
        "the SAME (capability, key) under source='job' is a different row"
    );
    assert!(
        raw_task(&pool, user, Some(conv), "slow", &key, "d")
            .await
            .is_err(),
        "positive control: a second capability row with that key conflicts"
    );
}

#[tokio::test]
async fn migration_0030_reaper_column_shape_and_the_tool_manifest_declaration() {
    let (pool, _g) = test_pool().await;
    let (user, conv) = task_world(&pool).await;
    let job = job_ok(&pool, user, Some(conv), "slow").await;
    let cap = raw_task(&pool, user, Some(conv), "echo", "c-1", "d")
        .await
        .unwrap();

    // job_reaped_at only on a non-running JOB row.
    assert!(
        sqlx::query("UPDATE task SET job_reaped_at = now() WHERE id = $1")
            .bind(job)
            .execute(&pool)
            .await
            .is_err(),
        "a running job row cannot be reaped"
    );
    assert!(
        sqlx::query("UPDATE task SET job_reaped_at = now() WHERE id = $1")
            .bind(cap)
            .execute(&pool)
            .await
            .is_err(),
        "a capability row never has job_reaped_at"
    );
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:t', cancel_reason = 't' WHERE id = $1")
        .bind(job).execute(&pool).await.unwrap();
    assert!(
        sqlx::query("UPDATE task SET job_reaped_at = now() WHERE id = $1")
            .bind(job)
            .execute(&pool)
            .await
            .is_ok(),
        "positive control: a cancelled job row can be marked reaped"
    );

    // tool_manifest.background_deadline_seconds: 1..=604800 or NULL.
    let ins = |name: &'static str, v: Option<i32>| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, \
                 timeout_seconds, needs_workspace, background_deadline_seconds) \
                 VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3)",
            )
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(v)
            .execute(&pool)
            .await
        }
    };
    assert!(ins("bg_zero", Some(0)).await.is_err());
    assert!(ins("bg_over", Some(604_801)).await.is_err());
    assert!(ins("bg_neg", Some(-1)).await.is_err());
    assert!(ins("bg_one", Some(1)).await.is_ok());
    assert!(ins("bg_max", Some(604_800)).await.is_ok());
    assert!(ins("bg_null", None).await.is_ok());
}

#[tokio::test]
async fn migration_0054_scratch_mib_is_1_to_65536_or_null() {
    let (pool, _g) = test_pool().await;
    let ins = |name: &'static str, v: Option<i32>| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, \
                 timeout_seconds, needs_workspace, scratch_mib) \
                 VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3)",
            )
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(v)
            .execute(&pool)
            .await
        }
    };
    assert!(ins("sc_zero", Some(0)).await.is_err());
    assert!(ins("sc_over", Some(65_537)).await.is_err());
    assert!(ins("sc_neg", Some(-1)).await.is_err());
    assert!(ins("sc_one", Some(1)).await.is_ok());
    assert!(ins("sc_max", Some(65_536)).await.is_ok());
    assert!(ins("sc_null", None).await.is_ok(), "NULL = the default");
}

#[tokio::test]
async fn migration_0055_run_as_is_both_or_neither_in_range_and_shm_mib_is_1_to_65536_or_null() {
    let (pool, _g) = test_pool().await;
    let ins = |name: &'static str, uid: Option<i32>, gid: Option<i32>, shm: Option<i32>| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, \
                 timeout_seconds, needs_workspace, run_as_uid, run_as_gid, shm_mib) \
                 VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3, $4, $5)",
            )
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(uid)
            .bind(gid)
            .bind(shm)
            .execute(&pool)
            .await
        }
    };
    // run_as: both or neither, each 1..=2147483647.
    assert!(ins("ra_uid_only", Some(1000), None, None).await.is_err(), "a uid without a gid");
    assert!(ins("ra_gid_only", None, Some(1000), None).await.is_err(), "a gid without a uid");
    assert!(ins("ra_uid_zero", Some(0), Some(1000), None).await.is_err());
    assert!(ins("ra_gid_zero", Some(1000), Some(0), None).await.is_err());
    assert!(ins("ra_neg", Some(-1), Some(1000), None).await.is_err());
    assert!(ins("ra_min", Some(1), Some(1), None).await.is_ok());
    assert!(ins("ra_max", Some(2_147_483_647), Some(2_147_483_647), None).await.is_ok());
    assert!(ins("ra_none", None, None, None).await.is_ok(), "NULL = 65532:65532");
    // shm_mib: 1..=65536 or NULL.
    assert!(ins("shm_zero", None, None, Some(0)).await.is_err());
    assert!(ins("shm_over", None, None, Some(65_537)).await.is_err());
    assert!(ins("shm_neg", None, None, Some(-1)).await.is_err());
    assert!(ins("shm_one", None, None, Some(1)).await.is_ok());
    assert!(ins("shm_max", None, None, Some(65_536)).await.is_ok());
    assert!(ins("shm_both", Some(1000), Some(1000), Some(128)).await.is_ok(), "the three columns are independent");
}

#[tokio::test]
async fn migration_0030_partial_indexes_serve_the_reaper_and_the_cap_count_on_a_big_table() {
    let (pool, _g) = test_pool().await;
    let (user, _conv) = task_world(&pool).await;
    // The table never shrinks: 10 000 terminal CAPABILITY rows must not force a scan.
    sqlx::query(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, status, ended_at, \
         delivery_status, result_is_error, result_preview) \
         SELECT 'capability', 'echo', 'k' || g, 'k' || g, $1, 'chan-t', 'c1', NULL, 't', 'd', \
                now() + interval '1 hour', 'completed', now(), 'delivered', false, 'p' \
         FROM generate_series(1, 10000) g",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE task").execute(&pool).await.unwrap();
    let mut c = pool.acquire().await.unwrap();
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut *c)
        .await
        .unwrap();
    let reap: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT id FROM task WHERE source = 'job' AND job_reaped_at IS NULL AND status <> 'running' \
         ORDER BY ended_at LIMIT 50",
    )
    .fetch_all(&mut *c)
    .await
    .unwrap();
    assert!(
        reap.join("\n").contains("task_job_reap_idx"),
        "reaper plan: {reap:?}"
    );
    let cap: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT count(*) FROM task WHERE source = 'job' AND status = 'running'",
    )
    .fetch_all(&mut *c)
    .await
    .unwrap();
    assert!(
        cap.join("\n").contains("task_job_running_idx"),
        "cap-count plan: {cap:?}"
    );
}

#[tokio::test]
async fn migration_0030_the_conversation_trigger_audits_the_row_s_source_label() {
    let (pool, _g) = test_pool().await;
    let (user, conv) = task_world(&pool).await;
    let job = job_ok(&pool, user, Some(conv), "slow").await;
    let cap = raw_task(&pool, user, Some(conv), "echo", "c-1", "d")
        .await
        .unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();
    let via = |id: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT via FROM authz_audit WHERE resource = $1 AND reason LIKE 'task cancelled by system%'",
            )
            .bind(format!("task:{id}"))
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(via(job).await.as_deref(), Some("tool:slow"));
    assert_eq!(
        via(cap).await.as_deref(),
        Some("capability:echo"),
        "positive control: capability rows keep their label"
    );
}

// ---------- migration 0061: task progress notes and output spill ----------

#[tokio::test]
async fn migration_0061_reporting_needs_a_background_deadline_and_the_task_output_columns_are_shaped() {
    let (pool, _g) = test_pool().await;
    let ins = |name: &'static str, deadline: Option<i32>, reporting: bool| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, \
                 timeout_seconds, needs_workspace, background_deadline_seconds, background_reporting) \
                 VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3, $4)",
            )
            .bind(name)
            .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
            .bind(deadline)
            .bind(reporting)
            .execute(&pool)
            .await
        }
    };
    assert!(ins("rep_no_deadline", None, true).await.is_err(), "reporting without background is refused");
    assert!(ins("rep_ok", Some(60), true).await.is_ok());
    assert!(ins("rep_off", Some(60), false).await.is_ok());
    assert!(ins("plain", None, false).await.is_ok(), "positive control: a plain tool");
    let default: bool = sqlx::query_scalar("SELECT background_reporting FROM tool_manifest WHERE name = 'plain'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!default, "NOT NULL DEFAULT false");

    let (user, conv) = task_world(&pool).await;
    let cap = raw_task(&pool, user, Some(conv), "echo", "cap-1", "d").await.unwrap();
    let job = job_ok(&pool, user, Some(conv), "rep_ok").await;
    let sha = "a".repeat(64);
    let exec = |sql: &'static str, id: uuid::Uuid, sha: Option<String>, n: i64| {
        let pool = pool.clone();
        async move { sqlx::query(sql).bind(id).bind(sha).bind(n).execute(&pool).await }
    };
    // output_staged: 0..=64 MiB, job rows only
    assert!(exec("UPDATE task SET output_staged = $3 WHERE id = $1", job, None, 5).await.is_ok());
    assert!(exec("UPDATE task SET output_staged = $3 WHERE id = $1", job, None, -1).await.is_err());
    assert!(exec("UPDATE task SET output_staged = $3 WHERE id = $1", job, None, 67_108_865).await.is_err());
    assert!(exec("UPDATE task SET output_staged = $3 WHERE id = $1", job, None, 67_108_864).await.is_ok());
    assert!(exec("UPDATE task SET output_staged = $3 WHERE id = $1", cap, None, 1).await.is_err(), "a capability row cannot stage");
    // output_sha256 and output_size: both or neither, a 64 hex digest, 1..=64 MiB
    assert!(exec("UPDATE task SET output_sha256 = $2 WHERE id = $1", job, Some(sha.clone()), 0).await.is_err(), "sha without size");
    assert!(exec("UPDATE task SET output_size = $3 WHERE id = $1", job, None, 10).await.is_err(), "size without sha");
    assert!(exec("UPDATE task SET output_sha256 = $2, output_size = $3 WHERE id = $1", job, Some("XYZ".into()), 10).await.is_err());
    assert!(exec("UPDATE task SET output_sha256 = $2, output_size = $3 WHERE id = $1", job, Some(sha.clone()), 0).await.is_err());
    assert!(exec("UPDATE task SET output_sha256 = $2, output_size = $3 WHERE id = $1", job, Some(sha.clone()), 67_108_865).await.is_err());
    assert!(exec("UPDATE task SET output_sha256 = $2, output_size = $3 WHERE id = $1", cap, Some(sha.clone()), 10).await.is_err(), "capability row");
    assert!(exec("UPDATE task SET output_sha256 = $2, output_size = $3 WHERE id = $1", job, Some(sha.clone()), 10).await.is_ok());
    // task_output_chunk: seq >= 0, 1..=4 MiB, primary key (task_id, seq), cascade with the task
    let chunk = |seq: i64, bytes: Vec<u8>| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO task_output_chunk (task_id, seq, bytes) VALUES ($1, $2, $3)")
                .bind(job)
                .bind(seq)
                .bind(bytes)
                .execute(&pool)
                .await
        }
    };
    assert!(chunk(0, vec![b'x'; 10]).await.is_ok());
    assert!(chunk(0, vec![b'x'; 10]).await.is_err(), "(task_id, seq) is the primary key");
    assert!(chunk(-1, vec![b'x']).await.is_err());
    assert!(chunk(10, Vec::new()).await.is_err(), "empty chunk");
    assert!(chunk(10, vec![b'x'; 4_194_305]).await.is_err(), "over 4 MiB");
    assert!(chunk(10, vec![b'x'; 4_194_304]).await.is_ok(), "exactly 4 MiB");
    sqlx::query("DELETE FROM task WHERE id = $1").bind(job).execute(&pool).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM task_output_chunk").fetch_one(&pool).await.unwrap();
    assert_eq!(left, 0, "ON DELETE CASCADE");
    // the two partial indexes exist
    let idx: Vec<String> = sqlx::query_scalar("SELECT indexname FROM pg_indexes WHERE tablename = 'task' ORDER BY indexname")
        .fetch_all(&pool)
        .await
        .unwrap();
    for want in ["task_output_cleanup_idx", "task_output_sha256_idx"] {
        assert!(idx.iter().any(|i| i == want), "{want} in {idx:?}");
    }
}

// ---------- migration 0031 (G6a): workload identity ----------

async fn raw_capability(
    pool: &PgPool,
    name: &str,
    ns: Option<&str>,
    sa: Option<&str>,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, workload_namespace, workload_service_account) \
         VALUES ($1, $2, 'http://x.acme.svc.cluster.local:8080/mcp', '{}', '{}', $3, $4)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(ns)
    .bind(sa)
    .execute(pool)
    .await
}

fn violated(e: &sqlx::Error) -> Option<String> {
    e.as_database_error()
        .and_then(|d| d.constraint())
        .map(str::to_string)
}

#[tokio::test]
async fn migration_0031_adds_workload_columns_checks_and_a_partial_unique_index() {
    let (pool, _c) = test_pool().await;
    // Legacy shape: both NULL, any number of rows (the unique index is partial).
    raw_capability(&pool, "legacy_a", None, None).await.unwrap();
    raw_capability(&pool, "legacy_b", None, None).await.unwrap();
    // Positive control: a valid pair.
    raw_capability(&pool, "ok_one", Some("acme-docs"), Some("docs-index"))
        .await
        .unwrap();
    // Both-or-neither.
    for (ns, sa) in [(Some("ns"), None), (None, Some("sa"))] {
        let e = raw_capability(&pool, "half", ns, sa).await.unwrap_err();
        assert_eq!(
            violated(&e).as_deref(),
            Some("capability_workload_both_or_neither"),
            "{e}"
        );
    }
    // Shapes (the same rules as the JSON schema).
    let long_ns = "a".repeat(64);
    let long_sa = "a".repeat(254);
    for (ns, sa, want) in [
        ("Bad", "sa", "capability_workload_namespace_shape"),
        ("-ns", "sa", "capability_workload_namespace_shape"),
        ("a.b", "sa", "capability_workload_namespace_shape"),
        (
            long_ns.as_str(),
            "sa",
            "capability_workload_namespace_shape",
        ),
        ("ns", "a/b", "capability_workload_sa_shape"),
        ("ns", "a..b", "capability_workload_sa_shape"),
        ("ns", "-a", "capability_workload_sa_shape"),
        ("ns", long_sa.as_str(), "capability_workload_sa_shape"),
    ] {
        let e = raw_capability(&pool, "shape", Some(ns), Some(sa))
            .await
            .unwrap_err();
        assert_eq!(violated(&e).as_deref(), Some(want), "{ns:?}/{sa:?}: {e}");
    }
    let (n63, s253) = ("a".repeat(63), "a".repeat(253));
    raw_capability(&pool, "boundary", Some(n63.as_str()), Some(s253.as_str()))
        .await
        .unwrap();
    // The unique index is the race-safe one-capability-per-pair rule.
    let e = raw_capability(&pool, "ok_two", Some("acme-docs"), Some("docs-index"))
        .await
        .unwrap_err();
    assert_eq!(
        violated(&e).as_deref(),
        Some("capability_manifest_workload_idx"),
        "{e}"
    );
    // Positive control: same namespace, different ServiceAccount is a different pair.
    raw_capability(&pool, "ok_three", Some("acme-docs"), Some("other"))
        .await
        .unwrap();
}

/// Migration 0033 (G7): the `adapter_attested` scheme, the protected-by-seed `attested-ceiling` role (EMPTY), the two identity
/// columns and the `link_code` table.
#[tokio::test]
async fn migration_0033_seeds_attested_ceiling_empty_accepts_the_scheme_and_adds_identity_and_link_code_shapes(
) {
    let (pool, _container) = test_pool().await;

    // Role seeded, and EMPTY (guard first: the zero-permission assertion is vacuous without the row).
    let role: i64 = sqlx::query_scalar("SELECT count(*) FROM role WHERE name = 'attested-ceiling'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(role, 1, "attested-ceiling role row must exist");
    let perms: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM role_permission rp JOIN role r ON r.id = rp.role_id WHERE r.name = 'attested-ceiling'",
    ).fetch_one(&pool).await.unwrap();
    assert_eq!(
        perms, 0,
        "attested-ceiling must start exactly as restricted as none"
    );
    // The sibling cap is untouched (positive control: both roles exist, only the new one was added).
    let sibling: i64 =
        sqlx::query_scalar("SELECT count(*) FROM role WHERE name = 'unverified-ceiling'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sibling, 1);

    // CHECK accepts the new value and still refuses an invented one.
    let insert = |scheme: &'static str, ty: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
                 VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
            )
            .bind(ty)
            .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
            .bind(scheme)
            .execute(&pool)
            .await
        }
    };
    insert("adapter_attested", "device-type")
        .await
        .expect("adapter_attested must be accepted");
    let err = insert("telepathy", "bad-type")
        .await
        .expect_err("an invented scheme must be refused");
    assert!(
        err.to_string()
            .contains("channel_manifest_verification_check"),
        "{err}"
    );
    // adapter_attested carries no verification_config (the 0024 pairing CHECK is unchanged).
    let with_cfg = sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ('device-cfg', $1, 'brokered', 'adapter_attested', '{}'::jsonb, '{\"x\":1}'::jsonb)",
    )
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(&pool).await;
    assert!(
        with_cfg.is_err(),
        "verification_config is only for signed_webhook"
    );

    // identity columns: legacy rows are NULL / false; the CHECK confines needs_relink to channel providers.
    let user: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('g7-user') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('channel:dev', 'aci-1', $1)",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let (fp, nr): (Option<String>, bool) =
        sqlx::query_as("SELECT fingerprint, needs_relink FROM identity WHERE provider='channel:dev' AND subject='aci-1'")
            .fetch_one(&pool).await.unwrap();
    assert_eq!((fp, nr), (None, false));
    sqlx::query(
        "UPDATE identity SET needs_relink = true WHERE provider='channel:dev' AND subject='aci-1'",
    )
    .execute(&pool)
    .await
    .expect("a channel identity may be flagged");
    sqlx::query(
        "INSERT INTO identity (provider, subject, user_id) VALUES ('oidc:iss', 'sub-1', $1)",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let flag_oidc =
        sqlx::query("UPDATE identity SET needs_relink = true WHERE provider='oidc:iss'")
            .execute(&pool)
            .await;
    assert!(flag_oidc
        .expect_err("an OIDC row can never be needs_relink")
        .to_string()
        .contains("identity_needs_relink_channel_only"));

    // link_code: one live row per (instance, hash); a USED row with the same hash does not block a new one.
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('dev', 'device-type', '{}'::jsonb, NULL)")
        .execute(&pool).await.unwrap();
    let ins = |used: bool| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO link_code (instance_id, target_native_identity, requester_user_id, requested_via, code_hash, expires_at, used_at) \
                 VALUES ('dev', 'aci-1', $1, 'web-e2e', '\\x0102'::bytea, now() + interval '10 minutes', CASE WHEN $2 THEN now() END)",
            ).bind(user).bind(used).execute(&pool).await
        }
    };
    ins(false).await.expect("first live code");
    assert!(
        ins(false).await.is_err(),
        "a second LIVE row with the same (instance, hash) must violate link_code_live_hash_idx"
    );
    ins(true).await.expect(
        "a used row with the same hash is allowed (positive control for the partial index)",
    );
}

#[tokio::test]
async fn migration_0044_indexes_serve_the_conversation_erase_match() {
    let (pool, _c) = test_pool().await;
    for (table, name, cols) in [
        ("task", "task_instance_ref_idx", "(channel_instance_id, conversation_ref)"),
        ("schedule", "schedule_instance_ref_idx", "(channel_instance_id, conversation_ref)"),
    ] {
        let def: String = sqlx::query_scalar(
            "SELECT indexdef FROM pg_indexes WHERE tablename = $1 AND indexname = $2",
        )
        .bind(table)
        .bind(name)
        .fetch_one(&pool)
        .await
        .unwrap_or_else(|e| panic!("{name} missing: {e}"));
        assert!(def.contains(cols), "{name}: {def}");
    }
}

#[tokio::test]
async fn migration_0045_adds_a_nullable_owner_column_with_cascade_and_a_partial_index() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (nullable, delete_rule): (String, String) = sqlx::query_as(
        "SELECT c.is_nullable, rc.delete_rule FROM information_schema.columns c \
         JOIN information_schema.key_column_usage k ON k.table_name = c.table_name AND k.column_name = c.column_name \
         JOIN information_schema.referential_constraints rc ON rc.constraint_name = k.constraint_name \
         WHERE c.table_name = 'conversation' AND c.column_name = 'owner_principal'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!((nullable.as_str(), delete_rule.as_str()), ("YES", "CASCADE"));
    let def: String = sqlx::query_scalar("SELECT indexdef FROM pg_indexes WHERE indexname = 'conversation_owner_idx'")
        .fetch_one(&pool).await.unwrap();
    assert!(def.contains("owner_principal IS NOT NULL"), "{def}");
}

#[tokio::test]
async fn migration_0046_adds_the_capability_user_credentials_column_defaulting_to_empty() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (nullable, data_type, default): (String, String, Option<String>) = sqlx::query_as(
        "SELECT is_nullable, data_type, column_default FROM information_schema.columns \
         WHERE table_name = 'capability_manifest' AND column_name = 'user_credentials'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((nullable.as_str(), data_type.as_str()), ("NO", "ARRAY"));
    assert!(default.unwrap().contains("{}"));
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ('old', 'i@sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'http://x/mcp', '{}', '{}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let got: Vec<String> =
        sqlx::query_scalar("SELECT user_credentials FROM capability_manifest WHERE name = 'old'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        got.is_empty(),
        "a pre-0046 style insert reads back as empty"
    );
}

#[tokio::test]
async fn migration_0050_adds_a_nullable_text_system_prompt_to_channel_instance() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (nullable, data_type): (String, String) = sqlx::query_as(
        "SELECT is_nullable, data_type FROM information_schema.columns \
         WHERE table_name = 'channel_instance' AND column_name = 'system_prompt'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((nullable.as_str(), data_type.as_str()), ("YES", "text"));
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification) VALUES ('http', 'ghcr.io/x/http@sha256:0000000000000000000000000000000000000000000000000000000000000000', 'brokered', 'none')")
        .execute(&pool)
        .await
        .unwrap();
    // A pre-0050 style insert (no system_prompt) reads back NULL.
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ('old', 'http', '{}', NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let got: Option<String> =
        sqlx::query_scalar("SELECT system_prompt FROM channel_instance WHERE id = 'old'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(got, None);
}
