// e2e/tests/nested_agent_runs.rs
//
// Nested subagent runs (docs/specs/2026-11-24-v2-nested-agent-runs.md): a model-started run whose profile `tools` names
// `kubeclaw/run_agent` explicitly may start a foreground child (depth below KUBECLAW_AGENT_MAX_RUN_DEPTH, default 1). fake-llm scripts the
// PARENT with `CALL_TOOL:`; a run's `task` text is its script (see subagents.rs), so the chain is a task inside a task:
// turn -> run_agent(nest_outer) -> run_agent(nest_inner) -> http_get (the inner run is the depth-1 child of the outer run). The profiles are created through the admin API
// (`kubeclaw-admin agent-profile put`), as an operator would.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` (or cluster-refresh.sh) built from this branch (migration 0079) and `--test-threads=1`.
mod support;

use std::sync::Mutex;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const USER: &str = "nest-user";
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "nest-http";
const ADMIN: &str = "nest-admin";
const ADMIN_PW: &str = "nest-admin-password-1";
const OUTER: &str = "nest_outer";
const INNER: &str = "nest_inner";
const PLAIN: &str = "nest_plain";
const PROFILES: [&str; 3] = [OUTER, INNER, PLAIN];

struct Cleanup;

impl Cleanup {
    // The test user, its role bindings and grants persist across runs (the fixture is idempotent), as in subagents.rs; only the
    // conversations, runs, tasks, profiles and quota buckets are removed.
    // Deletes ALL `source = 'agent'` task rows of the cluster: acceptable ONLY on the dedicated e2e cluster (as subagents.rs). `agent_run`
    // rows go with their conversation (ON DELETE CASCADE).
    fn sweep() {
        let names = PROFILES.map(|p| format!("'{p}'")).join(",");
        for sql in [
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:e2e-cleanup', cancel_reason = 'e2e' WHERE source = 'agent' AND status = 'running'".to_string(),
            "DELETE FROM task WHERE source = 'agent'".to_string(),
            format!("DELETE FROM task_group WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
            format!("DELETE FROM agent_profile WHERE name IN ({names})"),
            format!("DELETE FROM quota_bucket WHERE principal IN (SELECT id FROM \"user\" WHERE username = '{USER}')"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("nested_agent_runs cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        Cleanup::sweep();
    }
}

struct Env {
    adapter: ChannelHttpProcess,
    admin: AdminSession,
    _cleanup: Cleanup,
    _serial: std::sync::MutexGuard<'static, ()>,
    _coord_pf: PortForward,
    _credential_file: std::path::PathBuf,
}

fn put_profile(admin: &AdminSession, name: &str, tools: &[&str]) -> Result<()> {
    let body = json!({
        "description": format!("e2e nested-run profile {name}"),
        "system_prompt": "Complete the task you are given, then reply with a concise report.",
        "tools": tools,
        "modes": "both",
    });
    let file = std::env::temp_dir().join(format!("{name}-{}.json", std::process::id()));
    std::fs::write(&file, body.to_string()).context("writing the profile file")?;
    let path = file.to_string_lossy().to_string();
    let out = admin.json(&["agent-profile", "put", name, "--file", &path]);
    let _ = std::fs::remove_file(&file);
    let stored = out?;
    ensure!(stored["name"] == name, "stored profile: {stored}");
    Ok(())
}

fn env() -> Result<Env> {
    let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    ensure_control_plane()?;
    Cleanup::sweep();
    let _cleanup = Cleanup;
    // RBAC ceilings are unchanged by nesting: the principal needs `tool:kubeclaw/run_agent` and `agent:<profile>` for BOTH levels, and the
    // inner tool.
    let grants = ["tool:kubeclaw/run_agent", "agent:nest_outer", "agent:nest_inner", "agent:nest_plain", "tool:http_get"];
    let extra = ["--register-tool", "http_get:tool-http-get:e2e:echo-passthrough", "--grant-tool", "http_get"];
    let credential = seed_e2e_fixture_with_capability_and(CHANNEL, USER, &grants, &[], &extra)?;
    let admin = admin_session(ADMIN, ADMIN_PW)?;
    // The outer profile opts in by NAMING the tool; the inner one names it too but sits at the depth maximum; `nest_plain` selects with `*`, which does not select built-ins.
    put_profile(&admin, OUTER, &["kubeclaw/run_agent", "http_get"])?;
    // The inner profile ALSO names run_agent: the depth cap (not the profile) must keep it out of the depth-1 child's tools.
    put_profile(&admin, INNER, &["kubeclaw/run_agent", "http_get"])?;
    put_profile(&admin, PLAIN, &["*"])?;
    let credential_file = write_temp_credential("nest", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", coord_pf.local_port), CHANNEL, &credential_file)?;
    Ok(Env { adapter, admin, _cleanup, _serial: serial, _coord_pf: coord_pf, _credential_file: credential_file })
}

fn run_call(profile: &str, task: &str) -> String {
    format!("CALL_TOOL:kubeclaw/run_agent:{}", json!({"profile": profile, "task": task}))
}

impl Env {
    fn run_id(&self, conv: &str, depth: i32) -> Result<String> {
        psql_scalar(&format!(
            "SELECT COALESCE(string_agg(id::text, ' '), '') FROM agent_run WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}' AND run_depth = {depth}"
        ))
    }

    fn view(&self, id: &str) -> Result<Value> {
        self.admin.json(&["agent-run", "get", id])
    }
}

#[test]
fn a_run_with_run_agent_in_its_tools_starts_a_child_run_and_the_result_flows_back() -> Result<()> {
    let env = env()?;
    let conv = unique("nest-conv");
    let marker = "nested-marker-6203";
    let inner_task = format!("CALL_TOOL:http_get:{}", json!({"path": format!("/get?m={marker}")}));
    let outer_task = run_call(INNER, &inner_task);
    // In the background (longer timeout, as agent_run_approvals.rs): the 60 s request timeout of `say` is tight for two nested runs under load.
    let turn = env.adapter.say_in_background(NATIVE_USER, &conv, &run_call(OUTER, &outer_task), &unique("nest-key"));
    let reply = turn.join().map_err(|_| anyhow::anyhow!("nested turn thread panicked"))??;
    assert!(reply.contains("tool result received:"), "{reply}");
    assert!(reply.contains(marker), "the depth-1 child's fetched marker flows back to the channel reply: {reply}");
    assert!(reply.contains("[subagent run "), "{reply}");

    let top = env.run_id(&conv, 0)?;
    let child = env.run_id(&conv, 1)?;
    assert!(!top.is_empty() && !top.contains(' '), "exactly one depth-0 run: {top:?}");
    assert!(!child.is_empty() && !child.contains(' '), "exactly one depth-1 run: {child:?}");
    assert_eq!(psql_scalar(&format!("SELECT count(*) FROM agent_run WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}'"))?, "2");

    // The admin view carries the lineage.
    let parent_view = env.view(&top)?;
    assert_eq!(parent_view["run_depth"], 0, "{parent_view}");
    assert_eq!(parent_view["parent_run_id"], Value::Null, "{parent_view}");
    assert_eq!(parent_view["profile"], OUTER, "{parent_view}");
    let child_view = env.view(&child)?;
    assert_eq!(child_view["run_depth"], 1, "{child_view}");
    assert_eq!(child_view["parent_run_id"], top.as_str(), "{child_view}");
    assert_eq!(child_view["profile"], INNER, "{child_view}");
    assert_eq!(child_view["status"], "completed", "{child_view}");
    assert_eq!(parent_view["status"], "completed", "{parent_view}");
    // Identity is the parent's, and the child's tools are a subset of the parent's: no `run_agent` for a depth-max child, although its profile names it.
    assert_eq!(child_view["started_by"], parent_view["started_by"], "{child_view}");
    let child_tools = child_view["effective_tools"].to_string();
    assert!(!child_tools.contains("kubeclaw/run_agent"), "the depth cap keeps run_agent out of the depth-1 child's tools: {child_tools}");
    assert!(child_tools.contains("http_get"), "{child_tools}");
    // The database agrees with the view.
    assert_eq!(psql_scalar(&format!("SELECT parent_run_id::text FROM agent_run WHERE id = '{child}'"))?, top);
    Ok(())
}

#[test]
fn a_profile_that_selects_with_a_star_does_not_nest() -> Result<()> {
    let env = env()?;
    let conv = unique("nest-conv");
    // The run's scripted model asks for run_agent, which a `*` profile is not offered: the fixed `unknown tool` result comes back as the
    // run's text, and no child row exists.
    let task = run_call(INNER, "CALL_TOOL:http_get:{\"path\":\"/get?m=never-6204\"}");
    let reply = env.adapter.say(NATIVE_USER, &conv, &run_call(PLAIN, &task), &unique("nest-key"))?;
    assert!(reply.contains("tool result received:"), "{reply}");
    assert!(reply.contains("unknown tool kubeclaw/run_agent"), "{reply}");
    assert!(!reply.contains("never-6204"), "{reply}");
    assert_eq!(env.run_id(&conv, 1)?, "", "no depth-1 run");
    assert_eq!(psql_scalar(&format!("SELECT count(*) FROM agent_run WHERE channel_instance_id = '{CHANNEL}' AND conversation_ref = '{conv}'"))?, "1");
    Ok(())
}
