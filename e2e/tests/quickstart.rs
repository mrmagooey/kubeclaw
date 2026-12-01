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
//! `kubeclaw-quickstart` profile of the owner is DELETED by the last step, so the test refuses to start when one exists. The
//! scripts run with `KUBECLAW_QUICKSTART_HOME` set to a temporary directory, so the owner's own state dir (admin password, channel
//! credential) is never read or reused, and a drop guard runs `down.sh` on every exit path, a panic included, once the test has
//! started creating the profile.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .expect("repo root")
}

/// Runs a quick start script under `timeout -k 30`, demo mode, with its own state dir; returns (exit code, stdout, stderr).
fn run(home: &Path, script: &str, args: &[&str], limit_secs: u32) -> (i32, String, String) {
    let path = repo_root().join("scripts/quickstart").join(script);
    let out = Command::new("timeout")
        .arg("-k")
        .arg("30")
        .arg(limit_secs.to_string())
        .arg(path)
        .args(args)
        .env_remove("ANTHROPIC_API_KEY")
        .env("KUBECLAW_QUICKSTART_HOME", home)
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

/// Removes what this test created, whatever way it ends. `created` is set only once the test is about to run `up.sh`, after the
/// refusal check proved there was no profile, so a profile that was not ours is never deleted here.
struct Cleanup {
    home: PathBuf,
    created: bool,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.created {
            // Nothing here may panic: drop can run during an unwind, where a second panic aborts the process.
            let script =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/quickstart/down.sh");
            let st = Command::new("timeout")
                .arg("-k")
                .arg("30")
                .arg("1800")
                .arg(&script)
                .env_remove("ANTHROPIC_API_KEY")
                .env("KUBECLAW_QUICKSTART_HOME", &self.home)
                .status();
            match st {
                Ok(s) if s.success() => {}
                other => {
                    let _ = writeln!(std::io::stderr(), "cleanup: down.sh did not succeed ({other:?}); delete the profile yourself: minikube delete -p kubeclaw-quickstart");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[test]
#[ignore = "manual: builds five images and creates a minikube profile; run with KUBECLAW_E2E_QUICKSTART=1 --ignored"]
fn quick_start_up_chat_status_rerun_down() {
    if std::env::var("KUBECLAW_E2E_QUICKSTART").as_deref() != Ok("1") {
        eprintln!("skipped: set KUBECLAW_E2E_QUICKSTART=1 (this test builds five images and creates the minikube profile kubeclaw-quickstart)");
        return;
    }
    let home = std::env::temp_dir().join(format!("kc-quickstart-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&home).expect("temp state dir");
    let mut guard = Cleanup {
        home: home.clone(),
        created: false,
    };
    // status.sh exits 1 with "no minikube profile" when none exists; anything else means a profile is there.
    let (rc, _, err) = run(&home, "status.sh", &[], 300);
    assert!(
        rc == 1 && err.contains("no minikube profile"),
        "refusing to run: a kubeclaw-quickstart profile already exists (this test deletes it); run scripts/quickstart/down.sh first"
    );

    guard.created = true;
    let (rc, o, e) = run(&home, "up.sh", &[], 3 * 3600);
    assert_eq!(rc, 0, "up.sh failed:\n{o}{e}");
    let up1 = format!("{o}{e}");
    assert!(
        up1.contains("storing the channel credential"),
        "the first up.sh stores the channel credential:\n{up1}"
    );

    let (rc, o, e) = run(&home, "status.sh", &[], 600);
    assert_eq!(rc, 0, "status.sh failed:\n{o}{e}");
    assert!(o.contains("demo"), "status.sh output must say demo:\n{o}");

    let (rc, o, e) = run(&home, "chat.sh", &["hello"], 900);
    assert_eq!(rc, 0, "chat.sh failed:\n{o}{e}");
    assert!(
        o.contains("hello"),
        "the fake model echoes the message:\n{o}"
    );

    // Idempotent: a second up.sh succeeds and mints and stores no new channel credential.
    let (rc, o, e) = run(&home, "up.sh", &[], 3 * 3600);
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

    let (rc, o, e) = run(&home, "down.sh", &[], 1800);
    assert_eq!(rc, 0, "down.sh failed:\n{o}{e}");
    // The profile is gone: status.sh says so (no minikube call from the test).
    let (rc, _, err) = run(&home, "status.sh", &[], 300);
    assert!(
        rc == 1 && err.contains("no minikube profile"),
        "the profile must be gone after down.sh: rc={rc}\n{err}"
    );
}
