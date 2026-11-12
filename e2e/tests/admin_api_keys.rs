// e2e/tests/admin_api_keys.rs
//
// Forgejo #1 against the deployed coordinator: `kubeclaw-admin api-key create`
// mints a `kcak_` key, a raw HTTP call with it as a bearer lists roles (the
// seeded admin's grants), `api-key list` never shows the plaintext, and after
// `api-key revoke` the same key is 401.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
// Compiled only by the implementer; the controller's e2e gate runs it.
mod support;

use anyhow::{bail, Result};

use support::*;

#[test]
fn cli_created_api_key_lists_roles_over_raw_http_and_revoke_makes_it_401() -> Result<()> {
    let pid = std::process::id();
    let username = format!("apikey-e2e-{pid}");
    let password = "correct-horse-battery-apikey-e2e";
    ensure_control_plane()?;
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    seed_local_admin(&database_url, &username, password)?;
    let admin_pf = PortForward::start("coordinator", 9002)?;
    let addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let binary = admin_cli_binary()?;

    let (ok, token, stderr) = run_admin_cli(
        &binary,
        &addr,
        &["login", "--username", &username, "--password-stdin"],
        Some(&format!("{password}\n")),
    )?;
    if !ok {
        bail!("login failed: {stderr}");
    }

    // Create: the plaintext is the only stdout line.
    let (ok, key, stderr) = run_admin_cli(
        &binary,
        &addr,
        &[
            "api-key",
            "create",
            "--username",
            &username,
            "--name",
            "e2e",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "api-key create: {stderr}");
    assert!(key.starts_with("kcak_"), "{key}");

    // A raw HTTP call with the key authenticates as the owner and sees the roles.
    let client = reqwest::blocking::Client::new();
    let roles = || {
        client
            .get(format!("{addr}/admin/roles"))
            .bearer_auth(&key)
            .send()
    };
    let r = roles()?;
    assert_eq!(r.status().as_u16(), 200, "the key lists roles");
    let who: serde_json::Value = client
        .get(format!("{addr}/admin/whoami"))
        .bearer_auth(&key)
        .send()?
        .json()?;
    assert_eq!(who["username"], username.as_str());

    // The CLI itself can authenticate with the key; list shows metadata but never the plaintext.
    let (ok, listing, stderr) = run_admin_cli(
        &binary,
        &addr,
        &[
            "api-key",
            "list",
            "--username",
            &username,
            "--api-key",
            &key,
        ],
        None,
    )?;
    assert!(ok, "api-key list with --api-key: {stderr}");
    assert!(!listing.contains(&key), "{listing}");
    let parsed: serde_json::Value = serde_json::from_str(&listing)?;
    let id = parsed[0]["id"]
        .as_str()
        .expect("one key")
        .to_string();

    // Revoke, then the same key is 401.
    let (ok, _, stderr) = run_admin_cli(
        &binary,
        &addr,
        &[
            "api-key",
            "revoke",
            "--username",
            &username,
            "--id",
            &id,
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "api-key revoke: {stderr}");
    assert_eq!(roles()?.status().as_u16(), 401, "a revoked key is refused");

    let _ = psql_scalar(&format!(
        r#"DELETE FROM "user" WHERE username = '{username}'"#
    ));
    Ok(())
}
