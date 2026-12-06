//! Integration tests for `kubeclaw_store::rbac`'s local-user functions
//! (Task 8, A16).

use argon2::password_hash::PasswordHash;
use argon2::PasswordVerifier;
use kubeclaw_store::rbac::{create_user, set_password, valid_username, CreateUserOutcome};
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

#[test]
fn valid_username_accepts_lowercase_alnum_dash_dot_underscore_and_rejects_everything_else() {
    assert!(valid_username("alice"));
    assert!(valid_username("alice_2"));
    assert!(valid_username("alice-2"));
    assert!(valid_username("a.b"));
    assert!(valid_username("e2e-local-admin"));
    assert!(!valid_username(""));
    assert!(!valid_username("Alice"));
    assert!(!valid_username("alice bob"));
    assert!(!valid_username("alice:bob"));
    assert!(!valid_username("alice/bob"));
}

#[tokio::test]
async fn create_user_with_a_password_can_be_created_and_a_second_create_of_the_same_name_is_taken()
{
    let (pool, _c) = test_pool().await;
    let outcome = create_user(&pool, "alice", Some("correct-horse-battery"))
        .await
        .unwrap();
    assert!(matches!(outcome, CreateUserOutcome::Created(_)));

    let dup = create_user(&pool, "alice", Some("another-password-12"))
        .await
        .unwrap();
    assert!(matches!(dup, CreateUserOutcome::UsernameTaken));
}

/// (m1) A test with a positive control: the stored hash must verify the
/// original password under argon2, and must not equal the plaintext
/// itself -- both would trivially pass if `create_user` stored the
/// password unhashed instead of calling `hash_password`.
#[tokio::test]
async fn create_user_stores_an_argon2_hash_not_the_plaintext_password() {
    let (pool, _c) = test_pool().await;
    let password = "correct-horse-battery";
    create_user(&pool, "dana", Some(password)).await.unwrap();

    let hash: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'dana'"#)
            .fetch_one(&pool)
            .await
            .unwrap();

    assert_ne!(
        hash, password,
        "the stored hash must not be the plaintext password"
    );
    let parsed = PasswordHash::new(&hash).expect("a real argon2 hash string");
    assert!(
        argon2::Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        "the stored hash must verify the original password"
    );
}

#[tokio::test]
async fn create_user_with_no_password_leaves_password_hash_null() {
    let (pool, _c) = test_pool().await;
    create_user(&pool, "channel_only_bob", None).await.unwrap();
    let hash: Option<String> = sqlx::query_scalar(
        r#"SELECT password_hash FROM "user" WHERE username = 'channel_only_bob'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(hash, None);
}

/// (m2) Positive control is `create_user_with_a_password_can_be_created...`
/// above (a 22-char password succeeds); this asserts the length floor
/// itself is enforced, which a skipped length check would not.
#[tokio::test]
async fn create_user_rejects_a_password_under_twelve_characters() {
    let (pool, _c) = test_pool().await;
    let err = create_user(&pool, "shortpw", Some("short"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("12"));
}

/// (m3) Positive control is the first assertion (an existing user's
/// password really does change); the second assertion is what a
/// mutation making `set_password` silently succeed for a missing user
/// would falsify.
#[tokio::test]
async fn set_password_updates_an_existing_user_and_reports_false_for_an_unknown_one() {
    let (pool, _c) = test_pool().await;
    create_user(&pool, "carol", Some("initial-password-1"))
        .await
        .unwrap();

    let before: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'carol'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(set_password(&pool, "carol", "brand-new-password-1")
        .await
        .unwrap());
    let after: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'carol'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(before, after);

    assert!(!set_password(&pool, "no-such-user", "whatever-password-1")
        .await
        .unwrap());
}

/// (m: remove the anonymous-principal guard) Positive control first: the
/// same call succeeds on an ordinary user, so the refusal below is
/// specific to anonymous, not a broken `set_password` in general. Anonymous
/// (`crate::ANONYMOUS_PRINCIPAL`, migration `0010_anonymous_principal.sql`,
/// username `"anonymous"`) is the zero-grant fallback every unlinked
/// channel user resolves to; giving it a password would make it a
/// loginable account.
#[tokio::test]
async fn set_password_on_the_anonymous_principal_is_refused_and_on_an_ordinary_user_succeeds() {
    let (pool, _c) = test_pool().await;

    create_user(&pool, "dave", Some("initial-password-1"))
        .await
        .unwrap();
    assert!(
        set_password(&pool, "dave", "brand-new-password-1")
            .await
            .unwrap(),
        "an ordinary user's password must still be settable"
    );

    let err = set_password(&pool, "anonymous", "whatever-password-1")
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<kubeclaw_store::rbac::AnonymousPrincipalProtected>()
            .is_some(),
        "setting a password on anonymous must return the typed refusal, got: {err}"
    );

    let hash: Option<String> =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = 'anonymous'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hash, None, "anonymous's password_hash must stay NULL");
}

/// `change_own_password` is a compare-and-swap on the hash the current password was verified against: an operator's reset that lands
/// between the verification and the update is not overwritten, and a fresh expected hash does apply.
#[tokio::test]
async fn change_own_password_applies_only_while_the_verified_hash_is_still_stored() {
    use kubeclaw_store::rbac::change_own_password;
    let (pool, _c) = test_pool().await;
    create_user(&pool, "erin", Some("initial-password-1"))
        .await
        .unwrap();
    let id = kubeclaw_store::rbac::user_id_by_username(&pool, "erin")
        .await
        .unwrap()
        .unwrap();
    let stored = |p: PgPool| async move {
        sqlx::query_scalar::<_, String>(
            r#"SELECT password_hash FROM "user" WHERE username = 'erin'"#,
        )
        .fetch_one(&p)
        .await
        .unwrap()
    };
    let verified = stored(pool.clone()).await;
    // An operator reset lands after the caller's verification.
    assert!(set_password(&pool, "erin", "operator-reset-password")
        .await
        .unwrap());
    let reset = stored(pool.clone()).await;
    assert_ne!(reset, verified);
    assert!(
        !change_own_password(&pool, "erin", "a-stale-change-attempt", id, &verified)
            .await
            .unwrap(),
        "a stale expected hash updates nothing"
    );
    assert_eq!(
        stored(pool.clone()).await,
        reset,
        "the operator's reset is kept"
    );
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE reason = 'changed own password'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        audit, 0,
        "a refused change writes no 'changed own password' row"
    );
    assert!(
        change_own_password(&pool, "erin", "a-fresh-change-attempt", id, &reset)
            .await
            .unwrap()
    );
    assert_ne!(stored(pool.clone()).await, reset);
}

#[test]
fn a_password_over_the_cap_is_refused_before_hashing() {
    use kubeclaw_store::rbac::{hash_password, MAX_PASSWORD_BYTES};
    assert!(hash_password(&"a".repeat(MAX_PASSWORD_BYTES)).is_ok());
    assert!(hash_password(&"a".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
}
