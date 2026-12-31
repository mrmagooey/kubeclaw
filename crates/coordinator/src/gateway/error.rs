//! Gateway refusals (spec §4.12): every one is an Anthropic-shape body with a
//! FIXED message (no internal detail, no claim values); the message starts with
//! the reason code, which is also what an audit row records.
use axum::http::{header::RETRY_AFTER, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NoToken,
    ConflictingCredentials,
    BadToken,
    TurnEnded,
    /// A turn-mode token whose call (its `cid`) is no longer in flight under the live turn.
    CallEnded,
    TokenRevoked,
    DepthExceeded,
    PrincipalDisabled,
    ViaUnknown,
    NotDeclared,
    NotPermitted,
    HookNotCallable,
    /// The capability's `tools.allow` does not list this tool (docs/specs/2026-11-09-v2-capability-tools.md section 7).
    ToolNotAllowed,
    /// The tool is pinned and the call-time listing could not confirm it still matches the pin (changed, absent, or the listing
    /// failed or timed out).
    ToolPinUnverified,
    /// C3: the qualified tool is not among the calling run's `effective_tools`.
    OutsideRunScope,
    /// C3: the run was started with an API key whose `tool_scope` does not list the qualified tool.
    OutsideKeyScope,
    /// The callee tool is covered by its capability's `approval_tools`; no human is present on the gateway.
    ApprovalRequired,
    /// C8: a service-mode `/mcp` call whose caller declares an `on_tool_call` or `on_tool_result` guard but whose delegation carries no `guard_hops` claim: the
    /// guard's own service token (it would reset the guard hop count). Service mode only.
    GuardHopsRequired,
    WrongKind,
    AnonymousDenied,
    TargetUnknown,
    BudgetExceeded,
    QuotaExceeded {
        retry_after_secs: u64,
    },
    ConcurrencyCap,
    BodyTooLarge,
    /// The client stalled mid-body (slowloris guard on the pre-auth permit).
    BodyReadTimeout,
    InvalidRequest(&'static str),
    ModelNotAllowed,
    UpstreamTransport,
    /// The overall `/mcp` request deadline elapsed.
    GatewayTimeout,
    Internal,
    NotFound,
    MethodNotAllowed,
    /// An optional gateway operation (embeddings, chat) that the operator has not configured.
    OperationNotConfigured,
    /// A buffered upstream response over an operation's cap.
    UpstreamResponseTooLarge,
    /// A task-mode token whose task is no longer running (cancelled, completed, timed out, unknown).
    TaskEnded,
    /// The task is not running (reserved for task-control callers; do not retry).
    TaskNotRunning,
    /// The task's own nested-call budget is used up.
    TaskBudgetExceeded,
    /// The task tree's model-spend ceiling is reached (docs/specs/2026-12-26-v2-task-budgets.md): the call is refused before it goes
    /// upstream. Carries the measure that is spent; no `Retry-After` (the ceiling does not clear).
    TaskSpendExceeded(crate::task_budget::Metric),
    /// The task tree's spend could not be checked (its row could not be read, or the token has no usage ledger); `Retry-After: 1`.
    TaskSpendUnavailable,
    /// G6a: a workload-identity exchange refused BEFORE or AT the token's verification. One uniform 401 body: the
    /// specific cause lives only in the audit row and the coordinator log (SD2).
    InvalidWorkloadToken,
    /// G6a: the exchange's per-pair or global limiter said no; `Retry-After` is rendered.
    ExchangeRateLimited {
        retry_after_secs: u64,
    },
    /// G6a: the apiserver could not answer the TokenReview (error or timeout); never cached, and it charges no failure bucket (it did take a global-limiter token).
    TokenReviewUnavailable,
    /// G6b: the authorizer could not answer a `credential:<id>` question during the exchange (a database error, or the
    /// engine's own audit-write failure). Fails the WHOLE exchange closed: no delegation, no broker token. It is never
    /// "not granted" and never "granted" (SD10).
    CredentialCheckUnavailable,
    /// Task progress: the previous update on this task is younger than 10 s; `Retry-After` is rendered (whole seconds, >= 1).
    TaskProgressRateLimited {
        retry_after_secs: u64,
    },
    /// Notices: the text is empty after cleaning (`400`).
    InvalidText,
    /// Notices: the 21st notice of the hour for one user and capability; `Retry-After` is rendered (whole seconds, 1 to 3600).
    NoticeRateLimited {
        retry_after_secs: u64,
    },
    /// Attachment handles: the delegation is not bound to a conversation (a service token).
    NoConversation,
    /// Attachment handles: unknown, malformed or foreign handle (one indistinguishable outcome).
    AttachmentNotFound,
    /// Attachment handles: the 12-hex prefix matches two different blobs of the conversation.
    AmbiguousHandle,
    /// Task output spill: `size + len` would exceed `KUBECLAW_TASK_OUTPUT_MAX_BYTES`; nothing was stored.
    OutputTooLarge,
    /// Task output spill: both output permits are taken; `Retry-After: 5` is rendered.
    OutputBusy,
    /// A usage budget (docs/specs/2026-12-01-v2-usage-budgets.md) is exhausted for the caller; `Retry-After` is the whole seconds to the
    /// budget's reset. Distinct from `BudgetExceeded` (the nested-call budget). The operation renders it with
    /// [`Reason::render_with_message`], carrying the subject, period and reset; the fixed text below is only the fallback.
    UsageBudgetExceeded {
        retry_after_secs: u64,
    },
    /// C11 D12: a service-mode call over `KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE` for its (`sub`, `via`); `Retry-After` is the
    /// seconds left in the 60 s window. A flood code, so its audit rows stay rate-limited (not in `NEVER_AUDIT_LIMITED`).
    ServiceBudgetExceeded {
        retry_after_secs: u64,
    },
    /// Background runs: the parent task has under 30 seconds left, so no run was started.
    TaskDeadlineTooClose,
    /// Background runs: the `Idempotency-Key`'s run id exists as a task but no run row (burned); use a new key.
    IdempotencyKeyUsed,
    /// Background runs: another start by this user held the start lock for the whole wait.
    RequestInProgress,
    /// Background runs: the parent already has the maximum number of running background runs; `Retry-After: 5`.
    TooManyRuns,
    /// Background runs: the user's running-task cap or the global background cap is reached; `Retry-After: 5`. The operation renders it
    /// with [`Reason::render_with_message`] (`capacity_reached: ` plus the dynamic sentence); the fixed text is only the fallback.
    CapacityReached,
    /// Background runs: every start slot of the process is taken by other users' starts; `Retry-After: 1`.
    StartBusy,
    /// Background runs: a deadlock or lock failure in the start transaction; nothing was written; `Retry-After: 1`.
    DatabaseBusy,
    /// Background runs: the `target_scope` of the start body is not a valid scope (400; the message carries the exact refusal text).
    /// The operation renders it with [`Reason::render_with_message`]; the fixed text is only the fallback.
    TargetScopeInvalid,
    /// Background runs: the capability's `uses.agents` entry is `scoped: true` and the task has no target scope (400).
    TargetScopeRequired,
    /// Background runs: the task already has a different target scope (409).
    TargetScopeConflict,
    /// Background runs: the task already started a run without a scope, so one cannot be added now (409).
    TargetScopeTooLate,
    /// Exports: an id that is not a UUID, of another anchor or capability, not readable, or exports are off (one indistinguishable 404).
    UnknownExport,
    /// Exports: the bucket failed or stalled before the first byte of a read.
    ExportStorageUnavailable,
    /// Exports: 8 content reads in flight on this replica, or 2 for this capability; `Retry-After: 1`.
    ExportReadBusy,
}

impl Reason {
    /// The background-run start refusals, split out of `parts` (reached through `tool_gate_parts`' fallback).
    fn background_parts(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as S;
        match self {
            Reason::TaskSpendExceeded(crate::task_budget::Metric::Tokens) => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_spend_exceeded: task budget reached (tokens); the task can make no more model calls",
            ),
            Reason::TaskSpendExceeded(crate::task_budget::Metric::Cost) => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_spend_exceeded: task budget reached (cost); the task can make no more model calls",
            ),
            Reason::TaskSpendUnavailable => (
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "task_spend_unavailable: the task budget could not be checked; try again",
            ),
            Reason::TaskDeadlineTooClose => (
                S::CONFLICT,
                "invalid_request_error",
                "task_deadline_too_close: the task has under 30 seconds left; no run was started",
            ),
            Reason::IdempotencyKeyUsed => (
                S::CONFLICT,
                "invalid_request_error",
                "idempotency_key_used: this Idempotency-Key was used for a run that no longer exists; use a new key",
            ),
            Reason::RequestInProgress => (
                S::CONFLICT,
                "invalid_request_error",
                "request_in_progress: another start by this user is still running; retry",
            ),
            Reason::TooManyRuns => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "too_many_runs: this task already has the maximum number of running background runs",
            ),
            Reason::CapacityReached => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "capacity_reached: too many agent runs are running; try later",
            ),
            Reason::StartBusy => (
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "start_busy: too many agent runs are starting at once; retry shortly",
            ),
            Reason::DatabaseBusy => (
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "database_busy: the database was busy; retry",
            ),
            reason => reason.target_scope_parts(),
        }
    }

    /// The target-scope start refusals (docs/specs/2026-12-24-v2-task-target-scope.md section 6.2), split out of `background_parts`.
    fn target_scope_parts(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as S;
        match self {
            Reason::TargetScopeInvalid => (S::BAD_REQUEST, "invalid_request_error", "target_scope_invalid: the target scope is not valid"),
            Reason::TargetScopeRequired => (
                S::BAD_REQUEST,
                "invalid_request_error",
                "target_scope_required: this capability's runs need a target_scope and the task has none",
            ),
            Reason::TargetScopeConflict => (
                S::CONFLICT,
                "invalid_request_error",
                "target_scope_conflict: the task already has a different target scope; send the same scope or none",
            ),
            Reason::TargetScopeTooLate => (
                S::CONFLICT,
                "invalid_request_error",
                "target_scope_too_late: the task already started a run without a target scope; a scope cannot be added now",
            ),
            _ => self.export_parts(),
        }
    }

    /// The `/mcp` tool-gate refusals (403 `permission_error`) and the two `POST /v1/notices` refusals no other route shares, split out of `parts`.
    fn tool_gate_parts(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as S;
        match self {
            Reason::InvalidText => (
                S::BAD_REQUEST,
                "invalid_request_error",
                "invalid_text: text is empty after cleaning",
            ),
            Reason::NoticeRateLimited { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "rate_limited: at most 20 notices per user per capability per hour; see retry-after",
            ),
            Reason::ToolNotAllowed => (
                S::FORBIDDEN,
                "permission_error",
                "tool_not_allowed: the capability does not expose this tool",
            ),
            Reason::ToolPinUnverified => (
                S::FORBIDDEN,
                "permission_error",
                "tool_pin_unverified: the tool's listing could not be verified against its pin",
            ),
            Reason::OutsideRunScope => (
                S::FORBIDDEN,
                "permission_error",
                "outside_run_scope: the tool is outside this run's tools",
            ),
            Reason::OutsideKeyScope => (
                S::FORBIDDEN,
                "permission_error",
                "outside_key_scope: the tool is outside the API key's tool scope",
            ),
            Reason::ApprovalRequired => (
                S::FORBIDDEN,
                "permission_error",
                "approval_required: this tool requires user approval and cannot be called by a workload",
            ),
            Reason::GuardHopsRequired => (
                S::FORBIDDEN,
                "permission_error",
                "guard_hops_required: a capability that declares an on_tool_call or on_tool_result hook must call through the delegation it was handed, not its own token",
            ),
            _ => self.background_parts(),
        }
    }

    /// The export route refusals (docs/specs/2026-12-30-v2-run-file-export.md 8.7, 8.8), the end of `parts`' fallback chain.
    fn export_parts(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as S;
        match self {
            Reason::UnknownExport => (S::NOT_FOUND, "not_found_error", "not_found: unknown export"),
            Reason::ExportStorageUnavailable => (
                S::BAD_GATEWAY,
                "api_error",
                "upstream_unavailable: export storage is unavailable",
            ),
            Reason::ExportReadBusy => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "concurrency_cap: too many export reads in flight",
            ),
            _ => unreachable!("not a background-run or export reason"),
        }
    }

    fn parts(self) -> (StatusCode, &'static str, &'static str) {
        use StatusCode as S;
        match self {
            Reason::NoToken => (
                S::UNAUTHORIZED,
                "authentication_error",
                "no_token: a delegation token is required (x-api-key or x-kubeclaw-delegation)",
            ),
            Reason::BadToken => (
                S::UNAUTHORIZED,
                "authentication_error",
                "invalid_token: the delegation token was not accepted",
            ),
            Reason::TurnEnded => (S::UNAUTHORIZED, "authentication_error", "turn_ended: the turn this token was issued for has ended"),
            Reason::CallEnded => (S::UNAUTHORIZED, "authentication_error", "call_ended: the call this token was issued for has ended"),
            Reason::TokenRevoked => (S::UNAUTHORIZED, "authentication_error", "token_revoked: this service token has been revoked"),
            Reason::ConflictingCredentials => (
                S::BAD_REQUEST,
                "invalid_request_error",
                "conflicting_credentials: x-api-key and x-kubeclaw-delegation differ",
            ),
            Reason::InvalidRequest(m) => (S::BAD_REQUEST, "invalid_request_error", m),
            Reason::ModelNotAllowed => (
                S::BAD_REQUEST,
                "invalid_request_error",
                "model_not_allowed: this model is not allowed by the gateway",
            ),
            Reason::DepthExceeded => (
                S::FORBIDDEN,
                "permission_error",
                "depth_exceeded: the nested call depth limit was reached",
            ),
            Reason::PrincipalDisabled => (
                S::FORBIDDEN,
                "permission_error",
                "principal_disabled: the principal behind this token is disabled",
            ),
            Reason::ViaUnknown => (
                S::FORBIDDEN,
                "permission_error",
                "via_unknown: the calling workload is not registered",
            ),
            Reason::NotDeclared => (
                S::FORBIDDEN,
                "permission_error",
                "not_declared: the calling workload's manifest does not declare this target",
            ),
            Reason::NotPermitted => (
                S::FORBIDDEN,
                "permission_error",
                "not_permitted: the principal may not use this target",
            ),
            Reason::HookNotCallable => (
                S::FORBIDDEN,
                "permission_error",
                "hook_not_callable: reserved hook names cannot be called",
            ),
            Reason::ToolNotAllowed
            | Reason::ToolPinUnverified
            | Reason::OutsideRunScope
            | Reason::OutsideKeyScope
            | Reason::ApprovalRequired | Reason::GuardHopsRequired | Reason::TaskDeadlineTooClose | Reason::IdempotencyKeyUsed | Reason::RequestInProgress | Reason::TooManyRuns | Reason::CapacityReached | Reason::StartBusy | Reason::DatabaseBusy | Reason::TargetScopeInvalid | Reason::TargetScopeRequired | Reason::TargetScopeConflict | Reason::TargetScopeTooLate
            | Reason::TaskSpendExceeded(_) | Reason::TaskSpendUnavailable | Reason::InvalidText | Reason::NoticeRateLimited { .. } | Reason::UnknownExport | Reason::ExportStorageUnavailable | Reason::ExportReadBusy => self.tool_gate_parts(),
            Reason::WrongKind => (
                S::FORBIDDEN,
                "permission_error",
                "wrong_kind: the token's principal kind does not match its mode",
            ),
            Reason::AnonymousDenied => (
                S::FORBIDDEN,
                "permission_error",
                "anonymous_denied: this identity has no access",
            ),
            Reason::TargetUnknown => (
                S::FORBIDDEN,
                "permission_error",
                "target_unknown: the target capability is not registered",
            ),
            Reason::NotFound => (S::NOT_FOUND, "not_found_error", "not_found: unknown path"),
            Reason::OperationNotConfigured => (
                S::NOT_FOUND,
                "not_found_error",
                "operation_not_configured: this operation is not configured on the gateway",
            ),
            Reason::MethodNotAllowed => (
                S::METHOD_NOT_ALLOWED,
                "not_found_error",
                "method_not_allowed: unsupported method",
            ),
            Reason::BodyTooLarge => (
                S::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "request_too_large: the request body exceeds the gateway limit",
            ),
            Reason::BodyReadTimeout => (
                S::REQUEST_TIMEOUT,
                "request_timeout",
                "request_timeout: the request body was not received in time",
            ),
            Reason::BudgetExceeded => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "nested_budget_exceeded: this turn's nested call budget is used up",
            ),
            Reason::TaskEnded => (
                S::UNAUTHORIZED,
                "authentication_error",
                "task_ended: the task this token was issued for has ended",
            ),
            Reason::TaskNotRunning => (
                S::CONFLICT,
                "invalid_request_error",
                "task_not_running: the task is not running; do not retry",
            ),
            Reason::TaskBudgetExceeded => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_budget_exceeded: this task's nested call budget is used up",
            ),
            Reason::QuotaExceeded { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "quota_exceeded: quota exhausted; see retry-after",
            ),
            Reason::ServiceBudgetExceeded { .. } => (S::TOO_MANY_REQUESTS, "rate_limit_error", "service_budget_exceeded: the capability's service call rate is exhausted"),
            Reason::InvalidWorkloadToken => (
                S::UNAUTHORIZED,
                "authentication_error",
                "invalid_workload_token: the workload token was not accepted",
            ),
            Reason::ExchangeRateLimited { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "exchange_rate_limited: too many exchange attempts; see retry-after",
            ),
            Reason::TaskProgressRateLimited { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_progress_rate_limited: at most one progress update per task every 10 seconds; see retry-after",
            ),
            Reason::TokenReviewUnavailable => (
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "token_review_unavailable: the cluster could not verify the token; retry (never succeeds when KUBECLAW_JOB_RUNNER=none)",
            ),
            Reason::CredentialCheckUnavailable => (
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "credential_check_unavailable: the credential check could not complete; retry",
            ),
            Reason::NoConversation => (
                S::FORBIDDEN, "permission_error",
                "no_conversation: this token is not bound to a conversation (service tokens cannot fetch attachments)",
            ),
            Reason::AttachmentNotFound => (
                S::NOT_FOUND, "not_found_error",
                "attachment_not_found: no attachment with this handle in this conversation",
            ),
            Reason::AmbiguousHandle => (
                S::CONFLICT, "invalid_request_error",
                "ambiguous_handle: more than one attachment of this conversation matches this handle",
            ),
            Reason::OutputTooLarge => (
                S::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "output_too_large: the task's output would exceed the operator limit",
            ),
            Reason::OutputBusy => (
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "output_busy: too many output uploads are in progress; retry after 5 seconds",
            ),
            Reason::UsageBudgetExceeded { .. } => (
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "usage_budget_exceeded: a usage budget is exhausted; see retry-after",
            ),
            Reason::ConcurrencyCap => (S::TOO_MANY_REQUESTS, "rate_limit_error", "concurrency_cap: too many requests in flight"),
            Reason::UpstreamTransport => (
                S::BAD_GATEWAY,
                "api_error",
                "upstream_unavailable: the upstream could not be reached",
            ),
            Reason::UpstreamResponseTooLarge => (
                S::BAD_GATEWAY,
                "api_error",
                "upstream_response_too_large: the upstream response exceeded the gateway limit",
            ),
            Reason::GatewayTimeout => (
                S::GATEWAY_TIMEOUT,
                "timeout_error",
                "gateway_timeout: the request did not complete in time",
            ),
            Reason::Internal => (
                S::INTERNAL_SERVER_ERROR,
                "api_error",
                "internal_error: the gateway failed closed",
            ),
        }
    }
    pub fn status(self) -> StatusCode {
        self.parts().0
    }
    pub fn error_type(self) -> &'static str {
        self.parts().1
    }
    /// The refusals whose audit rows are never rate-limited (C11 D9): security-relevant, so every occurrence is recorded.
    pub const NEVER_AUDIT_LIMITED: [Reason; 7] = [
        Reason::BadToken,
        Reason::PrincipalDisabled,
        Reason::TokenRevoked,
        Reason::WrongKind,
        Reason::OutsideRunScope,
        Reason::OutsideKeyScope,
        Reason::InvalidWorkloadToken,
    ];

    pub fn is_never_audit_limited(self) -> bool {
        Self::NEVER_AUDIT_LIMITED.contains(&self)
    }

    /// The same set by wire code, for the `/mcp` tool exits that carry a code string. Derived from the variants, so a rename cannot drift.
    pub fn code_is_never_audit_limited(code: &str) -> bool {
        Self::NEVER_AUDIT_LIMITED.iter().any(|r| r.code() == code)
    }

    /// The message prefix before the first ':' -- what an audit row records.
    pub fn code(self) -> &'static str {
        self.parts().2.split(':').next().unwrap_or("")
    }
}

/// How a gateway operation renders its refusals (spec §3.5, D9). `/v1/messages` and `/mcp`
/// are Anthropic-shaped; `/v1/embeddings` and `/v1/chat/completions` are OpenAI-shaped. The message text is the same
/// fixed string for a reason in both shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorShape {
    Anthropic,
    OpenAi,
}

impl Reason {
    /// OpenAI `error.type` (spec §3.5). A total `match`: a new `Reason` must pick a type.
    fn openai_type(self) -> &'static str {
        use Reason::*;
        match self {
            NoToken | BadToken | TurnEnded | CallEnded | TokenRevoked | TaskEnded | InvalidWorkloadToken => {
                "authentication_error"
            }
            ConflictingCredentials
            | InvalidRequest(_)
            | InvalidText
            | ModelNotAllowed
            | MethodNotAllowed
            | BodyReadTimeout
            | BodyTooLarge
            | OutputTooLarge
            | TaskNotRunning
            | TaskDeadlineTooClose
            | IdempotencyKeyUsed
            | RequestInProgress
            | TargetScopeInvalid
            | TargetScopeRequired
            | TargetScopeConflict
            | TargetScopeTooLate
            | AmbiguousHandle => "invalid_request_error",
            DepthExceeded | PrincipalDisabled | ViaUnknown | NotDeclared | NotPermitted
            | HookNotCallable | ToolNotAllowed | ToolPinUnverified | OutsideRunScope | OutsideKeyScope | ApprovalRequired | GuardHopsRequired | WrongKind | AnonymousDenied | TargetUnknown
            | NoConversation => {
                "permission_error"
            }
            NotFound | OperationNotConfigured | AttachmentNotFound | UnknownExport => "not_found_error",
            BudgetExceeded
            | TaskBudgetExceeded
            | TaskSpendExceeded(_)
            | QuotaExceeded { .. }
            | ServiceBudgetExceeded { .. }
            | UsageBudgetExceeded { .. }
            | ExchangeRateLimited { .. }
            | TaskProgressRateLimited { .. }
            | NoticeRateLimited { .. }
            | TooManyRuns
            | CapacityReached
            | ConcurrencyCap
            | ExportReadBusy => "rate_limit_error",
            UpstreamTransport
            | UpstreamResponseTooLarge
            | GatewayTimeout
            | Internal
            | TokenReviewUnavailable
            | CredentialCheckUnavailable
            | TaskSpendUnavailable
            | StartBusy
            | DatabaseBusy
            | OutputBusy
            | ExportStorageUnavailable => "server_error",
        }
    }

    pub fn render(self, shape: ErrorShape) -> Response {
        self.render_message(shape, None)
    }

    /// [`Reason::render`] with `message` in place of the reason's fixed text (it must start with the reason's code).
    pub fn render_with_message(self, shape: ErrorShape, message: &str) -> Response {
        self.render_message(shape, Some(message))
    }

    fn render_message(self, shape: ErrorShape, custom: Option<&str>) -> Response {
        let (status, anthropic_type, fixed) = self.parts();
        let message = custom.unwrap_or(fixed);
        let mut resp = match shape {
            ErrorShape::Anthropic => (
                status,
                Json(serde_json::json!({
                    "type": "error",
                    "error": { "type": anthropic_type, "message": message }
                })),
            )
                .into_response(),
            ErrorShape::OpenAi => (
                status,
                Json(serde_json::json!({
                    "error": {
                        "message": message,
                        "type": self.openai_type(),
                        "code": self.code(),
                    }
                })),
            )
                .into_response(),
        };
        if let Reason::QuotaExceeded { retry_after_secs }
        | Reason::ServiceBudgetExceeded { retry_after_secs }
        | Reason::UsageBudgetExceeded { retry_after_secs }
        | Reason::ExchangeRateLimited { retry_after_secs }
        | Reason::NoticeRateLimited { retry_after_secs }
        | Reason::TaskProgressRateLimited { retry_after_secs } = self
        {
            resp.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(retry_after_secs));
        }
        if matches!(self, Reason::OutputBusy | Reason::CapacityReached | Reason::TooManyRuns) {
            resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(5u64));
        }
        if matches!(
            self,
            Reason::ConcurrencyCap
                | Reason::StartBusy
                | Reason::DatabaseBusy
                | Reason::TaskSpendUnavailable
                | Reason::ExportReadBusy
        ) {
            resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from(1u64));
        }
        resp.extensions_mut().insert(super::metrics::GatewayOutcome(self.code()));
        resp
    }
}

impl IntoResponse for Reason {
    fn into_response(self) -> Response {
        self.render(ErrorShape::Anthropic)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capacity_reached_is_a_coded_429_with_retry_after_five_in_both_shapes() {
        assert_eq!(Reason::CapacityReached.code(), "capacity_reached");
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = Reason::CapacityReached
                .render_with_message(shape, "capacity_reached: too many subagents are running; try later");
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "5");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let message = v["error"]["message"].as_str().unwrap();
            assert!(message.starts_with("capacity_reached: "), "{message}");
        }
    }

    #[tokio::test]
    async fn too_many_runs_is_a_coded_429_with_retry_after_five_in_both_shapes() {
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = Reason::TooManyRuns.render(shape);
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "5");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                v["error"]["message"],
                "too_many_runs: this task already has the maximum number of running background runs"
            );
            assert_eq!(Reason::TooManyRuns.code(), "too_many_runs");
        }
    }

    #[tokio::test]
    async fn concurrency_cap_carries_retry_after_one_in_both_shapes() {
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = Reason::ConcurrencyCap.render(shape);
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "1");
        }
    }

    #[tokio::test]
    async fn the_exchange_reasons_have_fixed_texts_types_and_retry_after() {
        use StatusCode as S;
        let limited = Reason::ExchangeRateLimited {
            retry_after_secs: 7,
        };
        for (reason, status, ty, code, text, openai) in [
            (
                Reason::InvalidWorkloadToken,
                S::UNAUTHORIZED,
                "authentication_error",
                "invalid_workload_token",
                "invalid_workload_token: the workload token was not accepted",
                "authentication_error",
            ),
            (
                limited,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "exchange_rate_limited",
                "exchange_rate_limited: too many exchange attempts; see retry-after",
                "rate_limit_error",
            ),
            (
                Reason::TokenReviewUnavailable,
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "token_review_unavailable",
                "token_review_unavailable: the cluster could not verify the token; retry (never succeeds when KUBECLAW_JOB_RUNNER=none)",
                "server_error",
            ),
            (
                Reason::CredentialCheckUnavailable,
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "credential_check_unavailable",
                "credential_check_unavailable: the credential check could not complete; retry",
                "server_error",
            ),
        ] {
            assert_eq!(
                (reason.status(), reason.error_type(), reason.code()),
                (status, ty, code),
                "{reason:?}"
            );
            for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
                let resp = reason.render(shape);
                let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(v["error"]["message"], text, "{reason:?} {shape:?}");
                if shape == ErrorShape::OpenAi {
                    assert_eq!(v["error"]["type"], openai);
                    assert_eq!(v["error"]["code"], code);
                }
            }
        }
        assert_eq!(
            limited
                .into_response()
                .headers()
                .get("retry-after")
                .unwrap(),
            "7"
        );
        assert!(
            Reason::InvalidWorkloadToken
                .into_response()
                .headers()
                .get("retry-after")
                .is_none(),
            "positive control"
        );
        assert!(
            Reason::CredentialCheckUnavailable
                .into_response()
                .headers()
                .get("retry-after")
                .is_none(),
            "no Retry-After on a credential-check failure"
        );
    }

    /// Spec §4.12, verbatim: (status, error.type) per reason.
    #[test]
    fn every_reason_maps_to_its_spec_status_and_error_type() {
        use StatusCode as S;
        let cases: &[(Reason, S, &str)] = &[
            (Reason::NoToken, S::UNAUTHORIZED, "authentication_error"),
            (Reason::BadToken, S::UNAUTHORIZED, "authentication_error"),
            (Reason::TurnEnded, S::UNAUTHORIZED, "authentication_error"),
            (Reason::TaskEnded, S::UNAUTHORIZED, "authentication_error"),
            (Reason::TaskNotRunning, S::CONFLICT, "invalid_request_error"),
            (Reason::OutputTooLarge, S::PAYLOAD_TOO_LARGE, "request_too_large"),
            (Reason::OutputBusy, S::SERVICE_UNAVAILABLE, "api_error"),
            (Reason::CapacityReached, S::TOO_MANY_REQUESTS, "rate_limit_error"),
            (Reason::TaskSpendExceeded(crate::task_budget::Metric::Tokens), S::TOO_MANY_REQUESTS, "rate_limit_error"),
            (Reason::TaskSpendUnavailable, S::SERVICE_UNAVAILABLE, "api_error"),
            (Reason::InvalidText, S::BAD_REQUEST, "invalid_request_error"),
            (Reason::NoticeRateLimited { retry_after_secs: 5 }, S::TOO_MANY_REQUESTS, "rate_limit_error"),
            (
                Reason::UsageBudgetExceeded { retry_after_secs: 1 },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::TaskBudgetExceeded,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::ServiceBudgetExceeded { retry_after_secs: 1 },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::TokenRevoked,
                S::UNAUTHORIZED,
                "authentication_error",
            ),
            (
                Reason::ConflictingCredentials,
                S::BAD_REQUEST,
                "invalid_request_error",
            ),
            (
                Reason::InvalidRequest("x"),
                S::BAD_REQUEST,
                "invalid_request_error",
            ),
            (
                Reason::ModelNotAllowed,
                S::BAD_REQUEST,
                "invalid_request_error",
            ),
            (Reason::DepthExceeded, S::FORBIDDEN, "permission_error"),
            (Reason::PrincipalDisabled, S::FORBIDDEN, "permission_error"),
            (Reason::ViaUnknown, S::FORBIDDEN, "permission_error"),
            (Reason::NotDeclared, S::FORBIDDEN, "permission_error"),
            (Reason::NotPermitted, S::FORBIDDEN, "permission_error"),
            (Reason::HookNotCallable, S::FORBIDDEN, "permission_error"),
            (Reason::ToolNotAllowed, S::FORBIDDEN, "permission_error"),
            (Reason::ToolPinUnverified, S::FORBIDDEN, "permission_error"),
            (Reason::OutsideRunScope, S::FORBIDDEN, "permission_error"),
            (Reason::OutsideKeyScope, S::FORBIDDEN, "permission_error"),
            (Reason::ApprovalRequired, S::FORBIDDEN, "permission_error"),
            (Reason::GuardHopsRequired, S::FORBIDDEN, "permission_error"),
            (Reason::WrongKind, S::FORBIDDEN, "permission_error"),
            (Reason::AnonymousDenied, S::FORBIDDEN, "permission_error"),
            (Reason::TargetUnknown, S::FORBIDDEN, "permission_error"),
            (Reason::NotFound, S::NOT_FOUND, "not_found_error"),
            (
                Reason::MethodNotAllowed,
                S::METHOD_NOT_ALLOWED,
                "not_found_error",
            ),
            (
                Reason::BodyTooLarge,
                S::PAYLOAD_TOO_LARGE,
                "request_too_large",
            ),
            (
                Reason::BudgetExceeded,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::QuotaExceeded {
                    retry_after_secs: 3,
                },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::ConcurrencyCap,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
            ),
            (
                Reason::BodyReadTimeout,
                S::REQUEST_TIMEOUT,
                "request_timeout",
            ),
            (Reason::UpstreamTransport, S::BAD_GATEWAY, "api_error"),
            (Reason::GatewayTimeout, S::GATEWAY_TIMEOUT, "timeout_error"),
            (Reason::Internal, S::INTERNAL_SERVER_ERROR, "api_error"),
            (Reason::UnknownExport, S::NOT_FOUND, "not_found_error"),
            (Reason::ExportStorageUnavailable, S::BAD_GATEWAY, "api_error"),
            (Reason::ExportReadBusy, S::TOO_MANY_REQUESTS, "rate_limit_error"),
        ];
        for (reason, status, ty) in cases {
            assert_eq!(reason.status(), *status, "{reason:?}");
            assert_eq!(reason.error_type(), *ty, "{reason:?}");
        }
    }

    #[tokio::test]
    async fn the_body_is_anthropic_shaped_with_a_fixed_message_and_retry_after_only_for_quota() {
        let resp = Reason::QuotaExceeded {
            retry_after_secs: 42,
        }
        .into_response();
        assert_eq!(resp.headers().get("retry-after").unwrap(), "42");
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "rate_limit_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("quota_exceeded"));
        // positive control: another refusal carries no retry-after
        assert!(Reason::NotPermitted
            .into_response()
            .headers()
            .get("retry-after")
            .is_none());
    }

    #[test]
    fn the_never_audit_limited_set_is_exactly_the_security_relevant_variants() {
        let codes: Vec<&str> = Reason::NEVER_AUDIT_LIMITED.iter().map(|r| r.code()).collect();
        assert_eq!(
            codes,
            ["invalid_token", "principal_disabled", "token_revoked", "wrong_kind", "outside_run_scope", "outside_key_scope", "invalid_workload_token"]
        );
        for r in Reason::NEVER_AUDIT_LIMITED {
            assert!(r.is_never_audit_limited() && Reason::code_is_never_audit_limited(r.code()), "{r:?}");
        }
        // D12: a flood code, so its audit rows stay rate-limited like every other flood refusal.
        for r in [
            Reason::NotDeclared,
            Reason::TurnEnded,
            Reason::DepthExceeded,
            Reason::NotPermitted,
            Reason::ToolNotAllowed,
            Reason::ServiceBudgetExceeded { retry_after_secs: 5 },
        ] {
            assert!(!r.is_never_audit_limited() && !Reason::code_is_never_audit_limited(r.code()), "{r:?}");
        }
        assert!(!Reason::code_is_never_audit_limited("bad_token"), "the old wrong spelling is not exempt");
    }

    #[test]
    fn code_is_the_message_prefix_used_in_audit_rows() {
        assert_eq!(Reason::NotDeclared.code(), "not_declared");
        assert_eq!(Reason::TurnEnded.code(), "turn_ended");
    }

    #[tokio::test]
    async fn approval_required_renders_the_exact_message_in_both_envelopes() {
        const M: &str = "approval_required: this tool requires user approval and cannot be called by a workload";
        assert_eq!(Reason::ApprovalRequired.code(), "approval_required");
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = Reason::ApprovalRequired.render(shape);
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["message"], M);
            assert_eq!(v["error"]["type"], "permission_error");
        }
    }

    #[test]
    fn operation_not_configured_is_a_404_not_found_error() {
        let r = Reason::OperationNotConfigured;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.error_type(), "not_found_error");
        assert_eq!(r.code(), "operation_not_configured");
    }

    /// Spec §3.5, row by row: (reason, status, OpenAI type, code).
    #[tokio::test]
    async fn the_openai_mapping_is_total_and_matches_the_spec_table() {
        use StatusCode as S;
        let rows: &[(Reason, S, &str, &str)] = &[
            (
                Reason::NoToken,
                S::UNAUTHORIZED,
                "authentication_error",
                "no_token",
            ),
            (
                Reason::BadToken,
                S::UNAUTHORIZED,
                "authentication_error",
                "invalid_token",
            ),
            (
                Reason::TurnEnded,
                S::UNAUTHORIZED,
                "authentication_error",
                "turn_ended",
            ),
            (
                Reason::TaskEnded,
                S::UNAUTHORIZED,
                "authentication_error",
                "task_ended",
            ),
            (
                Reason::TaskNotRunning,
                S::CONFLICT,
                "invalid_request_error",
                "task_not_running",
            ),
            (
                Reason::TaskBudgetExceeded,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_budget_exceeded",
            ),
            (
                Reason::TokenRevoked,
                S::UNAUTHORIZED,
                "authentication_error",
                "token_revoked",
            ),
            (
                Reason::ConflictingCredentials,
                S::BAD_REQUEST,
                "invalid_request_error",
                "conflicting_credentials",
            ),
            (
                Reason::InvalidRequest("invalid_request_error: x"),
                S::BAD_REQUEST,
                "invalid_request_error",
                "invalid_request_error",
            ),
            (
                Reason::ModelNotAllowed,
                S::BAD_REQUEST,
                "invalid_request_error",
                "model_not_allowed",
            ),
            (
                Reason::DepthExceeded,
                S::FORBIDDEN,
                "permission_error",
                "depth_exceeded",
            ),
            (
                Reason::PrincipalDisabled,
                S::FORBIDDEN,
                "permission_error",
                "principal_disabled",
            ),
            (
                Reason::ViaUnknown,
                S::FORBIDDEN,
                "permission_error",
                "via_unknown",
            ),
            (
                Reason::NotDeclared,
                S::FORBIDDEN,
                "permission_error",
                "not_declared",
            ),
            (
                Reason::NotPermitted,
                S::FORBIDDEN,
                "permission_error",
                "not_permitted",
            ),
            (
                Reason::WrongKind,
                S::FORBIDDEN,
                "permission_error",
                "wrong_kind",
            ),
            (
                Reason::AnonymousDenied,
                S::FORBIDDEN,
                "permission_error",
                "anonymous_denied",
            ),
            (
                Reason::TargetUnknown,
                S::FORBIDDEN,
                "permission_error",
                "target_unknown",
            ),
            (
                Reason::HookNotCallable,
                S::FORBIDDEN,
                "permission_error",
                "hook_not_callable",
            ),
            (
                Reason::ToolNotAllowed,
                S::FORBIDDEN,
                "permission_error",
                "tool_not_allowed",
            ),
            (
                Reason::ToolPinUnverified,
                S::FORBIDDEN,
                "permission_error",
                "tool_pin_unverified",
            ),
            (Reason::OutsideRunScope, S::FORBIDDEN, "permission_error", "outside_run_scope"),
            (Reason::OutsideKeyScope, S::FORBIDDEN, "permission_error", "outside_key_scope"),
            (
                Reason::ApprovalRequired,
                S::FORBIDDEN,
                "permission_error",
                "approval_required",
            ),
            (Reason::GuardHopsRequired, S::FORBIDDEN, "permission_error", "guard_hops_required"),
            (
                Reason::OperationNotConfigured,
                S::NOT_FOUND,
                "not_found_error",
                "operation_not_configured",
            ),
            (
                Reason::NotFound,
                S::NOT_FOUND,
                "not_found_error",
                "not_found",
            ),
            (
                Reason::MethodNotAllowed,
                S::METHOD_NOT_ALLOWED,
                "invalid_request_error",
                "method_not_allowed",
            ),
            (
                Reason::BodyReadTimeout,
                S::REQUEST_TIMEOUT,
                "invalid_request_error",
                "request_timeout",
            ),
            (
                Reason::BodyTooLarge,
                S::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                "request_too_large",
            ),
            (
                Reason::BudgetExceeded,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "nested_budget_exceeded",
            ),
            (
                Reason::QuotaExceeded {
                    retry_after_secs: 3,
                },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "quota_exceeded",
            ),
            (
                Reason::ConcurrencyCap,
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "concurrency_cap",
            ),
            (
                Reason::Internal,
                S::INTERNAL_SERVER_ERROR,
                "server_error",
                "internal_error",
            ),
            (
                Reason::UpstreamTransport,
                S::BAD_GATEWAY,
                "server_error",
                "upstream_unavailable",
            ),
            (
                Reason::UpstreamResponseTooLarge,
                S::BAD_GATEWAY,
                "server_error",
                "upstream_response_too_large",
            ),
            (
                Reason::GatewayTimeout,
                S::GATEWAY_TIMEOUT,
                "server_error",
                "gateway_timeout",
            ),
            (
                Reason::InvalidWorkloadToken,
                S::UNAUTHORIZED,
                "authentication_error",
                "invalid_workload_token",
            ),
            (
                Reason::ExchangeRateLimited {
                    retry_after_secs: 3,
                },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "exchange_rate_limited",
            ),
            (
                Reason::TokenReviewUnavailable,
                S::SERVICE_UNAVAILABLE,
                "server_error",
                "token_review_unavailable",
            ),
            (
                Reason::CredentialCheckUnavailable,
                S::SERVICE_UNAVAILABLE,
                "server_error",
                "credential_check_unavailable",
            ),
            (
                Reason::TaskProgressRateLimited {
                    retry_after_secs: 3,
                },
                S::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_progress_rate_limited",
            ),
            (Reason::NoConversation, S::FORBIDDEN, "permission_error", "no_conversation"),
            (Reason::AttachmentNotFound, S::NOT_FOUND, "not_found_error", "attachment_not_found"),
            (Reason::AmbiguousHandle, S::CONFLICT, "invalid_request_error", "ambiguous_handle"),
            (Reason::OutputTooLarge, S::PAYLOAD_TOO_LARGE, "invalid_request_error", "output_too_large"),
            (Reason::OutputBusy, S::SERVICE_UNAVAILABLE, "server_error", "output_busy"),
            (Reason::TaskDeadlineTooClose, S::CONFLICT, "invalid_request_error", "task_deadline_too_close"),
            (Reason::IdempotencyKeyUsed, S::CONFLICT, "invalid_request_error", "idempotency_key_used"),
            (Reason::RequestInProgress, S::CONFLICT, "invalid_request_error", "request_in_progress"),
            (Reason::TooManyRuns, S::TOO_MANY_REQUESTS, "rate_limit_error", "too_many_runs"),
            (Reason::CapacityReached, S::TOO_MANY_REQUESTS, "rate_limit_error", "capacity_reached"),
            (Reason::StartBusy, S::SERVICE_UNAVAILABLE, "server_error", "start_busy"),
            (Reason::DatabaseBusy, S::SERVICE_UNAVAILABLE, "server_error", "database_busy"),
            (Reason::TargetScopeInvalid, S::BAD_REQUEST, "invalid_request_error", "target_scope_invalid"),
            (Reason::TargetScopeRequired, S::BAD_REQUEST, "invalid_request_error", "target_scope_required"),
            (Reason::TargetScopeConflict, S::CONFLICT, "invalid_request_error", "target_scope_conflict"),
            (Reason::TargetScopeTooLate, S::CONFLICT, "invalid_request_error", "target_scope_too_late"),
            (Reason::CallEnded, S::UNAUTHORIZED, "authentication_error", "call_ended"),
            (Reason::TaskSpendExceeded(crate::task_budget::Metric::Cost), S::TOO_MANY_REQUESTS, "rate_limit_error", "task_spend_exceeded"),
            (Reason::TaskSpendUnavailable, S::SERVICE_UNAVAILABLE, "server_error", "task_spend_unavailable"),
            (Reason::InvalidText, S::BAD_REQUEST, "invalid_request_error", "invalid_text"),
            (Reason::NoticeRateLimited { retry_after_secs: 5 }, S::TOO_MANY_REQUESTS, "rate_limit_error", "rate_limited"),
            (Reason::UsageBudgetExceeded { retry_after_secs: 60 }, S::TOO_MANY_REQUESTS, "rate_limit_error", "usage_budget_exceeded"),
            (Reason::ServiceBudgetExceeded { retry_after_secs: 9 }, S::TOO_MANY_REQUESTS, "rate_limit_error", "service_budget_exceeded"),
            (Reason::UnknownExport, S::NOT_FOUND, "not_found_error", "not_found"),
            (Reason::ExportStorageUnavailable, S::BAD_GATEWAY, "server_error", "upstream_unavailable"),
            (Reason::ExportReadBusy, S::TOO_MANY_REQUESTS, "rate_limit_error", "concurrency_cap"),
        ];
        // Exhaustiveness guard: this `match` has no wildcard, so a new `Reason` variant fails to
        // compile here until it is given an index AND a row in the table above.
        let index = |r: &Reason| match r {
            Reason::NoToken => 0,
            Reason::ConflictingCredentials => 1,
            Reason::BadToken => 2,
            Reason::TurnEnded => 3,
            Reason::TokenRevoked => 4,
            Reason::DepthExceeded => 5,
            Reason::PrincipalDisabled => 6,
            Reason::ViaUnknown => 7,
            Reason::NotDeclared => 8,
            Reason::NotPermitted => 9,
            Reason::HookNotCallable => 10,
            Reason::WrongKind => 11,
            Reason::AnonymousDenied => 12,
            Reason::TargetUnknown => 13,
            Reason::BudgetExceeded => 14,
            Reason::QuotaExceeded { .. } => 15,
            Reason::ConcurrencyCap => 16,
            Reason::BodyTooLarge => 17,
            Reason::BodyReadTimeout => 18,
            Reason::InvalidRequest(_) => 19,
            Reason::ModelNotAllowed => 20,
            Reason::UpstreamTransport => 21,
            Reason::GatewayTimeout => 22,
            Reason::Internal => 23,
            Reason::NotFound => 24,
            Reason::MethodNotAllowed => 25,
            Reason::OperationNotConfigured => 26,
            Reason::UpstreamResponseTooLarge => 27,
            Reason::TaskEnded => 28,
            Reason::TaskNotRunning => 29,
            Reason::TaskBudgetExceeded => 30,
            Reason::InvalidWorkloadToken => 31,
            Reason::ExchangeRateLimited { .. } => 32,
            Reason::TokenReviewUnavailable => 33,
            Reason::CredentialCheckUnavailable => 34,
            Reason::ApprovalRequired => 35,
            Reason::TaskProgressRateLimited { .. } => 36,
            Reason::NoConversation => 37,
            Reason::AttachmentNotFound => 38,
            Reason::AmbiguousHandle => 39,
            Reason::OutputTooLarge => 40,
            Reason::OutputBusy => 41,
            Reason::ToolNotAllowed => 42,
            Reason::ToolPinUnverified => 43,
            Reason::UsageBudgetExceeded { .. } => 44,
            Reason::OutsideRunScope => 45,
            Reason::OutsideKeyScope => 46,
            Reason::GuardHopsRequired => 47,
            Reason::ServiceBudgetExceeded { .. } => 48,
            Reason::TaskDeadlineTooClose => 49,
            Reason::IdempotencyKeyUsed => 50,
            Reason::RequestInProgress => 51,
            Reason::TooManyRuns => 52,
            Reason::StartBusy => 53,
            Reason::DatabaseBusy => 54,
            Reason::CapacityReached => 55,
            Reason::TargetScopeInvalid => 56,
            Reason::TargetScopeRequired => 57,
            Reason::TargetScopeConflict => 58,
            Reason::TargetScopeTooLate => 59,
            Reason::CallEnded => 60,
            Reason::TaskSpendExceeded(_) => 61,
            Reason::TaskSpendUnavailable => 62,
            Reason::InvalidText => 63,
            Reason::NoticeRateLimited { .. } => 64,
            Reason::UnknownExport => 65,
            Reason::ExportStorageUnavailable => 66,
            Reason::ExportReadBusy => 67,
        };
        let mut covered: Vec<usize> = rows.iter().map(|r| index(&r.0)).collect();
        covered.sort_unstable();
        assert_eq!(
            covered,
            (0..68).collect::<Vec<_>>(),
            "every Reason has exactly one row"
        );
        for (reason, status, ty, code) in rows {
            let resp = reason.render(ErrorShape::OpenAi);
            assert_eq!(resp.status(), *status, "{reason:?}");
            let has_retry = resp.headers().get("retry-after").is_some();
            assert_eq!(
                has_retry,
                matches!(
                    reason,
                    Reason::QuotaExceeded { .. }
                        | Reason::ServiceBudgetExceeded { .. }
                        | Reason::UsageBudgetExceeded { .. }
                        | Reason::ExchangeRateLimited { .. }
                        | Reason::TaskProgressRateLimited { .. }
                        | Reason::NoticeRateLimited { .. }
                        | Reason::OutputBusy
                        | Reason::CapacityReached
                        | Reason::TooManyRuns
                        | Reason::StartBusy
                        | Reason::DatabaseBusy
                        | Reason::ConcurrencyCap
                        | Reason::TaskSpendUnavailable
                        | Reason::ExportReadBusy
                ),
                "{reason:?}"
            );
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(v.get("type").is_none(), "no Anthropic envelope: {reason:?}");
            assert_eq!(v["error"]["type"], *ty, "{reason:?}");
            assert_eq!(v["error"]["code"], *code, "{reason:?}");
            assert_eq!(
                v["error"].as_object().unwrap().len(),
                3,
                "exactly message/type/code"
            );
            assert!(
                v["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("{code}: ")),
                "{reason:?}"
            );
        }
    }

    /// D12: the refusal in both envelopes: the fixed text, the `rate_limit_error` type, and `Retry-After` carrying the seconds left.
    #[tokio::test]
    async fn service_budget_exceeded_renders_in_both_envelopes_with_retry_after() {
        const M: &str = "service_budget_exceeded: the capability's service call rate is exhausted";
        let r = Reason::ServiceBudgetExceeded { retry_after_secs: 37 };
        assert_eq!(r.code(), "service_budget_exceeded");
        assert_eq!((r.status(), r.error_type()), (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"));
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = r.render(shape);
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "37", "{shape:?}");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let expect = match shape {
                ErrorShape::Anthropic => serde_json::json!({"type":"error","error":{"type":"rate_limit_error","message":M}}),
                ErrorShape::OpenAi => serde_json::json!({"error":{"message":M,"type":"rate_limit_error","code":"service_budget_exceeded"}}),
            };
            assert_eq!(v, expect, "{shape:?}");
        }
        // the /mcp route renders a Reason through into_response (the Anthropic shape)
        let resp = r.into_response();
        assert_eq!(resp.headers().get(RETRY_AFTER).unwrap(), "37");
        assert_eq!(resp.extensions().get::<super::super::metrics::GatewayOutcome>().map(|o| o.0), Some("service_budget_exceeded"));
    }

    #[tokio::test]
    async fn call_ended_renders_401_in_both_error_shapes() {
        const M: &str = "call_ended: the call this token was issued for has ended";
        assert_eq!(Reason::CallEnded.code(), "call_ended");
        assert!(!Reason::CallEnded.is_never_audit_limited(), "a flood code: its audit rows stay rate-limited like turn_ended");
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = Reason::CallEnded.render(shape);
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{shape:?}");
            assert!(resp.headers().get(RETRY_AFTER).is_none(), "the refusal is final: no retry hint");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let expect = match shape {
                ErrorShape::Anthropic => serde_json::json!({"type":"error","error":{"type":"authentication_error","message":M}}),
                ErrorShape::OpenAi => serde_json::json!({"error":{"message":M,"type":"authentication_error","code":"call_ended"}}),
            };
            assert_eq!(v, expect, "{shape:?}");
        }
    }

    #[tokio::test]
    async fn the_export_reasons_render_their_fixed_texts() {
        for (reason, status, message, retry) in [
            (Reason::UnknownExport, StatusCode::NOT_FOUND, "not_found: unknown export", None),
            (
                Reason::ExportStorageUnavailable,
                StatusCode::BAD_GATEWAY,
                "upstream_unavailable: export storage is unavailable",
                None,
            ),
            (
                Reason::ExportReadBusy,
                StatusCode::TOO_MANY_REQUESTS,
                "concurrency_cap: too many export reads in flight",
                Some("1"),
            ),
        ] {
            let resp = reason.into_response();
            assert_eq!(resp.status(), status, "{reason:?}");
            assert_eq!(resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()), retry, "{reason:?}");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["message"], message);
        }
    }

    #[test]
    fn the_task_reasons_have_stable_codes() {
        assert_eq!(Reason::TaskEnded.code(), "task_ended");
        assert_eq!(Reason::TaskNotRunning.code(), "task_not_running");
        assert_eq!(Reason::TaskBudgetExceeded.code(), "task_budget_exceeded");
    }

    #[tokio::test]
    async fn the_two_new_reasons_render_in_both_error_shapes() {
        use crate::task_budget::Metric;
        let cases = [
            (
                Reason::TaskSpendExceeded(Metric::Tokens),
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_spend_exceeded: task budget reached (tokens); the task can make no more model calls",
                None,
            ),
            (
                Reason::TaskSpendExceeded(Metric::Cost),
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit_error",
                "task_spend_exceeded: task budget reached (cost); the task can make no more model calls",
                None,
            ),
            (
                Reason::TaskSpendUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
                "task_spend_unavailable: the task budget could not be checked; try again",
                Some("1"),
            ),
        ];
        for (reason, status, ty, message, retry) in cases {
            for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
                let resp = reason.render(shape);
                assert_eq!(resp.status(), status, "{reason:?}");
                assert_eq!(resp.headers().get("retry-after").and_then(|v| v.to_str().ok()), retry, "{reason:?}");
                let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(v["error"]["message"], message);
                if shape == ErrorShape::Anthropic {
                    assert_eq!(v["error"]["type"], ty);
                } else {
                    assert_eq!(v["error"]["code"], reason.code());
                }
            }
        }
        assert_eq!(Reason::TaskSpendExceeded(Metric::Cost).code(), "task_spend_exceeded");
        assert_eq!(Reason::TaskSpendUnavailable.code(), "task_spend_unavailable");
    }

    #[test]
    fn reason_indexes_are_unique_and_cover_the_new_reasons() {
        use crate::task_budget::Metric;
        // The exhaustive index table of `the_openai_mapping_is_total_and_matches_the_spec_table` has one row per reason and fails to
        // compile for a missing variant; here the three task-budget codes are pairwise distinct.
        let codes = [
            Reason::TaskBudgetExceeded.code(),
            Reason::TaskSpendExceeded(Metric::Tokens).code(),
            Reason::TaskSpendUnavailable.code(),
        ];
        let unique: std::collections::BTreeSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len());
    }

    #[tokio::test]
    async fn the_nested_call_budget_reason_still_renders_its_own_message() {
        let resp = Reason::TaskBudgetExceeded.render(ErrorShape::Anthropic);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"]["message"], "task_budget_exceeded: this task's nested call budget is used up");
        assert_eq!(Reason::TaskBudgetExceeded.code(), "task_budget_exceeded");
    }

    #[tokio::test]
    async fn the_anthropic_render_is_unchanged_and_both_shapes_share_the_message_text() {
        let body = |r: Reason, shape| async move {
            let resp = r.render(shape);
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        assert_eq!(
            body(Reason::NotPermitted, ErrorShape::Anthropic).await,
            serde_json::json!({"type":"error","error":{"type":"permission_error",
                "message":"not_permitted: the principal may not use this target"}})
        );
        for r in [
            Reason::NoToken,
            Reason::ConflictingCredentials,
            Reason::NotPermitted,
        ] {
            let a = body(r, ErrorShape::Anthropic).await;
            let o = body(r, ErrorShape::OpenAi).await;
            assert_eq!(
                a["error"]["message"], o["error"]["message"],
                "{r:?}: one fixed text per reason"
            );
        }
        // into_response is the Anthropic shape (what /mcp and the router fallbacks use)
        let resp = Reason::NotFound.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["type"],
            "error"
        );
    }

    #[tokio::test]
    async fn task_progress_rate_limited_renders_429_with_retry_after_in_both_envelopes() {
        const M: &str = "task_progress_rate_limited: at most one progress update per task every 10 seconds; see retry-after";
        let r = Reason::TaskProgressRateLimited {
            retry_after_secs: 7,
        };
        assert_eq!(r.code(), "task_progress_rate_limited");
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = r.render(shape);
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(resp.headers().get("retry-after").unwrap(), "7");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(
                text.contains(M) && text.contains("rate_limit_error"),
                "{shape:?}: {text}"
            );
        }
    }

    #[tokio::test]
    async fn the_output_reasons_render_413_and_503_with_retry_after_only_on_busy_in_both_envelopes() {
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let big = Reason::OutputTooLarge.render(shape);
            assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert!(big.headers().get("retry-after").is_none());
            let bytes = axum::body::to_bytes(big.into_body(), 4096).await.unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(text.contains("output_too_large: the task's output would exceed the operator limit"), "{shape:?}: {text}");
            let busy = Reason::OutputBusy.render(shape);
            assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(busy.headers().get("retry-after").unwrap(), "5", "{shape:?}");
            let bytes = axum::body::to_bytes(busy.into_body(), 4096).await.unwrap();
            assert!(String::from_utf8(bytes.to_vec()).unwrap().contains("output_busy:"), "{shape:?}");
        }
        assert_eq!((Reason::OutputTooLarge.error_type(), Reason::OutputTooLarge.code()), ("request_too_large", "output_too_large"));
        assert_eq!((Reason::OutputBusy.error_type(), Reason::OutputBusy.code()), ("api_error", "output_busy"));
    }

    #[tokio::test]
    async fn usage_budget_exceeded_renders_its_message_and_retry_after_in_both_envelopes_and_leaves_the_nested_budget_alone() {
        let r = Reason::UsageBudgetExceeded { retry_after_secs: 3600 };
        let text = "usage_budget_exceeded: usage budget reached (group eng, month); resets at 2026-01-01T00:00:00Z";
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            let resp = r.render_with_message(shape, text);
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(resp.headers().get("retry-after").unwrap(), "3600", "{shape:?}");
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["error"]["message"], text, "{shape:?}");
            assert_eq!(v["error"]["type"], "rate_limit_error");
            if shape == ErrorShape::OpenAi {
                assert_eq!(v["error"]["code"], "usage_budget_exceeded");
            }
        }
        assert_eq!(r.code(), "usage_budget_exceeded");
        assert_eq!(Reason::BudgetExceeded.code(), "nested_budget_exceeded", "the nested-call budget is untouched");
    }

    #[tokio::test]
    async fn the_attachment_reasons_have_fixed_codes_statuses_and_types_in_both_shapes() {
        use StatusCode as S;
        for (reason, status, ty, code, openai) in [
            (Reason::NoConversation, S::FORBIDDEN, "permission_error", "no_conversation", "permission_error"),
            (Reason::OutputTooLarge, S::PAYLOAD_TOO_LARGE, "request_too_large", "output_too_large", "invalid_request_error"),
            (Reason::OutputBusy, S::SERVICE_UNAVAILABLE, "api_error", "output_busy", "server_error"),
            (Reason::AttachmentNotFound, S::NOT_FOUND, "not_found_error", "attachment_not_found", "not_found_error"),
            (Reason::AmbiguousHandle, S::CONFLICT, "invalid_request_error", "ambiguous_handle", "invalid_request_error"),
        ] {
            assert_eq!((reason.status(), reason.error_type(), reason.code()), (status, ty, code), "{reason:?}");
            for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
                let resp = reason.render(shape);
                let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert!(v["error"]["message"].as_str().unwrap().starts_with(&format!("{code}: ")), "{v}");
                if shape == ErrorShape::OpenAi {
                    assert_eq!(v["error"]["type"], openai);
                }
            }
        }
    }

    #[tokio::test]
    async fn new_reasons_have_fixed_status_type_and_retry_after() {
        use StatusCode as S;
        for (reason, status, ty, code, text, retry) in [
            (
                Reason::TaskDeadlineTooClose,
                S::CONFLICT,
                "invalid_request_error",
                "task_deadline_too_close",
                "task_deadline_too_close: the task has under 30 seconds left; no run was started",
                false,
            ),
            (
                Reason::IdempotencyKeyUsed,
                S::CONFLICT,
                "invalid_request_error",
                "idempotency_key_used",
                "idempotency_key_used: this Idempotency-Key was used for a run that no longer exists; use a new key",
                false,
            ),
            (
                Reason::RequestInProgress,
                S::CONFLICT,
                "invalid_request_error",
                "request_in_progress",
                "request_in_progress: another start by this user is still running; retry",
                false,
            ),
            (
                Reason::StartBusy,
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "start_busy",
                "start_busy: too many agent runs are starting at once; retry shortly",
                true,
            ),
            (
                Reason::DatabaseBusy,
                S::SERVICE_UNAVAILABLE,
                "api_error",
                "database_busy",
                "database_busy: the database was busy; retry",
                true,
            ),
            (
                Reason::TargetScopeInvalid,
                S::BAD_REQUEST,
                "invalid_request_error",
                "target_scope_invalid",
                "target_scope_invalid: the target scope is not valid",
                false,
            ),
            (
                Reason::TargetScopeRequired,
                S::BAD_REQUEST,
                "invalid_request_error",
                "target_scope_required",
                "target_scope_required: this capability's runs need a target_scope and the task has none",
                false,
            ),
            (
                Reason::TargetScopeConflict,
                S::CONFLICT,
                "invalid_request_error",
                "target_scope_conflict",
                "target_scope_conflict: the task already has a different target scope; send the same scope or none",
                false,
            ),
            (
                Reason::TargetScopeTooLate,
                S::CONFLICT,
                "invalid_request_error",
                "target_scope_too_late",
                "target_scope_too_late: the task already started a run without a target scope; a scope cannot be added now",
                false,
            ),
        ] {
            assert_eq!((reason.status(), reason.error_type(), reason.code()), (status, ty, code), "{reason:?}");
            for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
                let resp = reason.render(shape);
                assert_eq!(resp.status(), status);
                let header = resp.headers().get(RETRY_AFTER).map(|v| v.to_str().unwrap().to_string());
                assert_eq!(header, retry.then(|| "1".to_string()), "{reason:?} {shape:?}");
                let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(v["error"]["message"], text, "{reason:?} {shape:?}");
            }
        }
    }

    #[tokio::test]
    async fn gateway_error_tables_cover_the_four_new_reasons() {
        for (reason, status, code) in [
            (Reason::TargetScopeInvalid, StatusCode::BAD_REQUEST, "target_scope_invalid"),
            (Reason::TargetScopeRequired, StatusCode::BAD_REQUEST, "target_scope_required"),
            (Reason::TargetScopeConflict, StatusCode::CONFLICT, "target_scope_conflict"),
            (Reason::TargetScopeTooLate, StatusCode::CONFLICT, "target_scope_too_late"),
        ] {
            assert_eq!((reason.status(), reason.error_type(), reason.code()), (status, "invalid_request_error", code));
            assert!(!Reason::code_is_never_audit_limited(code), "a start refusal is not a flood code");
            for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
                let resp = reason.render_with_message(shape, &format!("{code}: custom"));
                assert_eq!(resp.status(), status);
                assert!(resp.headers().get(RETRY_AFTER).is_none(), "{code}: not retryable as sent");
            }
        }
    }
}
