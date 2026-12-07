//! `kubeclaw-admin --url` is required for every command but `openapi --offline`; a missing one is a usage error (exit 2, clap's message)
//! raised before any client or CA is set up.

use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kubeclaw-admin"))
        .args(args)
        .env_remove("KUBECLAW_ADMIN_URL")
        .env_remove("KUBECLAW_ADMIN_TOKEN")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn kubeclaw-admin")
}

#[test]
fn a_missing_url_is_a_usage_error_before_any_setup() {
    // The CA file does not exist: the usage error must come first.
    let out = run(&[
        "--ca-file",
        "/nonexistent/ca.pem",
        "openapi",
        "--token",
        "t",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("--url <URL>") && err.contains("Usage:"),
        "{err}"
    );
    assert!(!err.contains("nonexistent"), "{err}");
}

#[test]
fn the_offline_openapi_needs_no_url_and_help_shows_no_empty_default() {
    let out = run(&["openapi", "--offline"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"openapi\""));
    let help = String::from_utf8_lossy(&run(&["--help"]).stdout).to_string();
    assert!(!help.contains("[default: ]"), "{help}");
}
