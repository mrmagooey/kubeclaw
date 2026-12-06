// e2e/tests/delegated_access.rs
//
// Delegated access, build step 1 (docs/specs/2026-12-05-v2-delegated-access.md) on the real cluster, through the real
// `kubeclaw-admin access-grant ...` CLI and the admin listener: an operator lets one user read another user's usage, the delegate
// sees the target in `GET /v1/delegated/users` and reads `GET /v1/delegated/usage?user=`, the target sees the grant in
// `GET /v1/access-grants`, and a revoke ends the access at the next request (404, the same body as an unknown user).
//
// What only a cluster shows: the migration (`access_grant`, `"user".integration`) and the new routes on the deployed coordinator, with
// real sessions and a real API key (refused 403 `session_required` on the delegated routes).
//
// Requires a cluster built from this branch (migration 0102). The usage rows are inserted directly (no model request is made) and
// removed again; the users stay (users are never deleted), their grants are swept before and after.
//
// The second test (migration 0103, cycle 3) decides: a target's direct tool call (`POST /v1/tool-calls`, as tool_call_api.rs) parks on
// an approval, an operator grants a delegate `approvals_decide`, the delegate (who holds `invoke` on the tool) sees the arguments on
// `/v1/delegated/approvals`, approves with the digest, the call completes, and the owner sees resolution `delegate` and `decided_by`.
// As tool_call_api.rs it gives the system channel `kubeclaw-api` a ceiling role and puts it back afterwards (restore guard); the gated
// tool is `tool-http-get` under a name only this file uses. Needs `KUBECLAW_AGENT_RUN_API=true` in the e2e overlay and
// `--test-threads=1`.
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
    let (status, mine) = get(&target, "/v1/access-grants")?;
    ensure!(
        status == 200
            && mine["items"][0]["delegate"]["username"] == DELEGATE
            && mine["items"][0]["active"] == true
            && mine["items"][0]["id"] == grant_id.as_str(),
        "who can see me: {status} {mine}"
    );
    let (status, own_usage) = get(&target, "/v1/usage")?;
    ensure!(
        status == 200
            && own_usage["by_model"][0]["key"] == MODEL
            && own_usage["user"]["username"] == TARGET,
        "own usage: {status} {own_usage}"
    );

    // 5. The CLI lists it; revoking ends the access at the next request.
    let listed: Value = serde_json::from_str(&op(
        &admin,
        &["access-grant", "list", "--target", TARGET],
        None,
    )?)?;
    ensure!(
        listed[0]["id"] == grant_id.as_str(),
        "the active list (a JSON array of every page): {listed}"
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
    let (_, mine) = get(&target, "/v1/access-grants")?;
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
        listed == json!([]),
        "the default list shows only grants in force: {listed}"
    );
    // Repeating a revoke succeeds (204); an id that never existed is a 404.
    op(&admin, &["access-grant", "revoke", &grant_id], None)?;
    ensure!(
        op_fails(
            &admin,
            &[
                "access-grant",
                "revoke",
                "00000000-0000-0000-0000-000000000000"
            ]
        )?
        .contains("no such access grant"),
        "an unknown grant is a 404"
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

// ---- deciding (cycle 3) ----

const OWNER: &str = "delegated-owner";
const OWNER_PW: &str = "delegated-owner-password-1";
const SEED_INSTANCE: &str = "delegdec-seed";
const API_INSTANCE: &str = "kubeclaw-api";
const CEILING_ROLE: &str = "delegdec-api-caller";
const TOOL_ROLE: &str = "delegdec-tool-holder";
const GATED: &str = "delegdec_gated";
const BUDGET: Duration = Duration::from_secs(120);

fn op_file(admin: &AdminSession, args: &[&str], body: &Value) -> Result<String> {
    let path = std::env::temp_dir().join(format!("{}.json", unique("delegdec-e2e")));
    std::fs::write(&path, body.to_string())?;
    let mut full = args.to_vec();
    full.extend(["--file", path.to_str().unwrap()]);
    let out = op(admin, &full, None);
    let _ = std::fs::remove_file(&path);
    out
}

fn api_instance_body(original: &Value, ceiling_role: Option<&str>) -> Value {
    let mut body = json!({"id": API_INSTANCE, "type": "api", "config": original["config"].clone()});
    for key in ["system_prompt", "conversation_retention_days"] {
        if !original[key].is_null() {
            body[key] = original[key].clone();
        }
    }
    if let Some(role) = ceiling_role {
        body["ceiling_role"] = json!(role);
    }
    body
}

fn sweep_decide() {
    let users = format!("(SELECT id FROM \"user\" WHERE username IN ('{DELEGATE}', '{OWNER}'))");
    for sql in [
        format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
        format!("DELETE FROM access_grant WHERE delegate_id IN {users} OR target_id IN {users}"),
        format!(
            "DELETE FROM conversation WHERE channel_instance_id = '{API_INSTANCE}' AND owner_principal IN (SELECT id FROM \"user\" WHERE username = '{OWNER}')"
        ),
        format!("DELETE FROM task WHERE source = 'agent' AND principal IN (SELECT id FROM \"user\" WHERE username = '{OWNER}')"),
        format!("DELETE FROM admin_api_key WHERE user_id IN {users}"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("delegated_access cleanup failed ({sql}): {e:#}");
        }
    }
}

/// Puts `kubeclaw-api` back as it was, removes this test's roles and bindings and sweeps its rows (also on a failed assertion).
struct DecideGuard {
    admin: AdminSession,
    original: Value,
}

impl Drop for DecideGuard {
    fn drop(&mut self) {
        let restore = api_instance_body(
            &self.original,
            self.original["ceiling_role"]
                .as_str()
                .filter(|r| *r != CEILING_ROLE),
        );
        if let Err(e) = op_file(&self.admin, &["channel-instance", "put"], &restore) {
            eprintln!("delegated_access cleanup: restoring {API_INSTANCE} failed: {e:#}");
        }
        let _ = op(
            &self.admin,
            &[
                "binding",
                "delete",
                "--role",
                TOOL_ROLE,
                "--subject-kind",
                "user",
                "--subject",
                DELEGATE,
            ],
            None,
        );
        for role in [CEILING_ROLE, TOOL_ROLE] {
            let _ = op(&self.admin, &["role", "delete", role], None);
        }
        sweep_decide();
    }
}

#[test]
fn a_delegate_with_the_tool_grant_approves_a_parked_tool_call_and_the_owner_sees_who_decided(
) -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    sweep_decide();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original: Value = serde_json::from_str(&op(&admin, &["channel-instance", "get", API_INSTANCE], None).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster needs KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?)?;
    let guard = DecideGuard { admin, original };
    let admin = &guard.admin;

    // ---- the owner, the gated tool, the API channel's ceiling ----
    let gated = format!("{GATED}:tool-http-get:e2e:echo-passthrough");
    seed_e2e_fixture_with_capability_and(
        SEED_INSTANCE,
        OWNER,
        &["api:tool_calls"],
        &[],
        &["--register-tool", &gated, "--grant-tool", GATED],
    )?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = true WHERE name = '{GATED}'"
    ))?;
    op_file(
        admin,
        &["role", "put", CEILING_ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": "api:tool_calls"},
            {"verb": "invoke", "resource": format!("tool:{GATED}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"},
        ]}),
    )?;
    op(
        admin,
        &[
            "binding",
            "create",
            "--role",
            CEILING_ROLE,
            "--subject-kind",
            "channel_instance",
            "--subject",
            API_INSTANCE,
        ],
        None,
    )?;
    op_file(
        admin,
        &["channel-instance", "put"],
        &api_instance_body(&guard.original, Some(CEILING_ROLE)),
    )?;
    ensure_user(admin, DELEGATE)?;
    op(
        admin,
        &["user", "set-password", "--username", OWNER],
        Some(&format!("{OWNER_PW}\n")),
    )?;
    let owner_token =
        admin_login_waiting_out_throttle(&admin.binary, &admin.addr, OWNER, OWNER_PW)?;
    let delegate_token =
        admin_login_waiting_out_throttle(&admin.binary, &admin.addr, DELEGATE, PW)?;

    // ---- keys: the program's tool-call key, and the owner's approvals key (to read the owner's own view at the end) ----
    let mint = |extra: &[&str], token: &str| -> Result<String> {
        let name = unique("delegdec-key");
        let mut args = vec!["api-key", "create", "--name", name.as_str()];
        // An approvals key is its own user's act (`/v1/api-keys`, no `--username`); the operator mints any other for the user.
        if !extra.contains(&"--approvals") {
            args.extend(["--username", OWNER]);
        }
        args.extend_from_slice(extra);
        args.extend(["--token", token]);
        let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &args, None)?;
        ensure!(
            ok && out.trim().starts_with("kcak_"),
            "api-key create {extra:?}: {err}"
        );
        Ok(out.trim().to_string())
    };
    let call_key = mint(&["--tool", GATED], &admin.token)?;
    let owner_key = mint(&["--approvals"], &owner_token)?;
    let view = |args: &[&str]| -> Result<Value> {
        let mut full = args.to_vec();
        full.extend(["--api-key", &call_key]);
        let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        serde_json::from_str(&out).with_context(|| format!("not JSON: {out}"))
    };
    let wait_status = |id: &str, want: &[&str]| -> Result<Value> {
        let last = std::cell::RefCell::new(String::new());
        wait_until(
            &format!("tool call {id} to be {want:?}"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let v = view(&["tool-call", "get", id])?;
                *last.borrow_mut() = v.to_string();
                Ok(want
                    .contains(&v["status"].as_str().unwrap_or(""))
                    .then_some(v))
            },
            || last.borrow().clone(),
        )
    };
    let http = reqwest::blocking::Client::new();
    let call = |method: reqwest::Method,
                token: &str,
                path: &str,
                body: Option<Value>|
     -> Result<(u16, Value)> {
        let mut req = http
            .request(method, format!("{}{path}", admin.addr))
            .bearer_auth(token)
            .timeout(Duration::from_secs(40));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .with_context(|| format!("admin listener {path}"))?;
        let status = resp.status().as_u16();
        Ok((status, resp.json().unwrap_or(Value::Null)))
    };

    // 1. The owner's program asks for the gated tool with approvals: the call parks on an approval.
    let started = view(&[
        "tool-call",
        "start",
        "--tool",
        GATED,
        "--arguments",
        r#"{"path":"/get?m=delegdec-1"}"#,
        "--approvals",
    ])?;
    let call_id = started["id"].as_str().context("call id")?.to_string();
    let parked = wait_status(&call_id, &["waiting"])?;
    let approval = parked["pending_approval_id"]
        .as_str()
        .context("pending_approval_id")?
        .to_string();

    // 2. The operator grants `approvals_decide`. Without the delegate's own `invoke` on the tool the approval is read-only.
    op(
        admin,
        &[
            "access-grant",
            "create",
            "--delegate",
            DELEGATE,
            "--target",
            OWNER,
            "--scope",
            "approvals_decide",
            "--scope",
            "audit_read",
            "--reason",
            "e2e",
            "--ttl-hours",
            "1",
        ],
        None,
    )?;
    let list_path = format!("/v1/delegated/approvals?status=pending&user={OWNER}");
    let item = |token: &str| -> Result<Value> {
        let (status, list) = call(reqwest::Method::GET, token, &list_path, None)?;
        ensure!(status == 200, "the delegated list: HTTP {status} {list}");
        list["items"]
            .as_array()
            .and_then(|a| a.iter().find(|i| i["id"] == approval.as_str()))
            .cloned()
            .with_context(|| {
                format!("the approval {approval} is not on the delegate's list: {list}")
            })
    };
    let readonly = item(&delegate_token)?;
    ensure!(
        readonly["can_decide"] == false
            && readonly.get("arguments").is_none()
            && readonly["user"]["username"] == OWNER,
        "without the tool grant the approval is read-only: {readonly}"
    );
    let decision_path = format!("/v1/delegated/approvals/{approval}/decision");
    let (status, refused) = call(
        reqwest::Method::POST,
        &delegate_token,
        &decision_path,
        Some(json!({"decision": "approve", "arguments_sha256": "00".repeat(32)})),
    )?;
    ensure!(
        status == 403 && refused["code"] == "tool_grant_required",
        "deciding without the tool grant: HTTP {status} {refused}"
    );

    // 3. The delegate gets `invoke` on everything the call needs, the tool and its credential (a role bound to the user); now the
    // object carries the arguments and the digest.
    op_file(
        admin,
        &["role", "put", TOOL_ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": format!("tool:{GATED}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"},
        ]}),
    )?;
    op(
        admin,
        &[
            "binding",
            "create",
            "--role",
            TOOL_ROLE,
            "--subject-kind",
            "user",
            "--subject",
            DELEGATE,
        ],
        None,
    )?;
    let decidable = item(&delegate_token)?;
    ensure!(
        decidable["can_decide"] == true
            && decidable["arguments"]["path"] == "/get?m=delegdec-1"
            && decidable["arguments_sha256"].is_string()
            && decidable.get("decided_by").is_none_or(|d| d.is_null()),
        "with the tool grant the delegate sees the arguments: {decidable}"
    );

    // 4. Approve with the digest: the call runs and completes, and no Job ran before the decision.
    let (status, decided) = call(
        reqwest::Method::POST,
        &delegate_token,
        &decision_path,
        Some(json!({"decision": "approve", "arguments_sha256": decidable["arguments_sha256"]})),
    )?;
    ensure!(
        status == 200
            && decided["status"] == "approved"
            && decided["resolution"] == "delegate"
            && decided["decided_by"]["username"] == DELEGATE
            && decided["can_decide"] == false
            && decided.get("arguments").is_none(),
        "the delegated decision: HTTP {status} {decided}"
    );
    let done = wait_status(&call_id, &["completed"])?;
    ensure!(
        done["is_error"] == false
            && done["result"]
                .as_str()
                .is_some_and(|r| r.contains("delegdec-1")),
        "the approved call ran: {done}"
    );

    // 5. The owner's own view: who decided, and the audit row of the decision names the delegate.
    let (status, own) = call(
        reqwest::Method::GET,
        &owner_key,
        &format!("/v1/approvals/{approval}"),
        None,
    )?;
    ensure!(
        status == 200
            && own["status"] == "approved"
            && own["resolution"] == "delegate"
            && own["decided_by"]["username"] == DELEGATE,
        "the owner's view: HTTP {status} {own}"
    );
    let delegate_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{DELEGATE}'"
    ))?;
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE via = 'delegate:{delegate_id}' AND resource LIKE 'approval:%'"
        ))? != "0",
        "the decision and the argument delivery are audited as the delegate's"
    );
    // The delegate's `audit_read` shows the owner's rows, among them the one that records the delegate's own decision.
    let (status, audit) = call(
        reqwest::Method::GET,
        &delegate_token,
        &format!("/v1/delegated/audit?user={OWNER}&resource=approval:{approval}"),
        None,
    )?;
    ensure!(
        status == 200
            && audit["items"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()
                    && rows.iter().all(|r| r["user"]["username"] == OWNER)
                    && rows
                        .iter()
                        .any(|r| r["via"] == format!("delegate:{delegate_id}"))),
        "the delegated audit: HTTP {status} {audit}"
    );
    // The first decider won: a second decision is a 409.
    let (status, again) = call(
        reqwest::Method::POST,
        &delegate_token,
        &decision_path,
        Some(json!({"decision": "deny", "arguments_sha256": decidable["arguments_sha256"]})),
    )?;
    ensure!(
        status == 409 && again["code"] == "not_pending",
        "a second decision: HTTP {status} {again}"
    );
    Ok(())
}
