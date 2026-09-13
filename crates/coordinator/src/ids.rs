//! Cross-task identifiers, per the M2a Interface Contract. `ConversationId`
//! and `ScheduleId` are re-exports, not new types: they are defined once in
//! `kubeclaw-store` (Task 2), because that crate's own public functions
//! (`load_conversation`, `create_schedule`, ...) need to return them, and
//! `kubeclaw-store` cannot depend on this crate (the dependency runs the
//! other way). Re-exporting here means the turn loop and every later task
//! import one name, `kubeclaw_coordinator::ids::ConversationId`, regardless
//! of which crate physically defines it.
pub use kubeclaw_store::conversation::ConversationId;
pub use kubeclaw_store::schedule::ScheduleId;

/// A single turn's identifier. Carried on the wire as a plain `String` in
/// `OutboundStart.turn_id` / `OutboundChunk.turn_id` / `OutboundEnd.turn_id`
/// (the proto has no room to change that); this newtype exists for the
/// turn-loop task's own internal bookkeeping, where a bare `String` would
/// be easy to mix up with a `conversation_ref` or a native channel id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnId(pub String);
