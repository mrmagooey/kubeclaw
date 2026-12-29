//! The cause carried by the task-ended notification of a capability task
//! (docs/specs/2026-12-26-v2-guard-coverage.md GC17, section 4). The vocabularies are closed: every value a
//! `source = 'capability'` row can store when it ends maps to one [`EndReason`] and one [`Actor`]. The mapping reads the
//! row's status, `cancel_reason` and the PREFIX of `cancelled_by` (the text before the first `:`); the id after the colon
//! is never read and never forwarded.

use kubeclaw_metrics::CounterVec;
use kubeclaw_store::task::TaskRow;

/// Capability task-ended notices by outcome (docs/specs/2026-12-26-v2-guard-coverage.md GC19).
pub static NOTICES: CounterVec = CounterVec::new(
    "kubeclaw_capability_cancel_notices_total",
    "Capability task-ended notices by outcome: delivered, retried (a failed attempt that was rescheduled), expired (older than 24 hours and never delivered), skipped (closed without a call).",
    &["outcome"],
);

/// What became of one notice (the closed `outcome` label).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    Retried,
    Expired,
    Skipped,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Delivered => "delivered",
            Outcome::Retried => "retried",
            Outcome::Expired => "expired",
            Outcome::Skipped => "skipped",
        }
    }
}

/// Adds `n` to the series of `outcome`.
pub fn count(outcome: Outcome, n: u64) {
    NOTICES.add(&[outcome.label()], n);
}

/// Appends the family to a `/metrics` body; the four closed series exist at 0.
pub fn render(out: &mut String) {
    for o in [
        Outcome::Delivered,
        Outcome::Retried,
        Outcome::Expired,
        Outcome::Skipped,
    ] {
        NOTICES.with(&[o.label()]);
    }
    NOTICES.render(out);
}

/// Why a task ended without a completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    Deadline,
    Cancelled,
    CapabilityRemoved,
    TasksUndeclared,
    ConversationDeleted,
    Refused,
    Other,
}

impl EndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            EndReason::Deadline => "deadline",
            EndReason::Cancelled => "cancelled",
            EndReason::CapabilityRemoved => "capability_removed",
            EndReason::TasksUndeclared => "tasks_undeclared",
            EndReason::ConversationDeleted => "conversation_deleted",
            EndReason::Refused => "refused",
            EndReason::Other => "other",
        }
    }
}

/// Who ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    User,
    Operator,
    /// A capability that cancelled its own task, or the child of an agent run it cancelled through the agent-runs route.
    Capability,
    System,
}

impl Actor {
    pub fn as_str(self) -> &'static str {
        match self {
            Actor::User => "user",
            Actor::Operator => "operator",
            Actor::Capability => "capability",
            Actor::System => "system",
        }
    }
}

/// The text before the first `:` (the whole text when there is none).
fn prefix(cancelled_by: &str) -> &str {
    cancelled_by.split(':').next().unwrap_or("")
}

/// The pure mapping of spec section 4 over `(status, cancel_reason, prefix of cancelled_by)`.
pub fn end_reason_and_actor(
    status: &str,
    cancel_reason: Option<&str>,
    cancelled_by: Option<&str>,
) -> (EndReason, Actor) {
    if status == "timed_out" {
        return (EndReason::Deadline, Actor::System);
    }
    if status != "cancelled" {
        return (EndReason::Other, Actor::System);
    }
    match cancel_reason {
        Some("capability_removed") => (EndReason::CapabilityRemoved, Actor::Operator),
        Some("tasks_undeclared") => (EndReason::TasksUndeclared, Actor::Operator),
        Some("conversation_deleted") => (EndReason::ConversationDeleted, Actor::User),
        Some("quota" | "anonymous" | "task_limit") => (EndReason::Refused, Actor::System),
        Some("cancelled") => match cancelled_by.map(prefix) {
            Some("tool" | "api") => (EndReason::Cancelled, Actor::User),
            Some("admin") => (EndReason::Cancelled, Actor::Operator),
            // A capability ending its own task (`capability-self`), or a child cancelled through the agent-runs route
            // (`capability`).
            Some("capability-self" | "capability") => (EndReason::Cancelled, Actor::Capability),
            _ => (EndReason::Other, Actor::System),
        },
        _ => (EndReason::Other, Actor::System),
    }
}

/// `true` for a row whose principal's data was erased (a self-erase, an operator erase's direct update, or an already
/// scrubbed row): such a row is closed without minting an identity token.
pub fn is_erased(row: &TaskRow) -> bool {
    erased_markers(row.cancelled_by.as_deref(), &row.conversation_ref)
}

pub(crate) fn erased_markers(cancelled_by: Option<&str>, conversation_ref: &str) -> bool {
    cancelled_by.is_some_and(|c| c == "system:principal_erased" || c.starts_with("self:"))
        || conversation_ref == "erased:principal"
}

/// The pair for a stored row.
pub fn pair_of(row: &TaskRow) -> (EndReason, Actor) {
    end_reason_and_actor(
        row.status.as_str(),
        row.cancel_reason.as_deref(),
        row.cancelled_by.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use Actor as A;
    use EndReason as R;

    fn m(s: &str, r: Option<&str>, b: Option<&str>) -> (R, A) {
        end_reason_and_actor(s, r, b)
    }

    #[test]
    fn the_outcome_counter_renders_four_closed_series_at_zero() {
        let mut out = String::new();
        render(&mut out);
        assert!(
            out.contains("# TYPE kubeclaw_capability_cancel_notices_total counter\n"),
            "{out}"
        );
        for o in ["delivered", "retried", "expired", "skipped"] {
            let line = format!("kubeclaw_capability_cancel_notices_total{{outcome=\"{o}\"}} ");
            assert!(out.contains(&line), "{o}: {out}");
        }
        let series = out
            .lines()
            .filter(|l| l.starts_with("kubeclaw_capability_cancel_notices_total{"))
            .count();
        assert_eq!(series, 4, "{out}");
    }

    #[test]
    fn end_reason_actor_table() {
        assert_eq!(m("timed_out", None, None), (R::Deadline, A::System));
        assert_eq!(
            m("cancelled", Some("cancelled"), Some("tool:u")),
            (R::Cancelled, A::User)
        );
        assert_eq!(
            m("cancelled", Some("cancelled"), Some("admin:u")),
            (R::Cancelled, A::Operator)
        );
        assert_eq!(
            m("cancelled", Some("cancelled"), Some("api:u")),
            (R::Cancelled, A::User)
        );
        assert_eq!(
            m(
                "cancelled",
                Some("capability_removed"),
                Some("system:capability_removed")
            ),
            (R::CapabilityRemoved, A::Operator)
        );
        assert_eq!(
            m(
                "cancelled",
                Some("tasks_undeclared"),
                Some("system:tasks_undeclared")
            ),
            (R::TasksUndeclared, A::Operator)
        );
        assert_eq!(
            m(
                "cancelled",
                Some("conversation_deleted"),
                Some("system:conversation_deleted")
            ),
            (R::ConversationDeleted, A::User)
        );
        for reason in ["quota", "anonymous", "task_limit"] {
            let by = format!("system:{reason}");
            assert_eq!(
                m("cancelled", Some(reason), Some(&by)),
                (R::Refused, A::System),
                "{reason}"
            );
        }
        // The catch-alls.
        for by in [
            "system:parent_ended",
            "system:agent_start_failed",
            "system:principal_disabled",
            "",
        ] {
            assert_eq!(
                m("cancelled", Some("cancelled"), Some(by)),
                (R::Other, A::System),
                "{by:?}"
            );
        }
        for reason in [
            "parent_ended",
            "agent_start_failed",
            "principal_disabled",
            "",
        ] {
            let by = format!("system:{reason}");
            assert_eq!(
                m("cancelled", Some(reason), Some(&by)),
                (R::Other, A::System),
                "{reason:?}"
            );
        }
        assert_eq!(m("cancelled", None, None), (R::Other, A::System));
        assert_eq!(m("completed", None, None), (R::Other, A::System));
    }

    #[test]
    fn capability_prefixes_map_to_the_capability_actor() {
        for by in ["capability-self:echo", "capability:echo"] {
            assert_eq!(
                m("cancelled", Some("cancelled"), Some(by)),
                (R::Cancelled, A::Capability),
                "{by}"
            );
        }
        for reason in ["quota", "capability_removed"] {
            let (_, a) = m("cancelled", Some(reason), Some("capability:echo"));
            assert_ne!(a, A::Capability, "{reason}");
        }
        assert_eq!(
            m("cancelled", None, Some("capability:echo")),
            (R::Other, A::System)
        );
        for by in [
            "capabilityx:echo",
            "capability-selfx:echo",
            "xcapability:echo",
        ] {
            assert_eq!(
                m("cancelled", Some("cancelled"), Some(by)),
                (R::Other, A::System),
                "{by}"
            );
        }
    }

    #[test]
    fn the_mapping_ignores_the_id_after_the_prefix() {
        let id = "6f1c2a52-0b1e-4a55-9d0c-1f2e3d4c5b6a";
        let a = m("cancelled", Some("cancelled"), Some(&format!("tool:{id}")));
        assert_eq!(a, m("cancelled", Some("cancelled"), Some("tool:")));
        assert_eq!(a, m("cancelled", Some("cancelled"), Some("tool:admin:x")));
        assert_eq!(a, (R::Cancelled, A::User));
        assert_eq!(m("cancelled", Some("cancelled"), Some("tool")), a);
    }

    #[test]
    fn an_unknown_prefix_and_a_missing_value_are_other_system() {
        assert_eq!(
            m("cancelled", Some("cancelled"), Some("robot:1")),
            (R::Other, A::System)
        );
        assert_eq!(
            m("cancelled", Some("cancelled"), None),
            (R::Other, A::System)
        );
        assert_eq!(
            m(
                "cancelled",
                Some("something_new"),
                Some("system:something_new")
            ),
            (R::Other, A::System)
        );
        assert_eq!(m("cancelled", None, Some("tool:u")), (R::Other, A::System));
    }

    #[test]
    fn erased_rows_are_recognised() {
        assert!(erased_markers(Some("self:u"), "c"));
        assert!(erased_markers(Some("system:principal_erased"), "c"));
        assert!(erased_markers(Some("admin:u"), "erased:principal"));
        assert!(!erased_markers(Some("admin:u"), "c"));
        assert!(!erased_markers(Some("tool:u"), "c"));
        assert!(!erased_markers(Some("system:conversation_deleted"), "c"));
        assert!(!erased_markers(None, "c"));
    }

    #[test]
    fn the_vocabularies_are_closed() {
        let reasons: Vec<_> = [
            R::Deadline,
            R::Cancelled,
            R::CapabilityRemoved,
            R::TasksUndeclared,
            R::ConversationDeleted,
            R::Refused,
            R::Other,
        ]
        .iter()
        .map(|r| r.as_str())
        .collect();
        assert_eq!(
            reasons,
            [
                "deadline",
                "cancelled",
                "capability_removed",
                "tasks_undeclared",
                "conversation_deleted",
                "refused",
                "other"
            ]
        );
        let actors: Vec<_> = [A::User, A::Operator, A::Capability, A::System]
            .iter()
            .map(|a| a.as_str())
            .collect();
        assert_eq!(actors, ["user", "operator", "capability", "system"]);
    }
}
