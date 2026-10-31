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
    MoreFailures,
}

impl FailureCode {
    pub const ALL: [FailureCode; 13] = [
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
            FailureCode::MoreFailures => "further tool calls failed",
        }
    }

    /// The wire entry. `tool` must already be sanitised (`sanitize_tool_name`, added in Task 2).
    pub fn to_wire(self, tool: &str) -> ToolFailure {
        ToolFailure {
            tool: tool.to_string(),
            code: self.code().to_string(),
            message: self.message().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: [(FailureCode, &str, &str); 13] = [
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
        (FailureCode::MoreFailures, "more_failures", "further tool calls failed"),
    ];

    #[test]
    fn the_thirteen_codes_and_their_fixed_messages_are_pinned() {
        assert_eq!(FailureCode::ALL.len(), 13);
        for (code, wire, message) in TABLE {
            assert_eq!((code.code(), code.message()), (wire, message), "{code:?}");
            assert!(FailureCode::ALL.contains(&code), "{code:?} is in ALL");
        }
        let distinct: std::collections::HashSet<_> = FailureCode::ALL.iter().map(|c| c.code()).collect();
        assert_eq!(distinct.len(), 13, "no two codes share a string");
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
}
