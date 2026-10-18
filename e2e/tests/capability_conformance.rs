//! The capability conformance suite (#109) against the shared reference `echo` capability: the suite runs locally in
//! `--signing-key-file` mode with the cluster's shared signing ring (the key echo verifies against via the broker) and
//! reaches echo through a port-forward. Every check passes except C12 (key rotation), which is SKIPped in that mode.
mod support;

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use anyhow::{ensure, Context, Result};
use support::*;

#[test]
fn the_reference_echo_capability_passes_the_conformance_suite() -> Result<()> {
    ensure_control_plane()?;
    let ring = shared_ring();
    wait_for_ready("capability-echo")?;
    let pf = PortForward::start("capability-echo", 8080)?;

    let keyfile = std::env::temp_dir().join(format!("kubeclaw-e2e-conformance-ring-{}.json", std::process::id()));
    std::fs::write(&keyfile, ring.to_json()?).context("write ring file")?;
    std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o600)).context("chmod ring file")?;

    let bin = conformance_capability_binary()?;
    let out = Command::new(&bin)
        .args(["--url", &format!("http://127.0.0.1:{}/mcp", pf.local_port)])
        .args(["--audience", "echo", "--signing-key-file"])
        .arg(&keyfile)
        .args(["--tool", "echo", "--arguments", r#"{"text":"hi"}"#])
        .output()
        .context("run the conformance suite")?;
    let _ = std::fs::remove_file(&keyfile);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "suite exited {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}", out.status.code());

    let skips: Vec<&str> = stdout.lines().filter(|l| l.starts_with("SKIP C12")).collect();
    ensure!(skips.len() == 1, "expected exactly one `SKIP C12` line\n{stdout}");
    for n in (1..=14).filter(|n| *n != 12) {
        let prefix = format!("PASS C{n} ");
        ensure!(stdout.lines().any(|l| l.starts_with(&prefix)), "no `{prefix}` line\n{stdout}");
    }
    ensure!(stdout.lines().filter(|l| l.starts_with("PASS ")).count() == 13, "expected 13 PASS lines\n{stdout}");
    ensure!(
        stdout.lines().last().map(str::trim) == Some("13 passed, 0 failed, 1 skipped"),
        "unexpected summary line\n{stdout}"
    );
    Ok(())
}
