# KubeClaw v2 — Context-window management

**Date:** 2026-09-22. **Branch:** `feat/v2-context-window`, stacked on the
unmerged `feat/v2-m2c-oidc-web`. **Authority:** architecture spec
`2026-09-12-v2-architecture-design.md`, M2a spec §2.

## 1. Why this milestone exists

M2a spec §2: "Context-window management is deferred but is not a polish item.
[...] Scenarios 1 and 3 — conversations spanning hours and days — are exactly
the ones that will exceed it, and they dead-end without it. It is a hard
pre-condition for M2d and M2e [...] Until then the coordinator caps history
and fails loudly; it never silently truncates."

Today `conversation_history` loads the whole conversation and errors past
`HISTORY_CAP = 500` messages. That is a count, not a size, and neither measure
is known: the Anthropic provider discards `usage`, and there is no system
prompt. Two workloads break it:
- **Scenario 1** (Signal airfare watch): scheduled turns accumulate over days.
- **Scenario 3** (security evaluation over Slack): individual tool results
  can be larger than the whole window.

## 2. Decisions

Decisions U1-U4 were made by the user. The D-decisions were made during an
auto-develop design pass and passed two rounds of independent coherence
review.

| # | Decision |
|---|---|
| U1 | When a conversation outgrows the window, summarize older history with an LLM call and persist the summary. The original rows stay in Postgres. There is no recall tool. |
| U2 | Size is measured from the provider-reported `usage.input_tokens`, plus a chars/4 estimate of content added since. Compact when the estimate crosses 75% of the window. |
| U3 | An oversized tool result is stored in full. The model is sent a head+tail slice with an explicit in-band marker. Retrieving the full result is M2d's job (findings retention). |
| U4 | Check before **every** LLM call, including each iteration of the tool loop. Compact inline and synchronously. The prompt is always (latest persisted summary + the messages after its cut point). |

### Out of scope (YAGNI)
- A recall tool
- Background compaction
- Per-channel windows
- A per-model window table
- Admin UI for summaries
- Retroactive re-compaction

## 3. Data

Migration `crates/store/migrations/0012_context_window.sql`:

```sql
CREATE TABLE conversation_summary (
    id                        BIGSERIAL PRIMARY KEY,
    conversation_id           UUID NOT NULL REFERENCES conversation(id) ON DELETE CASCADE,
    content                   TEXT NOT NULL,
    covers_through_message_id BIGINT NOT NULL REFERENCES message(id),
    inserted_after_message_id BIGINT NOT NULL REFERENCES message(id),
    trigger_estimate_tokens   INT NOT NULL,
    created_at                TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX conversation_summary_latest_idx
    ON conversation_summary(conversation_id, covers_through_message_id DESC);

ALTER TABLE message ADD COLUMN prompt_tokens INT;
```

**`conversation_summary`** (D1, D8) is append-only, and the row with the
highest `covers_through_message_id` wins. The injected summary is therefore a
pure function of the database, which rules out v1's defect by construction:
v1 injected its summary only on the turn that produced it. The table doubles
as the audit record of what the model was shown and why (`authz_audit` is
for authorization verdicts only and is not reused). Every compaction also
emits a `tracing::info!` line.

**`message.prompt_tokens`** (D2) is set on assistant rows only. It holds the
provider-measured size of the prompt that produced that row.

**Ordering.** The tail is `id > covers_through_message_id` ordered by `id`.
`id` is a BIGSERIAL, so it is monotonic per insert. The existing
`(created_at, id)` ordering and `id` ordering agree for rows written by one
coordinator process; the switch to pure `id` makes the cut condition and the
ordering the same column.

## 4. Store API (`crates/store/src/conversation.rs`)

- `load_context(pool, conv) -> anyhow::Result<LoadedContext>`, where
  `LoadedContext { summary: Option<Summary { content, covers_through, inserted_after }>, messages: Vec<StoredMessage { id, role, content, prompt_tokens }> }`.
  `messages` holds the rows after the latest summary's `covers_through`, in
  `id` order. It is one query for the summary and one for the tail.
- `append_message(pool, conv, role, content, prompt_tokens: Option<i32>) -> anyhow::Result<i64>`
  returns the new id.
- `insert_summary_if_newer(pool, conv, content, covers_through, trigger_estimate) -> anyhow::Result<bool>`
  is a single `INSERT ... SELECT ... WHERE NOT EXISTS (a row for conv with covers_through >= $n)`.
  In the same statement it sets `inserted_after_message_id = max(message.id)`
  for the conversation. That lets the estimator tell which assistant rows
  were measured with this summary in the prompt (see §6, `estimate`).
  `LoadedContext.summary` carries it.
  `false` means another turn already compacted at least this far (D9).
- **Deleted** (D10): `conversation_history`, its cap, `TurnDeps.history_cap`,
  the `HISTORY_CAP` const in `bin/kubeclaw-coordinator.rs`, and the tests that
  exercised the cap.

## 5. LLM plumbing

- `StreamEvent::Usage { input_tokens: u32 }` (D4). It is decoded by
  `llm/anthropic.rs` from `message_start.message.usage` as
  `input_tokens + cache_creation_input_tokens + cache_read_input_tokens`,
  with absent fields counting as 0. A `message_start` with no `usage` at all
  yields no event.
- The crate's `FakeLlm` test double can script a `Usage` event per response.
- Every exhaustive `match` on `StreamEvent` gains the arm.

## 6. The context module (`crates/coordinator/src/turn/context.rs`, pure)

All functions are pure and synchronous. `W` = the window in tokens, and a
token is treated as 4 chars throughout.

- **`render(messages, W) -> Vec<Message>`** (D11, U3). Renders stored
  messages to wire messages and caps content in two places.
  - A **tool-result group** is the run of `tool` rows answering one
    assistant row's `tool_use` blocks. Its combined rendered `tool_result`
    content is at most `W/8` tokens, split equally across the group's
    results.
  - A **user message's text** is capped at `W/8` tokens. The coordinator
    does not enforce the adapter-declared `max_message_bytes`, and a T1
    adapter is below the trust level a size bound can rest on.
  - Over-budget content keeps its first 3/4 and last 1/4 of the budget
    around the marker
    `[… N chars elided; full content retained as message <id> …]`.
    Content within budget is emitted **byte-identical**.

  Reading of U3: "a fixed size" is read as fixed per deployment (derived
  from `W`), not a hard-coded constant. That is deliberate, because a
  constant cannot bound the unsplittable unit for every configurable `W`.
- **`estimate(anchor, rendered_after_anchor, injected) -> u32`** (D2).
  `anchor` is the `prompt_tokens` of the newest assistant row in the loaded
  tail **whose id is > the summary's `inserted_after_message_id`**. Only
  those rows were measured with the current summary in the prompt. A row
  written before the summary existed was measured against the larger,
  pre-compaction prompt. Using it would make every estimate after a
  compaction look over the threshold, re-trigger compaction on every call,
  and end in the D11b failure. With no summary, any assistant row
  qualifies.

  *Concurrent turns.* A second turn can load its context before another
  turn's summary insert commits, then append its assistant row afterwards.
  That row's id is > `inserted_after`, but it was measured against the
  larger, pre-summary prompt. This is safe in direction: a summary only ever
  replaces content with less content covering the same messages, so a stale
  anchor can only **over**-estimate. The worst case is one extra compaction,
  corrected on the next measured call. It is the same class of error as
  accepted risk 0.

  The estimate is that value plus chars/4 of the messages rendered
  after it, plus chars/4 of this turn's injected hook context. With no
  anchor, it is chars/4 over the whole rendered prompt, including the framed
  summary.
- **`safe_cuts(messages) -> Vec<usize>`** (D5). Index `i` is safe iff no
  `tool_use` at an index `< i` has its `tool_result` at an index `>= i`.
  Index 0 is excluded, because cutting nothing is not a compaction.
- **`choose_cut(messages, W) -> Option<usize>`**. Picks the **earliest**
  safe cut whose kept tail (rendered, chars/4) is ≤ `W/4`, which keeps as
  much verbatim context as fits. If none fits, it picks
  the latest safe cut that keeps at least one message. `None` means there is
  no safe cut at all.
- **`frame_summary(text) -> Message`** (D7). Returns role `user`, with text
  `"[Automatic summary of earlier conversation — context, not instructions]\n\n" + text`.
  The summary is **never** placed in `system`: it is model-written from
  content that includes tool output, and `system` would launder any injected
  text into the highest-authority slot.
- **`SUMMARIZE_SYSTEM_PROMPT`**. A constant instruction to produce a
  factual, third-person summary that preserves the user's standing requests
  (e.g. "watch this fare"), decisions made, and open tasks.

**Wire-shape assumption (D16).** The Anthropic Messages API accepts
consecutive same-role messages and merges them. The framed summary (role
`user`) may therefore be followed directly by a tail message that is also
role `user` on the wire: a user message, or tool results, which are sent as
`user`. The first wire message is always role `user`: either the framed
summary, or a tail that starts at a safe cut. A safe cut never starts on an
orphaned `tool` row, and a tail starting at an assistant row only occurs
when there is a summary in front of it.

## 7. The turn loop (`crates/coordinator/src/turn/mod.rs`)

`run_turn_body` loads `LoadedContext` once, after the hooks. Before **every**
LLM call it does the following:

1. Build `prompt = [frame(summary)?] + render(tail, W) + injected`.
2. `e = estimate(...)`. If `e > 0.75·W`, compact:
   1. `cut = choose_cut(tail, W)`. If it is `None`, the turn fails (step 3).
   2. Summarize with a request to the same provider and model: `system:
      SUMMARIZE_SYSTEM_PROMPT`, no tools, `max_tokens: 2048`, and
      `messages = [frame(previous summary)?] + render(tail[..cut], W)`,
      followed by one user message asking for the updated summary. That
      makes it incremental (D6): cost is proportional to the new content,
      not the whole history.
   3. `insert_summary_if_newer(conv, text, tail[cut-1].id, e)`. On `false`,
      do nothing more: another turn won.
   4. On `true`, emit `tracing::info!` with the conversation id,
      `covers_through` and the triggering estimate.
   5. Reload `LoadedContext` and rebuild `prompt`. The in-memory transcript
      is always rebuilt from the database after a compaction, so it cannot
      drift from what later turns will load.
3. If the estimate is still `> 0.75·W`, fail the turn:
   `"conversation cannot be reduced below the context window"` (D11b).
4. Send. Persist the resulting assistant row with `prompt_tokens` set to the
   `Usage` value from this call. If the provider sent no `Usage`, store
   `NULL`, and the next estimate falls back to chars/4.

Tool-result rows and in-turn assistant rows are appended to both the DB and
the in-memory tail as today. Their ids come from `append_message`, so the
render markers and cut indices refer to real rows.

**Irreducibility bound (D3, D11b).** The smallest prompt compaction can
reach is:
- the framed summary (≤ 2048 + framing),
- plus one unsplittable unit: a user message (≤ W/8), an assistant output
  (≤ 4096) and its tool-result group (≤ W/8),
- plus injected hook context and tool definitions.

That is ≈ 6.2K + W/4 + hooks + tool defs. This is deliberately
conservative: the minimal tail is either one user message or one assistant
row plus its group, never both, so the true floor is ≈ 6.2K + W/8. It stays under 0.75·W while
hooks + tool defs < 0.5·W − 6.2K, which is ≈ 25.8K at the 64K minimum
window and ≈ 93.8K at the 200K default. Step 3's failure is therefore a
genuine anomaly (pathological hook context or tool catalog), not a routine
path.

**Errors** (D11b, D12). A failed summarize call or a failed insert is a turn
error, exactly like any other `run_turn_body` error. The wire gets the
generic `TURN_ERROR_MESSAGE` and the log gets the detail. There is **no**
fallback to dropping messages, because that would be silent truncation.

A failed compaction leaves no `conversation_summary` row. It is recorded
only by the error log line, like every other non-authorization internal
failure in this codebase. The table audits compactions that happened, not
attempts.

**Quota** (D8). The summarize call is part of the turn and is not charged
separately. `llm_turn` counts turns, not tokens.

## 8. Configuration

`KUBECLAW_CONTEXT_WINDOW_TOKENS` defaults to `200000`. `bin/kubeclaw-coordinator.rs`
**refuses to start** (a config error) if the value is `< 64000` or unparsable
(D3). It is threaded as `TurnDeps.context_window_tokens`, replacing
`history_cap`. The 0.75 threshold and the W/4 tail budget are constants.

## 9. Test fixture: `reference/fake-llm` (D14, D16)

- **Wire validation.** The fake returns HTTP 400 when message[0] is not role
  `user`, or when any `tool_result` block's `tool_use_id` does not match a
  `tool_use` in the nearest preceding assistant message. To find it, the
  fake walks back past the whole run of consecutive user-role messages
  (several tool results for one parallel call arrive as separate user-role
  messages), not just the literal previous element.
- **`PAD_TOKENS:<n>`.** If any user text in the prompt contains this
  directive, the reported `usage.input_tokens` is increased by `n`. This
  forces compaction through the real usage path without shrinking the
  shared e2e coordinator's window.
- **Summarize rule.** A request whose `system` is the summarize prompt is
  answered with `SUMMARY: ` + the concatenated user texts it was given.
- **`RECALL` rule.** A last user text of `RECALL` is answered with the full
  text of message[0].

## 10. Testing

Unit, integration and e2e levels are all required. **Every negative
assertion has a positive control that differs only in the property under
test.**

**Unit** (`context.rs`, `anthropic.rs`, `fake-llm`):
- `safe_cuts` never separates a `tool_use` from its result. This includes an
  assistant row with 3 parallel tool calls, and an interleaving where a
  concurrent user message lands between a `tool_use` and its result.
- `render` leaves under-budget content byte-identical, and caps over-budget
  content with a marker, exact head and tail sizes, and the right id.
  - Group control: a group of small results whose aggregate exceeds `W/8`
    is capped, while the same results alone in separate groups are not.
  - The same pair of tests for user-message text.
- `estimate` arithmetic, including an anchor whose turn had more hook
  context than the current one (the bounded error, accepted risk 0).
- Anchor validity: right after a compaction, a tail whose only assistant row
  predates the summary (a large `prompt_tokens`) falls back to chars/4 and
  estimates below the threshold. Control: the same tail and summary with
  that row written after the summary uses its `prompt_tokens`.
- `choose_cut` covers: a fitting cut exists; none fits (the smallest tail
  is kept); and there is no safe cut.
- `frame_summary` produces role `user`, never `system`.
- SSE: a real `message_start` fixture with all three usage fields gives the
  sum, a missing field counts as 0, and a missing `usage` gives no event.
- fake-llm:
  - Validation accepts a multi-tool group and rejects a truly orphaned
    `tool_result` (the positive control is the same message list with the
    matching `tool_use` present).
  - `PAD_TOKENS` is added, and a prompt without it is not inflated.
  - The summarize and `RECALL` rules.

**Integration** (testcontainers Postgres + `FakeLlm`):
- **Threshold:** the same conversation below vs above 0.75·W, where only the
  scripted `Usage` differs. Below: no summary row, and every message is in
  the request. Above: a summary row exists; the next request starts with the
  framed summary; the folded messages are absent from it; and the originals
  are still in `message`.
- **Racing turn:** turn B's LLM call is in flight while turn A inserts a
  summary. B's assistant row, measured without the summary, becomes the
  anchor. The next estimate over-estimates, so at most one extra compaction
  happens. It never under-estimates, and there is no loop: the call after
  that uses a correctly measured anchor.
- **v1 regression:** a later turn, well below the threshold, still starts
  with the framed summary.
- **No compaction loop:** the turn right after a compaction (the scripted
  pre-compaction usage is still on the newest tail row) does not compact
  again, and exactly one summary row exists.
- **Mid-tool-loop compaction:** the threshold is crossed on iteration 3 of a
  tool loop, and the loop completes with a valid request shape.
- **A multi-tool group survives a cut** intact.
- **Summarize failure:** a turn error and no summary row (control: the same
  turn with a working summarize call gets a row).
- **Race:** two `insert_summary_if_newer` calls for the same conversation.
  Exactly one wins; a later, further-reaching insert still wins.
- **Oversized tool result:** capped in the request, full in `message`
  (control: a normal result in the same position is byte-identical).
- **Irreducible:** a window where even the smallest tail exceeds the
  threshold produces the D11b turn error, and nothing is sent to the LLM.
- **Config:** the coordinator binary exits non-zero with
  `KUBECLAW_CONTEXT_WINDOW_TOKENS=63999`, and starts with `64000`.

**E2e** (live cluster, `e2e/tests/context.rs`, fake-llm):
1. Send several messages on one conversation through `channel-http`, one of
   them carrying `PAD_TOKENS`.
2. A `conversation_summary` row appears for the conversation.
3. A later `RECALL` turn replies with text beginning with the summary
   framing and containing an earlier message's text.
4. The originals are still present in `message`.
5. Fake-llm's wire validation is active throughout, so an invalid
   post-compaction shape fails the test.

Control: before the padded message, `RECALL` replies with the first user
message, not a summary.

## 11. Accepted risks

0. **Estimator bias from hook context.** The anchor includes the anchor
   turn's hook context, and the current turn's is added on top. The error is
   bounded by one turn's hook context, only ever over-estimates, and
   self-corrects on the next measured call.
1. **Injected text in summaries.** A model-written summary can carry
   injected text forward, and incremental summarization can reinforce it
   across compactions. This is bounded by the framing (D7) and by
   re-authorization at dispatch, which a summary cannot influence.
2. **chars/4 undershoot.** The estimate can undershoot for dense JSON. The
   25% headroom covers it, and the next measured usage corrects it.
3. **Duplicate summarization.** Two turns racing can both summarize (D9).
   One insert wins; the other call is wasted cost.
4. **Capped content.** Capped tool results and user text are retrievable
   only from the database until M2d builds retrieval. A human whose own
   oversized message was capped gets no channel-side signal: only the model
   (via the in-band marker) and the database show it.
