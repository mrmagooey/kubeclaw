//! `kubeclaw-admin service ...` against the real admin router.

mod common;

use std::sync::Arc;

use common::{http_login, run_cli, seed_service, spawn_admin_server_with_secrets, SeedService};
use kubeclaw_coordinator::secrets::writer::FakeSecretWriter;
use kubeclaw_coordinator::secrets::{BackendKind, SecretsConfig};
use kubeclaw_test_support::fixtures::{grant_role_verb, insert_local_user};
use serde_json::Value;
use uuid::Uuid;

const PW: &str = "correct-horse-battery-1";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_ls_approve_reject_disable_and_rm_round_trip() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let admin = insert_local_user(&pool, "root", PW).await;
    for g in ["admin:services", "admin:secrets"] {
        grant_role_verb(&pool, "user", &admin.to_string(), "admin", g).await;
    }
    let owner = common::insert_user(&pool, "alice").await.0;
    let pending = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id: pending,
            name: "p1",
            owner: Some(owner),
            scope: "per_user",
            status: "pending",
            shared_secret: None,
        },
    )
    .await;
    let writer = Arc::new(FakeSecretWriter::new());
    let addr = spawn_admin_server_with_secrets(
        pool.clone(),
        writer.clone(),
        SecretsConfig {
            backend: BackendKind::Kubernetes,
            ..SecretsConfig::default()
        },
    )
    .await;
    let token = http_login(addr, "root", PW).await;
    let url = format!("http://{addr}");

    let tmpl = run_cli(
        &[
            "--url",
            &url,
            "service",
            "add",
            "crm",
            "--url",
            "https://crm.acme.test",
            "--auth",
            "header:X-Api-Key",
            "--per-user",
            "--token",
            &token,
        ],
        None,
    );
    assert!(tmpl.status_ok, "{}", tmpl.stderr);
    let created: Value = serde_json::from_str(&tmpl.stdout).unwrap();
    assert_eq!(created["scope"], "per_user");
    let crm_id = created["id"].as_str().unwrap().to_string();

    let ls = run_cli(
        &[
            "--url", &url, "service", "ls", "--status", "pending", "--token", &token,
        ],
        None,
    );
    assert!(ls.status_ok, "{}", ls.stderr);
    let listed: Value = serde_json::from_str(&ls.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["name"], "p1");

    let approve = run_cli(
        &[
            "--url",
            &url,
            "service",
            "approve",
            &pending.to_string(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(approve.status_ok, "{}", approve.stderr);
    assert!(approve.stdout.contains("active"), "{}", approve.stdout);
    let again = run_cli(
        &[
            "--url",
            &url,
            "service",
            "approve",
            &pending.to_string(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(!again.status_ok);
    assert!(again.stderr.contains("conflict"), "{}", again.stderr);

    let disable = run_cli(
        &[
            "--url",
            &url,
            "service",
            "disable",
            &pending.to_string(),
            "--token",
            &token,
        ],
        None,
    );
    assert!(disable.status_ok, "{}", disable.stderr);

    let rm = run_cli(
        &["--url", &url, "service", "rm", &crm_id, "--token", &token],
        None,
    );
    assert!(rm.status_ok, "{}", rm.stderr);
    assert!(rm.stdout.contains("deleted"), "{}", rm.stdout);
    let rm_again = run_cli(
        &["--url", &url, "service", "rm", &crm_id, "--token", &token],
        None,
    );
    assert!(!rm_again.status_ok);
    assert!(
        rm_again.stderr.contains("no service with id"),
        "{}",
        rm_again.stderr
    );

    let bad = run_cli(
        &[
            "--url",
            &url,
            "service",
            "add",
            "x",
            "--url",
            "http://insecure.acme.test",
            "--auth",
            "bearer",
            "--per-user",
            "--token",
            &token,
        ],
        None,
    );
    assert!(!bad.status_ok);
    assert!(bad.stderr.contains("https"), "{}", bad.stderr);
}
