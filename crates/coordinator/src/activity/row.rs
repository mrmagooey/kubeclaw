//! A `turn` row as an activity entry (HA R10 decision 11): what the activity list shows for a turn this coordinator's hub does not
//! hold, because another coordinator runs it. The row knows who, where and when; everything that needs the live event buffer (model,
//! counters, open tools, pending approvals, dropped events) it does not know, so [`TurnSummary::buffered`] is `false` and
//! `summary_json` writes `null` for those fields. A row-only entry is never at `detail` level: detail needs the buffer.

use chrono::Utc;
use kubeclaw_store::turn::ActivityRow;
use kubeclaw_store::{OutputSettings, PrincipalId};

use super::access::Level;
use super::event::{ConversationKind, EntryKind, Outcome, TurnSummary};
use super::EntryMeta;

/// The hub kind of a `turn.kind`; `None` for a kind the hub never lists (`maintenance` is filtered by the query already).
/// `task_group_result` is a task result to the hub too. Hub-only kinds (`agent_run`: a background or capability-started run has its
/// own entry and no `turn` row) cannot appear here; their detail and stream on a non-owner are a documented gap (R11).
fn entry_kind(kind: &str) -> Option<EntryKind> {
    match kind {
        "inbound" => Some(EntryKind::Inbound),
        "scheduled" => Some(EntryKind::Scheduled),
        "task_result" | "task_group_result" => Some(EntryKind::TaskResult),
        _ => None,
    }
}

/// How an ended row's `end_reason` reads as the entry's outcome. A turn that was interrupted (the owner was lost) failed; a released
/// one (handed back unstarted) was cancelled; an expired one timed out.
fn outcome_of(reason: &str) -> Outcome {
    match reason {
        "completed" => Outcome::Completed,
        "cancelled" | "released" => Outcome::Cancelled,
        "expired" => Outcome::TimedOut,
        _ => Outcome::Failed,
    }
}

impl EntryMeta {
    /// The meta of a row-only entry; `None` for a kind the hub does not list. `detail_allowed` and `members_allowed` come from the
    /// instance's stored output settings (a missing instance row reads as the most restrictive settings, fail closed).
    pub fn from_row(row: &ActivityRow) -> Option<EntryMeta> {
        let (detail_allowed, members_allowed) = row
            .output
            .as_ref()
            .map(OutputSettings::from_stored)
            .map_or((false, false), |s| (s.activity_detail, s.activity_members));
        Some(EntryMeta {
            turn_id: row.turn_id.to_string(),
            kind: entry_kind(&row.kind)?,
            parent_turn_id: None,
            run: None,
            owner: PrincipalId(row.principal_id),
            owner_name: row.owner_name.clone(),
            owner_integration: row.owner_integration,
            conversation_id: row.conversation_id,
            channel_instance: row.channel_instance.clone(),
            conversation_ref: row.conversation_ref.clone(),
            conversation_kind: match row.conversation_kind {
                Some(1) => ConversationKind::Direct,
                Some(2) => ConversationKind::Group,
                _ => ConversationKind::Unknown,
            },
            model: String::new(),
            context_window_tokens: 0,
            detail_allowed,
            members_allowed,
            started_at: row.started_at,
        })
    }
}

impl TurnSummary {
    /// The summary of a row-only entry at `Status` level (never `Detail`, whatever the instance allows), its hub-only fields unset.
    pub fn from_row(meta: &EntryMeta, row: &ActivityRow) -> TurnSummary {
        let ended = row.state == "ended";
        TurnSummary {
            turn_id: meta.turn_id.clone(),
            kind: meta.kind,
            parent_turn_id: None,
            run: None,
            channel_instance: meta.channel_instance.clone(),
            conversation_id: meta.conversation_id,
            conversation_ref: meta.conversation_ref.clone(),
            conversation_kind: meta.conversation_kind,
            owner: meta.owner_name.clone(),
            owner_integration: meta.owner_integration,
            owner_id: meta.owner.0,
            model: String::new(),
            ended,
            outcome: ended.then(|| outcome_of(row.end_reason.as_deref().unwrap_or(""))),
            started_at: meta.started_at,
            ended_at: row.ended_at.map(|t| t.with_timezone(&Utc)),
            model_calls: 0,
            input_tokens: 0,
            output_tokens: 0,
            context_window_tokens: 0,
            last_input_tokens: None,
            open_tools: 0,
            pending_approvals: 0,
            dropped: 0,
            level: Level::Status,
            buffered: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::event::summary_json;

    fn row() -> ActivityRow {
        ActivityRow {
            turn_id: uuid::Uuid::from_u128(1),
            kind: "task_group_result".into(),
            principal_id: uuid::Uuid::from_u128(2),
            owner_name: Some("alice".into()),
            owner_integration: false,
            conversation_id: uuid::Uuid::from_u128(3),
            channel_instance: "c".into(),
            conversation_ref: "r".into(),
            conversation_kind: Some(2),
            state: "ended".into(),
            end_reason: Some("expired".into()),
            started_at: Utc::now(),
            ended_at: Some(Utc::now()),
            output: Some(serde_json::json!({"activity_detail": true})),
        }
    }

    #[test]
    fn a_row_only_summary_serialises_null_for_the_hub_only_fields_and_never_reaches_detail() {
        let row = row();
        let meta = EntryMeta::from_row(&row).expect("a listed kind");
        assert!(meta.detail_allowed && !meta.members_allowed);
        assert_eq!(meta.kind, EntryKind::TaskResult);
        let s = TurnSummary::from_row(&meta, &row);
        assert_eq!(
            (s.level, s.outcome),
            (Level::Status, Some(Outcome::TimedOut))
        );
        let v = summary_json(&s);
        for k in [
            "model",
            "model_calls",
            "input_tokens",
            "output_tokens",
            "context_window_tokens",
            "last_input_tokens",
            "open_tools",
            "pending_approvals",
            "dropped",
        ] {
            assert!(v[k].is_null(), "{k}");
        }
        assert_eq!(
            (v["status"].as_str(), v["conversation_kind"].as_str()),
            (Some("ended"), Some("group"))
        );
    }

    #[test]
    fn a_kind_the_hub_never_lists_has_no_meta() {
        let mut r = row();
        r.kind = "maintenance".into();
        assert!(EntryMeta::from_row(&r).is_none());
    }
}
