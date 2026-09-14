//! KubeClaw v2 coordinator: the turn-loop runtime (architecture spec §7).
//! This crate currently provides the gRPC `ChannelService` server (M2a
//! Task 1) and its connection registry; the turn loop, LLM provider and Job
//! runner land in later M2a tasks.

pub mod channel;
pub mod config;
pub mod ids;
pub mod jobs;
pub mod llm;
pub mod quota;
pub mod schedule;
pub mod turn;

pub use channel::registry::{ConnectionRegistry, RouteOutcome};
pub use channel::sink::RegistryOutboundSink;
pub use channel::ChannelServiceImpl;
pub use config::CoordinatorConfig;
pub use ids::{ConversationId, ScheduleId, TurnId};
pub use jobs::{
    FakeJobRunner, JobResult, JobRunner, K8sJobRunner, ToolInvocation, ToolManifestRow,
};
pub use llm::{AnthropicProvider, FakeLlm, LlmProvider};
pub use schedule::ScheduleTurnBuiltin;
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
