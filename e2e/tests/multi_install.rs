//! Two Helm installs in ONE cluster, one per tenant (docs/specs/2026-12-03-v2-multi-install.md). MANUAL: `#[ignore]` and also
//! skipped unless `KUBECLAW_E2E_MULTI_INSTALL=1`, because it builds the three core images (locally, never pushed) and creates,
//! then deletes, its OWN minikube profile `kubeclaw-tenants` (4 CPUs, 8 GiB: stop two shard profiles first when the host has less
//! than 12 GiB available). It never uses the harness profile and spawns no cluster client itself: it drives
//! `scripts/chart/e2e-multi-install.sh`, which installs tenant-a and tenant-b, logs in to both, checks that tenant-a's admin
//! token is refused by tenant-b and that the tenants cannot reach each other's broker, postgres and restricted-dns. Run:
//!
//! ```text
//! cd e2e && KUBECLAW_E2E_MULTI_INSTALL=1 CARGO_BUILD_JOBS=6 cargo test --test multi_install -- --ignored --nocapture
//! ```
//!
//! `KUBECLAW_MULTI_KEEP=1` keeps the profile; `KUBECLAW_MULTI_CARGO_PROFILE` selects the image cargo profile. The script refuses to
//! start when the profile already exists, and a drop guard runs its own cleanup (`--cleanup`) if the child was killed.
use std::path::PathBuf;
use std::process::Command;

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/chart/e2e-multi-install.sh")
}

/// Runs the script's own cleanup after any outcome other than success (0) or the refusal with exit 3 (a foreign profile that must
/// not be deleted), unless KUBECLAW_MULTI_KEEP=1. `timeout` is the child, so a script it had to SIGKILL shows as exit 137 (no trap
/// ran); `--cleanup` is idempotent, so running it after the script's own trap already cleaned up is harmless.
struct Cleanup(bool);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.0 {
            let _ = Command::new(script()).arg("--cleanup").status();
        }
    }
}

#[test]
#[ignore = "manual: builds three images and creates a minikube profile; run with KUBECLAW_E2E_MULTI_INSTALL=1 --ignored"]
fn two_tenants_in_one_cluster_are_isolated() {
    if std::env::var("KUBECLAW_E2E_MULTI_INSTALL").as_deref() != Ok("1") {
        eprintln!("skipped: set KUBECLAW_E2E_MULTI_INSTALL=1 (this test builds three images and creates the minikube profile kubeclaw-tenants)");
        return;
    }
    let mut guard = Cleanup(false);
    let out = Command::new("timeout")
        .arg("-k")
        .arg("30")
        .arg((3 * 3600).to_string())
        .arg(script())
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .expect("running e2e-multi-install.sh");
    let (o, e) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    let code = out.status.code();
    guard.0 =
        !matches!(code, Some(0 | 3)) && std::env::var("KUBECLAW_MULTI_KEEP").as_deref() != Ok("1");
    eprintln!("---- e2e-multi-install.sh: exit {code:?}\n{o}\n{e}");
    assert_eq!(code, Some(0), "e2e-multi-install.sh failed:\n{o}\n{e}");
    let mut at = 0;
    for marker in [
        "== tenants ready",
        "== admins ok",
        "== cross-tenant token refused",
        "== network isolation ok",
        "MULTI_E2E_OK",
    ] {
        match o[at..].find(marker) {
            Some(i) => at += i + marker.len(),
            None => panic!("marker {marker:?} missing or out of order:\n{o}\n{e}"),
        }
    }
}
