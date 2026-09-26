//! `verify_channel_credential` (Task 5, A3): proves the comparison is now
//! against a SHA-256 digest, not the credential's own bytes. The unit
//! tests in `crates/coordinator/src/channel/auth.rs` already cover
//! `constant_time_eq` itself (pure, no DB); this file needs a real
//! Postgres because `credential_ref` is what's under test.
//!
//! Also covers `verified_hash_still_current` and `ConnectionRegistry::
//! revoke_self` together (W2 fix round 2, review follow-up): the
//! post-attach self-check `channel::mod::handle_connection_body` runs
//! immediately after `registry.attach` (see that function's own source --
//! the call sits directly below the `attach` call, before the session's
//! main `select!` loop even starts). Driven here against the real pieces
//! rather than through the live gRPC wire: reliably forcing a session's
//! `attach` to land strictly AFTER a rotation's own `revoke` call already
//! ran and found nothing to cancel would mean racing two real network
//! round trips against each other with no reliable way to pin the
//! ordering -- exactly the scenario a direct test of the composed pieces
//! (`attach`, then a DB write simulating the rotation, then
//! `verified_hash_still_current`, then `revoke_self`) can pin deterministically.

use kubeclaw_coordinator::channel::auth::{verified_hash_still_current, verify_channel_credential};
use kubeclaw_coordinator::{ConnectionRegistry, RouteOutcome};
use kubeclaw_proto::channel::{Features, OutboundEnd};
use kubeclaw_store::registry::hash_credential;
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use tokio::sync::mpsc;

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

async fn seed_instance(pool: &PgPool, id: &str, credential_ref: Option<&str>) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(format!("{id}-type"))
    .bind(format!("ghcr.io/x/{id}@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(format!("{id}-type"))
        .bind(credential_ref)
        .execute(pool)
        .await
        .unwrap();
}

/// Positive control: the credential whose HASH is stored verifies.
#[tokio::test]
async fn the_credential_whose_hash_is_stored_verifies() {
    let (pool, _c) = test_pool().await;
    let secret = "correct-horse-battery-staple-credential";
    seed_instance(&pool, "chan-hashed", Some(&hash_credential(secret))).await;

    assert!(verify_channel_credential(&pool, "chan-hashed", secret)
        .await
        .unwrap());
    assert!(
        !verify_channel_credential(&pool, "chan-hashed", "wrong-credential")
            .await
            .unwrap()
    );
}

/// The security property under test: the comparison is HASH-based, not a
/// raw-bytes compare. If a row somehow stored the raw secret directly
/// (never a hash), presenting that exact same plaintext must still FAIL,
/// because `hash_credential(presented)` will not equal the raw stored
/// value. Mutation that must make this fail: compare `expected` against
/// `presented.as_bytes()` directly instead of hashing `presented` first.
///
/// Deviation from the task brief: the brief's literal fixture
/// (`"this-was-never-hashed"`) is not a 64-lowercase-hex string, so it is
/// rejected outright by migration 0019's own
/// `channel_instance_credential_ref_check` CHECK constraint -- this INSERT
/// would fail before `verify_channel_credential` is ever called, so it
/// cannot demonstrate the property. Instead this uses a secret that is
/// ITSELF a 64-lowercase-hex string (so the raw, unhashed value satisfies
/// the CHECK when stored directly) but is not equal to its own SHA-256
/// digest -- storing it raw is exactly the shape the CHECK constraint
/// alone cannot rule out, which is why `verify_channel_credential` must
/// hash the presented value itself rather than relying on the DB shape.
#[tokio::test]
async fn a_row_storing_a_raw_unhashed_value_never_verifies_even_against_the_identical_plaintext() {
    let (pool, _c) = test_pool().await;
    let secret = "a".repeat(64);
    assert_ne!(
        secret,
        hash_credential(&secret),
        "the fixture must not coincidentally already be its own hash"
    );
    // Deliberately store the RAW secret, bypassing hash_credential, to
    // simulate a row whose credential_ref happens to satisfy the hex-64
    // CHECK constraint without ever having been through hash_credential.
    seed_instance(&pool, "chan-raw", Some(&secret)).await;

    assert!(
        !verify_channel_credential(&pool, "chan-raw", &secret)
            .await
            .unwrap(),
        "a raw stored value must never verify, even against the identical plaintext -- the \
         function must hash the presented value before comparing"
    );
}

#[tokio::test]
async fn a_null_credential_ref_or_a_missing_instance_always_fails_closed() {
    let (pool, _c) = test_pool().await;
    seed_instance(&pool, "chan-null", None).await;
    assert!(!verify_channel_credential(&pool, "chan-null", "anything")
        .await
        .unwrap());
    assert!(
        !verify_channel_credential(&pool, "no-such-instance", "anything")
            .await
            .unwrap()
    );
}

// -- W2 fix round 2 (review follow-up): `verified_hash_still_current` +
// `ConnectionRegistry::revoke_self` --

/// Simulates a rotation's DB write directly (bypassing
/// `kubeclaw_store::registry::rotate_channel_instance_credential`, which
/// also does advisory locking and credential minting this test has no need
/// for) -- all `verified_hash_still_current` reads is this column.
async fn rotate_stored_hash(pool: &PgPool, id: &str, new_hash: &str) {
    sqlx::query("UPDATE channel_instance SET credential_ref = $2 WHERE id = $1")
        .bind(id)
        .bind(new_hash)
        .execute(pool)
        .await
        .unwrap();
}

fn features() -> Features {
    Features {
        streaming: true,
        attachments: false,
        threads: false,
        reactions: false,
        max_message_bytes: 65_536,
    }
}

fn end(turn_id: &str) -> OutboundEnd {
    OutboundEnd {
        turn_id: turn_id.to_string(),
        text: "x".to_string(),
        attachments: vec![],
        error: None,
    }
}

#[tokio::test]
async fn verified_hash_still_current_reports_false_once_the_stored_hash_has_rotated() {
    let (pool, _c) = test_pool().await;
    let old_secret = "old-credential-before-rotation";
    seed_instance(&pool, "chan-rotated", Some(&hash_credential(old_secret))).await;
    let old_hash = hash_credential(old_secret);
    assert!(
        verified_hash_still_current(&pool, "chan-rotated", &old_hash)
            .await
            .unwrap()
    );

    rotate_stored_hash(&pool, "chan-rotated", &hash_credential("new-credential")).await;

    assert!(
        !verified_hash_still_current(&pool, "chan-rotated", &old_hash)
            .await
            .unwrap(),
        "the OLD hash must no longer read as current once the row has rotated"
    );
}

/// Positive control: a hash that still matches the stored row reads as
/// current.
#[tokio::test]
async fn verified_hash_still_current_reports_true_when_it_matches() {
    let (pool, _c) = test_pool().await;
    let secret = "still-the-current-credential";
    seed_instance(&pool, "chan-current", Some(&hash_credential(secret))).await;
    assert!(
        verified_hash_still_current(&pool, "chan-current", &hash_credential(secret))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn verified_hash_still_current_fails_closed_for_a_missing_instance_or_null_credential() {
    let (pool, _c) = test_pool().await;
    assert!(
        !verified_hash_still_current(&pool, "no-such-instance", "whatever")
            .await
            .unwrap()
    );

    seed_instance(&pool, "chan-null-cred", None).await;
    assert!(
        !verified_hash_still_current(&pool, "chan-null-cred", "whatever")
            .await
            .unwrap()
    );
}

/// (Review follow-up) A DB error must come back as `Err`, not be folded
/// into the same `Ok(false)` "rotated/deleted" outcome: the caller in
/// `channel::mod::handle_connection_body` logs a DB error distinctly
/// (`tracing::error!`, "post-attach credential re-check failed; failing
/// closed") rather than the misleading "already rotated" warning, and a
/// query that never ran at all cannot possibly prove a rotation happened.
/// Mutation that must make this fail: folding `Err` back into `Ok(false)`
/// at the call site (or here) instead of propagating it.
#[tokio::test]
async fn verified_hash_still_current_returns_err_on_a_db_error_instead_of_folding_it_into_false() {
    let (pool, _c) = test_pool().await;
    seed_instance(&pool, "chan-db-error", Some(&hash_credential("whatever"))).await;
    pool.close().await;

    let result = verified_hash_still_current(&pool, "chan-db-error", "whatever").await;
    assert!(
        result.is_err(),
        "a closed pool must surface as Err, not as a silent Ok(false)"
    );
}

/// The late-attach scenario fix round 2 exists to close: a session's
/// `attach` lands strictly AFTER a rotation already committed AND already
/// called `revoke` (which, finding nothing attached yet, cancelled
/// nothing). `channel::mod::handle_connection_body` composes exactly these
/// three calls, in this order, right after its own `registry.attach`:
/// `verified_hash_still_current`, and on a mismatch, `revoke_self`.
#[tokio::test]
async fn a_session_that_attaches_after_a_rotation_already_ran_self_revokes() {
    let (pool, _c) = test_pool().await;
    let old_secret = "old-credential-before-rotation";
    seed_instance(
        &pool,
        "chan-late-attach",
        Some(&hash_credential(old_secret)),
    )
    .await;
    let old_hash = hash_credential(old_secret);

    // The adapter's Register frame was verified against the OLD hash --
    // exactly as `verify_channel_credential` would have just accepted --
    // and its session attaches.
    let registry = ConnectionRegistry::new();
    let (tx, _rx) = mpsc::channel(4);
    let token = registry.attach(
        "chan-late-attach".to_string(),
        features(),
        tx,
        old_hash.clone(),
    );
    assert!(!token.is_cancelled());

    // The rotation (and its own `revoke` call, which found nothing
    // attached yet and cancelled nothing) already happened, strictly
    // BEFORE this attach reached here in real time. Only the DB write
    // matters for this test -- no `revoke` call is coming for this
    // session, which is exactly the point.
    rotate_stored_hash(
        &pool,
        "chan-late-attach",
        &hash_credential("new-credential"),
    )
    .await;

    // The self-check must catch it and self-revoke.
    assert!(
        !verified_hash_still_current(&pool, "chan-late-attach", &old_hash)
            .await
            .unwrap(),
        "the OLD hash must no longer be current once the row has rotated"
    );
    assert!(
        registry.revoke_self("chan-late-attach", &old_hash, "test"),
        "the session must actually be revoked -- it was still live, holding the stale hash"
    );
    assert!(
        token.is_cancelled(),
        "the session's own token must observe the self-revocation"
    );
    assert_eq!(
        registry.route_end("chan-late-attach", end("t1")),
        RouteOutcome::Buffered,
        "a self-revoked session's sender must be cleared, not still live"
    );
}

/// Positive control for the scenario above: a session verified with the
/// CURRENT hash must survive the self-check untouched -- proving the
/// revocation above is really about staleness, not about every session
/// being self-revoked unconditionally.
#[tokio::test]
async fn a_session_verified_with_the_current_hash_survives_the_self_check() {
    let (pool, _c) = test_pool().await;
    let secret = "still-the-current-credential";
    seed_instance(&pool, "chan-current-live", Some(&hash_credential(secret))).await;
    let hash = hash_credential(secret);

    let registry = ConnectionRegistry::new();
    let (tx, mut rx) = mpsc::channel(4);
    let token = registry.attach(
        "chan-current-live".to_string(),
        features(),
        tx,
        hash.clone(),
    );

    assert!(
        verified_hash_still_current(&pool, "chan-current-live", &hash)
            .await
            .unwrap(),
        "the CURRENT hash must still read as current -- no self-revoke is warranted"
    );
    assert!(!token.is_cancelled());
    assert_eq!(
        registry.route_end("chan-current-live", end("t1")),
        RouteOutcome::Delivered,
        "an untouched session must still receive routed messages"
    );
    assert!(rx.try_recv().is_ok());
}
