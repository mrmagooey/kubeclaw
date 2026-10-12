//! The `kubeclaw-admin secret ...` subcommands against the real admin router (spec 5.5).

mod common;

use std::sync::Arc;

use common::{grant_role, http_login, run_cli, spawn_admin_server_with_secrets};
use kubeclaw_coordinator::secrets::writer::FakeSecretWriter;
use kubeclaw_coordinator::secrets::{BackendKind, SecretsConfig};

const SENTINEL: &str = "sk-live-SENTINEL-77c2";
const PW: &str = "correct-horse-battery-1";

async fn insert_local_user(pool: &sqlx::PgPool, username: &str, password: &str) -> uuid::Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user")
}

async fn setup(
    writer: FakeSecretWriter,
    backend: BackendKind,
) -> (
    String,
    String,
    Arc<FakeSecretWriter>,
    kubeclaw_test_support::Guard,
) {
    let (pool, guard) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    grant_role(&pool, "user", &admin.to_string(), "admin", "admin:secrets").await;
    let writer = Arc::new(writer);
    let addr = spawn_admin_server_with_secrets(
        pool,
        writer.clone(),
        SecretsConfig {
            backend,
            ..SecretsConfig::default()
        },
    )
    .await;
    let token = http_login(addr, "root", PW).await;
    (format!("http://{addr}"), token, writer, guard)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_rotate_ls_register_and_rm_work_and_never_print_the_value() {
    let (url, token, writer, _g) = setup(FakeSecretWriter::new(), BackendKind::Kubernetes).await;
    let base = ["--url", url.as_str()];

    let set = run_cli(
        &[
            base[0],
            base[1],
            "secret",
            "set",
            "acme-key",
            "--from-stdin",
            "--token",
            &token,
        ],
        Some(&format!("{SENTINEL}\n")),
    );
    assert!(set.status_ok, "{}", set.stderr);
    assert!(
        set.stdout.contains("acme-key") && set.stdout.contains("version 1"),
        "{}",
        set.stdout
    );
    assert_eq!(
        writer.held_sha256(None, "acme-key"),
        Some(FakeSecretWriter::fingerprint(SENTINEL)),
        "the trailing newline was trimmed, nothing else"
    );

    let rotate = run_cli(
        &[
            base[0],
            base[1],
            "secret",
            "set",
            "acme-key",
            "--from-stdin",
            "--token",
            &token,
        ],
        Some("rotated-value\n"),
    );
    assert!(rotate.status_ok, "{}", rotate.stderr);
    assert!(rotate.stdout.contains("version 2"), "{}", rotate.stdout);

    let ls = run_cli(&[base[0], base[1], "secret", "ls", "--token", &token], None);
    assert!(ls.status_ok, "{}", ls.stderr);
    assert!(ls.stdout.contains("acme-key"));

    let reg = run_cli(
        &[
            base[0],
            base[1],
            "secret",
            "register",
            "db-pat",
            "--ref",
            "k8s:acme-creds#token",
            "--token",
            &token,
        ],
        None,
    );
    assert!(reg.status_ok, "{}", reg.stderr);

    let rm = run_cli(
        &[
            base[0], base[1], "secret", "rm", "acme-key", "--token", &token,
        ],
        None,
    );
    assert!(rm.status_ok, "{}", rm.stderr);
    assert!(!writer.contains(None, "acme-key"));

    for out in [&set, &rotate, &ls, &reg, &rm] {
        assert!(!out.stdout.contains(SENTINEL) && !out.stderr.contains(SENTINEL));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn from_file_reads_the_value_and_a_read_only_backend_is_explained() {
    let (url, token, _w, _g) = setup(FakeSecretWriter::read_only(), BackendKind::File).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v");
    std::fs::write(&path, format!("{SENTINEL}\n")).unwrap();
    let out = run_cli(
        &[
            "--url",
            &url,
            "secret",
            "set",
            "acme-key",
            "--from-file",
            path.to_str().unwrap(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(!out.status_ok);
    assert!(out.stderr.contains("read-only"), "{}", out.stderr);
    assert!(!out.stderr.contains(SENTINEL) && !out.stdout.contains(SENTINEL));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_stdin_is_refused_before_any_request() {
    let (url, token, writer, _g) = setup(FakeSecretWriter::new(), BackendKind::Kubernetes).await;
    let out = run_cli(
        &[
            "--url",
            &url,
            "secret",
            "set",
            "acme-key",
            "--from-stdin",
            "--token",
            &token,
        ],
        Some("\n"),
    );
    assert!(!out.status_ok);
    assert!(writer.calls().is_empty());
}
