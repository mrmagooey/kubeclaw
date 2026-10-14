// e2e/tests/admin_login.rs
//
// Forgejo #2/#3 against the deployed coordinator, through the real
// `kubeclaw-admin` binary and the admin port (9002) via port-forward:
//   * `kubeclaw-admin logout` revokes the session token: the next request
//     with it is 401, a second logout is refused;
//   * six bad passwords are throttled (429 + Retry-After + JSON code), the
//     throttled attempt leaves a `throttled` audit row, and after the
//     backoff a correct login succeeds again.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`
// (a throttle backs the port-forward's source IP off for a couple of
// seconds, which would fail a concurrent suite's login). Compiled only by
// the implementer; the controller's e2e gate runs it.
mod support;

use std::time::Duration;

use anyhow::{bail, Context, Result};

use support::*;

fn login(
    binary: &std::path::Path,
    addr: &str,
    username: &str,
    password: &str,
) -> Result<(bool, String, String)> {
    run_admin_cli(
        binary,
        addr,
        &["login", "--username", username, "--password-stdin"],
        Some(&format!("{password}\n")),
    )
}

#[test]
fn logout_via_the_cli_then_the_token_is_401() -> Result<()> {
    let pid = std::process::id();
    let username = format!("login-e2e-logout-{pid}");
    let password = "correct-horse-battery-logout-e2e";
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

    let (ok, token, stderr) = login(&binary, &addr, &username, password)?;
    if !ok {
        bail!("login failed: {stderr}");
    }
    let (ok, _, stderr) = run_admin_cli(&binary, &addr, &["whoami", "--token", &token], None)?;
    assert!(ok, "positive control: the fresh token works: {stderr}");

    let (ok, out, stderr) = run_admin_cli(&binary, &addr, &["logout", "--token", &token], None)?;
    assert!(ok, "logout must succeed: {stderr}");
    assert!(out.contains("logged out"), "{out}");

    let (ok, _, stderr) = run_admin_cli(&binary, &addr, &["whoami", "--token", &token], None)?;
    assert!(!ok, "a logged-out token must be refused");
    assert!(stderr.contains("not authenticated"), "{stderr}");
    let (ok, _, _) = run_admin_cli(&binary, &addr, &["logout", "--token", &token], None)?;
    assert!(!ok, "a second logout with the revoked token is refused");
    Ok(())
}

#[test]
fn six_bad_passwords_are_throttled_audited_and_recover_after_the_backoff() -> Result<()> {
    let pid = std::process::id();
    let username = format!("login-e2e-throttle-{pid}");
    let password = "correct-horse-battery-throttle-e2e";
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
    let client = reqwest::blocking::Client::new();
    let post = |pw: &str| -> Result<reqwest::blocking::Response> {
        client
            .post(format!("{addr}/authenticate"))
            .json(&serde_json::json!({"type": "local", "username": username, "password": pw}))
            .send()
            .context("POST /authenticate")
    };

    for i in 1..=5 {
        let r = post("definitely-wrong")?;
        assert_eq!(r.status().as_u16(), 401, "failure {i} is a plain 401");
    }
    let r = post("definitely-wrong")?;
    assert_eq!(
        r.status().as_u16(),
        429,
        "the sixth bad password is throttled"
    );
    assert!(r.headers().contains_key("retry-after"));
    let body: serde_json::Value = r.json()?;
    assert_eq!(body["code"], "login_throttled");
    // Even the right password is refused while backed off.
    assert_eq!(post(password)?.status().as_u16(), 429);

    // After the backoff the correct password works (and resets the counters).
    std::thread::sleep(Duration::from_millis(1500));
    let (ok, token, stderr) = login(&binary, &addr, &username, password)?;
    assert!(ok, "login after the backoff: {stderr}");

    // The failures and the throttle are in the audit log, without the password.
    let (ok, audit, stderr) = run_admin_cli(
        &binary,
        &addr,
        &[
            "audit",
            "authz",
            "--resource",
            "admin:login",
            "--token",
            &token,
        ],
        None,
    )?;
    assert!(ok, "audit read: {stderr}");
    assert!(
        audit.contains("bad_credentials") && audit.contains("throttled"),
        "{audit}"
    );
    assert!(audit.contains(&format!("username={username}")), "{audit}");
    assert!(!audit.contains("definitely-wrong"), "{audit}");
    Ok(())
}
