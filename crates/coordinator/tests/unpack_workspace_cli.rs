//! Integration coverage for the `unpack-workspace` subcommand (A1/A4/A5,
//! docs/specs/2026-09-30-v2-tool-attachments.md §4): exercises the actual
//! compiled `kubeclaw-coordinator` binary (same `CARGO_BIN_EXE_*` pattern
//! `tests/mint_workload_token_cli.rs` uses), with the frame stream piped
//! over real stdin and a real temp directory on disk -- the unit tests in
//! `src/bin/kubeclaw-coordinator.rs` call `unpack_workspace` directly as a
//! function; these tests additionally prove the process-level contract
//! (exit code, nothing written on failure) that only a real subprocess
//! invocation can check. No database, no Kubernetes -- matches A5's own
//! "no database, no Kubernetes client, no network at all" for this
//! subcommand.

use sha2::{Digest, Sha256};
use std::io::Write;
use std::process::{Command, Stdio};

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Runs `kubeclaw-coordinator unpack-workspace <dir>` with `stdin_bytes` on
/// stdin, returning (exit status, stdout, stderr).
fn run_unpack_workspace(dir: &std::path::Path, stdin_bytes: &[u8]) -> (bool, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .args(["unpack-workspace", dir.to_str().expect("utf8 temp path")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kubeclaw-coordinator unpack-workspace");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(stdin_bytes)
        .expect("write frame stream to stdin");
    let output = child.wait_with_output().expect("wait for subprocess");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

/// Positive control: a real subprocess, fed a real encoded frame stream
/// over real stdin, round-trips to a real file plus manifest.json on
/// disk -- proving the binary's actual argv/stdin wiring works, not just
/// the `unpack_workspace` function in isolation.
#[test]
fn unpack_workspace_subcommand_round_trips_an_attachment_through_real_stdin() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bytes = b"hello from an integration test".to_vec();
    let sha = sha256_hex(&bytes);
    let encoded = kubeclaw_coordinator::workspace_frame::encode_frames(&[(
        sha.clone(),
        "image/png".to_string(),
        bytes.clone(),
    )]);

    let (success, stdout, stderr) = run_unpack_workspace(dir.path(), &encoded);
    assert!(success, "expected success; stdout={stdout} stderr={stderr}");

    let manifest_path = dir.path().join("manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(manifest.as_array().unwrap().len(), 1);
    assert_eq!(manifest[0]["sha256"], serde_json::json!(sha));

    let written = std::fs::read(dir.path().join(format!("0-{}.png", &sha[..16]))).unwrap();
    assert_eq!(written, bytes);
}

/// Negative control: a corrupted sha256 in a real subprocess, fed over
/// real stdin, must exit non-zero and must leave no manifest.json behind
/// -- the process-level version of the unit test with the same name in
/// `src/bin/kubeclaw-coordinator.rs`'s own `#[cfg(test)]` module.
#[test]
fn unpack_workspace_subcommand_exits_non_zero_and_writes_nothing_on_a_corrupted_sha() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bytes = b"will be corrupted".to_vec();
    let sha = sha256_hex(&bytes);
    let mut encoded = kubeclaw_coordinator::workspace_frame::encode_frames(&[(
        sha,
        "image/png".to_string(),
        bytes,
    )]);
    let last = encoded.len() - 1;
    encoded[last] ^= 0xFF;

    let (success, _stdout, stderr) = run_unpack_workspace(dir.path(), &encoded);
    assert!(!success, "expected a non-zero exit on a corrupted sha256");
    assert!(
        stderr.to_lowercase().contains("sha256"),
        "stderr should name the sha256 mismatch: {stderr}"
    );
    assert!(!dir.path().join("manifest.json").exists());
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "a failed run must leave the directory empty, not a partial write"
    );
}

/// Follow-up fix (nit): extra argv tokens after `<dir>` must be rejected,
/// not silently ignored -- `mint-workload-token`/`seed-e2e-fixture` both
/// already reject unexpected args via `clap::Parser`; `unpack-workspace`
/// parses its one argument by hand and must match that posture.
#[test]
fn unpack_workspace_subcommand_rejects_extra_argv_tokens() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"))
        .args([
            "unpack-workspace",
            dir.path().to_str().expect("utf8 temp path"),
            "unexpected-extra-arg",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run kubeclaw-coordinator unpack-workspace with an extra argv token");
    assert!(
        !output.status.success(),
        "extra argv tokens must be rejected, not silently ignored"
    );
}
