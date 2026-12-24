//! Seeding without a pod per call (docs/specs/2026-10-27-v2-test-speed.md D13, section 5.3): the host-built `kubeclaw-coordinator`
//! runs `seed-e2e-fixture` against ONE postgres port-forward per process. `KUBECLAW_ALLOW_SEED_FIXTURE=1` is set on the child only;
//! the coordinator Deployment is unchanged, so the production seed gate stays closed.
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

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

/// The `CHANNEL_CREDENTIAL=` line the seed subcommand prints. Leading whitespace is tolerated (log capture may indent a line); an empty
/// value is an error, never a credential.
pub fn credential_from_logs(logs: &str) -> Result<String> {
    logs.lines()
        .find_map(|l| l.trim_start().strip_prefix("CHANNEL_CREDENTIAL="))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("seed-e2e-fixture produced no CHANNEL_CREDENTIAL= line: {logs}"))
}

/// A retry recreates the shared port-forward only when it is actually dead (child exited, or its port refuses a connection); a slow or
/// failing seed on a healthy forward must not kill the forward a parallel seed is using.
pub fn forward_needs_recreate(child_exited: bool, port_connects: bool) -> bool {
    child_exited || !port_connects
}

/// How long one host seed child may run before it is killed and counted as a transient failure (the old pod path polled 120 s).
const SEED_DEADLINE: Duration = Duration::from_secs(60);

/// `coordinator_binary()` runs `cargo build` on every call; build once per test process.
fn coordinator_binary_cached() -> Result<std::path::PathBuf> {
    static BIN: OnceLock<std::result::Result<std::path::PathBuf, String>> = OnceLock::new();
    BIN.get_or_init(|| coordinator_binary().map_err(|e| format!("{e:#}")))
        .clone()
        .map_err(|e| anyhow!(e))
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
fn seed_pg_url() -> Result<String> {
    let mut g = SEED_PF.lock().unwrap_or_else(|p| p.into_inner());
    if g.as_mut().is_some_and(|pf| pf.is_dead()) {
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
    Ok(super::pg_url_host(g.as_ref().unwrap().local_port))
}

/// Runs the child to completion or `SEED_DEADLINE`; on expiry it is killed and reaped and the text says so as a transient failure.
fn run_with_deadline(bin: &std::path::Path, argv: &[String]) -> Result<(bool, String)> {
    let mut child = Command::new(bin)
        .args(argv)
        // The production gate stays closed everywhere else: this variable exists in this child's environment only.
        .env("KUBECLAW_ALLOW_SEED_FIXTURE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn the host kubeclaw-coordinator seed-e2e-fixture")?;
    let drain = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    };
    let (o, e) = (
        drain(Box::new(child.stdout.take().unwrap())),
        drain(Box::new(child.stderr.take().unwrap())),
    );
    let deadline = Instant::now() + SEED_DEADLINE;
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut text = format!(
        "{}{}",
        o.join().unwrap_or_default(),
        e.join().unwrap_or_default()
    );
    if timed_out {
        text.push_str(&format!(
            "\nseed-e2e-fixture timed out after {}s (connection timed out)",
            SEED_DEADLINE.as_secs()
        ));
    }
    Ok((status.is_some_and(|s| s.success()), text))
}

/// Runs `args` (the argv `seed_e2e_fixture*` already builds, carrying the in-cluster URL) on the host and returns the channel credential.
/// The transient-pg-connect retry (3 x 2 s) is kept; a retry recreates the port-forward only if it is dead.
pub(super) fn run_seed_on_host(args: &[String]) -> Result<String> {
    const ATTEMPTS: usize = 3;
    let bin = coordinator_binary_cached()?;
    let mut last = String::new();
    for attempt in 1..=ATTEMPTS {
        let url = seed_pg_url()?;
        let (ok, text) = run_with_deadline(&bin, &host_seed_argv(args, &url))?;
        if ok {
            return credential_from_logs(&text);
        }
        let transient =
            is_transient_pg_connect_error(&text) || text.contains("(connection timed out)");
        if !transient {
            bail!(
                "seed-e2e-fixture failed: {text}\nhint: the host binary is built from this worktree and runs no migrations; after a schema \
                 change, rebuild the coordinator image and restart the coordinator before seeding"
            );
        }
        last = text;
        if attempt < ATTEMPTS {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
    bail!("seed-e2e-fixture failed after {ATTEMPTS} attempts (Postgres unreachable): {last}")
}
