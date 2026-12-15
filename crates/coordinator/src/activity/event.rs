//! Activity event types and their projections (docs/specs/2026-11-27-v2-activity.md section 5). Every event is stored once with
//! its detail fields; `project` applies the reader's level on read.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::Level;
use crate::turn::channel_output::{truncate_utf8, ARGUMENTS_MAX_BYTES, RESULT_MAX_BYTES};

/// How a turn ended (`turn.ended.outcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Failed,
    Refused,
    Cancelled,
    TimedOut,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Completed => "completed",
            Outcome::Failed => "failed",
            Outcome::Refused => "refused",
            Outcome::Cancelled => "cancelled",
            Outcome::TimedOut => "timed_out",
        }
    }
}

/// Which admission stop refused a tool call (`tool.finished.refused_by`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedBy {
    Guard,
    Policy,
    Approval,
}

impl RefusedBy {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Guard, Self::Policy, Self::Approval];

    pub fn as_str(self) -> &'static str {
        match self {
            RefusedBy::Guard => "guard",
            RefusedBy::Policy => "policy",
            RefusedBy::Approval => "approval",
        }
    }
}

/// The subagent run an event or entry belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLabel {
    pub id: Uuid,
    pub profile: String,
    pub mode: String,
}

/// What started an entry's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Inbound,
    Scheduled,
    TaskResult,
    AgentRun,
}

impl EntryKind {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[
        Self::Inbound,
        Self::Scheduled,
        Self::TaskResult,
        Self::AgentRun,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EntryKind::Inbound => "inbound",
            EntryKind::Scheduled => "scheduled",
            EntryKind::TaskResult => "task_result",
            EntryKind::AgentRun => "agent_run",
        }
    }
}

/// The conversation's recorded kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationKind {
    Direct,
    Group,
    Unknown,
}

impl ConversationKind {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Direct, Self::Group, Self::Unknown];

    pub fn as_str(self) -> &'static str {
        match self {
            ConversationKind::Direct => "direct",
            ConversationKind::Group => "group",
            ConversationKind::Unknown => "unknown",
        }
    }
}

/// The turn summary of spec 5.2. Recomputed from the entry on every read; `level` is the reader's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub turn_id: String,
    pub kind: EntryKind,
    pub parent_turn_id: Option<String>,
    pub run: Option<RunLabel>,
    pub channel_instance: String,
    pub conversation_id: Uuid,
    pub conversation_ref: String,
    pub conversation_kind: ConversationKind,
    pub owner: Option<String>,
    /// The owner's `integration` flag.
    pub owner_integration: bool,
    /// The owner's principal: with `owner` and `owner_integration` it makes the `user` reference of [`summary_json`].
    pub owner_id: Uuid,
    pub model: String,
    /// `true` once `turn.ended` was published.
    pub ended: bool,
    pub outcome: Option<Outcome>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub model_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub context_window_tokens: u32,
    pub last_input_tokens: Option<u32>,
    pub open_tools: u32,
    pub pending_approvals: u32,
    pub dropped: u64,
    pub level: Level,
    /// `true` for a summary computed from a hub entry, which holds the live event buffer. `false` for one made from a `turn` row
    /// (the answering coordinator does not buffer the entry): [`summary_json`] then writes `null` for the fields that only the buffer
    /// knows (`model`, the counters, `open_tools`, `pending_approvals`, `dropped`, `context_window_tokens`).
    pub buffered: bool,
}

/// The `[detail]` fields of `tool.started`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStartedDetail {
    pub rationale: Option<String>,
    /// Empty when `arguments_truncated`.
    pub arguments_json: String,
    pub arguments_truncated: bool,
}

impl ToolStartedDetail {
    /// Arguments above 4096 bytes are not stored (cutting JSON breaks it): `arguments_json` is empty and `arguments_truncated` set.
    pub fn new(rationale: Option<&str>, arguments: &Value) -> Self {
        let json = arguments.to_string();
        let truncated = json.len() > ARGUMENTS_MAX_BYTES;
        ToolStartedDetail {
            rationale: rationale.map(str::to_string),
            arguments_json: if truncated { String::new() } else { json },
            arguments_truncated: truncated,
        }
    }
}

/// The `[detail]` fields of `tool.finished`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFinishedDetail {
    pub result_text: String,
    pub result_truncated: bool,
}

impl ToolFinishedDetail {
    /// The result cut at 4096 bytes on a UTF-8 boundary.
    pub fn new(result_text: &str) -> Self {
        let (cut, truncated) = truncate_utf8(result_text, RESULT_MAX_BYTES);
        ToolFinishedDetail {
            result_text: cut.to_string(),
            result_truncated: truncated,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventBody {
    TurnStarted(Box<TurnSummary>),
    TurnEnded {
        outcome: Outcome,
        ended_at: DateTime<Utc>,
        model_calls: u32,
        input_tokens: u64,
        output_tokens: u64,
    },
    ModelStarted {
        model_call: u32,
        model: String,
    },
    ModelFinished {
        model_call: u32,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        stop_reason: Option<String>,
    },
    ToolStarted {
        call_id: String,
        call_index: Option<u32>,
        tool: String,
        /// The capability a nested gateway call was made by (`claims.via`); serialized only when present.
        via: Option<String>,
        detail: Option<ToolStartedDetail>,
    },
    ToolFinished {
        call_id: String,
        call_index: Option<u32>,
        tool: String,
        ok: bool,
        code: Option<String>,
        refused_by: Option<RefusedBy>,
        /// What the tool output rules did to the result (`none`, `redacted`, `withheld`): a status field, no content, rule or count.
        filtered: crate::output_rules::Filtered,
        /// E2: the egress broker's refusals for the failed Job of this call (a count and at most five destinations); `None` for any other call.
        /// Not tool output: it is projected at both levels and survives detail stripping.
        egress_denied: Option<kubeclaw_store::egress::DeniedSummary>,
        /// As on `ToolStarted`.
        via: Option<String>,
        detail: Option<ToolFinishedDetail>,
    },
    ApprovalPending {
        approval_id: Uuid,
        tool: String,
        expires_at: DateTime<Utc>,
        parked: bool,
    },
    ApprovalResolved {
        approval_id: Uuid,
        tool: String,
        state: String,
        resolution: Option<String>,
    },
    RunStarted {
        run: RunLabel,
        parent_run_id: Option<Uuid>,
    },
    RunEnded {
        status: String,
        model_calls: u32,
        tool_calls: u32,
        input_tokens: u64,
        output_tokens: u64,
    },
    TaskStarted {
        task_id: Uuid,
        source: String,
        tool: Option<String>,
    },
    TaskSettled {
        task_id: Uuid,
        status: String,
    },
}

impl EventBody {
    pub fn kind(&self) -> &'static str {
        match self {
            EventBody::TurnStarted(_) => "turn.started",
            EventBody::TurnEnded { .. } => "turn.ended",
            EventBody::ModelStarted { .. } => "model.started",
            EventBody::ModelFinished { .. } => "model.finished",
            EventBody::ToolStarted { .. } => "tool.started",
            EventBody::ToolFinished { .. } => "tool.finished",
            EventBody::ApprovalPending { .. } => "approval.created",
            EventBody::ApprovalResolved { .. } => "approval.resolved",
            EventBody::RunStarted { .. } => "run.started",
            EventBody::RunEnded { .. } => "run.ended",
            EventBody::TaskStarted { .. } => "task.started",
            EventBody::TaskSettled { .. } => "task.settled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    pub seq: u64,
    pub turn_id: String,
    pub at: DateTime<Utc>,
    /// The subagent run the event belongs to.
    pub run_id: Option<Uuid>,
    pub body: EventBody,
    /// Set when the hub stripped this event's detail fields to stay under the byte cap.
    pub detail_dropped: bool,
}

impl StoredEvent {
    /// Removes the detail fields; `true` when there were any.
    pub(super) fn strip_detail(&mut self) -> bool {
        let had = match &mut self.body {
            EventBody::ToolStarted { detail, .. } => detail.take().is_some(),
            EventBody::ToolFinished { detail, .. } => detail.take().is_some(),
            _ => false,
        };
        if had {
            self.detail_dropped = true;
        }
        had
    }

    /// The estimated bytes of the event: the fixed overhead plus the length of every string and JSON field it holds.
    pub(super) fn estimated_bytes(&self) -> usize {
        fn opt(s: &Option<String>) -> usize {
            s.as_ref().map_or(0, String::len)
        }
        fn label(r: &RunLabel) -> usize {
            r.profile.len() + r.mode.len()
        }
        let body = match &self.body {
            EventBody::TurnStarted(s) => {
                s.turn_id.len()
                    + s.parent_turn_id.as_ref().map_or(0, String::len)
                    + s.run.as_ref().map_or(0, label)
                    + s.channel_instance.len()
                    + s.conversation_ref.len()
                    + opt(&s.owner)
                    + s.model.len()
            }
            EventBody::TurnEnded { .. } => 0,
            EventBody::ModelStarted { model, .. } => model.len(),
            EventBody::ModelFinished { stop_reason, .. } => opt(stop_reason),
            EventBody::ToolStarted {
                call_id,
                tool,
                detail,
                ..
            } => {
                call_id.len()
                    + tool.len()
                    + detail
                        .as_ref()
                        .map_or(0, |d| opt(&d.rationale) + d.arguments_json.len())
            }
            EventBody::ToolFinished {
                call_id,
                tool,
                code,
                detail,
                egress_denied,
                ..
            } => {
                call_id.len()
                    + tool.len()
                    + opt(code)
                    + detail.as_ref().map_or(0, |d| d.result_text.len())
                    + egress_denied.as_ref().map_or(0, |e| {
                        e.items
                            .iter()
                            .map(|i| i.dest.len() + i.reason.len() + i.source.len())
                            .sum()
                    })
            }
            EventBody::ApprovalPending { tool, .. } => tool.len(),
            EventBody::ApprovalResolved {
                tool,
                state,
                resolution,
                ..
            } => tool.len() + state.len() + opt(resolution),
            EventBody::RunStarted { run, .. } => label(run),
            EventBody::RunEnded { status, .. } => status.len(),
            EventBody::TaskStarted { source, tool, .. } => source.len() + opt(tool),
            EventBody::TaskSettled { status, .. } => status.len(),
        };
        super::EVENT_OVERHEAD + self.turn_id.len() + body
    }
}

fn ts(t: &DateTime<Utc>) -> String {
    crate::admin::timefmt::rfc3339(*t)
}

/// The summary object of spec 5.2. A summary that is not `buffered` carries `null` for the fields that need the live event buffer.
pub fn summary_json(s: &TurnSummary) -> Value {
    let live = |v: Value| if s.buffered { v } else { Value::Null };
    json!({
        "id": s.turn_id,
        "kind": s.kind.as_str(),
        "parent_turn_id": s.parent_turn_id,
        "run": s.run.as_ref().map(|r| json!({"id": r.id, "profile": r.profile, "mode": r.mode})),
        "channel_instance": s.channel_instance,
        "conversation_id": s.conversation_id,
        "conversation_ref": s.conversation_ref,
        "conversation_kind": s.conversation_kind.as_str(),
        "user": crate::admin::userref::joined(Some(s.owner_id), s.owner.as_deref(), Some(s.owner_integration)),
        "model": live(json!(s.model)),
        "status": if s.ended { "ended" } else { "running" },
        "outcome": s.outcome.map(Outcome::as_str),
        "started_at": ts(&s.started_at),
        "ended_at": s.ended_at.as_ref().map(ts),
        "model_calls": live(json!(s.model_calls)),
        "input_tokens": live(json!(s.input_tokens)),
        "output_tokens": live(json!(s.output_tokens)),
        "context_window_tokens": live(json!(s.context_window_tokens)),
        "last_input_tokens": if s.buffered { json!(s.last_input_tokens) } else { Value::Null },
        "open_tools": live(json!(s.open_tools)),
        "pending_approvals": live(json!(s.pending_approvals)),
        "dropped": live(json!(s.dropped)),
        "level": s.level.as_str(),
    })
}

/// The `egress_denied` object of a `tool.finished`: the count and the refusals, never a principal. A destination derives from the
/// model-chosen arguments, so it is a detail field: only `Level::Detail` carries `dest`.
fn egress_denied_json(e: &kubeclaw_store::egress::DeniedSummary, detail: bool) -> Value {
    let items: Vec<Value> = e
        .items
        .iter()
        .map(|i| {
            if detail {
                json!({"dest": i.dest, "reason": i.reason, "source": i.source})
            } else {
                json!({"reason": i.reason, "source": i.source})
            }
        })
        .collect();
    json!({"count": e.count, "items": items})
}

/// The envelope and kind fields of spec 5.1 for a reader at `level`. `[detail]` fields appear only at `Detail`. `approval.created` and
/// `approval.resolved` carry the approval as a restricted view under `approval` (the approvals and run streams carry the whole object under
/// the same event name); its `id` only when `is_owner`.
pub fn project(ev: &StoredEvent, epoch: &str, level: Level, is_owner: bool) -> Value {
    let detail = level == Level::Detail;
    let mut o = serde_json::Map::new();
    o.insert("id".into(), json!(format!("{epoch}-{}", ev.seq)));
    o.insert("turn_id".into(), json!(ev.turn_id));
    o.insert("at".into(), json!(ts(&ev.at)));
    o.insert("kind".into(), json!(ev.body.kind()));
    if let Some(run) = ev.run_id {
        o.insert("run_id".into(), json!(run));
    }
    let mut put = |k: &str, v: Value| {
        o.insert(k.to_string(), v);
    };
    match &ev.body {
        EventBody::TurnStarted(s) => {
            let mut s = (**s).clone();
            s.level = level;
            put("turn", summary_json(&s));
        }
        EventBody::TurnEnded {
            outcome,
            ended_at,
            model_calls,
            input_tokens,
            output_tokens,
        } => {
            put("outcome", json!(outcome.as_str()));
            put("ended_at", json!(ts(ended_at)));
            put("model_calls", json!(model_calls));
            put("input_tokens", json!(input_tokens));
            put("output_tokens", json!(output_tokens));
        }
        EventBody::ModelStarted { model_call, model } => {
            put("model_call", json!(model_call));
            put("model", json!(model));
        }
        EventBody::ModelFinished {
            model_call,
            input_tokens,
            output_tokens,
            stop_reason,
        } => {
            put("model_call", json!(model_call));
            put("input_tokens", json!(input_tokens));
            put("output_tokens", json!(output_tokens));
            put("stop_reason", json!(stop_reason));
        }
        EventBody::ToolStarted {
            call_id,
            call_index,
            tool,
            via,
            detail: d,
        } => {
            put("call_id", json!(call_id));
            put("call_index", json!(call_index));
            put("tool", json!(tool));
            if let Some(via) = via {
                put("via", json!(via));
            }
            if let (true, Some(d)) = (detail, d) {
                put("rationale", json!(d.rationale));
                put("arguments_json", json!(d.arguments_json));
                put("arguments_truncated", json!(d.arguments_truncated));
            }
        }
        EventBody::ToolFinished {
            call_id,
            call_index,
            tool,
            ok,
            code,
            refused_by,
            filtered,
            egress_denied,
            via,
            detail: d,
        } => {
            put("call_id", json!(call_id));
            put("call_index", json!(call_index));
            put("tool", json!(tool));
            if let Some(via) = via {
                put("via", json!(via));
            }
            put("ok", json!(ok));
            put("code", json!(code));
            put("refused_by", json!(refused_by.map(RefusedBy::as_str)));
            put("filtered", json!(filtered.as_str()));
            if let Some(e) = egress_denied {
                put("egress_denied", egress_denied_json(e, detail));
            }
            if let (true, Some(d)) = (detail, d) {
                put("result_text", json!(d.result_text));
                put("result_truncated", json!(d.result_truncated));
            }
        }
        EventBody::ApprovalPending {
            approval_id,
            tool,
            expires_at,
            parked,
        } => {
            // The approval as a restricted view under `approval`, keys named and typed as in the approval object (`id` for the owner only).
            let mut a = serde_json::Map::new();
            if is_owner {
                a.insert("id".into(), json!(approval_id));
            }
            a.insert("tool".into(), json!(tool));
            a.insert("status".into(), json!("pending"));
            a.insert("expires_at".into(), json!(ts(expires_at)));
            a.insert("parked".into(), json!(parked));
            put("approval", Value::Object(a));
        }
        EventBody::ApprovalResolved {
            approval_id,
            tool,
            state,
            resolution,
        } => {
            let mut a = serde_json::Map::new();
            if is_owner {
                a.insert("id".into(), json!(approval_id));
            }
            a.insert("tool".into(), json!(tool));
            a.insert("status".into(), json!(state));
            a.insert("resolution".into(), json!(resolution));
            put("approval", Value::Object(a));
        }
        EventBody::RunStarted { run, parent_run_id } => {
            put(
                "run",
                json!({"id": run.id, "profile": run.profile, "mode": run.mode}),
            );
            put("parent_run_id", json!(parent_run_id));
        }
        EventBody::RunEnded {
            status,
            model_calls,
            tool_calls,
            input_tokens,
            output_tokens,
        } => {
            put("status", json!(status));
            put("model_calls", json!(model_calls));
            put("tool_calls", json!(tool_calls));
            put("input_tokens", json!(input_tokens));
            put("output_tokens", json!(output_tokens));
        }
        EventBody::TaskStarted {
            task_id,
            source,
            tool,
        } => {
            put("task_id", json!(task_id));
            put("source", json!(source));
            put("tool", json!(tool));
        }
        EventBody::TaskSettled { task_id, status } => {
            put("task_id", json!(task_id));
            put("status", json!(status));
        }
    }
    if detail && ev.detail_dropped {
        o.insert("detail_dropped".into(), json!(true));
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(body: EventBody) -> StoredEvent {
        StoredEvent {
            seq: 7,
            turn_id: "t1".into(),
            at: Utc::now(),
            run_id: None,
            body,
            detail_dropped: false,
        }
    }

    fn detail_started() -> StoredEvent {
        ev(EventBody::ToolStarted {
            call_id: "c1".into(),
            call_index: Some(1),
            tool: "x/y".into(),
            via: None,
            detail: Some(ToolStartedDetail::new(Some("because"), &json!({"a": 1}))),
        })
    }

    fn detail_finished() -> StoredEvent {
        ev(EventBody::ToolFinished {
            call_id: "c1".into(),
            call_index: Some(1),
            tool: "x/y".into(),
            ok: true,
            code: None,
            refused_by: None,
            filtered: crate::output_rules::Filtered::None,
            egress_denied: None,
            via: None,
            detail: Some(ToolFinishedDetail::new("hello")),
        })
    }

    #[test]
    fn via_is_serialized_only_when_present() {
        let with_via = |mut e: StoredEvent, v: Option<&str>| {
            match &mut e.body {
                EventBody::ToolStarted { via, .. } | EventBody::ToolFinished { via, .. } => {
                    *via = v.map(str::to_string)
                }
                _ => unreachable!(),
            }
            project(&e, "ep", Level::Status, true)
        };
        for mk in [detail_started as fn() -> StoredEvent, detail_finished] {
            let none = with_via(mk(), None);
            assert!(none.get("via").is_none(), "{none}");
            let some = with_via(mk(), Some("capability:x"));
            assert_eq!(some["via"], "capability:x", "{some}");
        }
    }

    fn denied() -> kubeclaw_store::egress::DeniedSummary {
        use kubeclaw_store::egress::{DeniedItem, DeniedSummary};
        DeniedSummary {
            count: 9,
            fold: false,
            items: vec![DeniedItem {
                dest: "evil.example:443".into(),
                reason: "not_admitted".into(),
                source: "broker".into(),
            }],
        }
    }

    #[test]
    fn egress_denied_is_projected_at_both_levels_with_dest_at_detail_only() {
        let mut e = detail_finished();
        for level in [Level::Status, Level::Detail] {
            assert!(project(&e, "ep", level, true)
                .get("egress_denied")
                .is_none());
        }
        match &mut e.body {
            EventBody::ToolFinished { egress_denied, .. } => *egress_denied = Some(denied()),
            _ => unreachable!(),
        }
        // A destination derives from the model's arguments: Detail only.
        let status = json!({"count": 9, "items": [{"reason": "not_admitted", "source": "broker"}]});
        let detail = json!({"count": 9, "items": [{"dest": "evil.example:443", "reason": "not_admitted", "source": "broker"}]});
        assert_eq!(
            project(&e, "ep", Level::Status, false)["egress_denied"],
            status
        );
        assert_eq!(
            project(&e, "ep", Level::Detail, false)["egress_denied"],
            detail
        );
    }

    #[test]
    fn egress_denied_survives_detail_stripping_and_counts_in_estimated_bytes() {
        let plain = detail_finished();
        let mut tagged = detail_finished();
        match &mut tagged.body {
            EventBody::ToolFinished { egress_denied, .. } => *egress_denied = Some(denied()),
            _ => unreachable!(),
        }
        assert!(tagged.estimated_bytes() > plain.estimated_bytes());
        assert!(tagged.strip_detail());
        assert!(
            matches!(&tagged.body, EventBody::ToolFinished { egress_denied: Some(d), detail: None, .. } if d.count == 9)
        );
        assert_eq!(
            project(&tagged, "ep", Level::Detail, true)["egress_denied"]["count"],
            9
        );
    }

    #[test]
    fn projection_removes_every_detail_field() {
        let forbidden = [
            "rationale",
            "arguments_json",
            "arguments_truncated",
            "result_text",
            "result_truncated",
        ];
        for e in [detail_started(), detail_finished()] {
            let status = project(&e, "ep", Level::Status, true);
            for f in forbidden {
                assert!(status.get(f).is_none(), "{f} leaked: {status}");
            }
            let full = project(&e, "ep", Level::Detail, false);
            assert!(
                forbidden.iter().any(|f| full.get(*f).is_some()),
                "detail level shows detail: {full}"
            );
        }
    }

    #[test]
    fn approval_id_only_for_owner() {
        let id = Uuid::from_u128(5);
        let pending = ev(EventBody::ApprovalPending {
            approval_id: id,
            tool: "t".into(),
            expires_at: Utc::now(),
            parked: false,
        });
        let resolved = ev(EventBody::ApprovalResolved {
            approval_id: id,
            tool: "t".into(),
            state: "approved".into(),
            resolution: None,
        });
        for e in [pending, resolved] {
            for level in [Level::Detail, Level::Status] {
                let v = project(&e, "ep", level, false);
                assert!(v["approval"].get("id").is_none());
                assert!(v.get("approval_id").is_none());
                // No approval field sits at the top level next to the event's own `id`.
                for k in ["tool", "status", "expires_at", "parked", "resolution"] {
                    assert!(v.get(k).is_none(), "{k} is nested under approval");
                }
            }
            assert_eq!(
                project(&e, "ep", Level::Status, true)["approval"]["id"],
                json!(id)
            );
        }
    }

    #[test]
    fn detail_cut_is_on_a_char_boundary() {
        // 4095 ASCII bytes plus a two-byte character: 4097 bytes of text.
        let text = format!("{}é", "a".repeat(4095));
        let r = ToolFinishedDetail::new(&text);
        assert!(r.result_truncated);
        assert_eq!(
            r.result_text,
            "a".repeat(4095),
            "cut before the character, not inside it"
        );
        let exact = "b".repeat(4096);
        let r = ToolFinishedDetail::new(&exact);
        assert!(!r.result_truncated);
        assert_eq!(r.result_text, exact);
        // arguments: a JSON string of 4094 characters serializes to exactly 4096 bytes and is kept whole
        let kept = ToolStartedDetail::new(None, &json!("a".repeat(4094)));
        assert!(!kept.arguments_truncated);
        assert_eq!(kept.arguments_json.len(), 4096);
        let over = ToolStartedDetail::new(None, &json!("a".repeat(4095)));
        assert!(over.arguments_truncated);
        assert!(over.arguments_json.is_empty());
    }

    #[test]
    fn status_projection_has_run_id_when_tagged() {
        let mut e = detail_started();
        assert!(project(&e, "ep", Level::Status, false)
            .get("run_id")
            .is_none());
        let run = Uuid::from_u128(9);
        e.run_id = Some(run);
        let v = project(&e, "ep", Level::Status, false);
        assert_eq!(v["run_id"], json!(run));
        assert_eq!(v["id"], json!("ep-7"));
        assert_eq!(v["kind"], json!("tool.started"));
    }

    #[test]
    fn outcome_strings_are_lowercase() {
        assert_eq!(Outcome::TimedOut.as_str(), "timed_out");
        assert_eq!(Outcome::Refused.as_str(), "refused");
    }
}

#[cfg(test)]
mod all_lists_refusedby {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `RefusedBy::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: RefusedBy) -> usize {
        match v {
            RefusedBy::Guard => 0,
            RefusedBy::Policy => 1,
            RefusedBy::Approval => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = RefusedBy::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_entrykind {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `EntryKind::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: EntryKind) -> usize {
        match v {
            EntryKind::Inbound => 0,
            EntryKind::Scheduled => 1,
            EntryKind::TaskResult => 2,
            EntryKind::AgentRun => 3,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = EntryKind::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..4).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_conversationkind {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `ConversationKind::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: ConversationKind) -> usize {
        match v {
            ConversationKind::Direct => 0,
            ConversationKind::Group => 1,
            ConversationKind::Unknown => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = ConversationKind::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}
