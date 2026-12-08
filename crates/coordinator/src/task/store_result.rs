//! The one place a task result or an agent-run preview reaches the store (docs/specs/2026-11-29-v2-tool-output-rules.md 8.2, 8.3).
//! [`prepare`] scans a result with the tool output rules (never inside a transaction), [`complete`] / [`complete_in_tx`] write it with
//! the `result_filtered` flag in the same statement, and [`record_hits`] writes the audit rows after the write committed. The
//! prefiltered variants ([`Prepared::prefiltered`], [`set_preview_prefiltered`]) are for text that holds no unfiltered tool output;
//! a source scan (`tests/tool_output_rules_source_scan.rs`) pins every caller. Rule names and matched text never reach a log line.

use kubeclaw_store::task::{CompleteOutcome, ResultFiltered, TaskRow};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::output_rules::{Filtered, Hit, OutputRules, Shape};

/// Who writes a result and under which tool name the rules select.
#[derive(Clone, Debug)]
pub struct Writer {
    pub source: &'static str,
    pub capability: String,
    pub external_id: String,
    /// The tool name rules are matched against: `None` has only the `*` rules.
    pub tool: Option<String>,
}

/// The task's `source` as the static label the store keys on.
fn source_label(source: &str) -> &'static str {
    match source {
        "job" => "job",
        "agent" => "agent",
        _ => "capability",
    }
}

/// The rule tool name of a task row: the one rule shared by the writers and by delivery. A job: the tool's name (the row's
/// `capability`); an agent task: `kubeclaw/start_agent`; a capability task: the qualified `<capability>__<origin_tool>`, `None` when
/// the row has no origin tool.
pub fn rule_tool_of(row: &TaskRow) -> Option<String> {
    match row.source.as_str() {
        "job" => Some(row.capability.clone()),
        "agent" => Some(crate::turn::agent::START_AGENT_TOOL.to_string()),
        _ => row.origin_tool.as_deref().map(|tool| crate::turn::tools::qualify(&row.capability, tool)),
    }
}

impl Writer {
    pub fn for_row(row: &TaskRow) -> Self {
        Writer {
            source: source_label(&row.source),
            capability: row.capability.clone(),
            external_id: row.external_id.clone(),
            tool: rule_tool_of(row),
        }
    }

    /// The writer of a capability's completion: the origin tool is read from the row. An `Err` propagates: nothing is stored unfiltered.
    pub async fn capability(pool: &PgPool, capability: &str, external_id: &str) -> anyhow::Result<Self> {
        let origin = kubeclaw_store::task::tool_of(pool, "capability", capability, external_id).await?;
        let tool = origin.flatten().map(|t| crate::turn::tools::qualify(capability, &t));
        Ok(Writer { source: "capability", capability: capability.to_string(), external_id: external_id.to_string(), tool })
    }
}

/// A result ready to store: scanned (or deliberately not), with what the audit rows need after the write.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub content: Value,
    pub is_error: bool,
    pub filtered: ResultFiltered,
    pub hits: Vec<Hit>,
    pub overrun: bool,
    tool: Option<String>,
}

impl Prepared {
    /// No scan, nothing counted, `ResultFiltered::None`: for a fixed core text that holds no tool output.
    pub(crate) fn prefiltered(content: Value, is_error: bool) -> Self {
        Prepared { content, is_error, filtered: ResultFiltered::None, hits: Vec::new(), overrun: false, tool: None }
    }
}

/// Scans `content` (a block array) with the rules for the writer's tool. A withhold becomes the fixed text and `is_error` true.
pub async fn prepare(rules: &OutputRules, w: &Writer, content: &Value, is_error: bool) -> anyhow::Result<Prepared> {
    let applied = rules.apply(content.clone(), Shape::Blocks, w.tool.as_deref()).await;
    let is_error = is_error || applied.filtered == Filtered::Withheld;
    Ok(Prepared {
        content: applied.value,
        is_error,
        filtered: applied.filtered.stored(),
        hits: applied.hits,
        overrun: applied.overrun,
        tool: w.tool.clone(),
    })
}

/// Stores the result; a withheld one ignores `output_replacement` (which would reintroduce text). The hit audit rows follow a
/// `Completed` outcome, outside any transaction.
pub async fn complete(pool: &PgPool, w: &Writer, p: &Prepared, output_replacement: Option<&Value>) -> anyhow::Result<CompleteOutcome> {
    let replacement = if p.filtered == ResultFiltered::Withheld { None } else { output_replacement };
    let outcome = kubeclaw_store::task::complete_task_preferring_output(
        pool,
        w.source,
        &w.capability,
        &w.external_id,
        &p.content,
        p.is_error,
        replacement,
        p.filtered,
    )
    .await?;
    if let CompleteOutcome::Completed(row) = &outcome {
        let subject = AuditSubject {
            principal: Some(row.principal.0),
            subject: format!("task:{}", row.id.0),
            tool: w.tool.clone(),
            agent_run: None,
        };
        record_hits(pool, p, &subject).await;
    }
    Ok(outcome)
}

/// `complete` inside the caller's transaction: never scans, never audits (the caller audits after its commit with [`record_hits`]).
pub async fn complete_in_tx(tx: &mut Transaction<'_, Postgres>, w: &Writer, p: &Prepared) -> anyhow::Result<(CompleteOutcome, bool)> {
    kubeclaw_store::task::complete_task_in_tx(
        tx,
        w.source,
        &w.capability,
        &w.external_id,
        &p.content,
        p.is_error,
        None,
        p.filtered,
    )
    .await
}

/// What an audit row names: the principal, the `turn:<id>` or `task:<id>` the pass belongs to, the tool and the run it ran inside.
#[derive(Clone, Debug)]
pub struct AuditSubject {
    pub principal: Option<Uuid>,
    pub subject: String,
    pub tool: Option<String>,
    pub agent_run: Option<Uuid>,
}

/// One `authz_audit` row per hit rule of the pass and one `tool_output_rule:-` row on an overrun. Best effort: a failed insert is
/// logged (without any rule data) and never changes the result. No row holds a matcher value or matched text.
pub async fn record_hits(pool: &PgPool, p: &Prepared, subject: &AuditSubject) {
    record_pass(pool, p.tool.as_deref(), &p.hits, p.overrun, subject).await;
}

/// [`record_hits`] for a pass that has no [`Prepared`] (a turn's result, a delivered preview).
pub async fn record_pass(pool: &PgPool, tool: Option<&str>, hits: &[Hit], overrun: bool, subject: &AuditSubject) {
    let tool = subject.tool.as_deref().or(tool).unwrap_or("-");
    for hit in hits {
        let (verdict, action) = if hit.withhold { ("deny", "withhold") } else { ("allow", "redact") };
        insert_row(
            pool,
            subject,
            &format!("tool_output_rule:{}", hit.rule),
            verdict,
            &format!("{action}: {tool} ({})", subject.subject),
        )
        .await;
    }
    if overrun {
        insert_row(pool, subject, "tool_output_rule:-", "deny", &format!("scan overrun: {tool}")).await;
    }
}

/// One `tool_output_rule:-` deny row for a withhold that is not a scan overrun of a rule (`why` names the cause, e.g. a cap). Best effort.
pub(crate) async fn record_cap_withhold(pool: &PgPool, subject: &AuditSubject, tool: &str, why: &str) {
    insert_row(pool, subject, "tool_output_rule:-", "deny", &format!("scan overrun: {tool} ({why})")).await;
}

async fn insert_row(pool: &PgPool, subject: &AuditSubject, resource: &str, verdict: &str, reason: &str) {
    let written = kubeclaw_store::audit::insert_tool_output_rule_audit(
        pool,
        subject.principal,
        resource,
        verdict,
        reason,
        subject.agent_run,
    )
    .await;
    if let Err(error) = written {
        tracing::warn!(?error, "writing a tool output rule audit row failed");
    }
}

/// Scans `text` as a plain string, stores it as the run's preview and audits the pass. `tool` names the rules' tool; `principal` is
/// the run's principal (from the caller's context, for the audit rows).
pub async fn set_preview(
    rules: &OutputRules,
    pool: &PgPool,
    tool: Option<&str>,
    principal: Uuid,
    run: Uuid,
    owner: Option<(Uuid, i32)>,
    text: &str,
) -> anyhow::Result<bool> {
    let applied = rules.apply(Value::String(text.to_string()), Shape::Plain, tool).await;
    let filtered_text = match &applied.value {
        Value::String(s) => s.as_str(),
        _ => crate::output_rules::WITHHELD,
    };
    let moved = kubeclaw_store::agent_run::set_result_preview(pool, run, owner, filtered_text).await?;
    if !applied.hits.is_empty() || applied.overrun {
        let p = Prepared {
            content: Value::Null,
            is_error: false,
            filtered: applied.filtered.stored(),
            hits: applied.hits,
            overrun: applied.overrun,
            tool: tool.map(str::to_string),
        };
        let subject = AuditSubject { principal: Some(principal), subject: format!("run:{run}"), tool: tool.map(str::to_string), agent_run: Some(run) };
        record_hits(pool, &p, &subject).await;
    }
    Ok(moved)
}

/// The preview write for a text derived from a result a rule pass already filtered: no scan, nothing counted.
pub(crate) async fn set_preview_prefiltered(pool: &PgPool, run: Uuid, owner: Option<(Uuid, i32)>, text: &str) -> anyhow::Result<bool> {
    kubeclaw_store::agent_run::set_result_preview(pool, run, owner, text).await
}

/// As [`set_preview_prefiltered`], written only while the run has no preview (one statement): the API run's preview from its task's
/// stored, already filtered report.
pub(crate) async fn set_preview_prefiltered_if_empty(pool: &PgPool, run: Uuid, text: &str) -> anyhow::Result<bool> {
    kubeclaw_store::agent_run::set_result_preview_if_empty(pool, run, text).await
}
