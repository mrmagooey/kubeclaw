//! `kubeclaw-coordinator seed-e2e-fixture --tool-background` (G5c), driven through the REAL binary against real Postgres:
//! the flag lands in `tool_manifest.background_deadline_seconds`, an unflagged tool stays NULL, and a re-seed replaces it.
use std::process::Command;

/// The e2e database relaxes the image digest check; this test's migrated database does not.
const IMAGE: &str =
    "tool-slow@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn seed(url: &str, extra: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .env("KUBECLAW_ALLOW_SEED_FIXTURE", "1")
        .args([
            "seed-e2e-fixture",
            "--database-url",
            url,
            "--channel-instance-id",
            "seed-chan",
            "--channel-type",
            "http",
            "--principal-username",
            "seed-user",
            "--register-tool",
            &format!("slow:{IMAGE}:"),
            "--register-tool",
            &format!("slowfg:{IMAGE}:"),
        ])
        .args(extra)
        .output()
        .expect("spawn kubeclaw-coordinator seed-e2e-fixture")
}

async fn deadline(pool: &sqlx::PgPool, name: &str) -> Option<i32> {
    sqlx::query_scalar("SELECT background_deadline_seconds FROM tool_manifest WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_seed_command_stores_the_background_deadline_and_a_reseed_replaces_it() {
    let (url, _guard) = kubeclaw_test_support::fresh_db_url().await;
    let u = url.clone();
    let out = tokio::task::spawn_blocking(move || seed(&u, &["--tool-background", "slow:300"]))
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    assert_eq!(deadline(&pool, "slow").await, Some(300));
    // positive control: a tool registered without the flag is a foreground tool (NULL)
    assert_eq!(deadline(&pool, "slowfg").await, None);
    // a re-seed with a different value replaces it (ON CONFLICT)
    let u = url.clone();
    let out = tokio::task::spawn_blocking(move || seed(&u, &["--tool-background", "slow:20"]))
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(deadline(&pool, "slow").await, Some(20));
    // a re-seed with the flag omitted CLEARS it
    let u = url.clone();
    let out = tokio::task::spawn_blocking(move || seed(&u, &[]))
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(deadline(&pool, "slow").await, None);
    // an out-of-range deadline is refused by the binary
    let u = url.clone();
    let out = tokio::task::spawn_blocking(move || seed(&u, &["--tool-background", "slow:0"]))
        .await
        .unwrap();
    assert!(!out.status.success(), "slow:0 must be refused");
}
