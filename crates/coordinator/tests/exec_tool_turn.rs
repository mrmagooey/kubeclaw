//! Command-template tools in the turn loop (docs/specs/2026-11-26-v2-exec-templates.md E4-E9, E13): a call to a tool with an `exec` block is
//! validated, rendered and fed to the runner as the executor spec; a refusal never reaches the runner and is never run as a wrapper; the
//! approval gate sees the composite canonical string. Real `run_turn`, real Postgres, `FakeJobRunner`.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use common::approvals_world::{self as aw, W};
use common::{done, grant_both, result_text, shared_log_buf};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::turn::approval::arguments_sha256;
use serde_json::{json, Value};

const EXEC_META_RESULT: &str = "tool output";

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: args }
}

fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End { stop_reason: "tool_use".into() });
    v
}

struct Tool {
    name: &'static str,
    schema: Value,
    exec: Option<Value>,
    needs_workspace: bool,
    timeout_seconds: i32,
    gated: bool,
}

fn xrun(name: &'static str, gated: bool) -> Tool {
    Tool {
        name,
        schema: json!({
            "type": "object",
            "required": ["name", "file", "text"],
            "properties": {
                "name": {"type": "string"},
                "flag": {"type": "boolean"},
                "file": {"type": "string"},
                "text": {"type": "string"}
            }
        }),
        exec: Some(json!({
            "argv": ["/bin/tool", "{name}", {"if": "flag", "then": ["-v"]}, "{file}"],
            "stdin": "{text}",
            "paths": {"file": "workspace"}
        })),
        needs_workspace: true,
        timeout_seconds: 30,
        gated,
    }
}

async fn insert(w: &W, t: &Tool) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, exec, requires_approval) \
         VALUES ($1, $2, $3, $4, '{}', '{}'::jsonb, $5, $6, $7, $8)",
    )
    .bind(t.name)
    .bind(format!("registry.example/{}@sha256:{}", t.name, "0".repeat(64)))
    .bind(format!("test tool {}", t.name))
    .bind(&t.schema)
    .bind(t.timeout_seconds)
    .bind(t.needs_workspace)
    .bind(&t.exec)
    .bind(t.gated)
    .execute(&w.pool)
    .await
    .expect("insert tool_manifest");
    grant_both(&w.pool, &w.alice, aw::CHAN, &format!("tool:{}", t.name)).await;
}

/// The approvals world plus `tools`, run by a `FakeJobRunner` that answers each with `out` (and the executor's `_meta` for an exec tool).
async fn world(script: Vec<Vec<StreamEvent>>, tools: &[Tool]) -> (W, Arc<FakeJobRunner>) {
    let mut w = aw::world_with(script, Duration::from_secs(60), |s| s).await;
    let mut canned = HashMap::new();
    for t in tools {
        insert(&w, t).await;
        let mut result = json!({"content": [{"type": "text", "text": EXEC_META_RESULT}], "isError": false});
        result["_meta"] = json!({"kubeclaw/exec": {"exit_code": 7, "signal": null, "timed_out": false, "stdout_truncated": false, "duration_ms": 12}});
        canned.insert(t.name.to_string(), JobResult::Ok(result));
    }
    let jobs = Arc::new(FakeJobRunner::new(canned));
    Arc::get_mut(&mut w.deps).expect("the deps are not shared yet").jobs = jobs.clone();
    (w, jobs)
}

async fn run_turn_to_end(w: &W) {
    let r = aw::spawn_turn(w, "c1").await;
    aw::finish(w, r).await;
}

fn good_args() -> Value {
    json!({"name": "alpha", "flag": true, "file": "dir/a.txt", "text": "payload"})
}

#[tokio::test]
async fn an_exec_tool_call_feeds_the_rendered_spec_with_the_real_workspace_path() {
    let log = shared_log_buf();
    let (w, jobs) = world(vec![batch(vec![call("c1", "xrun_feed", good_args())]), done()], &[xrun("xrun_feed", false)]).await;
    run_turn_to_end(&w).await;

    let fed = jobs.fed_for("xrun_feed");
    assert_eq!(fed.len(), 1, "exactly one Job document");
    let spec = &fed[0];
    let cwd = spec["cwd"].as_str().unwrap().to_string();
    assert!(cwd.starts_with("/workspace/") && cwd.len() > "/workspace/".len(), "{cwd}");
    assert_eq!(
        *spec,
        json!({
            "v": 1,
            "argv": ["/bin/tool", "alpha", "-v", format!("{cwd}/dir/a.txt")],
            "stdin": "payload",
            "cwd": cwd,
            "timeout_ms": 25_000,
            "output_max_bytes": 262_144
        })
    );
    assert!(spec.get("tool").is_none() && spec.get("arguments").is_none(), "the invocation is not fed to an exec tool");
    assert_eq!(result_text(&w.llm.requests()[1], "c1"), EXEC_META_RESULT);

    // One INFO line: tool, argv[0], argv length, the run facts; never a value.
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    let lines: Vec<&str> = logs.lines().filter(|l| l.contains("exec tool") && l.contains("xrun_feed")).collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    for want in ["argv0=/bin/tool", "argv_len=4", "exit_code=7", "signal=null", "timed_out=false", "duration_ms=12"] {
        assert!(lines[0].contains(want), "{want} missing from {}", lines[0]);
    }
    assert!(!logs.contains("payload") && !logs.contains("a.txt"), "no argument value reaches the log");
}

#[tokio::test]
async fn refused_values_never_reach_the_runner_and_the_model_sees_the_error() {
    let calls = vec![
        call("dash", "xrun_refuse", json!({"name": "-rf", "file": "a", "text": "t"})),
        call("nul", "xrun_refuse", json!({"name": "a\u{0}b", "file": "a", "text": "t"})),
        call("escape", "xrun_refuse", json!({"name": "n", "file": "../../etc/passwd", "text": "t"})),
        call("abs", "xrun_refuse", json!({"name": "n", "file": "/etc/passwd", "text": "t"})),
        call("ok", "xrun_refuse", json!({"name": "n", "file": "a", "text": "t"})),
    ];
    let (w, jobs) = world(vec![batch(calls), done()], &[xrun("xrun_refuse", false)]).await;
    run_turn_to_end(&w).await;

    let req = &w.llm.requests()[1];
    assert_eq!(result_text(req, "dash"), "argument name may not start with \"-\"");
    assert_eq!(result_text(req, "nul"), "argument name may not contain a NUL byte");
    assert_eq!(result_text(req, "escape"), "argument file may not contain a \"..\" segment");
    assert_eq!(result_text(req, "abs"), "argument file must be a relative path inside the workspace");
    assert_eq!(result_text(req, "ok"), EXEC_META_RESULT);
    for id in ["dash", "nul", "escape", "abs"] {
        assert!(common::result_block(req, id)["is_error"].as_bool().unwrap(), "{id} is an error result");
    }
    assert_eq!(jobs.fed_for("xrun_refuse").len(), 1, "only the positive control reached the runner");
    assert_eq!(jobs.received().len(), 1);
}

#[tokio::test]
async fn an_invalid_stored_exec_refuses_the_call_and_never_runs_as_a_wrapper() {
    let mut garbage = xrun("xinvalid_garbage", false);
    garbage.exec = Some(json!("garbage"));
    let mut relative = xrun("xinvalid_relative", false);
    relative.exec = Some(json!({"argv": ["relative/path"]}));
    let mut unknown = xrun("xinvalid_slot", false);
    unknown.exec = Some(json!({"argv": ["/bin/tool", "{nope}"]}));
    let mut tight = xrun("xinvalid_deadline", false);
    tight.timeout_seconds = 1;
    let calls = ["xinvalid_garbage", "xinvalid_relative", "xinvalid_slot", "xinvalid_deadline"].map(|n| call(n, n, good_args()));
    let (w, jobs) = world(vec![batch(calls.to_vec()), done()], &[garbage, relative, unknown, tight]).await;
    run_turn_to_end(&w).await;

    let req = &w.llm.requests()[1];
    for id in ["xinvalid_garbage", "xinvalid_relative", "xinvalid_slot", "xinvalid_deadline"] {
        let text = result_text(req, id);
        assert!(text.starts_with("this tool's command template is invalid: "), "{id}: {text}");
        assert!(common::result_block(req, id)["is_error"].as_bool().unwrap());
    }
    assert!(result_text(req, "xinvalid_deadline").contains("at least 2 seconds"));
    assert!(jobs.received().is_empty(), "no Job document of any kind was fed: {:?}", jobs.received());
}

#[tokio::test]
async fn a_wrapper_tools_fed_document_is_the_invocation_and_its_result_loses_the_exec_meta() {
    let wrapper = Tool {
        name: "wrapper_tool",
        schema: json!({"type": "object", "properties": {"a": {"type": "integer"}}}),
        exec: None,
        needs_workspace: false,
        timeout_seconds: 30,
        gated: false,
    };
    let (w, jobs) = world(vec![batch(vec![call("c1", "wrapper_tool", json!({"a": 1}))]), done()], &[wrapper]).await;
    run_turn_to_end(&w).await;

    let fed = jobs.fed_for("wrapper_tool");
    assert_eq!(fed.len(), 1);
    let turn_id = fed[0]["turn_id"].as_str().unwrap().to_string();
    assert_eq!(
        fed[0],
        json!({"tool": "wrapper_tool", "arguments": {"a": 1}, "turn_id": turn_id, "workspace": format!("/workspace/{turn_id}")}),
        "exactly today's four fields"
    );
    assert_eq!(result_text(&w.llm.requests()[1], "c1"), EXEC_META_RESULT);
}

/// E13: the gate digests and shows `{args, command, stdin_sha256}`; the workspace is symbolic there and real in the spec.
#[tokio::test]
async fn the_approval_gate_receives_the_composite_string_and_the_api_shows_it() {
    let (w, jobs) = world(vec![batch(vec![call("c1", "xrun_gate", good_args())]), done()], &[xrun("xrun_gate", true)]).await;
    let (r, id, sha) = aw::start(&w, "c1").await;
    assert!(jobs.fed_for("xrun_gate").is_empty(), "nothing ran before the decision");

    let (status, one) = aw::get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["tool"], "xrun_gate");
    assert_eq!(
        one["arguments"],
        json!({
            "args": good_args(),
            "command": ["/bin/tool", "alpha", "-v", "<workspace>/dir/a.txt"],
            "stdin_sha256": arguments_sha256("payload")
        })
    );
    assert_eq!(
        arguments_sha256(&serde_json::to_string(&one["arguments"]).unwrap()),
        sha,
        "the digest is over exactly the composite canonical string that is shown"
    );

    let (status, v) = aw::decide(&w, id, "approve", &sha).await;
    assert_eq!(status, 200, "{v}");
    aw::finish(&w, r).await;
    let fed = jobs.fed_for("xrun_gate");
    assert_eq!(fed.len(), 1);
    let cwd = fed[0]["cwd"].as_str().unwrap();
    assert_eq!(fed[0]["argv"][3], format!("{cwd}/dir/a.txt"), "the spec carries the real path");
}

/// A gated wrapper tool's canonical string is today's `canonical_args(arguments)`.
#[tokio::test]
async fn a_gated_wrapper_tools_approval_arguments_are_unchanged() {
    let wrapper = Tool {
        name: "wrapper_gate",
        schema: json!({"type": "object", "properties": {"a": {"type": "integer"}}}),
        exec: None,
        needs_workspace: false,
        timeout_seconds: 30,
        gated: true,
    };
    let (w, _jobs) = world(vec![batch(vec![call("c1", "wrapper_gate", json!({"a": 1}))]), done()], &[wrapper]).await;
    let (r, id, sha) = aw::start(&w, "c1").await;
    let (_, one) = aw::get(&w, &format!("/v1/approvals/{id}")).await;
    assert_eq!(one["arguments"], json!({"a": 1}));
    assert_eq!(sha, arguments_sha256(&kubeclaw_coordinator::turn::approval::canonical_args(&json!({"a": 1}))));
    let (status, _) = aw::decide(&w, id, "deny", &sha).await;
    assert_eq!(status, 200);
    aw::finish(&w, r).await;
}
