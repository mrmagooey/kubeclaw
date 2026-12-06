// e2e/tests/admin_errors.rs
//
// Forgejo #22: the admin API answers every failure with one JSON body and the real `kubeclaw-admin`
// prints the server's `message` (not a generic "not found"). Driven against the deployed coordinator.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::Result;
use support::*;

const ADMIN: &str = "admin-errors-admin";
const ADMIN_PW: &str = "admin-errors-admin-password-1";

#[test]
fn cli_prints_the_servers_message_on_failure() -> Result<()> {
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let missing = format!("no-such-role-{}", std::process::id());

    // 404: a specific message (no request value in it) and the code, not the old generic "not found".
    let (ok, _out, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["role", "get", &missing, "--token", &admin.token],
        None,
    )?;
    assert!(!ok, "getting a missing role must fail");
    assert!(
        err.contains("no such role") && err.contains("not_found"),
        "the CLI prints the server's message: {err}"
    );

    // 400: the invalid verb is named in the message the server sent.
    let file = std::env::temp_dir().join(format!("kubeclaw-e2e-admin-errors-{}.json", std::process::id()));
    std::fs::write(
        &file,
        serde_json::to_vec(&serde_json::json!({
            "permissions": [{ "verb": "frobnicate", "resource": "tool:y" }]
        }))?,
    )?;
    let (ok, _out, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &["role", "put", &missing, "--file", file.to_str().unwrap(), "--token", &admin.token],
        None,
    )?;
    let _ = std::fs::remove_file(&file);
    assert!(!ok, "an invalid verb must be refused");
    assert!(
        err.contains("the verb is not valid") && err.contains("invalid_verb"),
        "the CLI prints the server's message: {err}"
    );
    Ok(())
}
