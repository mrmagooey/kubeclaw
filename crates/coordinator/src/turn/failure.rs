//! The closed vocabulary of typed tool failures (docs/specs/2026-10-30-v2-typed-tool-failures.md 4.2).
//! A code is chosen where a tool-call outcome is built; its message is fixed text, never tool, capability or model text.

use kubeclaw_proto::channel::ToolFailure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureCode {
    ToolError,
    ToolTimedOut,
    ToolResourceLimit,
    ToolUnavailable,
    CapabilityUnavailable,
    CapabilityError,
    NotPermitted,
    ApprovalDeclined,
    QuotaExceeded,
    CredentialRequired,
    InvalidCall,
    InternalError,
    /// A subagent run ended `failed` or `cancelled` (docs/specs/2026-11-21-v2-subagents.md 4.6).
    AgentFailed,
    /// A subagent run ended `timed_out`.
    AgentTimedOut,
    MoreFailures,
}

impl FailureCode {
    pub const ALL: [FailureCode; 15] = [
        FailureCode::ToolError,
        FailureCode::ToolTimedOut,
        FailureCode::ToolResourceLimit,
        FailureCode::ToolUnavailable,
        FailureCode::CapabilityUnavailable,
        FailureCode::CapabilityError,
        FailureCode::NotPermitted,
        FailureCode::ApprovalDeclined,
        FailureCode::QuotaExceeded,
        FailureCode::CredentialRequired,
        FailureCode::InvalidCall,
        FailureCode::InternalError,
        FailureCode::AgentFailed,
        FailureCode::AgentTimedOut,
        FailureCode::MoreFailures,
    ];

    /// The wire code: `^[a-z_]+$`.
    pub fn code(self) -> &'static str {
        match self {
            FailureCode::ToolError => "tool_error",
            FailureCode::ToolTimedOut => "tool_timed_out",
            FailureCode::ToolResourceLimit => "tool_resource_limit",
            FailureCode::ToolUnavailable => "tool_unavailable",
            FailureCode::CapabilityUnavailable => "capability_unavailable",
            FailureCode::CapabilityError => "capability_error",
            FailureCode::NotPermitted => "not_permitted",
            FailureCode::ApprovalDeclined => "approval_declined",
            FailureCode::QuotaExceeded => "quota_exceeded",
            FailureCode::CredentialRequired => "credential_required",
            FailureCode::InvalidCall => "invalid_call",
            FailureCode::InternalError => "internal_error",
            FailureCode::AgentFailed => "agent_failed",
            FailureCode::AgentTimedOut => "agent_timed_out",
            FailureCode::MoreFailures => "more_failures",
        }
    }

    /// The fixed English text for this code. No message names a secret, service, policy or capability.
    pub fn message(self) -> &'static str {
        match self {
            FailureCode::ToolError => "the tool reported an error",
            FailureCode::ToolTimedOut => "the tool did not finish in time",
            FailureCode::ToolResourceLimit => "the tool was stopped for exceeding a resource limit",
            FailureCode::ToolUnavailable => "the tool could not be run",
            FailureCode::CapabilityUnavailable => "a service this tool depends on is not reachable",
            FailureCode::CapabilityError => "a service this tool depends on reported an error",
            FailureCode::NotPermitted => "this tool call is not permitted",
            FailureCode::ApprovalDeclined => "this tool call was not approved",
            FailureCode::QuotaExceeded => "a usage limit was reached for this tool",
            FailureCode::CredentialRequired => "a credential is needed for this tool",
            FailureCode::InvalidCall => "the tool call was not valid",
            FailureCode::InternalError => "the tool call failed unexpectedly",
            FailureCode::AgentFailed => "the subagent did not finish its task",
            FailureCode::AgentTimedOut => "the subagent did not finish in time",
            FailureCode::MoreFailures => "further tool calls failed",
        }
    }

    /// The wire entry. `tool` must already be sanitised (`sanitize_tool_name`).
    pub fn to_wire(self, tool: &str) -> ToolFailure {
        ToolFailure {
            tool: tool.to_string(),
            code: self.code().to_string(),
            message: self.message().to_string(),
        }
    }
}

use crate::capability::{classify, ErrorClass};
use crate::jobs::{JobResult, KILLED_EVICTED_PREFIX, KILLED_OOM_PREFIX, TOOL_OUTPUT_NOT_UTF8, WORKSPACE_NOT_PREPARED};
use crate::secrets::resolve::ResolveError;
use crate::task::background_text as bt;
use crate::turn::approval::Refusal;

/// At most this many entries per End (31 real failures, then one `more_failures` sentinel).
pub const MAX_FAILURES: usize = 32;
/// A defensive bound on the tool name carried on the typed field.
pub const MAX_TOOL_NAME_CHARS: usize = 128;

/// The tool name as it may appear on the typed field: truncated to 128 characters, and blank unless every character is in
/// `[A-Za-z0-9_./:-]` (a superset of the model tool-name rule plus the built-ins' `/`). An unknown tool name is MODEL text, and
/// the typed field never carries model text (Ruling 2); the turn loop additionally blanks names outside the visible tool list.
pub fn sanitize_tool_name(name: &str) -> String {
    let t: String = name.chars().take(MAX_TOOL_NAME_CHARS).collect();
    if t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':')) {
        t
    } else {
        String::new()
    }
}

/// The per-turn failure log: capped, ordered, and outliving a dropped turn body (it lives on the turn trail).
#[derive(Default)]
pub struct FailureLog(std::sync::Mutex<Vec<ToolFailure>>);

impl FailureLog {
    /// One entry per failed call. The 32nd failure becomes the `more_failures` sentinel; later ones are dropped.
    pub fn record(&self, tool: &str, code: FailureCode) {
        let mut v = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if v.len() < MAX_FAILURES - 1 {
            v.push(code.to_wire(&sanitize_tool_name(tool)));
        } else if v.len() == MAX_FAILURES - 1 {
            v.push(FailureCode::MoreFailures.to_wire(""));
        }
    }

    pub fn snapshot(&self) -> Vec<ToolFailure> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// Registry/Job tool results (spec 4.3 rows 1-4). `None` = not a failure.
pub fn from_job_result(result: &JobResult) -> Option<FailureCode> {
    match result {
        JobResult::Ok(v) => (crate::turn::rich::is_mcp_shaped(v) && crate::turn::hooks::result_is_error(v))
            .then_some(FailureCode::ToolError),
        JobResult::Timeout => Some(FailureCode::ToolTimedOut),
        JobResult::Error { stderr_tail, .. } => Some(from_job_error_tail(stderr_tail)),
    }
}

/// The class of a `JobResult::Error` tail: the platform's own fixed texts are matched through the jobs layer's named
/// constants; everything else is the tool's own error.
pub fn from_job_error_tail(tail: &str) -> FailureCode {
    if tail.starts_with(KILLED_OOM_PREFIX) || tail.starts_with(KILLED_EVICTED_PREFIX) {
        return FailureCode::ToolResourceLimit;
    }
    if tail.starts_with(crate::jobs::EXEC_NOT_INSTALLED_PREFIX) {
        return FailureCode::ToolUnavailable;
    }
    let platform = [
        bt::TOOL_COULD_NOT_BE_RUN,
        bt::TOOL_POD_LOST,
        bt::TOOL_OUTPUT_TOO_LARGE,
        TOOL_OUTPUT_NOT_UTF8,
        WORKSPACE_NOT_PREPARED,
        crate::jobs::disabled::TOOL_EXECUTION_DISABLED,
    ];
    // A tool that declares `network: "profile"` refused at spawn for want of a binding: the same class as at admission.
    if platform.contains(&tail) || crate::egress::is_unbound_message(tail) {
        FailureCode::ToolUnavailable
    } else {
        FailureCode::ToolError
    }
}

pub fn from_error_class(class: ErrorClass) -> FailureCode {
    match class {
        ErrorClass::ConnectRefused
        | ErrorClass::Dns
        | ErrorClass::Tls
        | ErrorClass::Connection
        | ErrorClass::Timeout
        | ErrorClass::Http5xx => FailureCode::CapabilityUnavailable,
        ErrorClass::Http4xx | ErrorClass::McpError | ErrorClass::InvalidResponse | ErrorClass::Unclassified => {
            FailureCode::CapabilityError
        }
    }
}

/// The failure code of a capability transport `Err` and the model-visible token (`ErrorClass::code`) for the tool result.
/// An error with no `CapabilityError` in its chain (a fake, a future client) is `Unclassified` (`error`).
pub fn from_capability_error(e: &anyhow::Error) -> (FailureCode, String) {
    let (class, status) = classify(e).unwrap_or((ErrorClass::Unclassified, None));
    (from_error_class(class), class.code(status))
}

pub fn from_resolve_error(e: &ResolveError) -> FailureCode {
    match e {
        ResolveError::Unknown { .. } => FailureCode::InvalidCall,
        ResolveError::NotKeyed { .. }
        | ResolveError::Pending { .. }
        | ResolveError::Unavailable { .. }
        | ResolveError::NeedsDirect { .. } => FailureCode::CredentialRequired,
    }
}

pub fn from_approval_refusal(r: Refusal) -> FailureCode {
    match r {
        Refusal::ArgsTooLarge => FailureCode::InvalidCall,
        Refusal::Declined | Refusal::Expired | Refusal::NoUser | Refusal::PromptFailed | Refusal::OperatorDenied | Refusal::DelegateDenied | Refusal::CannotWait | Refusal::TooManyApprovals | Refusal::Inconsistent | Refusal::RepeatDeclined | Refusal::ApprovalBacklog => FailureCode::ApprovalDeclined,
    }
}

/// A foreground-start result of a BACKGROUND registry tool (`task::background::start`): `None` for a started task. The
/// quota-family refusals (and the chain-limit text) are matched through the named constants; any other start error is `tool_unavailable`. (A
/// delegation or identity mint failure is `internal_error`: `start` reports it itself, never through this text match.)
pub fn from_background_start(result: &serde_json::Value) -> Option<FailureCode> {
    if !crate::turn::hooks::result_is_error(result) {
        return None;
    }
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    let limit_text = text.starts_with(bt::JOB_LIMIT_PREFIX) && text.ends_with(')');
    let chain_text = text == crate::turn::agent::CHAIN_LIMIT_REACHED;
    if limit_text || chain_text || [bt::JOB_CAPACITY_TEXT, bt::JOB_QUOTA_TEXT, bt::JOB_ANONYMOUS_TEXT].contains(&text) {
        Some(FailureCode::QuotaExceeded)
    } else {
        Some(FailureCode::ToolUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: [(FailureCode, &str, &str); 15] = [
        (FailureCode::ToolError, "tool_error", "the tool reported an error"),
        (FailureCode::ToolTimedOut, "tool_timed_out", "the tool did not finish in time"),
        (FailureCode::ToolResourceLimit, "tool_resource_limit", "the tool was stopped for exceeding a resource limit"),
        (FailureCode::ToolUnavailable, "tool_unavailable", "the tool could not be run"),
        (FailureCode::CapabilityUnavailable, "capability_unavailable", "a service this tool depends on is not reachable"),
        (FailureCode::CapabilityError, "capability_error", "a service this tool depends on reported an error"),
        (FailureCode::NotPermitted, "not_permitted", "this tool call is not permitted"),
        (FailureCode::ApprovalDeclined, "approval_declined", "this tool call was not approved"),
        (FailureCode::QuotaExceeded, "quota_exceeded", "a usage limit was reached for this tool"),
        (FailureCode::CredentialRequired, "credential_required", "a credential is needed for this tool"),
        (FailureCode::InvalidCall, "invalid_call", "the tool call was not valid"),
        (FailureCode::InternalError, "internal_error", "the tool call failed unexpectedly"),
        (FailureCode::AgentFailed, "agent_failed", "the subagent did not finish its task"),
        (FailureCode::AgentTimedOut, "agent_timed_out", "the subagent did not finish in time"),
        (FailureCode::MoreFailures, "more_failures", "further tool calls failed"),
    ];

    #[test]
    fn the_fifteen_codes_and_their_fixed_messages_are_pinned() {
        assert_eq!(FailureCode::ALL.len(), 15);
        for (code, wire, message) in TABLE {
            assert_eq!((code.code(), code.message()), (wire, message), "{code:?}");
            assert!(FailureCode::ALL.contains(&code), "{code:?} is in ALL");
        }
        let distinct: std::collections::HashSet<_> = FailureCode::ALL.iter().map(|c| c.code()).collect();
        assert_eq!(distinct.len(), 15, "no two codes share a string");
    }

    #[test]
    fn every_code_is_lowercase_underscore_and_every_message_is_fixed_ascii_text() {
        for c in FailureCode::ALL {
            assert!(!c.code().is_empty() && c.code().bytes().all(|b| b.is_ascii_lowercase() || b == b'_'), "{c:?}");
            assert!(!c.message().is_empty() && c.message().is_ascii(), "{c:?}");
        }
    }

    #[test]
    fn to_wire_carries_the_tool_the_code_and_the_fixed_message() {
        let f = FailureCode::NotPermitted.to_wire("mail__send");
        assert_eq!(
            (f.tool.as_str(), f.code.as_str(), f.message.as_str()),
            ("mail__send", "not_permitted", "this tool call is not permitted")
        );
    }
    use crate::capability::ErrorClass;
    use crate::jobs::JobResult;
    use crate::secrets::resolve::ResolveError;
    use crate::turn::approval::Refusal;
    use serde_json::json;

    fn err(tail: &str) -> JobResult {
        JobResult::Error { exit_code: 1, stderr_tail: tail.to_string() }
    }

    #[test]
    fn every_job_result_shape_is_classified_by_row() {
        use FailureCode as F;
        assert_eq!(from_job_result(&JobResult::Error { exit_code: 2, stderr_tail: "disk full".into() }), Some(F::ToolError));
        assert_eq!(from_job_result(&JobResult::Error { exit_code: 0, stderr_tail: String::new() }), Some(F::ToolError));
        assert_eq!(from_job_result(&JobResult::Ok(json!({"content": [], "isError": true}))), Some(F::ToolError));
        assert_eq!(from_job_result(&JobResult::Ok(json!({"content": [], "isError": false}))), None);
        assert_eq!(from_job_result(&JobResult::Ok(json!({"content": []}))), None, "no isError is ok");
        assert_eq!(from_job_result(&JobResult::Ok(json!({"isError": true}))), None, "not MCP-shaped: wrapped as an ok result");
        assert_eq!(from_job_result(&err("killed: OOMKilled (exceeded its memory limit)\nlog")), Some(F::ToolResourceLimit));
        assert_eq!(from_job_result(&err("killed: evicted (Usage of EmptyDir volume)\nlog")), Some(F::ToolResourceLimit));
        assert_eq!(from_job_result(&JobResult::Timeout), Some(F::ToolTimedOut));
        for tail in [
            crate::task::background_text::TOOL_COULD_NOT_BE_RUN,
            crate::task::background_text::TOOL_POD_LOST,
            crate::task::background_text::TOOL_OUTPUT_TOO_LARGE,
            crate::jobs::TOOL_OUTPUT_NOT_UTF8,
            crate::jobs::WORKSPACE_NOT_PREPARED,
            crate::jobs::disabled::TOOL_EXECUTION_DISABLED,
        ] {
            assert_eq!(from_job_result(&err(tail)), Some(F::ToolUnavailable), "{tail}");
        }
        assert_eq!(from_job_result(&err("oops: the tool could not be run, sorry")), Some(F::ToolError));
        // A declaring tool refused at spawn for want of a binding is the platform's, like the same refusal at admission.
        assert_eq!(from_job_error_tail(&crate::egress::unbound_message("t")), F::ToolUnavailable);
        let within = format!("my tool says: {}", crate::egress::unbound_message("t"));
        assert_eq!(from_job_error_tail(&within), F::ToolError, "a tail merely containing the text is the tool's own");
        assert_eq!(from_job_error_tail(&crate::egress::unbound_message("a' b")), F::ToolError, "a quote in the name is not a tool name");
    }

    #[test]
    fn every_error_class_maps_to_unavailable_or_error_and_the_model_token_is_the_class_code() {
        use FailureCode as F;
        let table = [
            (ErrorClass::ConnectRefused, F::CapabilityUnavailable),
            (ErrorClass::Dns, F::CapabilityUnavailable),
            (ErrorClass::Tls, F::CapabilityUnavailable),
            (ErrorClass::Connection, F::CapabilityUnavailable),
            (ErrorClass::Timeout, F::CapabilityUnavailable),
            (ErrorClass::Http5xx, F::CapabilityUnavailable),
            (ErrorClass::Http4xx, F::CapabilityError),
            (ErrorClass::McpError, F::CapabilityError),
            (ErrorClass::InvalidResponse, F::CapabilityError),
            (ErrorClass::Unclassified, F::CapabilityError),
        ];
        for (class, want) in table {
            assert_eq!(from_error_class(class), want, "{class:?}");
        }
        let e = crate::capability::CapabilityError::err(ErrorClass::Http5xx, Some(503), "POST https://secret.internal/mcp: 503");
        let (code, token) = from_capability_error(&e);
        assert_eq!((code, token.as_str()), (F::CapabilityUnavailable, "http_503"));
        assert!(!token.contains("secret.internal"), "the token never carries the endpoint");
        let (code, token) = from_capability_error(&anyhow::anyhow!("an untyped fake error"));
        assert_eq!((code, token.as_str()), (F::CapabilityError, "error"), "an untyped error is Unclassified");
    }

    #[test]
    fn resolve_errors_and_approval_refusals_map_per_row() {
        use FailureCode as F;
        let n = || "svc".to_string();
        assert_eq!(from_resolve_error(&ResolveError::NotKeyed { name: n() }), F::CredentialRequired);
        assert_eq!(from_resolve_error(&ResolveError::Pending { name: n() }), F::CredentialRequired);
        assert_eq!(from_resolve_error(&ResolveError::Unavailable { name: n() }), F::CredentialRequired);
        assert_eq!(from_resolve_error(&ResolveError::NeedsDirect { name: n() }), F::CredentialRequired);
        assert_eq!(from_resolve_error(&ResolveError::Unknown { name: n() }), F::InvalidCall, "Ruling 3");
        for r in [Refusal::Declined, Refusal::Expired, Refusal::NoUser, Refusal::PromptFailed] {
            assert_eq!(from_approval_refusal(r), F::ApprovalDeclined, "{r:?}");
        }
        assert_eq!(from_approval_refusal(Refusal::ArgsTooLarge), F::InvalidCall, "Ruling 4");
    }

    #[test]
    fn a_background_start_error_is_quota_or_unavailable_and_a_started_task_is_none() {
        use crate::task::background_text as bt;
        use FailureCode as F;
        let e = |t: &str| json!({"content": [{"type": "text", "text": t}], "isError": true});
        assert_eq!(from_background_start(&json!({"content": [{"type": "text", "text": bt::job_started("1", "x")}], "isError": false})), None);
        for t in [bt::JOB_CAPACITY_TEXT, bt::JOB_QUOTA_TEXT, bt::JOB_ANONYMOUS_TEXT] {
            assert_eq!(from_background_start(&e(t)), Some(F::QuotaExceeded), "{t}");
        }
        assert_eq!(from_background_start(&e(&bt::job_limit_text(20))), Some(F::QuotaExceeded));
        assert_eq!(from_background_start(&e(bt::JOB_REGISTRATION_FAILED_TEXT)), Some(F::ToolUnavailable));
    }

    #[test]
    fn from_background_start_types_the_chain_text_as_quota_exceeded() {
        let e = |t: &str| json!({"content": [{"type": "text", "text": t}], "isError": true});
        assert_eq!(from_background_start(&e(crate::turn::agent::CHAIN_LIMIT_REACHED)), Some(FailureCode::QuotaExceeded));
        assert_eq!(from_background_start(&e("follow-up chain limit reached, really")), Some(FailureCode::ToolUnavailable), "a different text stays unavailable");
    }

    #[test]
    fn the_failure_classifier_matches_the_job_limit_prefix_at_any_limit() {
        use crate::task::background_text as bt;
        let e = |t: &str| json!({"content": [{"type": "text", "text": t}], "isError": true});
        for limit in [1, 7, 20, 500] {
            assert_eq!(from_background_start(&e(&bt::job_limit_text(limit))), Some(FailureCode::QuotaExceeded), "{limit}");
        }
        assert_eq!(from_background_start(&e(bt::JOB_LIMIT_PREFIX)), Some(FailureCode::ToolUnavailable), "an unterminated text is not the limit text");
    }

    #[test]
    fn sanitize_tool_name_keeps_valid_names_truncates_and_blanks_hostile_ones() {
        assert_eq!(sanitize_tool_name("mail__peek"), "mail__peek");
        assert_eq!(sanitize_tool_name("kubeclaw/read_message"), "kubeclaw/read_message");
        assert_eq!(sanitize_tool_name(&"a".repeat(300)), "a".repeat(128), "truncated to 128 characters");
        assert_eq!(sanitize_tool_name(&"a".repeat(128)), "a".repeat(128));
        for hostile in ["nope\u{202e}evil", "line\nbreak", "nul\0byte", "spa ce", "<script>", "caf\u{e9}"] {
            assert_eq!(sanitize_tool_name(hostile), "", "{hostile:?}");
        }
        assert_eq!(sanitize_tool_name(""), "");
    }

    #[test]
    fn failure_log_caps_at_32_with_one_sentinel() {
        let log = FailureLog::default();
        for i in 0..31 {
            log.record(&format!("t{i}"), FailureCode::ToolError);
        }
        let v = log.snapshot();
        assert_eq!(v.len(), 31, "31 failures: no sentinel yet");
        assert!(v.iter().all(|f| f.code == "tool_error"));
        log.record("t31", FailureCode::ToolError);
        let v = log.snapshot();
        assert_eq!(v.len(), 32, "the 32nd failure becomes the sentinel");
        let last = v.last().unwrap();
        assert_eq!((last.tool.as_str(), last.code.as_str(), last.message.as_str()), ("", "more_failures", "further tool calls failed"));
        for i in 0..100 {
            log.record(&format!("later{i}"), FailureCode::ToolError);
        }
        let v = log.snapshot();
        assert_eq!(v.len(), 32, "no further growth");
        assert_eq!(v.iter().filter(|f| f.code == "more_failures").count(), 1, "exactly one sentinel");
        assert_eq!(v[0].tool, "t0", "order preserved");
    }

    #[test]
    fn failure_log_sanitises_the_tool_name_it_records() {
        let log = FailureLog::default();
        log.record("bad\nname", FailureCode::InvalidCall);
        assert_eq!(log.snapshot()[0].tool, "");
    }
}
