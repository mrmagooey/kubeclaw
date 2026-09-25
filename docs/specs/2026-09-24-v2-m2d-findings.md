# KubeClaw v2 — M2d part 2: findings retention

**Date:** 2026-09-24. **Branch:** `feat/v2-m2d-findings` (from `v2` @ `9f90bfb`).
**Authority:** the architecture spec, plus context-window spec decision U3. This design passed two rounds of independent coherence review; round 1 rejected it with 3 concerns, and round 2 approved it with 3 refinements, all folded in below.

## 1. Why

Context-window decision U3: *"An oversized tool result is stored in full. The model is sent a head+tail slice with an explicit in-band marker. Retrieving the full result is M2d's job (findings retention)."*

The render cap marker reads `[… N chars elided; full content retained as message <id> …]`. The full content does sit, untouched, in `message.content`, but nothing can read it back.

Scenario 3 is a security evaluation steered over a chat channel. It produces scan results larger than the whole window, and a scan keeps progressing between check-ins. That means scheduled turns on the same conversation, and therefore compaction. The agent must be able to read the part it was not shown, including after compaction.

## 2. Decisions

| # | Decision |
|---|---|
| F1 | The **model** retrieves retained content, through a built-in tool `kubeclaw/read_message`. There is no admin route and no chat command (YAGNI). |
| F2 | The tool **pages** by char offset and length. Search is deferred until paging proves too chatty. |
| F3 | **Page size is group-aware.** `BuiltinTool::call` gains `meta: CallMeta { group_size: usize }`, the number of `tool_use` blocks in the assistant message being dispatched. The maximum page text is `render_budget_chars(W) / group_size − HEADER_MAX_CHARS`, which is exactly render's per-result budget less the header, so a page never re-caps. `length` defaults to that maximum and is clamped to it. `schedule_turn` ignores `meta`. |
| F4 | Only rows **in the calling turn's conversation** are readable. A missing row, a row in another conversation, and a row the caller may not read all return the **same** generic tool error: `no such message in this conversation`. |
| F5 | Rows of any role can be read. |
| F6 | The tool needs the grant `tool:kubeclaw/read_message` ∩ channel ceiling, like every tool. **In addition**, a `tool` row is returned only if the caller is *currently* authorized for the tool that produced it:<br>• look up the conversation's assistant `tool_use` block whose id equals the row's `tool_use_id`;<br>• resolve its name **with the same lookup the dispatcher uses** (registry → built-in → capability, where a capability tool is matched by string equality against `qualify(capability, tool)`, never by splitting on `__`);<br>• then re-run `authorize_tool` / `authorize_capability`, including the ceiling.<br>If the tool is not found or not authorized, the caller gets the generic error. `ReadMessageBuiltin` captures `pool`, `policy` and `window`. |
| F7 | Offsets count **Unicode scalar chars**, over the text produced by the **same extraction function render uses** before capping, so offsets line up with the marker's N. |
| F8 | The reply is a header line followed by the raw text (not JSON, because escaping would inflate the rendered length):<br>`[message <id> (<role>) chars <offset>..<end> of <total>; next_offset=<n>]` or `…; end]`, then `\n`, then the text.<br>An offset ≥ total returns empty text with `end`. That is not an error. |
| F9 | The render marker is unchanged. The tool's description explains it. |
| F10 | Retention: content is **kept indefinitely** (the retained output *is* the finding). Deletion stays the existing cascade. |
| F11–F13 | Out of scope: a structured finding model, an admin read route, and the blob endpoint. |
| F14 | **Retained ids survive compaction deterministically.**<br>• Migration 0017 adds `conversation_summary.retained_message_ids BIGINT[] NOT NULL DEFAULT '{}'`.<br>• `render` also returns the ids of the rows it elided, for tool results and for user text.<br>• On compaction, the new list is the previous summary's list ∪ the elided ids **of rows before the cut** (the rows the summary covers; rows still in the visible tail are excluded), sorted and deduplicated.<br>• `frame_summary` appends one line: `Full content retained (not shown) for messages: <ids>`. It shows at most the **50 most recent** ids (`RETAINED_IDS_SHOWN`). If there are more, it adds `(and K older)`, so the line's size is bounded. |
| F15 | Accepted risks (PROJECT-STATE):<br>(1) Message storage grows without bound. The upgrade path is an inbound_seen-style TTL pruner.<br>(2) In a shared conversation, a principal holding both `read_message` and the producing tool's grant can read another principal's full output of that tool. This is intended, because a shared conversation is shared.<br>(3) Ids older than the most recent 50 are only named by count, although the tool can still read them. |

## 3. Components

- **Store** (`crates/store`): migration `0017_summary_retained_ids.sql`.
  - `load_message(pool, conversation_id, message_id) -> Option<StoredMessage>` (`WHERE id=$1 AND conversation_id=$2`).
  - `find_tool_use_name(pool, conversation_id, tool_use_id) -> Option<String>`, which searches assistant rows' `content` for the `tool_use` block with that id.
  - The summary read/insert carries `retained_message_ids`.
- **Coordinator:**
  - `turn/context.rs`: `render` returns `(Vec<Message>, Vec<i64> /*elided ids by row index*/)`, or an equivalent carrying row indices so compaction can filter by the cut. `extract_text` becomes shared (`pub(crate)`). `frame_summary(content, retained_ids)` produces the bounded line.
  - `turn/tools.rs`: adds `CallMeta` to `BuiltinTool::call`; the dispatcher passes `group_size`.
  - New `turn/read_message.rs`: `ReadMessageBuiltin`, registered next to `ScheduleTurnBuiltin`.
  - `turn/mod.rs` `compact`: computes the union and passes it to `insert_summary_if_newer`.
- **Logs** carry message ids and sizes, never content.

## 4. Testing

Every negative test has a positive control that differs only in the property under test.

- **Unit:**
  - paging math, including multi-byte chars at the page edges;
  - clamping;
  - an offset past the end → empty text and `end`;
  - extraction parity: render's head + elided middle + tail equals the extracted text;
  - the page-size formula equals render's per-result budget for group sizes 1, 2 and 5, and a rendered page contains no marker;
  - the header is ≤ `HEADER_MAX_CHARS`;
  - `frame_summary`: 0 ids → no line; 3 ids → all shown; 60 ids → the last 50 plus `(and 10 older)`.
- **Integration (testcontainers):**
  - another conversation's row → the generic error; the same row read in its own conversation → its content;
  - a missing id → the same error;
  - no grant → the tool is absent from the list; granted → present;
  - paging reassembles the full content exactly;
  - a read batched with another tool call → the render contains no marker;
  - the producing tool's grant revoked → the generic error; granted → content;
  - a capability-produced row → authorized through `capability:<name>`;
  - compaction over an elided row → its id is in `retained_message_ids` and in the injected line;
  - a second compaction keeps the union;
  - an elided row still in the tail is **not** listed;
  - control: a compaction with no elided row → an empty list and no line.
- **e2e (live cluster):**
  - a tool result exceeding the cap;
  - a fake-llm rule calls `kubeclaw/read_message` with the marker's id and an offset inside the elided middle, and the reply echoes a sentinel that exists only in the middle (control: the sentinel is absent from the capped prompt);
  - after a forced compaction, the id from the summary line still retrieves it.

## 5. Out of scope
Search/grep, TTL/purge, a structured findings model, an admin/operator read route, the blob endpoint, and marker text changes.
