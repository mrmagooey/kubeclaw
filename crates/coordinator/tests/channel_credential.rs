//! `verify_channel_credential` (Task 5, A3): proves the comparison is now
//! against a SHA-256 digest, not the credential's own bytes. The unit
//! tests in `crates/coordinator/src/channel/auth.rs` already cover
//! `constant_time_eq` itself (pure, no DB); this file needs a real
//! Postgres because `credential_ref` is what's under test.

use kubeclaw_coordinator::channel::auth::verify_channel_credential;
use kubeclaw_store::registry::hash_credential;
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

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
