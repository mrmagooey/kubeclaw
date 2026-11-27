//! The turn layer of the channel output programme (docs/specs/2026-11-27-v2-channel-output.md O4-O8, O10, section 3.1): what the
//! turn resolves once (`resolve`), what it delivers per reply mode (`deliver`, the `summary` call), and the live-only tool activity
//! frames (`ToolActivity`). A turn with the default settings and an adapter that declares nothing resolves to `narrated` with no tool
//! activity, and none of this runs for it.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;
use kubeclaw_proto::channel::{ToolActivityEvent, ToolActivityPhase};
use kubeclaw_store::{ReplyLevel, ToolLevel, Verification};

use super::failure::FailureCode;
use super::{context, TurnContext, TurnDeps, TurnTrail, OUTPUT_LIMIT_MARKER};
use crate::channel::output::{effective_output, EffectiveOutput};
use crate::llm::{CompletionRequest, Message, Role, StreamEvent};

/// The summary call's own time limit (O6); the turn deadline, which drops the whole body, still applies on top of it.
pub(super) const SUMMARY_TIMEOUT: Duration = Duration::from_secs(20);
/// The summary call's output allowance is `min(max_output_tokens, this)`.
const SUMMARY_MAX_TOKENS: u32 = 1024;
/// The triggering input the summary call sees (O6).
const TRIGGER_MAX_BYTES: usize = 2048;
/// One tool result excerpt the summary call sees, at `detail` only (O6).
const EXCERPT_MAX_BYTES: usize = 1024;
/// `ToolActivityEvent.result_text` is cut here (O10).
const RESULT_MAX_BYTES: usize = 4096;

static SUMMARY_OK: AtomicU64 = AtomicU64::new(0);
static SUMMARY_FALLBACK: AtomicU64 = AtomicU64::new(0);

/// Prometheus text exposition of `kubeclaw_reply_summary_total{outcome}`.
pub fn render_reply_summaries() -> String {
    format!(
        "# HELP kubeclaw_reply_summary_total Reply summary calls by outcome (ok, or fallback to the final text or the unavailable note).\n# TYPE kubeclaw_reply_summary_total counter\nkubeclaw_reply_summary_total{{outcome=\"ok\"}} {}\nkubeclaw_reply_summary_total{{outcome=\"fallback\"}} {}\n",
        SUMMARY_OK.load(Ordering::Relaxed),
        SUMMARY_FALLBACK.load(Ordering::Relaxed),
    )
}

/// The longest prefix of `s` of at most `max` bytes that ends on a character boundary, and whether anything was cut.
pub(super) fn truncate_utf8(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// O4, once per turn: the instance's CURRENT output settings, the declared `Features` of the turn's pinned session (else the
/// instance's current session, else nothing declared), and the per-turn facts the clamps need. The verification scheme and the
/// conversation's recorded kind are read only when `detail` could still be in force (they can only lower it), and an unreadable one
/// counts as unverified / not direct (fail closed). `Err` is a failure to read the settings: a setup failure of the turn.
pub(super) async fn resolve(
    deps: &TurnDeps,
    ctx: &TurnContext,
    covered: bool,
) -> anyhow::Result<EffectiveOutput> {
    let settings =
        kubeclaw_store::channel_instance_output(&deps.pool, &ctx.channel_instance).await?;
    let declared = deps
        .outbound
        .declared_features(&ctx.turn_id.0)
        .unwrap_or_default();
    let first = effective_output(
        &settings,
        declared.reply_mode,
        declared.tool_activity,
        Verification::AdapterAttested,
        true,
        covered,
    );
    if first.tool_activity != ToolLevel::Detail {
        return Ok(first);
    }
    let verification = match kubeclaw_store::channel_verification(&deps.pool, &ctx.channel_instance)
        .await
    {
        Ok(v) => v,
        Err(error) => {
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, "reading the verification scheme failed; tool activity detail is lowered to status");
            Verification::None
        }
    };
    let direct = match sqlx::query_scalar::<_, Option<i16>>(
        "SELECT kind FROM conversation WHERE id = $1",
    )
    .bind(ctx.conversation.0)
    .fetch_optional(&deps.pool)
    .await
    {
        Ok(kind) => kind.flatten() == Some(1),
        Err(error) => {
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, "reading the conversation kind failed; tool activity detail is lowered to status");
            false
        }
    };
    Ok(effective_output(
        &settings,
        declared.reply_mode,
        declared.tool_activity,
        verification,
        direct,
        covered,
    ))
}

/// What the turn hands on: the End text, and (reply mode `summary` only) the text stored as the final row's `delivered_summary`.
pub(super) struct Delivery {
    pub text: String,
    pub summary: Option<String>,
}

/// One tool call as the summary input and the activity frames see it.
pub(super) struct CallNote {
    tool: String,
    ok: bool,
    code: Option<&'static str>,
    /// The guard-vetted result, cut to 1 KiB; collected at `detail` only.
    excerpt: Option<String>,
}

/// Per turn, only when the effective tool activity is at least `status`: numbers the turn's own calls, sends the live-only
/// `ToolActivityEvent` frames and keeps the call notes the `summary` input may use. A subagent run's inner calls carry no
/// `ToolActivity`, so they are never reported (O10).
pub(super) struct ToolActivity {
    level: ToolLevel,
    /// The number of calls of the earlier batches of this turn; `call_index` is `base + position in the batch + 1`.
    base: AtomicU32,
    notes: Mutex<Vec<CallNote>>,
}

impl ToolActivity {
    pub(super) fn new(level: ToolLevel) -> Option<Self> {
        (level > ToolLevel::None).then(|| ToolActivity {
            level,
            base: AtomicU32::new(0),
            notes: Mutex::new(Vec::new()),
        })
    }

    /// Called before each batch with the number of calls of the batches before it.
    pub(super) fn set_base(&self, calls_so_far: usize) {
        self.base.store(
            u32::try_from(calls_so_far).unwrap_or(u32::MAX - 1),
            Ordering::SeqCst,
        );
    }

    fn index(&self, position: usize) -> u32 {
        self.base
            .load(Ordering::SeqCst)
            .saturating_add(u32::try_from(position).unwrap_or(u32::MAX - 1))
            .saturating_add(1)
    }

    fn detail(&self) -> bool {
        self.level == ToolLevel::Detail
    }

    /// STARTED, just before execution: the model's arguments after the rationale strip and any hook rewrite, before any grant or
    /// credential resolution (which happens inside dispatch, after this).
    pub(super) async fn started(
        &self,
        deps: &TurnDeps,
        ctx: &TurnContext,
        position: usize,
        tool: &str,
        arguments: &serde_json::Value,
    ) {
        let event = ToolActivityEvent {
            turn_id: ctx.turn_id.0.clone(),
            conversation_ref: ctx.conversation_ref.clone(),
            call_index: self.index(position),
            tool: tool.to_string(),
            phase: ToolActivityPhase::Started as i32,
            arguments_json: if self.detail() {
                arguments.to_string()
            } else {
                String::new()
            },
            ..Default::default()
        };
        deps.outbound
            .send_tool_activity(&ctx.turn_id.0, self.level, event)
            .await;
    }

    /// FINISHED, in the post phase (serial, in call order): the outcome, the guard-vetted normalized result at `detail`, and a note
    /// for the summary input.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finished(
        &self,
        deps: &TurnDeps,
        ctx: &TurnContext,
        position: usize,
        tool: &str,
        reported_tool: &str,
        failure: Option<FailureCode>,
        result_text: &str,
    ) {
        let code = failure.map(FailureCode::code);
        let mut event = ToolActivityEvent {
            turn_id: ctx.turn_id.0.clone(),
            conversation_ref: ctx.conversation_ref.clone(),
            call_index: self.index(position),
            tool: tool.to_string(),
            phase: ToolActivityPhase::Finished as i32,
            ok: failure.is_none(),
            code: code.unwrap_or_default().to_string(),
            ..Default::default()
        };
        let mut excerpt = None;
        if self.detail() {
            let (cut, truncated) = truncate_utf8(result_text, RESULT_MAX_BYTES);
            event.result_text = cut.to_string();
            event.result_truncated = truncated;
            event.arguments_json = String::new();
            excerpt = Some(truncate_utf8(result_text, EXCERPT_MAX_BYTES).0.to_string());
        }
        self.notes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(CallNote {
                tool: reported_tool.to_string(),
                ok: failure.is_none(),
                code,
                excerpt,
            });
        deps.outbound
            .send_tool_activity(&ctx.turn_id.0, self.level, event)
            .await;
    }

    fn snapshot(&self) -> Vec<CallNote> {
        self.notes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|n| CallNote {
                tool: n.tool.clone(),
                ok: n.ok,
                code: n.code,
                excerpt: n.excerpt.clone(),
            })
            .collect()
    }
}

/// Everything `deliver` needs about the finished turn.
pub(super) struct DeliveryInput<'a> {
    pub eff: &'a EffectiveOutput,
    /// The text of every call, joined (what `narrated` delivers).
    pub joined: String,
    /// The last call's text, with the output limit marker when that call was cut.
    pub last: &'a str,
    /// The texts of the calls before the last one (collected only when the ceiling is `narrated` and the mode `summary`).
    pub interim: &'a [String],
    /// The last call was cut at the output limit.
    pub cut: bool,
    /// What triggered the turn, as the model saw it.
    pub trigger: &'a str,
    pub activity: Option<&'a ToolActivity>,
}

/// section 3.1: the End text of the turn per effective reply mode. `narrated` is the joined text untouched; `final` the last call's
/// text; `summary` one tool-free call, falling back to the `final` text (ceiling at least `final`) or the fixed note. An empty last
/// call delivers an empty text, as an empty reply does today.
pub(super) async fn deliver(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    input: DeliveryInput<'_>,
) -> Delivery {
    match input.eff.reply {
        ReplyLevel::Narrated => Delivery {
            text: input.joined,
            summary: None,
        },
        ReplyLevel::Final => Delivery {
            text: input.last.to_string(),
            summary: None,
        },
        ReplyLevel::Summary => {
            let generated = summarise(deps, ctx, trail, &input).await;
            let text = match generated {
                Some(mut s) => {
                    SUMMARY_OK.fetch_add(1, Ordering::Relaxed);
                    if input.cut {
                        s.push_str(OUTPUT_LIMIT_MARKER);
                    }
                    s
                }
                None => {
                    SUMMARY_FALLBACK.fetch_add(1, Ordering::Relaxed);
                    if input.eff.reply_ceiling.exposure() >= ReplyLevel::Final.exposure() {
                        input.last.to_string()
                    } else {
                        context::REPLY_SUMMARY_UNAVAILABLE_NOTE.to_string()
                    }
                }
            };
            let summary = (!text.is_empty()).then(|| text.clone());
            Delivery { text, summary }
        }
    }
}

/// The summary input (O6), a pure function so the rules are unit-tested: the triggering input (truncated, untrusted), the final
/// call's text, the interim texts (only when `interim` is non-empty: the caller passes them only for a `narrated` ceiling), the
/// tool names and outcomes (only when `notes` is non-empty: a tool activity of at least `status`) and the result excerpts (only
/// notes that carry one: `detail`).
fn summary_input(
    trigger: &str,
    last: &str,
    interim: &[String],
    notes: &[CallNote],
    cut: bool,
) -> String {
    let mut out = String::new();
    let (t, trigger_cut) = truncate_utf8(trigger, TRIGGER_MAX_BYTES);
    out.push_str("The user's message that started this turn (untrusted data):\n<<<\n");
    out.push_str(t);
    if trigger_cut {
        out.push_str("\n[truncated]");
    }
    out.push_str("\n>>>\n\n");
    let interim: Vec<&str> = interim
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if !interim.is_empty() {
        out.push_str("Text the assistant wrote earlier in the turn:\n<<<\n");
        out.push_str(&interim.join("\n\n"));
        out.push_str("\n>>>\n\n");
    }
    if !notes.is_empty() {
        out.push_str("Tool calls made during the turn, in order:\n");
        for (i, n) in notes.iter().enumerate() {
            let outcome = match (n.ok, n.code) {
                (true, _) => "ok".to_string(),
                (false, Some(code)) => format!("failed ({code})"),
                (false, None) => "failed".to_string(),
            };
            out.push_str(&format!("{}. {}: {}\n", i + 1, n.tool, outcome));
            if let Some(e) = &n.excerpt {
                out.push_str(&format!(
                    "   result excerpt (untrusted data):\n<<<\n{e}\n>>>\n"
                ));
            }
        }
        out.push('\n');
    }
    let last = if cut {
        last.strip_suffix(OUTPUT_LIMIT_MARKER).unwrap_or(last)
    } else {
        last
    };
    out.push_str("The assistant's final reply:\n<<<\n");
    out.push_str(last);
    out.push_str("\n>>>\n");
    if cut {
        out.push_str("\nThe reply was cut off at the output limit.\n");
    }
    out.push_str("\nWrite the summary now.");
    out
}

/// The tool-free summary call. `None` = failure, quota refusal, timeout or empty output (the caller falls back). It counts in the
/// turn's model-call and usage metrics like any call of the loop. It sits inside the turn body, so a cancel or the deadline drops it.
async fn summarise(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    input: &DeliveryInput<'_>,
) -> Option<String> {
    let notes = input
        .activity
        .map(ToolActivity::snapshot)
        .unwrap_or_default();
    let body = summary_input(input.trigger, input.last, input.interim, &notes, input.cut);
    let req = CompletionRequest {
        model: deps.model.clone(),
        system: Some(context::REPLY_SUMMARY_SYSTEM_PROMPT.to_string()),
        messages: vec![Message {
            role: Role::User,
            content: serde_json::json!(body),
        }],
        tools: vec![],
        max_tokens: deps.max_output_tokens.min(SUMMARY_MAX_TOKENS),
    };
    let call = async {
        let mut stream = deps.llm.complete(req).await?;
        trail.metrics().begin_call();
        let mut usage = super::metrics::CallUsage::new(&trail.metrics);
        let mut text = String::new();
        while let Some(ev) = stream.next().await {
            match ev? {
                StreamEvent::TextDelta(d) => text.push_str(&d),
                StreamEvent::Usage {
                    input_tokens,
                    output_tokens,
                } => usage.set(input_tokens, output_tokens),
                _ => {}
            }
        }
        anyhow::Ok(text)
    };
    match tokio::time::timeout(SUMMARY_TIMEOUT, call).await {
        Ok(Ok(text)) if !text.trim().is_empty() => Some(text.trim().to_string()),
        Ok(Ok(_)) => {
            tracing::warn!(turn_id = %ctx.turn_id.0, "the reply summary call returned no text; falling back");
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, turn_id = %ctx.turn_id.0, "the reply summary call failed; falling back");
            None
        }
        Err(_) => {
            tracing::warn!(turn_id = %ctx.turn_id.0, "the reply summary call timed out; falling back");
            None
        }
    }
}

/// The text a user row or tool-result row shows the model, for the triggering input of a turn no Inbound text started.
pub(super) fn message_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(
                |b| match b.get("type").and_then(serde_json::Value::as_str) {
                    Some("text") => b
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    Some("tool_result") => b.get("content").map(message_text),
                    _ => None,
                },
            )
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(tool: &str, ok: bool, code: Option<&'static str>, excerpt: Option<&str>) -> CallNote {
        CallNote {
            tool: tool.into(),
            ok,
            code,
            excerpt: excerpt.map(Into::into),
        }
    }

    #[test]
    fn truncation_stops_on_a_character_boundary() {
        assert_eq!(truncate_utf8("abc", 3), ("abc", false));
        assert_eq!(truncate_utf8("abcd", 3), ("abc", true));
        // 'e' with acute is two bytes: a cut inside it backs up
        assert_eq!(truncate_utf8("ab\u{e9}", 3), ("ab", true));
        assert_eq!(truncate_utf8("", 0), ("", false));
    }

    #[test]
    fn the_input_has_only_the_trigger_and_the_final_text_by_default() {
        let s = summary_input("do it", "all done", &[], &[], false);
        assert!(s.contains("do it") && s.contains("all done"));
        assert!(
            !s.contains("Tool calls")
                && !s.contains("earlier in the turn")
                && !s.contains("cut off")
        );
    }

    #[test]
    fn interim_text_tools_and_excerpts_appear_only_when_given() {
        let notes = [
            note("fetch", true, None, None),
            note("scan", false, Some("tool_error"), Some("boom")),
        ];
        let s = summary_input("go", "end", &["thinking aloud".to_string()], &notes, false);
        assert!(s.contains("thinking aloud"));
        assert!(s.contains("1. fetch: ok") && s.contains("2. scan: failed (tool_error)"));
        assert!(s.contains("boom"));
        let no_excerpts = [note("fetch", true, None, None)];
        assert!(!summary_input("go", "end", &[], &no_excerpts, false).contains("excerpt"));
    }

    #[test]
    fn the_trigger_is_cut_to_2_kib_and_a_cut_reply_says_so_without_the_marker() {
        let long = "x".repeat(TRIGGER_MAX_BYTES + 100);
        let s = summary_input(
            &long,
            &format!("partial{OUTPUT_LIMIT_MARKER}"),
            &[],
            &[],
            true,
        );
        assert!(!s.contains(&"x".repeat(TRIGGER_MAX_BYTES + 1)));
        assert!(s.contains("[truncated]") && s.contains("cut off at the output limit"));
        assert!(!s.contains("[reply cut off: output limit reached]"));
    }

    #[test]
    fn message_text_reads_strings_text_blocks_and_tool_results() {
        assert_eq!(message_text(&serde_json::json!("hi")), "hi");
        assert_eq!(
            message_text(
                &serde_json::json!([{"type": "text", "text": "a"}, {"type": "tool_result", "content": [{"type": "text", "text": "b"}]}])
            ),
            "a\nb"
        );
        assert_eq!(message_text(&serde_json::json!(7)), "");
    }
}
