// e2e/tests/admin_read_only.rs
//
// Forgejo #13/#23: a read-only operator (`read admin:roles`) can list roles through the real
// `kubeclaw-admin` CLI but cannot create one (the CLI prints the grant AND the verb), and a role
// naming a misspelt admin resource is refused with the canonical list.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use anyhow::{bail, Result};
use support::*;

const ADMIN: &str = "admin-readonly-admin";
const ADMIN_PW: &str = "admin-readonly-admin-password-1";
const OPERATOR: &str = "readonly-operator";
const OPERATOR_PW: &str = "readonly-operator-password-1";
const ROLE: &str = "readonly-roles-viewer";

fn write_json(name: &str, v: serde_json::Value) -> Result<std::path::PathBuf> {
    let p = std::env::temp_dir().join(format!("kubeclaw-e2e-{name}-{}.json", std::process::id()));
    std::fs::write(&p, serde_json::to_vec(&v)?)?;
    Ok(p)
}

#[test]
fn read_only_operator_lists_roles_but_cannot_create_one() -> Result<()> {
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let cli = |args: &[&str], stdin: Option<&str>| run_admin_cli(&admin.binary, &admin.addr, args, stdin);
    let tok = admin.token.as_str();

    // Idempotent re-run: clear leftovers (failures are fine).
    let _ = cli(&["binding", "delete", "--role", ROLE, "--subject-kind", "user", "--subject", OPERATOR, "--token", tok], None);
    let _ = cli(&["role", "delete", ROLE, "--token", tok], None);
    let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{OPERATOR}'"#));

    // A typo is refused up front, naming the canonical list.
    let typo = write_json("readonly-typo", serde_json::json!({
        "permissions": [{ "verb": "read", "resource": "admin:channel-instances" }]
    }))?;
    let (ok, _o, err) = cli(&["role", "put", ROLE, "--file", typo.to_str().unwrap(), "--token", tok], None)?;
    let _ = std::fs::remove_file(&typo);
    assert!(!ok, "an unknown admin resource must be refused");
    assert!(err.contains("admin:channel_instances"), "the message names the canonical list: {err}");

    // The real read-only role, bound to a new local user.
    let good = write_json("readonly-role", serde_json::json!({
        "permissions": [{ "verb": "read", "resource": "admin:roles" }]
    }))?;
    let (ok, _o, err) = cli(&["role", "put", ROLE, "--file", good.to_str().unwrap(), "--token", tok], None)?;
    let _ = std::fs::remove_file(&good);
    if !ok {
        bail!("role put failed: {err}");
    }
    let (ok, _o, err) = cli(&["user", "create", "--username", OPERATOR, "--password-stdin", "--token", tok], Some(&format!("{OPERATOR_PW}\n")))?;
    if !ok {
        bail!("user create failed: {err}");
    }
    let (ok, _o, err) = cli(&["binding", "create", "--role", ROLE, "--subject-kind", "user", "--subject", OPERATOR, "--token", tok], None)?;
    if !ok {
        bail!("binding create failed: {err}");
    }

    let (ok, op_token, err) = cli(&["login", "--username", OPERATOR, "--password-stdin"], Some(&format!("{OPERATOR_PW}\n")))?;
    if !ok {
        bail!("operator login failed: {err}");
    }

    // Read works.
    let (ok, out, err) = cli(&["role", "list", "--token", &op_token], None)?;
    assert!(ok, "a `read admin:roles` holder can list roles: {err}");
    assert!(out.contains(ROLE), "the listing includes the role: {out}");

    // Mutation is refused and the message names grant and verb.
    let probe = write_json("readonly-probe", serde_json::json!({ "permissions": [] }))?;
    let (ok, _o, err) = cli(&["role", "put", "readonly-probe", "--file", probe.to_str().unwrap(), "--token", &op_token], None)?;
    let _ = std::fs::remove_file(&probe);
    assert!(!ok, "a read-only operator must not create a role");
    assert!(err.contains("admin admin:roles"), "the 403 names the verb and grant: {err}");

    // Cleanup.
    let _ = cli(&["binding", "delete", "--role", ROLE, "--subject-kind", "user", "--subject", OPERATOR, "--token", tok], None);
    let _ = cli(&["role", "delete", ROLE, "--token", tok], None);
    let _ = psql_scalar(&format!(r#"DELETE FROM "user" WHERE username = '{OPERATOR}'"#));
    Ok(())
}
