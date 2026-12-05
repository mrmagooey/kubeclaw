// e2e/tests/delegated_access.rs
//
// Delegated access, build step 1 (docs/specs/2026-12-05-v2-delegated-access.md) on the real cluster, through the real
// `kubeclaw-admin access-grant ...` CLI and the admin listener: an operator lets one user read another user's usage, the delegate
// sees the target in `GET /v1/delegated/users` and reads `GET /v1/delegated/usage?user=`, the target sees the grant in
// `GET /v1/access-grants/mine`, and a revoke ends the access at the next request (404, the same body as an unknown user).
//
// What only a cluster shows: the migration (`access_grant`, `"user".integration`) and the new routes on the deployed coordinator, with
// real sessions and a real API key (refused 403 `session_required` on the delegated routes).
//
// Requires a cluster built from this branch (migration 0102). The usage rows are inserted directly (no model request is made) and
// removed again; the users stay (users are never deleted), their grants are swept before and after.
mod support;

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ADMIN: &str = "delegated-admin";
const ADMIN_PW: &str = "delegated-admin-password-1";
const DELEGATE: &str = "delegated-alice";
const TARGET: &str = "delegated-bob";
const PW: &str = "delegated-user-password-1";
const MODEL: &str = "e2e-delegated-model";

fn op(admin: &AdminSession, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, stdin)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

/// `kubeclaw-admin <args>` that is expected to fail: the stderr text.
fn op_fails(admin: &AdminSession, args: &[&str]) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, _, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
    ensure!(!ok, "kubeclaw-admin {args:?} should have failed");
    Ok(err)
}

fn sweep() {
    let users = format!("(SELECT id FROM \"user\" WHERE username IN ('{DELEGATE}', '{TARGET}'))");
    for sql in [
        format!("DELETE FROM access_grant WHERE delegate_id IN {users} OR target_id IN {users}"),
        format!("DELETE FROM llm_usage_daily WHERE model = '{MODEL}'"),
        format!(
            "UPDATE \"user\" SET integration = false WHERE username IN ('{DELEGATE}', '{TARGET}')"
        ),
        format!("DELETE FROM admin_api_key WHERE user_id IN {users}"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("delegated_access cleanup failed ({sql}): {e:#}");
        }
    }
}

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        sweep();
    }
}

/// Creates the user when it does not exist (users are never deleted, so a re-run finds it) and sets its password.
fn ensure_user(admin: &AdminSession, name: &str) -> Result<()> {
    let exists = psql_scalar(&format!(
        "SELECT count(*) FROM \"user\" WHERE username = '{name}'"
    ))? != "0";
    if !exists {
        op(
            admin,
            &["user", "create", "--username", name, "--password-stdin"],
            Some(&format!("{PW}\n")),
        )?;
    }
    op(
        admin,
        &["user", "set-password", "--username", name],
        Some(&format!("{PW}\n")),
    )?;
    Ok(())
}

#[test]
fn a_delegate_reads_the_targets_usage_until_the_grant_is_revoked() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    sweep();
    let _guard = Guard;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    for name in [DELEGATE, TARGET] {
        ensure_user(&admin, name)?;
    }
    let delegate = admin_login_waiting_out_throttle(&admin.binary, &admin.addr, DELEGATE, PW)?;
    let target = admin_login_waiting_out_throttle(&admin.binary, &admin.addr, TARGET, PW)?;
    let target_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{TARGET}'"
    ))?;
    psql_scalar(&format!(
        "INSERT INTO llm_usage_daily (day, principal, channel_key, model, source, calls, unpriced_calls, input_tokens, cache_creation_tokens, \
         cache_read_tokens, output_tokens, cost_microusd) VALUES ((now() AT TIME ZONE 'UTC')::date, '{target_id}', '', '{MODEL}', 'turn', 2, 0, 30, 0, 0, 70, 1500000) \
         ON CONFLICT (day, principal, channel_key, model, source) DO NOTHING"
    ))?;

    let http = reqwest::blocking::Client::new();
    let get = |token: &str, path: &str| -> Result<(u16, Value)> {
        let resp = http
            .get(format!("{}{path}", admin.addr))
            .bearer_auth(token)
            .timeout(Duration::from_secs(30))
            .send()
            .with_context(|| format!("admin listener {path}"))?;
        let status = resp.status().as_u16();
        Ok((status, resp.json().unwrap_or(Value::Null)))
    };

    // 1. No grant yet: no targets, and the target's usage is a 404.
    let (status, users) = get(&delegate, "/v1/delegated/users")?;
    ensure!(
        status == 200 && users["items"] == json!([]),
        "no grant, no targets: {status} {users}"
    );
    let (status, hidden) = get(&delegate, &format!("/v1/delegated/usage?user={TARGET}"))?;
    ensure!(status == 404, "usage without a grant: {status} {hidden}");

    // 2. The operator grants usage_read through the CLI.
    let grant: Value = serde_json::from_str(&op(
        &admin,
        &[
            "access-grant",
            "create",
            "--delegate",
            DELEGATE,
            "--target",
            TARGET,
            "--scope",
            "usage_read",
            "--reason",
            "e2e",
            "--ttl-hours",
            "1",
        ],
        None,
    )?)?;
    let grant_id = grant["id"].as_str().context("grant id")?.to_string();
    ensure!(
        grant["active"] == true
            && grant["scopes"] == json!(["usage_read"])
            && grant["expires_at"].is_string(),
        "{grant}"
    );

    // 3. The delegate sees the target, and its usage with the user label.
    let (status, users) = get(&delegate, "/v1/delegated/users")?;
    ensure!(
        status == 200
            && users["items"][0]["user"]["username"] == TARGET
            && users["items"][0]["scopes"] == json!(["usage_read"]),
        "the delegate's targets: {status} {users}"
    );
    let (status, usage) = get(&delegate, &format!("/v1/delegated/usage?user={TARGET}"))?;
    ensure!(
        status == 200
            && usage["user"]["username"] == TARGET
            && usage["by_model"][0]["key"] == MODEL
            && usage["by_model"][0]["output_tokens"] == 70
            && usage["by_model"][0]["cost_usd"] == "1.50",
        "the delegated usage: {status} {usage}"
    );
    // An unknown user and a user without a grant are the same 404.
    let (unknown_status, unknown) = get(&delegate, "/v1/delegated/usage?user=delegated-nobody")?;
    let (own_status, own) = get(&delegate, &format!("/v1/delegated/usage?user={DELEGATE}"))?;
    ensure!(
        unknown_status == 404 && own_status == 404 && unknown == own,
        "indistinguishable 404: {unknown} vs {own}"
    );
    // A key of the delegate is refused on the delegated routes.
    let key_name = unique("delegated-key");
    let key = op(
        &admin,
        &[
            "api-key",
            "create",
            "--username",
            DELEGATE,
            "--name",
            &key_name,
        ],
        None,
    )?;
    let (status, refused) = get(key.trim(), "/v1/delegated/users")?;
    ensure!(
        status == 403 && refused["code"] == "session_required",
        "an API key on a delegated route: {status} {refused}"
    );

    // 4. The target sees who can see them, and their own usage.
    let (status, mine) = get(&target, "/v1/access-grants/mine")?;
    ensure!(
        status == 200
            && mine["items"][0]["delegate"]["username"] == DELEGATE
            && mine["items"][0]["active"] == true
            && mine["items"][0]["id"] == grant_id.as_str(),
        "who can see me: {status} {mine}"
    );
    let (status, own_usage) = get(&target, "/v1/usage")?;
    ensure!(
        status == 200 && own_usage["by_model"][0]["key"] == MODEL,
        "own usage: {status} {own_usage}"
    );

    // 5. The CLI lists it; revoking ends the access at the next request.
    let listed: Value = serde_json::from_str(&op(
        &admin,
        &["access-grant", "list", "--target", TARGET],
        None,
    )?)?;
    ensure!(
        listed["items"][0]["id"] == grant_id.as_str(),
        "the active list: {listed}"
    );
    op(&admin, &["access-grant", "revoke", &grant_id], None)?;
    let (status, after) = get(&delegate, &format!("/v1/delegated/usage?user={TARGET}"))?;
    ensure!(
        status == 404 && after == hidden,
        "after the revoke: {status} {after}"
    );
    let (_, users) = get(&delegate, "/v1/delegated/users")?;
    ensure!(
        users["items"] == json!([]),
        "no targets after the revoke: {users}"
    );
    let (_, mine) = get(&target, "/v1/access-grants/mine")?;
    ensure!(
        mine["items"][0]["active"] == false && mine["items"][0]["revoked_at"].is_string(),
        "history is kept: {mine}"
    );
    let listed: Value = serde_json::from_str(&op(
        &admin,
        &["access-grant", "list", "--target", TARGET],
        None,
    )?)?;
    ensure!(
        listed["items"] == json!([]),
        "the default list shows only grants in force: {listed}"
    );
    ensure!(
        op_fails(&admin, &["access-grant", "revoke", &grant_id])?.contains("not found"),
        "a second revoke is a 404"
    );

    // 6. An integration user can never be a delegate.
    op(&admin, &["user", "set-integration", DELEGATE, "on"], None)?;
    let refused = op_fails(
        &admin,
        &[
            "access-grant",
            "create",
            "--delegate",
            DELEGATE,
            "--target",
            TARGET,
            "--scope",
            "usage_read",
            "--reason",
            "e2e",
        ],
    )?;
    ensure!(
        refused.contains("delegate_is_integration"),
        "an integration delegate is refused: {refused}"
    );
    op(&admin, &["user", "set-integration", DELEGATE, "off"], None)?;
    Ok(())
}
