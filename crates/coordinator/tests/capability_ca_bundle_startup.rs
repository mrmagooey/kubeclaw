//! A bad `KUBECLAW_CAPABILITY_CA_BUNDLE` stops the coordinator at startup naming the variable and the path; a good one
//! gets past that step (spec §11, invariant 11). Runs the real binary with the minimum environment and NO database:
//! the bundle is read right after the config and before the DB connect, so the second half of the test sees the
//! database error instead.
use std::process::Command;

fn run(bundle: Option<&std::path::Path>) -> (bool, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kubeclaw-coordinator"));
    cmd.env_clear()
        .env("KUBECLAW_DATABASE_URL", "postgres://u:p@127.0.0.1:1/k")
        .env("KUBECLAW_NAMESPACE", "kubeclaw-test")
        .env("KUBECLAW_CATALOG_PATH", "/nonexistent/catalog.json")
        .env("KUBECLAW_KEYRING_PATH", "/nonexistent/keyring.json")
        .env(
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL",
            "http://broker.invalid/anthropic",
        )
        .env("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1")
        .env("KUBECLAW_WORKSPACE_INIT_IMAGE", "img")
        .env("KUBECLAW_GRPC_BIND", "127.0.0.1:0")
        .env("KUBECLAW_BLOB_BIND", "127.0.0.1:0")
        .env("KUBECLAW_ADMIN_BIND", "127.0.0.1:0")
        .env("KUBECLAW_GATEWAY_BIND", "127.0.0.1:0");
    if let Some(p) = bundle {
        cmd.env("KUBECLAW_CAPABILITY_CA_BUNDLE", p);
    }
    let out = cmd.output().expect("spawn kubeclaw-coordinator");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_missing_empty_or_garbage_bundle_exits_nonzero_naming_the_variable_and_a_valid_one_passes_that_step(
) {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.pem");
    let empty = dir.path().join("empty.pem");
    let garbage = dir.path().join("garbage.pem");
    std::fs::write(&empty, "").unwrap();
    std::fs::write(&garbage, "not pem").unwrap();
    let garbage_der = dir.path().join("garbage-der.pem");
    std::fs::write(
        &garbage_der,
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    for (what, path) in [
        ("missing", &missing),
        ("empty", &empty),
        ("garbage", &garbage),
        ("garbage DER", &garbage_der),
    ] {
        let (ok, stderr) = run(Some(path));
        assert!(!ok, "{what}");
        assert!(
            stderr.contains("KUBECLAW_CAPABILITY_CA_BUNDLE"),
            "{what}: {stderr}"
        );
        assert!(
            stderr.contains(&path.display().to_string()),
            "{what}: {stderr}"
        );
    }
    // Positive control: a valid bundle gets PAST the bundle step -- the process then dies connecting to the database
    // (nothing listens on port 1), and the error does NOT name the bundle variable.
    let rcgen::CertifiedKey { cert, .. } =
        rcgen::generate_simple_self_signed(vec!["a.test".into()]).unwrap();
    let good = dir.path().join("good.pem");
    std::fs::write(&good, cert.pem()).unwrap();
    let (ok, stderr) = run(Some(&good));
    assert!(!ok);
    assert!(
        !stderr.contains("KUBECLAW_CAPABILITY_CA_BUNDLE"),
        "{stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("postgres") || stderr.contains("connect"),
        "expected the DB connect error: {stderr}"
    );
    // And unset behaves exactly like the good bundle (today's client).
    let (ok, stderr) = run(None);
    assert!(
        !ok && !stderr.contains("KUBECLAW_CAPABILITY_CA_BUNDLE"),
        "{stderr}"
    );
}
