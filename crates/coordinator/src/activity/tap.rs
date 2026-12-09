//! The publishing handle held by turn and run code (docs/specs/2026-11-27-v2-activity.md section 4.5). Every method publishes one
//! event and is a no-op when the hub is disabled. Methods take primitives, not turn types, so `activity` does not depend on them.

use std::sync::Arc;

use kubeclaw_store::agent_run::{RunCounts, RunStatus};
use uuid::Uuid;

use super::event::{EventBody, RefusedBy, RunLabel, ToolFinishedDetail, ToolStartedDetail};
use super::{ActivityConfig, ActivityHub};
use crate::turn::failure::{sanitize_tool_name, FailureCode};

#[derive(Clone)]
pub struct ActivityTap {
    pub(super) hub: Arc<ActivityHub>,
    pub(super) turn_id: String,
    pub(super) run: Option<RunLabel>,
}

impl ActivityTap {
    /// A tap on a disabled hub: publishes nothing. For tests and `CallEnv` literals.
    pub fn disabled() -> Self {
        ActivityTap {
            hub: ActivityHub::new(ActivityConfig {
                enabled: false,
                ..ActivityConfig::default()
            }),
            turn_id: String::new(),
            run: None,
        }
    }

    /// A shared disabled tap, for call sites that hold a reference and publish nothing.
    pub fn disabled_ref() -> &'static ActivityTap {
        static DISABLED: std::sync::OnceLock<ActivityTap> = std::sync::OnceLock::new();
        DISABLED.get_or_init(ActivityTap::disabled)
    }

    /// The same entry, tagged with a subagent run: every event it publishes carries the run's id. Publishes nothing itself.
    pub fn for_run(&self, label: RunLabel, _parent_run_id: Option<Uuid>) -> ActivityTap {
        ActivityTap {
            hub: self.hub.clone(),
            turn_id: self.turn_id.clone(),
            run: Some(label),
        }
    }

    pub fn run_id(&self) -> Option<Uuid> {
        self.run.as_ref().map(|r| r.id)
    }

    fn publish(&self, body: EventBody) {
        self.hub.publish(&self.turn_id, self.run_id(), body);
    }

    pub fn tool_started(
        &self,
        call_id: &str,
        call_index: Option<u32>,
        tool: &str,
        rationale: Option<&str>,
        arguments: &serde_json::Value,
    ) {
        if !self.hub.enabled() {
            return;
        }
        self.publish(EventBody::ToolStarted {
            call_id: call_id.to_string(),
            call_index,
            tool: sanitize_tool_name(tool),
            via: None,
            detail: Some(ToolStartedDetail::new(rationale, arguments)),
        });
    }

    pub fn tool_finished(
        &self,
        call_id: &str,
        call_index: Option<u32>,
        tool: &str,
        failure: Option<FailureCode>,
        refused_by: Option<RefusedBy>,
        result_text: &str,
        filtered: crate::output_rules::Filtered,
        egress_denied: Option<&kubeclaw_store::egress::DeniedSummary>,
    ) {
        if !self.hub.enabled() {
            return;
        }
        self.publish(EventBody::ToolFinished {
            call_id: call_id.to_string(),
            call_index,
            tool: sanitize_tool_name(tool),
            ok: failure.is_none(),
            code: failure.map(|f| f.code().to_string()),
            refused_by,
            filtered,
            egress_denied: egress_denied.cloned(),
            via: None,
            detail: Some(ToolFinishedDetail::new(result_text)),
        });
    }

    /// An aborted batch: closes every call of this tap's loop (or run) that has a `tool.started` and no `tool.finished`, in call order,
    /// with `internal_error`.
    pub fn close_open_tools(&self) {
        for (call_id, call_index, tool) in self.hub.open_calls(&self.turn_id, self.run_id()) {
            self.tool_finished(
                &call_id,
                call_index,
                &tool,
                Some(FailureCode::InternalError),
                None,
                "",
                crate::output_rules::Filtered::None,
                None,
            );
        }
    }

    /// Publishes `model.started`; dropping the scope publishes `model.finished` with the usage seen.
    pub fn model_call(&self, model_call: u32, model: &str) -> ModelCallScope {
        self.publish(EventBody::ModelStarted {
            model_call,
            model: model.to_string(),
        });
        ModelCallScope {
            tap: self.clone(),
            model_call,
            input: None,
            output: None,
            stop_reason: None,
        }
    }

    /// Publishes `run.started` of this tap's run and returns the scope that closes it: `RunScope::end` publishes `run.ended`, and a scope
    /// dropped without it (the parent's future was dropped) publishes `run.ended{status:"cancelled"}` with zero counts. A tap that carries
    /// no run publishes nothing and returns an inert scope.
    pub fn run_started(&self, parent_run_id: Option<Uuid>) -> RunScope {
        let Some(run) = &self.run else {
            return RunScope { tap: None };
        };
        self.publish(EventBody::RunStarted {
            run: run.clone(),
            parent_run_id,
        });
        RunScope {
            tap: Some(self.clone()),
        }
    }

    fn publish_run_ended(&self, status: RunStatus, counts: &RunCounts) {
        let n = |v: i32| u32::try_from(v).unwrap_or(0);
        let t = |v: i64| u64::try_from(v).unwrap_or(0);
        self.publish(EventBody::RunEnded {
            status: status.as_str().to_string(),
            model_calls: n(counts.model_calls),
            tool_calls: n(counts.tool_calls),
            input_tokens: t(counts.input_tokens),
            output_tokens: t(counts.output_tokens),
        });
    }

    pub fn task_started(&self, task_id: Uuid, source: &str, tool: Option<&str>) {
        self.publish(EventBody::TaskStarted {
            task_id,
            source: source.to_string(),
            tool: tool.map(sanitize_tool_name),
        });
    }

    pub fn task_settled(&self, task_id: Uuid, status: &str) {
        self.publish(EventBody::TaskSettled {
            task_id,
            status: status.to_string(),
        });
    }
}

/// An open run: `run.started` was published and `run.ended` is owed (spec 4.5, erratum E4).
#[must_use = "dropping a RunScope publishes run.ended as cancelled"]
pub struct RunScope {
    tap: Option<ActivityTap>,
}

impl RunScope {
    /// Publishes `run.ended` with the run's final status and counts. `RunStatus::Waiting` is a background run parked on an approval.
    pub fn end(mut self, status: RunStatus, counts: &RunCounts) {
        if let Some(tap) = self.tap.take() {
            tap.close_open_tools();
            tap.publish_run_ended(status, counts);
        }
    }
}

impl Drop for RunScope {
    fn drop(&mut self) {
        if let Some(tap) = self.tap.take() {
            tap.close_open_tools();
            tap.publish_run_ended(RunStatus::Cancelled, &RunCounts::default());
        }
    }
}

/// One model call between `model.started` and `model.finished`.
pub struct ModelCallScope {
    tap: ActivityTap,
    model_call: u32,
    input: Option<u32>,
    output: Option<u32>,
    stop_reason: Option<String>,
}

impl ModelCallScope {
    /// The last usage figures seen.
    pub fn usage(&mut self, input: u32, output: impl Into<Option<u32>>) {
        self.input = Some(input);
        self.output = output.into();
    }

    pub fn stop_reason(&mut self, r: &str) {
        self.stop_reason = Some(r.to_string());
    }
}

impl Drop for ModelCallScope {
    fn drop(&mut self) {
        self.tap.publish(EventBody::ModelFinished {
            model_call: self.model_call,
            input_tokens: self.input,
            output_tokens: self.output,
            stop_reason: self.stop_reason.take(),
        });
    }
}
