//! Seeding without a pod per call (docs/specs/2026-10-27-v2-test-speed.md D13, section 5.3): the host-built `kubeclaw-coordinator`
//! runs `seed-e2e-fixture` against ONE postgres port-forward per process. `KUBECLAW_ALLOW_SEED_FIXTURE=1` is set on the child only;
//! the coordinator Deployment is unchanged, so the production seed gate stays closed.
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

use super::{coordinator_binary, is_transient_pg_connect_error, PortForward};

/// Returns `args` with the value after `--database-url` replaced by `host_database_url`; nothing else changes.
pub fn host_seed_argv(args: &[String], host_database_url: &str) -> Vec<String> {
    let mut out = args.to_vec();
    if let Some(i) = out.iter().position(|a| a == "--database-url") {
        if let Some(v) = out.get_mut(i + 1) {
            *v = host_database_url.to_string();
        }
    }
    out
}

/// The `CHANNEL_CREDENTIAL=` line the seed subcommand prints.
pub fn credential_from_logs(logs: &str) -> Result<String> {
    logs.lines()
        .find_map(|l| l.trim_start().strip_prefix("CHANNEL_CREDENTIAL="))
        .map(|s| s.trim().to_string())
        .ok_or_else(|| anyhow!("seed-e2e-fixture produced no CHANNEL_CREDENTIAL= line: {logs}"))
}

/// `coordinator_binary()` runs `cargo build` on every call; build once per test process.
fn coordinator_binary_cached() -> Result<std::path::PathBuf> {
    static BIN: OnceLock<std::result::Result<std::path::PathBuf, String>> = OnceLock::new();
    BIN.get_or_init(|| coordinator_binary().map_err(|e| format!("{e:#}"))).clone().map_err(|e| anyhow!(e))
}

static SEED_PF: Mutex<Option<PortForward>> = Mutex::new(None);
static SEED_PF_PID: AtomicU32 = AtomicU32::new(0);

extern "C" fn kill_seed_port_forward() {
    let pid = SEED_PF_PID.load(Ordering::SeqCst);
    if pid != 0 {
        // SAFETY: kill(2) on a pid we spawned; failure (already gone) is ignored. Statics are not dropped at exit, so this is the guard.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
}

/// The host URL of the single postgres port-forward, (re)creating it when asked (the previous one died).
fn seed_pg_url(recreate: bool) -> Result<String> {
    let mut g = SEED_PF.lock().unwrap_or_else(|p| p.into_inner());
    if recreate {
        *g = None; // PortForward::drop kills the dead child
    }
    if g.is_none() {
        let pf = PortForward::start("postgres", 5432)?;
        SEED_PF_PID.store(pf.pid(), Ordering::SeqCst);
        static ATEXIT: OnceLock<()> = OnceLock::new();
        ATEXIT.get_or_init(|| unsafe {
            libc::atexit(kill_seed_port_forward);
        });
        *g = Some(pf);
    }
    Ok(format!("postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw", g.as_ref().unwrap().local_port))
}

/// Runs `args` (the argv `seed_e2e_fixture*` already builds, carrying the in-cluster URL) on the host and returns the channel credential.
/// The transient-pg-connect retry (3 x 2 s) is kept; a transient failure recreates the port-forward once.
pub(super) fn run_seed_on_host(args: &[String]) -> Result<String> {
    const ATTEMPTS: usize = 3;
    let bin = coordinator_binary_cached()?;
    let mut last = String::new();
    for attempt in 1..=ATTEMPTS {
        let url = seed_pg_url(attempt == 2)?;
        let argv = host_seed_argv(args, &url);
        let out = Command::new(&bin)
            .args(&argv)
            // The production gate stays closed everywhere else: this variable exists in this child's environment only.
            .env("KUBECLAW_ALLOW_SEED_FIXTURE", "1")
            .stdin(Stdio::null())
            .output()
            .context("failed to spawn the host kubeclaw-coordinator seed-e2e-fixture")?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if out.status.success() {
            return credential_from_logs(&text);
        }
        if !is_transient_pg_connect_error(&text) {
            bail!("seed-e2e-fixture failed: {text}");
        }
        last = text;
        if attempt < ATTEMPTS {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    bail!("seed-e2e-fixture failed after {ATTEMPTS} attempts (Postgres unreachable): {last}")
}
