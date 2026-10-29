//! The capability conformance suite (#109) against the shared reference `echo` capability: the suite runs locally in
//! `--signing-key-file` mode with the cluster's shared signing ring (the key echo verifies against via the broker) and
//! reaches echo through a port-forward. Every check passes except C12 (key rotation), which is SKIPped in that mode, and the opt-in C17 (no `--hook`).
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;

use anyhow::{ensure, Context, Result};
use support::*;

/// Removes the key file on every exit path (`?`, failed assertions, panics).
struct KeyFile(std::path::PathBuf);
impl Drop for KeyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn the_reference_echo_capability_passes_the_conformance_suite() -> Result<()> {
    ensure_control_plane()?;
    let ring = shared_ring();
    wait_for_ready("capability-echo")?;
    let pf = PortForward::start("capability-echo", 8080)?;

    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let keyfile = KeyFile(std::env::temp_dir().join(format!(
        "kubeclaw-e2e-conformance-ring-{}-{nanos}.json",
        std::process::id()
    )));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&keyfile.0)
        .context("create ring file")?
        .write_all(ring.to_json()?.as_bytes())
        .context("write ring file")?;

    let bin = conformance_capability_binary()?;
    let out = Command::new(&bin)
        .args(["--url", &format!("http://127.0.0.1:{}/mcp", pf.local_port)])
        .args(["--audience", "echo", "--signing-key-file"])
        .arg(&keyfile.0)
        .args(["--tool", "echo", "--arguments", r#"{"text":"hi"}"#])
        .output()
        .context("run the conformance suite")?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "suite exited {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}", out.status.code());

    let skips: Vec<&str> = stdout.lines().filter(|l| l.starts_with("SKIP C12")).collect();
    ensure!(skips.len() == 1, "expected exactly one `SKIP C12` line\n{stdout}");
    ensure!(stdout.lines().any(|l| l.starts_with("SKIP C17 ")), "C17 is opt-in and must SKIP without --hook\n{stdout}");
    for n in (1..=16).chain([18]).filter(|n| *n != 12) {
        let prefix = format!("PASS C{n} ");
        ensure!(stdout.lines().any(|l| l.starts_with(&prefix)), "no `{prefix}` line\n{stdout}");
    }
    ensure!(stdout.lines().filter(|l| l.starts_with("PASS ")).count() == 16, "expected 16 PASS lines\n{stdout}");
    ensure!(
        stdout.lines().last().map(str::trim) == Some("16 passed, 0 failed, 2 skipped"),
        "unexpected summary line\n{stdout}"
    );
    Ok(())
}
