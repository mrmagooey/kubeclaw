# v2 channel output: per-channel reply mode and tool activity

Status: r4 approved (auto-develop; r1 4+6, r2 4+5, r3 coherent with 4 minor folded in). Cycle 1 of 2 of the channel-output programme (2: model
thinking, opt-in per deployment, with thinking frames).

## 1. Request

User, verbatim: "I want the model output sent to the adapter to be configurable per adapter, eg full model output,
exclude thinking, only a final summary. Start by brainstorming this" → answers (question tool): "only a final summary"
= "Both, as separate levels" (final answer only AND a generated summary); control = "Operator cap + adapter capability
(Recommended)"; thinking = "Yes, opt-in per deployment (Recommended)" (cycle 2); tool activity = "Everything incl.
results" (the option said it needs its own operator opt-in) → "Deliver via auto-develop", merge each cycle. Accepted
brainstorm shape: three settings — reply (`final`, `summary`, `narrated`), tool activity (`none`, `status`, `detail`),
thinking (cycle 2); operator maximum on the channel instance; adapter declares what it renders; the lower applies;
adapters that declare nothing keep today's behaviour exactly; `final`/`summary` don't stream; History follows the same
setting; approvals and hook-gated turns unchanged. Constraints: fail closed; YAGNI; no behaviour change for existing
adapters and instances.

## 2. Today (facts)

- A turn loops over model calls; every call's `TextDelta` is streamed as `OutboundChunk` (unless the turn is
  *covered* by a reply hook) and appended to `final_text`, which becomes `OutboundEnd.text` (all calls' text joined
  with no separator). Each call is stored as one assistant row: `[{text}?, {tool_use}…]`; a row with `tool_use` blocks
  is a call that ended in tool use (interim); the last call's row has no `tool_use`.
- `History` returns one message per stored assistant row with text, so narration is visible there too.
- Reply hooks (`on_turn_reply`) see `final_text`; a covered turn streams nothing and may Pass/Replace/Withhold.
- `Features` (proto fields 1-12) are echoed in `Registered.effective_features`; only `approvals` is clamped (by
  verification). Optional extras are gated per pinned session (`apply_features`, presence). `Presence` and approval
  frames are live-only; Start/End are buffered and replayed. `CoordinatorMsg` uses oneof numbers 1-8.
- Tool calls run through `admit_call` → `execute_call` → `finish_call` (`on_tool_result` guards) → `post_call`
  (serial, in call order). No frame reports tool activity except `OutboundEnd.tool_failures` (codes only).
- Per-instance settings are columns on `channel_instance` (e.g. `system_prompt` read per turn, `group_policy` 0069),
  edited via `PUT /admin/channel-instances/:id` (`admin:channel_instances`, schema `additionalProperties: false`).
- A tool-free internal model call exists (compaction summarisation, own system prompt + tag known to fake-llm). Any
  model call costs one `LlmCall` quota unit at the gateway (the summary call is the exception: see O6).
- No value-based secret scrubber exists; `on_tool_result` guards are the operator's redaction mechanism.
- Highest migration 0084; next risk 375 (`install_render` pins "375. **").

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| O1 | Shape | (a) one ladder; (b) independent settings | (b): `reply` and `tool_activity`; thinking is added in cycle 2. | Different axes | high |
| O2 | Operator cap | (a) allowed set + default; (b) ordered maximum | (b): reply modes are ordered by how much they expose, `narrated` > `final` > `summary` (a summary is built only from the model's own text and tool names/outcomes, see O6); tool activity `detail` > `status` > `none`. Migration 0085 `channel_instance.output JSONB NOT NULL DEFAULT '{}'` = `{reply_max (default narrated), reply_default (default = reply_max; must be <= reply_max; used for sessions that declare nothing), tool_activity_max (default none), detail_in_groups (default false)}`. Schema property `output`; GET shows it; changes audited as `channel_instance:<id>:output`. Read per turn and per History request (not cached), like `system_prompt`. The stored value is read fail closed: unknown keys are ignored; an absent key takes its default (`{}` = today's behaviour) but a present value this build does not understand takes the most restrictive value (`reply_max`/`reply_default` summary, `tool_activity_max` none, `detail_in_groups` false), and a non-object value reads as summary/summary/none/false, logged at error. An admin PUT omitting `output` (or sending null) resets it to the defaults and returns a warning when it was non-default. | A real cap; defaults unchanged | high |
| O3 | Adapter declaration | — | `Features` field 13 `ReplyMode reply_mode` (`REPLY_MODE_UNSPECIFIED=0`, `NARRATED=1`, `FINAL=2`, `SUMMARY=3`) and field 14 `ToolActivityLevel tool_activity` (`TOOL_ACTIVITY_UNSPECIFIED=0` meaning none, `STATUS=1`, `DETAIL=2`). Unknown enum numbers (a newer adapter) are treated as UNSPECIFIED. | Compiles; fails closed | high |
| O4 | Effective values | — | Per turn, from the pinned session's declared features (unpinned turns use the instance's current session; no session → as UNSPECIFIED, so scheduled, task-delivery and agent turns, which have no pinned adapter session, take `reply_default`: an instance with `reply_default: summary` makes them summarise, which is intended): `reply` = UNSPECIFIED → `reply_default`, else the lower of declared and `reply_max` by the exposure rank narrated > final > summary (stated explicitly, not by enum number); lowering `reply_max` later changes what undeclared adapters get (intended, documented); `tool_activity` = min(declared, `tool_activity_max`), then `detail` is lowered to `status` when (a) the instance's verification is `none`, (b) the conversation is not recorded as DIRECT (`conversation.kind` ≠ direct, fail closed; this covers every verification scheme) and `detail_in_groups` is false (evaluated per turn), or (c) the turn is covered by a reply hook (a reply guard reviews the reply, not tool output; `status` still names tools before the verdict — accepted). `effective_features` gains the instance `output` (signature change of `registered_frame`); `Registered.effective_features` echoes the values at Register and is informational: per-turn values are authoritative (documented). | Lower of the two; fail closed | high |
| O4a | Reply ceiling | — | "Reply ceiling" always means the instance's `reply_max` (the operator cap), not the effective reply after the adapter's choice; the summary input rule and the summary fallback (O6) both use it. | One definition | high |
| O5 | Delivery table | — | See §3.1. `final` and `summary` send no chunks even when `streaming` is declared; presence (typing) continues. | Explicit | high |
| O6 | `summary` | — | After the loop, inside the turn's guarded body (same deadline and cancellation as the loop; a cancelled turn never issues or delivers a summary), one tool-free model call (template: compaction): system prompt `REPLY_SUMMARY_SYSTEM_PROMPT`, tag `kubeclaw-reply-summary-v1`; input: the turn's triggering input (the user's message; for scheduled, task-delivery and agent turns the prompt the model saw) truncated to 2 KiB and marked untrusted, the final call's text, plus — only when the reply ceiling (O4a) is `narrated` — the interim calls' text; each tool call's name and outcome (ok/failed + code) only when the effective tool activity is at least `status`; tool result excerpts (guarded, 1 KiB each, kept per turn from `post_call`) only when it is `detail` (so never on covered turns, O4(c)). A summary is model-generated paraphrase, not a subset guarantee; these input rules keep it from drawing on content the cap hides. `max_tokens` = min(max_output_tokens, 1024). The call has its own time limit, min(remaining turn time, 20 s). Error, quota refusal, timeout or empty output → if the turn's reply ceiling is at least `final`, deliver the `final` text; if the ceiling is `summary` (operator `reply_max: summary`), deliver the fixed note `(a summary of this reply is unavailable)`; count `kubeclaw_reply_summary_total{outcome}` (`ok` when the summary was delivered; every other outcome below is a fallback). Cancellation is never a fallback: it ends the turn as today with no summary call. The call counts in the turn's model-call and usage metrics and delays the End by one model call; it is made through the gateway like every model call but takes no `LlmTurn` quota unit of its own, and any provider error (a quota refusal included) is a failure that falls back. Its timeout is min(time left to the turn deadline less 0.5 s, 20 s). The input is fenced per call with a random token (untrusted text cannot close a segment) and bounded to 16 KiB: the final text (8 KiB at most) and the trigger are kept, then the newest tool notes and interim texts that fit, with omissions named; excerpts cut at 1 KiB say so. If the summary call itself stops at the output limit the marker is appended. Outcomes: `kubeclaw_reply_summary_total{outcome="ok"|"timeout"|"error"|"empty"}`, every non-ok one a fallback. | Separate level, minimal leak surface | medium |
| O7 | Reply hooks | — | The covered-turn guard reviews the text that will be delivered (narrated: joined text as today; final: the final text; summary: the generated summary, produced before the guard). | Guard reviews what leaves | high |
| O8 | Storage of the summary | — | `message.delivered_summary TEXT NULL` on the final assistant row. Covered turns: passed to `finish_assistant_rows` (same transaction that restores held rows); Pass/DropRich store the reviewed summary; Replaced stores the replacement text as the `delivered_summary` (so summary-mode History shows what was delivered); Withheld stores none (that turn is absent from summary-mode History; documented). A fallback delivery (the `final` text or the note) is stored as the `delivered_summary` too, so History shows what was delivered; rows already stored keep their text when the operator later lowers the ceiling (stored rows are never rewritten; documented). Uncovered turns keep today's `append_message` of the final row, then `UPDATE … SET delivered_summary` right after the summary is produced (a missing summary is safe because History fails closed, O9). The fallback note is stored as the summary when delivered. Never part of model context. Erase, retraction and every other row-rewriting path clear it (tested). | No stale or withheld text | high |
| O9 | History | — | A per-request view: History applies the least exposing effective reply among the instance's live sessions (the request names no session); with none live, `reply_default` (past deliveries are not replayed exactly; documented): `narrated` unchanged; `final` omits assistant rows containing `tool_use` blocks; `summary` omits them and shows each final row's `delivered_summary`; a final row with no `delivered_summary` (rows from before summary mode, or a crash between the final-row append and the summary update) is omitted, never shown as its full text; in `final` mode such a row shows its final text, which `final` allows (documented: history from before enabling summary mode does not appear). The instance's `output` is read with the conversation in the existing query path (one extra read per request at most). | Same filter as delivery | high |
| O10 | Tool activity frames | — | New live-only `CoordinatorMsg` field 9 `ToolActivityEvent{turn_id, conversation_ref, call_index (1-based within the turn), tool (visible-name rule as tool_failures), phase (STARTED/FINISHED), ok, code (FailureCode when failed), arguments_json, result_text, result_truncated}`; `arguments_json`/`result_text` only at `detail`. `arguments_json` = the model's arguments after the rationale strip and any hook rewrite, BEFORE any grant/credential/secret resolution (tested); above 4 KiB serialized it is empty and `arguments_truncated` (field 11) is set, since truncated JSON would not parse. A call that fails with an internal error still gets its FINISHED (`ok=false`, `internal_error`), so every STARTED is closed unless the session or turn is gone; FINISHED without STARTED stays legal (admission refusals). `result_text` = the guard-vetted normalized result, truncated to 4 KiB on a UTF-8 boundary. STARTED just before execution (after admission and any approval); FINISHED in `post_call`; a call refused at admission gets only FINISHED. STARTED is emitted by the task running the call, so within a parallel batch its order relative to other calls' frames is undefined; FINISHED is in call order and always follows its own STARTED when both exist; adapters key on `call_index`; FINISHED without STARTED is legal (e.g. a parked approval resumed after the turn's binding is gone, when frames are dropped). Only the turn's own calls: a subagent's inner calls are not reported, but the `agent` tool call itself is (its result at detail). Never buffered, stored or replayed (not in the acks outbox); gated per pinned session like Presence. | Status and detail as accepted | high |
| O11 | Detail safety | — | `detail` text is untrusted (adapters render it escaped, never act on it); no coordinator-side value scrubbing (documented: operators redact with `on_tool_result` guards); the O4 clamps; an admin PUT enabling `detail` with `detail_in_groups: true` returns a warning; PROJECT-STATE records the risks. | Operator-owned, fail closed | medium |
| O12 | Existing behaviour | — | With `output` = `{}` and an adapter declaring neither field: frames byte-identical to today (proto3 defaults; tests pin it). Approvals, presence, acks, consulted links and tool_failures unchanged. | No regressions | high |
| O13 | Conformance & docs | — | Optional advisory conformance checks (as `tool_events`): an adapter declaring tool activity tolerates `ToolActivityEvent`; one declaring final/summary handles an End with no chunks. Adapter guide sections; ADMIN-API `output`; reference `channel-http` gains env flags to declare the new features (used by e2e). | Adapter authors know | high |

### 3.1 What End carries

| Case | narrated | final | summary |
|---|---|---|---|
| normal turn | joined text of all calls (today) | text of the last call | the generated summary |
| last call has no text (tool-only end, or cut with no text) | today's behaviour (the joined text, possibly empty) | an empty End text, as an empty reply today | summary of the turn; if the summary fails: an empty End text when the ceiling ≥ `final`, else the fixed "summary unavailable" note |
| output limit reached | joined text + marker (today) | last call's text + marker | summary + marker (the input says the turn was cut) |
| summary call fails / refused / times out / empty | — | — | the `final` text if the reply ceiling ≥ `final`; else the fixed note `(a summary of this reply is unavailable)` (fallback metric) |
| turn cancelled / deadline / error | today's error End | today's error End | today's error End; no summary call |
| reply hook Replaced / Withheld | replacement (today) | replacement | replacement; Replaced stores the replacement as `delivered_summary`, Withheld stores none (O8) |

## 4. Design

- **Proto**: Features 13/14, enums `ReplyMode` and `ToolActivityLevel`, message `ToolActivityEvent`, `CoordinatorMsg` 9.
- **Store**: 0085 (`channel_instance.output`, `message.delivered_summary`); registry put/get; history_page variant per mode.
- **Admin**: schema, validation, warnings, audit.
- **Channel**: effective computation (`effective_features`), per-turn resolver, sink method `send_tool_activity` +
  `tool_activity_level(turn_id)`, `reply_mode(turn_id)`, History filter.
- **Turn**: per-call text tracking, final/summary delivery, summary call, guard on delivered text, activity emission.
- **Reference/conformance/docs/e2e**.

## 5. Testing

- **Unit**: effective computation matrix (caps, declared incl UNSPECIFIED and unknown enum values, reply_default, unverified/group/covered clamps); proto round-trip; frame
  building (truncation, visible-name rule, detail fields absent at status); history filters; admin validation.
- **Integration** (Fake LLM + Postgres): multi-call turn under each mode (End text, chunks sent or not, stored rows,
  delivered_summary); every §3.1 row incl. the ceiling-summary fallback note; summary input rules per ceiling and tool activity; History summary mode omits rows without a summary; History final mode with covered-Pass restored rows; group clamp via conversation kind under each verification scheme; summary fallback on error; cancelled turn issues no summary; summary input excludes results below detail; arguments exclude resolved secrets; erase/retract clear delivered_summary; guard sees delivered text; tool activity frames per level and
  ordering; refused call FINISHED; unpinned turn; defaults byte-identical.
- **e2e**: channel-http declaring each mode against instances with caps; History per mode; tool activity status and
  detail; a non-declaring adapter unchanged; docs pins.
