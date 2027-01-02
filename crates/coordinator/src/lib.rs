//! KubeClaw v2 coordinator: the turn-loop runtime (architecture spec §7).
//! This crate currently provides the gRPC `ChannelService` server (M2a
//! Task 1) and its connection registry; the turn loop, LLM provider and Job
//! runner land in later M2a tasks.

pub mod activity;
pub mod admin;
pub(crate) mod agent_names;
pub mod audio_config;
pub mod auth;
pub mod blob;
pub mod capability;
pub mod channel;
pub mod config;
pub mod db_metrics;
pub mod delegation;
pub mod egress;
pub mod egress_reload;
pub mod export;
pub mod fake_sync;
pub mod forward;
pub mod gateway;
pub mod hook_notice;
pub mod parked_notice;
pub mod identity_link;
pub mod ids;
pub mod jobs;
pub mod leader;
pub mod lifecycle;
pub mod llm;
pub mod metrics;
pub mod net;
pub mod oidc_issuer;
pub mod output_rules;
pub mod peer_check;
pub mod principal_claims;
pub mod principal_erase;
pub mod self_erase;
pub mod capability_notice;
pub mod quota;
pub mod replica;
pub mod replica_prune;
pub mod outbox_metrics;
pub mod retention;
pub mod readiness;
pub mod registration;
pub mod admin_prune;
pub mod registry_sync;
pub mod schedule;
pub mod schema_guard;
pub mod secrets;
pub mod signal_bus;
pub mod signal_keyed;
pub mod server;
pub mod singleton;
pub mod singletons;
pub mod supervise;
pub mod target_scope_metrics;
pub mod task;
pub mod task_budget;
pub mod turn;
pub mod usage;
pub mod workspace_frame;

pub use admin::{router as admin_router, AdminState};
pub use auth::{
    set_clock_skew_leeway, Authenticator, Credentials, LocalAuthenticator, MatrixVerifier, OidcClaims,
    OidcVerifier, OidcVerifyError, Principal, SignedWebhookVerifier,
};
pub use blob::{router as blob_router, BlobState};
pub use capability::{
    CallContext, CallOutcome, CallResult, CapabilityClient, CapabilityError, ErrorClass,
    FakeCapability, HttpMcpClient, McpTool, UserCredentialToken,
};
pub use channel::registry::{ConnectionRegistry, RouteOutcome};
pub use channel::sink::RegistryOutboundSink;
pub use channel::ChannelServiceImpl;
pub use config::CoordinatorConfig;
pub use ids::{ConversationId, ScheduleId, TurnId};
pub use jobs::{
    FakeJobRunner, JobResult, JobRunner, K8sJobRunner, ServiceGrant, ToolInvocation,
    ToolManifestRow,
};
pub use llm::{AnthropicProvider, FakeLlm, LlmProvider};
pub use schedule::{CancelScheduleBuiltin, ListSchedulesBuiltin, ScheduleTurnBuiltin};
pub use secrets::resolve::{ServiceContext, TurnOrigin};
pub use task::tools::{CancelTaskBuiltin, JoinTasksBuiltin, ListTasksBuiltin};
pub use turn::attachment_tools::{ListAttachmentsBuiltin, ReadAttachmentBuiltin};
pub use turn::read_message::ReadMessageBuiltin;
pub use turn::{run_turn, OutboundSink, TurnContext, TurnDeps};

/// Renders a caught panic payload as a short string for logging (Task 10
/// fix: every spawned task that now recovers from a panic needs to log
/// what it was). Handles the two payload shapes `panic!`/`.unwrap()`
/// actually produce -- `&'static str` for a string-literal panic, `String`
/// for a formatted one -- and falls back to a fixed label for anything
/// else rather than failing to log at all.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::panic_message;

    /// Runs `f`, which must panic, and returns `panic_message`'s rendering
    /// of the real payload `catch_unwind` produces -- not a hand-built
    /// `Box<dyn Any>` standing in for one. `catch_unwind` prints the panic
    /// to stderr by default via the global panic hook; swapped out for a
    /// no-op hook for the duration of the call and restored afterward so
    /// three deliberately-panicking tests don't spam `cargo test` output
    /// with backtraces that are the point of the test, not a symptom of a
    /// bug in it.
    fn catch_panic_message<F: FnOnce() + std::panic::UnwindSafe>(f: F) -> String {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(f);
        std::panic::set_hook(prev_hook);
        let payload = result.expect_err("the closure under test must panic");
        panic_message(&*payload)
    }

    /// The only shape exercised transitively today: a bare `panic!("literal")`
    /// hands `catch_unwind` a `&'static str` payload.
    #[test]
    fn renders_a_static_str_payload_from_a_literal_panic() {
        let msg = catch_panic_message(|| panic!("literal panic message"));
        assert_eq!(msg, "literal panic message");
    }

    /// `panic!("{}", ...)` formats first and hands `catch_unwind` an owned
    /// `String`, not a `&'static str` -- a distinct downcast target that
    /// the literal-panic test above cannot exercise.
    #[test]
    fn renders_a_string_payload_from_a_formatted_panic() {
        let detail = "formatted".to_string();
        let msg = catch_panic_message(move || panic!("{detail} panic message"));
        assert_eq!(msg, "formatted panic message");
    }

    /// `std::panic::panic_any` is the only way to produce a payload that is
    /// neither `&str` nor `String` -- both downcasts must miss and fall
    /// through to the fixed label, not (for example) a `Debug`-formatted
    /// `"42"` that would look like a real message but isn't one this
    /// function promises to produce.
    #[test]
    fn falls_back_to_a_fixed_label_for_a_non_string_payload() {
        let msg = catch_panic_message(|| std::panic::panic_any(42u32));
        assert_eq!(
            msg, "non-string panic payload",
            "a non-string payload must render as the intended fallback, not a misleading \
             stand-in for a real message"
        );
    }
}

#[cfg(test)]
pub(crate) mod source_scan;

#[cfg(test)]
mod fn_length_ratchet;

#[cfg(test)]
mod schedule_controls_scan;

#[cfg(test)]
mod pool_scan_tests;

#[cfg(test)]
mod sql_boundary_tests;
