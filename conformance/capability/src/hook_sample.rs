//! The built-in `kubeclaw.on_attachment` sample payload for C17: one 1x1 PNG and one 64-sample silent WAV, both far under
//! 64 KiB, carrying every field the coordinator sends (`type`, `data`, `mimeType`, `index`, `sha256`, `size`, `name`).
use serde_json::{json, Value};

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const PNG_SHA256: &str = "b1ff9c8ea3a780bad09b346c423d2d0e46815926879b18e841d928376a946640";
const PNG_SIZE: usize = 69;
const WAV_B64: &str = "UklGRqQAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YYAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";
const WAV_SHA256: &str = "61e1b78ddd49fbaa3b74b81883b4bfb83f3a44ccaec73fddbeeb66a03b679f42";
const WAV_SIZE: usize = 172;

/// The `arguments` of the C17 `tools/call`.
pub fn sample_arguments() -> Value {
    json!({"attachments": [
        {"type": "image", "data": PNG_B64, "mimeType": "image/png", "index": 0,
          "sha256": PNG_SHA256, "size": PNG_SIZE, "name": "conformance.png"},
        {"type": "audio", "data": WAV_B64, "mimeType": "audio/wav", "index": 1,
          "sha256": WAV_SHA256, "size": WAV_SIZE, "name": "conformance.wav"}
    ]})
}

/// The `arguments` of the C17 `tools/call` for an `on_turn_pre` hook.
pub fn sample_turn_pre_arguments() -> Value {
    json!({"turn_kind": "inbound", "first_turn": true, "text": "What is the refund policy?"})
}

/// The `arguments` of the C17 `tools/call` for an `on_turn_post` hook (an opted-in capability's view: `text` and `reply`).
pub fn sample_turn_post_arguments() -> Value {
    json!({"turn_kind": "inbound", "outcome": "completed", "text": "What is the refund policy?",
           "reply": "Refunds are available within 30 days."})
}

/// Either spelling of the attachment hook (with the turn-pre and turn-post checks, the only values `--hook` accepts).
pub fn is_attachment_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_attachment" | "kubeclaw.on_attachment")
}

/// Either spelling of the turn-pre hook.
pub fn is_turn_pre_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_turn_pre" | "kubeclaw.on_turn_pre")
}

/// The `arguments` of the C17 `tools/call` for an `on_tool_result` hook (an opted-in capability's view: `content` present).
pub fn sample_tool_result_arguments() -> Value {
    json!({"tool": "echo__echo", "source": "capability", "is_error": false, "turn_kind": "inbound",
           "capability": "echo", "raw_tool": "echo", "filtered": false,
           "content": [{"type": "text", "text": "conformance sample result"}]})
}

/// Either spelling of the tool-result hook.
pub fn is_tool_result_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_tool_result" | "kubeclaw.on_tool_result")
}

/// The `arguments` of the C17 `tools/call` for an `on_turn_reply` hook (an opted-in capability's view: `text` present).
pub fn sample_turn_reply_arguments() -> Value {
    json!({"turn_kind": "inbound", "reply": "Refunds are available within 30 days.", "text": "What is the refund policy?"})
}

/// Either spelling of the turn-reply hook.
pub fn is_turn_reply_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_turn_reply" | "kubeclaw.on_turn_reply")
}

/// Either spelling of the turn-post hook.
pub fn is_turn_post_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_turn_post" | "kubeclaw.on_turn_post")
}

/// The `arguments` of the C17 `tools/call` for an `on_task_complete` hook: every always-present key of the payload, no `result`.
pub fn sample_task_complete_arguments() -> Value {
    json!({"event": "task_completed", "event_id": "6f1d2c3b-4a5d-4e52-8a3e-0b9a1f9e1c5e",
           "occurred_at": "2026-10-28T12:00:00.123456Z", "task_id": "0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d",
           "principal": "00000000-0000-4000-8000-000000000109", "status": "completed", "origin_capability": "conformance",
           "origin_tool": "start_scan", "channel_instance": "conformance", "created_at": "2026-10-28T11:00:00.000000Z",
           "ended_at": "2026-10-28T12:00:00.123456Z", "progress_note": null, "description": "conformance sample task"})
}

/// Either spelling of the task-completion hook.
pub fn is_task_complete_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_task_complete" | "kubeclaw.on_task_complete")
}

/// `Ok(detail)` if `r` is a valid hook result for a non-error reply (MCP content, `isError` absent or false).
pub fn check_hook_result(r: &Value) -> Result<String, String> {
    let Some(content) = r["content"].as_array() else {
        return Err("result has no `content` array".into());
    };
    if r.get("isError").is_some_and(|v| !v.is_boolean()) {
        return Err("`isError` is not a boolean".into());
    }
    if r["isError"] == true {
        return Err(format!(
            "the hook reported isError:true for a valid payload: {}",
            r["content"]
        ));
    }
    for (i, c) in content.iter().enumerate() {
        if !c["type"].is_string() {
            return Err(format!("content[{i}] has no string `type`"));
        }
        if c["type"] == "text" && !c["text"].is_string() {
            return Err(format!(
                "content[{i}] is a text block without a string `text`"
            ));
        }
    }
    Ok(format!("{} content block(s)", content.len()))
}

/// The arguments of the C17 `tools/call` for an `on_tool_call` hook: a pass-case call to a capability tool.
pub fn sample_tool_call_arguments() -> Value {
    json!({"tool": "echo__echo", "source": "capability", "turn_kind": "agent_run", "agent_started_via": "capability:conformance",
           "arguments": {"text": "conformance sample call"}, "capability": "echo", "raw_tool": "echo"})
}

/// Either spelling of the tool-call hook.
pub fn is_tool_call_hook(name: &str) -> bool {
    matches!(name, "kubeclaw/on_tool_call" | "kubeclaw.on_tool_call")
}

/// `check_hook_result` plus the guard verdict rules: `_meta["kubeclaw/verdict"]`, when present, is the string "deny", "replace",
/// "rewrite" or "ask"; "replace" only on `on_tool_result` and `on_turn_reply` and only with a non-empty text block; "rewrite" only on
/// `on_tool_call` and only with an object in `_meta["kubeclaw/arguments"]`; a valid verdict wins over `isError`.
pub fn check_hook_result_for(hook: &str, r: &Value) -> Result<String, String> {
    let guard_hook = is_turn_pre_hook(hook) || is_tool_result_hook(hook) || is_turn_reply_hook(hook) || is_tool_call_hook(hook);
    match r["_meta"].get("kubeclaw/verdict") {
        None => check_hook_result(r),
        // on a hook whose core ignores verdicts (on_attachment, on_turn_post) the key is not interpreted: the plain check applies
        Some(_) if !guard_hook => check_hook_result(r),
        Some(Value::String(v)) if v == "deny" => Ok("a deny verdict".to_string()),
        Some(Value::String(v)) if v == "replace" => {
            if !(is_tool_result_hook(hook) || is_turn_reply_hook(hook)) {
                return Err("`replace` is valid only on kubeclaw.on_tool_result and kubeclaw.on_turn_reply".into());
            }
            let has_text = r["content"].as_array().is_some_and(|c| {
                c.iter()
                    .any(|b| b["type"] == "text" && b["text"].as_str().is_some_and(|t| !t.is_empty()))
            });
            if has_text {
                Ok("a replace verdict with replacement text".to_string())
            } else {
                Err("`replace` needs a non-empty text block".into())
            }
        }
        Some(Value::String(v)) if v == "rewrite" => {
            if !is_tool_call_hook(hook) {
                return Err("`rewrite` is valid only on kubeclaw.on_tool_call".into());
            }
            if r["_meta"]["kubeclaw/arguments"].is_object() {
                Ok("a rewrite verdict with replacement arguments".to_string())
            } else {
                Err("`rewrite` needs an object in `_meta[\"kubeclaw/arguments\"]`".into())
            }
        }
        Some(Value::String(v)) if v == "ask" => {
            if !is_tool_call_hook(hook) {
                return Err("`ask` is valid only on kubeclaw.on_tool_call".into());
            }
            match r["_meta"].get("kubeclaw/arguments") {
                None | Some(Value::Object(_)) => Ok("an ask verdict".to_string()),
                Some(_) => Err("`ask` may carry only an object in `_meta[\"kubeclaw/arguments\"]`".into()),
            }
        }
        Some(other) => Err(format!(
            "`_meta[\"kubeclaw/verdict\"]` must be \"deny\", \"replace\", \"rewrite\" or \"ask\", got {other}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use sha2::{Digest, Sha256};

    #[test]
    fn the_sample_matches_the_attachment_args_schema() {
        kubeclaw_proto::validate(
            kubeclaw_proto::SchemaKind::HookOnAttachmentArgs,
            &sample_arguments(),
        )
        .unwrap();
    }

    #[test]
    fn the_turn_pre_sample_matches_its_args_schema() {
        let a = sample_turn_pre_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPreArgs, &a).unwrap();
        assert_eq!(a["text"], "What is the refund policy?");
    }

    #[test]
    fn the_turn_post_sample_matches_its_args_schema() {
        let a = sample_turn_post_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPostArgs, &a).unwrap();
        for k in ["turn_kind", "outcome", "text", "reply"] {
            assert!(a[k].is_string(), "{k}");
        }
    }

    #[test]
    fn turn_post_hook_names() {
        assert!(is_turn_post_hook("kubeclaw/on_turn_post"));
        assert!(is_turn_post_hook("kubeclaw.on_turn_post"));
        for n in ["on_turn_post", "kubeclaw/on_turn_pre", ""] {
            assert!(!is_turn_post_hook(n), "{n}");
        }
    }

    #[test]
    fn turn_pre_hook_names() {
        assert!(is_turn_pre_hook("kubeclaw/on_turn_pre"));
        assert!(is_turn_pre_hook("kubeclaw.on_turn_pre"));
        for n in ["on_turn_pre", "kubeclaw/on_attachment", ""] {
            assert!(!is_turn_pre_hook(n), "{n}");
        }
    }

    #[test]
    fn sha256_and_size_describe_the_decoded_bytes_and_stay_small() {
        for a in sample_arguments()["attachments"].as_array().unwrap() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(a["data"].as_str().unwrap())
                .unwrap();
            assert_eq!(a["size"], bytes.len());
            assert_eq!(a["sha256"], format!("{:x}", Sha256::digest(&bytes)));
            assert!(bytes.len() < 64 * 1024);
        }
    }

    #[test]
    fn hook_names() {
        assert!(is_attachment_hook("kubeclaw/on_attachment"));
        assert!(is_attachment_hook("kubeclaw.on_attachment"));
        for n in [
            "on_attachment",
            "kubeclaw/on_turn_pre",
            "kubeclaw.on_principal_erased",
            "",
        ] {
            assert!(!is_attachment_hook(n), "{n}");
        }
    }

    #[test]
    fn hook_result_validation() {
        use serde_json::json;
        assert!(check_hook_result(&json!({"content": []})).is_ok());
        assert!(check_hook_result(
            &json!({"content": [{"type":"text","text":"x"}], "isError": false})
        )
        .is_ok());
        for bad in [
            json!({}),
            json!({"content": "x"}),
            json!({"content": [], "isError": "no"}),
            json!({"content": [], "isError": true}),
            json!({"content": [{"type":"text"}]}),
            json!({"content": [{"text":"x"}]}),
        ] {
            assert!(check_hook_result(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_tool_result_sample_matches_its_args_schema() {
        let a = sample_tool_result_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnToolResultArgs, &a).unwrap();
        assert_eq!(a["source"], "capability");
        assert_eq!(a["filtered"], false);
    }

    #[test]
    fn the_tool_call_sample_matches_its_args_schema_and_the_names_are_exact() {
        let a = sample_tool_call_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnToolCallArgs, &a).unwrap();
        assert_eq!((a["source"].as_str(), a["capability"].as_str(), a["raw_tool"].as_str()), (Some("capability"), Some("echo"), Some("echo")));
        assert!(is_tool_call_hook("kubeclaw/on_tool_call") && is_tool_call_hook("kubeclaw.on_tool_call"));
        for n in ["on_tool_call", "kubeclaw/on_tool_result", "kubeclaw.on_tool_calls", ""] {
            assert!(!is_tool_call_hook(n), "{n}");
        }
    }

    #[test]
    fn c17_verdict_rules_for_the_tool_call_hook() {
        let hook = "kubeclaw.on_tool_call";
        let meta = |m: Value| json!({"content": [], "isError": false, "_meta": m});
        assert!(check_hook_result_for(hook, &json!({"content": []})).is_ok(), "pass");
        assert!(check_hook_result_for(hook, &meta(json!({"kubeclaw/verdict": "deny"}))).is_ok());
        assert!(check_hook_result_for(hook, &json!({"content": [], "isError": true, "_meta": {"kubeclaw/verdict": "deny"}})).is_ok(), "deny may accompany isError");
        assert!(check_hook_result_for(hook, &meta(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"text": "x"}}))).is_ok());
        for bad in [
            json!({"kubeclaw/verdict": "rewrite"}),
            json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": ["x"]}),
            json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": "x"}),
            json!({"kubeclaw/verdict": "replace"}),
            json!({"kubeclaw/verdict": "allow"}),
        ] {
            assert!(check_hook_result_for(hook, &meta(bad.clone())).is_err(), "{bad}");
        }
        // rewrite is invalid on every other hook, including the guards that accept deny/replace
        for other in ["kubeclaw.on_tool_result", "kubeclaw.on_turn_reply", "kubeclaw.on_turn_pre"] {
            assert!(check_hook_result_for(other, &meta(json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {}}))).is_err(), "{other}");
        }
    }

    #[test]
    fn c17_accepts_ask_on_the_tool_call_hook_only() {
        let meta = |m: Value| json!({"content": [], "isError": false, "_meta": m});
        let hook = "kubeclaw.on_tool_call";
        assert!(check_hook_result_for(hook, &meta(json!({"kubeclaw/verdict": "ask"}))).is_ok());
        assert!(check_hook_result_for(hook, &meta(json!({"kubeclaw/verdict": "ask", "kubeclaw/arguments": {"text": "x"}}))).is_ok());
        assert!(check_hook_result_for(hook, &meta(json!({"kubeclaw/verdict": "ask", "kubeclaw/arguments": "x"}))).is_err());
        for other in ["kubeclaw.on_tool_result", "kubeclaw/on_tool_result", "kubeclaw.on_turn_reply", "kubeclaw.on_turn_pre"] {
            assert!(check_hook_result_for(other, &meta(json!({"kubeclaw/verdict": "ask"}))).is_err(), "{other}");
        }
        let e = check_hook_result_for(hook, &meta(json!({"kubeclaw/verdict": "allow"}))).unwrap_err();
        assert!(e.contains("\"ask\""), "{e}");
    }

    #[test]
    fn tool_result_hook_names() {
        assert!(is_tool_result_hook("kubeclaw/on_tool_result") && is_tool_result_hook("kubeclaw.on_tool_result"));
        for n in ["on_tool_result", "kubeclaw/on_turn_pre", ""] {
            assert!(!is_tool_result_hook(n), "{n}");
        }
    }

    #[test]
    fn the_task_complete_sample_matches_its_args_schema_and_the_names_are_exact() {
        let a = sample_task_complete_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTaskCompleteArgs, &a).unwrap();
        assert_eq!(a["event"], "task_completed");
        assert!(
            is_task_complete_hook("kubeclaw/on_task_complete")
                && is_task_complete_hook("kubeclaw.on_task_complete")
        );
        for n in [
            "on_task_complete",
            "kubeclaw/on_turn_post",
            "kubeclaw.on_principal_erased",
            "kubeclaw.on_task_completed",
            "",
        ] {
            assert!(!is_task_complete_hook(n), "{n}");
        }
        assert!(a.get("conversation_ref").is_none());
    }

    #[test]
    fn check_hook_result_for_reads_the_verdict_key() {
        use serde_json::json;
        let ok = |h: &str, r: Value| check_hook_result_for(h, &r).is_ok();
        let pre = "kubeclaw.on_turn_pre";
        let res = "kubeclaw.on_tool_result";
        assert!(ok(res, json!({"content": []})));
        // a valid deny may carry isError: true (the verdict wins), on both guard hooks
        assert!(ok(res, json!({"content": [], "isError": true, "_meta": {"kubeclaw/verdict": "deny"}})));
        assert!(ok(pre, json!({"content": [], "isError": true, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": "no"}})));
        assert!(ok(res, json!({"content": [{"type": "text", "text": "[x]"}], "_meta": {"kubeclaw/verdict": "replace"}})));
        // invalid: unknown / non-string verdict; replace with no text; replace on on_turn_pre; isError without a verdict
        for (h, r) in [
            (res, json!({"content": [], "_meta": {"kubeclaw/verdict": "allow"}})),
            (res, json!({"content": [], "_meta": {"kubeclaw/verdict": 1}})),
            (res, json!({"content": [], "_meta": {"kubeclaw/verdict": "replace"}})),
            (pre, json!({"content": [{"type": "text", "text": "x"}], "_meta": {"kubeclaw/verdict": "replace"}})),
            (res, json!({"content": [], "isError": true})),
        ] {
            assert!(!ok(h, r.clone()), "{h} {r}");
        }
    }

    #[test]
    fn the_turn_reply_sample_matches_its_args_schema_and_includes_text() {
        let a = sample_turn_reply_arguments();
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnReplyArgs, &a).unwrap();
        for k in ["turn_kind", "reply", "text"] {
            assert!(a[k].is_string(), "{k}");
        }
        assert!(is_turn_reply_hook("kubeclaw/on_turn_reply") && is_turn_reply_hook("kubeclaw.on_turn_reply"));
        for n in ["on_turn_reply", "kubeclaw/on_turn_pre", ""] {
            assert!(!is_turn_reply_hook(n), "{n}");
        }
    }

    #[test]
    fn check_hook_result_for_accepts_deny_and_replace_on_the_reply_hook() {
        use serde_json::json;
        let reply = "kubeclaw.on_turn_reply";
        let ok = |r: Value| check_hook_result_for(reply, &r).is_ok();
        assert!(ok(json!({"content": []})));
        assert!(ok(json!({"content": [], "isError": true, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": "no"}})));
        assert!(ok(json!({"content": [{"type": "text", "text": "[x]"}], "_meta": {"kubeclaw/verdict": "replace"}})));
        assert!(!ok(json!({"content": [], "_meta": {"kubeclaw/verdict": "replace"}})), "replace needs text");
        assert!(!ok(json!({"content": [], "_meta": {"kubeclaw/verdict": "allow"}})));
        assert!(!ok(json!({"content": [], "isError": true})), "isError without a verdict");
    }
}
