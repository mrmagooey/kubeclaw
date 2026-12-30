// e2e/tests/mandatory_hook_scope.rs
//
// Mandatory hook coverage (docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 8.3), the two tests that need `summarise`:
//   * an `all` `kubeclaw.on_tool_call` guard (echo) also runs on a user-mode `/mcp` capability tool call (summarise ->
//     echo__echo). echo is both guard and callee and its rewrite trigger survives its own rewrite, so the turn path and the
//     gateway path are told apart by the `authz_audit.via` of the `guard:echo` rows: `channel:<instance>` (turn) versus
//     `gateway:capability:summarise` (/mcp);
//   * an `all` guard that declares `uses` is called with a SERVICE delegation as `svc:echo`, never a user-mode one: observed as
//     the closed-guard refusal before `capability service-token mint echo` and the pass after it (echo cannot expose the token;
//     the token content is asserted in the coordinator integration tests).
// Every fixture is registered through the admin PUT (the seed's `--register-capability` resets `hook_config`, so it is always
// followed by the PUTs). The audit rows are written inside the hook run, before the turn's End, so each assertion reads state
// only after `say_done` has returned the terminal event.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with the coordinator, capability-echo and capability-summarise images
// built from this branch, and must run with `--test-threads=1`.
mod support;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use support::*;

const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const SUMMARISE_ENDPOINT: &str = "http://capability-summarise.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const ADMIN_PASSWORD: &str = "correct-horse-battery-mhs-e2e";
const PRE: &str = "kubeclaw.on_turn_pre";
const CALL: &str = "kubeclaw.on_tool_call";
const RESULT: &str = "kubeclaw.on_tool_result";
const USER: &str = "e2e-user";
/// echo's rewrite trigger; its rewrite (`guard-call-rewritten`) still contains it, so the gateway pass rewrites again.
/// echo appends " [tagged]" to a string carrying this and KEEPS the trigger, so every guard pass (turn path, then `/mcp`) rewrites again.
const TRIGGER: &str = "guard-call-tag";

fn temp_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("kubeclaw-e2e-mhs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .expect("write temp file");
    path
}

/// `kubeclaw-admin <args> --file <body> --token <token>`; the temp file is removed afterwards.
fn admin_put(admin: &AdminSession, args: &[&str], body: &Value) -> Result<()> {
    let file = temp_file("body", &body.to_string());
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--file", file.to_str().unwrap(), "--token", &admin.token]);
    let result = run_admin_cli(&admin.binary, &admin.addr, &full, None);
    let _ = std::fs::remove_file(&file);
    let (ok, _out, stderr) = result?;
    if !ok {
        bail!("kubeclaw-admin {args:?} failed: {stderr}");
    }
    Ok(())
}

/// On drop, puts the shared registration `name` back as it was when this test started.
struct Restore<'a> {
    admin: &'a AdminSession,
    name: &'static str,
    /// `Some(None)` = confirmed absent (delete on drop); `Some(Some(m))` = put `m` back; `None` = the snapshot failed, so
    /// restore nothing rather than delete a registration that may exist.
    original: Option<Option<Value>>,
}

impl<'a> Restore<'a> {
    fn snapshot(admin: &'a AdminSession, name: &'static str) -> Self {
        let original = match admin.json(&["registry", "get", "capability", "--name", name]) {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.remove("health"); // served, not part of the manifest
                }
                Some(Some(v))
            }
            Err(e) if format!("{e:#}").contains("not found:") => Some(None),
            Err(e) => {
                eprintln!("Restore({name}): snapshot failed, it will not be restored: {e:#}");
                None
            }
        };
        Restore { admin, name, original }
    }
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        let result = match &self.original {
            None => return,
            Some(Some(m)) => admin_put(self.admin, &["registry", "put", "capability"], m),
            Some(None) => run_admin_cli(
                &self.admin.binary,
                &self.admin.addr,
                &["registry", "delete", "capability", "--name", self.name, "--token", &self.admin.token],
                None,
            )
            .map(|_| ()),
        };
        if let Err(e) = result {
            eprintln!("Restore({}): restoring the registration failed: {e:#}", self.name);
        }
    }
}

/// Leaves `svc:echo` disabled on drop (a test that minted it must not leave a live service principal for the next suite).
struct DisableEchoService<'a>(&'a AdminSession);

impl Drop for DisableEchoService<'_> {
    fn drop(&mut self) {
        let _ = run_admin_cli(&self.0.binary, &self.0.addr, &["user", "disable", "svc:echo", "--token", &self.0.token], None);
    }
}

fn ready(deployment: &str) -> Result<()> {
    if wait_for_deployment(deployment, Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/{deployment} never became Ready");
    }
    Ok(())
}

/// echo with the given hooks, `hook_config` and optional `uses` (a PUT is a full replace).
fn put_echo(admin: &AdminSession, hooks: &[&str], hook_config: Value, uses: Option<Value>) -> Result<()> {
    let mut m = json!({"name": "echo", "image": format!("ghcr.io/kubeclaw/echo@sha256:{DIGEST}"), "endpoint": ECHO_ENDPOINT,
                       "credentials": [], "hooks": hooks, "hook_config": hook_config});
    if let Some(u) = uses {
        m["uses"] = u;
    }
    admin_put(admin, &["registry", "put", "capability"], &m)
}

/// summarise declaring `uses {"llm": true, "capabilities": ["echo"]}` (registered after echo: `uses` must name a registered capability).
fn put_summarise(admin: &AdminSession) -> Result<()> {
    admin_put(
        admin,
        &["registry", "put", "capability"],
        &json!({"name": "summarise", "image": format!("ghcr.io/kubeclaw/summarise@sha256:{DIGEST}"), "endpoint": SUMMARISE_ENDPOINT,
                "credentials": [], "hooks": [], "uses": {"llm": true, "capabilities": ["echo"]}}),
    )
}

fn start_adapter(instance: &str, credential: &str) -> Result<(ChannelHttpProcess, PortForward)> {
    let credential_file = temp_file(&format!("{instance}-credential"), credential);
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &channel_http_binary()?,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        instance,
        &credential_file,
    )?;
    Ok((adapter, coord_pf))
}

/// Seeds the instance + user, then (the seed resets `hook_config` and `uses`) registers echo and summarise through the admin PUT.
fn setup(admin: &AdminSession, instance: &str, user: &str, grants: &[&str], echo_hooks: &[&str], echo_cfg: Value) -> Result<(ChannelHttpProcess, PortForward)> {
    let credential = seed_e2e_fixture_with_capability(
        instance,
        user,
        grants,
        &[("echo", ECHO_ENDPOINT, &[CALL]), ("summarise", SUMMARISE_ENDPOINT, &[])],
    )?;
    put_echo(admin, echo_hooks, echo_cfg, None)?;
    put_summarise(admin)?;
    start_adapter(instance, &credential)
}

fn principal_uuid(username: &str) -> Result<String> {
    let id = psql_scalar(&format!(r#"SELECT id FROM "user" WHERE username = '{username}'"#))?;
    if id.is_empty() {
        bail!("no user {username}");
    }
    Ok(id)
}

fn audit_high_water() -> Result<i64> {
    psql_scalar("SELECT coalesce(max(id), 0) FROM authz_audit")?.parse().context("max(authz_audit.id)")
}

/// `guard:echo` rows after `hw` for this end user with this reason and `via`.
fn guard_rows(hw: i64, principal: &str, reason: &str, via: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND principal = '{principal}' AND resource = 'guard:echo' \
         AND reason = '{reason}' AND via = '{via}'"
    ))?
    .parse()
    .context("guard rows")
}

/// Every `guard:%` row after `hw` for this end user, whatever the reason or `via`.
fn guard_rows_total(hw: i64, principal: &str) -> Result<i64> {
    psql_scalar(&format!("SELECT count(*) FROM authz_audit WHERE id > {hw} AND principal = '{principal}' AND resource LIKE 'guard:%'"))?
        .parse()
        .context("guard rows total")
}

fn user_rows(conv: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = 'user'"
    ))?
    .parse()
    .context("user rows")
}

fn rows_containing(conv: &str, role: &str, needle: &str) -> Result<i64> {
    psql_scalar(&format!(
        "SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = '{conv}' AND m.role = '{role}' AND m.content::text LIKE '%{needle}%'"
    ))?
    .parse()
    .context("rows containing")
}

/// channel-http renders a turn error into the done event's `text` as `Error { code: "turn_error", message: "<wire text>" }`.
fn turn_error_text(done: &Value) -> Option<String> {
    let text = done["text"].as_str()?;
    if !text.contains(r#"code: "turn_error""#) {
        return None;
    }
    const PREFIX: &str = r#"message: ""#;
    let start = text.find(PREFIX)? + PREFIX.len();
    let end = text[start..].find('"')?;
    Some(text[start..start + end].to_string())
}

/// One turn in which the model calls `summarise__summarise_via_echo` with the rewrite trigger; returns the conversation ref.
fn relay_turn(adapter: &ChannelHttpProcess, tag: &str) -> Result<String> {

    let conv = unique(tag);
    let text = format!(r#"CALL_TOOL:summarise__summarise_via_echo:{{"text":"relay {TRIGGER} please"}}"#);
    // Wait for the user-visible End: the guard audit rows were written inside the hook runs before it.
    let _done = adapter.say_done(USER, &conv, &text, &unique("k"))?;
    Ok(conv)
}

/// Spec 8.3: an `all` `on_tool_call` guard guards a capability-to-capability `/mcp` call under a user-mode delegation.
#[test]
fn an_on_tool_call_guard_guards_a_capability_to_capability_mcp_call() -> Result<()> {
    ensure_control_plane()?;
    ready("capability-echo")?;
    ready("capability-summarise")?;
    let admin = admin_session("mhs-admin-mcp", ADMIN_PASSWORD)?;
    // dropped in reverse order: echo is restored first, then summarise (whose `uses` names echo)
    let _restore_summarise = Restore::snapshot(&admin, "summarise");
    let _restore_echo = Restore::snapshot(&admin, "echo");
    let all = json!({CALL: {"budget_secs": 10, "scope": "all"}});

    // 1. A user who may call both capabilities. The turn path guards the call to summarise (via `channel:<instance>`); summarise
    //    then calls echo through `/mcp` and the gateway pass guards THAT call (via `gateway:capability:summarise`).
    let instance = "http-e2e-mhs-mcp";
    let (adapter, _pf) = setup(&admin, instance, "mhs-mcp-user", &["capability:summarise", "capability:echo", "llm:messages"], &[CALL], all.clone())?;
    let principal = principal_uuid("mhs-mcp-user")?;
    let hw = audit_high_water()?;
    let conv1 = relay_turn(&adapter, "mhs-mcp")?;
    assert_eq!(guard_rows(hw, &principal, "call_rewritten", &format!("channel:{instance}"))?, 1, "the turn-path pass guarded the call to summarise");
    assert_eq!(
        guard_rows(hw, &principal, "call_rewritten", "gateway:capability:summarise")?,
        1,
        "the /mcp pass guarded summarise's call to echo (the tag keeps the trigger, so it fires again)"
    );
    let digest_rows: i64 = psql_scalar(&format!(
        "SELECT count(*) FROM authz_audit WHERE id > {hw} AND principal = '{principal}' AND resource = 'guard:echo' \
         AND reason LIKE 'call_rewritten_digest;args_sha256=%' AND via = 'gateway:capability:summarise'"
    ))?
    .parse()
    .context("digest rows")?;
    assert_eq!(digest_rows, 1, "the /mcp rewrite also left its digest row");
    assert_eq!(guard_rows_total(hw, &principal)?, 4, "the turn-path row and the gateway row, each with its digest row");
    assert!(rows_containing(&conv1, "tool", "[tagged] [tagged]")? >= 1, "the nested echo call ran on text tagged by both passes: {conv1}");

    // 2. Control: no guard declared. The same turn writes no guard row at all, and the nested echo call really happens (the
    //    callee's own text is in history), so "no gateway row" cannot mean "the nested call never ran".
    put_echo(&admin, &[], json!({}), None)?;
    let hw = audit_high_water()?;
    let conv = relay_turn(&adapter, "mhs-mcp-ctl")?;
    assert_eq!(guard_rows_total(hw, &principal)?, 0, "no guard declared, no guard rows");
    assert!(rows_containing(&conv, "tool", "verified principal")? >= 1, "the nested echo call ran: {conv}");

    // 3. A user who may call summarise but NOT echo. Under `all` the turn-path pass still guards the call to summarise (the
    //    guard needs no grant) but the /mcp call to echo is refused before the guards, so a refused call is never shown to one.
    put_echo(&admin, &[CALL], all.clone(), None)?;
    let instance2 = "http-e2e-mhs-noecho";
    let (adapter2, _pf2) = setup(&admin, instance2, "mhs-noecho-user", &["capability:summarise", "llm:messages"], &[CALL], all)?;
    let principal2 = principal_uuid("mhs-noecho-user")?;
    let hw = audit_high_water()?;
    let _conv = relay_turn(&adapter2, "mhs-noecho")?;
    assert_eq!(guard_rows(hw, &principal2, "call_rewritten", &format!("channel:{instance2}"))?, 1, "scope all: guarded without the grant");
    assert_eq!(guard_rows(hw, &principal2, "call_rewritten", "gateway:capability:summarise")?, 0, "the refused /mcp call was never shown to the guard");

    // 4. Flip to `granted`: the same ungranted user is no longer guarded on either path.
    put_echo(&admin, &[CALL], json!({CALL: {"budget_secs": 10}}), None)?;
    let hw = audit_high_water()?;
    let _conv = relay_turn(&adapter2, "mhs-noecho-granted")?;
    assert_eq!(guard_rows_total(hw, &principal2)?, 0, "scope granted and no grant: not guarded");
    Ok(())
}

/// An `own_runs` guard is never shown a nested `/mcp` call (summarise's call to echo): no guard row on either path, while the same
/// turn under `granted` is guarded on the gateway path (positive control) and the nested call really ran in both.
#[test]
fn an_own_runs_guard_gets_no_nested_mcp_call() -> Result<()> {
    ensure_control_plane()?;
    ready("capability-echo")?;
    ready("capability-summarise")?;
    let admin = admin_session("mhs-admin-own", ADMIN_PASSWORD)?;
    let _restore_summarise = Restore::snapshot(&admin, "summarise");
    let _restore_echo = Restore::snapshot(&admin, "echo");
    let own = json!({CALL: {"budget_secs": 10, "scope": "own_runs"}});
    let instance = "http-e2e-mhs-own";
    let user = "mhs-own-user";
    let (adapter, _pf) = setup(&admin, instance, user, &["capability:summarise", "capability:echo", "llm:messages"], &[CALL], own)?;
    let principal = principal_uuid(user)?;

    // own_runs: neither the turn-path call to summarise nor the nested /mcp call to echo reaches the guard, and the nested call ran
    let hw = audit_high_water()?;
    let conv = relay_turn(&adapter, "mhs-own")?;
    assert_eq!(guard_rows_total(hw, &principal)?, 0, "an own_runs guard is shown no call of an ordinary turn, nested or not");
    assert!(rows_containing(&conv, "tool", "verified principal")? >= 1, "the nested echo call ran: {conv}");

    // positive control: the same user and turn under `granted` ARE guarded on the nested path
    put_echo(&admin, &[CALL], json!({CALL: {"budget_secs": 10}}), None)?;
    let hw = audit_high_water()?;
    let _conv = relay_turn(&adapter, "mhs-own-granted")?;
    assert_eq!(
        guard_rows(hw, &principal, "call_rewritten", "gateway:capability:summarise")?,
        1,
        "the granted guard is shown the nested call"
    );
    Ok(())
}

/// One turn in which the model calls `summarise__summarise_via_echo` with `text`; echo returns that text, so a trigger in it
/// reaches the nested result. Returns the conversation ref.
fn relay_text_turn(adapter: &ChannelHttpProcess, tag: &str, text: &str) -> Result<String> {
    let conv = unique(tag);
    let say = format!(r#"CALL_TOOL:summarise__summarise_via_echo:{{"text":"{text}"}}"#);
    let _done = adapter.say_done(USER, &conv, &say, &unique("k"))?;
    Ok(conv)
}

/// An `all` `on_tool_result` guard judges the result of summarise's nested call to echo and replaces it before summarise sees it.
#[test]
fn an_on_tool_result_guard_replaces_a_capability_to_capability_mcp_result() -> Result<()> {
    ensure_control_plane()?;
    ready("capability-echo")?;
    ready("capability-summarise")?;
    let admin = admin_session("mhs-admin-res-rep", ADMIN_PASSWORD)?;
    let _restore_summarise = Restore::snapshot(&admin, "summarise");
    let _restore_echo = Restore::snapshot(&admin, "echo");
    let all = json!({RESULT: {"budget_secs": 10, "scope": "all", "include_content": true}});
    let nested = "gateway:capability:summarise";

    let instance = "http-e2e-mhs-res-rep";
    let user = "mhs-res-rep-user";
    let (adapter, _pf) = setup(&admin, instance, user, &["capability:summarise", "capability:echo", "llm:messages"], &[RESULT], all)?;
    let principal = principal_uuid(user)?;
    let hw = audit_high_water()?;
    let conv = relay_text_turn(&adapter, "mhs-res-rep", "relay guard-redact please")?;
    assert_eq!(guard_rows(hw, &principal, "result_replaced", nested)?, 1, "the nested result was replaced under the gateway via");
    assert_eq!(
        guard_rows(hw, &principal, "result_replaced", &format!("channel:{instance}"))?,
        0,
        "the replacement carries no trigger, so the turn-path guard had nothing to replace"
    );
    assert_eq!(rows_containing(&conv, "tool", "[redacted by echo]")?, 1, "the caller got the replacement: {conv}");
    assert_eq!(rows_containing(&conv, "tool", "verified principal")?, 0, "the callee's original never reached the caller: {conv}");

    // Control: no guard declared. The same turn writes no guard row and the original text is in the tool row.
    put_echo(&admin, &[], json!({}), None)?;
    let hw = audit_high_water()?;
    let conv = relay_text_turn(&adapter, "mhs-res-rep-ctl", "relay guard-redact please")?;
    assert_eq!(guard_rows_total(hw, &principal)?, 0, "no guard declared, no guard rows");
    assert!(rows_containing(&conv, "tool", "verified principal")? >= 1, "the nested call ran and its original text is in history: {conv}");
    Ok(())
}

/// An `all` `on_tool_result` guard that denies a nested result: the caller gets the fixed withheld error, never the callee text.
#[test]
fn an_on_tool_result_guard_denies_a_nested_result_and_the_caller_never_gets_it() -> Result<()> {
    ensure_control_plane()?;
    ready("capability-echo")?;
    ready("capability-summarise")?;
    let admin = admin_session("mhs-admin-res-deny", ADMIN_PASSWORD)?;
    let _restore_summarise = Restore::snapshot(&admin, "summarise");
    let _restore_echo = Restore::snapshot(&admin, "echo");
    let all = json!({RESULT: {"budget_secs": 10, "scope": "all", "include_content": true}});
    let granted = json!({RESULT: {"budget_secs": 10, "include_content": true}});
    let nested = "gateway:capability:summarise";

    let instance = "http-e2e-mhs-res-deny";
    let user = "mhs-res-deny-user";
    let (adapter, _pf) = setup(&admin, instance, user, &["capability:summarise", "capability:echo", "llm:messages"], &[RESULT], all)?;
    let principal = principal_uuid(user)?;
    let hw = audit_high_water()?;
    let conv = relay_text_turn(&adapter, "mhs-res-deny", "relay guard-withhold please")?;
    assert_eq!(guard_rows(hw, &principal, "result_denied", nested)?, 1, "the nested result was denied under the gateway via");
    assert_eq!(
        guard_rows(hw, &principal, "result_denied", &format!("channel:{instance}"))?,
        0,
        "the withheld text carries no trigger, so the turn-path guard was not the one that denied"
    );
    assert!(rows_containing(&conv, "tool", "tool result withheld by echo")? >= 1, "the caller got the fixed withheld error: {conv}");
    assert_eq!(rows_containing(&conv, "tool", "verified principal")?, 0, "the callee's text never reached the caller: {conv}");

    // Control: scope `granted` and a user who may call summarise but not echo. The nested /mcp call is attempted and refused at
    // the check phase, before there is a result, so the guard is never asked (this tests a refused call, not grant selection;
    // the denied user above, for the same trigger, is the positive control).
    let instance2 = "http-e2e-mhs-res-deny2";
    let user2 = "mhs-res-deny-nogrant";
    let (adapter2, _pf2) = setup(&admin, instance2, user2, &["capability:summarise", "llm:messages"], &[RESULT], granted)?;
    let principal2 = principal_uuid(user2)?;
    let hw = audit_high_water()?;
    let conv2 = relay_text_turn(&adapter2, "mhs-res-deny-ctl", "relay guard-withhold please")?;
    assert!(rows_containing(&conv2, "tool", "")? >= 1, "the nested call was attempted: the turn has a tool row: {conv2}");
    assert_eq!(rows_containing(&conv2, "tool", "verified principal")?, 0, "the refused call returned no callee text: {conv2}");
    assert_eq!(guard_rows(hw, &principal2, "result_denied", nested)?, 0, "the refused nested call was never shown to the guard");
    assert_eq!(guard_rows_total(hw, &principal2)?, 0, "no guard row of any kind for the ungranted user");
    Ok(())
}

/// Spec 8.3 / Ruling 7: an `all` guard that declares `uses` is called with a service delegation as `svc:echo`. A user-mode
/// delegation for this ungranted user would have been mintable without any service principal, so the closed-guard refusal
/// before the mint (and the pass after it) shows the service-mode path was taken.
#[test]
fn an_all_scope_guard_with_uses_gets_a_service_delegation() -> Result<()> {
    ensure_control_plane()?;
    ready("capability-echo")?;
    let admin = admin_session("mhs-admin-svc", ADMIN_PASSWORD)?;
    let _restore_echo = Restore::snapshot(&admin, "echo");
    let _disable = DisableEchoService(&admin);
    // start from "no usable svc:echo": disabling an absent principal fails, which is the same starting point
    let _ = run_admin_cli(&admin.binary, &admin.addr, &["user", "disable", "svc:echo", "--token", &admin.token], None);

    let instance = "http-e2e-mhs-svc";
    let credential = seed_e2e_fixture_with_capability(instance, "mhs-svc-user", &[], &[("echo", ECHO_ENDPOINT, &[PRE])])?;
    put_echo(&admin, &[PRE], json!({PRE: {"budget_secs": 10, "scope": "all", "on_error": "closed"}}), Some(json!({"llm": true})))?;
    let (adapter, _pf) = start_adapter(instance, &credential)?;

    // no service principal: the closed guard fails, so the turn is refused although the user holds no grant at all
    let conv = unique("mhs-svc-before");
    let done = adapter.say_done(USER, &conv, "plain words", &unique("k"))?;
    assert!(
        turn_error_text(&done).is_some_and(|t| t.contains("guard unavailable")),
        "a missing service principal fails the closed guard: {done}"
    );
    assert_eq!(user_rows(&conv)?, 0, "the refused message is not stored");

    // positive control: with the service principal minted the SAME turn passes
    mint_service_token(&admin, "echo")?;
    let conv = unique("mhs-svc-after");
    let done = adapter.say_done(USER, &conv, "plain words", &unique("k"))?;
    assert!(turn_error_text(&done).is_none(), "with svc:echo the guard is called and passes: {done}");
    assert_eq!(user_rows(&conv)?, 1);
    Ok(())
}
