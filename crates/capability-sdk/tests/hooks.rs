//! Every hook type: a minimal and a maximal sample validate against the proto JSON Schema and round-trip through serde to an
//! equal value. The types are tolerant on input (forward compatibility): an unknown field is ignored and an unknown enum value
//! deserialises to `Unknown`; the schemas stay the authority for what the coordinator sends.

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

/// Deserializes `sample` after adding an unknown field to the top-level object (it must be ignored).
fn tolerates_extra_field<T: DeserializeOwned + std::fmt::Debug>(mut sample: Value) -> T {
    sample["added_by_a_newer_coordinator"] = json!({"x": 1});
    serde_json::from_value::<T>(sample.clone()).unwrap_or_else(|e| panic!("{e}: {sample}"))
}

/// Still refused: a required member of the wrong type (tolerance is not a free pass).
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
    let mut newer = one.clone();
    newer["type"] = json!("video");
    let a: Attachment = serde_json::from_value(newer).unwrap();
    assert_eq!(a.kind, AttachmentKind::Unknown);
    tolerates_extra_field::<Attachment>(one);
    tolerates_extra_field::<OnAttachmentArgs>(json!({"attachments": []}));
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
    let newer: OnTurnPreArgs =
        serde_json::from_value(json!({"turn_kind": "nope", "first_turn": true})).unwrap();
    assert_eq!(newer.turn_kind, TurnKind::Unknown);
    let extra =
        tolerates_extra_field::<OnTurnPreArgs>(json!({"turn_kind": "inbound", "first_turn": true}));
    assert_eq!(extra.turn_kind, TurnKind::Inbound);
    refuses::<OnTurnPreArgs>(json!({"turn_kind": "inbound", "first_turn": "yes"}));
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
    let newer: OnTurnPostArgs =
        serde_json::from_value(json!({"turn_kind": "inbound", "outcome": "exploded"})).unwrap();
    assert_eq!(newer.outcome, TurnOutcome::Unknown);
    let rec: ToolRecord = serde_json::from_value(
        json!({"name": "a", "source": "mystery", "outcome": "meh", "duration_ms": 1, "extra": 1}),
    )
    .unwrap();
    assert_eq!(rec.source, ToolRecordSource::Unknown);
    assert_eq!(rec.outcome, ToolOutcome::Unknown);
    tolerates_extra_field::<TurnUsage>(json!({"model_calls": 1}));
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
    let newer: RichAttachment = serde_json::from_value(
        json!({"source": "web", "mimeType": "x/y", "size": 1, "sha256": SHA}),
    )
    .unwrap();
    assert_eq!(newer.source, RichSource::Unknown);
    tolerates_extra_field::<Rich>(json!({"attachments": [], "links": []}));
    tolerates_extra_field::<RichLink>(json!({"uri": "https://example.test"}));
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
    let newer: OnToolCallArgs = serde_json::from_value(
        json!({"tool": "t", "source": "alien", "turn_kind": "inbound", "arguments": {}, "extra": 1}),
    )
    .unwrap();
    assert_eq!(newer.source, ToolSource::Unknown);
}

#[test]
fn on_tool_result() {
    check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({"tool": "t", "source": "registry", "is_error": false, "filtered": false, "turn_kind": "inbound"}),
    );
    let max = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({
            "tool": "t", "source": "task", "is_error": true, "filtered": false, "turn_kind": "agent_run",
            "content": [{"type": "text", "text": "x"}], "agent_started_via": "capability:c"
        }),
    );
    assert_eq!(max.source, ToolSource::Task);
    assert!(!max.filtered);
    let filtered = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({"tool": "t", "source": "registry", "is_error": false, "turn_kind": "inbound", "filtered": true}),
    );
    assert!(filtered.filtered);
    refuses::<OnToolResultArgs>(
        json!({"tool": "t", "source": "task", "is_error": "no", "filtered": false, "turn_kind": "inbound"}),
    );
    tolerates_extra_field::<OnToolResultArgs>(
        json!({"tool": "t", "source": "task", "is_error": false, "filtered": false, "turn_kind": "inbound"}),
    );
    let native = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({
            "tool": "echo__say", "source": "capability", "is_error": false, "filtered": false, "turn_kind": "agent_run",
            "capability": "echo", "raw_tool": "say"
        }),
    );
    assert_eq!(
        (native.capability.as_deref(), native.raw_tool.as_deref()),
        (Some("echo"), Some("say"))
    );
    let task = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({
            "tool": "echo", "source": "task", "is_error": false, "filtered": false, "turn_kind": "task_result",
            "capability": "echo", "raw_tool": "start_scan"
        }),
    );
    assert_eq!(
        (task.capability.as_deref(), task.raw_tool.as_deref()),
        (Some("echo"), Some("start_scan"))
    );
}

#[test]
fn on_tool_result_reads_the_nested_members_of_a_gateway_result() {
    let nested = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({
            "tool": "echo__say", "source": "capability", "is_error": false, "filtered": false, "turn_kind": "gateway",
            "capability": "echo", "raw_tool": "say", "calling_capability": "summarise",
            "task_id": UUID, "target_scope": {"targets": [{"host": "a.example.com"}]},
            "content": [{"type": "text", "text": "x"}], "structured_content": {"rows": [1]}
        }),
    );
    assert_eq!(nested.turn_kind, TurnKind::Gateway);
    assert_eq!(
        (
            nested.capability.as_deref(),
            nested.raw_tool.as_deref(),
            nested.calling_capability.as_deref(),
            nested.task_id.as_deref()
        ),
        (Some("echo"), Some("say"), Some("summarise"), Some(UUID))
    );
    assert_eq!(
        nested.target_scope,
        Some(json!({"targets": [{"host": "a.example.com"}]}))
    );
    assert_eq!(nested.structured_content, Some(json!({"rows": [1]})));
    // a tool Job caller and no target scope: those members are absent
    let job = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({"tool": "echo__say", "source": "capability", "is_error": true, "filtered": false, "turn_kind": "gateway", "capability": "echo", "raw_tool": "say"}),
    );
    assert_eq!(
        (
            job.calling_capability,
            job.task_id,
            job.target_scope,
            job.structured_content
        ),
        (None, None, None, None)
    );
    // a native result carries none of them
    let native = check::<OnToolResultArgs>(
        SchemaKind::HookOnToolResultArgs,
        json!({"tool": "t", "source": "registry", "is_error": false, "filtered": false, "turn_kind": "inbound", "content": []}),
    );
    assert_eq!(
        (
            native.calling_capability,
            native.capability,
            native.raw_tool,
            native.task_id,
            native.target_scope,
            native.structured_content
        ),
        (None, None, None, None, None, None)
    );
}

#[test]
fn a_cancelled_event_parses_with_end_reason_and_actor() {
    let v = json!({
        "event": "task_completed", "event_id": UUID, "occurred_at": TS, "task_id": UUID2, "principal": UUID,
        "status": "cancelled", "end_reason": "tasks_undeclared", "actor": "system", "origin_capability": "c", "origin_tool": null,
        "channel_instance": "ci", "created_at": TS, "ended_at": TS, "progress_note": null, "description": "d"
    });
    let typed = check::<OnTaskCompleteArgs>(SchemaKind::HookOnTaskCompleteArgs, v);
    assert_eq!(typed.status, TaskStatus::Cancelled);
    assert_eq!(
        (typed.end_reason.as_deref(), typed.actor.as_deref()),
        (Some("tasks_undeclared"), Some("system"))
    );
}

#[test]
fn an_unknown_status_still_parses_as_unknown() {
    let v = json!({
        "event": "task_completed", "event_id": UUID, "occurred_at": TS, "task_id": UUID2, "principal": UUID,
        "status": "paused", "origin_capability": "c", "origin_tool": null, "channel_instance": "ci",
        "created_at": TS, "ended_at": TS, "progress_note": null, "description": "d"
    });
    let typed: OnTaskCompleteArgs = serde_json::from_value(v).unwrap();
    assert_eq!(typed.status, TaskStatus::Unknown);
}

#[test]
fn a_completed_event_has_no_end_reason() {
    let v = json!({
        "event": "task_completed", "event_id": UUID, "occurred_at": TS, "task_id": UUID2, "principal": UUID,
        "status": "completed", "origin_capability": "c", "origin_tool": null, "channel_instance": "ci",
        "created_at": TS, "ended_at": TS, "progress_note": null, "description": "d"
    });
    let typed = check::<OnTaskCompleteArgs>(SchemaKind::HookOnTaskCompleteArgs, v);
    assert!((typed.end_reason.is_none(), typed.actor.is_none()) == (true, true));
    let back = serde_json::to_value(&typed).unwrap();
    assert!(back.get("end_reason").is_none() && back.get("actor").is_none());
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
    let newer: OnTaskCompleteArgs = serde_json::from_value(bad.clone()).unwrap();
    assert_eq!(newer.status, TaskStatus::Unknown);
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
    let newer: LifecycleArgs = serde_json::from_value(
        json!({"principal": UUID, "event": "renamed", "event_id": UUID2, "occurred_at": TS}),
    )
    .unwrap();
    assert_eq!(newer.event, LifecycleEvent::Unknown);
    let extra = tolerates_extra_field::<LifecycleArgs>(
        json!({"principal": UUID, "event": "erased", "event_id": UUID2, "occurred_at": TS}),
    );
    assert_eq!(extra.event, LifecycleEvent::Erased);
    // A missing required member is still an error.
    refuses::<LifecycleArgs>(json!({"principal": UUID, "event": "erased"}));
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
    let rich = check::<HookResult>(
        SchemaKind::HookResult,
        json!({
            "content": [
                {"type": "text", "text": "t"},
                {"type": "resource_link", "uri": "kubeclaw://x", "title": "X"}
            ],
            "_meta": {"kubeclaw/drop_rich": true}
        }),
    );
    assert_eq!(rich.meta.unwrap().drop_rich, Some(true));
    assert_eq!(rich.content[1].uri.as_deref(), Some("kubeclaw://x"));
    assert_eq!(rich.content[1].title.as_deref(), Some("X"));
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

#[test]
fn result_helpers_build_schema_valid_results_from_outside_the_crate() {
    // The types are #[non_exhaustive]: this is how an author builds a rich result.
    let mut r = HookResult::default();
    r.content.push(Content::text("hi"));
    let mut meta = HookMeta::default();
    meta.retain = Some(vec![Retain::new(0, "ocr")]);
    meta.consumed = Some(true);
    meta.drop_rich = Some(true);
    r.content.push(Content::resource_link("kubeclaw://x", "X"));
    r.meta = Some(meta);
    validate(SchemaKind::HookResult, &serde_json::to_value(&r).unwrap()).unwrap();
    assert_eq!(HookResult::not_handled(), HookResult::default());
    let v = serde_json::to_value(HookResult::default()).unwrap();
    validate(SchemaKind::HookResult, &v).unwrap();
    assert_eq!(v, json!({"content": []}));
}

#[test]
fn a_text_block_serialises_without_uri_or_title() {
    assert_eq!(
        serde_json::to_value(Content::text("..")).unwrap(),
        json!({"type": "text", "text": ".."})
    );
    assert_eq!(
        serde_json::to_value(Content::resource_link("u", "t")).unwrap(),
        json!({"type": "resource_link", "uri": "u", "title": "t"})
    );
}

#[test]
fn an_unknown_value_serialises_as_unknown_and_known_values_are_unchanged() {
    assert_eq!(
        serde_json::to_value(TurnKind::AgentRun).unwrap(),
        json!("agent_run")
    );
    assert_eq!(
        serde_json::to_value(TurnKind::Unknown).unwrap(),
        json!("unknown")
    );
    assert_eq!(
        serde_json::from_value::<TurnKind>(json!("unknown")).unwrap(),
        TurnKind::Unknown
    );
}
