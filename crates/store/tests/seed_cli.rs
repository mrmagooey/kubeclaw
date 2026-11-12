//! Integration tests for the real `kubeclaw-store seed` binary (#38, #45):
//! it migrates first, exits 3 on an existing admin, and `--if-missing`
//! exits 0 without touching the password.

use argon2::password_hash::{PasswordHash, PasswordVerifier};
use sqlx::PgPool;
use std::process::{Command, Output};

fn seed(url: &str, user: &str, password: &str, if_missing: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-store"));
    cmd.args(["--database-url", url, "seed", "--admin-username", user]);
    cmd.args(["--admin-password", password]);
    if if_missing {
        cmd.arg("--if-missing");
    }
    // Blocking spawn is fine: the test runtime has nothing else to drive.
    cmd.output().expect("spawn kubeclaw-store")
}

async fn password_verifies(pool: &PgPool, user: &str, password: &str) -> bool {
    let hash: String =
        sqlx::query_scalar(r#"SELECT password_hash FROM "user" WHERE username = $1"#)
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap();
    argon2::Argon2::default()
        .verify_password(password.as_bytes(), &PasswordHash::new(&hash).unwrap())
        .is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn seed_on_an_empty_database_migrates_then_seeds() {
    let (url, _g) = kubeclaw_test_support::empty_db_url().await;
    let out = seed(&url, "root", "first-password-123", false);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pool = PgPool::connect(&url).await.unwrap();
    assert!(password_verifies(&pool, "root", "first-password-123").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_seed_exits_3_and_if_missing_exits_0_and_neither_changes_the_password() {
    let (url, _g) = kubeclaw_test_support::empty_db_url().await;
    assert!(seed(&url, "root", "first-password-123", false)
        .status
        .success());

    let again = seed(&url, "root", "other-password-456", false);
    assert_eq!(again.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(
        stderr.contains("admin user 'root' already exists; not changed"),
        "{stderr}"
    );
    assert!(!stderr.contains("other-password-456"));

    let tolerant = seed(&url, "root", "third-password-789", true);
    assert_eq!(tolerant.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&tolerant.stdout).contains("already exists"));

    let pool = PgPool::connect(&url).await.unwrap();
    assert!(password_verifies(&pool, "root", "first-password-123").await);
    assert!(!password_verifies(&pool, "root", "other-password-456").await);
    assert!(!password_verifies(&pool, "root", "third-password-789").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn other_errors_still_exit_1() {
    // A connection string that cannot even be parsed: not "already exists", so exit 1
    // (an unreachable host would wait out the 30 s pool acquire timeout).
    let out = seed("not a url", "root", "pw-pw-pw-pw-12", true);
    assert_eq!(out.status.code(), Some(1));
}
