//! Self-test: the reference capability (capability-echo) is the oracle and must pass every check.
mod common;

use common::*;
use kubeclaw_conformance_capability::{
    report::Status, run_capability_suite, serve_keys, SuiteConfig, CHECKS,
};
use serde_json::json;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread")]
async fn echo_passes_all_checks_in_default_mode() {
    let ring = new_ring();
    let keys = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let keys_port = keys.local_addr().unwrap().port();
    let echo = spawn_echo(keys_port);
    let port = echo.port;
    let report = run_capability_suite(SuiteConfig {
        url: format!("http://127.0.0.1:{port}/mcp"),
        audience: "echo".into(),
        ring,
        keys_listener: Some(keys),
        tool: Some(("echo".into(), json!({"text":"hi"}))),
        hook: None,
        wait: Duration::from_secs(60),
    })
    .await;
    println!("{}", report.render());
    let ids: Vec<_> = report.results.iter().map(|r| r.id).collect();
    let expected: Vec<_> = CHECKS.iter().map(|c| c.0).collect();
    assert_eq!(ids, expected, "{}", report.render());
    // C17 is opt-in (no `--hook` here); every other check passes.
    for r in &report.results {
        let want = if r.id == "C17" {
            Status::Skip
        } else {
            Status::Pass
        };
        assert_eq!(r.status, want, "{}: {}", r.id, report.render());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn echo_in_file_mode_skips_only_rotation() {
    let ring = new_ring();
    // The ring a --signing-key-file run would load; written 0600 as the CLI requires.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ring.json");
    std::fs::write(&path, ring.lock().unwrap().to_json().unwrap()).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    // Keys are served by the test, not the suite.
    let keys = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let keys_port = keys.local_addr().unwrap().port();
    let server = tokio::spawn(serve_keys(keys, ring.clone()));
    let echo = spawn_echo(keys_port);
    let port = echo.port;
    let report = run_capability_suite(SuiteConfig {
        url: format!("http://127.0.0.1:{port}/mcp"),
        audience: "echo".into(),
        ring,
        keys_listener: None,
        tool: Some(("echo".into(), json!({"text":"hi"}))),
        hook: None,
        wait: Duration::from_secs(60),
    })
    .await;
    server.abort();
    println!("{}", report.render());
    assert_eq!(report.results.len(), CHECKS.len(), "{}", report.render());
    for r in &report.results {
        let want = if r.id == "C12" || r.id == "C17" {
            Status::Skip
        } else {
            Status::Pass
        };
        assert_eq!(r.status, want, "{}: {}", r.id, report.render());
    }
}

/// C17 is opt-in: with `--hook` (either spelling) echo's on_attachment answers the built-in sample, and everything else
/// still passes.
#[tokio::test(flavor = "multi_thread")]
async fn echo_passes_the_opt_in_hook_check_with_either_spelling() {
    for hook in [
        "kubeclaw.on_attachment",
        "kubeclaw/on_attachment",
        "kubeclaw.on_tool_result",
        "kubeclaw/on_tool_result",
        "kubeclaw.on_tool_call",
        "kubeclaw/on_tool_call",
        "kubeclaw.on_turn_pre",
        "kubeclaw.on_turn_reply",
        "kubeclaw/on_turn_reply",
        "kubeclaw.on_task_complete",
        "kubeclaw/on_task_complete",
    ] {
        let ring = new_ring();
        let keys = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let keys_port = keys.local_addr().unwrap().port();
        let echo = spawn_echo(keys_port);
        let port = echo.port;
        let report = run_capability_suite(SuiteConfig {
            url: format!("http://127.0.0.1:{port}/mcp"),
            audience: "echo".into(),
            ring,
            keys_listener: Some(keys),
            tool: Some(("echo".into(), json!({"text":"hi"}))),
            hook: Some(hook.into()),
            wait: Duration::from_secs(60),
        })
        .await;
        println!("{}", report.render());
        assert!(
            report.results.iter().all(|r| r.status == Status::Pass),
            "{hook}: {}",
            report.render()
        );
        assert!(report.results.iter().any(|r| r.id == "C17"));
    }
}
