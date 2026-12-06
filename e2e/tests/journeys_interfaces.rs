// e2e/tests/journeys_interfaces.rs
//
// User journeys through the interfaces other than channel-http (journeys.rs covers that one): each test is one scripted story that
// enters KubeClaw by a different door and still reaches a real tool Job.
//
//   1. an_oidc_web_user_...        the web channel: a real Dex login (Authorization Code + PKCE through `channel-web`), a tool the user
//                                  is granted mid-conversation, an approval the operator denies, a re-login, disable and enable.
//   2. an_integration_runs_an_...  no chat at all: an API key starts an agent run (`POST /v1/agent-runs`, through `kubeclaw-admin run`),
//                                  a gated tool parks it, the owner's `approvals` key decides on `/v1/approvals`, the run completes.
//   3. a_slack_shaped_channel_...  a signed webhook channel that the operator onboards with the admin CLI alone (channel type,
//                                  instance, digest-pinned tool, roles, user, identity link); a signed event then runs the tool.
//   4. a_matrix_user_and_...       a Matrix room on a real homeserver and channel-http, the same person on both: tools from the room,
//                                  an approval answered in the room, a budget and a disable that reach both channels.
//
// The model is fake-llm (a message is its script, see reference/fake-llm/src/lib.rs); tools are real Jobs (`tool-http-get`).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) with the images built from this branch, and must run
// with `--test-threads=1`. Tests 3 and 4 restart the broker (they seed a credential into `broker-credentials`), as signed_webhook.rs
// and matrix.rs do. Nothing here needs a host fixture, so the file runs on any shard.
//
// Shared state: `journey_gated` is `tool-http-get` under a name only the journey files use, flagged `requires_approval` here and
// reset by each test's guard. The web instance `web-e2e`, the Matrix instance `matrix-e2e` and the system instance `kubeclaw-api`
// are shared with identity.rs / matrix.rs / agent_run_api.rs: every test re-seeds what it needs and restores what it changed.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const ADMIN: &str = "journey-admin";
const ADMIN_PW: &str = "journey-admin-password-1";
const GATED: &str = "journey_gated";
const BUDGET: Duration = Duration::from_secs(90);
const REGISTER_HTTP_GET: &str = "http_get:tool-http-get:e2e:echo-passthrough";
const REGISTER_GATED: &str = "journey_gated:tool-http-get:e2e:echo-passthrough";

fn fetch(tool: &str, marker: &str) -> String {
    format!("CALL_TOOL:{tool}:{{\"path\":\"/get?m={marker}\"}}")
}

fn set_gated(on: bool) -> Result<()> {
    psql_scalar(&format!(
        "UPDATE tool_manifest SET requires_approval = {on} WHERE name = '{GATED}'"
    ))?;
    Ok(())
}

/// `kubeclaw-admin <args> --token <admin token>`: stdout on success.
fn op(admin: &AdminSession, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut full = args.to_vec();
    full.extend(["--token", &admin.token]);
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, stdin)?;
    ensure!(ok, "kubeclaw-admin {args:?} failed: {err}");
    Ok(out)
}

/// `kubeclaw-admin <verb> put|... --file <json>` with `body` written to a temp file.
fn op_file(admin: &AdminSession, args: &[&str], body: &Value) -> Result<String> {
    let path = std::env::temp_dir().join(format!("{}.json", unique("journey-if")));
    std::fs::write(&path, body.to_string())?;
    let mut full = args.to_vec();
    full.extend(["--file", path.to_str().unwrap()]);
    let out = op(admin, &full, None);
    let _ = std::fs::remove_file(&path);
    out
}

/// The rows of a listing: the CLI prints a page's items, either bare or under `items`.
fn items(listing: &Value) -> Result<&Vec<Value>> {
    listing
        .as_array()
        .or_else(|| listing["items"].as_array())
        .with_context(|| format!("not a listing: {listing}"))
}

/// The id of the first pending approval of `user` in the operator's list, once there is one.
fn pending_approval(admin: &AdminSession, user: &str) -> Result<String> {
    wait_until(
        "a pending approval in the operator's list",
        BUDGET,
        Duration::from_millis(500),
        || {
            let listed: Value = serde_json::from_str(&op(
                admin,
                &["approval", "list", "--user", user, "--status", "pending"],
                None,
            )?)?;
            Ok(items(&listed)?
                .first()
                .and_then(|a| a["id"].as_str().map(str::to_string)))
        },
        || "no pending approval".to_string(),
    )
}

/// Runs SQL statements when dropped, pass or fail.
struct Sweep(Vec<String>);

impl Sweep {
    fn run(&self) {
        for sql in &self.0 {
            if let Err(e) = psql_scalar(sql) {
                eprintln!("journeys_interfaces cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Sweep {
    fn drop(&mut self) {
        self.run();
    }
}

// ---------- journey 1: the web channel, OIDC ----------

const WEB_INSTANCE: &str = "web-e2e";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

/// One message on the web channel as the signed-in user: the final reply text.
fn web_say(session: &OidcWebSession, token: &str, text: &str) -> Result<String> {
    final_text(post_message(
        &session.client,
        &session.web_base,
        token,
        &session.conversation,
        text,
        &unique("jw-key"),
    )?)
}

// A browser-style login against the real Dex (the IdP issues the token, `channel-web` forwards it, the coordinator verifies it
// against Dex's keys and provisions the user on first sight). The user starts with no tool; the operator's grant is read by the
// next turn. The channel has no way to show an approval prompt to this adapter's caller, so the gated call is decided by the
// operator.
#[test]
fn an_oidc_web_user_is_granted_a_tool_mid_conversation_and_the_operator_stays_in_control(
) -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let conv = unique("jw-conv");
    let sweep = Sweep(vec![
        format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
        "DELETE FROM role WHERE name LIKE 'e2e-claims-grant-%'".to_string(),
        format!("DELETE FROM conversation WHERE channel_instance_id = '{WEB_INSTANCE}' AND conversation_ref = '{conv}'"),
        format!("UPDATE \"user\" SET status = 'active' WHERE username LIKE 'oidc:{DEX_ISSUER}:%' AND status = 'disabled' AND erased_at IS NULL"),
    ]);
    sweep.run();

    // The web channel type verifies OIDC tokens; the instance and both registry tools are seeded, with no grant for anyone yet.
    psql_scalar(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('web', 'registry.example/kubeclaw-channel-web@sha256:1111111111111111111111111111111111111111111111111111111111111111', 'brokered', 'oidc_jwt', '{}'::jsonb, ARRAY['oidc-token']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'oidc_jwt', allowed_entries = ARRAY['oidc-token']",
    )?;
    let credential = seed_e2e_fixture_with_capability_and_type(
        WEB_INSTANCE,
        "web",
        "web-native-unused",
        &[],
        &[("echo", ECHO_ENDPOINT, &[])],
        &[
            "--register-tool",
            REGISTER_HTTP_GET,
            "--register-tool",
            REGISTER_GATED,
        ],
    )?;
    psql_scalar("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'web'")?;
    set_gated(true)?;
    let session = start_oidc_web_session(&credential, &conv)?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;

    // 1. First message: the coordinator provisions the Dex user and the conversation is theirs.
    let opening = format!("hello from the browser {}", unique("jw"));
    ensure!(session.say(&opening, &unique("jw-key"))? == format!("echo: {opening}"));
    let (dex_id, dex_name) = find_oidc_provisioned_user()?;
    let owner = psql_scalar(&format!(
        "SELECT coalesce(owner_principal::text, '') FROM conversation WHERE channel_instance_id = '{WEB_INSTANCE}' AND conversation_ref = '{conv}'"
    ))?;
    ensure!(
        owner == dex_id,
        "the conversation is owned by the Dex user: {owner:?} vs {dex_id}"
    );

    // 2. No grant yet: the tool does not exist for this user. Granted, the same request runs a Job.
    let denied = session.say(&fetch("http_get", "jw-early-1"), &unique("jw-key"))?;
    ensure!(
        denied.contains("unknown tool http_get"),
        "before the grant: {denied:?}"
    );
    grant_resources_to_oidc_principal(
        &dex_id,
        &[
            "tool:http_get",
            &format!("tool:{GATED}"),
            "credential:echo-passthrough",
        ],
    )?;
    let fetched = session.say(&fetch("http_get", "jw-granted-2"), &unique("jw-key"))?;
    ensure!(
        fetched.contains("jw-granted-2"),
        "after the grant: {fetched:?}"
    );

    // 3. A gated call from the web user waits; the operator finds it under the Dex user's name and denies it.
    let (client, base, token, conversation) = (
        session.client.clone(),
        session.web_base.clone(),
        session.id_token.clone(),
        conv.clone(),
    );
    let call = fetch(GATED, "jw-gated-3");
    let h = std::thread::spawn(move || -> Result<String> {
        final_text(post_message(
            &client,
            &base,
            &token,
            &conversation,
            &call,
            &unique("jw-key"),
        )?)
    });
    let id = pending_approval(&admin, &dex_name)?;
    let decided: Value = serde_json::from_str(&op(&admin, &["approval", "deny", &id], None)?)?;
    ensure!(decided["status"] == "denied", "approval deny: {decided}");
    let out = h
        .join()
        .map_err(|_| anyhow!("the web turn thread panicked"))??;
    ensure!(
        out.contains("An operator declined this tool call."),
        "the model is told: {out:?}"
    );

    // 4. A second login (a new ID token for the same identity) continues the same conversation.
    let fresh = session.fresh_token()?;
    ensure!(fresh != session.id_token, "the re-login issued a new token");
    ensure!(
        web_say(&session, &fresh, "RECALL")? == opening,
        "RECALL with the new token returns the opening message"
    );
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM \"user\" WHERE username LIKE 'oidc:{DEX_ISSUER}:%'"
        ))? == "1",
        "the re-login did not provision a second user"
    );

    // 5. The operator disables the OIDC user: a valid token is no longer enough. Enabled, the conversation goes on.
    op(&admin, &["user", "disable", &dex_name], None)?;
    let locked = web_say(&session, &fresh, "hello?")?;
    ensure!(
        locked.contains("identity_invalid") && !locked.contains("echo:"),
        "a disabled OIDC user's message is refused at verification: {locked:?}"
    );
    op(&admin, &["user", "enable", &dex_name], None)?;
    ensure!(web_say(&session, &fresh, "back again")? == "echo: back again");
    Ok(())
}

// ---------- journey 2: the agent-run API ----------

const API_INSTANCE: &str = "kubeclaw-api";
const API_ROLE: &str = "journey-api-runner";
const API_USER: &str = "journey-integration";
const API_SEED_INSTANCE: &str = "journey-api-seed";

/// Puts `kubeclaw-api` back as it was and removes the role this journey bound to it.
struct ApiGuard {
    admin: AdminSession,
    original: Value,
    _sweep: Sweep,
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

impl Drop for ApiGuard {
    fn drop(&mut self) {
        let restore = api_instance_body(
            &self.original,
            self.original["ceiling_role"]
                .as_str()
                .filter(|r| *r != API_ROLE),
        );
        if let Err(e) = op_file(&self.admin, &["channel-instance", "put"], &restore) {
            eprintln!("journeys_interfaces cleanup: restoring {API_INSTANCE} failed: {e:#}");
        }
        let _ = op(&self.admin, &["role", "delete", API_ROLE], None);
    }
}

// An integration with nothing but API keys: it starts a run, cannot reach a gated tool unless it asked for approvals, and when it
// did, the run parks until its owner decides on `/v1/approvals` with an `approvals` key. Every step is the admin listener; no
// channel adapter is running.
#[test]
fn an_integration_runs_an_agent_by_api_key_and_approves_its_gated_tool_by_api() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let sweep = Sweep(vec![
        format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
        format!(
            "DELETE FROM conversation WHERE channel_instance_id = '{API_INSTANCE}' AND owner_principal IN (SELECT id FROM \"user\" WHERE username = '{API_USER}')"
        ),
        format!("DELETE FROM task WHERE source = 'agent' AND principal IN (SELECT id FROM \"user\" WHERE username = '{API_USER}')"),
        format!("DELETE FROM admin_api_key WHERE user_id IN (SELECT id FROM \"user\" WHERE username = '{API_USER}')"),
    ]);
    sweep.run();
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    let original: Value = serde_json::from_str(&op(&admin, &["channel-instance", "get", API_INSTANCE], None).with_context(|| {
        format!("the system channel {API_INSTANCE} does not exist: the cluster needs KUBECLAW_AGENT_RUN_API=true (cluster-refresh.sh)")
    })?)?;
    let guard = ApiGuard {
        admin,
        original,
        _sweep: sweep,
    };
    let admin = &guard.admin;

    // The user and its grants (the fixture), then the operator's two steps for the API channel: a ceiling role bound to it and named
    // as its `ceiling_role`.
    seed_e2e_fixture_with_capability_and(
        API_SEED_INSTANCE,
        API_USER,
        &["api:agent_runs", "agent:general"],
        &[],
        &[
            "--register-tool",
            REGISTER_HTTP_GET,
            "--grant-tool",
            "http_get",
            "--register-tool",
            REGISTER_GATED,
            "--grant-tool",
            GATED,
        ],
    )?;
    set_gated(true)?;
    op_file(
        admin,
        &["role", "put", API_ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": "api:agent_runs"},
            {"verb": "invoke", "resource": "agent:general"},
            {"verb": "invoke", "resource": "tool:http_get"},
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
            API_ROLE,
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
        &api_instance_body(&guard.original, Some(API_ROLE)),
    )?;
    // The run key is minted by the operator. An `approvals` key can only be created by its own user, so the user signs in once
    // (a local password set by the operator) and mints it.
    // `own`: the user mints with their own session (`/v1/api-keys`); otherwise an operator names the user (`/admin/users/<u>/api-keys`).
    let mint = |extra: &[&str], token: &str, own: bool| -> Result<String> {
        let name = unique("journey-key");
        let mut args = vec!["api-key", "create", "--name", name.as_str()];
        if !own {
            args.extend(["--username", API_USER]);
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
    let run_key = mint(&[], &admin.token, false)?;
    let (ok, _, err) = run_admin_cli(
        &admin.binary,
        &admin.addr,
        &[
            "api-key",
            "create",
            "--username",
            API_USER,
            "--name",
            "refused",
            "--approvals",
            "--token",
            &admin.token,
        ],
        None,
    )?;
    ensure!(
        !ok && err.contains("approvals_key_self_only"),
        "the operator cannot mint a user's approvals key: {err}"
    );
    const API_USER_PW: &str = "journey-integration-password-1";
    op(
        admin,
        &["user", "set-password", "--username", API_USER],
        Some(&format!("{API_USER_PW}\n")),
    )?;
    let user_token =
        admin_login_waiting_out_throttle(&admin.binary, &admin.addr, API_USER, API_USER_PW)?;
    let approvals_key = mint(&["--approvals"], &user_token, true)?;

    let run = |args: &[&str]| -> Result<Value> {
        let mut full = vec!["run"];
        full.extend_from_slice(args);
        full.extend(["--api-key", run_key.as_str()]);
        let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &full, None)?;
        ensure!(ok, "kubeclaw-admin run {args:?} failed: {err}");
        serde_json::from_str(&out).with_context(|| format!("not JSON: {out}"))
    };
    let wait_status = |id: &str, want: &[&str]| -> Result<Value> {
        let last = std::cell::RefCell::new(String::new());
        wait_until(
            &format!("run {id} to be {want:?}"),
            Duration::from_secs(240),
            Duration::from_millis(500),
            || {
                let v = run(&["get", id])?;
                *last.borrow_mut() = v.to_string();
                Ok(want
                    .contains(&v["status"].as_str().unwrap_or(""))
                    .then_some(v))
            },
            || last.borrow().clone(),
        )
    };
    let approvals_api = |method: reqwest::Method,
                         key: &str,
                         path: &str,
                         body: Option<Value>|
     -> Result<(u16, Value)> {
        let mut req = reqwest::blocking::Client::new()
            .request(method, format!("{}{path}", admin.addr))
            .bearer_auth(key)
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

    // 1. A plain run: the ungated tool is a Job and its output is the run's result.
    let started = run(&[
        "start",
        "--profile",
        "general",
        "--task",
        &fetch("http_get", "ja-plain-1"),
    ])?;
    let id = started["id"].as_str().context("run id")?.to_string();
    let done = wait_status(&id, &["completed"])?;
    ensure!(
        done["result"]
            .as_str()
            .is_some_and(|r| r.contains("ja-plain-1")),
        "the plain run's result: {done}"
    );

    // 2. Without `--approvals` a gated tool is not offered to the run at all.
    let started = run(&[
        "start",
        "--profile",
        "general",
        "--task",
        &fetch(GATED, "ja-unoffered-2"),
    ])?;
    let id = started["id"].as_str().context("run id")?.to_string();
    let done = wait_status(&id, &["completed", "failed"])?;
    let result = done["result"].as_str().unwrap_or_default();
    ensure!(
        result.contains(&format!("unknown tool {GATED}")) && !result.contains("\"url\""),
        "a gated tool is absent from a run that did not ask for approvals: {done}"
    );

    // 3. With `--approvals` the run parks on the gated call. The plain key may not look at approvals; the approvals key sees the
    //    request with its arguments and approves it; the run resumes and finishes with the tool's output.
    let jobs_before = job_names()?;
    let started = run(&[
        "start",
        "--profile",
        "general",
        "--task",
        &fetch(GATED, "ja-approved-3"),
        "--approvals",
    ])?;
    let id = started["id"].as_str().context("run id")?.to_string();
    let parked = wait_status(&id, &["waiting"])?;
    let approval = parked["pending_approval_id"]
        .as_str()
        .context("pending_approval_id")?
        .to_string();
    ensure!(
        job_names()?.iter().all(|j| jobs_before.contains(j)),
        "no Job runs before the decision"
    );
    let (status, body) = approvals_api(reqwest::Method::GET, &run_key, "/v1/approvals", None)?;
    ensure!(
        status == 403 && body["code"] == "approvals_key_required",
        "a plain key on /v1/approvals: HTTP {status} {body}"
    );
    let (status, pending) = approvals_api(
        reqwest::Method::GET,
        &approvals_key,
        &format!("/v1/approvals/{approval}"),
        None,
    )?;
    ensure!(
        status == 200
            && pending["status"] == "pending"
            && pending["arguments"].to_string().contains("ja-approved-3"),
        "the parked request: HTTP {status} {pending}"
    );
    ensure!(
        pending["agent_run"]["id"] == id.as_str(),
        "the request names its run: {pending}"
    );
    let (status, decided) = approvals_api(
        reqwest::Method::POST,
        &approvals_key,
        &format!("/v1/approvals/{approval}/decision"),
        Some(json!({"decision": "approve", "arguments_sha256": pending["arguments_sha256"]})),
    )?;
    ensure!(
        status == 200 && decided["status"] == "approved",
        "decision: HTTP {status} {decided}"
    );
    let done = wait_status(&id, &["completed"])?;
    ensure!(
        done["result"]
            .as_str()
            .is_some_and(|r| r.contains("ja-approved-3")),
        "the approved run's result: {done}"
    );

    // 4. The same again, denied: the run ends without the tool's output and no Job ran for it.
    let jobs_before = job_names()?;
    let started = run(&[
        "start",
        "--profile",
        "general",
        "--task",
        &fetch(GATED, "ja-denied-4"),
        "--approvals",
    ])?;
    let id = started["id"].as_str().context("run id")?.to_string();
    let parked = wait_status(&id, &["waiting"])?;
    let approval = parked["pending_approval_id"]
        .as_str()
        .context("pending_approval_id")?
        .to_string();
    let (_, pending) = approvals_api(
        reqwest::Method::GET,
        &approvals_key,
        &format!("/v1/approvals/{approval}"),
        None,
    )?;
    let (status, decided) = approvals_api(
        reqwest::Method::POST,
        &approvals_key,
        &format!("/v1/approvals/{approval}/decision"),
        Some(json!({"decision": "deny", "arguments_sha256": pending["arguments_sha256"]})),
    )?;
    ensure!(
        status == 200 && decided["status"] == "denied",
        "decision: HTTP {status} {decided}"
    );
    let done = wait_status(&id, &["completed", "failed"])?;
    ensure!(
        !done["result"]
            .as_str()
            .unwrap_or_default()
            .contains("\"url\""),
        "a denied call produced tool output: {done}"
    );
    ensure!(
        job_names()?.iter().all(|j| jobs_before.contains(j)),
        "a denied call created a Job"
    );

    // 5. The operator sees the integration's runs and its spend.
    let listed = run(&["list", "--profile", "general"])?;
    ensure!(
        items(&listed)?.len() == 4,
        "the key lists its four runs: {listed}"
    );
    let (status, usage) = approvals_api(
        reqwest::Method::GET,
        &admin.token,
        "/admin/usage?group_by=user",
        None,
    )?;
    ensure!(
        status == 200
            && usage["rows"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|r| r["key"] == API_USER && r["tokens"].as_i64() > Some(0))),
        "usage for the integration's user: HTTP {status} {usage}"
    );
    Ok(())
}

// ---------- journey 3: a signed webhook channel, onboarded with the CLI ----------

const SLACK_INSTANCE: &str = "journey-slack-1";
const SLACK_TEAM: &str = "TJOURNEY";
const SLACK_USER_ID: &str = "UJ1";
const SLACK_LOCAL_USER: &str = "journey-slack-alice";
const SLACK_ROLE: &str = "journey-slack-user";
const SLACK_TOOL: &str = "journey_webhook_probe";

fn post_webhook(adapter: &WebhookProcess, signed: &SignedSlackEvent) -> Result<u16> {
    let mut req = reqwest::blocking::Client::new()
        .post(format!("http://{}/webhook", adapter.http_addr))
        .timeout(Duration::from_secs(10))
        .body(signed.body.clone());
    for (k, v) in &signed.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    Ok(req.send().context("POST /webhook")?.status().as_u16())
}

/// The newest assistant text of the conversation that satisfies `wanted`.
fn await_assistant_text(conv: &str, what: &str, wanted: impl Fn(&str) -> bool) -> Result<String> {
    let sql = format!(
        "SELECT coalesce(string_agg(m.content->0->>'text', E'\\x1f' ORDER BY m.id), '') FROM message m \
         JOIN conversation c ON c.id = m.conversation_id WHERE c.conversation_ref = '{conv}' AND m.role = 'assistant'"
    );
    wait_until(
        what,
        BUDGET,
        Duration::from_millis(500),
        || {
            Ok(psql_scalar(&sql)?
                .split('\u{1f}')
                .find(|t| wanted(t))
                .map(str::to_string))
        },
        || psql_scalar(&sql).unwrap_or_default(),
    )
}

// Nothing is seeded by the test fixture here: the operator registers the channel type (a `signed_webhook` verification config in
// Slack's shape), the instance, a digest-pinned tool, a role bound to the user and to the instance, the user and the link from the
// Slack identity, all with `kubeclaw-admin`. The broker holds the signing secret, so the coordinator verifies each event through
// it. A correctly signed event from the linked user then runs the tool; the same event from an unlinked Slack user, or with a
// body that no longer matches its signature, does not.
#[test]
fn a_slack_shaped_channel_onboarded_with_the_cli_runs_a_tool_from_a_signed_event() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let tag = unique("jsl");
    let (conv_ok, conv_stranger, conv_tampered) = (
        format!("C-{tag}-ok"),
        format!("C-{tag}-stranger"),
        format!("C-{tag}-tampered"),
    );
    let sweep = Sweep(vec![
        format!("DELETE FROM conversation WHERE channel_instance_id = '{SLACK_INSTANCE}'"),
        format!("DELETE FROM quota_bucket WHERE channel_instance_id = '{SLACK_INSTANCE}'"),
        format!("DELETE FROM \"user\" WHERE username = '{SLACK_LOCAL_USER}'"),
        format!("DELETE FROM role WHERE name = '{SLACK_ROLE}'"),
        format!("DELETE FROM channel_instance WHERE id = '{SLACK_INSTANCE}'"),
        format!("DELETE FROM tool_manifest WHERE name = '{SLACK_TOOL}'"),
    ]);
    sweep.run();
    let admin = admin_session(ADMIN, ADMIN_PW)?;

    // The operator's onboarding, in the order an operator would do it.
    op_file(
        &admin,
        &["registry", "put", "channel"],
        &json!({
            "type": "slack",
            "image": format!("registry.example/kubeclaw-channel-webhook@sha256:{}", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            "credential_mode": "local",
            "verification": "signed_webhook",
            "allowed_entries": [],
            "features": {"streaming": false, "attachments": false, "threads": true, "reactions": false, "max_message_bytes": 65536},
            "verification_config": {
                "signature_header": "x-slack-signature",
                "signature_prefix": "v0=",
                "timestamp_header": "x-slack-request-timestamp",
                "basestring_template": "v0:{timestamp}:{body}",
                "max_skew_secs": 300,
                "identity": {"subject_pointer": "/event/user", "namespace_pointer": "/team_id"},
                "text_pointer": "/event/text",
                "conversation_pointer": "/event/channel",
                "thread_pointer": "/event/thread_ts",
                "guards": {
                    "require_equals": [
                        {"pointer": "/type", "value": "event_callback"},
                        {"pointer": "/event/type", "value": "message"}
                    ],
                    "require_present": ["/event/user", "/event/text"],
                    "require_absent": ["/event/bot_id", "/event/subtype"]
                }
            }
        }),
    )?;
    let credential_path = std::env::temp_dir().join(unique("journey-slack-cred"));
    op_file(
        &admin,
        &[
            "channel-instance",
            "put",
            "--credential-out",
            credential_path.to_str().unwrap(),
        ],
        &json!({
            "id": SLACK_INSTANCE, "type": "slack", "config": {},
            "verification_credential": "e2e-slack-verify", "verification_namespace": SLACK_TEAM,
        }),
    )?;
    let image = resolve_registry_digest_ref("e2e")
        .context("the registry addon's digest for tool-http-get:e2e")?;
    op_file(
        &admin,
        &["registry", "put", "tool"],
        &json!({
            "name": SLACK_TOOL, "image": image, "description": "fetches a path from the echo upstream",
            "args_json_schema": {"type": "object"}, "credentials": ["echo-passthrough"],
            "resources": {}, "timeout_seconds": 30, "needs_workspace": false
        }),
    )?;
    op_file(
        &admin,
        &["role", "put", SLACK_ROLE],
        &json!({"permissions": [
            {"verb": "invoke", "resource": format!("tool:{SLACK_TOOL}")},
            {"verb": "invoke", "resource": "credential:echo-passthrough"},
        ]}),
    )?;
    op(
        &admin,
        &["user", "create", "--username", SLACK_LOCAL_USER],
        None,
    )?;
    for (kind, subject) in [
        ("user", SLACK_LOCAL_USER),
        ("channel_instance", SLACK_INSTANCE),
    ] {
        op(
            &admin,
            &[
                "binding",
                "create",
                "--role",
                SLACK_ROLE,
                "--subject-kind",
                kind,
                "--subject",
                subject,
            ],
            None,
        )?;
    }
    op(
        &admin,
        &[
            "link-identity",
            "--provider",
            &format!("channel:{SLACK_INSTANCE}"),
            "--subject",
            &format!("{SLACK_TEAM}:{SLACK_USER_ID}"),
            "--username",
            SLACK_LOCAL_USER,
        ],
        None,
    )?;

    // The signing secret lives in the broker (the coordinator never holds it).
    patch_secret_string(
        "broker-credentials",
        "slack-signing-secret",
        E2E_SLACK_SIGNING_SECRET,
    )?;
    restart_deployment_and_wait_stable("broker", "app=broker")?;

    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = WebhookProcess::start(
        &channel_webhook_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        SLACK_INSTANCE,
        &credential_path,
    )?;
    let _ = std::fs::remove_file(&credential_path);
    let call = |marker: &str| format!("CALL_TOOL:{SLACK_TOOL}:{{\"path\":\"/get?m={marker}\"}}");

    // 1. The linked user's signed event: the model calls the tool, a Job of the digest-pinned image runs, the reply has its output.
    let event = sign_slack_event(
        SLACK_TEAM,
        SLACK_USER_ID,
        &conv_ok,
        &call("jsl-signed-1"),
        "event_callback",
        None,
        0,
    );
    ensure!(
        post_webhook(&adapter, &event)? == 202,
        "the vehicle accepts a well-formed POST"
    );
    let reply = await_assistant_text(&conv_ok, "the reply to the signed event", |t| {
        t.contains("jsl-signed-1")
    })?;
    ensure!(reply.starts_with("tool result received:"), "{reply}");
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
             WHERE c.conversation_ref = '{conv_ok}' AND m.role = 'tool' AND m.content::text LIKE '%jsl-signed-1%'"
        ))? == "1",
        "the Job's output is the stored tool result"
    );
    let owner = psql_scalar(&format!(
        "SELECT DISTINCT u.username FROM turn t JOIN \"user\" u ON u.id = t.principal_id \
         WHERE t.channel_instance_id = '{SLACK_INSTANCE}' AND t.conversation_ref = '{conv_ok}'"
    ))?;
    ensure!(
        owner == SLACK_LOCAL_USER,
        "the turn ran as the linked user: {owner:?}"
    );

    // 2. The same request from a Slack user nobody linked: correctly signed, but it is not this user, so there is no tool for it.
    let jobs_before = job_names()?;
    let event = sign_slack_event(
        SLACK_TEAM,
        "UJ-STRANGER",
        &conv_stranger,
        &call("jsl-stranger-2"),
        "event_callback",
        None,
        0,
    );
    ensure!(post_webhook(&adapter, &event)? == 202);
    let settled = wait_until(
        "the stranger's turn to end",
        BUDGET,
        Duration::from_millis(500),
        || {
            let n = psql_scalar(&format!(
                "SELECT count(*) FROM turn WHERE channel_instance_id = '{SLACK_INSTANCE}' AND conversation_ref = '{conv_stranger}' AND state NOT IN ('running', 'queued')"
            ))?;
            Ok((n != "0").then_some(n))
        },
        || "no finished turn".to_string(),
    );
    let texts = psql_scalar(&format!(
        "SELECT coalesce(string_agg(m.content::text, ' '), '') FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.conversation_ref = '{conv_stranger}'"
    ))?;
    ensure!(
        !texts.contains("\"url\"") && job_names()?.iter().all(|j| jobs_before.contains(j)),
        "an unlinked sender ran the tool (turn settled: {settled:?}): {texts}"
    );

    // 3. A body changed after signing is refused by the coordinator and never becomes a turn.
    let mut tampered = sign_slack_event(
        SLACK_TEAM,
        SLACK_USER_ID,
        &conv_tampered,
        "hello there",
        "event_callback",
        None,
        0,
    );
    let pos = tampered
        .body
        .windows(5)
        .position(|w| w == b"hello")
        .context("the text is in the body")?;
    tampered.body[pos] ^= 0x01;
    post_webhook(&adapter, &tampered)?;
    wait_for_log_line(
        "coordinator",
        &format!("rejecting turn: signed_webhook verification failed reason=\"signature_invalid\" instance_id={SLACK_INSTANCE}"),
        Duration::from_secs(30),
    )?;
    assert_no_reply_in_conversation(&conv_tampered, Duration::from_secs(5))?;

    // 4. The operator's record: the conversation is listed under the instance and the tool call is audited as the linked user.
    let listed = op(
        &admin,
        &[
            "conversation",
            "ls",
            "--channel-instance",
            SLACK_INSTANCE,
            "--ref",
            &conv_ok,
        ],
        None,
    )?;
    ensure!(listed.contains(&conv_ok), "conversation ls: {listed:?}");
    ensure!(
        psql_scalar(&format!(
            "SELECT count(*) > 0 FROM authz_audit a JOIN \"user\" u ON u.id = a.principal WHERE u.username = '{SLACK_LOCAL_USER}' \
             AND a.resource = 'tool:{SLACK_TOOL}' AND a.verdict = 'allow'"
        ))? == "t",
        "the tool call is audited as the linked user"
    );
    drop(adapter);
    drop(sweep);
    Ok(())
}

// ---------- journey 4: Matrix and channel-http, one person ----------

const MATRIX_INSTANCE: &str = "matrix-e2e";
const MATRIX_HTTP_INSTANCE: &str = "journey-matrix-http";
const MATRIX_PERSON: &str = "journey-two-channels";
/// The fixture user of the shared `matrix-e2e` instance (matrix.rs seeds the same name; the fixture replaces only its own user).
const MATRIX_FIXTURE_USER: &str = "matrix-linked-user";
const CONDUIT_SERVER_NAME: &str = "conduit.kubeclaw-e2e.svc.cluster.local";

/// A logged-in account on the Conduit homeserver, with its `/sync` cursor.
struct MatrixUser {
    client: reqwest::blocking::Client,
    base: String,
    token: String,
    mxid: String,
    cursor: String,
}

fn matrix_segment(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl MatrixUser {
    /// Registers `username` (with the homeserver's registration token) and logs in.
    fn register(base: &str, username: &str, password: &str) -> Result<MatrixUser> {
        use base64::Engine;
        let encoded = kubectl(&[
            "-n",
            NAMESPACE,
            "get",
            "secret",
            "conduit-registration",
            "-o",
            "jsonpath={.data.token}",
        ])?;
        let reg_token =
            String::from_utf8(base64::engine::general_purpose::STANDARD.decode(encoded.trim())?)?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(40))
            .build()?;
        let resp = client
            .post(format!("{base}/_matrix/client/v3/register"))
            .json(&json!({"username": username, "password": password, "auth": {"type": "m.login.registration_token", "token": reg_token}}))
            .send()
            .context("POST /register")?;
        ensure!(
            resp.status().is_success(),
            "registering {username}: {} {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
        let login: Value = client
            .post(format!("{base}/_matrix/client/v3/login"))
            .json(&json!({"type": "m.login.password", "identifier": {"type": "m.id.user", "user": username}, "password": password}))
            .send()
            .context("POST /login")?
            .json()?;
        let field = |k: &str| {
            login[k]
                .as_str()
                .map(str::to_string)
                .with_context(|| format!("no {k} in /login: {login}"))
        };
        Ok(MatrixUser {
            client,
            base: base.to_string(),
            token: field("access_token")?,
            mxid: field("user_id")?,
            cursor: String::new(),
        })
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        let resp = self
            .client
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .with_context(|| format!("POST {path}"))?;
        ensure!(
            resp.status().is_success(),
            "POST {path}: {} {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
        Ok(resp.json()?)
    }

    fn create_room(&self) -> Result<String> {
        self.post("/_matrix/client/v3/createRoom", json!({}))?["room_id"]
            .as_str()
            .map(str::to_string)
            .context("no room_id")
    }

    fn invite(&self, room: &str, mxid: &str) -> Result<()> {
        self.post(
            &format!("/_matrix/client/v3/rooms/{}/invite", matrix_segment(room)),
            json!({"user_id": mxid}),
        )
        .map(|_| ())
    }

    /// Sends a text message to the room, as a person typing it would.
    fn send(&self, room: &str, text: &str) -> Result<()> {
        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            self.base,
            matrix_segment(room),
            matrix_segment(&unique("txn"))
        );
        let resp = self
            .client
            .put(url)
            .bearer_auth(&self.token)
            .json(&json!({"msgtype": "m.text", "body": text}))
            .send()
            .context("PUT /send")?;
        ensure!(
            resp.status().is_success(),
            "sending {text:?}: {} {}",
            resp.status(),
            resp.text().unwrap_or_default()
        );
        Ok(())
    }

    fn sync(&mut self, timeout_ms: u64) -> Result<Vec<Value>> {
        let url = if self.cursor.is_empty() {
            format!("{}/_matrix/client/v3/sync?timeout=0", self.base)
        } else {
            format!(
                "{}/_matrix/client/v3/sync?since={}&timeout={timeout_ms}",
                self.base,
                matrix_segment(&self.cursor)
            )
        };
        let resp = self
            .client
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .context("GET /sync")?;
        ensure!(resp.status().is_success(), "/sync: {}", resp.status());
        let body: Value = resp.json()?;
        if let Some(next) = body["next_batch"].as_str() {
            self.cursor = next.to_string();
        }
        Ok(body["rooms"]["join"]
            .as_object()
            .map(|rooms| {
                rooms
                    .values()
                    .flat_map(|r| {
                        r["timeline"]["events"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Reads the room until an event satisfies `wanted`; events are consumed, so call in the order replies are expected.
    fn wait_event(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Result<Value> {
        let deadline = std::time::Instant::now() + BUDGET;
        let mut seen: Vec<String> = vec![];
        loop {
            for ev in self.sync(5_000)? {
                if wanted(&ev) {
                    return Ok(ev);
                }
                seen.push(format!("{}: {}", ev["sender"], ev["content"]["body"]));
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "{what} did not arrive within {BUDGET:?}; other events: {seen:?}"
            );
        }
    }

    /// Waits for a message from `sender` whose body satisfies `wanted`, and returns the body.
    fn wait_message(
        &mut self,
        sender: &str,
        what: &str,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<String> {
        let ev = self.wait_event(what, |ev| {
            ev["type"] == "m.room.message"
                && ev["sender"] == sender
                && ev["content"]["body"].as_str().is_some_and(&wanted)
        })?;
        Ok(ev["content"]["body"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }
}

/// How many room events the coordinator has recorded for the Matrix instance.
fn inbound_seen() -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = '{MATRIX_INSTANCE}'"
    ))?
    .parse()
    .context("inbound_seen count")
}

fn wait_inbound(at_least: i64) -> Result<()> {
    wait_until(
        "the room message to reach the coordinator",
        BUDGET,
        Duration::from_millis(300),
        || Ok((inbound_seen()? >= at_least).then_some(())),
        || format!("{:?}", inbound_seen()),
    )
}

/// How many assistant messages on the Matrix instance echo `text`.
fn room_echoes(text: &str) -> Result<String> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = '{MATRIX_INSTANCE}' AND m.role = 'assistant' AND m.content::text LIKE '%echo: {text}%'"
    ))
}

// The same person reaches the assistant from a Matrix room (a real Conduit homeserver; the coordinator verifies every sender with
// the homeserver through the broker) and from channel-http. One KubeClaw user is linked to both identities, so the operator's
// budget and disable apply to the person wherever they type, while each channel keeps its own conversation.
#[test]
fn a_matrix_user_and_the_same_person_on_http_share_grants_budget_and_status() -> Result<()> {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    let _ring = shared_ring();
    let run = unique("jm").replace('-', "");
    let sweep = Sweep(vec![
        format!("UPDATE tool_manifest SET requires_approval = false WHERE name = '{GATED}'"),
        format!("DELETE FROM conversation WHERE channel_instance_id IN ('{MATRIX_INSTANCE}', '{MATRIX_HTTP_INSTANCE}')"),
        format!("DELETE FROM usage_budget WHERE user_id IN (SELECT id FROM \"user\" WHERE username = '{MATRIX_PERSON}')"),
        format!("DELETE FROM llm_usage WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{MATRIX_PERSON}')"),
        format!("DELETE FROM llm_usage_daily WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{MATRIX_PERSON}')"),
        format!("DELETE FROM identity WHERE provider = 'channel:{MATRIX_INSTANCE}' AND user_id IN (SELECT id FROM \"user\" WHERE username = '{MATRIX_PERSON}')"),
    ]);
    sweep.run();

    // The homeserver side: the person's account, the bot's account, and the bot's token in the broker.
    ensure!(
        wait_for_deployment("conduit", Duration::from_secs(120)) == RolloutOutcome::Ready,
        "HARNESS_BROKEN: deployment/conduit never became Ready"
    );
    let conduit = PortForward::start("conduit", 6167)?;
    let base = format!("http://127.0.0.1:{}", conduit.local_port);
    let mut person = MatrixUser::register(&base, &format!("person{run}"), "person-pw-e2e")?;
    let bot = MatrixUser::register(&base, &format!("bot{run}"), "bot-pw-e2e")?;
    ensure!(
        person.mxid.ends_with(&format!(":{CONDUIT_SERVER_NAME}")),
        "mxid: {}",
        person.mxid
    );
    patch_secret_string("broker-credentials", "matrix-bot-token", &bot.token)?;
    restart_deployment_and_wait_stable("broker", "app=broker")?;

    // KubeClaw side. The person is the http fixture's user (with the tool grants); the Matrix instance gets the same tools in its
    // ceiling through a fixture user nobody uses, and the operator links the person's mxid to the person.
    let tools = [
        "--register-tool",
        REGISTER_HTTP_GET,
        "--grant-tool",
        "http_get",
        "--register-tool",
        REGISTER_GATED,
        "--grant-tool",
        GATED,
    ];
    let http_credential = seed_e2e_fixture_with_capability_and(
        MATRIX_HTTP_INSTANCE,
        MATRIX_PERSON,
        &[],
        &[],
        &tools,
    )?;
    let manifest_sql = format!(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, allowed_entries) \
         VALUES ('matrix', 'registry.example/kubeclaw-channel-matrix@sha256:{}', 'brokered', 'matrix_event', '{{}}'::jsonb, ARRAY['matrix-client']) \
         ON CONFLICT (type) DO UPDATE SET verification = 'matrix_event', allowed_entries = ARRAY['matrix-client']",
        "3".repeat(64)
    );
    psql_scalar(&manifest_sql)?;
    let matrix_credential = seed_e2e_fixture_with_capability_and_type(
        MATRIX_INSTANCE,
        "matrix",
        MATRIX_FIXTURE_USER,
        &[],
        &[],
        &tools,
    )?;
    psql_scalar("UPDATE channel_manifest SET verification = 'matrix_event' WHERE type = 'matrix'")?;
    set_gated(true)?;
    let minted =
        mint_channel_token_via_cli(ADMIN, ADMIN_PW, "matrix", "matrix-client", "channel-matrix")?;
    create_binary_secret_multi(
        "channel-matrix-credentials",
        &[
            ("credential", matrix_credential.as_bytes()),
            ("token", minted.token.as_bytes()),
        ],
    )?;
    let manifest = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/channel-matrix.yaml"),
    )?
    .replace(
        "@unset-until-e2e-run-sets-it:conduit.kubeclaw-e2e.svc.cluster.local",
        &bot.mxid,
    );
    kubectl_apply(&manifest)?;
    // The adapter is not Ready until it holds a credential and the bot's id; restart it so it reads this run's.
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "restart",
        "deployment/channel-matrix",
    ])?;
    kubectl(&[
        "-n",
        NAMESPACE,
        "rollout",
        "status",
        "deployment/channel-matrix",
        "--timeout=180s",
    ])?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    op(
        &admin,
        &[
            "link-identity",
            "--provider",
            &format!("channel:{MATRIX_INSTANCE}"),
            "--subject",
            &person.mxid,
            "--username",
            MATRIX_PERSON,
        ],
        None,
    )?;

    // The http side of the same person.
    let credential_file = write_temp_credential(MATRIX_HTTP_INSTANCE, &http_credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let http = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        MATRIX_HTTP_INSTANCE,
        &credential_file,
    )?;
    let http_conv = unique("jm-http");
    let http_say = |text: &str| http.say("e2e-user", &http_conv, text, &unique("jm-key"));

    // 1. A room with the bot. The person asks for a tool there and reads the result in the room.
    let room = person.create_room()?;
    person.invite(&room, &bot.mxid)?;
    person.sync(0)?;
    let bot_mxid = bot.mxid.clone();
    person.wait_event("the bot joining the room", |ev| {
        ev["type"] == "m.room.member"
            && ev["state_key"] == bot_mxid.as_str()
            && ev["content"]["membership"] == "join"
    })?;
    let opening = format!("hello from matrix {run}");
    person.send(&room, &opening)?;
    person.wait_message(&bot.mxid, "the echo in the room", |b| {
        b == format!("echo: {opening}")
    })?;
    person.send(&room, &fetch("http_get", "jm-room-1"))?;
    person.wait_message(&bot.mxid, "the tool result in the room", |b| {
        b.contains("jm-room-1") && b.starts_with("tool result received:")
    })?;
    let turn_user = psql_scalar(&format!(
        "SELECT DISTINCT u.username FROM turn t JOIN \"user\" u ON u.id = t.principal_id WHERE t.channel_instance_id = '{MATRIX_INSTANCE}' AND t.conversation_ref = '{room}'"
    ))?;
    ensure!(
        turn_user == MATRIX_PERSON,
        "the room's turns ran as the linked person: {turn_user:?}"
    );

    // 2. A gated tool: the prompt is posted in the room, the person approves by replying there, the result follows.
    person.send(&room, &fetch(GATED, "jm-approved-2"))?;
    let prompt = person.wait_message(&bot.mxid, "the approval prompt in the room", |b| {
        b.starts_with("Approval needed:")
    })?;
    let code = approval_prompt_code(&prompt);
    ensure!(!code.is_empty(), "no code in the prompt: {prompt:?}");
    person.send(&room, &format!("/approve {code}"))?;
    person.wait_message(&bot.mxid, "the approved tool's result in the room", |b| {
        b.contains("jm-approved-2")
    })?;

    // 3. The same person on channel-http has the same grants and a conversation of their own.
    let http_opening = format!("hello from http {run}");
    ensure!(http_say(&http_opening)? == format!("echo: {http_opening}"));
    ensure!(
        http_say(&fetch("http_get", "jm-http-3"))?.contains("jm-http-3"),
        "the grant holds on http"
    );
    ensure!(
        http_say("RECALL")? == http_opening,
        "the http conversation does not contain the room's messages"
    );

    // 4. A 1-token budget on the person stops both channels; removed, both answer again.
    op(
        &admin,
        &[
            "usage",
            "budget",
            "set",
            "--user",
            MATRIX_PERSON,
            "--metric",
            "tokens",
            "--period",
            "day",
            "--max",
            "1",
        ],
        None,
    )?;
    let refusal = format!("usage budget reached (user {MATRIX_PERSON}, day)");
    let (status, body) = http.say_raw(
        "e2e-user",
        &http_conv,
        "over budget on http?",
        &unique("jm-key"),
    )?;
    ensure!(
        status < 500 && body.contains(&refusal),
        "http over budget: HTTP {status} {body}"
    );
    // The coordinator records every room event it was handed (`inbound_seen`), so the test knows the message arrived while the
    // budget was still in force before it lifts it.
    let arrived = inbound_seen()?;
    person.send(&room, "over budget in the room?")?;
    wait_inbound(arrived + 1)?;
    op(
        &admin,
        &[
            "usage",
            "budget",
            "remove",
            "--user",
            MATRIX_PERSON,
            "--metric",
            "tokens",
            "--period",
            "day",
        ],
        None,
    )?;
    person.send(&room, "back within budget")?;
    person.wait_message(&bot.mxid, "the room answering again", |b| {
        b == "echo: back within budget"
    })?;
    ensure!(
        room_echoes("over budget in the room?")? == "0",
        "the over-budget room message was answered"
    );
    ensure!(http_say("back on http")? == "echo: back on http");

    // 5. Disabled, the person is refused on http and gets no answer in the room; enabled, both work.
    op(&admin, &["user", "disable", MATRIX_PERSON], None)?;
    let (_, body) = http.say_raw(
        "e2e-user",
        &http_conv,
        "am I locked out?",
        &unique("jm-key"),
    )?;
    ensure!(
        body.contains("not permitted") && !body.contains("echo:"),
        "http while disabled: {body}"
    );
    let arrived = inbound_seen()?;
    person.send(&room, "am I locked out here too?")?;
    wait_inbound(arrived + 1)?;
    op(&admin, &["user", "enable", MATRIX_PERSON], None)?;
    person.send(&room, "and now?")?;
    person.wait_message(&bot.mxid, "the room answering after enable", |b| {
        b == "echo: and now?"
    })?;
    ensure!(
        room_echoes("am I locked out here too?")? == "0",
        "a disabled person was answered in the room"
    );
    ensure!(http_say("and on http?")? == "echo: and on http?");
    Ok(())
}
