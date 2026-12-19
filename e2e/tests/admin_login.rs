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
//   * cycle C (`/v1/session`, `/v1/password`, `/v1/audit`): login, `session show`, changing one's own password ends the old session,
//     the new password logs in, and `audit mine` lists the change.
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

/// Forgets the loopback address's login failures when dropped (`support::forget_loopback_login_failures`).
struct ForgetLoopbackFailures;

impl Drop for ForgetLoopbackFailures {
    fn drop(&mut self) {
        if let Err(e) = forget_loopback_login_failures() {
            eprintln!("admin_login: could not forget the loopback login failures: {e:#}");
        }
    }
}

#[test]
fn six_bad_passwords_are_throttled_audited_and_recover_after_the_backoff() -> Result<()> {
    let pid = std::process::id();
    let username = format!("login-e2e-throttle-{pid}");
    let password = "correct-horse-battery-throttle-e2e";
    ensure_control_plane()?;
    // Every login arrives through a port-forward, so the limiter's `ip:127.0.0.1` key holds the failures of every earlier file on
    // the cluster (never reset by a success, kept across restarts). This test counts from zero, so it starts from a clean key, and
    // leaves none of its own five failures behind for the files after it.
    forget_loopback_login_failures()?;
    let _forget = ForgetLoopbackFailures;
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
            .post(format!("{addr}/v1/session"))
            .json(&serde_json::json!({"type": "local", "username": username, "password": pw}))
            .send()
            .context("POST /v1/session")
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

#[test]
fn session_show_then_own_password_change_ends_the_session_and_the_audit_lists_it() -> Result<()> {
    let pid = std::process::id();
    let username = format!("login-e2e-pw-{pid}");
    let (password, new_password) = (
        "correct-horse-battery-own-e2e",
        "another-horse-battery-own-e2e",
    );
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
    assert!(ok, "login: {stderr}");
    let (ok, shown, stderr) = run_admin_cli(
        &binary,
        &addr,
        &["session", "show", "--token", &token],
        None,
    )?;
    assert!(ok, "session show: {stderr}");
    let session: serde_json::Value = serde_json::from_str(&shown)?;
    assert_eq!(session["user"]["username"], username.as_str(), "{shown}");
    assert_eq!(session["credential"]["kind"], "session", "{shown}");
    assert_eq!(
        session["is_operator"], true,
        "the seeded admin holds admin:*: {shown}"
    );
    assert!(
        session["expires_at"].is_string() && session["features"].is_object(),
        "{shown}"
    );

    let (ok, _, stderr) = run_admin_cli(
        &binary,
        &addr,
        &["password", "change", "--token", &token],
        Some(&format!("{password}\n{new_password}\n")),
    )?;
    assert!(ok, "password change: {stderr}");
    let (ok, _, stderr) = run_admin_cli(
        &binary,
        &addr,
        &["session", "show", "--token", &token],
        None,
    )?;
    assert!(
        !ok && stderr.contains("not authenticated"),
        "the old session is dead: {stderr}"
    );
    // No bad-password login here: failures count against the source IP and are
    // never reset by a success, so one would push the throttle test's fifth
    // failure over the limit when both run from the same port-forward IP.
    let (ok, fresh, stderr) = login(&binary, &addr, &username, new_password)?;
    assert!(ok, "login with the new password: {stderr}");
    let (ok, mine, stderr) =
        run_admin_cli(&binary, &addr, &["audit", "mine", "--token", &fresh], None)?;
    assert!(ok, "audit mine: {stderr}");
    assert!(
        mine.contains("changed own password") && mine.contains(&format!("user:{username}")),
        "{mine}"
    );
    assert!(
        !mine.contains(new_password) && !mine.contains(password),
        "no password in the audit"
    );
    Ok(())
}
