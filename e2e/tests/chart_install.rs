//! The Helm chart installed end to end (docs/specs/2026-12-02-v2-release-chart.md). MANUAL: `#[ignore]` and also skipped unless
//! `KUBECLAW_E2E_CHART=1`, because it builds the three core images (broker, coordinator, operator; locally, never pushed) and
//! creates, then deletes, its OWN minikube profile `kubeclaw-chart`. It never uses the harness profile and spawns no cluster
//! client itself: it drives `scripts/chart/e2e-install.sh`, which installs the chart, checks the five Deployments, the bootstrap
//! hook, an admin login and an upgrade. Run:
//!
//! ```text
//! cd e2e && KUBECLAW_E2E_CHART=1 CARGO_BUILD_JOBS=6 cargo test --test chart_install -- --ignored --nocapture
//! ```
//!
//! `KUBECLAW_CHART_KEEP=1` keeps the profile; `KUBECLAW_CHART_CARGO_PROFILE` selects the image cargo profile. The script refuses to
//! start when the profile already exists, and a drop guard runs its own cleanup (`--cleanup`) if the child was killed.
use std::path::PathBuf;
use std::process::Command;

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/chart/e2e-install.sh")
}

/// Runs the script's own cleanup after any outcome other than success (0) or the refusal with exit 3 (a foreign profile that must
/// not be deleted), unless KUBECLAW_CHART_KEEP=1. `timeout` is the child, so a script it had to SIGKILL shows as exit 137 (no trap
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
#[ignore = "manual: builds three images and creates a minikube profile; run with KUBECLAW_E2E_CHART=1 --ignored"]
fn helm_chart_installs_seeds_the_admin_and_upgrades() {
    if std::env::var("KUBECLAW_E2E_CHART").as_deref() != Ok("1") {
        eprintln!("skipped: set KUBECLAW_E2E_CHART=1 (this test builds three images and creates the minikube profile kubeclaw-chart)");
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
        .expect("running e2e-install.sh");
    let (o, e) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    let code = out.status.code();
    guard.0 =
        !matches!(code, Some(0 | 3)) && std::env::var("KUBECLAW_CHART_KEEP").as_deref() != Ok("1");
    eprintln!("---- e2e-install.sh: exit {code:?}\n{o}\n{e}");
    assert_eq!(code, Some(0), "e2e-install.sh failed:\n{o}\n{e}");
    let mut at = 0;
    for marker in ["== hook ok", "== login ok", "== upgrade ok", "CHART_E2E_OK"] {
        match o[at..].find(marker) {
            Some(i) => at += i + marker.len(),
            None => panic!("marker {marker:?} missing or out of order:\n{o}\n{e}"),
        }
    }
}
