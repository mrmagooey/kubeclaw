//! The real `kubeclaw-broker` binary: backend selection and catalog secret refs are validated at startup and fail
//! closed. A positive control proves the negative cases are not failing for an unrelated reason.
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

enum Outcome {
    Exited { success: bool, stderr: String },
    StillRunning,
}

/// Starts the broker with a throwaway keyring and `catalog`, and reports whether it exits within `window`.
fn run_for(extra_env: &[(&str, &str)], catalog: &str, window: Duration) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    let catalog_path = dir.path().join("catalog.json");
    std::fs::write(&catalog_path, catalog).unwrap();
    let keyring = dir.path().join("keyring.json");
    let init = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .arg("init-keyring")
        .arg(&keyring)
        .output()
        .unwrap();
    assert!(init.status.success(), "init-keyring failed");
    let mut child = Command::new(env!("CARGO_BIN_EXE_kubeclaw-broker"))
        .env("KUBECLAW_CATALOG_PATH", &catalog_path)
        .env("KUBECLAW_KEYRING_PATH", &keyring)
        .env("KUBECLAW_SECRETS_DIR", dir.path())
        .env("KUBECLAW_BROKER_BIND", "127.0.0.1:0")
        .envs(extra_env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kubeclaw-broker");
    let deadline = Instant::now() + window;
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            return Outcome::Exited {
                success: st.success(),
                stderr,
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Outcome::StillRunning;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

const EMPTY_CATALOG: &str = r#"{"entries":[]}"#;

fn assert_refuses(extra_env: &[(&str, &str)], catalog: &str, needle: &str) {
    match run_for(extra_env, catalog, Duration::from_secs(20)) {
        Outcome::Exited { success, stderr } => {
            assert!(!success, "expected a non-zero exit");
            assert!(
                stderr.contains(needle),
                "stderr should mention {needle:?}: {stderr}"
            );
        }
        Outcome::StillRunning => panic!("the broker must refuse to start, but it kept running"),
    }
}

#[test]
fn positive_control_the_file_backend_with_a_zero_cache_ttl_starts() {
    let out = run_for(
        &[
            ("KUBECLAW_SECRET_BACKEND", "file"),
            ("KUBECLAW_SECRET_CACHE_SECONDS", "0"),
        ],
        EMPTY_CATALOG,
        Duration::from_secs(3),
    );
    match out {
        Outcome::StillRunning => {}
        Outcome::Exited { stderr, .. } => panic!("the broker should have started: {stderr}"),
    }
}

#[test]
fn an_unknown_backend_is_refused() {
    assert_refuses(
        &[("KUBECLAW_SECRET_BACKEND", "etcd")],
        EMPTY_CATALOG,
        "KUBECLAW_SECRET_BACKEND",
    );
}

#[test]
fn an_empty_backend_value_is_refused_not_treated_as_unset() {
    assert_refuses(
        &[("KUBECLAW_SECRET_BACKEND", "")],
        EMPTY_CATALOG,
        "KUBECLAW_SECRET_BACKEND",
    );
}

#[test]
fn a_bad_cache_ttl_is_refused() {
    for bad in ["abc", "-1", "", "99999"] {
        assert_refuses(
            &[("KUBECLAW_SECRET_CACHE_SECONDS", bad)],
            EMPTY_CATALOG,
            "KUBECLAW_SECRET_CACHE_SECONDS",
        );
    }
}

#[test]
fn backends_whose_implementation_has_not_landed_refuse_to_start_rather_than_fall_back_to_files() {
    // The kubernetes backend landed in Task 2 (tests/k8s_backend_boot.rs); vault is still pending.
    assert_refuses(
        &[("KUBECLAW_SECRET_BACKEND", "vault")],
        EMPTY_CATALOG,
        "not available in this build",
    );
}

#[test]
fn a_malformed_external_catalog_ref_is_refused_at_startup_naming_the_entry() {
    let traversal = r#"{"entries":[{"id":"x","host":"h.example.com","port":443,"position":"header",
        "base_url_envs":{},"credential_ref":{"kind":"vault","path":"kv/../sys","field":"f"}}]}"#;
    assert_refuses(&[], traversal, "catalog entry 'x'");
    let bad_k8s = r#"{"entries":[{"id":"y","host":"h.example.com","port":443,"position":"header",
        "base_url_envs":{},"credential_ref":{"kind":"k8s","name":"Not_A_Name","key":"k"}}]}"#;
    assert_refuses(&[], bad_k8s, "catalog entry 'y'");
}
