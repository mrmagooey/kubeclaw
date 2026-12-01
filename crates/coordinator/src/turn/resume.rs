//! Turn resume: the boundary between the startup recovery (T2) and the resumed turn body (T3), and the pure classifier of the rows a
//! crashed turn left after its input (docs/specs/2026-12-01-v2-turn-resume.md 10.2).
//!
//! # The T3 entry-point contract
//!
//! [`run_resumed`] is called once per resumable row, on its own detached task, after startup phase 1 has committed. Before the call
//! recovery has: taken the row over (`owner_instance` = this process, a fresh lease, `resume_count` incremented; `row.resume_count` in
//! [`ResumedTurn`] is the NEW value), counted `kubeclaw_turn_resumes_total{outcome="resumed"}`, logged the INFO line `turn resumed after
//! a coordinator restart`, and reserved the conversation's slot under `turn_id = row.id` (`TurnControl::enter_recovered`, held in
//! [`ResumedTurn::slot`]). The row is `running` and every re-admission gate and safety net of spec 8 and 9 has passed.
//!
//! `run_resumed` must (T3): rebuild the `TurnContext` from `row` and `record`, bind the turn to its channel instance, restore the Start
//! meta, run the body (spec 10), end the row itself (`completed`, `failed`, `cancelled`, `interrupted`), send the End, and release the
//! slot by dropping it last. It evaluates the `covered` (reply hooks in scope) check of 10.1 and, when the body refuses at entry, calls
//! [`crate::turn::recovery::end_resume_refused`] (row `interrupted`, the coded `coordinator_restarted` End, the metric label). A panic
//! is caught by the caller, which ends the row `failed` unless the process is shutting down. The shutdown flag gates (spec 11) around
//! the row writes are T3's in the resumed runners.

use std::sync::Arc;

use kubeclaw_store::conversation::{Role, TailMessage};
use kubeclaw_store::turn::{ResumeRecord, TurnRow};

use super::control::SlotGuard;
use super::TurnDeps;
use crate::channel::sink::RegistryOutboundSink;

/// A row recovery decided to resume, with everything `run_resumed` needs that is not in the database.
pub struct ResumedTurn {
    /// The claimed row. `resume_count` is the value AFTER the takeover; `owner_instance` and `lease_until` are as read at claim time
    /// (the row in the database already names this process).
    pub row: TurnRow,
    pub record: ResumeRecord,
    /// The conversation's slot, reserved under `row.id`. Drop it last.
    pub slot: SlotGuard,
}

/// STUB, replaced by turn resume T3: until the body entry exists, a resumable row ends `interrupted` with the coded End, counted as
/// `kubeclaw_turn_resumes_total{outcome="failed"}` ("a body entry error before any model call").
pub async fn run_resumed(deps: &Arc<TurnDeps>, sink: &RegistryOutboundSink, run: ResumedTurn) {
    let ResumedTurn { row, slot, .. } = run;
    tracing::warn!(turn_id = %row.id, "turn resume: the resumed body is not available in this build; ending the turn interrupted");
    super::recovery::end_resume_refused(deps, sink, &row, super::resume_decide::Outcome::Failed)
        .await;
    drop(slot);
}

/// Where a crashed turn stood, from the raw rows after its input (spec 10.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailState {
    /// (1) no rows: the first model call.
    NoRows,
    /// (2) the last row is an assistant row WITHOUT `tool_use`: the reply was stored, only the End may be missing.
    Reply { row_id: i64 },
    /// (3) the last assistant row has `tool_use` blocks and some `tool` rows are missing: `missing` are the unanswered calls
    /// `(tool_use id, tool name)` in `tool_use` order.
    Dangling {
        assistant_row_id: i64,
        missing: Vec<(String, String)>,
    },
    /// (4) the last batch is fully answered: the next model call.
    Answered,
}

/// [`TailState`] plus the loop counters: `assistant_rows` (A) and `tool_calls` (C), the total number of `tool_use` blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    pub state: TailState,
    pub assistant_rows: u32,
    pub tool_calls: u32,
}

/// Classifies the raw rows after a turn's input. `None` = inconsistent (the rows do not form `(assistant, tool*)*` where every `tool`
/// row answers a not yet answered `tool_use` of the assistant row before it; any `user` row; a text-only assistant row followed by
/// anything): the turn is `not_resumable`.
pub fn classify_tail(rows: &[TailMessage]) -> Option<Tail> {
    struct Batch {
        row_id: i64,
        /// `(id, name)` of every `tool_use` in order.
        calls: Vec<(String, String)>,
        answered: std::collections::HashSet<String>,
    }
    let mut assistant_rows = 0u32;
    let mut tool_calls = 0u32;
    let mut batch: Option<Batch> = None;
    for r in rows {
        match r.role {
            Role::User => return None,
            Role::Assistant => {
                // The previous assistant row must be complete: a text-only row ends the turn, a batch must be fully answered.
                if let Some(b) = &batch {
                    if b.calls.is_empty() || b.answered.len() != b.calls.len() {
                        return None;
                    }
                }
                let calls: Vec<(String, String)> = r
                    .content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "tool_use")
                    .filter_map(|b| {
                        Some((
                            b["id"].as_str()?.to_string(),
                            b["name"].as_str().unwrap_or_default().to_string(),
                        ))
                    })
                    .collect();
                assistant_rows += 1;
                tool_calls += u32::try_from(calls.len()).ok()?;
                batch = Some(Batch {
                    row_id: r.id,
                    calls,
                    answered: Default::default(),
                });
            }
            Role::Tool => {
                let b = batch.as_mut()?;
                let id = super::context::tool_result_id(&r.content)?;
                if !b.calls.iter().any(|(c, _)| c == id) || !b.answered.insert(id.to_string()) {
                    return None;
                }
            }
        }
    }
    let state = match &batch {
        None => TailState::NoRows,
        Some(b) if b.calls.is_empty() => TailState::Reply { row_id: b.row_id },
        Some(b) if b.answered.len() == b.calls.len() => TailState::Answered,
        Some(b) => TailState::Dangling {
            assistant_row_id: b.row_id,
            missing: b
                .calls
                .iter()
                .filter(|(id, _)| !b.answered.contains(id))
                .cloned()
                .collect(),
        },
    };
    Some(Tail {
        state,
        assistant_rows,
        tool_calls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant(id: i64, calls: &[(&str, &str)]) -> TailMessage {
        let mut blocks = vec![json!({"type": "text", "text": "thinking aloud"})];
        for (cid, name) in calls {
            blocks.push(json!({"type": "tool_use", "id": cid, "name": name, "input": {}}));
        }
        TailMessage {
            id,
            role: Role::Assistant,
            content: json!(blocks),
            delivered_summary: None,
            retracted: false,
        }
    }

    fn tool(id: i64, tool_use_id: &str) -> TailMessage {
        TailMessage {
            id,
            role: Role::Tool,
            content: json!([{"type": "tool_result", "tool_use_id": tool_use_id, "content": "ok"}]),
            delivered_summary: None,
            retracted: false,
        }
    }

    fn user(id: i64) -> TailMessage {
        TailMessage {
            id,
            role: Role::User,
            content: json!([{"type": "text", "text": "hi"}]),
            delivered_summary: None,
            retracted: false,
        }
    }

    fn tail(rows: &[TailMessage]) -> Tail {
        classify_tail(rows).expect("consistent")
    }

    #[test]
    fn the_four_states() {
        let t = tail(&[]);
        assert_eq!(
            (t.state, t.assistant_rows, t.tool_calls),
            (TailState::NoRows, 0, 0)
        );
        // (2) a stored reply.
        let t = tail(&[
            assistant(11, &[("a", "t1")]),
            tool(12, "a"),
            assistant(13, &[]),
        ]);
        assert_eq!(
            (t.state, t.assistant_rows, t.tool_calls),
            (TailState::Reply { row_id: 13 }, 2, 1)
        );
        // (3) two parallel calls, one answered: the other is dangling.
        let t = tail(&[assistant(11, &[("a", "t1"), ("b", "t2")]), tool(12, "b")]);
        assert_eq!(
            t.state,
            TailState::Dangling {
                assistant_row_id: 11,
                missing: vec![("a".into(), "t1".into())]
            }
        );
        assert_eq!((t.assistant_rows, t.tool_calls), (1, 2));
        // (3) nothing answered, in tool_use order.
        let t = tail(&[assistant(11, &[("a", "t1"), ("b", "t2")])]);
        assert_eq!(
            t.state,
            TailState::Dangling {
                assistant_row_id: 11,
                missing: vec![("a".into(), "t1".into()), ("b".into(), "t2".into())]
            }
        );
        // (4) the batch is complete (answers may arrive in any order).
        let t = tail(&[
            assistant(11, &[("a", "t1"), ("b", "t2")]),
            tool(12, "b"),
            tool(13, "a"),
        ]);
        assert_eq!(
            (t.state, t.assistant_rows, t.tool_calls),
            (TailState::Answered, 1, 2)
        );
        // Two rounds, the second dangling.
        let t = tail(&[
            assistant(11, &[("a", "t1")]),
            tool(12, "a"),
            assistant(13, &[("c", "t3")]),
        ]);
        assert_eq!((t.assistant_rows, t.tool_calls), (2, 2));
        assert!(matches!(
            t.state,
            TailState::Dangling {
                assistant_row_id: 13,
                ..
            }
        ));
    }

    #[test]
    fn inconsistent_sequences_are_rejected() {
        // A tool row first.
        assert!(classify_tail(&[tool(11, "a")]).is_none());
        // A user row after the input.
        assert!(classify_tail(&[user(11)]).is_none());
        assert!(classify_tail(&[assistant(11, &[]), user(12)]).is_none());
        // Two assistant rows with an unanswered tool_use between.
        assert!(classify_tail(&[assistant(11, &[("a", "t1")]), assistant(12, &[])]).is_none());
        // A text-only assistant row followed by another row.
        assert!(classify_tail(&[assistant(11, &[]), assistant(12, &[])]).is_none());
        assert!(classify_tail(&[assistant(11, &[]), tool(12, "a")]).is_none());
        // A tool row for an unknown id, a duplicate answer, an answer of an earlier batch.
        assert!(classify_tail(&[assistant(11, &[("a", "t1")]), tool(12, "zzz")]).is_none());
        assert!(
            classify_tail(&[assistant(11, &[("a", "t1")]), tool(12, "a"), tool(13, "a")]).is_none()
        );
        assert!(classify_tail(&[
            assistant(11, &[("a", "t1")]),
            tool(12, "a"),
            assistant(13, &[("b", "t2")]),
            tool(14, "a")
        ])
        .is_none());
        // A tool row without a tool_result block.
        let bad = TailMessage {
            id: 12,
            role: Role::Tool,
            content: json!([]),
            delivered_summary: None,
            retracted: false,
        };
        assert!(classify_tail(&[assistant(11, &[("a", "t1")]), bad]).is_none());
    }
}
