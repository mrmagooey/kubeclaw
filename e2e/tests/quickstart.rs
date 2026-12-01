//! The one-command quick start end to end (docs/specs/2026-12-01-v2-selfhost-first-run.md Q12). MANUAL: `#[ignore]` and also
//! skipped unless `KUBECLAW_E2E_QUICKSTART=1`, because it builds five images (the first cold run takes about 20 minutes with the
//! release profile) and creates, then deletes, its OWN minikube profile `kubeclaw-quickstart`. It never uses the harness's
//! `kubeclaw-e2e` profile and calls no cluster client itself: it only drives `scripts/quickstart/{up,chat,status,down}.sh`
//! (demo mode: `ANTHROPIC_API_KEY` is removed from the child environment). Run:
//!
//! ```text
//! cd e2e && KUBECLAW_E2E_QUICKSTART=1 cargo test --test quickstart -- --ignored --nocapture
//! ```
//!
//! `KUBECLAW_QUICKSTART_CARGO_PROFILE` (for example `e2e`, to reuse the e2e build cache) is passed through when set. An existing
//! `kubeclaw-quickstart` profile of the owner is DELETED by the last step, so the test refuses to start when one exists.
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// Runs a quick start script under `timeout`, demo mode; returns (exit code, stdout, stderr).
fn run(script: &str, args: &[&str], limit_secs: u32) -> (i32, String, String) {
    let path = repo_root().join("scripts/quickstart").join(script);
    let out = Command::new("timeout")
        .arg(limit_secs.to_string())
        .arg(path)
        .args(args)
        .env_remove("ANTHROPIC_API_KEY")
        .current_dir(repo_root())
        .output()
        .unwrap_or_else(|e| panic!("running {script}: {e}"));
    let (o, e) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    eprintln!(
        "---- {script} {args:?}: exit {:?}\n{o}{e}",
        out.status.code()
    );
    (out.status.code().unwrap_or(-1), o, e)
}

#[test]
#[ignore = "manual: builds five images and creates a minikube profile; run with KUBECLAW_E2E_QUICKSTART=1 --ignored"]
fn quick_start_up_chat_status_rerun_down() {
    if std::env::var("KUBECLAW_E2E_QUICKSTART").as_deref() != Ok("1") {
        eprintln!("skipped: set KUBECLAW_E2E_QUICKSTART=1 (this test builds five images and creates the minikube profile kubeclaw-quickstart)");
        return;
    }
    // status.sh exits 1 with "no minikube profile" when none exists; anything else means a profile is there.
    let (rc, _, err) = run("status.sh", &[], 300);
    assert!(
        rc == 1 && err.contains("no minikube profile"),
        "refusing to run: a kubeclaw-quickstart profile already exists (this test deletes it); run scripts/quickstart/down.sh first"
    );

    let (rc, o, e) = run("up.sh", &[], 3 * 3600);
    assert_eq!(rc, 0, "up.sh failed:\n{o}{e}");
    let up1 = format!("{o}{e}");
    assert!(
        up1.contains("storing the channel credential"),
        "the first up.sh stores the channel credential:\n{up1}"
    );

    let (rc, o, e) = run("status.sh", &[], 600);
    assert_eq!(rc, 0, "status.sh failed:\n{o}{e}");
    assert!(o.contains("demo"), "status.sh output must say demo:\n{o}");

    let (rc, o, e) = run("chat.sh", &["hello"], 900);
    assert_eq!(rc, 0, "chat.sh failed:\n{o}{e}");
    assert!(
        o.contains("hello"),
        "the fake model echoes the message:\n{o}"
    );

    // Idempotent: a second up.sh succeeds and mints and stores no new channel credential.
    let (rc, o, e) = run("up.sh", &[], 3 * 3600);
    assert_eq!(rc, 0, "second up.sh failed:\n{o}{e}");
    let up2 = format!("{o}{e}");
    assert!(
        !up2.contains("storing the channel credential"),
        "the second up.sh stored a new channel credential:\n{up2}"
    );
    assert!(
        !up2.contains("CHANNEL_CREDENTIAL="),
        "the second up.sh printed a credential line:\n{up2}"
    );
    assert!(
        up2.contains("channel credential already stored"),
        "expected the idempotent credential log line:\n{up2}"
    );

    let (rc, o, e) = run("down.sh", &[], 1800);
    assert_eq!(rc, 0, "down.sh failed:\n{o}{e}");
    // The profile is gone: status.sh says so (no minikube call from the test).
    let (rc, _, err) = run("status.sh", &[], 300);
    assert!(
        rc == 1 && err.contains("no minikube profile"),
        "the profile must be gone after down.sh: rc={rc}\n{err}"
    );
}
