//! Command-template tools end to end (docs/specs/2026-11-26-v2-exec-templates.md section 5). Vehicle: `tool-exec-fixture:e2e`, a
//! `FROM scratch` image holding only `/echo-args` (reference/echo-args); the `kubeclaw-exec-install` init container supplies the
//! executor. Three tools are registered with an `exec` block by a direct UPDATE of `tool_manifest` (the admin API refuses the
//! `:e2e`-tagged image, as tool_approval.rs notes): `echo_args` (the main template), `echo_args_exit` (an integer slot) and
//! `echo_args_orphan` (the fixture spawns a 30 s orphan, so the executor as PID 1 must clean up). A Drop guard deletes the rows
//! and the suite's conversations. Needs the images from `cd e2e && ./cluster-up.sh`; the tests share one channel (`SERIAL`).
mod support;

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde_json::json;
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "exec-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "exec-http";
const IMAGE: &str = "tool-exec-fixture:e2e";
const ECHO: &str = "echo_args";
const EXIT: &str = "echo_args_exit";
const ORPHAN: &str = "echo_args_orphan";
const TOOLS: [&str; 3] = [ECHO, EXIT, ORPHAN];

struct Restore;

impl Restore {
    fn sweep() {
        let names = TOOLS.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
        for sql in [
            format!("DELETE FROM tool_manifest WHERE name IN ({names})"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("exec_templates cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn set_manifest(tool: &str, schema: serde_json::Value, exec: serde_json::Value, timeout_seconds: u32) -> Result<()> {
    let tag = psql_scalar(&format!(
        "UPDATE tool_manifest SET args_json_schema = '{schema}'::jsonb, exec = '{exec}'::jsonb, timeout_seconds = {timeout_seconds}, \
         needs_workspace = false WHERE name = '{tool}'"
    ))?;
    ensure!(tag == "UPDATE 1", "registering {tool}: unexpected psql tag {tag:?}");
    Ok(())
}

impl Env {
    fn start() -> Result<Self> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let restore = Restore;
        Restore::sweep();
        let credential = seed_e2e_fixture(
            CHANNEL,
            USER,
            &TOOLS,
            &[(ECHO, IMAGE, ""), (EXIT, IMAGE, ""), (ORPHAN, IMAGE, "")],
        )?;
        set_manifest(
            ECHO,
            json!({
                "type": "object",
                "properties": {
                    "msg": {"type": "string"},
                    "loud": {"type": "boolean"},
                    "items": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["msg", "items"],
                "additionalProperties": false
            }),
            json!({
                "argv": ["/echo-args", "{msg}", {"if": "loud", "then": ["--loud"]}, "{items...}"],
                "stdin": "{msg}"
            }),
            60,
        )?;
        set_manifest(
            EXIT,
            json!({
                "type": "object",
                "properties": {"code": {"type": "integer", "minimum": 0, "maximum": 255}},
                "required": ["code"],
                "additionalProperties": false
            }),
            json!({"argv": ["/echo-args", "--exit", "{code}"]}),
            60,
        )?;
        set_manifest(
            ORPHAN,
            json!({"type": "object", "properties": {}, "additionalProperties": false}),
            json!({"argv": ["/echo-args", "--orphan"]}),
            120,
        )?;
        let credential_file = write_temp_credential("exec-templates", &credential);
        let binary = channel_http_binary()?;
        let coord_pf = PortForward::start("coordinator", 9000)?;
        let adapter = ChannelHttpProcess::start(
            &binary,
            &format!("http://127.0.0.1:{}", coord_pf.local_port),
            CHANNEL,
            &credential_file,
        )?;
        Ok(Env { adapter, _coord_pf: coord_pf, _restore: restore, _serial: serial })
    }

    fn call(&self, tool: &str, args: &serde_json::Value) -> Result<String> {
        self.adapter.say(NATIVE_USER, &unique("exec-conv"), &format!("CALL_TOOL:{tool}:{args}"), &unique("exec-key"))
    }
}

/// The names of the Jobs and pods labelled for `tool`.
fn workloads_of(tool: &str) -> Result<BTreeSet<String>> {
    let selector = format!("kubeclaw.io/tool={tool}");
    let mut names = BTreeSet::new();
    for kind in ["jobs", "pods"] {
        let out = kubectl(&["-n", NAMESPACE, "get", kind, "-l", &selector, "-o", "name"])?;
        names.extend(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string));
    }
    Ok(names)
}

#[test]
fn a_call_renders_argv_and_stdin_from_the_template() -> Result<()> {
    let env = Env::start()?;
    let text = env.call(ECHO, &json!({"msg": "hello", "loud": true, "items": ["a", "b"]}))?;
    // An invalid template is refused when the manifest loads; fail loudly with that text instead of a vague mismatch.
    ensure!(!text.contains("invalid"), "the echo_args template was refused as invalid: {text}");
    let got = first_json_object(&text).with_context(|| format!("reply: {text}"))?;
    assert_eq!(got, json!({"argv": ["hello", "--loud", "a", "b"], "stdin": "hello"}), "{text}");

    // The `if` group vanishes when its slot is absent, and an empty array spreads to nothing.
    let text = env.call(ECHO, &json!({"msg": "plain", "items": []}))?;
    let got = first_json_object(&text).with_context(|| format!("reply: {text}"))?;
    assert_eq!(got, json!({"argv": ["plain"], "stdin": "plain"}), "{text}");
    Ok(())
}

#[test]
fn a_non_zero_exit_is_an_error_result_with_the_exit_code_and_the_stderr_tail() -> Result<()> {
    let env = Env::start()?;
    let text = env.call(EXIT, &json!({"code": 3}))?;
    ensure!(text.contains("tool result received: exit 3"), "the result should start `exit 3`: {text}");
    ensure!(text.contains("--- stderr (last lines) ---"), "no stderr section: {text}");
    ensure!(text.contains("failing with 3"), "the fixture's stderr is missing: {text}");
    Ok(())
}

#[test]
fn a_value_starting_with_a_dash_is_refused_and_no_job_is_created() -> Result<()> {
    let env = Env::start()?;
    // A first, valid call proves the tool runs (and leaves its Job or pod behind, so the comparison below is not vacuous).
    let ok = env.call(ECHO, &json!({"msg": "fine", "items": []}))?;
    ensure!(ok.contains("\"argv\":[\"fine\"]"), "the control call failed: {ok}");
    let before = workloads_of(ECHO)?;
    let text = env.call(ECHO, &json!({"msg": "-rf", "items": []}))?;
    ensure!(text.contains("argument msg may not start with \"-\""), "expected the dash refusal, got: {text}");
    ensure!(!text.contains("\"argv\""), "the refused call ran: {text}");
    // The refusal comes back as the tool result of this very call, so it was produced before any dispatch: no sleep is needed.
    let after = workloads_of(ECHO)?;
    let created: Vec<&String> = after.difference(&before).collect();
    ensure!(created.is_empty(), "the refused call created {created:?}");
    Ok(())
}

#[test]
fn a_call_that_leaves_an_orphan_behind_completes_promptly() -> Result<()> {
    let env = Env::start()?;
    let started = Instant::now();
    let text = env.call(ORPHAN, &json!({}))?;
    let took = started.elapsed();
    let got = first_json_object(&text).with_context(|| format!("reply: {text}"))?;
    assert_eq!(got["argv"], json!(["--orphan"]), "{text}");
    // The orphan sleeps 30 s in its own process group, so only subreaper or PID-1 adoption can clean it. An e2e call cannot tell
    // drain timings apart; the unit and integration tests in crates/exec cover reaping. This only checks the call completes.
    ensure!(took < Duration::from_secs(60), "the call took {took:?}: {text}");
    Ok(())
}
