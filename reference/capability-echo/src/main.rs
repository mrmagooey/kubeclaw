//! `capability-echo`: the M2b reference MCP capability
//! (`docs/specs/2026-09-14-v2-m2b-capabilities.md` S2, S5, S6). Serves
//! `/mcp` (JSON-RPC 2.0 over HTTP POST) and offers:
//!
//!   - `echo` — an ordinary tool, proving the tool path end to end.
//!   - `kubeclaw/on_turn_pre` — a reserved hook, proving the hook path AND
//!     that it is hidden from the model (the coordinator strips every
//!     `kubeclaw/`-prefixed name out of what it shows the LLM, per spec S6).
//!   - `kubeclaw/on_turn_reply` — the reply hook: `reply-deny`, `reply-redact`, `reply-fail`, `reply-sleep` in `arguments.reply`.
//!   - `kubeclaw/on_turn_post` — records its arguments per conversation; the next `on_turn_pre` reports them.
//!   - `kubeclaw/on_principal_{disabled,enabled,erased}` — the principal-lifecycle
//!     hooks (forgejo #99). They need a `purpose = "lifecycle"` token, and such a
//!     token is refused everywhere else. Each delivery is recorded in memory.
//!   - `lifecycle_events` — a model-visible tool returning that record as JSON text.
//!   - `kubeclaw/on_task_complete` — the task-completion hook; needs a `purpose = "task_event"` token (refused for every other
//!     purpose, and a task_event token is refused everywhere else). Each delivery is recorded in memory (a test vehicle only).
//!   - `task_complete_events` — a model-visible tool returning that record as JSON text.
//!
//! Genuinely verifies the identity token on every call against the
//! broker's published verify-only key set (`GET /keys`), never mocked: a
//! request with no token, an unverifiable token, or a token minted for a
//! different capability is rejected with a JSON-RPC error, never served.
//! The verified principal is echoed back in `echo`'s own result, so an e2e
//! test can assert *which* principal actually arrived rather than merely
//! that a call succeeded.

use anyhow::Context;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use kubeclaw_broker::{IdentityClaims, VerifyingKeyRing};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;

/// Forgejo #99: the three principal-lifecycle hooks this vehicle serves, and the in-memory list of what it was told (for the e2e
/// test, which reads it back through the `lifecycle_events` tool). A static, not an `AppState` field: that struct is built as a
/// literal in several tests.
const LIFECYCLE_HOOKS: [&str; 3] = [
    "kubeclaw/on_principal_disabled",
    "kubeclaw/on_principal_enabled",
    "kubeclaw/on_principal_erased",
];
static LIFECYCLE_LOG: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// The most conversations whose last `on_turn_post` arguments are remembered; at the cap the OLDEST is evicted.
const MAX_POST_RECORDS: usize = 256;

/// Last `on_turn_post` arguments per conversation (insertion order, oldest first). A static for the same reason as
/// `LIFECYCLE_LOG`.
#[derive(Default)]
struct PostLog(VecDeque<(String, Value)>);

impl PostLog {
    fn record(&mut self, conversation: &str, arguments: Value) {
        self.0.retain(|(c, _)| c != conversation);
        if self.0.len() >= MAX_POST_RECORDS {
            self.0.pop_front();
        }
        self.0.push_back((conversation.to_string(), arguments));
    }

    fn get(&self, conversation: &str) -> Option<Value> {
        self.0.iter().find(|(c, _)| c == conversation).map(|(_, a)| a.clone())
    }
}

static POST_LOG: Mutex<PostLog> = Mutex::new(PostLog(VecDeque::new()));

/// The task-completion hook this reference serves (docs/specs/2026-10-28-v2-task-complete-hook.md), and the in-memory list of what it
/// was told (read back through the model-visible `task_complete_events` tool by the e2e). A static for the same reason as
/// `LIFECYCLE_LOG`. A VEHICLE for the interface, not a notifier: it sends nothing anywhere.
const TASK_COMPLETE_HOOK: &str = "kubeclaw/on_task_complete";
const MAX_TASK_RECORDS: usize = 256;
static TASK_LOG: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// The fence section 5m/5o ask a capability to build, because `verify_identity` accepts ANY purpose: a token with a purpose may call
/// only the hook it is for (`probe`: nothing, conformance C15; `lifecycle`: the three lifecycle hooks; `task_event`: the task hook;
/// any other purpose: nothing), and each hook needs its purpose. An ordinary token (no purpose) keeps every other tool.
/// `Some(reason)` = refuse the call.
fn purpose_fence(tool: &str, purpose: Option<&str>) -> Option<&'static str> {
    let name = canonical_name(tool);
    let is_lifecycle_hook = LIFECYCLE_HOOKS.contains(&name.as_ref());
    let is_task_hook = &*name == TASK_COMPLETE_HOOK;
    match purpose {
        Some(kubeclaw_broker::PROBE_PURPOSE) => Some("a probe token may not call tools"),
        Some(kubeclaw_broker::LIFECYCLE_PURPOSE) if is_lifecycle_hook => None,
        Some(kubeclaw_broker::LIFECYCLE_PURPOSE) => Some("a lifecycle token may only call the lifecycle hooks"),
        Some(kubeclaw_broker::TASK_EVENT_PURPOSE) if is_task_hook => None,
        Some(kubeclaw_broker::TASK_EVENT_PURPOSE) => Some("a task_event token may only call the task completion hook"),
        Some(_) => Some("a token with this purpose may not call tools"),
        None if is_lifecycle_hook => Some("lifecycle hooks require a lifecycle token"),
        None if is_task_hook => Some("the task completion hook requires a task_event token"),
        None => None,
    }
}

/// Appends one record for a `kubeclaw/on_task_complete` call and acknowledges; a malformed call is an `isError` result (so the
/// coordinator retries). `claims` is `claims_json` of the verified token: what the notifier would see.
fn record_task_complete(log: &Mutex<Vec<Value>>, arguments: &Value, purpose: Option<&str>, token_principal: &str, claims: &Value) -> Value {
    let field = |k: &str| arguments.get(k).and_then(Value::as_str);
    let (Some(event_id), Some(task_id), Some(principal), Some(status)) =
        (field("event_id"), field("task_id"), field("principal"), field("status"))
    else {
        return error_result("task completion call needs string event_id, task_id, principal and status".into());
    };
    if !["completed", "failed", "timed_out"].contains(&status) {
        return error_result(format!("unknown task status {status:?}"));
    }
    let mut keys: Vec<&str> = arguments.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
    keys.sort();
    let claim_names: Vec<&str> = claims.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
    let entry = json!({
        "event_id": event_id, "task_id": task_id, "principal": principal, "status": status,
        "origin_capability": arguments.get("origin_capability"), "origin_tool": arguments.get("origin_tool"),
        "channel_instance": arguments.get("channel_instance"), "description": arguments.get("description"),
        "result_chars": arguments.get("result").and_then(Value::as_str).map(|s| s.chars().count()),
        "result_truncated": arguments.get("result_truncated"),
        "payload_keys": keys, "purpose": purpose, "token_principal": token_principal,
        "channel_verified": claims.get("channel_verified"), "email": claims.get("email"), "claims_present": claim_names,
    });
    let mut g = log.lock().unwrap();
    if g.len() >= MAX_TASK_RECORDS {
        g.remove(0);
    }
    g.push(entry);
    // The description (and the result, present only with `include_result`) is the haystack for the notice trigger.
    let haystack = format!("{}\n{}", arguments.get("description").and_then(Value::as_str).unwrap_or(""), arguments.get("result").and_then(Value::as_str).unwrap_or(""));
    with_notice(json!({"content": [{"type": "text", "text": "ok"}], "isError": false}), notice_for(&haystack, NOTICE_TASK_COMPLETE))
}

/// Appends `{event, principal, event_id}` and acknowledges; a malformed call is an `isError` result (so the coordinator retries).
fn record_lifecycle(log: &Mutex<Vec<Value>>, arguments: &Value) -> Value {
    let field = |k: &str| arguments.get(k).and_then(Value::as_str);
    let (Some(principal), Some(event), Some(event_id)) =
        (field("principal"), field("event"), field("event_id"))
    else {
        return error_result("lifecycle call needs string principal, event and event_id".into());
    };
    if !["disabled", "enabled", "erased"].contains(&event) {
        return error_result(format!("unknown lifecycle event {event:?}"));
    }
    log.lock()
        .unwrap()
        .push(json!({"event": event, "principal": principal, "event_id": event_id}));
    json!({"content": [{"type": "text", "text": "ok"}], "isError": false})
}

/// The recorded list as JSON text.
fn events_result(log: &Mutex<Vec<Value>>) -> Value {
    let list = Value::Array(log.lock().unwrap().clone());
    json!({"content": [{"type": "text", "text": list.to_string()}], "isError": false})
}

/// Fixed context `kubeclaw/on_turn_pre` returns. This reference capability
/// proves the hook PATH runs end to end -- M2b ships no RAG capability
/// image (spec S1), so there is no real context to inject here.
const HOOK_CONTEXT: &str = "reference-capability-echo: on_turn_pre context";

/// Longest sleep an `sleep-<n>` attachment may ask for, in seconds (the budget test needs more than a hook budget, not more
/// than a turn).
const MAX_TRIGGER_SLEEP_SECS: u64 = 40;

/// Name of the attachment that makes `on_attachment` fail with a user-facing message.
const FAIL_USER_MESSAGE_NAME: &str = "fail-user-message";

/// Name of the attachment that makes `on_attachment` consume what it received: no content, `_meta["kubeclaw/consumed"] = true`
/// (docs/specs/2026-10-29-v2-small-interface-items.md D). A vehicle trigger, like `fail-user-message`.
const CONSUME_NAME: &str = "consume-me";
/// Names that make `on_attachment` return `_meta["kubeclaw/retain"]` (docs/specs/2026-11-08-v2-retained-attachment-text.md D15): vehicle
/// triggers, like `consume-me`. `retain-me` retains `retained <name> <size>`; `retain-big` retains 40 000 characters (past the 24 000 cap).
const RETAIN_NAME: &str = "retain-me";
const RETAIN_BIG_NAME: &str = "retain-big";
/// `on_turn_pre` text trigger: append one `resource_link` block (spec A). Only the user text is matched, and only when the manifest's
/// `hook_config` opted in with `include_text`.
const EMIT_LINK: &str = "emit-link";
const CITATION_URI: &str = "https://docs.example.test/e2e-citation";

/// Guard-hook magic strings (docs/specs/2026-10-22-v2-guard-hooks.md section 10): a vehicle for the interface, not a scanner.
const GUARD_DENY: &str = "guard-deny";
const GUARD_WITHHOLD: &str = "guard-withhold";
const GUARD_REDACT: &str = "guard-redact";
const GUARD_FAIL: &str = "guard-fail";
const GUARD_SLEEP: &str = "guard-sleep";
const GUARD_DENY_MESSAGE: &str = "the echo guard declined this message";
const REDACTED_TEXT: &str = "[redacted by echo]";
/// Longer than any hook budget the e2e configures (1 s), shorter than a turn.
const GUARD_SLEEP_SECS: u64 = 3;

/// Reply-hook magic strings (docs/specs/2026-10-23-v2-hook-extensions.md section 9): triggers are matched against `arguments.reply`.
const REPLY_DENY: &str = "reply-deny";
const REPLY_REDACT: &str = "reply-redact";
const REPLY_FAIL: &str = "reply-fail";
const REPLY_SLEEP: &str = "reply-sleep";
const REPLY_DENY_MESSAGE: &str = "the echo guard declined this reply";
/// Rich-review triggers (docs/specs/2026-11-10-v2-reply-guard-rich.md section 8), matched against `arguments.rich`, which arrives only for a
/// row registered with `include_rich`: the `rich` tool's `link` kind drops rich output; the `user_png` kind's bytes are denied.
const RICH_DROP_LINK_URI: &str = "https://example.com/source";
const RICH_DENY_MESSAGE: &str = "the echo guard declined this attachment";
/// The private params key under which the HTTP layer tells `on_turn_pre` whether the credential header arrived (the header is
/// never read into the tool layer; the TOKEN is never exposed, only its presence).
const CREDENTIALS_HEADER_KEY: &str = "_echo_user_credentials_header";

/// `on_tool_call` triggers (docs/specs/2026-10-30-v2-tool-call-guard.md 5): matched against every string anywhere in `arguments.arguments`.
const GUARD_CALL_DENY: &str = "guard-call-deny";
const GUARD_CALL_REWRITE: &str = "guard-call-rewrite";
const GUARD_CALL_REWRITTEN: &str = "guard-call-rewritten";
const GUARD_CALL_BAD_REWRITE: &str = "guard-call-bad-rewrite";
const GUARD_CALL_TAG: &str = "guard-call-tag";
const GUARD_CALL_TAG_SUFFIX: &str = " [tagged]";
const GUARD_CALL_ASK: &str = "guard-call-ask";
const GUARD_CALL_ASK_REASON: &str = "guard-call-ask-reason";
const GUARD_CALL_ASK_REWRITE: &str = "guard-call-ask-rewrite";
const GUARD_CALL_ASK_REWRITTEN: &str = "guard-call-ask-rewritten";
const GUARD_CALL_ASK_REASON_TEXT: &str = "echo asks for confirmation";
const GUARD_CALL_FAIL: &str = "guard-call-fail";
const GUARD_CALL_SLEEP: &str = "guard-call-sleep";
const GUARD_CALL_DENY_MESSAGE: &str = "the echo call guard declined this call";

/// Hook-notice triggers (docs/specs/2026-10-30-v2-hook-notices.md section 5): a haystack containing `notice-me` makes the observer hooks
/// (`on_tool_result`, `on_turn_post`, `on_task_complete`) return `_meta["kubeclaw/notice"]` with a fixed text per hook, so an e2e
/// assertion is exact and the notice never echoes user content back; `notice-me-long` returns 600 characters to exercise the cap.
/// A vehicle for the interface: it never changes a verdict, and the `on_tool_call` guard ignores both triggers.
const NOTICE_ME: &str = "notice-me";
const NOTICE_ME_LONG: &str = "notice-me-long";
const NOTICE_LONG_CHARS: usize = 600;
const NOTICE_TOOL_RESULT: &str = "echo noticed a tool result";
const NOTICE_TURN_POST: &str = "echo noticed a finished turn";
const NOTICE_TASK_COMPLETE: &str = "echo noticed a finished task";

/// The notice text for `haystack`, if it carries a trigger. `notice-me-long` contains `notice-me`, so it is checked first.
fn notice_for(haystack: &str, fixed: &str) -> Option<String> {
    if haystack.contains(NOTICE_ME_LONG) {
        Some("n".repeat(NOTICE_LONG_CHARS))
    } else if haystack.contains(NOTICE_ME) {
        Some(fixed.to_string())
    } else {
        None
    }
}

/// `result` with `_meta["kubeclaw/notice"]` set (other `_meta` keys, the verdict among them, are kept).
fn with_notice(mut result: Value, notice: Option<String>) -> Value {
    if let Some(n) = notice {
        if !result["_meta"].is_object() {
            result["_meta"] = json!({});
        }
        result["_meta"]["kubeclaw/notice"] = json!(n);
    }
    result
}

/// The text a guard trigger is matched against: `on_turn_pre` -> `arguments.text`; `on_tool_result` -> every `content[].text`.
fn guard_haystack(tool: &str, arguments: &Value) -> String {
    match tool {
        "kubeclaw/on_turn_pre" => arguments["text"].as_str().unwrap_or("").to_string(),
        "kubeclaw/on_turn_reply" => arguments["reply"].as_str().unwrap_or("").to_string(),
        "kubeclaw/on_tool_result" => arguments["content"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        "kubeclaw/on_tool_call" => {
            let mut out = Vec::new();
            strings_in(&arguments["arguments"], &mut out);
            out.join("\n")
        }
        _ => String::new(),
    }
}

fn strings_in(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings_in(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings_in(x, out)),
        _ => {}
    }
}

/// `v` with `f` applied to every string anywhere in it; keys and non-strings untouched.
fn map_strings(v: &Value, f: &dyn Fn(&str) -> String) -> Value {
    match v {
        Value::String(s) => Value::String(f(s)),
        Value::Array(a) => Value::Array(a.iter().map(|x| map_strings(x, f)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), map_strings(x, f))).collect()),
        other => other.clone(),
    }
}

/// `guard-call-rewrite`: every occurrence is replaced by `guard-call-rewritten`, which no longer matches, so a second guard pass
/// (the `/mcp` pass behind a rewritten turn-path call) passes silently.
fn rewrite_strings(v: &Value) -> Value {
    map_strings(v, &|s| s.replace(GUARD_CALL_REWRITE, GUARD_CALL_REWRITTEN))
}

/// `guard-call-tag`: every string containing the trigger gets ` [tagged]` appended ONCE per guard pass. The trigger survives, so a
/// later pass over the same call (the `/mcp` pass) rewrites again and leaves its own audit row; the tag count shows the pass count.
fn tag_strings(v: &Value) -> Value {
    map_strings(v, &|s| if s.contains(GUARD_CALL_TAG) { format!("{s}{GUARD_CALL_TAG_SUFFIX}") } else { s.to_string() })
}

/// `guard-call-ask-rewrite`: like `rewrite_strings`, but for its own trigger: every occurrence becomes `guard-call-ask-rewritten`, which
/// no longer matches the rewrite-and-ask trigger (a later pass over the call plain-asks).
fn ask_rewrite_strings(v: &Value) -> Value {
    map_strings(v, &|s| s.replace(GUARD_CALL_ASK_REWRITE, GUARD_CALL_ASK_REWRITTEN))
}

/// `kubeclaw/on_tool_call`: a vehicle for the interface, not a policy engine. Triggers: `guard-call-deny` (deny), `guard-call-bad-rewrite`
/// (schema-invalid rewrite), `guard-call-rewrite` (replace with `guard-call-rewritten`, a one-shot), `guard-call-tag` (append ` [tagged]`,
/// the trigger survives so every pass rewrites again), `guard-call-fail` (isError). Order matters: `guard-call-bad-rewrite` does not
/// contain `guard-call-rewrite`, and deny is checked first. The ask triggers (docs/specs/2026-11-12-v2-tool-call-ask.md section 5) come
/// next: `guard-call-ask-reason` and `guard-call-ask-rewrite` are checked before their prefix `guard-call-ask`, and all three before
/// `guard-call-fail`.
fn on_tool_call_result(arguments: &Value) -> Value {
    let h = guard_haystack("kubeclaw/on_tool_call", arguments);
    if h.contains(GUARD_CALL_DENY) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": GUARD_CALL_DENY_MESSAGE}})
    } else if h.contains(GUARD_CALL_BAD_REWRITE) {
        // `{}` lacks every required property: schema-invalid for echo (`text` is required)
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {}}})
    } else if h.contains(GUARD_CALL_REWRITE) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": rewrite_strings(&arguments["arguments"])}})
    } else if h.contains(GUARD_CALL_TAG) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": tag_strings(&arguments["arguments"])}})
    } else if h.contains(GUARD_CALL_ASK_REASON) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "ask", "kubeclaw/user_message": GUARD_CALL_ASK_REASON_TEXT}})
    } else if h.contains(GUARD_CALL_ASK_REWRITE) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "ask", "kubeclaw/arguments": ask_rewrite_strings(&arguments["arguments"])}})
    } else if h.contains(GUARD_CALL_ASK) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "ask"}})
    } else if h.contains(GUARD_CALL_FAIL) {
        error_result("on_tool_call: guard-call-fail requested".into())
    } else {
        json!({"content": [], "isError": false})
    }
}

fn guard_sleep(tool: &str, arguments: &Value) -> Option<Duration> {
    let needle = match tool {
        "kubeclaw/on_turn_reply" => REPLY_SLEEP,
        "kubeclaw/on_tool_call" => GUARD_CALL_SLEEP,
        _ => GUARD_SLEEP,
    };
    guard_haystack(tool, arguments)
        .contains(needle)
        .then(|| Duration::from_secs(GUARD_SLEEP_SECS))
}

/// The verdict the `rich` triggers give, if any: the link rule first (it drops rich output and carries no verdict), then the image rule.
fn rich_verdict(arguments: &Value) -> Option<Value> {
    let rich = arguments.get("rich")?;
    let link = rich["links"].as_array().is_some_and(|l| l.iter().any(|x| x["uri"] == RICH_DROP_LINK_URI));
    if link {
        return Some(json!({"content": [], "isError": false, "_meta": {"kubeclaw/drop_rich": true}}));
    }
    let image = rich["attachments"].as_array().is_some_and(|a| a.iter().any(|x| x["data"] == E2E_PNG_B64));
    image.then(|| json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": RICH_DENY_MESSAGE}}))
}

fn on_turn_reply_result(arguments: &Value) -> Value {
    let h = guard_haystack("kubeclaw/on_turn_reply", arguments);
    if h.contains(REPLY_DENY) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": REPLY_DENY_MESSAGE}})
    } else if h.contains(REPLY_REDACT) {
        json!({"content": [{"type": "text", "text": REDACTED_TEXT}], "isError": false, "_meta": {"kubeclaw/verdict": "replace"}})
    } else if h.contains(REPLY_FAIL) {
        error_result("on_turn_reply: reply-fail requested".into())
    } else if let Some(v) = rich_verdict(arguments) {
        v
    } else {
        json!({"content": [], "isError": false})
    }
}

/// What `on_turn_pre` reports about per-user credentials: `Some` only when the call carried the credential header or
/// `_meta["kubeclaw/user_services"]`. The header's VALUE is never read.
fn credentials_report(params: &Value) -> Option<Value> {
    let header = params.get(CREDENTIALS_HEADER_KEY).and_then(Value::as_bool).unwrap_or(false);
    let services = params["_meta"].get("kubeclaw/user_services").filter(|v| v.is_object()).cloned();
    if !header && services.is_none() {
        return None;
    }
    Some(json!({"header": if header { "present" } else { "absent" }, "user_services": services.unwrap_or(json!({}))}))
}

fn on_tool_result_result(arguments: &Value) -> Value {
    let h = guard_haystack("kubeclaw/on_tool_result", arguments);
    let result = if h.contains(GUARD_WITHHOLD) {
        json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "deny"}})
    } else if h.contains(GUARD_REDACT) {
        json!({"content": [{"type": "text", "text": REDACTED_TEXT}], "isError": false, "_meta": {"kubeclaw/verdict": "replace"}})
    } else if h.contains(GUARD_FAIL) {
        error_result("on_tool_result: guard-fail requested".into())
    } else {
        json!({"content": [], "isError": false})
    };
    with_notice(result, notice_for(&h, NOTICE_TOOL_RESULT))
}

/// The slash spelling of a reserved hook name (`kubeclaw.on_x` -> `kubeclaw/on_x`); anything else unchanged. The vehicle
/// answers both spellings; internally everything is the slash one.
fn canonical_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.strip_prefix("kubeclaw.") {
        Some(rest) => std::borrow::Cow::Owned(format!("kubeclaw/{rest}")),
        None => std::borrow::Cow::Borrowed(name),
    }
}

fn attachments_of(arguments: &Value) -> &[Value] {
    arguments["attachments"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// `sleep-<n>` (n decimal digits only) on any attachment: how long to wait before answering, capped. The budget test uses it
/// to outlast a hook budget.
fn attachment_sleep(arguments: &Value) -> Option<Duration> {
    attachments_of(arguments)
        .iter()
        .filter_map(|a| a["name"].as_str()?.strip_prefix("sleep-"))
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map(|n| {
            n.parse::<u64>()
                .unwrap_or(u64::MAX)
                .min(MAX_TRIGGER_SLEEP_SECS)
        })
        .next()
        .map(Duration::from_secs)
}

/// The descriptor's `size`; for a block with no `size` the decoded length of its `data` (0 when neither is usable).
fn descriptor_size(a: &Value) -> u64 {
    a["size"].as_u64().unwrap_or_else(|| {
        a["data"].as_str().map_or(0, |d| {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.decode(d).map(|b| b.len() as u64).unwrap_or(0)
        })
    })
}

/// The `_meta["kubeclaw/retain"]` entries for the received attachments named `retain-me` / `retain-big`: one per such attachment, by the
/// block's own `index` (its position in this call when absent); none for any other name.
fn retain_entries(atts: &[Value]) -> Vec<Value> {
    atts.iter()
        .enumerate()
        .filter_map(|(i, a)| {
            let name = a["name"].as_str()?;
            let index = a["index"].as_u64().unwrap_or(i as u64);
            let text = match name {
                RETAIN_NAME => format!("retained {name} {}", descriptor_size(a)),
                RETAIN_BIG_NAME => "r".repeat(40_000),
                _ => return None,
            };
            Some(json!({"index": index, "text": text}))
        })
        .collect()
}

/// `kubeclaw/on_attachment`: proves real bytes arrived. The first line names the FIRST attachment (mimeType + decoded byte
/// length), then the count and, per block, `index`, `name` (only when present) and `mimeType`. Nothing image, audio or document in the
/// call -> empty content. An attachment named `fail-user-message` -> `isError` with `_meta["kubeclaw/user_message"]`.
fn on_attachment_result(arguments: &Value) -> Value {
    let atts = attachments_of(arguments);
    if atts.iter().any(|a| a["name"] == FAIL_USER_MESSAGE_NAME) {
        let mut r = error_result("on_attachment: refusing on request".into());
        r["_meta"] = json!({"kubeclaw/user_message": "the echo capability refused this attachment on request"});
        return r;
    }
    if atts.iter().any(|a| a["name"] == CONSUME_NAME) {
        return json!({"content": [], "isError": false, "_meta": {"kubeclaw/consumed": true}});
    }
    if !atts
        .iter()
        .any(|a| matches!(a["type"].as_str(), Some("image" | "audio" | "document")))
    {
        return json!({"content": [], "isError": false});
    }
    let first = &atts[0];
    let mime_type = first["mimeType"].as_str().unwrap_or("unknown");
    let decoded_len = match first["data"].as_str() {
        Some(d) => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.decode(d).map(|b| b.len()).unwrap_or(0)
        }
        None => first["size"].as_u64().unwrap_or(0) as usize, // a large item carries a `handle`, not `data`
    };
    let mut text = format!(
        "echo attachment {mime_type} {decoded_len}\nattachments received: {}",
        atts.len()
    );
    for (i, a) in atts.iter().enumerate() {
        // The block's own `index` (its position in the inbound's full list, #124) when the coordinator sent one, so a
        // MIME-filtered list still names the original position; else the position in this call.
        let index = a["index"].as_u64().map_or(i as u64, |n| n);
        text.push_str(&format!("\n[{index}]"));
        if let Some(n) = a["name"].as_str() {
            text.push_str(&format!(" name={n}"));
        }
        text.push_str(&format!(
            " mimeType={}",
            a["mimeType"].as_str().unwrap_or("unknown")
        ));
    }
    let mut result = json!({"content": [{"type": "text", "text": text}], "isError": false});
    let retain = retain_entries(atts);
    if !retain.is_empty() {
        result["_meta"] = json!({"kubeclaw/retain": retain});
    }
    result
}

struct Config {
    /// The broker origin this capability fetches its verify-only key set
    /// from at startup, e.g. `http://broker.kubeclaw-e2e.svc.cluster.local:8443`.
    broker_url: String,
    /// This capability's own name -- the `aud` an identity token must carry
    /// to verify here (spec S5: an identity token minted for capability A
    /// must not be replayable against capability B).
    capability_name: String,
    http_bind: String,
    /// The broker's `kubeclaw-gateway` entry: where `embed` posts `/v1/embeddings`.
    gateway_url: String,
    /// The model `embed` asks the gateway for.
    embed_model: String,
    /// The model `chat` asks the gateway for.
    chat_model: String,
}

impl Config {
    fn from_env() -> Self {
        let broker_url =
            std::env::var("KUBECLAW_BROKER_URL").expect("KUBECLAW_BROKER_URL must be set");
        Config {
            gateway_url: std::env::var("KUBECLAW_GATEWAY_URL")
                .unwrap_or_else(|_| format!("{broker_url}/kubeclaw-gateway")),
            embed_model: std::env::var("KUBECLAW_EMBED_MODEL")
                .unwrap_or_else(|_| "fake-embed-1".to_string()),
            chat_model: std::env::var("KUBECLAW_CHAT_MODEL")
                .unwrap_or_else(|_| "fake-chat-1".to_string()),
            broker_url,
            capability_name: std::env::var("KUBECLAW_CAPABILITY_NAME")
                .unwrap_or_else(|_| "echo".to_string()),
            http_bind: std::env::var("KUBECLAW_HTTP_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8080".to_string()),
        }
    }
}

struct AppState {
    capability_name: String,
    http: reqwest::Client,
    broker_url: String,
    gateway_url: String,
    embed_model: String,
    chat_model: String,
    /// Refreshed on an unknown `kid`, never on a schedule -- see
    /// `verify_with_refresh`. `KeyRing::rotate` (broker side) only ever
    /// *adds* keys, so "unknown kid" is the only signal this process needs
    /// to know its cached copy is stale (spec S5.1).
    keys: RwLock<VerifyingKeyRing>,
    /// MCP sessions this capability issued. STRICT on purpose (it is the e2e vehicle for the coordinator's
    /// MCP lifecycle): `tools/list` and `tools/call` are refused until the session has received
    /// `notifications/initialized`, as a strict SDK server in stateful mode does.
    /// In-memory, so valid only because the e2e deployment runs a single replica (by design).
    sessions: Mutex<Sessions>,
}

const SESSION_HEADER: &str = "mcp-session-id";

/// The most sessions tracked at once. The coordinator DELETEs each session it opens, so this only bounds a
/// client that never does; at the cap the OLDEST session is evicted.
const MAX_SESSIONS: usize = 1024;

/// Issued MCP sessions: id -> (issue order, has received `notifications/initialized`).
#[derive(Default)]
struct Sessions {
    next: u64,
    map: HashMap<String, (u64, bool)>,
}

impl Sessions {
    fn open(&mut self) -> String {
        self.next += 1;
        if self.map.len() >= MAX_SESSIONS {
            if let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (seq, _))| *seq)
                .map(|(id, _)| id.clone())
            {
                self.map.remove(&oldest);
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = format!("echo-{}-{nanos:x}", self.next);
        self.map.insert(id.clone(), (self.next, false));
        id
    }

    /// False when the session is unknown (never issued, evicted or deleted).
    fn mark_initialized(&mut self, id: &str) -> bool {
        match self.map.get_mut(id) {
            Some(entry) => {
                entry.1 = true;
                true
            }
            None => false,
        }
    }

    fn is_initialized(&self, id: &str) -> bool {
        self.map.get(id).is_some_and(|(_, init)| *init)
    }

    fn close(&mut self, id: &str) -> bool {
        self.map.remove(id).is_some()
    }
}

fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok())
}

/// A JSON reply, with the `Mcp-Session-Id` when one is being issued.
fn reply(status: StatusCode, session: Option<&str>, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    if let Some(v) = session.and_then(|s| HeaderValue::from_str(s).ok()) {
        resp.headers_mut().insert(SESSION_HEADER, v);
    }
    resp
}

/// One `GET {broker_url}/keys` call. Callers that need this to actually
/// succeed retry it themselves (`fetch_keys_at_startup`,
/// `verify_with_refresh`) -- this function makes exactly one attempt so
/// each caller's retry policy stays its own.
async fn fetch_keys(http: &reqwest::Client, broker_url: &str) -> anyhow::Result<VerifyingKeyRing> {
    let resp = http
        .get(format!("{broker_url}/keys"))
        .send()
        .await
        .with_context(|| format!("GET {broker_url}/keys failed"))?
        .error_for_status()
        .with_context(|| format!("GET {broker_url}/keys returned an error status"))?;
    resp.json::<VerifyingKeyRing>()
        .await
        .with_context(|| format!("{broker_url}/keys did not return a valid key set"))
}

/// Startup: retries with capped exponential backoff, forever. This process
/// has no useful work to do until it holds a key set at all -- the broker
/// legitimately might not be up yet -- so it does not bind its listener
/// (and therefore never reports ready) until the first fetch succeeds.
async fn fetch_keys_at_startup(http: &reqwest::Client, broker_url: &str) -> VerifyingKeyRing {
    let mut backoff = Duration::from_millis(500);
    loop {
        match fetch_keys(http, broker_url).await {
            Ok(ring) => return ring,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "fetching verifying keys from broker failed at startup; retrying"
                );
                tokio::time::sleep(backoff).await;
                backoff = std::cmp::min(backoff * 2, Duration::from_secs(30));
            }
        }
    }
}

/// Verifies `token` against the cached key set; on failure, refreshes the
/// cache exactly once and retries exactly once more before giving up. A
/// merely-stale cache (the broker rotated since this process last fetched)
/// and a genuinely bad token look identical from here until the refresh is
/// tried -- this is what lets a broker-side rotation keep working without
/// restarting this process, while a token that still fails against a
/// freshly fetched key set is rejected for real, not retried forever.
async fn verify_with_refresh(state: &AppState, token: &str) -> anyhow::Result<IdentityClaims> {
    let first_err = {
        let keys = state.keys.read().await;
        match keys.verify_identity(token, &state.capability_name) {
            Ok(claims) => return Ok(claims),
            Err(e) => e,
        }
    };
    tracing::warn!(error = %first_err, "identity verification failed against the cached key set; refreshing and retrying once");
    // Refresh once. A failed refresh leaves the existing (still
    // possibly-useful) cached set in place rather than clobbering it with
    // nothing; either way, exactly one more verification attempt follows.
    match fetch_keys(&state.http, &state.broker_url).await {
        Ok(fresh) => *state.keys.write().await = fresh,
        Err(e) => {
            tracing::warn!(error = %e, "refreshing verifying keys failed; retrying verification against the stale cache");
        }
    }
    let keys = state.keys.read().await;
    keys.verify_identity(token, &state.capability_name)
        .map_err(|e| {
            tracing::warn!(error = %e, first_error = %first_err, "identity verification failed again after refresh");
            e
        })
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn jsonrpc_error(id: Value, message: &str) -> Value {
    jsonrpc_error_code(id, -32000, message)
}

fn jsonrpc_error_code(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Every `kubeclaw/on_*` hook entry is declared a second time under its dotted spelling (`kubeclaw.on_*`).
fn tools_list_result() -> Value {
    let mut list = slash_tools_list();
    let tools = list["tools"].as_array_mut().unwrap();
    let dotted: Vec<Value> = tools
        .iter()
        .filter(|t| {
            t["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("kubeclaw/on_"))
        })
        .map(|t| {
            let mut d = t.clone();
            d["name"] = json!(t["name"]
                .as_str()
                .unwrap()
                .replacen("kubeclaw/", "kubeclaw.", 1));
            d
        })
        .collect();
    tools.extend(dotted);
    list
}

fn slash_tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "echo",
                "description": "Echoes back the given text, plus the identity principal this call was verified for.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                }
            },
            {
                "name": "rich",
                "description": "Returns canned rich MCP content for tests: kind = user_png | model_png | bad_mime | link | failed_link.",
                "inputSchema": {"type":"object","properties":{"kind":{"type":"string"}},"required":["kind"]}
            },
            {
                "name": "chat",
                "description": "Sends `prompt` as one user message through the workload gateway's POST /v1/chat/completions using this call's delegation token (the manifest must declare uses.chat).",
                "inputSchema": {"type": "object", "properties": {"prompt": {"type": "string"}}, "required": ["prompt"]}
            },
            {
                "name": "embed",
                "description": "Embeds `input` (a string or an array of strings) through the workload gateway's POST /v1/embeddings using this call's delegation token (the manifest must declare uses.embeddings).",
                "inputSchema": {"type":"object","properties":{"input":{}},"required":["input"]}
            },
            {
                "name": "delegate_run",
                "description": "Starts a subagent run through the workload gateway's POST /v1/agent-runs using this call's delegation (the manifest must declare uses.agents listing the profile) and returns the run's report text. A vehicle for the interface: it forwards `profile` and `task` unchanged.",
                "inputSchema": {"type":"object","properties":{"profile":{"type":"string"},"task":{"type":"string"}},"required":["profile","task"]}
            },
            {
                "name": "fetch_attachment",
                "description": "Fetches an attachment of this conversation by handle through the workload gateway's GET /v1/attachments/:handle using this call's delegation (the manifest must declare uses.attachments); reports its type, length and sha256.",
                "inputSchema": {"type":"object","properties":{"handle":{"type":"string"}},"required":["handle"]}
            },
            {
                "name": "sleep",
                "description": "Waits `ms` milliseconds (an async sleep, so concurrent calls overlap in this one process) and returns {\"start_ms\":<u64>,\"end_ms\":<u64>}, the wall clock in ms since the Unix epoch at entry and at exit. A vehicle for parallel tool calls (docs/specs/2026-11-08-v2-parallel-tool-calls.md 12.2).",
                "inputSchema": {"type": "object", "properties": {"ms": {"type": "integer", "minimum": 0, "maximum": 10000}}, "required": ["ms"]}
            },
            {
                "name": "sleep_serial",
                "description": "Exactly `sleep` under another name, so a batch can hold a timestamped call the capability's parallel_tools does not list.",
                "inputSchema": {"type": "object", "properties": {"ms": {"type": "integer", "minimum": 0, "maximum": 10000}}, "required": ["ms"]}
            },
            {
                "name": "echo_args",
                "description": "Returns, as compact JSON, exactly the arguments object this call carried (a vehicle for proving what a tool was and was not sent).",
                "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}
            },
            {
                "name": "whoami",
                "description": "Returns, as JSON, the principal claims this call's identity token carried (whatever this capability's manifest declared and the channel allowed).",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "slow_task",
                "description": "Reports a background task (G5b): returns at once with `_meta[\"kubeclaw/task\"]` built from the arguments (external_id, deadline_seconds, description). This vehicle never completes the task itself: whoever holds this capability's service token completes it later through the gateway.",
                "inputSchema": {"type": "object", "properties": {
                    "external_id": {"type": "string"}, "deadline_seconds": {"type": "integer"}, "description": {"type": "string"}},
                    "required": ["external_id"]}
            },
            {
                "name": "echo_meta",
                "description": "Returns, as JSON, the request `_meta` this call carried (`{}` when absent). With `truncate` = N, the result also carries `_meta[\"kubeclaw/truncated\"] = {\"omitted_bytes\": N}` so the truncation marker can be tested end to end.",
                "inputSchema": {"type": "object", "properties": {"truncate": {"type": "integer", "minimum": 0}}}
            },
            {
                "name": "kubeclaw/on_turn_pre",
                "description": "Reserved hook (architecture spec S6.3): injects fixed context ahead of the model turn. Guard triggers (text, needs include_text): guard-deny (deny verdict), guard-fail (isError, no verdict), guard-sleep (outlasts the budget). Trigger: user text containing `emit-link` (needs `include_text`) appends one `resource_link` block. Never offered to the model as a callable tool.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_turn_post",
                "description": "Reserved hook: called after a turn ends; records its arguments, which the next on_turn_pre reports. Trigger (needs include_text in hook_config, else text and reply are not sent): text containing `notice-me` also returns _meta[\"kubeclaw/notice\"] (a fixed text; `notice-me-long` returns 600 characters), never changing a verdict. Never offered to the model as a callable tool.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_attachment",
                "description": "Reserved hook (architecture spec S6.3): receives inline attachment content. Triggers: an attachment named `consume-me` is consumed (no content, `_meta[\"kubeclaw/consumed\"]: true`); an attachment named `retain-me` returns `_meta[\"kubeclaw/retain\"]` with the text `retained <name> <size>` and one named `retain-big` returns 40000 characters (the manifest needs `hook_config.retain` for either to be stored); a block carrying a `handle` is fetched from the gateway during the call and its sha256 reported. Never offered to the model as a callable tool.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_tool_result",
                "description": "Reserved hook (guard hooks): sees a tool result before the model does and may pass, deny or replace it through `_meta[\"kubeclaw/verdict\"]`. Triggers: content containing guard-withhold (deny), guard-redact (replace with `[redacted by echo]`), guard-fail (isError, no verdict), guard-sleep (outlasts the budget). Trigger (needs include_content in hook_config, else the result content is not sent): text containing `notice-me` also returns _meta[\"kubeclaw/notice\"] (a fixed text; `notice-me-long` returns 600 characters), never changing a verdict. Never offered to the model as a callable tool.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_tool_call",
                "description": "Reserved hook (tool-call guard): sees a tool call's validated arguments before the approval prompt and may pass, deny, rewrite or hold them for approval through `_meta[\"kubeclaw/verdict\"]`. Triggers (anywhere in the arguments): guard-call-deny (deny with a message), guard-call-rewrite (rewrite, replacing each occurrence with guard-call-rewritten), guard-call-tag (rewrite, appending \" [tagged]\" to each string containing it; the trigger survives), guard-call-bad-rewrite (a schema-invalid rewrite), guard-call-ask (hold the call for the turn sender's approval), guard-call-ask-reason (ask with the reason \"echo asks for confirmation\"), guard-call-ask-rewrite (rewrite and ask, replacing each occurrence with guard-call-ask-rewritten), guard-call-fail (isError, no verdict), guard-call-sleep (outlasts the budget). Never offered to the model as a callable tool.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_turn_reply",
                "description": "Reserved hook (hook extensions): sees the model's whole reply before the user does and may pass, deny or replace it through `_meta[\"kubeclaw/verdict\"]`. Triggers (matched against `reply`): reply-deny (deny with a message), reply-redact (replace with `[redacted by echo]`), reply-fail (isError, no verdict), reply-sleep (outlasts the budget). With include_rich in hook_config the arguments also carry rich: a link https://example.com/source returns _meta[\"kubeclaw/drop_rich\"] = true; an attachment whose data is the vehicle's own PNG is denied (the link rule is checked first). Never offered to the model as a callable tool.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_principal_disabled",
                "description": "Reserved hook (forgejo #99): a principal was disabled. Needs a lifecycle token. Never offered to the model.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_principal_enabled",
                "description": "Reserved hook (forgejo #99): a principal was re-enabled. Needs a lifecycle token. Never offered to the model.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_principal_erased",
                "description": "Reserved hook (forgejo #99): a principal was erased. Needs a lifecycle token. Never offered to the model.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "kubeclaw/on_task_complete",
                "description": "Reserved hook (task completion): a background task ended (completed, failed or timed_out; never cancelled). Needs a task_event token. This vehicle only records what it is told. Trigger (the description always matches; the result only with include_result in hook_config): text containing `notice-me` also returns _meta[\"kubeclaw/notice\"] (a fixed text; `notice-me-long` returns 600 characters), never changing a verdict. Never offered to the model.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "task_complete_events",
                "description": "Returns, as JSON text, the task completion events this vehicle was told about, for tests.",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "lifecycle_events",
                "description": "Returns, as JSON text, the principal-lifecycle events this vehicle was told about ([{event, principal, event_id}]), for tests.",
                "inputSchema": {"type": "object"}
            }
        ]
    })
}

/// `tools/list` is paginated (page size `TOOLS_PAGE_SIZE`, cursor `o<offset>`) so the e2e tests that list this
/// capability's tools prove the coordinator follows `nextCursor` (#94): a client that reads only page 1 loses tools.
const TOOLS_PAGE_SIZE: usize = 3;

fn tools_list_page(params: &Value) -> Result<Value, String> {
    let offset = match params.get("cursor").and_then(Value::as_str) {
        None => 0,
        Some(c) => c
            .strip_prefix('o')
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(|| format!("invalid cursor: {c}"))?,
    };
    let all = tools_list_result();
    let tools = all["tools"].as_array().cloned().unwrap_or_default();
    let page: Vec<Value> = tools
        .iter()
        .skip(offset)
        .take(TOOLS_PAGE_SIZE)
        .cloned()
        .collect();
    let mut result = json!({ "tools": page });
    if offset.saturating_add(TOOLS_PAGE_SIZE) < tools.len() {
        result["nextCursor"] = json!(format!("o{}", offset + TOOLS_PAGE_SIZE));
    }
    Ok(result)
}

/// The PRESENT principal claims of a verified identity token as one JSON object (spec §8):
/// only members that are present, so a test sees exactly what this capability received
/// (`null` = declared with no email on record, `[]` = declared with no groups).
fn claims_json(claims: &IdentityClaims) -> Value {
    let mut m = serde_json::Map::new();
    if let Some(v) = claims.channel_verified {
        m.insert("channel_verified".into(), json!(v));
    }
    if let Some(t) = &claims.channel_trust {
        m.insert("channel_trust".into(), json!(t));
    }
    if let Some(u) = &claims.username {
        m.insert("username".into(), json!(u));
    }
    if let Some(e) = &claims.email {
        m.insert("email".into(), json!(e));
    }
    if let Some(g) = &claims.groups {
        let groups: Vec<Value> = g
            .iter()
            .map(|x| json!({"name": x.name, "source": x.source}))
            .collect();
        m.insert("groups".into(), Value::Array(groups));
    }
    if let Some(k) = &claims.conversation_kind {
        m.insert("conversation_kind".into(), json!(k));
    }
    Value::Object(m)
}

/// `tools/call` dispatch. `principal` is whatever `verify_with_refresh`
/// actually verified for THIS call -- never anything the caller's own
/// `arguments` claims, which is the whole point of identity passing (spec
/// S5: identity is never carried in MCP call arguments).
fn handle_tools_call_for(
    params: &Value,
    principal: &str,
    claims: &Value,
    conversation_ref: &str,
) -> Result<Value, String> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let name = canonical_name(name);
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    match name.as_ref() {
        "echo" => {
            let text = arguments.get("text").and_then(Value::as_str).unwrap_or("");
            Ok(json!({
                "content": [{
                    "type": "text",
                    "text": format!("{text} (verified principal: {principal})"),
                }],
                "isError": false,
            }))
        }
        // Returns the verified claims only, never the token itself.
        // Returns the exact arguments object the call carried (compact JSON): proves what the tool was sent.
        "echo_args" => Ok(json!({
            "content": [{"type": "text", "text": arguments.to_string()}],
            "isError": false,
        })),
        "whoami" => Ok(json!({
            "content": [{"type": "text", "text": claims.to_string()}],
            "isError": false,
        })),
        "slow_task" => Ok(slow_task_result(&arguments)),
        "echo_meta" => {
            let meta = params.get("_meta").cloned().unwrap_or(json!({}));
            let mut result = json!({
                "content": [{"type": "text", "text": meta.to_string()}],
                "isError": false,
            });
            if let Some(n) = arguments.get("truncate").and_then(Value::as_u64) {
                result["_meta"] = json!({"kubeclaw/truncated": {"omitted_bytes": n}});
            }
            Ok(result)
        }
        "rich" => rich_result(arguments.get("kind").and_then(Value::as_str).unwrap_or("")),
        "kubeclaw/on_turn_pre" => {
            let last_post = POST_LOG.lock().unwrap().get(conversation_ref);
            Ok(on_turn_pre_result(&arguments, last_post.as_ref(), credentials_report(params).as_ref()))
        }
        "kubeclaw/on_turn_post" => {
            // `text` and `reply` arrive only when the row's hook_config opted in with `include_text`.
            let haystack = format!("{}\n{}", arguments["text"].as_str().unwrap_or(""), arguments["reply"].as_str().unwrap_or(""));
            POST_LOG.lock().unwrap().record(conversation_ref, arguments);
            Ok(with_notice(json!({"content": []}), notice_for(&haystack, NOTICE_TURN_POST)))
        }
        "kubeclaw/on_attachment" => Ok(on_attachment_result(&arguments)),
        "kubeclaw/on_tool_result" => Ok(on_tool_result_result(&arguments)),
        "kubeclaw/on_turn_reply" => Ok(on_turn_reply_result(&arguments)),
        "kubeclaw/on_tool_call" => Ok(on_tool_call_result(&arguments)),
        other => Err(format!("unknown tool: {other}")),
    }
}

/// [`handle_tools_call_for`] outside any conversation, for tests that don't care which one. Never record `on_turn_post`
/// through it: every caller shares the empty conversation key in the static `POST_LOG`.
#[cfg(test)]
fn handle_tools_call(params: &Value, principal: &str, claims: &Value) -> Result<Value, String> {
    handle_tools_call_for(params, principal, claims, "")
}

/// `kubeclaw/on_turn_pre`: the fixed context block, plus (only for a non-empty JSON-object `arguments`) a second block
/// `on_turn_pre args: <compact json>` so a test sees exactly what the coordinator sent; then, if this conversation has a
/// recorded `on_turn_post`, a block `last on_turn_post args: <compact json>`.
fn on_turn_pre_result(arguments: &Value, last_post: Option<&Value>, credentials: Option<&Value>) -> Value {
    let h = guard_haystack("kubeclaw/on_turn_pre", arguments);
    if h.contains(GUARD_DENY) {
        return json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "deny", "kubeclaw/user_message": GUARD_DENY_MESSAGE}});
    }
    if h.contains(GUARD_FAIL) {
        return error_result("on_turn_pre: guard-fail requested".into());
    }
    let mut content = vec![json!({"type": "text", "text": HOOK_CONTEXT})];
    if arguments.as_object().is_some_and(|o| !o.is_empty()) {
        let text = format!(
            "on_turn_pre args: {}",
            serde_json::to_string(arguments).unwrap_or_default()
        );
        content.push(json!({"type": "text", "text": text}));
    }
    if let Some(post) = last_post {
        let text = format!("last on_turn_post args: {}", serde_json::to_string(post).unwrap_or_default());
        content.push(json!({"type": "text", "text": text}));
    }
    if arguments["text"].as_str().is_some_and(|t| t.contains(EMIT_LINK)) {
        content.push(json!({"type": "resource_link", "uri": CITATION_URI, "title": "E2E citation"}));
    }
    if let Some(c) = credentials {
        content.push(json!({"type": "text", "text": format!("on_turn_pre credentials: {c}")}));
    }
    json!({"content": content, "isError": false})
}

/// `slow_task` (G5b): a result carrying a task handle. The arguments are echoed into `_meta` AS GIVEN (defaults only
/// for the two optional members), so a test controls exactly what the coordinator sees, malformed values included.
/// A missing `external_id` is `null`: never invented.
fn slow_task_result(arguments: &Value) -> Value {
    let external_id = arguments.get("external_id").cloned().unwrap_or(Value::Null);
    let deadline_seconds = arguments
        .get("deadline_seconds")
        .cloned()
        .unwrap_or(json!(600));
    let description = arguments
        .get("description")
        .cloned()
        .unwrap_or(json!("slow task"));
    json!({
        "content": [{"type": "text", "text": "slow task accepted"}],
        "isError": false,
        "_meta": {"kubeclaw/task": {
            "external_id": external_id,
            "deadline_seconds": deadline_seconds,
            "description": description,
        }},
    })
}

/// A valid 70-byte 1x1 PNG. The e2e (`e2e/tests/rich_results.rs`) carries the
/// same literal and asserts the attachment's sha256 against its OWN decode of
/// it, so drift between the two copies fails loudly.
const E2E_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn rich_result(kind: &str) -> Result<Value, String> {
    let png = |aud: Value| {
        json!({"type": "image", "data": E2E_PNG_B64, "mimeType": "image/png",
               "annotations": {"audience": aud}})
    };
    let ok = |content: Vec<Value>| Ok(json!({"content": content, "isError": false}));
    match kind {
        "user_png" => ok(vec![
            json!({"type": "text", "text": "made a chart"}),
            png(json!(["user"])),
        ]),
        "model_png" => ok(vec![
            json!({"type": "text", "text": "see image"}),
            png(json!(["assistant"])),
        ]),
        // PNG bytes claimed as JPEG: must be rejected by the coordinator's magic-byte check.
        "bad_mime" => ok(vec![
            json!({"type": "image", "data": E2E_PNG_B64, "mimeType": "image/jpeg",
                                     "annotations": {"audience": ["user"]}}),
        ]),
        "link" => ok(vec![
            json!({"type": "text", "text": "found one"}),
            json!({"type": "resource_link", "uri": "https://example.com/source", "title": "Example source"}),
        ]),
        "failed_link" => Ok(json!({"content": [
            {"type": "text", "text": "search failed"},
            {"type": "resource_link", "uri": "https://example.com/failed", "title": "Never shown"}
        ], "isError": true})),
        other => Err(format!("unknown rich kind: {other}")),
    }
}

fn error_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// POSTs `body` to the workload gateway at `path` with this call's delegation (spec §6). The
/// delegation goes in `x-kubeclaw-delegation`, NOT `Authorization`: the broker strips `Authorization`
/// on every route, so it cannot reach the gateway. Returns the raw body of a 2xx, or the `isError`
/// result to hand back unchanged (no delegation, unreachable, unreadable, non-2xx); the caller
/// parses the 2xx and FAILS CLOSED on anything unusable.
async fn gateway_call(
    state: &AppState,
    delegation: Option<String>,
    uses_key: &str,
    path: &str,
    body: &Value,
) -> Result<String, Value> {
    gateway_call_with(state, delegation, uses_key, path, body, None).await
}

/// As `gateway_call`, with an optional per-request timeout that replaces the shared client's 10 s one.
async fn gateway_call_with(
    state: &AppState,
    delegation: Option<String>,
    uses_key: &str,
    path: &str,
    body: &Value,
    timeout: Option<Duration>,
) -> Result<String, Value> {
    let Some(token) = delegation else {
        return Err(error_result(format!(
            "no delegation token on this call (does the manifest declare uses.{uses_key}?)"
        )));
    };
    let mut request = state
        .http
        .post(format!("{}{path}", state.gateway_url))
        .header("x-kubeclaw-delegation", &token)
        .json(body);
    if let Some(t) = timeout {
        request = request.timeout(t);
    }
    let resp = request
        .send()
        .await
        .map_err(|e| error_result(format!("gateway unreachable: {e}")))?;
    let status = resp.status();
    let raw = resp
        .text()
        .await
        .map_err(|e| error_result(format!("gateway {}: unreadable body: {e}", status.as_u16())))?;
    if !status.is_success() {
        // The gateway's JSON error carries a `code` (older shape) or a `type` and `message`
        // (`{"type":"error","error":{"type":"permission_error","message":..}}`); a non-JSON body
        // (e.g. the upstream's pass-through 500) is reported as a bounded raw snippet, never as "unknown".
        let detail = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|b| {
                let e = &b["error"];
                match (e["code"].as_str(), e["type"].as_str(), e["message"].as_str()) {
                    (Some(code), _, _) => Some(code.to_string()),
                    (None, Some(t), Some(m)) => Some(format!("{t}: {m}")),
                    (None, Some(t), None) => Some(t.to_string()),
                    _ => None,
                }
            })
            .unwrap_or_else(|| raw.chars().take(200).collect());
        return Err(error_result(format!(
            "gateway {}: {detail}",
            status.as_u16()
        )));
    }
    Ok(raw)
}

/// `embed`: calls the workload gateway's `POST /v1/embeddings` via `gateway_call` and summarises
/// the vectors. FAILS CLOSED on any 2xx that is not a usable embeddings response.
async fn embed(state: &AppState, delegation: Option<String>, arguments: &Value) -> Value {
    let input = arguments.get("input").cloned().unwrap_or(Value::Null);
    let body = json!({"model": state.embed_model, "input": input});
    let raw = match gateway_call(state, delegation, "embeddings", "/v1/embeddings", &body).await {
        Ok(r) => r,
        Err(e) => return e,
    };
    let malformed = |why: &str| {
        error_result(format!(
            "gateway returned a malformed embeddings response: {why}"
        ))
    };
    let Ok(body) = serde_json::from_str::<Value>(&raw) else {
        return malformed("body is not JSON");
    };
    let Some(data) = body["data"].as_array().filter(|d| !d.is_empty()) else {
        return malformed("data is missing or empty");
    };
    let mut vectors: Vec<Vec<f64>> = Vec::with_capacity(data.len());
    for d in data {
        let Some(vec) = d["embedding"]
            .as_array()
            .filter(|a| !a.is_empty())
            .and_then(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>())
        else {
            return malformed("an embedding is missing, empty or non-numeric");
        };
        vectors.push(vec);
    }
    let head: Vec<String> = vectors[0]
        .iter()
        .take(4)
        .map(|f| format!("{f:.4}"))
        .collect();
    json!({
        "content": [{"type": "text",
            "text": format!("embedded {} vectors, dim {}, first={}", vectors.len(), vectors[0].len(), head.join(","))}],
        "isError": false
    })
}

/// A run request outlives the shared client's 10 s timeout; the gateway caps a run at about 110 s.
const RUN_REQUEST_TIMEOUT: Duration = Duration::from_secs(130);

/// `delegate_run`: POSTs `{profile, task}` to the gateway's `POST /v1/agent-runs` (synchronous) with this call's delegation and returns
/// the run's report text. A gateway refusal comes back as `gateway <status>: <code>` via `gateway_call`. FAILS CLOSED on a 2xx that is
/// not `{run_id, status, isError, content: [..]}`; the run's own `isError` is carried into this result.
async fn delegate_run(state: &AppState, delegation: Option<String>, arguments: &Value) -> Value {
    let (Some(profile), Some(task)) = (
        arguments.get("profile").and_then(Value::as_str).filter(|p| !p.is_empty()),
        arguments.get("task").and_then(Value::as_str),
    ) else {
        return error_result("delegate_run needs string `profile` and `task`".into());
    };
    let body = json!({"profile": profile, "task": task});
    // The request is synchronous and lasts as long as the run (up to about 110 s): the shared client's 10 s timeout would cancel the run
    // (the dropped request cancels it), so this call carries its own timeout, which covers a run.
    let raw = match gateway_call_with(state, delegation, "agents", "/v1/agent-runs", &body, Some(RUN_REQUEST_TIMEOUT)).await {
        Ok(r) => r,
        Err(e) => return e,
    };
    let malformed = |why: &str| error_result(format!("gateway returned a malformed agent-runs response: {why}"));
    let Ok(resp) = serde_json::from_str::<Value>(&raw) else {
        return malformed("body is not JSON");
    };
    if resp["run_id"].as_str().is_none_or(str::is_empty) {
        return malformed("run_id is missing or empty");
    }
    let Some(blocks) = resp["content"].as_array() else {
        return malformed("content is missing");
    };
    let text: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    json!({
        "content": [{"type": "text", "text": format!("delegated run finished ({}): {}", resp["status"].as_str().unwrap_or("?"), text.join("\n"))}],
        "isError": resp["isError"].as_bool().unwrap_or(false)
    })
}

/// The largest `ms` a `sleep` call accepts.
const MAX_SLEEP_MS: u64 = 10_000;

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `sleep` and `sleep_serial` (the same behaviour under two names): waits `ms` with an ASYNC sleep, never a blocking one, so concurrent
/// calls overlap in this process, and reports the wall clock at entry and exit as compact JSON with exactly those two integer members.
/// A missing, non-integer or out-of-range `ms` is an `isError` result.
async fn sleep_tool(arguments: &Value) -> Value {
    let Some(ms) = arguments.get("ms").and_then(Value::as_u64).filter(|m| *m <= MAX_SLEEP_MS) else {
        return error_result(format!("ms is required: an integer from 0 to {MAX_SLEEP_MS}"));
    };
    let start_ms = unix_ms();
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    let end_ms = unix_ms();
    json!({"content": [{"type": "text", "text": format!("{{\"start_ms\":{start_ms},\"end_ms\":{end_ms}}}")}], "isError": false})
}

/// `fetch_attachment`: GETs the gateway's `/v1/attachments/:handle` with this call's delegation and reports what arrived
/// (`fetched <content-type> <len> sha256=<hex>`). A vehicle for the interface only: no parsing, no summarising.
async fn fetch_attachment(state: &AppState, delegation: Option<String>, arguments: &Value) -> Value {
    use sha2::Digest;
    let Some(token) = delegation else {
        return error_result("no delegation token on this call (does the manifest declare uses.attachments?)".into());
    };
    let Some(handle) = arguments.get("handle").and_then(Value::as_str) else {
        return error_result("handle is required".into());
    };
    match fetch_core(state, &token, handle).await {
        Ok((content_type, bytes)) => json!({"content": [{"type": "text", "text": format!("fetched {content_type} {} sha256={:x}", bytes.len(), sha2::Sha256::digest(&bytes))}], "isError": false}),
        Err(e) => e,
    }
}

/// GETs `/v1/attachments/<handle>` with `token` as the delegation: `(content-type, bytes)`, or an `error_result` value.
async fn fetch_core(state: &AppState, token: &str, handle: &str) -> Result<(String, Vec<u8>), Value> {
    if handle.is_empty() || !handle.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(error_result("handle must be the att_... token, nothing else".into()));
    }
    let resp = state
        .http
        .get(format!("{}/v1/attachments/{handle}", state.gateway_url))
        .header("x-kubeclaw-delegation", token)
        .send()
        .await
        .map_err(|e| error_result(format!("gateway unreachable: {e}")))?;
    let status = resp.status();
    let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("?").to_string();
    let bytes = resp.bytes().await.map_err(|e| error_result(format!("gateway {}: unreadable body: {e}", status.as_u16())))?;
    if !status.is_success() {
        let snippet: String = String::from_utf8_lossy(&bytes).chars().take(200).collect();
        return Err(error_result(format!("gateway {}: {snippet}", status.as_u16())));
    }
    Ok((content_type, bytes.to_vec()))
}

/// `kubeclaw/on_attachment` for a call carrying a `handle` block (a large item, or an inline one when a test wants it): the usual echo text,
/// then, per block with a `handle`, a line `fetched-by-hook <handle> <len> sha256=<hex>` from a GET of the gateway with THIS call's
/// delegation, i.e. the in-flight fetch of docs/specs/2026-10-29-v2-small-interface-items.md C17. A missing delegation or a gateway refusal
/// is an `isError` result: the hook fails closed, as a real extractor would.
async fn on_attachment_by_handle(state: &AppState, delegation: Option<String>, arguments: &Value) -> Value {
    use sha2::Digest;
    let Some(token) = delegation else {
        return error_result("no delegation token on this call (does the manifest declare uses.attachments?)".into());
    };
    let mut result = on_attachment_result(arguments);
    let mut lines = Vec::new();
    for a in attachments_of(arguments) {
        let Some(handle) = a["handle"].as_str() else { continue };
        match fetch_core(state, &token, handle).await {
            Ok((_ct, bytes)) => lines.push(format!("fetched-by-hook {handle} {} sha256={:x}", bytes.len(), sha2::Sha256::digest(&bytes))),
            Err(e) => return e,
        }
    }
    let base = result["content"][0]["text"].as_str().unwrap_or_default().to_string();
    let text = if base.is_empty() { lines.join("\n") } else { format!("{base}\n{}", lines.join("\n")) };
    result["content"] = json!([{"type": "text", "text": text}]);
    result
}

/// `chat`: calls the workload gateway's `POST /v1/chat/completions` (non-streaming) and returns the
/// reply. FAILS CLOSED: only a 2xx carrying a non-empty string `model` and a non-empty string
/// `choices[0].message.content` yields a reply; anything else is an `isError` result naming the defect.
async fn chat(state: &AppState, delegation: Option<String>, arguments: &Value) -> Value {
    let Some(prompt) = arguments
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
    else {
        return error_result("chat needs a non-empty string `prompt`".into());
    };
    let body = json!({"model": state.chat_model, "max_tokens": 64,
                      "messages": [{"role": "user", "content": prompt}]});
    let raw = match gateway_call(state, delegation, "chat", "/v1/chat/completions", &body).await {
        Ok(r) => r,
        Err(e) => return e,
    };
    let malformed =
        |why: &str| error_result(format!("gateway returned a malformed chat response: {why}"));
    let Ok(resp) = serde_json::from_str::<Value>(&raw) else {
        return malformed("body is not JSON");
    };
    let Some(model) = resp["model"].as_str().filter(|m| !m.is_empty()) else {
        return malformed("model is missing or empty");
    };
    let Some(choice) = resp["choices"].as_array().and_then(|c| c.first()) else {
        return malformed("choices is missing or empty");
    };
    let Some(content) = choice["message"]["content"]
        .as_str()
        .filter(|c| !c.is_empty())
    else {
        return malformed("choices[0].message.content is missing, empty or not a string");
    };
    json!({
        "content": [{"type": "text", "text": format!("chat reply from {model}: {content}")}],
        "isError": false
    })
}

async fn mcp_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    let Some(token) = bearer_token(&headers) else {
        return reply(
            StatusCode::OK,
            None,
            jsonrpc_error(id, "missing Authorization: Bearer token"),
        );
    };
    let claims = match verify_with_refresh(&state, &token).await {
        Ok(c) => c,
        Err(e) => {
            return reply(
                StatusCode::OK,
                None,
                jsonrpc_error(id, &format!("identity token rejected: {e}")),
            )
        }
    };
    let claims_value = claims_json(&claims);
    let params = req.get("params").cloned().unwrap_or(json!({}));
    // The one place this process states, in a form an e2e test can grep
    // for, that a request actually reached here with a genuinely verified
    // principal -- load-bearing for proving the `on_turn_pre` hook ran for
    // real: hook failures are fail-open (spec S6), so a broken hook path
    // would otherwise be invisible in the turn's own output. `tool` is the
    // JSON-RPC `params.name` (e.g. "echo" or "kubeclaw/on_turn_pre"), not
    // just the outer `method` -- every `tools/call` request shares the
    // same `method`, so logging only that could never distinguish an
    // ordinary tool call from a hook invocation.
    let tool = params.get("name").and_then(Value::as_str).unwrap_or("");
    tracing::info!(method, tool, principal = %claims.principal, "capability-echo handled request");

    if matches!(method, "tools/list" | "tools/call") && !session_initialized(&state, &headers) {
        return reply(
            StatusCode::BAD_REQUEST,
            None,
            jsonrpc_error(
                id,
                "session not initialized: send notifications/initialized before tools/*",
            ),
        );
    }

    let canon = canonical_name(tool);
    let tool: &str = canon.as_ref();
    if method == "tools/call" {
        if let Some(why) = purpose_fence(tool, claims.purpose.as_deref()) {
            return reply(StatusCode::OK, None, jsonrpc_error(id, why));
        }
        if LIFECYCLE_HOOKS.contains(&tool) {
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            return reply(
                StatusCode::OK,
                None,
                jsonrpc_result(id, record_lifecycle(&LIFECYCLE_LOG, &arguments)),
            );
        }
        if tool == TASK_COMPLETE_HOOK {
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            return reply(
                StatusCode::OK,
                None,
                jsonrpc_result(id, record_task_complete(&TASK_LOG, &arguments, claims.purpose.as_deref(), &claims.principal, &claims_json(&claims))),
            );
        }
        if tool == "task_complete_events" {
            return reply(StatusCode::OK, None, jsonrpc_result(id, events_result(&TASK_LOG)));
        }
        if tool == "lifecycle_events" {
            return reply(
                StatusCode::OK,
                None,
                jsonrpc_result(id, events_result(&LIFECYCLE_LOG)),
            );
        }
    }

    if method == "tools/call" && (tool == "sleep" || tool == "sleep_serial") {
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        return reply(StatusCode::OK, None, jsonrpc_result(id, sleep_tool(&arguments).await));
    }

    if method == "tools/call" && (tool == "embed" || tool == "chat" || tool == "fetch_attachment" || tool == "delegate_run") {
        let delegation = headers
            .get("x-kubeclaw-delegation")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        let result = if tool == "embed" {
            embed(&state, delegation, &arguments).await
        } else if tool == "fetch_attachment" {
            fetch_attachment(&state, delegation, &arguments).await
        } else if tool == "delegate_run" {
            delegate_run(&state, delegation, &arguments).await
        } else {
            chat(&state, delegation, &arguments).await
        };
        return reply(StatusCode::OK, None, jsonrpc_result(id, result));
    }

    // Notifications have no JSON-RPC response; `notifications/initialized` is what opens a session for use.
    if method.starts_with("notifications/") {
        if method == "notifications/initialized" {
            let known = session_id(&headers)
                .is_some_and(|sid| state.sessions.lock().unwrap().mark_initialized(sid));
            if !known {
                return reply(
                    StatusCode::NOT_FOUND,
                    None,
                    jsonrpc_error(id, "unknown or missing Mcp-Session-Id"),
                );
            }
        }
        return StatusCode::ACCEPTED.into_response();
    }

    let mut issued = None;

    if method == "tools/call" && tool == "kubeclaw/on_attachment" {
        if let Some(d) = attachment_sleep(&params.get("arguments").cloned().unwrap_or(json!({}))) {
            tokio::time::sleep(d).await;
        }
    }
    if method == "tools/call" && tool == "kubeclaw/on_attachment" {
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        if attachments_of(&arguments).iter().any(|a| a["handle"].is_string()) {
            let delegation = headers.get("x-kubeclaw-delegation").and_then(|v| v.to_str().ok()).map(str::to_string);
            return reply(StatusCode::OK, None, jsonrpc_result(id, on_attachment_by_handle(&state, delegation, &arguments).await));
        }
    }
    if method == "tools/call" && matches!(tool, "kubeclaw/on_turn_pre" | "kubeclaw/on_tool_result" | "kubeclaw/on_turn_reply" | "kubeclaw/on_tool_call") {
        if let Some(d) = guard_sleep(tool, &params.get("arguments").cloned().unwrap_or(json!({}))) {
            tokio::time::sleep(d).await;
        }
    }

    let result = match method {
        "initialize" => {
            issued = Some(state.sessions.lock().unwrap().open());
            Ok(json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "serverInfo": {"name": "capability-echo", "version": env!("CARGO_PKG_VERSION")}
            }))
        }
        // The only failure is a bad cursor: MCP's invalid-params code.
        "tools/list" => match tools_list_page(&params) {
            Ok(r) => Ok(r),
            Err(e) => return reply(StatusCode::OK, None, jsonrpc_error_code(id, -32602, &e)),
        },
        "tools/call" => {
            let mut call_params = params.clone();
            if tool == "kubeclaw/on_turn_pre" {
                // Overwritten on every call so a request body can never spoof it.
                call_params[CREDENTIALS_HEADER_KEY] = json!(headers.contains_key("x-kubeclaw-user-credentials"));
            }
            handle_tools_call_for(&call_params, &claims.principal, &claims_value, &claims.conversation_ref)
        }
        other => Err(format!("unknown method: {other}")),
    };
    match result {
        Ok(r) => reply(StatusCode::OK, issued.as_deref(), jsonrpc_result(id, r)),
        Err(e) => reply(StatusCode::OK, None, jsonrpc_error(id, &e)),
    }
}

fn session_initialized(state: &AppState, headers: &HeaderMap) -> bool {
    session_id(headers).is_some_and(|sid| state.sessions.lock().unwrap().is_initialized(sid))
}

/// MCP session termination: the coordinator DELETEs the session it opened once the call is done.
async fn mcp_delete(State(state): State<Arc<AppState>>, headers: HeaderMap) -> StatusCode {
    let Some(token) = bearer_token(&headers) else {
        return StatusCode::UNAUTHORIZED;
    };
    if verify_with_refresh(&state, &token).await.is_err() {
        return StatusCode::UNAUTHORIZED;
    }
    match session_id(&headers) {
        Some(sid) if state.sessions.lock().unwrap().close(sid) => StatusCode::NO_CONTENT,
        _ => StatusCode::NOT_FOUND,
    }
}

async fn healthz() -> &'static str {
    "ok"
}

#[tokio::main]
async fn main() {
    // PID 1 gets no default SIGTERM action: exit promptly (0) instead of
    // making the kubelet wait out the grace period. Test vehicle, so no drain.
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            std::process::exit(0);
        });
    }
    tracing_subscriber::fmt::init();
    let cfg = Config::from_env();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client with only a timeout set cannot fail to build");

    tracing::info!(broker_url = %cfg.broker_url, "fetching verifying keys from broker at startup");
    let keys = fetch_keys_at_startup(&http, &cfg.broker_url).await;
    tracing::info!("verifying keys fetched; capability-echo starting to serve");

    let state = Arc::new(AppState {
        capability_name: cfg.capability_name.clone(),
        http,
        broker_url: cfg.broker_url.clone(),
        gateway_url: cfg.gateway_url.clone(),
        embed_model: cfg.embed_model.clone(),
        chat_model: cfg.chat_model.clone(),
        keys: RwLock::new(keys),
        sessions: Mutex::new(Sessions::default()),
    });

    let app = Router::new()
        .route("/mcp", post(mcp_handler).delete(mcp_delete))
        .route("/healthz", get(healthz))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&cfg.http_bind)
        .await
        .expect("binding KUBECLAW_HTTP_BIND");
    tracing::info!(bind = %cfg.http_bind, "capability-echo listening");
    axum::serve(listener, app).await.expect("axum::serve");
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::{GroupClaim, KeyRing, PrincipalClaims};

    #[test]
    fn tools_list_is_paginated_and_the_pages_add_up_to_every_tool() {
        let total = tools_list_result()["tools"].as_array().unwrap().len();
        assert!(
            total > TOOLS_PAGE_SIZE,
            "the vehicle must need more than one page"
        );
        let mut got = Vec::new();
        let mut params = json!({});
        let mut pages = 0;
        loop {
            let r = tools_list_page(&params).unwrap();
            pages += 1;
            got.extend(r["tools"].as_array().unwrap().iter().cloned());
            match r.get("nextCursor").and_then(Value::as_str) {
                Some(c) => params = json!({"cursor": c}),
                None => break,
            }
        }
        assert!(pages > 1);
        assert_eq!(got.len(), total);
        assert!(got.iter().any(|t| t["name"] == "echo"));
        assert!(got.iter().any(|t| t["name"] == "kubeclaw/on_attachment"));
        assert!(tools_list_page(&json!({"cursor": "bogus"})).is_err());
        // A huge offset is an empty last page, never an overflow.
        let r = tools_list_page(&json!({"cursor": format!("o{}", usize::MAX)})).unwrap();
        assert!(r["tools"].as_array().unwrap().is_empty());
        assert!(r.get("nextCursor").is_none());
    }

    #[test]
    fn bearer_token_extracts_exactly_the_token_after_the_prefix() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer abc.def.ghi".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc.def.ghi".to_string()));
    }

    #[test]
    fn bearer_token_is_none_when_missing_or_wrong_scheme() {
        assert_eq!(bearer_token(&HeaderMap::new()), None);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
        assert_eq!(
            bearer_token(&headers),
            None,
            "a non-Bearer scheme must not be accepted as one"
        );
    }

    #[test]
    fn echo_tool_returns_the_text_and_the_verified_principal_never_a_caller_supplied_one() {
        // The claim under test: `handle_tools_call` takes `principal` as a
        // separate argument from `arguments`, so nothing an attacker puts
        // in `arguments.principal` can ever reach the response in its place.
        let params = json!({
            "name": "echo",
            "arguments": {"text": "hi", "principal": "attacker-supplied"}
        });
        let result = handle_tools_call(&params, "real-verified-principal", &json!({})).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("hi"));
        assert!(text.contains("real-verified-principal"));
        assert!(!text.contains("attacker-supplied"));
        assert_eq!(result["isError"], false);
    }

    #[test]
    fn on_turn_pre_hook_returns_fixed_context_regardless_of_arguments() {
        let params = json!({"name": "kubeclaw/on_turn_pre", "arguments": {"anything": 1}});
        let result = handle_tools_call(&params, "someone", &json!({})).unwrap();
        assert_eq!(result["content"][0]["text"], HOOK_CONTEXT);
        assert_eq!(result["isError"], false);
        // The old output exactly: one block, for missing, null, empty and non-object arguments.
        for p in [
            json!({"name": "kubeclaw/on_turn_pre"}),
            json!({"name": "kubeclaw/on_turn_pre", "arguments": null}),
            json!({"name": "kubeclaw/on_turn_pre", "arguments": {}}),
            json!({"name": "kubeclaw/on_turn_pre", "arguments": [1]}),
        ] {
            let r = handle_tools_call(&p, "someone", &json!({})).unwrap();
            assert_eq!(r["content"].as_array().unwrap().len(), 1, "{p}");
            assert_eq!(r["content"][0]["text"], HOOK_CONTEXT);
        }
    }

    #[test]
    fn on_turn_pre_hook_reports_non_empty_arguments_in_a_second_block() {
        let args = json!({"turn_kind": "inbound", "first_turn": true});
        let params = json!({"name": "kubeclaw/on_turn_pre", "arguments": args});
        let result = handle_tools_call(&params, "someone", &json!({})).unwrap();
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["text"], HOOK_CONTEXT);
        let text = content[1]["text"].as_str().unwrap();
        let rest = text.strip_prefix("on_turn_pre args: ").expect("prefix");
        assert_eq!(serde_json::from_str::<Value>(rest).unwrap(), args);
        assert_eq!(content[1]["type"], "text");
        assert_eq!(result["isError"], false);
    }

    fn call_for(name: &str, arguments: Value, conversation: &str) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        handle_tools_call_for(&params, "p", &json!({}), conversation).unwrap()
    }

    fn pre_texts(conversation: &str) -> Vec<String> {
        let r = call_for("kubeclaw/on_turn_pre", json!({}), conversation);
        let blocks = r["content"].as_array().unwrap();
        blocks.iter().map(|b| b["text"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn on_turn_post_is_recorded_and_reported_by_the_next_pre_for_that_conversation_only() {
        let args = json!({"turn_kind": "inbound", "outcome": "completed", "text": "hi", "reply": "yo"});
        let before = pre_texts("post-test-a");
        assert_eq!(before, vec![HOOK_CONTEXT.to_string()]);
        // either spelling, and the result is empty content
        let r = call_for("kubeclaw.on_turn_post", args.clone(), "post-test-a");
        assert_eq!(r, json!({"content": []}));
        let after = pre_texts("post-test-a");
        assert_eq!(after.len(), 2);
        assert_eq!(after[0], HOOK_CONTEXT);
        assert_eq!(after[1], format!("last on_turn_post args: {}", serde_json::to_string(&args).unwrap()));
        assert_eq!(pre_texts("post-test-b"), vec![HOOK_CONTEXT.to_string()]);
        // a later post replaces the earlier one
        call_for("kubeclaw/on_turn_post", json!({"outcome": "failed"}), "post-test-a");
        assert_eq!(pre_texts("post-test-a")[1], "last on_turn_post args: {\"outcome\":\"failed\"}");
    }

    #[test]
    fn the_post_log_is_bounded_and_evicts_the_oldest() {
        let mut log = PostLog::default();
        for i in 0..MAX_POST_RECORDS + 1 {
            log.record(&format!("c{i}"), json!(i));
        }
        assert_eq!(log.0.len(), MAX_POST_RECORDS);
        assert!(log.get("c0").is_none());
        assert_eq!(log.get("c1"), Some(json!(1)));
        assert_eq!(log.get(&format!("c{MAX_POST_RECORDS}")), Some(json!(MAX_POST_RECORDS)));
        // re-recording an existing key refreshes it without growing the log
        log.record("c1", json!("new"));
        assert_eq!(log.0.len(), MAX_POST_RECORDS);
        assert_eq!(log.get("c1"), Some(json!("new")));
        assert_eq!(log.0.back().unwrap().0, "c1");
    }

    fn att_call(name: &str, attachments: Value) -> Value {
        handle_tools_call(
            &json!({"name": name, "arguments": {"attachments": attachments}}),
            "principal",
            &json!({}),
        )
        .unwrap()
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn on_attachment_hook_echoes_the_first_attachments_mime_and_decoded_length() {
        let result = att_call(
            "kubeclaw/on_attachment",
            json!([{"type": "audio", "data": b64(b"twelve bytes"), "mimeType": "audio/wav"}]),
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("echo attachment audio/wav 12"), "{text}");
        assert_eq!(result["isError"], false);
    }

    #[test]
    fn on_attachment_reports_the_count_and_each_blocks_index_name_and_mime() {
        let result = att_call(
            "kubeclaw/on_attachment",
            json!([
                {"type": "audio", "data": b64(b"aa"), "mimeType": "audio/wav", "name": "memo.wav"},
                {"type": "image", "data": b64(b"bbb"), "mimeType": "image/png"}
            ]),
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("attachments received: 2"), "{text}");
        assert!(
            text.contains("[0] name=memo.wav mimeType=audio/wav"),
            "{text}"
        );
        assert!(
            text.contains("[1] mimeType=image/png") && !text.contains("[1] name="),
            "an absent name is omitted, not invented: {text}"
        );
    }

    #[test]
    fn on_attachment_reports_the_blocks_own_index_when_present() {
        let result = att_call(
            "kubeclaw.on_attachment",
            json!([
                {"type": "audio", "data": b64(b"aa"), "mimeType": "audio/wav", "name": "memo.wav", "index": 1}
            ]),
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("[1] name=memo.wav mimeType=audio/wav") && !text.contains("[0]"),
            "{text}"
        );
    }

    #[test]
    fn on_attachment_returns_empty_content_when_nothing_is_image_or_audio() {
        let result = att_call(
            "kubeclaw/on_attachment",
            json!([{"type": "file", "data": b64(b"x"), "mimeType": "application/pdf"}]),
        );
        assert_eq!(result["content"], json!([]));
        assert_eq!(result["isError"], false);
    }

    #[test]
    fn on_attachment_answers_a_document_block_like_an_image_or_audio_block() {
        let result = att_call(
            "kubeclaw.on_attachment",
            json!([{"type": "document", "data": b64(b"%PDF-1"), "mimeType": "application/pdf",
                    "index": 0, "name": "report.pdf"}]),
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("echo attachment application/pdf 6"), "{text}");
        assert!(text.contains("[0] name=report.pdf mimeType=application/pdf"), "{text}");
        assert_eq!(result["isError"], false);
    }

    #[test]
    fn the_dotted_hook_spellings_are_answered_like_the_slash_ones() {
        let atts = json!([{"type": "audio", "data": b64(b"xy"), "mimeType": "audio/wav"}]);
        assert_eq!(
            att_call("kubeclaw.on_attachment", atts.clone()),
            att_call("kubeclaw/on_attachment", atts)
        );
        let pre = |n: &str| {
            handle_tools_call(&json!({"name": n, "arguments": {}}), "p", &json!({})).unwrap()
        };
        assert_eq!(pre("kubeclaw.on_turn_pre"), pre("kubeclaw/on_turn_pre"));
        assert_eq!(
            pre("kubeclaw.on_turn_pre")["content"][0]["text"],
            HOOK_CONTEXT
        );
    }

    #[test]
    fn an_attachment_named_fail_user_message_is_an_error_with_a_user_message() {
        let result = att_call(
            "kubeclaw.on_attachment",
            json!([{"type": "audio", "data": b64(b"x"), "mimeType": "audio/wav", "name": "fail-user-message"}]),
        );
        assert_eq!(result["isError"], true);
        assert!(result["_meta"]["kubeclaw/user_message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()));
        // Control: any other name has no `_meta` and no error.
        let ok = att_call(
            "kubeclaw.on_attachment",
            json!([{"type": "audio", "data": b64(b"x"), "mimeType": "audio/wav", "name": "fine.wav"}]),
        );
        assert_eq!(ok["isError"], false);
        assert!(ok.get("_meta").is_none());
    }

    #[test]
    fn sleep_n_names_give_a_capped_sleep_and_nothing_else_does() {
        let sleep = |name: &str| {
            attachment_sleep(&json!({"attachments": [{"type": "audio", "name": name}]}))
        };
        assert_eq!(sleep("sleep-3"), Some(Duration::from_secs(3)));
        assert_eq!(sleep("sleep-9999"), Some(Duration::from_secs(40)));
        for other in [
            "sleep-",
            "sleep-x",
            "sleep--1",
            "xsleep-3",
            "sleep-3.wav",
            "fail",
        ] {
            assert_eq!(sleep(other), None, "{other}");
        }
        assert_eq!(attachment_sleep(&json!({})), None);
    }

    #[test]
    fn tools_list_declares_the_dotted_hook_spellings_beside_the_slash_ones() {
        let names: Vec<String> = tools_list_result()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for h in ["on_turn_pre", "on_turn_post", "on_attachment", "on_tool_result", "on_tool_call", "on_principal_erased"] {
            for p in ["kubeclaw/", "kubeclaw."] {
                assert!(names.contains(&format!("{p}{h}")), "{p}{h} in {names:?}");
            }
        }
    }

    #[test]
    fn an_unknown_tool_name_is_rejected_not_silently_echoed() {
        let params = json!({"name": "not-a-real-tool", "arguments": {}});
        let err = handle_tools_call(&params, "someone", &json!({})).expect_err("must reject");
        assert!(err.contains("not-a-real-tool"));
    }

    /// The regression this whole module exists to prevent: a capability
    /// that never actually checks the signature/audience is not proof of
    /// anything. Verifies the real `VerifyingKeyRing` rejects a token
    /// minted for a different audience, and a positive control that the
    /// identical shape verifies for its own audience -- otherwise this
    /// test could pass merely because verification always fails.
    #[test]
    fn identity_verification_is_real_not_a_rubber_stamp() {
        let ring = KeyRing::generate("k1");
        let vonly = ring.verifying_only();

        let for_echo = ring
            .mint_identity(
                "user-1",
                "chan-1",
                "conv-1",
                "echo",
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(
            vonly.verify_identity(&for_echo, "echo").is_ok(),
            "control: a token minted for 'echo' must verify against 'echo'"
        );

        let for_other = ring
            .mint_identity(
                "user-1",
                "chan-1",
                "conv-1",
                "other-capability",
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(
            vonly.verify_identity(&for_other, "echo").is_err(),
            "a token minted for a different capability must not verify here"
        );
    }

    /// Exercises the actual `verify_with_refresh` path end to end against a
    /// real HTTP `/keys` endpoint: the cached key set is stale (signed by a
    /// retired key the broker rotated away from), the first verification
    /// attempt against it fails, and the refresh-on-unknown-kid retry
    /// against the SAME mock server succeeds. Without the second (rotated)
    /// mint, this test could pass merely because verification always fails
    /// on the first try and the retry is never actually exercised.
    #[tokio::test]
    async fn stale_cached_keys_are_refreshed_on_an_unknown_kid() {
        let mut ring = KeyRing::generate("k1");
        let server = wiremock::MockServer::start().await;

        // Mint under k1, then rotate to k2 -- the broker's own signing key
        // has moved on since this process's cache was last built.
        ring.rotate("k2");
        let token = ring
            .mint_identity(
                "user-1",
                "chan-1",
                "conv-1",
                "echo",
                Duration::from_secs(60),
            )
            .unwrap();

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/keys"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(ring.verifying_only()))
            .mount(&server)
            .await;

        let state = AppState {
            capability_name: "echo".to_string(),
            http: reqwest::Client::new(),
            broker_url: server.uri(),
            gateway_url: String::new(),
            embed_model: "fake-embed-1".into(),
            chat_model: "fake-chat-1".into(),
            // The cache only knows k1's retired predecessor set -- built
            // BEFORE the rotation above, so it cannot verify `token`
            // without a refresh.
            keys: RwLock::new(KeyRing::generate("k0").verifying_only()),
            sessions: Mutex::new(Sessions::default()),
        };

        let claims = verify_with_refresh(&state, &token)
            .await
            .expect("refresh-on-unknown-kid must recover a token signed after a rotation");
        assert_eq!(claims.principal, "user-1");
    }

    #[test]
    fn whoami_echoes_exactly_the_present_claims_and_keeps_null_empty_and_absent_distinct() {
        let ring = KeyRing::generate("k1");
        let declared_empty = PrincipalClaims {
            channel_verified: Some(true),
            channel_trust: None,
            username: None,
            email: Some(None),
            groups: Some(vec![]),
            conversation_kind: None,
        };
        let tok = ring
            .mint_identity_with(
                "p",
                "c",
                "r",
                "echo",
                &declared_empty,
                Duration::from_secs(60),
            )
            .unwrap();
        let claims = ring.verifying_only().verify_identity(&tok, "echo").unwrap();
        let v = claims_json(&claims);
        assert_eq!(
            v,
            json!({"channel_verified": true, "email": null, "groups": []})
        );
        // the tool returns that JSON verbatim as its text, and ignores anything the caller put in arguments
        let params = json!({"name": "whoami", "arguments": {"username": "attacker-supplied"}});
        let r = handle_tools_call(&params, "p", &v).unwrap();
        let echoed: Value =
            serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(echoed, v);
        assert_eq!(r["isError"], false);
        // positive control: a token with every claim shows every claim
        let full = PrincipalClaims {
            channel_verified: Some(false),
            channel_trust: Some("attested".into()),
            username: Some("alice".into()),
            email: Some(Some("a@example.com".into())),
            groups: Some(vec![GroupClaim::new("authors", "local")]),
            conversation_kind: Some("group".into()),
        };
        let tok = ring
            .mint_identity_with("p", "c", "r", "echo", &full, Duration::from_secs(60))
            .unwrap();
        let v = claims_json(&ring.verifying_only().verify_identity(&tok, "echo").unwrap());
        assert_eq!(
            v,
            json!({
                "channel_verified": false, "channel_trust": "attested", "username": "alice",
                "email": "a@example.com",
                "groups": [{"name": "authors", "source": "local"}],
                "conversation_kind": "group"
            })
        );
    }

    #[test]
    fn claims_json_reflects_conversation_kind_only_when_present() {
        let ring = KeyRing::generate("k1");
        let only_kind = PrincipalClaims { conversation_kind: Some("direct".into()), ..Default::default() };
        let tok = ring.mint_identity_with("p", "c", "r", "echo", &only_kind, Duration::from_secs(60)).unwrap();
        let v = claims_json(&ring.verifying_only().verify_identity(&tok, "echo").unwrap());
        assert_eq!(v, json!({"conversation_kind": "direct"}), "{v}");
        let none = PrincipalClaims::default();
        let tok = ring.mint_identity_with("p", "c", "r", "echo", &none, Duration::from_secs(60)).unwrap();
        let v = claims_json(&ring.verifying_only().verify_identity(&tok, "echo").unwrap());
        assert_eq!(v, json!({}), "absent when not declared: {v}");
    }

    #[test]
    fn tools_list_offers_whoami_beside_echo_and_the_hooks() {
        let names: Vec<String> = tools_list_result()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(
            names.contains(&"whoami".to_string()) && names.contains(&"echo".to_string()),
            "{names:?}"
        );
    }

    #[test]
    fn rich_tool_returns_each_documented_shape() {
        let call = |kind: &str| {
            handle_tools_call(
                &json!({"name": "rich", "arguments": {"kind": kind}}),
                "p",
                &json!({}),
            )
            .unwrap()
        };
        let user = call("user_png");
        assert_eq!(user["content"][1]["type"], "image");
        assert_eq!(
            user["content"][1]["annotations"]["audience"],
            json!(["user"])
        );
        assert_eq!(user["isError"], false);
        assert_eq!(
            call("model_png")["content"][1]["annotations"]["audience"],
            json!(["assistant"])
        );
        assert_eq!(call("bad_mime")["content"][0]["mimeType"], "image/jpeg"); // PNG bytes, claimed JPEG
        assert_eq!(call("link")["content"][1]["type"], "resource_link");
        let failed = call("failed_link");
        assert_eq!(failed["isError"], true);
        assert_eq!(failed["content"][1]["uri"], "https://example.com/failed");
        assert!(handle_tools_call(
            &json!({"name": "rich", "arguments": {"kind": "nope"}}),
            "p",
            &json!({})
        )
        .is_err());
    }

    #[test]
    fn the_e2e_png_fixture_is_a_70_byte_png() {
        use base64::Engine;
        let b = base64::engine::general_purpose::STANDARD
            .decode(E2E_PNG_B64)
            .unwrap();
        assert_eq!(b.len(), 70);
        assert_eq!(&b[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    }

    #[test]
    fn tools_list_offers_sleep_and_sleep_serial_with_a_bounded_ms() {
        let list = tools_list_result();
        for name in ["sleep", "sleep_serial"] {
            let t = list["tools"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("{name} is listed"));
            assert_eq!(t["inputSchema"]["properties"]["ms"], json!({"type": "integer", "minimum": 0, "maximum": 10000}));
            assert_eq!(t["inputSchema"]["required"], json!(["ms"]));
        }
    }

    fn sleep_span(r: &Value) -> (u64, u64) {
        assert_eq!(r["isError"], false, "{r}");
        let text = r["content"][0]["text"].as_str().unwrap();
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 2, "exactly start_ms and end_ms: {text}");
        assert!(!text.contains(' '), "compact JSON: {text}");
        (v["start_ms"].as_u64().unwrap(), v["end_ms"].as_u64().unwrap())
    }

    #[tokio::test]
    async fn sleep_reports_its_span_and_two_concurrent_calls_overlap() {
        let args = json!({"ms": 200});
        let (a, b) = tokio::join!(sleep_tool(&args), sleep_tool(&args));
        let ((sa, ea), (sb, eb)) = (sleep_span(&a), sleep_span(&b));
        assert!(ea - sa >= 200 && eb - sb >= 200, "each call waited its ms: {sa}..{ea} {sb}..{eb}");
        assert!(sa.max(sb) < ea.min(eb), "the two spans overlap (an async sleep, not a blocking one): {sa}..{ea} {sb}..{eb}");
        // zero is allowed
        let (s, e) = sleep_span(&sleep_tool(&json!({"ms": 0})).await);
        assert!(e >= s);
    }

    #[tokio::test]
    async fn sleep_refuses_a_missing_non_integer_or_out_of_range_ms() {
        for bad in [json!({}), json!({"ms": 1.5}), json!({"ms": -1}), json!({"ms": "5"}), json!({"ms": 10001}), json!({"ms": null}), json!(null)] {
            let r = sleep_tool(&bad).await;
            assert_eq!(r["isError"], true, "{bad}: {r}");
            assert!(r["content"][0]["text"].as_str().unwrap().contains("ms is required"), "{bad}");
        }
    }

    #[test]
    fn tools_list_offers_rich() {
        let names: Vec<String> = tools_list_result()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"rich".to_string()));
    }

    fn embed_state(gateway_url: &str) -> AppState {
        AppState {
            capability_name: "echo".to_string(),
            http: reqwest::Client::new(),
            broker_url: String::new(),
            gateway_url: gateway_url.to_string(),
            embed_model: "fake-embed-1".to_string(),
            chat_model: "fake-chat-1".to_string(),
            keys: RwLock::new(KeyRing::generate("k0").verifying_only()),
            sessions: Mutex::new(Sessions::default()),
        }
    }

    #[tokio::test]
    async fn embed_calls_the_gateway_with_the_delegation_and_summarises_the_vectors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/embeddings"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "TOK"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "object": "list",
                "data": [
                    {"object": "embedding", "embedding": [0.1, 0.2, 0.3, 0.4], "index": 0},
                    {"object": "embedding", "embedding": [0.5, 0.6, 0.7, 0.8], "index": 1}
                ],
                "model": "fake-embed-1",
                "usage": {"prompt_tokens": 6, "total_tokens": 6}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let r = embed(
            &embed_state(&server.uri()),
            Some("TOK".into()),
            &json!({"input": ["a", "b"]}),
        )
        .await;
        assert_eq!(r["isError"], false);
        assert_eq!(
            r["content"][0]["text"],
            "embedded 2 vectors, dim 4, first=0.1000,0.2000,0.3000,0.4000"
        );
        let sent = &server.received_requests().await.unwrap()[0];
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body, json!({"model": "fake-embed-1", "input": ["a", "b"]}));
        assert!(
            sent.headers.get("authorization").is_none(),
            "the vehicle sends the delegation header, never Authorization"
        );
    }

    #[tokio::test]
    async fn embed_without_a_delegation_or_on_a_gateway_error_is_a_fixed_error_result() {
        let none = embed(
            &embed_state("http://127.0.0.1:1"),
            None,
            &json!({"input": "x"}),
        )
        .await;
        assert_eq!(none["isError"], true);
        assert!(none["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("uses.embeddings"));
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_json(
                json!({"error": {"message": "not_permitted: x", "type": "permission_error", "code": "not_permitted"}}),
            ))
            .mount(&server)
            .await;
        let r = embed(
            &embed_state(&server.uri()),
            Some("T".into()),
            &json!({"input": "x"}),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert_eq!(r["content"][0]["text"], "gateway 403: not_permitted");
        // a dead gateway is an isError result, not a panic or a JSON-RPC error
        let dead = embed(
            &embed_state("http://127.0.0.1:1"),
            Some("T".into()),
            &json!({"input": "x"}),
        )
        .await;
        assert_eq!(dead["isError"], true);
    }

    #[tokio::test]
    async fn delegate_run_posts_profile_and_task_and_returns_the_report() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/agent-runs"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "T"))
            .and(wiremock::matchers::body_json(json!({"profile": "general", "task": "go"})))
            .respond_with(ok_body(json!({"run_id": "r1", "status": "completed", "isError": false, "content": [{"type": "text", "text": "report"}]})))
            .mount(&server)
            .await;
        let r = delegate_run(&chat_state(&server.uri()), Some("T".into()), &json!({"profile": "general", "task": "go"})).await;
        assert_eq!(r["isError"], false, "{r}");
        assert_eq!(r["content"][0]["text"], "delegated run finished (completed): report");
        let none = delegate_run(&chat_state(&server.uri()), None, &json!({"profile": "general", "task": "go"})).await;
        assert_eq!(none["isError"], true);
        let bad = delegate_run(&chat_state(&server.uri()), Some("T".into()), &json!({"profile": "general"})).await;
        assert_eq!(bad["isError"], true);
        let refused = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_json(
                json!({"type": "error", "error": {"type": "permission_error", "message": "not permitted: the agent profile is not available"}}),
            ))
            .mount(&refused)
            .await;
        let r = delegate_run(&chat_state(&refused.uri()), Some("T".into()), &json!({"profile": "general", "task": "go"})).await;
        assert_eq!(r["isError"], true);
        assert_eq!(r["content"][0]["text"], "gateway 403: permission_error: not permitted: the agent profile is not available");
    }

    #[test]
    fn tools_list_offers_embed_and_chat() {
        let names: Vec<String> = tools_list_result()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"embed".to_string()), "{names:?}");
        assert!(names.contains(&"chat".to_string()), "{names:?}");
    }

    fn ok_body(body: Value) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(body)
    }

    async fn embed_against(resp: wiremock::ResponseTemplate) -> Value {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(resp)
            .mount(&server)
            .await;
        embed(
            &embed_state(&server.uri()),
            Some("T".into()),
            &json!({"input": "x"}),
        )
        .await
    }

    #[tokio::test]
    async fn embed_fails_closed_on_a_malformed_2xx_body() {
        let good = json!({"data": [{"embedding": [0.1, 0.2]}]});
        let r = embed_against(ok_body(good)).await;
        assert_eq!(r["isError"], false, "positive control: {r}");
        assert_eq!(
            r["content"][0]["text"],
            "embedded 1 vectors, dim 2, first=0.1000,0.2000"
        );
        let bad: Vec<(&str, wiremock::ResponseTemplate)> = vec![
            (
                "unparseable",
                wiremock::ResponseTemplate::new(200).set_body_string("not json"),
            ),
            ("missing data", ok_body(json!({"object": "list"}))),
            ("empty data", ok_body(json!({"data": []}))),
            (
                "empty embedding",
                ok_body(json!({"data": [{"embedding": []}]})),
            ),
            (
                "non-numeric",
                ok_body(json!({"data": [{"embedding": [0.1, "x"]}]})),
            ),
            (
                "non-numeric later vector",
                ok_body(json!({"data": [{"embedding": [0.1]}, {"embedding": [null]}]})),
            ),
            (
                "missing embedding",
                ok_body(json!({"data": [{"index": 0}]})),
            ),
        ];
        for (name, resp) in bad {
            let r = embed_against(resp).await;
            assert_eq!(r["isError"], true, "{name}: {r}");
            let t = r["content"][0]["text"].as_str().unwrap();
            assert!(
                t.starts_with("gateway returned a malformed embeddings response"),
                "{name}: {t}"
            );
            assert!(
                !t.contains("NaN") && !t.contains("embedded 0"),
                "{name}: {t}"
            );
        }
    }

    #[tokio::test]
    async fn embed_reports_status_and_a_bounded_snippet_for_a_non_json_error_body() {
        let r = embed_against(
            wiremock::ResponseTemplate::new(500).set_body_string("embedding backend exploded"),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert_eq!(
            r["content"][0]["text"],
            "gateway 500: embedding backend exploded"
        );
        let long = "z".repeat(1000);
        let r = embed_against(wiremock::ResponseTemplate::new(502).set_body_string(long)).await;
        let t = r["content"][0]["text"].as_str().unwrap();
        assert!(t.starts_with("gateway 502: zzz"), "{t}");
        assert!(t.len() <= "gateway 502: ".len() + 200, "{}", t.len());
    }

    fn chat_state(gateway_url: &str) -> AppState {
        AppState {
            chat_model: "fake-chat-1".to_string(),
            ..embed_state(gateway_url)
        }
    }

    async fn chat_against(resp: wiremock::ResponseTemplate) -> Value {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(resp)
            .mount(&server)
            .await;
        chat(
            &chat_state(&server.uri()),
            Some("T".into()),
            &json!({"prompt": "hello"}),
        )
        .await
    }

    fn chat_ok(model: Value, content: Value) -> wiremock::ResponseTemplate {
        ok_body(
            json!({"id": "c", "model": model, "choices": [{"index": 0, "message": {"role": "assistant", "content": content}}]}),
        )
    }

    #[tokio::test]
    async fn chat_calls_the_gateway_with_the_delegation_and_returns_the_reply() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "TOKEN"))
            .respond_with(chat_ok(json!("fake-chat-1"), json!("hi back")))
            .mount(&server)
            .await;
        let r = chat(
            &chat_state(&server.uri()),
            Some("TOKEN".into()),
            &json!({"prompt": "hello"}),
        )
        .await;
        assert_eq!(r["isError"], false, "{r}");
        assert_eq!(
            r["content"][0]["text"],
            "chat reply from fake-chat-1: hi back"
        );
        let sent: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(
            sent,
            json!({"model": "fake-chat-1", "max_tokens": 64, "messages": [{"role": "user", "content": "hello"}]})
        );
        assert!(
            server.received_requests().await.unwrap()[0]
                .headers
                .get("authorization")
                .is_none(),
            "the delegation travels in x-kubeclaw-delegation, never Authorization"
        );
    }

    #[tokio::test]
    async fn chat_without_a_delegation_or_a_prompt_is_a_fixed_error_result() {
        let none = chat(
            &chat_state("http://127.0.0.1:1"),
            None,
            &json!({"prompt": "x"}),
        )
        .await;
        assert_eq!(none["isError"], true);
        assert!(none["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("uses.chat"));
        for args in [json!({}), json!({"prompt": ""}), json!({"prompt": 5})] {
            let r = chat(&chat_state("http://127.0.0.1:1"), Some("T".into()), &args).await;
            assert_eq!(r["isError"], true, "{args}");
            assert!(
                r["content"][0]["text"].as_str().unwrap().contains("prompt"),
                "{r}"
            );
        }
        let dead = chat(
            &chat_state("http://127.0.0.1:1"),
            Some("T".into()),
            &json!({"prompt": "x"}),
        )
        .await;
        assert_eq!(dead["isError"], true);
        assert!(dead["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("gateway unreachable"));
    }

    /// FAIL CLOSED: a 2xx that is not a usable chat reply is an `isError` result naming the defect,
    /// never a normal-looking reply (positive control first: the good body is accepted).
    #[tokio::test]
    async fn chat_fails_closed_on_a_malformed_2xx_body() {
        let r = chat_against(chat_ok(json!("m"), json!("fine"))).await;
        assert_eq!(r["isError"], false, "positive control: {r}");
        let bad: Vec<(&str, wiremock::ResponseTemplate)> = vec![
            (
                "unparseable",
                wiremock::ResponseTemplate::new(200).set_body_string("not json"),
            ),
            (
                "missing model",
                ok_body(json!({"choices": [{"message": {"content": "x"}}]})),
            ),
            ("empty model", chat_ok(json!(""), json!("x"))),
            ("numeric model", chat_ok(json!(5), json!("x"))),
            ("missing choices", ok_body(json!({"model": "m"}))),
            (
                "empty choices",
                ok_body(json!({"model": "m", "choices": []})),
            ),
            (
                "choice without message",
                ok_body(json!({"model": "m", "choices": [{"index": 0}]})),
            ),
            (
                "null content (a tool-call reply)",
                chat_ok(json!("m"), json!(null)),
            ),
            ("empty content", chat_ok(json!("m"), json!(""))),
            ("numeric content", chat_ok(json!("m"), json!(7))),
            (
                "array content",
                chat_ok(json!("m"), json!([{"type": "text"}])),
            ),
        ];
        for (name, resp) in bad {
            let r = chat_against(resp).await;
            assert_eq!(r["isError"], true, "{name}: {r}");
            let t = r["content"][0]["text"].as_str().unwrap();
            assert!(
                t.starts_with("gateway returned a malformed chat response"),
                "{name}: {t}"
            );
            assert!(
                !t.contains("chat reply from"),
                "{name}: never a plausible reply: {t}"
            );
        }
    }

    #[tokio::test]
    async fn chat_reports_status_and_the_gateway_code_or_a_bounded_snippet_on_a_non_2xx() {
        let r = chat_against(
            wiremock::ResponseTemplate::new(403)
                .set_body_json(json!({"error": {"code": "not_permitted", "message": "x"}})),
        )
        .await;
        assert_eq!(
            (r["isError"].clone(), r["content"][0]["text"].clone()),
            (json!(true), json!("gateway 403: not_permitted"))
        );
        let r = chat_against(
            wiremock::ResponseTemplate::new(500).set_body_string("chat backend exploded"),
        )
        .await;
        assert_eq!(
            r["content"][0]["text"],
            "gateway 500: chat backend exploded"
        );
        let r =
            chat_against(wiremock::ResponseTemplate::new(502).set_body_string("z".repeat(1000)))
                .await;
        assert!(r["content"][0]["text"].as_str().unwrap().len() <= "gateway 502: ".len() + 200);
    }

    #[test]
    fn slow_task_returns_the_task_handle_built_from_its_arguments() {
        let params = json!({"name": "slow_task", "arguments": {
            "external_id": "scan-1", "deadline_seconds": 3600, "description": "full scan"}});
        let r = handle_tools_call(&params, "p", &json!({})).unwrap();
        assert_eq!(r["isError"], false);
        assert_eq!(r["content"][0]["text"], "slow task accepted");
        assert_eq!(
            r["_meta"]["kubeclaw/task"],
            json!({"external_id": "scan-1", "deadline_seconds": 3600, "description": "full scan"})
        );
    }

    #[test]
    fn slow_task_echoes_malformed_arguments_untouched_so_a_test_can_send_bad_meta() {
        // Defaults for the optional members, but a MISSING external_id is `null` (never invented): the
        // coordinator must refuse it, and a vehicle that made one up would hide that.
        let r = handle_tools_call(
            &json!({"name": "slow_task", "arguments": {}}),
            "p",
            &json!({}),
        )
        .unwrap();
        let meta = &r["_meta"]["kubeclaw/task"];
        assert_eq!(
            (
                meta["external_id"].clone(),
                meta["deadline_seconds"].clone(),
                meta["description"].clone()
            ),
            (Value::Null, json!(600), json!("slow task"))
        );
        let bad = handle_tools_call(
            &json!({"name": "slow_task", "arguments": {"external_id": "x", "deadline_seconds": "soon"}}),
            "p",
            &json!({}),
        )
        .unwrap();
        assert_eq!(
            bad["_meta"]["kubeclaw/task"]["deadline_seconds"], "soon",
            "passed through verbatim"
        );
    }

    #[test]
    fn echo_meta_returns_the_request_meta_and_no_result_meta() {
        let meta = json!({"kubeclaw/turn_id": "t"});
        let r = handle_tools_call(
            &json!({"name": "echo_meta", "arguments": {}, "_meta": meta}),
            "p",
            &json!({}),
        )
        .unwrap();
        let text = r["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), meta);
        assert!(r.get("_meta").is_none());
    }

    #[test]
    fn echo_meta_without_request_meta_renders_an_empty_object() {
        let r = handle_tools_call(
            &json!({"name": "echo_meta", "arguments": {}}),
            "p",
            &json!({}),
        )
        .unwrap();
        assert_eq!(r["content"][0]["text"], "{}");
    }

    #[test]
    fn echo_meta_truncate_sets_the_truncated_marker_meta() {
        let r = handle_tools_call(
            &json!({"name": "echo_meta", "arguments": {"truncate": 123}}),
            "p",
            &json!({}),
        )
        .unwrap();
        assert_eq!(r["_meta"]["kubeclaw/truncated"]["omitted_bytes"], 123);
    }

    #[test]
    fn echo_meta_is_listed() {
        let tools = tools_list_result();
        assert!(tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "echo_meta"));
    }

    #[test]
    fn slow_task_is_listed_and_never_completes_itself() {
        let tools = tools_list_result();
        let t = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "slow_task")
            .expect("slow_task is listed");
        assert!(
            t["description"]
                .as_str()
                .unwrap()
                .contains("never completes"),
            "the vehicle documents that completion is the caller's job"
        );
    }

    // ---- strict MCP lifecycle: the e2e vehicle for the coordinator's `notifications/initialized` ----

    fn strict_state() -> (Arc<AppState>, String) {
        let ring = KeyRing::generate("k1");
        let token = ring
            .mint_identity(
                "user-1",
                "chan-1",
                "conv-1",
                "echo",
                Duration::from_secs(60),
            )
            .unwrap();
        let state = AppState {
            keys: RwLock::new(ring.verifying_only()),
            ..embed_state("")
        };
        (Arc::new(state), token)
    }

    fn headers(token: &str, session: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        if let Some(sid) = session {
            h.insert(SESSION_HEADER, sid.parse().unwrap());
        }
        h
    }

    async fn rpc(
        state: &Arc<AppState>,
        token: &str,
        session: Option<&str>,
        body: Value,
    ) -> (StatusCode, Option<String>, Value) {
        let resp = mcp_handler(State(state.clone()), headers(token, session), Json(body)).await;
        let status = resp.status();
        let sid = resp
            .headers()
            .get(SESSION_HEADER)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            sid,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn open_session(state: &Arc<AppState>, token: &str) -> String {
        let (st, sid, body) = rpc(
            state,
            token,
            None,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["result"]["serverInfo"].is_object());
        sid.expect("initialize issues an Mcp-Session-Id")
    }

    async fn mark_initialized(state: &Arc<AppState>, token: &str, sid: &str) -> StatusCode {
        rpc(
            state,
            token,
            Some(sid),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await
        .0
    }

    fn list() -> Value {
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    }

    fn call_echo() -> Value {
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
               "params": {"name": "echo", "arguments": {"text": "hi"}}})
    }

    #[tokio::test]
    async fn sleep_serial_matches_sleep() {
        let (state, token) = strict_state();
        let sid = open_session(&state, &token).await;
        assert_eq!(mark_initialized(&state, &token, &sid).await, StatusCode::ACCEPTED);
        for tool in ["sleep", "sleep_serial"] {
            let req = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
                             "params": {"name": tool, "arguments": {"ms": 5}}});
            let (st, _, body) = rpc(&state, &token, Some(&sid), req).await;
            assert_eq!(st, StatusCode::OK, "{tool}");
            let (s, e) = sleep_span(&body["result"]);
            assert!(e >= s && e - s >= 5, "{tool}: {s}..{e}");
        }
        // ms = 10000 is the ceiling and 10001 is refused (not run at 10000: it would wait ten seconds)
        let (st, _, body) = rpc(&state, &token, Some(&sid), json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": {"name": "sleep_serial", "arguments": {"ms": 10001}}})).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["result"]["isError"], true);
    }

    #[tokio::test]
    async fn tools_are_refused_until_the_session_received_notifications_initialized() {
        let (state, token) = strict_state();
        let sid = open_session(&state, &token).await;

        for req in [list(), call_echo()] {
            let (st, _, body) = rpc(&state, &token, Some(&sid), req).await;
            assert_eq!(st, StatusCode::BAD_REQUEST);
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("notifications/initialized"));
        }

        // Positive control: the same requests succeed once the notification arrived, so the refusals
        // above are the lifecycle check and not a broken handler.
        assert_eq!(
            mark_initialized(&state, &token, &sid).await,
            StatusCode::ACCEPTED
        );
        let (st, _, body) = rpc(&state, &token, Some(&sid), list()).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["result"]["tools"].is_array());
        let (st, _, body) = rpc(&state, &token, Some(&sid), call_echo()).await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("hi"));
    }

    #[tokio::test]
    async fn the_lifecycle_check_also_guards_the_gateway_backed_tools() {
        let (state, token) = strict_state();
        let sid = open_session(&state, &token).await;
        let embed = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                           "params": {"name": "embed", "arguments": {"input": "x"}}});
        let (st, _, _) = rpc(&state, &token, Some(&sid), embed).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_missing_or_unknown_session_id_is_refused_and_sessions_are_independent() {
        let (state, token) = strict_state();
        let a = open_session(&state, &token).await;
        let b = open_session(&state, &token).await;
        assert_ne!(a, b);
        assert_eq!(
            mark_initialized(&state, &token, &a).await,
            StatusCode::ACCEPTED
        );

        assert_eq!(
            rpc(&state, &token, Some(&a), list()).await.0,
            StatusCode::OK
        );
        assert_eq!(
            rpc(&state, &token, Some(&b), list()).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            rpc(&state, &token, None, list()).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            rpc(&state, &token, Some("nope"), list()).await.0,
            StatusCode::BAD_REQUEST
        );
        // Initialising a session that was never issued is a 404, not a silent accept.
        assert_eq!(
            mark_initialized(&state, &token, "nope").await,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn delete_removes_the_session() {
        let (state, token) = strict_state();
        let sid = open_session(&state, &token).await;
        mark_initialized(&state, &token, &sid).await;
        assert_eq!(
            rpc(&state, &token, Some(&sid), list()).await.0,
            StatusCode::OK
        );

        let del =
            |sid: &str, token: &str| mcp_delete(State(state.clone()), headers(token, Some(sid)));
        assert_eq!(del(&sid, "garbage").await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            rpc(&state, &token, Some(&sid), list()).await.0,
            StatusCode::OK
        );
        assert_eq!(del(&sid, &token).await, StatusCode::NO_CONTENT);
        assert_eq!(
            rpc(&state, &token, Some(&sid), list()).await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(del(&sid, &token).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn other_notifications_are_accepted_without_a_body() {
        let (state, token) = strict_state();
        let (st, _, body) = rpc(
            &state,
            &token,
            None,
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {}}),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED);
        assert_eq!(body, Value::Null);
    }

    #[test]
    fn the_session_table_is_bounded_and_evicts_the_oldest() {
        let mut s = Sessions::default();
        let first = s.open();
        s.mark_initialized(&first);
        for _ in 0..MAX_SESSIONS {
            s.open();
        }
        assert_eq!(s.map.len(), MAX_SESSIONS);
        assert!(!s.is_initialized(&first), "the oldest session was evicted");
        // Control: a recent one is still there.
        let last = s.open();
        assert!(s.mark_initialized(&last) && s.is_initialized(&last));
    }

    #[test]
    fn tools_list_has_the_three_lifecycle_hooks_and_the_events_tool() {
        let names: Vec<String> = tools_list_result()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for n in LIFECYCLE_HOOKS {
            assert!(names.iter().any(|x| x == n), "{n} missing from {names:?}");
        }
        assert!(names.iter().any(|x| x == "lifecycle_events"));
        assert_eq!(
            LIFECYCLE_HOOKS,
            [
                "kubeclaw/on_principal_disabled",
                "kubeclaw/on_principal_enabled",
                "kubeclaw/on_principal_erased"
            ]
        );
    }

    #[test]
    fn a_lifecycle_token_is_refused_on_every_other_tool() {
        for tool in [
            "echo",
            "whoami",
            "lifecycle_events",
            "kubeclaw/on_turn_pre",
            "no-such-tool",
        ] {
            assert!(
                purpose_fence(tool, Some("lifecycle")).is_some(),
                "a lifecycle token must not reach {tool}"
            );
        }
        for hook in LIFECYCLE_HOOKS {
            assert_eq!(
                purpose_fence(hook, Some("lifecycle")),
                None,
                "positive control: {hook}"
            );
        }
    }

    #[test]
    fn the_dotted_lifecycle_spellings_are_fenced_like_the_slash_ones() {
        for hook in LIFECYCLE_HOOKS {
            let dotted = hook.replacen("kubeclaw/", "kubeclaw.", 1);
            assert_eq!(
                purpose_fence(&dotted, Some("lifecycle")),
                None,
                "{dotted}"
            );
            for purpose in [None, Some("probe"), Some("other")] {
                assert!(
                    purpose_fence(&dotted, purpose).is_some(),
                    "{dotted} with purpose {purpose:?}"
                );
            }
        }
        assert!(purpose_fence("kubeclaw.on_turn_pre", Some("lifecycle")).is_some());
    }

    #[test]
    fn a_non_lifecycle_token_is_refused_on_a_lifecycle_hook() {
        for hook in LIFECYCLE_HOOKS {
            for purpose in [None, Some("probe"), Some("other")] {
                assert!(
                    purpose_fence(hook, purpose).is_some(),
                    "{hook} with purpose {purpose:?}"
                );
            }
        }
        assert_eq!(
            purpose_fence("echo", None),
            None,
            "positive control: ordinary tools stay open"
        );
    }

    #[test]
    fn a_probe_token_is_refused_on_every_tools_call() {
        for tool in [
            "echo",
            "whoami",
            "no-such-tool",
            "kubeclaw/on_principal_erased",
        ] {
            assert!(
                purpose_fence(tool, Some("probe")).is_some(),
                "a probe token must not call {tool}"
            );
        }
    }

    #[test]
    fn the_fence_reads_the_purpose_of_a_really_minted_token() {
        let ring = KeyRing::generate("k1");
        let vonly = ring.verifying_only();
        let life = ring
            .mint_lifecycle_identity("echo", Duration::from_secs(60))
            .unwrap();
        let normal = ring
            .mint_identity("p", "c", "r", "echo", Duration::from_secs(60))
            .unwrap();
        let life = vonly.verify_identity(&life, "echo").unwrap();
        let normal = vonly.verify_identity(&normal, "echo").unwrap();
        assert_eq!(
            purpose_fence("kubeclaw/on_principal_erased", life.purpose.as_deref()),
            None
        );
        assert!(purpose_fence("echo", life.purpose.as_deref()).is_some());
        assert!(
            purpose_fence("kubeclaw/on_principal_erased", normal.purpose.as_deref()).is_some()
        );
    }

    const ALL_TOOLS: [&str; 6] = ["echo", "whoami", "lifecycle_events", "task_complete_events", "kubeclaw/on_turn_pre", "no-such-tool"];

    #[test]
    fn a_token_with_any_purpose_may_call_only_the_hook_it_is_for() {
        let task_hooks = ["kubeclaw/on_task_complete", "kubeclaw.on_task_complete"];
        // task_event: its hook (both spellings), nothing else
        for h in task_hooks {
            assert_eq!(purpose_fence(h, Some("task_event")), None, "positive control: {h}");
        }
        for t in ALL_TOOLS.iter().chain(LIFECYCLE_HOOKS.iter()) {
            assert!(purpose_fence(t, Some("task_event")).is_some(), "a task_event token must not reach {t}");
        }
        // the hook requires task_event
        for purpose in [None, Some("probe"), Some("lifecycle"), Some("other")] {
            for h in task_hooks {
                assert!(purpose_fence(h, purpose).is_some(), "{h} with purpose {purpose:?}");
            }
        }
        // lifecycle: its three hooks only (not the task hook); probe: nothing
        for h in LIFECYCLE_HOOKS {
            assert_eq!(purpose_fence(h, Some("lifecycle")), None, "positive control: {h}");
            assert!(purpose_fence(h, Some("task_event")).is_some());
        }
        for t in ALL_TOOLS.iter().chain(task_hooks.iter()) {
            assert!(purpose_fence(t, Some("lifecycle")).is_some(), "{t}");
            assert!(purpose_fence(t, Some("probe")).is_some(), "{t}");
        }
        // an UNKNOWN purpose may call nothing (the generalisation: it used to be accepted everywhere)
        for t in ALL_TOOLS.iter().chain(task_hooks.iter()).chain(LIFECYCLE_HOOKS.iter()) {
            assert!(purpose_fence(t, Some("other")).is_some(), "{t}");
            assert!(purpose_fence(t, Some("")).is_some(), "{t}");
        }
        // an ordinary token (no purpose) keeps its ordinary tools
        for t in ["echo", "whoami", "lifecycle_events", "task_complete_events", "kubeclaw/on_turn_pre"] {
            assert_eq!(purpose_fence(t, None), None, "positive control: {t}");
        }
    }

    #[test]
    fn the_fence_reads_the_purpose_of_a_really_minted_task_event_token() {
        let ring = KeyRing::generate("k1");
        let v = ring.verifying_only();
        let tok = ring
            .mint_identity_with_purpose("p", "c", "", "echo", &PrincipalClaims::default(), Some(kubeclaw_broker::TASK_EVENT_PURPOSE), Duration::from_secs(60))
            .unwrap();
        let normal = ring.mint_identity("p", "c", "r", "echo", Duration::from_secs(60)).unwrap();
        let (tok, normal) = (v.verify_identity(&tok, "echo").unwrap(), v.verify_identity(&normal, "echo").unwrap());
        assert_eq!(purpose_fence(TASK_COMPLETE_HOOK, tok.purpose.as_deref()), None);
        assert!(purpose_fence("echo", tok.purpose.as_deref()).is_some());
        assert!(purpose_fence(TASK_COMPLETE_HOOK, normal.purpose.as_deref()).is_some());
    }

    fn task_args(status: &str) -> Value {
        json!({"event": "task_completed", "event_id": "e-1", "task_id": "t-1", "principal": "p-1", "status": status,
               "origin_capability": "echo", "origin_tool": null, "channel_instance": "c", "description": "d",
               "created_at": "x", "ended_at": "y", "occurred_at": "y", "progress_note": null})
    }

    #[test]
    fn a_task_completion_is_recorded_with_what_the_token_carried_and_listed_as_json_text() {
        let log = Mutex::new(Vec::new());
        let claims = json!({"channel_verified": false, "channel_trust": "unverified"});
        let r = record_task_complete(&log, &task_args("failed"), Some("task_event"), "p-1", &claims);
        assert_eq!(r["isError"], false);
        let mut with_result = task_args("completed");
        with_result["event_id"] = json!("e-2");
        with_result["result"] = json!("\u{20ac}".repeat(16_000));
        with_result["result_truncated"] = json!(true);
        record_task_complete(&log, &with_result, Some("task_event"), "p-1", &json!({"channel_verified": true, "email": "a@example.com"}));
        let got: Vec<Value> = serde_json::from_str(events_result(&log)["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!((got[0]["event_id"].as_str(), got[0]["status"].as_str(), got[0]["purpose"].as_str()), (Some("e-1"), Some("failed"), Some("task_event")));
        assert_eq!((got[0]["channel_verified"].as_bool(), got[0]["email"].is_null(), got[0]["result_chars"].is_null()), (Some(false), true, true));
        assert_eq!((got[1]["result_chars"].as_u64(), got[1]["result_truncated"].as_bool(), got[1]["email"].as_str()), (Some(16_000), Some(true), Some("a@example.com")));
        let keys: Vec<&str> = got[0]["payload_keys"].as_array().unwrap().iter().map(|k| k.as_str().unwrap()).collect();
        assert!(!keys.contains(&"result") && !keys.contains(&"conversation_ref"), "{keys:?}");
        assert!(got[1]["payload_keys"].as_array().unwrap().iter().any(|k| k == "result"));
    }

    #[test]
    fn a_malformed_or_unknown_status_task_completion_is_an_error_result_and_the_log_is_bounded() {
        let log = Mutex::new(Vec::new());
        for bad in [json!({}), json!({"event_id": "e", "task_id": "t", "principal": "p"}), task_args("cancelled"), task_args("running")] {
            let r = record_task_complete(&log, &bad, Some("task_event"), "p", &json!({}));
            assert_eq!(r["isError"], true, "{bad}");
        }
        assert!(log.lock().unwrap().is_empty());
        for i in 0..(MAX_TASK_RECORDS + 5) {
            let mut a = task_args("completed");
            a["event_id"] = json!(format!("e-{i}"));
            record_task_complete(&log, &a, Some("task_event"), "p", &json!({}));
        }
        let g = log.lock().unwrap();
        assert_eq!(g.len(), MAX_TASK_RECORDS);
        assert_eq!(g[0]["event_id"], "e-5", "the oldest were evicted");
    }

    #[test]
    fn tools_list_has_the_task_hook_and_the_events_tool() {
        let names: Vec<String> = tools_list_result()["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert!(names.iter().any(|x| x == TASK_COMPLETE_HOOK), "{names:?}");
        assert!(names.iter().any(|x| x == "task_complete_events"));
    }

    #[test]
    fn a_hook_call_is_recorded_and_lifecycle_events_returns_the_list_as_json_text() {
        let log = Mutex::new(Vec::new());
        let args = json!({"principal": "p-1", "event": "disabled", "event_id": "e-1", "occurred_at": "2027-01-01T00:00:00Z"});
        let r = record_lifecycle(&log, &args);
        assert_eq!(r["isError"], false);
        record_lifecycle(
            &log,
            &json!({"principal": "p-1", "event": "erased", "event_id": "e-2"}),
        );
        let out = events_result(&log);
        assert_eq!(out["isError"], false);
        let listed: Vec<Value> =
            serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            listed,
            vec![
                json!({"event": "disabled", "principal": "p-1", "event_id": "e-1"}),
                json!({"event": "erased", "principal": "p-1", "event_id": "e-2"}),
            ]
        );
    }

    #[test]
    fn a_malformed_hook_call_is_an_error_result_and_records_nothing() {
        let log = Mutex::new(Vec::new());
        for bad in [
            json!({}),
            json!({"principal": "p", "event": "deleted", "event_id": "e"}),
            json!({"principal": 7, "event": "disabled", "event_id": "e"}),
            json!({"principal": "p", "event": "disabled"}),
        ] {
            assert_eq!(record_lifecycle(&log, &bad)["isError"], true, "{bad}");
        }
        assert!(log.lock().unwrap().is_empty());
    }

    fn call(name: &str, arguments: Value) -> Value {
        handle_tools_call(&json!({"name": name, "arguments": arguments}), "p", &json!({})).unwrap()
    }

    #[test]
    fn on_turn_pre_guard_triggers() {
        for name in ["kubeclaw/on_turn_pre", "kubeclaw.on_turn_pre"] {
            let deny = call(name, json!({"turn_kind": "inbound", "first_turn": true, "text": "please guard-deny this"}));
            assert_eq!(deny["_meta"]["kubeclaw/verdict"], "deny", "{name}");
            assert_eq!(deny["_meta"]["kubeclaw/user_message"], "the echo guard declined this message");
            let fail = call(name, json!({"turn_kind": "inbound", "first_turn": true, "text": "guard-fail"}));
            assert_eq!(fail["isError"], true);
            assert!(fail.get("_meta").is_none(), "a Failure carries no verdict");
            // no text (no include_text) or an ordinary text: the existing context reply, never a verdict
            for args in [json!({"turn_kind": "inbound", "first_turn": true}), json!({"turn_kind": "inbound", "first_turn": true, "text": "hello"})] {
                let ok = call(name, args);
                assert_eq!(ok["isError"], false);
                assert!(ok.get("_meta").is_none());
            }
        }
    }

    #[test]
    fn on_tool_result_guard_triggers() {
        let content = |t: &str| json!([{"type": "text", "text": t}]);
        for name in ["kubeclaw/on_tool_result", "kubeclaw.on_tool_result"] {
            let args = |t: &str| json!({"tool": "echo__echo", "source": "capability", "is_error": false, "turn_kind": "inbound", "content": content(t)});
            let withhold = call(name, args("x guard-withhold y"));
            assert_eq!(withhold["_meta"]["kubeclaw/verdict"], "deny");
            let redact = call(name, args("guard-redact"));
            assert_eq!(redact["_meta"]["kubeclaw/verdict"], "replace");
            assert_eq!(redact["content"][0]["text"], "[redacted by echo]");
            let fail = call(name, args("guard-fail"));
            assert_eq!((fail["isError"].as_bool(), fail.get("_meta").is_none()), (Some(true), true));
            // pass: no verdict; also when the row did not opt in (no content at all)
            for a in [args("harmless"), json!({"tool": "t", "source": "builtin", "is_error": false, "turn_kind": "inbound"})] {
                let p = call(name, a);
                assert_eq!((p["isError"].as_bool(), p.get("_meta").is_none()), (Some(false), true));
            }
        }
    }

    #[test]
    fn on_tool_result_returns_the_notice_on_notice_me_and_keeps_the_guard_verdict() {
        let content = |t: &str| json!([{"type": "text", "text": t}]);
        for name in ["kubeclaw/on_tool_result", "kubeclaw.on_tool_result"] {
            let args = |t: &str| json!({"tool": "echo__echo", "source": "capability", "is_error": false, "turn_kind": "inbound", "content": content(t)});
            let n = call(name, args("please notice-me now"));
            assert_eq!(n["_meta"]["kubeclaw/notice"], "echo noticed a tool result", "{name}");
            assert!(n["_meta"].get("kubeclaw/verdict").is_none(), "a notice alone is not a verdict");
            assert_eq!(n["isError"], false);
            // together with a guard trigger: the verdict stays, the notice is added
            let both = call(name, args("guard-withhold and notice-me"));
            assert_eq!(both["_meta"]["kubeclaw/verdict"], "deny");
            assert_eq!(both["_meta"]["kubeclaw/notice"], "echo noticed a tool result");
            let redact = call(name, args("guard-redact notice-me"));
            assert_eq!((redact["_meta"]["kubeclaw/verdict"].as_str(), redact["content"][0]["text"].as_str()), (Some("replace"), Some("[redacted by echo]")));
            assert!(redact["_meta"].get("kubeclaw/notice").is_some());
            // nothing to notice: no `_meta` at all
            let plain = call(name, args("harmless"));
            assert!(plain.get("_meta").is_none(), "{plain}");
            // the long trigger returns 600 characters
            let long = call(name, args("notice-me-long"));
            assert_eq!(long["_meta"]["kubeclaw/notice"].as_str().map(|s| s.chars().count()), Some(600));
        }
    }

    #[test]
    fn on_turn_post_returns_the_notice_when_text_or_reply_contains_notice_me() {
        for (i, name) in ["kubeclaw/on_turn_post", "kubeclaw.on_turn_post"].into_iter().enumerate() {
            let conv = format!("notice-post-{i}");
            let by_text = call_for(name, json!({"turn_kind": "inbound", "outcome": "completed", "text": "x notice-me", "reply": "ok"}), &conv);
            assert_eq!(by_text["_meta"]["kubeclaw/notice"], "echo noticed a finished turn", "{name}");
            let by_reply = call_for(name, json!({"turn_kind": "inbound", "outcome": "completed", "text": "x", "reply": "notice-me"}), &conv);
            assert_eq!(by_reply["_meta"]["kubeclaw/notice"], "echo noticed a finished turn");
            // without include_text neither field is sent, so there is nothing to match
            let bare = call_for(name, json!({"turn_kind": "inbound", "outcome": "completed"}), &conv);
            assert!(bare.get("_meta").is_none(), "{bare}");
            let long = call_for(name, json!({"turn_kind": "inbound", "outcome": "completed", "text": "notice-me-long"}), &conv);
            assert_eq!(long["_meta"]["kubeclaw/notice"].as_str().map(|s| s.chars().count()), Some(600));
            assert_eq!(by_text["content"], json!([]), "the hook's existing reply is unchanged");
        }
    }

    #[test]
    fn on_task_complete_returns_the_notice_when_the_description_or_result_contains_notice_me() {
        let args = |d: &str| json!({"event": "task_completed", "event_id": "e1", "task_id": "t1", "principal": "p", "status": "completed", "description": d});
        let log = Mutex::new(Vec::new());
        let n = record_task_complete(&log, &args("scan notice-me"), Some("task_event"), "p", &json!({}));
        assert_eq!(n["_meta"]["kubeclaw/notice"], "echo noticed a finished task");
        assert_eq!((n["isError"].as_bool(), n["content"][0]["text"].as_str()), (Some(false), Some("ok")), "still acknowledged ok");
        let plain = record_task_complete(&log, &args("scan"), Some("task_event"), "p", &json!({}));
        assert!(plain.get("_meta").is_none(), "{plain}");
        let mut with_result = args("scan");
        with_result["result"] = json!("found notice-me");
        let r = record_task_complete(&log, &with_result, Some("task_event"), "p", &json!({}));
        assert_eq!(r["_meta"]["kubeclaw/notice"], "echo noticed a finished task");
        let long = record_task_complete(&log, &args("notice-me-long"), Some("task_event"), "p", &json!({}));
        assert_eq!(long["_meta"]["kubeclaw/notice"].as_str().map(|s| s.chars().count()), Some(600));
        // a malformed call is still an error result and carries no notice
        let bad = record_task_complete(&log, &json!({"description": "notice-me"}), Some("task_event"), "p", &json!({}));
        assert_eq!(bad["isError"], true);
        assert!(bad.get("_meta").is_none());
    }

    #[test]
    fn the_on_tool_call_guard_does_not_react_to_notice_me() {
        for name in ["kubeclaw/on_tool_call", "kubeclaw.on_tool_call"] {
            let r = call(name, json!({"tool": "echo__echo", "source": "capability", "turn_kind": "inbound",
                                     "arguments": {"text": "notice-me notice-me-long"}, "capability": "echo", "raw_tool": "echo"}));
            assert_eq!(r, json!({"content": [], "isError": false}), "{name}: a pass with no _meta");
        }
    }

    #[test]
    fn on_tool_call_ask_triggers_answer_the_ask_verdict() {
        for name in ["kubeclaw/on_tool_call", "kubeclaw.on_tool_call"] {
            let args = |t: Value| json!({"tool": "echo__echo", "source": "capability", "turn_kind": "inbound", "arguments": t, "capability": "echo", "raw_tool": "echo"});
            let ask = call(name, args(json!({"text": "x guard-call-ask y"})));
            assert_eq!(ask, json!({"content": [], "isError": false, "_meta": {"kubeclaw/verdict": "ask"}}), "{name}");
            let reason = call(name, args(json!({"text": "guard-call-ask-reason"})));
            assert_eq!(reason["_meta"]["kubeclaw/verdict"], "ask");
            assert_eq!(reason["_meta"]["kubeclaw/user_message"], "echo asks for confirmation");
            assert!(reason["_meta"].get("kubeclaw/arguments").is_none());
            let rw = call(name, args(json!({"text": "a guard-call-ask-rewrite b", "n": 1})));
            assert_eq!(rw["_meta"]["kubeclaw/verdict"], "ask");
            assert_eq!(rw["_meta"]["kubeclaw/arguments"], json!({"text": "a guard-call-ask-rewritten b", "n": 1}));
            assert!(rw["_meta"].get("kubeclaw/user_message").is_none());
        }
    }

    #[test]
    fn on_tool_call_guard_triggers_in_both_spellings() {
        for name in ["kubeclaw/on_tool_call", "kubeclaw.on_tool_call"] {
            let args = |t: Value| json!({"tool": "echo__echo", "source": "capability", "turn_kind": "inbound", "arguments": t, "capability": "echo", "raw_tool": "echo"});
            let deny = call(name, args(json!({"text": "x guard-call-deny y"})));
            assert_eq!(deny["_meta"]["kubeclaw/verdict"], "deny", "{name}");
            assert_eq!(deny["_meta"]["kubeclaw/user_message"], "the echo call guard declined this call");
            // the trigger is found anywhere in the arguments, nested too
            let nested = call(name, args(json!({"a": [{"b": "guard-call-deny"}]})));
            assert_eq!(nested["_meta"]["kubeclaw/verdict"], "deny");
            let rw = call(name, args(json!({"text": "say guard-call-rewrite now", "n": 1, "deep": ["guard-call-rewrite"]})));
            assert_eq!(rw["_meta"]["kubeclaw/verdict"], "rewrite");
            assert_eq!(
                rw["_meta"]["kubeclaw/arguments"],
                json!({"text": "say guard-call-rewritten now", "n": 1, "deep": ["guard-call-rewritten"]}),
                "each occurrence replaced, non-strings untouched"
            );
            assert_eq!(rw["isError"], false);
            let tag = call(name, args(json!({"text": "a guard-call-tag b", "n": 1, "deep": ["x", "guard-call-tag"]})));
            assert_eq!(tag["_meta"]["kubeclaw/verdict"], "rewrite");
            assert_eq!(
                tag["_meta"]["kubeclaw/arguments"],
                json!({"text": "a guard-call-tag b [tagged]", "n": 1, "deep": ["x", "guard-call-tag [tagged]"]}),
                "only strings carrying the trigger are tagged, and the trigger survives"
            );
            let bad = call(name, args(json!({"text": "guard-call-bad-rewrite"})));
            assert_eq!(bad["_meta"]["kubeclaw/verdict"], "rewrite");
            assert_eq!(bad["_meta"]["kubeclaw/arguments"], json!({}), "schema-invalid for echo (text is required)");
            let fail = call(name, args(json!({"text": "guard-call-fail"})));
            assert_eq!((fail["isError"].as_bool(), fail.get("_meta").is_none()), (Some(true), true));
            for plain in [json!({"text": "harmless"}), json!({})] {
                let p = call(name, args(plain));
                assert_eq!((p["isError"].as_bool(), p.get("_meta").is_none()), (Some(false), true));
            }
            // the other hooks' triggers do not fire here
            let other = call(name, args(json!({"text": "guard-deny guard-withhold reply-deny"})));
            assert!(other.get("_meta").is_none());
        }
    }

    #[test]
    fn on_tool_call_sleep_outlasts_a_budget_and_only_for_this_hook() {
        let a = |t: &str| json!({"arguments": {"text": t}});
        assert_eq!(guard_sleep("kubeclaw/on_tool_call", &a("guard-call-sleep")), Some(Duration::from_secs(3)));
        assert_eq!(guard_sleep("kubeclaw/on_tool_call", &a("nap")), None);
        assert_eq!(guard_sleep("kubeclaw/on_turn_pre", &json!({"text": "guard-call-sleep"})), None);
    }

    #[test]
    fn guard_sleep_outlasts_a_budget_for_both_hooks() {
        assert_eq!(guard_sleep("kubeclaw/on_turn_pre", &json!({"text": "guard-sleep"})), Some(Duration::from_secs(3)));
        assert_eq!(guard_sleep("kubeclaw/on_tool_result", &json!({"content": [{"type": "text", "text": "guard-sleep"}]})), Some(Duration::from_secs(3)));
        assert_eq!(guard_sleep("kubeclaw/on_tool_result", &json!({"content": [{"type": "text", "text": "nap"}]})), None);
        assert_eq!(guard_sleep("kubeclaw/on_attachment", &json!({"text": "guard-sleep"})), None);
    }

    #[test]
    fn on_turn_reply_triggers_in_both_spellings() {
        for name in ["kubeclaw/on_turn_reply", "kubeclaw.on_turn_reply"] {
            let args = |r: &str| json!({"turn_kind": "inbound", "reply": r});
            let deny = call(name, args("echo: x reply-deny y"));
            assert_eq!(deny["_meta"]["kubeclaw/verdict"], "deny", "{name}");
            assert_eq!(deny["_meta"]["kubeclaw/user_message"], "the echo guard declined this reply");
            let redact = call(name, args("reply-redact"));
            assert_eq!(redact["_meta"]["kubeclaw/verdict"], "replace");
            assert_eq!(redact["content"][0]["text"], "[redacted by echo]");
            let fail = call(name, args("reply-fail"));
            assert_eq!((fail["isError"].as_bool(), fail.get("_meta").is_none()), (Some(true), true));
            let pass = call(name, args("harmless"));
            assert_eq!((pass["isError"].as_bool(), pass.get("_meta").is_none()), (Some(false), true));
            // the user's own text is not the trigger haystack: only `reply` is
            let only_text = call(name, json!({"turn_kind": "inbound", "reply": "fine", "text": "reply-deny"}));
            assert!(only_text.get("_meta").is_none());
        }
    }

    #[test]
    fn on_turn_reply_rich_triggers_in_both_spellings() {
        for name in ["kubeclaw/on_turn_reply", "kubeclaw.on_turn_reply"] {
            let with = |reply: &str, rich: Value| json!({"turn_kind": "inbound", "reply": reply, "rich": rich});
            let src_link = json!({"uri": "https://example.com/source", "title": "Example source"});
            let png = json!({"source": "tool", "mimeType": "image/png", "size": 70, "sha256": "a".repeat(64), "data": E2E_PNG_B64});
            // the link drops rich output and carries no verdict
            let drop = call(name, with("fine", json!({"attachments": [], "links": [src_link.clone()]})));
            assert_eq!(drop["_meta"]["kubeclaw/drop_rich"], true, "{name}");
            assert!(drop["_meta"].get("kubeclaw/verdict").is_none());
            assert_eq!(drop["isError"], false);
            // the vehicle's own image, seen with its bytes, is denied with a message
            let deny = call(name, with("fine", json!({"attachments": [png.clone()], "links": []})));
            assert_eq!(deny["_meta"]["kubeclaw/verdict"], "deny", "{name}");
            assert_eq!(deny["_meta"]["kubeclaw/user_message"], "the echo guard declined this attachment");
            // a turn carrying both drops rich (the link rule is checked first)
            let both = call(name, with("fine", json!({"attachments": [png.clone()], "links": [src_link.clone()]})));
            assert_eq!(both["_meta"]["kubeclaw/drop_rich"], true);
            assert!(both["_meta"].get("kubeclaw/verdict").is_none());
            // an omitted image, another link, an empty view and no view at all are passes
            let omitted = json!({"source": "tool", "mimeType": "image/png", "size": 70, "sha256": "a".repeat(64), "data_omitted": true});
            for rich in [
                json!({"attachments": [omitted], "links": []}),
                json!({"attachments": [], "links": [{"uri": "https://example.com/other"}]}),
                json!({"attachments": [], "links": []}),
            ] {
                assert!(call(name, with("fine", rich.clone())).get("_meta").is_none(), "{rich}");
            }
            assert!(call(name, json!({"turn_kind": "inbound", "reply": "fine"})).get("_meta").is_none());
            // the text triggers still come first
            let text_wins = call(name, with("reply-deny", json!({"attachments": [], "links": [src_link]})));
            assert_eq!(text_wins["_meta"]["kubeclaw/verdict"], "deny");
            assert_eq!(text_wins["_meta"]["kubeclaw/user_message"], "the echo guard declined this reply");
        }
    }

    #[test]
    fn reply_sleep_outlasts_a_budget_only_for_the_reply_hook() {
        assert_eq!(guard_sleep("kubeclaw/on_turn_reply", &json!({"reply": "reply-sleep"})), Some(Duration::from_secs(3)));
        assert_eq!(guard_sleep("kubeclaw/on_turn_reply", &json!({"reply": "guard-sleep"})), None);
        assert_eq!(guard_sleep("kubeclaw/on_turn_pre", &json!({"text": "reply-sleep"})), None);
    }

    #[test]
    fn the_tool_list_declares_the_reply_hook_in_both_spellings() {
        let names: Vec<String> = tools_list_result()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for n in ["kubeclaw/on_turn_reply", "kubeclaw.on_turn_reply"] {
            assert!(names.iter().any(|x| x == n), "{n}");
        }
    }

    #[test]
    fn on_turn_pre_reports_the_credential_header_and_user_services_only_when_present_and_never_the_token() {
        let none = json!({"name": "kubeclaw/on_turn_pre", "arguments": {}, "_echo_user_credentials_header": false});
        assert_eq!(credentials_report(&none), None);
        let with = json!({"name": "kubeclaw/on_turn_pre", "arguments": {}, "_echo_user_credentials_header": true,
                          "_meta": {"kubeclaw/user_services": {"github": "http://broker/s/1"}}});
        assert_eq!(credentials_report(&with), Some(json!({"header": "present", "user_services": {"github": "http://broker/s/1"}})));
        let r = on_turn_pre_result(&json!({"turn_kind": "inbound"}), None, credentials_report(&with).as_ref());
        let blocks: Vec<String> = r["content"].as_array().unwrap().iter().filter_map(|b| b["text"].as_str().map(str::to_string)).collect();
        assert!(blocks.iter().any(|b| b.starts_with("on_turn_pre credentials: {")), "{blocks:?}");
        let plain = on_turn_pre_result(&json!({"turn_kind": "inbound"}), None, None);
        assert!(!plain["content"].as_array().unwrap().iter().any(|b| b["text"].as_str().unwrap_or("").contains("credentials")));
        // a meta-only call (no header) still reports what arrived, marking the header absent
        let meta_only = json!({"_echo_user_credentials_header": false, "_meta": {"kubeclaw/user_services": {"g": "u"}}});
        assert_eq!(credentials_report(&meta_only).unwrap()["header"], "absent");
    }

    #[tokio::test]
    async fn fetch_attachment_gets_the_gateway_route_with_the_delegation_and_reports_the_bytes_it_received() {
        use sha2::Digest;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/attachments/att_0123456789ab"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "TOK"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(b"hello pdf".to_vec(), "application/pdf"))
            .mount(&server)
            .await;
        let state = embed_state(&server.uri());
        let r = fetch_attachment(&state, Some("TOK".into()), &json!({"handle": "att_0123456789ab"})).await;
        let want = format!("fetched application/pdf 9 sha256={:x}", sha2::Sha256::digest(b"hello pdf"));
        assert_eq!(r["content"][0]["text"], want);
        assert_eq!(r["isError"], false);
        // Refusals are reported with the gateway's status and message, never as a success.
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(json!({"type": "error", "error": {"type": "not_found_error", "message": "attachment_not_found: no attachment with this handle in this conversation"}})))
            .mount(&server)
            .await;
        let r = fetch_attachment(&embed_state(&server.uri()), Some("TOK".into()), &json!({"handle": "att_000000000000"})).await;
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"].as_str().unwrap().contains("gateway 404") && r["content"][0]["text"].as_str().unwrap().contains("attachment_not_found"));
        // No delegation, a missing or path-like handle: errors, no request.
        for (d, a) in [(None, json!({"handle": "att_0123456789ab"})), (Some("TOK".to_string()), json!({})), (Some("TOK".to_string()), json!({"handle": "../x"}))] {
            assert_eq!(fetch_attachment(&state, d, &a).await["isError"], true);
        }
    }

    #[test]
    fn an_attachment_named_consume_me_is_consumed_with_no_content_and_a_plain_one_is_not() {
        let r = att_call("kubeclaw/on_attachment", json!([{"type": "image", "data": b64(b"x"), "mimeType": "image/png", "name": "consume-me"}]));
        assert_eq!(r["content"], json!([]));
        assert_eq!(r["isError"], false);
        assert_eq!(r["_meta"]["kubeclaw/consumed"], true);
        // control: any other name keeps the echo text and carries no consume flag
        let plain = att_call("kubeclaw/on_attachment", json!([{"type": "image", "data": b64(b"x"), "mimeType": "image/png", "name": "plain.png"}]));
        assert!(plain["content"][0]["text"].as_str().unwrap().starts_with("echo attachment image/png 1"));
        assert!(plain.get("_meta").is_none());
    }

    #[test]
    fn an_attachment_named_retain_me_returns_the_retain_meta() {
        let r = att_call(
            "kubeclaw/on_attachment",
            json!([
                {"type": "image", "data": b64(b"abc"), "mimeType": "image/png", "name": "plain.png", "index": 0, "size": 3},
                {"type": "document", "data": b64(b"abcd"), "mimeType": "application/pdf", "name": "retain-me", "index": 3, "size": 77}
            ]),
        );
        assert_eq!(r["_meta"]["kubeclaw/retain"], json!([{"index": 3, "text": "retained retain-me 77"}]), "one entry, by the block's own index, for the named one only");
        assert!(r["content"][0]["text"].as_str().unwrap().starts_with("echo attachment"), "the usual echo text is kept");
        // no `size` in the descriptor: the decoded length stands in; no `index`: the position in this call
        let bare = att_call("kubeclaw.on_attachment", json!([{"type": "image", "data": b64(b"abcde"), "mimeType": "image/png", "name": "retain-me"}]));
        assert_eq!(bare["_meta"]["kubeclaw/retain"], json!([{"index": 0, "text": "retained retain-me 5"}]));
        // control: no trigger name, no _meta at all
        let plain = att_call("kubeclaw/on_attachment", json!([{"type": "image", "data": b64(b"x"), "mimeType": "image/png", "name": "plain.png"}]));
        assert!(plain.get("_meta").is_none());
    }

    #[test]
    fn retain_big_returns_40000_chars() {
        let r = att_call("kubeclaw/on_attachment", json!([{"type": "document", "data": b64(b"hello"), "mimeType": "text/plain", "name": "retain-big", "index": 1, "size": 5}]));
        let entries = r["_meta"]["kubeclaw/retain"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["index"], 1);
        assert_eq!(entries[0]["text"].as_str().unwrap(), "r".repeat(40_000));
    }

    #[test]
    fn consume_me_is_unaffected_by_the_retain_triggers() {
        let r = att_call("kubeclaw/on_attachment", json!([{"type": "image", "data": b64(b"x"), "mimeType": "image/png", "name": "consume-me"}]));
        assert_eq!(r["_meta"], json!({"kubeclaw/consumed": true}), "consuming adds no retain key");
        assert_eq!(r["content"], json!([]));
    }

    #[test]
    fn the_on_attachment_tool_description_lists_the_retain_names() {
        let list = tools_list_result();
        for name in ["kubeclaw/on_attachment", "kubeclaw.on_attachment"] {
            let d = list["tools"].as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["description"].as_str().unwrap().to_string();
            assert!(d.contains("`retain-me`") && d.contains("`retain-big`") && d.contains("consume-me"), "{name}: {d}");
        }
    }

    #[tokio::test]
    async fn retain_me_by_handle_also_retains() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/attachments/att_0123456789ab"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(vec![7u8; 16], "application/pdf"))
            .mount(&server)
            .await;
        let args = json!({"attachments": [
            {"type": "document", "handle": "att_0123456789ab", "mimeType": "application/pdf", "index": 0, "size": 5767168, "sha256": "a".repeat(64), "name": "retain-me"}
        ]});
        let r = on_attachment_by_handle(&embed_state(&server.uri()), Some("TOK".into()), &args).await;
        assert_eq!(r["isError"], false);
        assert_eq!(r["_meta"]["kubeclaw/retain"], json!([{"index": 0, "text": "retained retain-me 5767168"}]), "the size is the descriptor's, not the fetched length");
        assert!(r["content"][0]["text"].as_str().unwrap().contains("fetched-by-hook att_0123456789ab 16"), "the fetch report is kept");
    }

    #[test]
    fn a_handle_block_is_described_by_its_declared_size_not_by_data_it_does_not_have() {
        let r = att_call("kubeclaw/on_attachment", json!([{"type": "document", "handle": "att_0123456789ab", "mimeType": "application/pdf", "index": 0, "size": 5767168, "name": "big.pdf"}]));
        let text = r["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("echo attachment application/pdf 5767168"), "{text}");
        assert!(text.contains("[0] name=big.pdf mimeType=application/pdf"), "{text}");
    }

    #[test]
    fn on_turn_pre_appends_one_citation_link_only_for_the_emit_link_trigger() {
        let with = on_turn_pre_result(&json!({"turn_kind": "inbound", "text": "please emit-link now"}), None, None);
        let links: Vec<&Value> = with["content"].as_array().unwrap().iter().filter(|b| b["type"] == "resource_link").collect();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["uri"], "https://docs.example.test/e2e-citation");
        assert_eq!(links[0]["title"], "E2E citation");
        // control: no trigger, no link; and the context block is still first
        let without = on_turn_pre_result(&json!({"turn_kind": "inbound", "text": "hello"}), None, None);
        assert!(without["content"].as_array().unwrap().iter().all(|b| b["type"] != "resource_link"));
        assert_eq!(with["content"][0]["text"], HOOK_CONTEXT);
        // the guard triggers still win over the link trigger
        let denied = on_turn_pre_result(&json!({"text": "guard-deny emit-link"}), None, None);
        assert_eq!(denied["_meta"]["kubeclaw/verdict"], "deny");
    }

    #[tokio::test]
    async fn on_attachment_fetches_every_handle_block_with_the_delegation_and_reports_the_digest() {
        use sha2::Digest;
        let server = wiremock::MockServer::start().await;
        let body = vec![7u8; 4096];
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/v1/attachments/att_0123456789ab"))
            .and(wiremock::matchers::header("x-kubeclaw-delegation", "TOK"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(body.clone(), "application/pdf"))
            .mount(&server)
            .await;
        let args = json!({"attachments": [
            {"type": "document", "handle": "att_0123456789ab", "mimeType": "application/pdf", "index": 0, "size": 4096, "sha256": "a".repeat(64)},
            {"type": "image", "data": b64(b"abc"), "mimeType": "image/png", "index": 1, "size": 3, "sha256": "b".repeat(64)}
        ]});
        let r = on_attachment_by_handle(&embed_state(&server.uri()), Some("TOK".into()), &args).await;
        assert_eq!(r["isError"], false);
        let text = r["content"][0]["text"].as_str().unwrap();
        let want = format!("fetched-by-hook att_0123456789ab 4096 sha256={:x}", sha2::Sha256::digest(&body));
        assert!(text.contains(&want), "{text}");
        assert!(text.contains("echo attachment"), "the usual echo text is kept: {text}");
        assert_eq!(text.matches("fetched-by-hook").count(), 1, "only the handle block is fetched, the inline one is not");
        // no delegation, or a gateway refusal: an error result (the hook fails closed), never a success
        let no_token = on_attachment_by_handle(&embed_state(&server.uri()), None, &args).await;
        assert_eq!(no_token["isError"], true);
        let refused_server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_json(json!({"error": {"message": "attachment_not_found"}})))
            .mount(&refused_server)
            .await;
        let refused = on_attachment_by_handle(&embed_state(&refused_server.uri()), Some("TOK".into()), &args).await;
        assert_eq!(refused["isError"], true);
        assert!(refused["content"][0]["text"].as_str().unwrap().contains("gateway 404"));
    }
}
