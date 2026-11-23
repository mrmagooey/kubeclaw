# v2 subagent attachments: into and out of runs, images inside runs

Status: approved r3 (auto-develop; coherent at round 2, r2 notes applied). Parent: `docs/specs/2026-11-21-v2-subagents.md` (non-goal line 46,
follow-up F2); builds on `docs/specs/2026-11-23-v2-subagent-hardening.md`.

## 1. Request

User, verbatim: "Deliver all items in the suggested order", item 2 of the follow-up list: "Attachments into and out of runs"
(the parent spec's F2: "attachments in/out and images"). Constraints carried from the programme: the security model
(allow-only ceiling RBAC, identity from TurnContext never from arguments, broker holds secrets), existing patterns, YAGNI,
each cycle merged after the full gate.

## 2. Today (facts)

- `run_agent` / `start_agent` args are `{profile, task, deadline_seconds?}`, `additionalProperties: false`; the task is a
  bare string user row in the run's in-memory transcript.
- A run's prompt is `context::render` + `estimate` only: no `resolve_attachment_blocks`, no `attach_turn_media`;
  `images_enabled = false` is hard-coded (run.rs ~390); `owned_blobs`/`resolved` are empty; built-ins (incl.
  `read_attachment`/`list_attachments`) are not offered.
- Inner tool media: model-audience images become `[image: ...]` placeholders; user-audience blocks are `deliver()`ed into
  the run's private `TurnRichState` and then DISCARDED (only `.links()` is read, run.rs ~186). Links are forwarded (≤ 20).
- A foreground run's delegation already lets a capability with `uses.attachments` fetch the parent conversation's
  attachments by handle through `GET /v1/attachments/:handle` (audited with `agent_run_id`); background runs likewise
  (same conversation claims, fresh live turn id).
- Background results: `task.result_content` is a generic block array; capability tasks completed through the gateway may
  already carry image/resource blocks (bounded by `MAX_RESULT_DECODED_BYTES`, 16 MiB) which `finish_member` normalizes and
  delivers on the follow-up turn. Agent tasks only produce text + links.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| A1 | How does the parent hand attachments to a run? | (a) `attachments: [handle]` argument, resolved at admission in the parent's conversation; (b) offer `read_attachment`/`list_attachments` inside runs (whole conversation); (c) both | (a). New optional arg `attachments`: array of `att_<12hex>` handles, ≤ 10 unique, on both tools. Resolved with `attachment_handle::resolve_summary` scoped to the turn's conversation (TurnContext, never args) during `agent::admit`, after the chain check and before `consume_agent_slot` and the quota (a refusal spends nothing). When any handle is passed, `admit` first authorizes `kubeclaw/read_attachment` for the current principal and channel ceiling (same refusal text on a deny, audited). Unknown handle → fixed refusal `attachment not available` (no echo of the handle). | Explicit, least-privilege for the model's view; reuses the handle resolver and its conversation scoping; (b) gives a run everything and needs built-ins in runs | high |
| A2 | What does the run's model see of a passed attachment? | (a) the parent-turn rendering (image blocks, native documents, else labels); (b) labels only | (a), same rules as the parent's current message: an image (≤ 5 MiB, mime `image/*`) becomes a real image block iff the run's model path supports images (`deps.llm.supports_images()`); a document the provider supports natively (`supports_document(mime)`) becomes a native document block if it fits the run's window budget (`native_documents_fit`, run window per D5); everything else and large blobs: the standard `attachment_label` (`[attachment att_…: name, mime, size bytes]`). Retained hook text is NOT passed (it sits behind the D19 manifest gate of `read_attachment text:true`; YAGNI, documented). AGGREGATE LOAD BUDGET: bytes are loaded lazily in argument order and the loaded total (images + native documents) is capped at `MAX_TURN_MODEL_IMAGE_BYTES` (10 MiB); the budget IS the run's 10-image / 10 MiB model-media cap of A4 (one counter, no double counting: passed items are added to it first, inner-tool images later use what is left); an item over budget renders as its label. Media are counted by `context::estimate` (the existing `attach_turn_media`-then-estimate order). Group conversations: handles are conversation-wide, so any member's attachment can be passed, the same visibility as the parent turn (documented). | One rendering rule for users and runs; no new media path | medium |
| A3 | When are bytes loaded? | (a) at admission; (b) when the run executes | Validate at admission (handle → sha/mime/size summary stored on the row), load bytes at execution (`fetch_owned_blob` by the row's channel instance + sha). A blob gone by then (tombstone/erase) → that item renders as the label plus ` (no longer available)`; the run continues. | Background runs may start minutes later; no bytes held in memory or rows | high |
| A4 | Images produced by inner tools for the run's model | (a) keep placeholders; (b) enable `images_enabled` for runs | (b): `images_enabled = deps.llm.supports_images()` for the run; inner model-audience images go through `add_model_image` into the run's `TurnRichState` and are attached to the run's prompt by `context::attach_turn_media` for the call that follows (same caps: 10 images / 10 MiB per run). | Removes the parent spec's `images_enabled = false` non-goal with the existing mechanism | medium |
| A5 | User-facing files produced inside a run | (a) keep discarding; (b) forward to the parent as deliveries; (c) store to blob and link | (b). Foreground: the run's `TurnRichState` deliveries travel back in `DispatchResult` (new `agent_deliveries`) and are added to the parent's `TurnRichState` via `add_delivery` AFTER the parent's `on_tool_result` verdict (withheld → none forwarded), subject to the parent's per-turn caps (10 files / 10 MiB; excess dropped with the existing `attachment withheld` placeholder semantics and a tool-failure note). Background: the run's deliveries are encoded into the task `result_content` as user-audience MCP blocks (`image`/`resource` with `annotations.audience=["user"]`), bounded by `MAX_RESULT_DECODED_BYTES`; `finish_member` already normalizes and delivers them on the follow-up turn after the guard. SOURCE CAP: the run's own `TurnRichState` already caps deliveries at 10 files / 10 MiB per run (`add_delivery`), so buffered bytes are bounded per run. ONLY a run that ends `completed` forwards files; any other ending (failed, timed_out, cancelled, max_iterations, context_exhausted, stopped) drops them, and a parent verdict that withholds, rewrites (`Modify`) or holds the result forwards nothing and drops the buffer. BACKGROUND SIZE: `rich::estimated_result_bytes` counts decoded file bytes only (text/links are 0); with the 10 MiB per-run source cap it is always under `MAX_RESULT_DECODED_BYTES` (16 MiB). A defensive check stays: if it would not fit, ALL files are dropped (core line `[files not delivered: result too large]`), text never clipped for files; a unit test with an injected lower limit pins it. The stored row is ≈ 13.4 MB of base64 at most, held until delivery under `admin:tasks` (residual risk, documented). | Uses the existing delivery and guard paths end to end; (c) invents a new storage path | medium |
| A6 | What does the parent model see about forwarded files? | (a) nothing; (b) placeholder lines built in the run; (c) outcome lines built by the parent | (c). Foreground: the run's deliveries travel in `Executed`/`DispatchResult` (`agent_deliveries`) and are DROPPED in `finish_call` unless the verdict passed (Withheld, Modify, hold → dropped); in `post_call` (serial, call order, so the parent's 10-file cap is deterministic) each is offered to the parent's `TurnRichState::add_delivery` and the parent appends to `normalized.text` (so the persisted tool row has it) the EXISTING wordings: `user_only_placeholder(mime, size)` = `[user-facing attachment: <mime>, <n> bytes]` when accepted, `WITHHELD_TEXT` when dropped. No names (none are carried today; no sanitiser needed). Placeholder text is already core text added after the guard for every tool result, so this is the existing pattern. Background: `finish_member`'s normal normalization produces the same placeholders. A run that ends other than `completed` with buffered deliveries adds the new core line `[N file(s) not forwarded: the run did not complete]` to its report (foreground and background); a parent turn cancel drops the buffer with the turn. | The parent model is never told a dropped file was delivered | high |
| A7 | Recording passed attachments | (a) none; (b) column on `agent_run` | (b): `agent_run.attachments JSONB NOT NULL DEFAULT '[]'` holding `[{handle, sha256, mime, size, name}]` (summary only, no bytes, no retained text); exposed on the admin run view. Migration `0074_agent_attachments.sql`. Erasure: rows are deleted (existing). | Audit of what a run was given; admin view consistency | high |
| A8 | Inner tools' access to attachments via the gateway | (a) restrict run tokens to passed handles; (b) unchanged (conversation-scoped) | (b), documented. A capability in a run with `uses.attachments` may fetch any handle of the parent conversation, as it can in the parent turn; the audit row carries `agent_run_id`. Passing a handle needs the same `invoke tool:kubeclaw/read_attachment` grant (A1), so the run's model never reads what the principal could not. | Restricting needs a new token claim and gateway rule for no added protection: the same capability can be called directly by the parent | medium |
| A9 | Quotas | (a) new kind; (b) none | (b): passing an attachment is not a fetch through the gateway; no `AttachmentFetch` charge. The per-run caps (10 passed, 10 images, 10 MiB) bound it. | YAGNI | medium |
| A11 | What does an approver see? | (a) handles only; (b) resolved summaries in the approval source | (b), AMENDING hardening D9: `approval_source(source, profile, attachments: Option<&[AttachmentSummary]>)`; for an Agent call with passed attachments the `source` is `{"kind":"agent","profile":…,"attachments":[{"name","mime","size"}]}` — the key is OMITTED when none, so existing pins and older UIs stay valid; built at the approval gate, which runs after `admit` (as the profile already is); `name` is the stored attachment name clipped to 200 chars with control characters removed (the UI escapes it as for every field); the approval.rs tests ~1688-1701 gain the attachments case; kc-approval-ui shows "subagent <profile>" plus "with N file(s): name, …". The run's model uses the coordinator's provider client (`deps.llm`; a profile `model` selects a model of that same provider), so passed bytes go to the same provider as the parent's — documented. | The approver can see what goes where | high |
| A12 | Inheritance and lifetime | — | No inheritance: a `start_agent` from a follow-up turn passes handles explicitly. `agent_run.attachments` (names, sizes) is deleted with the row on conversation/principal erasure (existing cascade and `principal_erase`). | Explicit over implicit | high |
| A10 | Approval/guards visibility | — | `on_tool_call` guards for `kubeclaw/run_agent`/`start_agent` see the `attachments` argument (handles) as part of `arguments`, unchanged mechanism; guards cannot rewrite agent arguments (existing). `on_tool_result` sees the forwarded-file placeholder lines in text; with `include_rich` the reply guard sees forwarded deliveries at turn end (existing). | No new guard surface | high |

## 4. Design

- `turn/agent/mod.rs`: `Args.attachments: Vec<String>` (schema: array, items pattern `^att_[0-9a-f]{12}$`, maxItems 10,
  uniqueItems); `AgentAdmission.attachments: Vec<AttachmentSummary>` resolved in `admit`; `NewRun.attachments`.
- `store/agent_run.rs`: column + field; `run_full` returns it.
- `turn/agent/run.rs`: build the initial user row as text + `kubeclaw_attachment` reference blocks (the parent's
  `attachment_block` shape); before the first model call load bytes into a run-local `resolved` map and
  `resolved_images`; `prompt_and_estimate` calls `context::resolve_attachment_blocks` (current message = the task row
  only) and `context::attach_turn_media` (run rich state); `images_enabled` from `deps.llm.supports_images()`.
- Results: `result_block` takes the forwarded-file placeholders; foreground `DispatchResult.agent_deliveries`;
  background `result_content` gains the encoded user-audience blocks.
- Fixed text: `attachment not available`.
- Limits: `MAX_RUN_ATTACHMENTS = 10` (passed); images and deliveries use the existing per-turn constants per run.

## 5. Testing

- Admission: `unknown` and `other conversation` handles give the identical fixed text and leave the per-turn slot and quota unspent.
- Guard: parent `on_tool_result` withholds / modifies → no file delivered (foreground); follow-up `finish_member` verdict withholds → no file delivered (background); a run ending `timed_out` forwards no files.
- Budget: 3 × 5 MiB passed images → first two loaded, third a label; background boundary result (10 MiB files + max report) fits; an over-limit result drops all files with the fixed line.
- Unit: args schema/parse (bad handle pattern, > 10, duplicates); admission refusal text; label rendering for a vanished
  blob; result placeholder lines.
- Integration (coordinator tests with fake LLM): image passed to a run reaches the run's model as an image block when the
  fake supports images and as a label when not; a document natively when supported; a handle from another conversation
  is refused with the fixed text and spends no slot; an inner tool's user-facing image is delivered to the user by a
  foreground run's parent turn, and withheld when the parent's guard withholds the result; background run's file is
  delivered on the follow-up turn; parent caps hold (11th file dropped); admin run view shows `attachments`; erased blob
  between start and execution renders "no longer available".
- e2e: `subagent_receives_an_attachment_and_returns_a_file` (foreground) in `e2e/tests/subagents.rs` with a fake-llm
  directive if needed; docs pins.

## 6. Docs

Capability author guide 5p (args, what the run sees, forwarded files), tool-author guide "Calls from a subagent run",
ADMIN-API agent-runs `attachments`, INSTALL "Operating subagents" (migration 0074, caps), PROJECT-STATE (resolve the
non-goal risks if listed; add residual risks: A8 conversation-wide gateway access; background result_content holds file
bytes until delivery under `admin:tasks`), CHANGELOG.

## 7. Round notes

Round 1 (r1 → r2): C2 approver visibility → A11 (summaries in the approval source, provider statement); C3 aggregate load
budget shared with the model-media cap, estimate counts media; C4 retained text dropped (YAGNI), group visibility
documented; C5 outcome lines built by the parent after `add_delivery`, sanitised; source cap per run; C6 background size
bound, files dropped before text, boundary test; C7 withhold/Modify/hold forward nothing; C9 A4 kept under F2 with the
estimate rule; C10 only `completed` forwards files, erasure covers the column, no inheritance (A12).
Round 2 (r2 → r3, coherent: true): exact existing placeholder strings (no names) and forwarding in `post_call` via `Executed`, dropped unless the verdict passed; size check is files-only and defensive with an injected-limit test; A11 amends D9 with the key omitted when empty; a not-forwarded core line for runs that do not complete; A1/A2 wording.

Final review: passing attachments requires `invoke tool:kubeclaw/read_attachment` (the grant that reading them needs).
