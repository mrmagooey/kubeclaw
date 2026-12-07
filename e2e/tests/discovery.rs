// e2e/tests/discovery.rs
//
// Caller discovery and operator answers (API programme cycle F; docs/ADMIN-API.md "GET /v1/tools", "GET /v1/agent-profiles",
// "GET /admin/users/:username/effective-permissions", "POST /admin/authz/check") on the real cluster, through the real
// `kubeclaw-admin` CLI: a user's key lists its tools and profiles, starts a listed tool, and is refused an unlisted one; the operator
// asks `user permissions` and `authz check` and gets answers that match what the key could do.
//
// As tool_call_api.rs: the system channel `kubeclaw-api` gets a ceiling role for the test and is put back afterwards.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch (`KUBECLAW_AGENT_RUN_API=true`
// in the e2e overlay) and `--test-threads=1`.
mod support;

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

const ADMIN: &str = "discovery-admin";
const ADMIN_PW: &str = "discovery-admin-password-1";
const USER: &str = "discovery-user";
const USER_PW: &str = "discovery-user-password-1";
const SEED_INSTANCE: &str = "discovery-seed";
const API_INSTANCE: &str = "kubeclaw-api";
const ROLE: &str = "discovery-api-caller";
const PROFILE: &str = "discovery_profile";
const GATED: &str = "discovery_gated";
const UNGRANTED: &str = "discovery_ungranted";
/// Granted to the user, but not in the API channel's ceiling.
const OUTSIDE: &str = "discovery_outside";
const BUDGET: Duration = Duration::from_secs(120);

fn op(admin: &AdminSession, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, stdin)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

fn op_file(admin: &AdminSession, args: &[&str], body: &Value) -> Result<String> {
    let path = std::env::temp_dir().join(format!("{}.json", unique("discovery-e2e")));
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

fn sweep() {
    for sql in [
        format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
        format!(
            "DELETE FROM conversation WHERE channel_instance_id = '{API_INSTANCE}' AND owner_principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"
        ),
        format!("DELETE FROM task WHERE source = 'agent' AND principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        format!("DELETE FROM admin_api_key WHERE user_id IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
    ] {
        if let Err(e) = psql_scalar(&sql) {
            eprintln!("discovery cleanup failed ({sql}): {e:#}");
        }
    }
}

/// Puts `kubeclaw-api` back as it was and removes the test's role, profile and rows.
struct Guard {
    admin: AdminSession,
    original: Value,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let restore = api_instance_body(
            &self.original,
            self.original["ceiling_role"]
                .as_str()
                .filter(|r| *r != ROLE),
        );
        if let Err(e) = op_file(&self.admin, &["channel-instance", "put"], &restore) {
            eprintln!("discovery cleanup: restoring {API_INSTANCE} failed: {e:#}");
        }
        let _ = op(&self.admin, &["role", "delete", ROLE], None);
        let _ = op(&self.admin, &["agent-profile", "delete", PROFILE], None);
        sweep();
    }
}

/// The `name`s of the items of a `... mine` listing, in order.
fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|i| i["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_key_lists_what_it_may_call_and_the_operator_asks_the_same_questions() -> Result<()> {
    ensure_control_plane()?;
    let _ring = shared_ring();
    sweep();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original: Value = serde_json::from_str(&op(&admin, &["channel-instance", "get", API_INSTANCE], None).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster needs KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?)?;
    let guard = Guard { admin, original };
    let admin = &guard.admin;

    // ---- the user: http_get, the gated tool and OUTSIDE are granted; UNGRANTED is registered and granted to nobody ----
    let gated = format!("{GATED}:tool-http-get:e2e:echo-passthrough");
    let ungranted = format!("{UNGRANTED}:tool-http-get:e2e:echo-passthrough");
    seed_e2e_fixture_with_capability_and(
        SEED_INSTANCE,
        USER,
        &[
            "api:tool_calls",
            "api:agent_runs",
            &format!("agent:{PROFILE}"),
            &format!("tool:{OUTSIDE}"),
        ],
        &[],
        &[
            "--register-tool",
            "http_get:tool-http-get:e2e:echo-passthrough",
            "--grant-tool",
            "http_get",
            "--register-tool",
            &gated,
            "--grant-tool",
            GATED,
            "--register-tool",
            &ungranted,
        ],
    )?;
    psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = true WHERE name = '{GATED}'"
    ))?;
    op_file(
        admin,
        &["agent-profile", "put", PROFILE],
        &json!({"description": "discovery e2e", "system_prompt": "Be brief.", "tools": ["http_get", GATED]}),
    )?;
    // The API channel's ceiling: everything the user may use except OUTSIDE.
    op_file(
        admin,
        &["role", "put", ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": "api:tool_calls"},
            {"verb": "invoke", "resource": "api:agent_runs"},
            {"verb": "invoke", "resource": "tool:http_get"},
            {"verb": "invoke", "resource": format!("tool:{GATED}")},
            {"verb": "invoke", "resource": format!("agent:{PROFILE}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"},
        ]}),
    )?;
    op(
        admin,
        &[
            "binding",
            "create",
            "--role",
            ROLE,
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
        &api_instance_body(&guard.original, Some(ROLE)),
    )?;

    // ---- keys: an ordinary key of the user's own, and a tool-call key for http_get minted by the operator ----
    op(
        admin,
        &["user", "set-password", "--username", USER],
        Some(&format!("{USER_PW}\n")),
    )?;
    let owner_token = admin_login_waiting_out_throttle(&admin.binary, &admin.addr, USER, USER_PW)?;
    let mint = |extra: &[&str], token: &str, own: bool| -> Result<String> {
        let name = unique("discovery-key");
        let mut args = vec!["api-key", "create", "--name", name.as_str()];
        if !own {
            args.extend(["--username", USER]);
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
    let plain_key = mint(&[], &owner_token, true)?;
    let scoped_key = mint(&["--tool", "http_get"], &admin.token, false)?;
    let cli = |key: &str, args: &[&str]| -> Result<(bool, String, String)> {
        let mut full = args.to_vec();
        full.extend(["--api-key", key]);
        run_admin_cli(&admin.binary, &admin.addr, &full, None)
    };
    let view = |key: &str, args: &[&str]| -> Result<Value> {
        let (ok, out, err) = cli(key, args)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
        serde_json::from_str(&out).with_context(|| format!("not JSON: {out}"))
    };
    let user_id = psql_scalar(&format!(
        "SELECT id FROM \"user\" WHERE username = '{USER}'"
    ))?;
    let audit_rows = || -> Result<String> {
        psql_scalar(&format!(
            "SELECT count(*) FROM authz_audit WHERE principal = '{user_id}'"
        ))
    };

    // 1. The key lists its tools: granted AND inside the ceiling AND a foreground registry tool. The gated one says it needs approvals.
    let before = audit_rows()?;
    let tools = view(&plain_key, &["tools", "mine"])?;
    ensure!(
        names(&tools) == [GATED.to_string(), "http_get".to_string()],
        "the listed tools: {tools}"
    );
    let item = |n: &str| {
        tools
            .as_array()
            .and_then(|a| a.iter().find(|i| i["name"] == n))
            .cloned()
            .unwrap_or(Value::Null)
    };
    ensure!(
        item(GATED)["requires_approval"] == true && item("http_get")["requires_approval"] == false,
        "{tools}"
    );
    ensure!(
        item("http_get")["args_json_schema"].is_object(),
        "a schema is listed: {tools}"
    );
    // A listing is not an authorization decision: it writes no audit row for the user.
    ensure!(
        audit_rows()? == before,
        "listing the tools wrote audit rows"
    );

    // 2. A tool-call key lists only its scope, and cannot list profiles.
    let scoped = view(&scoped_key, &["tools", "mine"])?;
    ensure!(
        names(&scoped) == ["http_get".to_string()],
        "a scoped key lists its scope: {scoped}"
    );
    let (ok, _, err) = cli(&scoped_key, &["agent-profiles", "mine"])?;
    ensure!(
        !ok && err.contains("key_scope"),
        "a tool-call key is refused the profiles: {err}"
    );

    // 3. The profiles: the one this user may name, with the tools a run of it would be offered (the gated tool needs approvals).
    let profiles = view(&plain_key, &["agent-profiles", "mine"])?;
    ensure!(
        names(&profiles) == [PROFILE.to_string()],
        "the listed profiles: {profiles}"
    );
    ensure!(
        profiles[0]["tools"] == json!(["http_get"]),
        "a run is offered what the user may call: {profiles}"
    );

    // 4. A listed tool starts and completes; an unlisted tool, and a gated one without approvals, are refused as unavailable.
    let done = view(
        &scoped_key,
        &[
            "tool-call",
            "start",
            "--tool",
            "http_get",
            "--arguments",
            r#"{"path":"/get?m=disc-1"}"#,
            "--wait",
            "25",
        ],
    )?;
    let done = if done["status"] == "completed" {
        done
    } else {
        let id = done["id"].as_str().unwrap_or_default().to_string();
        let last = std::cell::RefCell::new(String::new());
        wait_until(
            &format!("tool call {id} to complete"),
            BUDGET,
            Duration::from_millis(500),
            || {
                let v = view(&scoped_key, &["tool-call", "get", &id])?;
                *last.borrow_mut() = v.to_string();
                Ok((v["status"] == "completed").then_some(v))
            },
            || last.borrow().clone(),
        )?
    };
    ensure!(done["is_error"] == false, "the listed tool ran: {done}");
    for tool in [UNGRANTED, OUTSIDE, GATED] {
        let (ok, _, err) = cli(&plain_key, &["tool-call", "start", "--tool", tool])?;
        ensure!(
            !ok && err.contains("tool_not_available"),
            "{tool} is not listed as startable without approvals, and a start refuses it: {err}"
        );
    }

    // 5. The operator: what can the user do, through the API channel, and would a request be allowed?
    let report: Value = serde_json::from_str(&op(admin, &["user", "permissions", USER], None)?)?;
    let held = |r: &str| {
        report["permissions"].as_array().is_some_and(|p| {
            p.iter()
                .any(|g| g["verb"] == "invoke" && g["resource"] == r)
        })
    };
    ensure!(
        held("tool:http_get")
            && held(&format!("tool:{OUTSIDE}"))
            && !held(&format!("tool:{UNGRANTED}")),
        "{report}"
    );
    ensure!(
        report["api_keys"]["count"].as_i64() >= Some(2)
            && report["api_keys"]["tool_scoped_count"].as_i64() >= Some(1),
        "{report}"
    );
    let report: Value = serde_json::from_str(&op(
        admin,
        &[
            "user",
            "permissions",
            USER,
            "--channel-instance",
            API_INSTANCE,
        ],
        None,
    )?)?;
    let on_channel = |r: &str| {
        report["effective_on_channel"]
            .as_array()
            .is_some_and(|p| p.iter().any(|g| g["resource"] == r))
    };
    ensure!(
        on_channel("tool:http_get") && !on_channel(&format!("tool:{OUTSIDE}")),
        "the ceiling narrows what the user holds: {report}"
    );
    ensure!(
        report["ceiling"]["roles"]
            .as_array()
            .is_some_and(|r| r.iter().any(|n| n == ROLE)),
        "{report}"
    );

    let before = audit_rows()?;
    let check = |resource: &str, channel: bool| -> Result<Value> {
        let mut args = vec![
            "authz",
            "check",
            "--user",
            USER,
            "--verb",
            "invoke",
            "--resource",
            resource,
        ];
        if channel {
            args.extend(["--channel-instance", API_INSTANCE]);
        }
        serde_json::from_str(&op(admin, &args, None)?).context("authz check output")
    };
    let allowed = check("tool:http_get", true)?;
    ensure!(
        allowed["allowed"] == true && allowed["reason"] == "allowed",
        "{allowed}"
    );
    let stopped = check(&format!("tool:{OUTSIDE}"), true)?;
    ensure!(
        stopped["allowed"] == false
            && stopped["reason"] == "ceiling_denied"
            && stopped["matched"].is_object(),
        "{stopped}"
    );
    let none = check(&format!("tool:{UNGRANTED}"), false)?;
    ensure!(
        none["allowed"] == false && none["reason"] == "no_grant" && none["matched"].is_null(),
        "{none}"
    );
    // The answers match what the key could do: the tool the check allows is listed, the ones it denies are not.
    ensure!(
        names(&tools).contains(&"http_get".to_string())
            && !names(&tools).contains(&OUTSIDE.to_string()),
        "{tools}"
    );
    ensure!(
        audit_rows()? == before,
        "the dry run wrote audit rows for the user"
    );
    Ok(())
}
