//! Every hook type: a minimal and a maximal sample validate against the proto JSON Schema and round-trip through serde to an
//! equal value; a closed enum refuses an unknown value.

use kubeclaw_capability_sdk::hooks::*;
use kubeclaw_proto::{validate, SchemaKind};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

const UUID: &str = "0b0e5a52-9c5e-4c0e-8a53-6f3c2f1d7a11";
const UUID2: &str = "1c1f6b63-ad6f-4d1f-9b64-7a4d3a2e8b22";
const TS: &str = "2026-12-01T10:00:00Z";
const SHA: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The sample validates, deserializes, and serializes back to exactly the same JSON.
fn check<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(
    kind: SchemaKind,
    sample: Value,
) -> T {
    validate(kind, &sample).unwrap_or_else(|e| panic!("sample does not validate: {e}: {sample}"));
    let typed: T =
        serde_json::from_value(sample.clone()).unwrap_or_else(|e| panic!("{e}: {sample}"));
    assert_eq!(serde_json::to_value(&typed).unwrap(), sample, "round trip");
    let again: T = serde_json::from_value(serde_json::to_value(&typed).unwrap()).unwrap();
    assert_eq!(again, typed);
    typed
}

fn refuses<T: DeserializeOwned + std::fmt::Debug>(sample: Value) {
    assert!(
        serde_json::from_value::<T>(sample.clone()).is_err(),
        "{sample} must be refused"
    );
}

#[test]
fn on_attachment() {
    check::<OnAttachmentArgs>(
        SchemaKind::HookOnAttachmentArgs,
        json!({"attachments": [{"type": "image", "data": "AAAA", "mimeType": "image/png", "index": 0, "sha256": SHA, "size": 3}]}),
    );
    let max = check::<OnAttachmentArgs>(
        SchemaKind::HookOnAttachmentArgs,
        json!({"attachments": [
            {"type": "audio", "handle": "att_0123456789ab", "mimeType": "audio/wav", "index": 1, "sha256": SHA, "size": 9, "name": "a.wav"},
            {"type": "document", "data": "AAAA", "mimeType": "text/plain", "index": 2, "sha256": SHA, "size": 3, "name": "n.txt"}
        ]}),
    );
    assert_eq!(max.attachments[0].kind, AttachmentKind::Audio);
    let one =
        json!({"type": "image", "mimeType": "image/png", "index": 0, "sha256": SHA, "size": 1});
    let mut bad = one.clone();
    bad["type"] = json!("video");
    refuses::<Attachment>(bad);
    let mut extra = one;
    extra["surprise"] = json!(1);
    refuses::<Attachment>(extra);
}

#[test]
fn on_turn_pre() {
    check::<OnTurnPreArgs>(
        SchemaKind::HookOnTurnPreArgs,
        json!({"turn_kind": "inbound", "first_turn": true}),
    );
    check::<OnTurnPreArgs>(
        SchemaKind::HookOnTurnPreArgs,
        json!({"turn_kind": "task_result", "first_turn": false, "text": "hi"}),
    );
    refuses::<OnTurnPreArgs>(json!({"turn_kind": "nope", "first_turn": true}));
    refuses::<OnTurnPreArgs>(json!({"turn_kind": "inbound", "first_turn": true, "extra": 1}));
}

#[test]
fn on_turn_post() {
    check::<OnTurnPostArgs>(
        SchemaKind::HookOnTurnPostArgs,
        json!({"turn_kind": "scheduled", "outcome": "refused"}),
    );
    let max = check::<OnTurnPostArgs>(
        SchemaKind::HookOnTurnPostArgs,
        json!({
            "turn_kind": "inbound", "outcome": "completed", "text": "t", "reply": "r",
            "tools": [
                {"name": "a", "source": "capability", "outcome": "ok", "duration_ms": 5},
                {"name": "b", "source": "unknown", "outcome": "withheld", "duration_ms": 0}
            ],
            "tools_truncated": true,
            "usage": {"input_tokens": 10, "output_tokens": 20, "model_calls": 2}
        }),
    );
    assert_eq!(max.outcome, TurnOutcome::Completed);
    assert_eq!(max.tools.unwrap()[1].outcome, ToolOutcome::Withheld);
    check::<OnTurnPostArgs>(
        SchemaKind::HookOnTurnPostArgs,
        json!({"turn_kind": "inbound", "outcome": "failed", "usage": {"model_calls": 0}}),
    );
    refuses::<OnTurnPostArgs>(json!({"turn_kind": "inbound", "outcome": "exploded"}));
    refuses::<ToolRecord>(
        json!({"name": "a", "source": "mystery", "outcome": "ok", "duration_ms": 1}),
    );
    refuses::<ToolRecord>(
        json!({"name": "a", "source": "builtin", "outcome": "meh", "duration_ms": 1}),
    );
}

#[test]
fn on_turn_reply() {
    check::<OnTurnReplyArgs>(
        SchemaKind::HookOnTurnReplyArgs,
        json!({"turn_kind": "inbound", "reply": ""}),
    );
    let max = check::<OnTurnReplyArgs>(
        SchemaKind::HookOnTurnReplyArgs,
        json!({
            "turn_kind": "inbound", "reply": "r", "text": "t",
            "rich": {
                "attachments": [
                    {"source": "tool", "name": "f.png", "mimeType": "image/png", "size": 3, "sha256": SHA, "data": "AAAA"},
                    {"source": "task", "mimeType": "text/plain", "size": 3, "sha256": SHA, "data_omitted": true}
                ],
                "links": [{"uri": "https://example.test", "title": "x"}, {"uri": "https://example.test/2"}]
            }
        }),
    );
    assert_eq!(max.rich.unwrap().attachments[1].source, RichSource::Task);
    refuses::<RichAttachment>(
        json!({"source": "web", "mimeType": "x/y", "size": 1, "sha256": SHA}),
    );
}

#[test]
fn on_tool_call() {
    check::<OnToolCallArgs>(
        SchemaKind::HookOnToolCallArgs,
        json!({"tool": "t", "source": "builtin", "turn_kind": "gateway", "arguments": null}),
    );
    let max = check::<OnToolCallArgs>(
        SchemaKind::HookOnToolCallArgs,
        json!({
            "tool": "echo__say", "source": "capability", "turn_kind": "agent_run", "arguments": {"a": [1, 2]},
            "capability": "echo", "raw_tool": "say", "agent_started_via": "capability:other"
        }),
    );
    assert_eq!(max.source, ToolSource::Capability);
    assert_eq!(max.turn_kind, TurnKind::AgentRun);
    refuses::<OnToolCallArgs>(
        json!({"tool": "t", "source": "alien", "turn_kind": "inbound", "arguments": {}}),
    );
}

#[test]
fn on_tool_result() {
    check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({"tool": "t", "source": "registry", "is_error": false, "turn_kind": "inbound"}),
    );
    let max = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({
            "tool": "t", "source": "task", "is_error": true, "turn_kind": "agent_run",
            "content": [{"type": "text", "text": "x"}], "agent_started_via": "capability:c"
        }),
    );
    assert_eq!(max.source, ToolSource::Task);
    refuses::<OnToolResultArgs>(
        json!({"tool": "t", "source": "task", "is_error": "no", "turn_kind": "inbound"}),
    );
}

#[test]
fn on_task_complete() {
    let min = json!({
        "event": "task_completed", "event_id": UUID, "occurred_at": TS, "task_id": UUID2, "principal": UUID,
        "status": "completed", "origin_capability": "c", "origin_tool": null, "channel_instance": "ci",
        "created_at": TS, "ended_at": TS, "progress_note": null, "description": "d"
    });
    check::<OnTaskCompleteArgs>(SchemaKind::HookOnTaskCompleteArgs, min.clone());
    let mut max = min;
    max["origin_tool"] = json!("tool");
    max["progress_note"] = json!("half way");
    max["status"] = json!("timed_out");
    max["result"] = json!("done");
    max["result_truncated"] = json!(false);
    let typed = check::<OnTaskCompleteArgs>(SchemaKind::HookOnTaskCompleteArgs, max.clone());
    assert_eq!(typed.status, TaskStatus::TimedOut);
    // The schema tolerates unknown fields, so does the type (they are dropped on re-serialisation).
    let mut future = max;
    future["added_later"] = json!(1);
    validate(SchemaKind::HookOnTaskCompleteArgs, &future).unwrap();
    assert!(serde_json::from_value::<OnTaskCompleteArgs>(future).is_ok());
    let mut bad = json!({
        "event": "task_completed", "event_id": UUID, "occurred_at": TS, "task_id": UUID2, "principal": UUID,
        "status": "paused", "origin_capability": "c", "origin_tool": null, "channel_instance": "ci",
        "created_at": TS, "ended_at": TS, "progress_note": null, "description": "d"
    });
    refuses::<OnTaskCompleteArgs>(bad.clone());
    bad["status"] = json!("failed");
    assert!(serde_json::from_value::<OnTaskCompleteArgs>(bad).is_ok());
}

#[test]
fn lifecycle() {
    for event in ["disabled", "enabled", "erased"] {
        check::<LifecycleArgs>(
            SchemaKind::HookLifecycleArgs,
            json!({"principal": UUID, "event": event, "event_id": UUID2, "occurred_at": TS}),
        );
    }
    refuses::<LifecycleArgs>(
        json!({"principal": UUID, "event": "renamed", "event_id": UUID2, "occurred_at": TS}),
    );
    refuses::<LifecycleArgs>(
        json!({"principal": UUID, "event": "erased", "event_id": UUID2, "occurred_at": TS, "x": 1}),
    );
}

#[test]
fn hook_result() {
    check::<HookResult>(SchemaKind::HookResult, json!({"content": []}));
    let max = check::<HookResult>(
        SchemaKind::HookResult,
        json!({
            "isError": true,
            "content": [{"type": "text", "text": "hello"}, {"type": "image"}],
            "_meta": {
                "kubeclaw/user_message": "no", "kubeclaw/verdict": "rewrite", "kubeclaw/consumed": true,
                "kubeclaw/retain": [{"index": 0, "text": "ocr"}], "kubeclaw/notice": "n",
                "kubeclaw/arguments": {"a": 1}
            }
        }),
    );
    assert_eq!(max.meta.unwrap().verdict.as_deref(), Some("rewrite"));
    // The result tolerates what the schema tolerates: extra keys are ignored.
    let extra = json!({"content": [], "structuredContent": {"x": 1}});
    validate(SchemaKind::HookResult, &extra).unwrap();
    assert!(serde_json::from_value::<HookResult>(extra).is_ok());
}

#[test]
fn hook_result_constructors_produce_schema_valid_results() {
    let text = HookResult::text("context");
    let v = serde_json::to_value(&text).unwrap();
    validate(SchemaKind::HookResult, &v).unwrap();
    assert_eq!(v["content"][0]["text"], "context");
    assert_eq!(v["isError"], false);
    assert!(v.get("_meta").is_none());

    let veto = HookResult::veto("not allowed");
    let v = serde_json::to_value(&veto).unwrap();
    validate(SchemaKind::HookResult, &v).unwrap();
    assert_eq!(v["_meta"]["kubeclaw/verdict"], "deny");
    assert_eq!(v["_meta"]["kubeclaw/user_message"], "not allowed");
    assert_eq!(v["content"], json!([]));
}
