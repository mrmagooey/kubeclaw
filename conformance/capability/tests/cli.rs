//! The CLI path end to end. `KUBECLAW_CONFORMANCE_CMD` overrides the harness process (release
//! verification), exactly as in conformance/channel/tests/cli.rs.
mod common;

use common::*;
use std::{process::Stdio, time::Duration};
use tokio::process::Command;

fn harness() -> Command {
    let mut h: Vec<String> = std::env::var("KUBECLAW_CONFORMANCE_CMD")
        .ok()
        .map(|s| s.split_whitespace().map(String::from).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec![env!("CARGO_BIN_EXE_kubeclaw-conformance-capability").to_string()]);
    // Evidence for scripts/verify-release-artifacts.sh that the override (not a fallback) ran.
    eprintln!("harness command: {}", h.join(" "));
    let program = h.remove(0);
    let mut c = Command::new(program);
    c.args(h).kill_on_drop(true).stdin(Stdio::null());
    c
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_passes_echo_with_exit_zero() {
    let keys = reserve_port();
    let keys_port = keys.port;
    let echo = spawn_echo(keys_port);
    let port = echo.port;
    let out = tokio::time::timeout(
        Duration::from_secs(150),
        harness()
            .args([
                "--url",
                &format!("http://127.0.0.1:{port}/mcp"),
                "--audience",
                "echo",
                "--keys-bind",
                &format!("127.0.0.1:{keys_port}"),
                "--tool",
                "echo",
                "--arguments",
                r#"{"text":"hi"}"#,
                "--wait-secs",
                "60",
            ])
            .output(),
    )
    .await
    .expect("CLI did not exit within 150s")
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(
        stdout.trim_end().lines().last(),
        Some("17 passed, 0 failed, 1 skipped"),
        "{stdout}"
    );
    assert!(stdout.contains("PASS C13"), "{stdout}");
    assert!(stdout.contains("SKIP C17"), "C17 is opt-in: {stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_hook_flag_runs_c17_against_echo() {
    let keys = reserve_port();
    let keys_port = keys.port;
    let echo = spawn_echo(keys_port);
    let port = echo.port;
    let out = tokio::time::timeout(
        Duration::from_secs(150),
        harness()
            .args([
                "--url",
                &format!("http://127.0.0.1:{port}/mcp"),
                "--audience",
                "echo",
                "--keys-bind",
                &format!("127.0.0.1:{keys_port}"),
                "--hook",
                "kubeclaw.on_attachment",
                "--wait-secs",
                "60",
            ])
            .output(),
    )
    .await
    .expect("CLI did not exit within 150s")
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("PASS C17"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_unreachable_capability_exits_one() {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        harness()
            .args([
                "--url",
                "http://127.0.0.1:1/mcp",
                "--audience",
                "echo",
                "--keys-bind",
                "127.0.0.1:0",
                "--wait-secs",
                "0",
            ])
            .output(),
    )
    .await
    .expect("CLI did not exit within 10s")
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("FAIL C1"), "{stdout}");
    assert_eq!(
        stdout.trim_end().lines().last(),
        Some("0 passed, 1 failed, 17 skipped"),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_usage_errors_exit_two() {
    let out = harness()
        .args([
            "--url",
            "http://127.0.0.1:1/mcp",
            "--audience",
            "echo",
            "--signing-key-file",
            "/nonexistent/ring.json",
            "--wait-secs",
            "0",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = harness()
        .args([
            "--url",
            "http://127.0.0.1:1/mcp",
            "--audience",
            "echo",
            "--arguments",
            "x",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // --hook takes only the attachment, turn and task-complete hooks, in either spelling.
    for bad in [
        "kubeclaw.on_principal_erased",
        "kubeclaw.on_task_completed",
        "on_task_complete",
    ] {
        let out = harness()
            .args([
                "--url",
                "http://127.0.0.1:1/mcp",
                "--audience",
                "echo",
                "--hook",
                bad,
            ])
            .output()
            .await
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{bad}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_hook_flag_runs_c17_and_c18_for_the_task_complete_hook_against_echo() {
    let keys = reserve_port();
    let keys_port = keys.port;
    let echo = spawn_echo(keys_port);
    let port = echo.port;
    let out = tokio::time::timeout(
        Duration::from_secs(150),
        harness()
            .args([
                "--url",
                &format!("http://127.0.0.1:{port}/mcp"),
                "--audience",
                "echo",
                "--keys-bind",
                &format!("127.0.0.1:{keys_port}"),
                "--tool",
                "echo",
                "--arguments",
                r#"{"text":"hi"}"#,
                "--hook",
                "kubeclaw.on_task_complete",
                "--wait-secs",
                "60",
            ])
            .output(),
    )
    .await
    .expect("CLI did not exit within 150s")
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("PASS C17"),
        "the task hook answered the sample with a task_event token: {stdout}"
    );
    assert!(
        stdout.contains("PASS C18"),
        "echo refuses a task_event token on a normal tool: {stdout}"
    );
}
