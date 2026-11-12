# v2 small interface items: hook citations, output limit, large by-handle attachments, consume flag

Date 2026-10-29. Branch `feat/small-items` off v2 @ 499f8f74 (after the task-complete-hook merge). Cycle 4 of 4 in the scenario-gaps programme.
Code citations are against v2 @ 499f8f74 unless marked otherwise.

## 1. Goal and request

The programme came out of a scenario gap audit of four scenarios: "A user asks for an nmap scan to be run, and to be notified via email when it is finished. An organisations users login to a web interface and get rag assisted answers to their queries. An admin blocks new users from using the system. A user asks for a pdf to be summarised". The user's request (2026-10-27), verbatim:

> "Sequentially take each one through auto-develop"

Cycle 4 as programmed: "small items: hook-path citations, configurable max_output_tokens, chunked/large upload path, on_attachment consume flag." Plus a carried chore: the pre-existing `unused_mut` warning at `crates/policy/tests/ceiling.rs:1009`.

Standing constraints: foundations, not features (no built-in RAG, extractor, mailer or object store service); follow-ups found in the cycle are fixed before the merge; never edit an applied migration (latest applied is 0058, this cycle takes 0059); tests at unit, integration and end-to-end level; reference adapters and capabilities are vehicles only.

**What is built**
- **A.** Hook results (`on_turn_pre`, `on_attachment`) may carry MCP `resource_link` blocks. They go through the same validation as tool links, reach the model as `[link: <uri>]` text, and reach the channel as consulted links.
- **B.** The turn's output limit becomes `KUBECLAW_MAX_OUTPUT_TOKENS` (default 4096). A reply the provider cut off at the limit is no longer silent: the reply carries a fixed marker and cut tool calls are never executed.
- **C.** An opt-in second upload tier: bodies above 5 MiB up to `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` (default 5 MiB, so off; hard maximum 64 MiB). A large item is never inlined to a hook or the model. A hook that declares `hook_config.by_handle` receives it as a handle and fetches the bytes with the cycle 2 route `GET /v1/attachments/:handle`, during its own call (C17) or later.
- **D.** `_meta["kubeclaw/consumed"]: true` on an `on_attachment` result says "I handled what you sent me": those items are not sent natively and count as covered.
- **E.** The `unused_mut` chore.

**What is NOT built** (section 12): an upload quota (risk 84), a per-instance output limit, a context attribution prefix, range requests, a chunked or resumable upload protocol, citation verification (risk 144). C is a LARGER single-request upload, not a chunked one.

## 2. Current state (v2 @ 499f8f74)

**A. Links.**
- `consulted_links` come only from tool-result `resource_link` blocks. `link_block` (`crates/coordinator/src/turn/rich.rs:651`) validates the uri with `valid_link_uri` (`:486`, http(s) only, at most `MAX_LINK_URI_BYTES` = 2048 bytes, `:28`), takes the title from `link_title` (`:527`, at most `MAX_LINK_TITLE_CHARS` = 200, `:29`), and calls `TurnRichState::add_link` (`:260`), which caps the list at `MAX_CONSULTED_LINKS` = 20 (`:27`) and drops duplicates. It returns the model text `[link: <uri>]`, `LINK_USER_ONLY_TEXT` (`[user-facing link]`, `:37`) for a user-only audience, or `UNSUPPORTED_BLOCK_TEXT` (`[unsupported content block]`, `:34`) for a bad uri. Only a non-error result adds a link (`rich.rs:661`).
- Hook results are injected RAW. `injected_content` (`turn/hooks.rs:120`) returns each `Ok` record's `content` unchanged (called from `turn/mod.rs:2046` for `on_attachment` and `:2096` for `on_turn_pre`; the result becomes user-role messages). A `resource_link` in a hook result is neither validated nor collected and would reach the provider raw. `has_something_to_say` (`hooks.rs:129`) already counts any non-blank-text block, so a link-only result is injected.
- Coverage (`text_covered`, `hooks.rs:140`; `audio_covered`, `:156`; `document_covered`, `:162`) reads the record's raw `content` for non-blank `text` blocks.
- Docs say annotations on hook results are ignored: author guide section 5e (`docs/capability-author-guide.md:651`) and the server guide hooks section ("Injected content" bullet, `docs/capability-server-guide.md:116`).
- `TurnRichState` is created at `turn/mod.rs:2164` (`seeded_rich.unwrap_or_default()`), after both hook phases ran.

**B. Output limit.**
- The turn call hard-codes `max_tokens: 4096` (`turn/mod.rs:2195`). The summary call uses `context::SUMMARY_MAX_TOKENS` = 2048 (`turn/context.rs:20`, used at `turn/mod.rs:1688`). Gateway callers set their own under `KUBECLAW_GATEWAY_MAX_TOKENS_CAP` (default 8192, `INSTALL.md:1968`).
- `StreamEvent::End { stop_reason }` (`llm/mod.rs:76-78`) is discarded: `StreamEvent::End { .. } => {}` (`turn/mod.rs:2225`). A reply cut at the limit is silent.
- The Anthropic parser turns a `message_delta` with a `stop_reason` into `End` (`llm/anthropic.rs:466-471`). An invalid tool-argument JSON at `content_block_stop` is a hard stream error (`:375-394`). `decode_sse_events` (`:528`) holds per-stream state in `DecodeState` (`:501`) beside `tool_blocks`. `FakeLlm::scripted` (`llm/fake.rs:31`) already accepts any scripted `StreamEvent`, including `End { stop_reason: "max_tokens" }`.
- The context window is read at startup by `context::parse_context_window` (`turn/context.rs:46`, default 200000, minimum `MIN_CONTEXT_WINDOW_TOKENS` = 64000, `:17`; wired at `bin/kubeclaw-coordinator.rs:425`) and held as `TurnDeps.context_window_tokens` (`turn/mod.rs:397`, set at `bin/kubeclaw-coordinator.rs:869`). Compaction triggers at `window * 3 / 4` (`context::threshold`, `:63`).
- There is no Prometheus exposition. The nearest counter precedent is a `pub static AtomicU64` (`crates/store/src/task.rs:1015`, `RESULT_CONTENT_LOADS`).

**C. Upload size.**
- The 5 MiB cap `blob::MAX_ATTACHMENT_BYTES` (`crates/coordinator/src/blob.rs:24`) is used in: the compile-time assert tying `base64(cap) + 64 KiB` to the 8 MiB hook inline ceiling `hooks::MAX_INLINE_CONTENT_BYTES` (`blob.rs:32-39`, `hooks.rs:27`); `read_capped_body` (`blob.rs:202-215`); the 413 text `attachment exceeds the {MAX_ATTACHMENT_BYTES}-byte ceiling` (`blob.rs:337`); the `Registered.limits.max_attachment_bytes` advertised to adapters (`channel/mod.rs:521`, proto `channel.proto:316`); the outbound/tool binary checks in `turn/rich.rs:399,405,428`; and the DB CHECK `size > 0 AND size <= 5242880` (`crates/store/migrations/0021_attachments.sql:23`, applied).
- Blobs are `bytea`. Upload is one buffered POST; the body is read by `read_capped_body` (`blob.rs:202`). The blob listener gates all requests (uploads, fetches, token renewals) with one semaphore of `DEFAULT_MAX_CONCURRENT_UPLOADS` = 16 (`blob.rs:129`, `concurrency_limit_layer` `:487`, `router` `:644`; no queueing, 503) and a 120 s request timeout (`DEFAULT_REQUEST_TIMEOUT`, `:119`). There is no upload quota (known risks 84, 131, 145).
- The turn fetches the bytes of every owned blob and base64-encodes them into `resolved` (`turn/mod.rs:1943-1960`), builds one descriptor per blob with `data` (`attachment_descriptors`, `:456`), then runs the hooks (`:2044-2046`). The user row is persisted only after both hook phases (`persist_user_row`, `:2107-2108`).
- Cycle 2 added handles. The handle is `kubeclaw_store::attachment_handle::handle_for(sha256)` (`crates/store/src/attachment_handle.rs:16`): `att_` plus the first 12 lowercase hex characters. `context::attachment_label` (`turn/context.rs:~543`) renders it into `[attachment att_xxx: name, mime, N bytes]`. `GET /v1/attachments/:handle` (`gateway/attachments.rs`, route at `gateway/mod.rs:1034`) serves the whole blob to a capability or tool with `uses.attachments`, counted against quota kind `attachment_fetch`, audited. `attachment_handle::resolve` (`attachment_handle.rs:92`) resolves only through `message_attachment` joined to `message` of the caller's conversation and returns the bytes in the same row.
- `read_attachment` (`turn/attachment_tools.rs:51-106`, `call_with_media` at `:69`) resolves, then stages the part through `TurnRichState`.
- `build_workspace_attachments` (`turn/workspace.rs:16`) reads `resolved.get(sha).cloned().unwrap_or_default()` (`:28`): a blob missing from `resolved` becomes a silent 0-byte file.
- The reference HTTP adapter's `/message` route has `DefaultBodyLimit::max(8 * 1024 * 1024)` (`reference/channel-http/src/main.rs:988`) and carries attachments as base64 in JSON, so it admits about 6 MiB of raw attachment at most.

**D. Hook coverage.**
- A non-blank text block "covers" audio and documents (`text_covered`, `hooks.rs:140`): a covered document is not sent natively (`native_document_indices`, `turn/mod.rs:432`), and covered audio does not fail the turn (`AudioTranscriptionUnavailable`, `turn/mod.rs:2048-2053`). Images are ALWAYS sent inline to the model on the current turn (`resolve_attachment_blocks`, `turn/context.rs`), whatever a hook returned.
- `HookRecord` (`hooks.rs:101`) carries `received: Vec<usize>` (the descriptor indices the capability was sent), `received_audio`, `content`, `meta`, `outcome`. `record.meta = outcome.meta` is set at `hooks.rs:1488`; on `on_attachment` a `kubeclaw/verdict` is ignored with a debug log (`:1489-1496`).
- `_meta` keys read today: `kubeclaw/user_message` (`USER_MESSAGE_META_KEY`, `hooks.rs:241`, only on an `isError` result) and `kubeclaw/verdict` (`VERDICT_META_KEY`, `:271`). `crates/proto/schemas/hook-result.schema.json` allows extra `_meta` keys; a drift test pins the schema's `_meta` keys against the constants (`hooks.rs:1555-1566`).

## 3. Decisions

IDs A1-A6, B1-B5, C1-C10, D1-D5 and E1 are the approved decisions of the design and keep its IDs and meaning. The IDs A7, B6, C11-C17 and D6 are added by this spec (C17 by the coordinator's ruling on the fetch-timing problem) to make an interface concrete (the exact handle string, error text, counter name, schema shape and so on); each adds no feature, and the rulings on every question the first draft raised are recorded under "Resolved open points" at the end.

### 3.1 A. Hook citations

| # | Decision | Why |
|---|---|---|
| A1 | A hook supplies a citation with an MCP `resource_link` content block in its result, the same block a tool returns. | MCP-native and identical to the tool contract authors already know; reuses `link_block` validation; also fixes today's latent bug of raw `resource_link` blocks reaching the provider. Rejected: a new `_meta["kubeclaw/consulted_links"]` array, or both. Confidence high. |
| A2 | Only `on_turn_pre` and `on_attachment`. | They inject context into the same turn before the reply. `on_turn_post` runs after the `End`; guard hooks judge, they do not retrieve. Confidence high. |
| A3 | A hook `resource_link` is shown to the model as the same text a tool link gets (`[link: <uri>]`, `[user-facing link]`, or `[unsupported content block]`). Only `resource_link` blocks are converted; every other hook block passes unchanged. | One rendering for one block type; minimal change to hook injection. Confidence medium. |
| A4 | The 20-link cap is shared with tool links, hook links first (they happen first). Still gated by the channel's `Features.consulted_links`, still dropped on a reply-guard Replaced or Withheld, audience rules as for tools. Links on an `isError` hook result are not collected. | Identical semantics to tool links; no new knobs. Confidence high. |
| A5 | Attributing injected context to its capability (a prefix) is out of scope. | It changes the prompt text of every existing hook and is not needed for citations. Confidence medium. |
| A6 | A link-only hook result counts as "something to say" (it is injected) but NOT as text coverage (audio and document coverage still needs a non-blank `text` block). Links are staged from exactly the records whose content is injected into this turn, in the same order, and discarded with them (a turn that fails before the model call delivers no links). Hook links do not survive to a later turn (injected context is never persisted). | Keeps the coverage rules unchanged and makes link lifetime equal to the injected content's. Confidence high. |
| A7 | (added) Conversion is applied to a COPY of the content that is injected. The record's own `content` (used by `text_covered`) is not rewritten. | A converted block is a `text` block; rewriting the record would let a link count as text coverage, contradicting A6. |

### 3.2 B. Output limit

| # | Decision | Why |
|---|---|---|
| B1 | The limit is the global env `KUBECLAW_MAX_OUTPUT_TOKENS`. Rejected: a per-channel-instance column and admin API (like `system_prompt`); a per-model table. | The gap is "hard-coded"; the model is already a global env; per-instance is additive later and needs a migration and an admin surface now (YAGNI). Confidence medium. |
| B2 | Integer, default 4096, minimum 256, maximum `min(128000, context_window / 4)`. Unset means the default. Invalid means the coordinator refuses to start with a message naming the variable (the `KUBECLAW_CONTEXT_WINDOW_TOKENS` convention). | Compaction triggers at `3W/4`, so output must fit in the remaining `W/4`. The minimum window is 64000, so `W/4 >= 16000 > 4096`: the unset default is always in range and no clamp is needed. Confidence medium. |
| B3 | The summary call (2048) is unchanged. | Separate concern, already bounded by the context math. Confidence high. |
| B4 | Truncation (`stop_reason == "max_tokens"`) is handled as in section 5.3: a parser-level recovery for a cut tool block, tool calls of the truncated response dropped from execution AND from the stored row, a fixed marker appended to the turn text before any reply guard sees it, and the turn ends. | Silent truncation is the real defect once the limit is configurable; an orphan `tool_use` would break the next turn's history. Confidence medium (re-specified in review round 2). |
| B5 | Only the exact `StreamEvent::End { stop_reason }` value `"max_tokens"` counts. The turn loop's providers are the Anthropic provider and the test fake only (the gateway `upstream` client is a verbatim passthrough, not a turn provider). A future provider maps its own reason to `"max_tokens"`. | No other turn provider exists. Confidence high. |
| B6 | (added) The counter is `pub static OUTPUT_LIMIT_TRUNCATIONS: AtomicU64` in `crates/coordinator/src/turn/mod.rs`, incremented once per truncated response, next to a `tracing::warn!`. The reserved exposition name, if a metrics endpoint is ever added, is `kubeclaw_turn_output_truncated_total`. | No metrics registry exists (section 2). The only counter precedent is a documented `AtomicU64` static (`store/src/task.rs:1015`). Ruled: accepted (Resolved open points 3). |

### 3.3 C. Large by-handle tier

| # | Decision | Why |
|---|---|---|
| C1 | The "large upload path" is an opt-in second tier: bytes stored as today, never inlined into hooks or the model, reachable only by handle. Rejected: raising the single cap (breaks the 8 MiB inline-hook ceiling, inflates per-turn memory); a chunked or resumable protocol with an object store (a storage subsystem: a feature, not a foundation). | Composes with cycle 2: an extraction capability fetches the bytes by `GET /v1/attachments/:handle`. Confidence medium. |
| C10 | Honest scope. This is a LARGER single-request upload (one buffered POST, 120 s timeout), NOT a chunked or resumable protocol; INSTALL says so, and that ingress and proxy body limits are the operator's. An audit task covers every reader of the blob table for a 5 MiB assumption (section 6.7), with a test per reader that changes. The compile-time assert stays tied to the 5 MiB INLINE cap, not the new maximum. | Only the turn path was covered by the first design. Confidence medium. |
| C2 | `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES`: default 5 MiB (5242880, which means the tier is disabled), hard maximum 64 MiB (67108864). Invalid or above the maximum: the coordinator refuses to start. | Uploads are unmetered today (risk 84); bytea and memory scale with the size; opt-in keeps current deployments unchanged. Confidence medium. |
| C3 | New migration 0059 replaces the blob size CHECK with `size > 0 AND size <= 67108864`; the code enforces the configured limit. | Never edit an applied migration; the DB enforces the hard maximum. Confidence high. |
| C4 | An upload that grows past 5 MiB takes one of 2 dedicated "large" permits (no queueing: 503 when busy, like today's pool) in addition to the global 16-permit gate. The body is still read with the capped reader (memory bounded by the permits); same 120 s timeout. | Bounds memory to 16 x 5 MiB + 2 x 64 MiB without a storage rewrite. Confidence medium. |
| C5 | Which hooks see large items: opt-in per hook. `hook_config` member `by_handle: true` on a `kubeclaw.on_attachment` hook, validated at admin PUT like `include_result` and allowed only on `on_attachment`. Opted-in hooks receive large items with `data` ABSENT and a `handle` field; non-opted hooks never see large items. The args schema: `data` is no longer required, `handle` is added, exactly one of the two is present. | A capability written against today's contract never receives a data-less item. Confidence medium. |
| C6 | The model gets only the persisted label for a large item (`[attachment att_..: name, mime, n bytes]`, as today). `read_attachment` refuses it with the new reason `attachment_too_large_to_read`. | Model media must stay within the inline budgets. Confidence high. |
| C7 | A large item nobody handled is refused at BOTH layers. (1) At upload, a body over 5 MiB is refused 413 unless the tier is enabled AND at least one registered capability declares a `kubeclaw.on_attachment` hook whose `hook_config` has `by_handle: true` (a global check: the blob server knows only the channel instance, not the principal). (2) At turn time, a large item that no hook which received it covered (non-blank text) or consumed (D1) fails typed `AttachmentTooLargeUnhandled` with the fixed user message `This file is too large to process here.` | (1) avoids storing up to 64 MiB of unmetered bytes nobody can process; (2) is still needed because grants, mime filters and the per-principal ceiling are only known at turn time. Confidence medium (round 2). |
| C8 | Gateway fetch of a large blob is the whole body as today (at most 64 MiB), counted by the existing `attachment_fetch` quota and the gateway permit. | Range support is YAGNI until a consumer needs it. Confidence medium. |
| C9 | No upload quota now. The documented risk stays; INSTALL warns that enabling the tier raises storage exposure. | A separate known risk (84); this cycle keeps the tier opt-in instead. Confidence medium. |
| C11 | (added) The `handle` string in the hook args is `kubeclaw_store::attachment_handle::handle_for(&blob.sha256)` (`crates/store/src/attachment_handle.rs:16`): `att_` plus the first 12 lowercase hex characters of the blob's sha256, e.g. `att_0123456789ab`. It is byte-for-byte the string in the `[attachment att_...: ...]` label (rendered by `turn::context::attachment_label`) and the string `GET /v1/attachments/:handle` takes. | One function renders every handle (cycle 2 rule A1). A second formatter would drift. |
| C12 | (added) The admin PUT error for `by_handle` on any hook other than `on_attachment` is `hook_config by_handle is only allowed on kubeclaw.on_attachment, not {hook}` where `{hook}` is `HookKind::dotted()` of the offending key (for example `kubeclaw.on_turn_pre`). | The exact shape of the `include_result` error in `hook_config_errors` (`crates/coordinator/src/admin/validation.rs`, the `include_result` rule). |
| C13 | (added) Large means `blob.size > blob::MAX_ATTACHMENT_BYTES` (5 MiB). When the tier is off nothing can exceed that, so no code path changes for a deployment that leaves the variable unset. | One definition, derived from the inline cap that the compile-time assert protects. |
| C14 | (added) A large item reaches a hook only if the hook is opted in AND the hook's `mime` filter accepts the item's MIME (`attachment_selected`). A small item reaches an opted-in hook as today, with `data` and no `handle`. | The opt-in changes how a large item travels, nothing else. |
| C15 | (added) The large permit is taken when the running body size first exceeds 5 MiB, not before. At that moment the C7 layer 1 check also runs. Both fail the request before more bytes are buffered. | The blob server cannot trust a `Content-Length` (chunked bodies have none); the crossing point is the first moment it knows. |
| C16 | (added) A large item cannot be placed in a tool workspace. `build_workspace_attachments` returns `Err("a large attachment cannot be placed in the tool workspace; fetch it by handle")` for it (the all-or-nothing rule of that function). | The function silently turns a missing `resolved` entry into a 0-byte file (section 2). |
| C17 | (added, ruling) **In-flight handles.** `on_attachment` runs before the user row is persisted (`turn/mod.rs:2045` versus `:2107-2108`), so `resolve` cannot find the current message's attachments during the hook call. Persist is NOT reordered (a refused message must stay out of history, spec 7.2). Instead, before `run_attachment_hooks` the turn registers its current inbound attachments in an in-memory per-turn registry on the coordinator, `turn_id -> {conversation, [(channel_instance_id, sha256)]}`, following the in-memory `live_turns` precedent (`gateway/mod.rs:392`, liveness check at `:695`) and the documented single-replica assumption for in-memory turn state (`docs/INSTALL.md:2336`, "Run exactly one coordinator replica"; the `turn/live.rs` header, risk 111, "in-memory by design"). The entry is removed by an RAII guard when the turn ends, on success or failure; once persisted, the bound row serves the attachment anyway. At `GET /v1/attachments/:handle`, when `attachment_handle::resolve` returns `NotFound`, the gateway checks the registry for the token's `turn_id` (already live-checked by `admit_session`) AND the token's conversation; a unique 12-hex prefix match among that turn's pending shas serves the blob bytes from the blob table by `(channel_instance_id, sha256)`; two matches are `Ambiguous`, exactly like `resolve`. Every other gateway step is unchanged: `uses.attachments`, quota, the audit allow row before the bytes, deny rows. It applies to inline and large items alike. No migration. | Lets an `on_attachment` hook fetch any item of the current message by handle during its call, without changing what reaches history. Rejected: binding earlier (breaks the refused-message rule); fetching only after the turn (forces every extractor into a background protocol). |

### 3.4 D. Consume flag

| # | Decision | Why |
|---|---|---|
| D1 | The flag is `_meta["kubeclaw/consumed"]: true` on an `on_attachment` result, covering every item that capability received. Rejected: a per-index array; a content-level marker. | Matches the existing "one hook's text covers every document it received" rule; per-index can be added later. Confidence medium. |
| D2 | A consume flag is honoured ONLY on a record whose outcome is `Ok` (its result is not `isError`; an error result already fails the turn and its `_meta` is ignored). It covers ONLY the indices that capability actually RECEIVED (the same `received` set text coverage uses), so a non-opted hook can never consume a large item it never saw. Consumed items are not sent natively (images: not inlined; documents: not native) and count as covered (the uncovered-audio and uncovered-document failures and C7 do not fire for them). The hook's text, if any, is still injected. The persisted label stays, so the model can still `read_attachment` an inline-size consumed item later; the guide says so explicitly. A hook that received several items consumes all of them: the same known limitation as "one hook's text covers every document it received" (cited in the guide). | "I handled this" means exactly that, for exactly what the hook saw. Confidence medium (round 2). |
| D3 | The flag does not require text. | A capability may handle a file without describing it (for example, store it). Confidence medium. |
| D4 | No new audit row. A debug log and, where available, the turn record name the consuming capability. | `on_attachment` hooks are already fail-closed, operator-registered and able to return misleading text; consumption adds no new power worth an audit row. Confidence medium. Ruled: debug log only (Resolved open points 7). |
| D5 | A non-boolean value is ignored with a warn log; only the exact JSON `true` counts. | Same strictness as `include_result`. Confidence high. |
| D6 | (added) The key is the constant `CONSUMED_META_KEY = "kubeclaw/consumed"` in `turn/hooks.rs`, pinned against the schema by a drift test like `USER_MESSAGE_META_KEY`. | The existing pattern (`hooks.rs:1555-1566`). |

### 3.5 E. Chore

| # | Decision | Why |
|---|---|---|
| E1 | Remove the `mut` at `crates/policy/tests/ceiling.rs:1009` (`let mut check = |ch: &'static str, res: &'static str| {`). | Chore. Confidence high. |

## 4. Item A: hook citations

### 4.1 Interface

No manifest, schema or wire change. A hook result is an MCP result; `resource_link` is already a legal block type in `hook-result.schema.json` (`type` is any string).

```json
{"content": [
  {"type": "text", "text": "Policy HR-12 applies."},
  {"type": "resource_link", "uri": "https://wiki.example.com/hr-12", "title": "HR-12 leave policy"}
]}
```

The block is validated exactly as a tool's: `uri` must pass `valid_link_uri` (http or https, at most 2048 bytes, no whitespace or control or format characters, no userinfo); `title` (else `name`) is cleaned by `link_title` to at most 200 characters; `annotations.audience` follows the tool rules (`link_audience`, `rich.rs:335-343`, test `rich.rs:1526`: an absent or malformed audience, or one that includes `"user"`, is delivered to the user and shown to the model as the link text, because `resource_link` is the audience exception; `[]` and `["assistant"]` are NOT delivered to the user and the model sees the link text; `["user"]` exactly: the model sees `[user-facing link]`). This is the same rule as the tests in 4.5.

### 4.2 Behaviour

1. For `on_turn_pre` and `on_attachment` records, the injection path builds the content that is spliced into the prompt from a copy of each injected record's `content`. Each `resource_link` block in that copy is passed through the same code as `link_block` (`rich.rs:651`) and replaced by one `text` block holding what `link_block` returns. A link whose audience includes the user, whose record is `Ok`, and whose uri is valid is staged as a `ConsultedLink { uri, title }`. Every other block (text, image, anything) passes unchanged.
2. `injected_content` is called at `turn/mod.rs:2046` (`on_attachment`) and `:2096` (`on_turn_pre`). Staged links are kept in a local list in the same order as the injected content (all `on_attachment` records first, in record order, then `on_turn_pre` records). Records skipped by `injected_content` (not `Ok`, or nothing to say) stage nothing.
3. When `turn_rich` is created (`turn/mod.rs:2164`), the staged links are added first through the same `add_link` (dedupe and the 20-link cap), before any tool link. The cap is shared; hook links win it.
4. Coverage is unchanged (A6, A7): the record's raw `content` is what `text_covered`, `audio_covered` and `document_covered` read. A converted link never makes a record "covered".
5. A turn that fails after the hooks ran and before the model call (a guard deny, `AudioTranscriptionUnavailable`, and so on) drops the staged list with the local variables. A staged link never reaches a later turn.
6. Gating and guards are unchanged because the links live in `TurnRichState`: the sink drops links for a channel that did not declare `Features.consulted_links`, and a reply guard Replaced or Withheld drops them with the staged attachments.
7. The `isError` rule falls out of the injection filter (`r.outcome == HookOutcome::Ok`, `hooks.rs:123`): an `isError` hook record is not injected, so none of its links are collected.

### 4.3 Error handling

An invalid uri is replaced by `[unsupported content block]` (the tool text) and logged at debug with no uri; no error, no turn failure. A malformed block (no `uri`, `uri` not a string) is the same. Nothing about a hook link can fail a turn.

### 4.4 Docs

- `docs/capability-author-guide.md` section 5e ("Returning content"): the sentence at line 651, "Annotations on **hook** results are ignored.", becomes: annotations on hook results are ignored except on a `resource_link` block returned by `kubeclaw.on_turn_pre` or `kubeclaw.on_attachment`, which is validated like a tool link, shown to the model as `[link: <uri>]` and delivered to the channel as a consulted link (shared 20-link cap, hook links first).
- Section 5n ("Writing an attachment hook"), "Retrieval before the model" paragraph: add that retrieved sources can be cited by returning `resource_link` blocks beside the text, and that the links are untrusted (the channel renders them as "links the tools consulted", not citations).
- `docs/capability-server-guide.md` hooks section, "Injected content" bullet (line 116): the same exception.
- `docs/channel-adapter-guide.md` section 6 ("Consulted links"): unchanged in meaning. Add one sentence that links may come from hooks as well as tools; the "not citations" wording stays.
- `CHANGELOG.md` under `[0.1.0]`; `docs/PROJECT-STATE.md` row.

### 4.5 Tests

- **Unit** (`turn/hooks.rs`, `turn/rich.rs`):
  - a valid link becomes `[link: <uri>]` and is staged with its cleaned title;
  - an invalid uri (ftp, userinfo, whitespace, over 2048 bytes, missing) becomes `[unsupported content block]` and stages nothing;
  - audience `["user"]` shows `[user-facing link]` and stages; `["assistant"]` shows the link text and does not stage;
  - a hook result of text plus link keeps the text block untouched and in order;
  - a link-only result is injected (converted) and is NOT `text_covered`, `audio_covered` or `document_covered`;
  - an `isError` record injects nothing and stages nothing;
  - 25 links across two records stage 20, first record first; duplicates collapse;
  - non-link blocks (an `image` block with an `annotations` key) pass unchanged.
- **Integration** (`crates/coordinator/tests/hook_extensions_turn.rs`, `capability_hooks.rs`, real Postgres, `FakeLlm`):
  - a turn with an `on_turn_pre` link reaches `OutboundEnd.consulted_links` and the model request carries `[link: ...]`, not a raw `resource_link` block (assert on `FakeLlm::requests()`);
  - an `on_attachment` link does the same, and its text-less result does not cover an audio attachment (the turn still fails `AudioTranscriptionUnavailable`);
  - the channel without `Features.consulted_links` receives none;
  - a reply guard `replace` drops them;
  - a hook link plus a tool link share the cap, hook first;
  - a turn denied by an `on_turn_pre` guard after `on_attachment` returned a link delivers no links;
  - a second turn does not see the first turn's hook link in history.
- **E2E** (`e2e/tests/small_interface_items.rs`, calls `ensure_control_plane()`): `capability-echo` gains a trigger that makes `on_turn_pre` return a `resource_link` (the vehicle only); the HTTP channel's end frame shows the link; the mock LLM request contains `[link:`. Docs gate `e2e/tests/docs_small_interface_items.rs` (cluster-free) asserts the new sentences.

## 5. Item B: configurable output limit and truncation handling

### 5.1 Interface

| Name | Value |
|---|---|
| env var | `KUBECLAW_MAX_OUTPUT_TOKENS` |
| default (unset) | 4096 |
| minimum | 256 |
| maximum | `min(128000, context_window_tokens / 4)` (integer division) |
| function | `pub fn parse_max_output_tokens(raw: Option<&str>, context_window: u32) -> anyhow::Result<u32>` in `turn/context.rs`, next to `parse_context_window` |
| field | `TurnDeps.max_output_tokens: u32`, set in `bin/kubeclaw-coordinator.rs` next to `context_window_tokens` (`:869`), read at `turn/mod.rs:2195` in place of `4096` |
| marker | `pub const OUTPUT_LIMIT_MARKER: &str = "\n\n[reply cut off: output limit reached]"` in `turn/mod.rs` |
| counter | `pub static OUTPUT_LIMIT_TRUNCATIONS: AtomicU64` in `turn/mod.rs` (B6) |

Error texts (in the style of `parse_context_window`, `turn/context.rs:49-57`; the coordinator stops at startup, parsed right after the window and before any DB or network work, `bin/kubeclaw-coordinator.rs:425`):

- `KUBECLAW_MAX_OUTPUT_TOKENS={raw:?} is not a number: {e}`
- `KUBECLAW_MAX_OUTPUT_TOKENS={n} is below the minimum of 256`
- `KUBECLAW_MAX_OUTPUT_TOKENS={n} is above the maximum of {max} (the smaller of 128000 and a quarter of KUBECLAW_CONTEXT_WINDOW_TOKENS={w})`

The raw string is trimmed before parsing, as the window is. Negative, fractional, empty and non-ASCII-digit values fail the `u32` parse. `TurnDeps` is built in three other places plus the binary (`identity_link.rs:598`, `channel/mod.rs:2833`, `turn/mod.rs:3645`, and the binary at `:869`); each sets `max_output_tokens: 4096`.

### 5.2 Behaviour: the limit

`CompletionRequest.max_tokens` is `deps.max_output_tokens` for every turn model call. The summary call (`turn/mod.rs:1688`) and gateway callers are unchanged (B3). The value is not stored or exposed on the wire.

### 5.3 Behaviour: truncation (B4 detail)

**Parser** (`llm/anthropic.rs`). Today an invalid tool JSON at `content_block_stop` is a hard stream error (`:375-394`). New: `DecodeState` gains `pending_tool_error: Option<anyhow::Error>` beside `tool_blocks` (`decode_sse_event` is per-event, so the pending state lives in `decode_sse_events`' state). At `content_block_stop`, an invalid JSON no longer returns the error; it is stored as pending and no `ToolCall` is emitted for that block. The pending error is then resolved by what follows:
- a `message_delta` whose `stop_reason` is exactly `"max_tokens"`: the pending error is dropped (the block is discarded, no `ToolCall`) and `End { stop_reason: "max_tokens" }` is emitted as usual;
- a `message_delta` with any other `stop_reason`, any other later event that is not a `message_delta`, or the end of the stream with no `message_delta`: the pending error is returned exactly as today (the same message text). `sse_to_events` flushes it at end of stream.

A cut block whose JSON happens to parse (for example `{}` or a prefix that is valid JSON) is indistinguishable from a whole one at the parser; the turn loop drops it anyway (below).

**Turn loop** (`turn/mod.rs`, the stream loop at `:2209-2240`). The loop records the stop reason of this response (`StreamEvent::End { stop_reason }`). When it is `"max_tokens"`, after the stream is drained:

1. every `ToolCall` collected from THIS response (complete or not) is dropped: `tool_calls` is cleared BEFORE `assistant_blocks` is built (`:2250-2290`), so the stored assistant row and the in-memory tail carry no `tool_use` block from it, and the existing `tool_calls.is_empty()` branch is taken (a covered turn goes to `finish_covered_turn`, an uncovered one to `finish_turn`). The history therefore never has an orphan `tool_use`;
2. `OUTPUT_LIMIT_MARKER` is appended to `turn_text` BEFORE `final_text.push_str(&turn_text)` (`:2239`), so `turn_text`, `final_text`, the stored row and any reply-guard input all carry it;
3. the turn ends after this response, whichever loop iteration it was (an earlier iteration that wanted tools ends the turn here; tool calls it had already executed in earlier iterations stay executed and their rows stay);
4. `tracing::warn!` (turn id, the configured limit) and `OUTPUT_LIMIT_TRUNCATIONS.fetch_add(1, Relaxed)`.

**Delivery.** An uncovered turn streams the marker as one more `send_chunk` after the stream loop (the model text was streamed as it arrived). A covered turn (a reply guard holds the text): nothing streams; the guard judges the text WITH the marker; Pass delivers it, Replaced and Withheld follow the guard exactly as today, so the marker disappears with the original text.

The marker is stored in history and replayed to later turns' model calls. This is accepted and documented: it tells the model its last reply was cut.

An empty text response cut at the limit (only a tool block, or nothing) yields the reply `\n\n[reply cut off: output limit reached]`, leading blank lines included (the marker is appended verbatim).

### 5.4 Error handling

An invalid value fails startup (above). A truncation is not an error: the turn completes (`on_turn_post` outcome `completed`). A malformed tool block under any other stop reason is the existing stream error (unchanged text). A stream that breaks mid-response is unchanged.

### 5.5 Docs

- `docs/INSTALL.md`, the coordinator env table (the `KUBECLAW_CONTEXT_WINDOW_TOKENS` row is at line 1962): a new row `KUBECLAW_MAX_OUTPUT_TOKENS`, default `4096`, "Output limit per model call on a turn; minimum 256, maximum the smaller of 128000 and a quarter of the context window; the summary call and the gateway caps are separate".
- `INSTALL.md`, a short paragraph after the table or in the turn-control section: a reply cut at the limit ends with `[reply cut off: output limit reached]`, cut tool calls are not run, the marker is stored in history, and a larger limit leaves less room before compaction (it must fit in the `W/4` left after the `3W/4` trigger).
- `docs/capability-author-guide.md` section 5n-2 (reply hooks): a reply guard sees the marker in `reply` for a cut reply.
- `docs/channel-adapter-guide.md`: one sentence that the reply text may end with the marker.
- `docs/PROJECT-STATE.md` row; `CHANGELOG.md` under `[0.1.0]` including the behaviour change (previously silent).

### 5.6 Tests

- **Unit**: `parse_max_output_tokens` (None gives 4096; 256 ok; 255 error; 4096 ok; 128000 ok at window 600000; 128001 error; at window 64000 max 16000 ok and 16001 error; at window 200000 max 50000; `"abc"`, `""`, `"-1"`, `"4096.5"`, `" 4096 "` (trimmed, ok); each error text names the variable). Parser: three cases pinned (invalid JSON then `max_tokens` gives no `ToolCall` and `End { "max_tokens" }`; invalid JSON then `end_turn` returns the error with the original text; invalid JSON then end of stream returns the error). Turn-loop helper that decides truncation from the stop reason: only `"max_tokens"`, not `"max_tokens "` or `"MAX_TOKENS"`.
- **Integration** (`crates/coordinator/tests/turn_loop.rs`, real Postgres, `FakeLlm`): the request's `max_tokens` equals the configured limit (`FakeLlm::requests()`). A response with text then `End { "max_tokens" }`: the reply, the stored assistant row and the chunk stream all end with the marker. A response with text, a complete `ToolCall` and `End { "max_tokens" }`: the tool is not executed (no job row, no capability call), the stored assistant row has a text block and NO `tool_use`, the history has no orphan `tool_use`, the turn ends, and the next turn's request is valid. The same on the second iteration of a tool loop. Covered turn (a reply hook): the hook's `reply` argument ends with the marker; a `replace` verdict replaces text and marker; a `deny` shows the denial text. The counter incremented by one.
- **E2E** (`e2e/tests/small_interface_items.rs`): the deployed env value reaches the mock LLM request (`reference/fake-llm` `/debug/calls`, extended to record `max_tokens` if it does not already); `reference/fake-llm` gains a directive that replies with `stop_reason: "max_tokens"` (today `stop_reason()` returns only `end_turn` or `tool_use`, `reference/fake-llm/src/lib.rs:734`), and the HTTP channel reply ends with the marker. A coordinator started with `KUBECLAW_MAX_OUTPUT_TOKENS=255` does not become ready and its log names the variable (cluster-free startup check where the harness allows it, else the unit test stands alone).

## 6. Item C: opt-in large by-handle attachments

### 6.1 Configuration and migration

`KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES`: base-10 integer bytes. Unset: 5242880 (5 MiB, the tier is disabled). Valid range 5242880 to 67108864 inclusive. Below 5242880, above 67108864, or not a number: the coordinator refuses to start with a message naming the variable, parsed with the other startup config before any DB work:

- `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES={raw:?} is not a number: {e}`
- `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES={n} is below the minimum of 5242880 (the inline attachment cap; leave it unset to keep the large tier off)`
- `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES={n} is above the maximum of 67108864`

`pub fn parse_large_attachment_max_bytes(raw: Option<&str>) -> anyhow::Result<usize>` in `blob.rs`. `BlobState` gains `large_max_bytes: usize` and `large_uploads: Arc<Semaphore>` (2 permits), with a test-only `with_large_attachment_max_bytes` builder in the style of `with_max_concurrent_uploads`.

**Migration `crates/store/migrations/0059_blob_size_large.sql`:**

```sql
-- docs/specs/2026-10-29-v2-small-interface-items.md C3: the blob size CHECK of 0021 (5 MiB) becomes the hard maximum of the
-- opt-in large attachment tier (64 MiB). The coordinator enforces the configured limit; the database enforces the hard one.
-- Column constraint auto-named blob_size_check by 0021; blob_bytes_check (size = octet_length(bytes)) is untouched.
ALTER TABLE blob DROP CONSTRAINT blob_size_check;
ALTER TABLE blob ADD CONSTRAINT blob_size_check CHECK (size > 0 AND size <= 67108864);
```

No data change, no table rewrite beyond the constraint validation (`ADD CONSTRAINT ... CHECK` scans the table once). Rollback: an older coordinator refuses uploads above 5 MiB at the application layer; rows above 5 MiB stay valid in the database and are still served by the adapter fetch. Update the migration list and count assertions (`crates/store/tests/migrations.rs` and any e2e test that asserts the migration count; grep `0058`).

### 6.2 Upload behaviour (`blob.rs`)

`read_capped_body` becomes `read_capped_body(body, state)`. It reads as today up to `MAX_ATTACHMENT_BYTES`. When the running size would first exceed it (C15):

1. If `large_max_bytes == MAX_ATTACHMENT_BYTES` (tier off): return `TooLarge`; the 413 text names `MAX_ATTACHMENT_BYTES` as today.
2. C7 layer 1: query whether any `capability_manifest` row declares `kubeclaw.on_attachment` (either spelling) with `hook_config -> <spelling> ->> 'by_handle'` equal to `true` (same query shape as the `include_result` test in `store/src/task_event_outbox.rs`; a store helper `any_by_handle_attachment_hook(pool) -> bool`). None: return `TooLarge`; the 413 text names `MAX_ATTACHMENT_BYTES` (the effective ceiling for this deployment is 5 MiB until such a capability is registered). A log line at warn names the reason (`no by_handle hook registered`), never the capability.
3. `large_uploads.try_acquire_owned()`. None free: respond `503` with the text `too many concurrent large uploads`. The permit is held until the body is fully read and stored.
4. Continue reading to `large_max_bytes`. Beyond: `413` with `attachment exceeds the {large_max_bytes}-byte ceiling`.

The existing 16-permit gate (`concurrency_limit_layer`) still applies to every request; large permits are in addition. The request timeout (120 s) is unchanged: 64 MiB needs about 4.3 Mbit/s sustained. After the body is read the flow is unchanged (`insert_blob`, sweep, `201 {uri, mime, size, sha256}`).

The 413/415/401/408/500/503 contract for sizes up to 5 MiB is byte-identical to today. If the layer 1 query itself fails, the response is `500 storing attachment failed` (the existing store-error text) after a `tracing::error!`: a failed check must never accept the upload.

### 6.3 Turn behaviour (`turn/mod.rs`, `turn/hooks.rs`)

1. **No inline resolution.** The loop at `turn/mod.rs:1943-1960` skips every owned blob with `size > MAX_ATTACHMENT_BYTES`: its bytes are not fetched and it has no entry in `resolved`. It is still in `owned_blobs` and still persisted (`persist_user_row`, `attachment_block`), so the label and the handle exist on later turns.
2. **Descriptors.** `attachment_descriptors` (`:456`) builds, for a large blob, a block without `data` and with `handle`:
   `{type, handle, mimeType, index, sha256, size, name?}`, where `handle = handle_for(&b.sha256)` (C11). `AttachmentDescriptor` gains `large: bool`. Small blobs keep `data` and have no `handle`.
3. **Selection** (`run_phase`, `hooks.rs:1250-1268`). A row's selected set is the descriptors for which `attachment_selected(filter, mime)` holds AND (`!large` OR the row's `hook_config` has `by_handle == true`). A non-opted row never sees a large item; a row whose only selected items are none is not called. `received` and `received_audio` are computed from the selected set as today, so large indices are in `received` only for opted-in rows.
4. **Coverage and consumption.** After the hooks, for each large owned blob `i`: it is handled iff some `Ok` record with `i` in `received` returned a non-blank text block OR consumed (`consumed_by`, section 7). The check runs after the audio check (`:2048-2052`) and before `native_document_indices`. If any large item is not handled: the turn fails with the typed error `AttachmentTooLargeUnhandled` before the user row is persisted (so a refused message never reaches the history), with the fixed user text `This file is too large to process here.` A large document is never in the native set (`native_document_indices` skips large blobs), a large image is never inlined (it is not in `resolved`), a large audio needs the transcript like any audio (the audio rule fires first).
5. **Wire text.** `wire_error_text` (`turn/mod.rs:~2495-2540`) maps `AttachmentTooLargeUnhandled` to its display text, in the style of `DocumentTooLargeForModel`: static, free of user content, no filename or size.
6. **Model view.** The model sees `[attachment att_xxx: name, mime, N bytes]` only (C6). `read_attachment` checks the blob size BEFORE staging: for `size > MAX_ATTACHMENT_BYTES` it bails with the text `attachment_too_large_to_read` (a new `pub const TOO_LARGE_TO_READ_TEXT` beside `TOO_LARGE_TEXT`, `attachment_tools.rs:13`). It must not load a 64 MiB row to refuse it: `attachment_handle::resolve` returns the bytes in the same row (`attachment_handle.rs:92-128`), so the plan adds a size-first path (a `resolve_summary`, or a size gate in the query). Ruled: accepted (Resolved open points 6).
7. **Workspace.** `build_workspace_attachments` returns the C16 error for a large item.
8. **Hook delegation.** The hook call carries the delegation header when the capability's manifest declares `uses` (existing rule, server guide hooks section). A by_handle hook that fetches must declare `uses.attachments`. It can fetch during the call (6.4, C17).

### 6.4 In-flight handles (C17)

**Problem.** `on_attachment` runs BEFORE the user row is persisted (`turn/mod.rs:2045` versus `:2107-2108`), and `attachment_handle::resolve` finds a handle only through `message_attachment` joined to `message` of the delegation's conversation. Without more, a fetch of the item the hook was just handed answers `404 attachment_not_found`. Persist is not reordered, because a message refused by a closed hook, the audio check or a guard must never reach the history (spec 7.2).

**Registry.** A new in-memory `PendingAttachments` next to `LiveTurns` (`crates/coordinator/src/turn/live.rs`), one `Arc` shared by `TurnDeps` and `GatewayState` (as `live_turns` is, `gateway/mod.rs:392`). Single-replica and in-memory like `LiveTurns` (`docs/INSTALL.md:2336`; `turn/live.rs` header, risk 111); lost on restart (a restart ends the turn anyway). The mutex mirrors `LiveTurns`: `lock()` uses `unwrap_or_else(|e| e.into_inner())` (`live.rs:40`), so a panic while holding it does not take the gateway down. The new `Arc<PendingAttachments>` is added to every `TurnDeps` literal (`identity_link.rs:598`, `channel/mod.rs:2833`, `turn/mod.rs:3645`, the binary at `bin/kubeclaw-coordinator.rs:~869`) and to the `GatewayState` constructors (`gateway/mod.rs:~417`). API:
- `register(turn_id, conversation, items: Vec<PendingItem>)` where `PendingItem { channel_instance_id: String, sha256: String, mime: String, size: i64, name: Option<String> }` (the name is the sanitised inbound name from `inbound_names`; mime and size are the stored blob row's) ` -> PendingGuard` (RAII; `Drop` removes the entry; a duplicate `turn_id` replaces nothing and returns an error the turn treats like a duplicate `live_turns` registration);
- `lookup(turn_id, conversation, handle) -> Result<(String, String), ResolveError>`: validates the shape with `parse_handle`, compares `left(sha256, 12)` over the DISTINCT pending shas of that turn, zero matches `NotFound`, two or more different shas `Ambiguous`, one yields that `PendingItem`.

**Turn.** Right after the owned blobs are resolved (`turn/mod.rs:~1943`) and before `run_attachment_hooks` (`:2045`), the turn registers every owned blob (inline and large); it skips registration when `owned_blobs` is empty, so a turn with no attachments (including every task-result turn) registers nothing and keeps the guard in a local that lives to the end of `run_turn_body`; it is dropped on every exit (success, `Err`, cancel, deadline, and a panic unwinding the turn task), exactly as the `_live` guard is (`turn/mod.rs:~2626`). The registry spans BOTH hook phases and lasts until the turn ends, so an `on_turn_pre` hook (which also runs before persist) may fetch during its phase; this is allowed and tested.

**Gateway** (`gateway/attachments.rs`, `run`). The pipeline is unchanged up to the handler. In the handler, when `resolve` returns `NotFound`, and the token is turn-mode, the gateway calls `pending.lookup(claims.turn_id, <the token's conversation id>, handle)`. A unique match loads the bytes with the existing `fetch_blob_bytes` by `(channel_instance_id, sha256)`, writes the allow audit row before returning the bytes (reason `message_id=pending` in place of the sending message id, which does not exist yet), and serves the response described below. `Ambiguous` is `409 ambiguous_handle`; no match is the `404 attachment_not_found` of today. A task-mode token never uses the registry. Another turn's token (a different `turn_id`), even in the same conversation, finds nothing: the registry is keyed by turn.

**Response of the pending path.** A bound fetch (`success(row)`, `gateway/attachments.rs:~124`) sets: status 200; `Content-Type` (the stored mime, else `application/octet-stream`); `Content-Length` (the byte length); `Cache-Control: no-store`; `X-Content-Type-Options: nosniff`; and `X-Kubeclaw-Attachment-Name` (RFC 5987, only when a sanitised name exists). The row also carries message-derived fields, `message_id` (used only in the audit reason) and `sent_at` (not returned over HTTP). The pending path sets ALL the same headers, from the registry entry (`mime`, `size` and `name` come from `PendingItem`; `Content-Length` is the loaded length), and OMITS the message-derived fields: no `message_id`, no `sent_at`, because the message does not exist yet; the audit reason is `message_id=pending`. A capability must not depend on message-derived data during the hook call (the author guide says so).

**Collision edge.** If the 12-hex prefix matches one BOUND sha of the conversation and a different pending sha of the turn, `resolve` returns the bound result and the pending entry is never consulted: the bound result wins. At 48 bits the odds are negligible; accepted and documented, not handled.

**Scope.** Inline and large items alike. After the turn ends the guard is gone; the bound row serves the handle as before.

**Hazards.** The pending entry authorises exactly what the turn's own inbound already owned (`fetch_owned_blob` checked ownership by channel instance), so no new authority is created; the token's turn must be live (`admit_session`) and the conversation must match. See Review focus 19.

### 6.5 Interface: args schema and manifest

**`crates/proto/schemas/hook-on-attachment-args.schema.json`.** In `properties.attachments.items`:
- `required` becomes `["type", "mimeType", "index", "sha256", "size"]` (`data` removed);
- `properties` gains `"handle": { "type": "string", "pattern": "^att_[0-9a-f]{12}$" }`;
- a sibling `"oneOf": [ { "required": ["data"] }, { "required": ["handle"] } ]` on the item (an item with both or neither fails, which is "exactly one present");
- the schema `description` gains: a block carries `data` (inline items) or `handle` (large items, only for a hook that opted in with `hook_config.by_handle`), never both; `additionalProperties: false` stays at both levels (the item schema lists `handle`, so it stays closed).

The existing `allOf` mime/type rules are unchanged.

**`crates/proto/schemas/hook-result.schema.json`.** `properties._meta.properties` gains `"kubeclaw/consumed": { "type": "boolean" }`; the schema `description` gains a sentence naming it ("`_meta["kubeclaw/consumed"]: true` (on_attachment only): the capability handled every attachment it was sent"). Extra `_meta` keys remain allowed.

**`crates/proto/schemas/manifest-capability.schema.json`.** `hook_config` member properties (lines 34-40) gain `"by_handle": { "type": "boolean", "description": "on_attachment only: also send attachments above 5 MiB, as a handle without data, so the capability fetches them from GET /v1/attachments/:handle. Checked at PUT by hook_config_errors." }`.

**Store.** `HookConfig` (`crates/store/src/hook_config.rs:~38`) gains `by_handle: Option<bool>` (serde skip when none; `deny_unknown_fields` stays). `hook_config_from_db` reads `"by_handle"` leniently: a non-boolean reads as off with a warning (disclosure fails closed), like `include_result`. `pub fn by_handle_for(config, kind) -> bool` is true only for `HookKind::OnAttachment` with an exact `true`. `HookRow` gains `hook_by_handle(kind)` beside `hook_mime_filter` (used by `run_phase`).

**Admin validation** (`crates/coordinator/src/admin/validation.rs`, `hook_config_errors`, beside the `include_result` rule): if `c.by_handle.is_some() && kind != HookKind::OnAttachment`, push (C12)

`hook_config by_handle is only allowed on kubeclaw.on_attachment, not {hook}`

The doc comment of `hook_config_errors` lists `by_handle` beside `mime`. A non-boolean in a PUT body is rejected by the schema/serde. Widening `by_handle` from off to on in a later PUT is logged like the other disclosure flags: `widened_by_handle(old, new)` beside `widened_include_result` (`validation.rs:262`), log line `admin registry hook by_handle widened`.

### 6.6 Error handling

| Where | Condition | Result |
|---|---|---|
| startup | invalid `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` | refuse to start, message names the variable |
| upload | tier off, body over 5 MiB | `413 attachment exceeds the 5242880-byte ceiling` |
| upload | tier on, no `by_handle` hook registered | same `413` (log reason) |
| upload | tier on, 2 large uploads running | `503 too many concurrent large uploads` |
| upload | body over the configured ceiling | `413 attachment exceeds the {n}-byte ceiling` |
| upload | layer 1 query fails | `500 storing attachment failed`, nothing stored |
| admin PUT | `by_handle` on another hook | 400 with the C12 text |
| turn | large item not handled | typed `AttachmentTooLargeUnhandled`, user text `This file is too large to process here.`, nothing persisted |
| model | `read_attachment` of a large blob | tool error text `attachment_too_large_to_read` |
| workspace | large item present | `Err` (C16), model-relayable text |
| gateway | fetch of a large blob | as cycle 2: whole body, quota, audit; during the owning turn's `on_attachment` call it is served from the in-flight registry (C17) |

### 6.7 Audit task (C10): every reader of the blob table

The plan opens with a task that checks each reader for a 5 MiB assumption and records the result in the plan, with a test for each reader that changes. Readers: history replay and context resolution (`turn/context.rs` `resolve_attachment_blocks`, the `resolved` loop); the channel adapter `GET /v1/blobs/:sha256` (`blob.rs:395`, serves the whole row; no limit assumed); conversation export and erase; `read_attachment` (6.3); the gateway fetch (`gateway/attachments.rs`, C8); `build_workspace_attachments` (C16); the orphan sweep (`sweep_orphaned_blobs`, age based); `Registered.limits.max_attachment_bytes` advertised to adapters (`channel/mod.rs:521`): ruled to be the configured `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` when the tier is enabled and `5242880` otherwise (`build_registered` takes the effective ceiling as an argument; the other `max_attachment_bytes` reader, `tests/channel_service.rs:3592`, is updated). A 413 is still possible with the tier on, because layer 1 (C7) is dynamic: no `by_handle` capability may be registered at upload time. the outbound/tool binary checks `rich.rs:399,405,428` (outbound deliveries, a separate 5 MiB rule for tool-produced files that stays); the reference HTTP adapter's 8 MiB body limit (base64 admits about 6 MiB raw; the reference adapter is a vehicle and is not changed).

### 6.8 Docs

- `docs/INSTALL.md`: the single-replica bullet at line 2336 ("Run exactly one coordinator replica") gains the pending-attachment registry beside the ordering, queue and cancel registry as in-memory state; env table row `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` (default `5242880`, off; maximum `67108864`); a subsection `### Large attachments` under "Operating attachment handles" (line 2537): migration 0059, the opt-in, the two large permits and the memory bound (16 x 5 MiB + 2 x 64 MiB), that this is a larger single-request upload with a 120 s timeout and NOT chunked or resumable, that ingress and proxy body limits are the operator's, that the upload check is global (an upload accepted because some capability declares `by_handle` can still fail at turn time for a given user on grants, mime filter or the ceiling), that enabling it raises storage exposure and no upload quota exists (risk 84), and the query to see registered by_handle hooks. Rewrite the "Limitations" bullet at line 2549 ("Blobs are at most 5 MiB ...").
- `docs/capability-author-guide.md` section 5n: the `hook_config` list (line ~1655) gains `by_handle`; the call table gains `handle` and says `data` is absent for a large item; a "Large attachments" paragraph (opt-in, what a non-opted hook sees, `handle` format, fetch via section 5e, including that a handle can be fetched DURING the hook call by `on_attachment` and by `on_turn_pre` (C17), that such a pending fetch returns the same headers (`Content-Type`, `Content-Length`, `X-Kubeclaw-Attachment-Name` when named) but no message-derived data (no message id or send time exists yet, so a capability must not require them during the call), that a bound handle wins in the negligible 48-bit collision case, the coverage rule, `AttachmentTooLargeUnhandled`); the schema list. Section 5e (line 692): "the blob maximum is 5 MiB" becomes "5 MiB, or the operator's configured large limit up to 64 MiB". The size table at line 664 ("Per attachment | 5 MiB") notes the large tier.
- `docs/capability-server-guide.md` hooks section: the "Size" bullet (inline limit unchanged) and the "Attachments reach a hook here, and a tool by handle" bullet.
- `docs/channel-adapter-guide.md`: upload limits (lines 365, 397, 407): the 413 wording when the tier is off, on, or over the ceiling; the 503 text for large uploads; `limits.max_attachment_bytes` (line 171) the advertised limit is the configured ceiling when the tier is on (the doc says a 413 is still possible because the by_handle check is dynamic).
- `docs/ADMIN-API.md` line 400: `by_handle` in the `hook_config` row, its C12 error and the log line.
- `docs/tool-author-guide.md`: only if the workspace sentence changes (C16: add that a large attachment is fetched by handle, not placed in the workspace).
- `CHANGELOG.md` `[0.1.0]` (migration 0059, the variable, `by_handle`, schema changes, the typed error); `docs/PROJECT-STATE.md`.

### 6.9 Tests

- **Unit**: `PendingAttachments` (register then lookup finds the unique prefix; remove on guard drop; guard drop on an error path of a function that returned `Err` after registering; duplicate turn id; wrong turn id and wrong conversation find nothing; two shas with one prefix are `Ambiguous`; one sha registered twice is one match; malformed handle `NotFound`); `parse_large_attachment_max_bytes` (None; 5242880; 5242879 error; 67108864; 67108865 error; text); descriptor shape (large: no `data`, `handle` equals `handle_for(sha)`, all other keys; small: `data`, no `handle`); selection (non-opted row never receives a large item; opted-in with a non-matching mime filter does not; opted-in with a matching one does, its `received` contains the index; a row with only large non-selected items is not called); the coverage predicate for large items (text covers, consumed covers, error record does not, a record that did not receive it does not); `hook_config_errors` (C12 text exact for `on_turn_pre`, `on_tool_result`, `on_task_complete`, a lifecycle hook; accepted on both spellings of `on_attachment`; `by_handle: false` on another hook is still refused because it is present); `hook_config_from_db` non-boolean reads off; `widened_by_handle`; schema drift tests: the args schema accepts an item with `data`, accepts one with `handle`, rejects both, rejects neither, rejects a malformed `handle` (`att_XYZ`, uppercase hex, 11 characters), and the sample payload builder validates against it; manifest schema accepts `by_handle: true`, rejects `"yes"`; `AttachmentTooLargeUnhandled` text is exactly `This file is too large to process here.`; `read_attachment` size gate text is exactly `attachment_too_large_to_read`; workspace builder rejects a large item.
- **Store** (`crates/store/tests/attachment.rs`, `migrations.rs`): after 0059 a blob of 67108864 bytes inserts and 67108865 is rejected by the CHECK; 0 bytes is still rejected; the `size = octet_length(bytes)` CHECK still holds; a 5242881-byte blob (previously impossible) inserts; `any_by_handle_attachment_hook` (true only for an `on_attachment` entry with an exact `true`, either spelling; false for `false`, absent, another hook kind, or a non-boolean); the migration list assertion includes 0059.
- **Integration** (`crates/coordinator/tests/blob.rs`, `blob_robustness.rs`, `attachments_turn.rs`, `read_attachment_turn.rs`, `gateway_attachments.rs`; real Postgres):
  - upload of 6 MiB with the tier off: 413; tier on with no by_handle hook: 413 and nothing stored; tier on with a registered by_handle hook: 201 and the row stored; body over the configured ceiling: 413 naming it (a ceiling of 8 MiB with a 9 MiB body, and a ceiling of exactly 64 MiB); 5242880 bytes exactly still 201 with the tier off; the third concurrent large upload gets 503 `too many concurrent large uploads` while a 1 MiB upload is still served; the large permit is released after a success, a 413 and a dropped connection (a following large upload works);
  - turn: with an opted-in `on_attachment` hook (a fake `CapabilityClient`), a 6 MiB PDF reaches it as `{type:"document", handle, mimeType, index, sha256, size, name}` with no `data`, and the bytes were never loaded into `resolved` (assert the blob read count, as `RESULT_CONTENT_LOADS` does for tasks); a non-opted hook is not called for it; a hook with a non-matching mime filter is not called; an opted-in hook that returns text handles it (the model request carries only the label, no `document` block); one that returns `consumed` handles it; one that returns nothing fails the turn `AttachmentTooLargeUnhandled` and the user row is NOT persisted; with no hook at all the same; an `isError` result fails closed as for any `on_attachment`; a large audio with a transcript passes and without fails with the AUDIO error first;
  - a small image in the same message as a large PDF still goes inline;
  - the persisted label shows the handle on later turns; `read_attachment` of the large handle returns `attachment_too_large_to_read` and loads no bytes; `list_attachments` lists it;
  - the gateway route serves a large blob whole with the right headers after the message is stored, counted against `attachment_fetch`;
  - C17: an `on_attachment` hook (fake client that calls the gateway route inside its call with the delegation it was given) fetches its large item mid-call and gets bytes whose sha256 matches the descriptor's; the same for an inline item; the allow audit row is written before the bytes; after the turn ends the registry is empty and the bound row serves the handle; a DIFFERENT turn's token in the same conversation cannot use the pending entry (404) while the first turn is still in its hook; a turn refused by a guard after the hook leaves no registry entry and no history row; a `NotFound` for a handle that is neither bound nor pending stays 404; two pending items with the same 12-hex prefix give 409;
  - C17 further: a task-mode token never consults the registry (a pending handle is 404 for it); a capability without `uses.attachments` is `403 not_declared` and an exhausted `attachment_fetch` bucket is `429 quota_exceeded` on a pending fetch, with a deny audit row and no bytes; a turn with no attachments (and a task-result turn) registers nothing; the guard is removed when the turn task panics, when the turn is cancelled and when the deadline passes, not only on `Err` (assert the registry is empty afterwards); an `on_turn_pre` hook fetches the pending item during its phase and succeeds (the registry spans both phases); the pending response carries the same headers as a bound fetch and the name header when named; a bound handle wins over a pending one with the same prefix (constructed shas);
  - `Registered.limits.max_attachment_bytes` equals the configured ceiling with the tier on and 5242880 off (`build_registered`); the 413-still-possible case: tier on, no by_handle hook, a 6 MiB upload is 413 although the advertised limit is higher;
  - the workspace builder refuses a message with a large item;
  - admin PUT of a manifest with `by_handle: true` on `on_attachment` is accepted and on `on_turn_pre` is a 400 with the C12 text.
- **E2E** (`e2e/tests/small_interface_items.rs`): the deployment sets `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES=8388608`; `capability-echo` declares `kubeclaw.on_attachment` with `by_handle: true` and `uses.attachments` and records the args it was sent; the HTTP channel adapter uploads a PDF just over 5 MiB (5767168 bytes; a 6 MiB file base64-encodes past the adapter's 8 MiB body limit); echo records `handle` and no `data`; during its `on_attachment` call echo fetches `GET /v1/attachments/<handle>` with its delegation, computes the sha256 of the bytes and returns that digest as its hook text; the reply (or the mock-LLM request) contains that sha, and it equals the upload's. The same upload with the variable unset is a 413. A deployment with the tier on and no by_handle capability registered answers 413. The e2e also covers: the registration response an adapter sees (a gRPC `Session` opened through the harness helper in `e2e/tests/support/mod.rs`) carries `limits.max_attachment_bytes` equal to 8388608 with the tier on and 5242880 with it unset (extend `e2e/tests/channel_limits.rs`); and an admin PUT through the HTTP admin API of a manifest with `by_handle: true` on `kubeclaw.on_turn_pre` is a 400 with the exact C12 text, while on `kubeclaw.on_attachment` it is accepted (the registry route, as `e2e/tests/registry.rs` does). Docs gate asserts the new sections. The conformance kit is unchanged (no new check; Resolved open points 9).

## 7. Item D: the consume flag

### 7.1 Interface

An `on_attachment` result:

```json
{"content": [], "isError": false, "_meta": {"kubeclaw/consumed": true}}
```

`_meta["kubeclaw/consumed"]` is documented in `hook-result.schema.json` (6.5) as a boolean. Only the exact JSON `true` counts; any other value (`"true"`, `1`, `null`, an object, `false`) is ignored, and a present non-`true`-boolean-or-other-type value logs `tracing::warn!` with the capability name (D5). `false` is a valid value that means "not consumed" and logs nothing. On any hook other than `on_attachment` the key is ignored (debug log, as the verdict is).

### 7.2 Behaviour

`pub fn consumed_by(records: &[HookRecord]) -> HashSet<usize>` in `turn/hooks.rs`, beside `document_covered`: the union of `received` over records with `outcome == HookOutcome::Ok` and `meta["kubeclaw/consumed"] == true`. An `IsError`, `TransportError` or `NotCalled` record contributes nothing (its `_meta` is not read). It is exactly the `received` set text coverage uses, so a hook never consumes an index it was not sent.

Effects, for every index in the set:
- **Images** are not inlined: the current-turn image resolution (`resolve_attachment_blocks` input `resolved_images`) excludes the consumed shas; the model sees the label only. (Today images are always inlined.)
- **Documents** are not native: `native_document_indices` treats a consumed index as covered (like `document_covered`).
- **Audio**: `audio_covered` is true when some record that received audio either returned non-blank text or consumed. `AudioTranscriptionUnavailable` does not fire for it.
- **Large items** (C7): a consumed index is handled; `AttachmentTooLargeUnhandled` does not fire.
- The hook's own text, if any, is still injected. Text coverage and consumption are independent; either one covers.
- The persisted label and the handle stay, so the model can still `read_attachment` a consumed inline-size item on a later turn (the guide says so). A consumed large item cannot be read (C6).
- A debug log names the capability and the consumed indices. The record is not otherwise persisted (D4).

Resolution is keyed by sha256 (`resolved` is a map by sha). If the same bytes are attached twice at indices 0 and 1 and a hook consumed only one of them (it received both, so it consumed both under D1), both are consumed; if two different hooks each received one index of identical bytes, the sha is excluded from inline images if any received hook consumed it. See Review focus.

### 7.3 Error handling

None new. A consume flag on an `isError` record is ignored because the turn fails closed anyway. A hook cannot use the flag to avoid an error: audio with no transcript and no consuming hook still fails with the existing error.

### 7.4 Docs

- `docs/capability-author-guide.md` section 5n: a "Handling an attachment without describing it" paragraph near "Audio needs a transcript" and "Documents are opt-in": the flag, its scope (what you received), its effects, that it needs no text, that it covers every item you received (same limitation as text), that images are normally always sent and consume suppresses that, the label stays so the model can re-read an inline-size item, the large-item interplay (6.3), and the fixed non-boolean rule.
- `docs/capability-server-guide.md` hooks section: the failure paragraph on audio and documents gains "or the hook consumed them".
- `crates/proto/schemas/hook-result.schema.json` (6.5), `CHANGELOG.md`, `docs/PROJECT-STATE.md`.

### 7.5 Tests

- **Unit** (`turn/hooks.rs`): `consumed_by` (only exact `true`; `"true"`, `1`, `false`, `null` give nothing; an `IsError`/`TransportError`/`NotCalled` record gives nothing even with the key; two records union; the set equals `received`, so a record that did not receive index 2 never consumes it); `audio_covered` with consume and no text; `native_document_indices` with a consumed document and an unsupported mime does not return `DocumentExtractionUnavailable`; a consumed index does not appear in the native set; the key constant matches the schema (drift test).
- **Integration** (`attachments_turn.rs`, `hook_extensions_turn.rs`): an image whose hook returned consume is not in the model request (no `image` block, the label is); a non-consuming hook leaves the image inline; uncovered audio does not fail when the receiving hook consumed it; a PDF consumed is not sent natively with a provider that supports documents; consume with text injects the text and suppresses the media; an `isError` consume still fails the turn; a hook that did not receive a large item cannot consume it (the turn fails `AttachmentTooLargeUnhandled`); consume on `on_turn_pre` has no effect; `read_attachment` of a consumed inline-size image on the next turn works.
- **E2E**: `capability-echo` returns `consumed` for an image (a trigger name on the attachment, as it has for the failing attachment); the mock LLM request has no `image` block; the reply proves the label arrived. The large-tier e2e (6.9) also uses `consumed`.

## 8. Item E: chore

`crates/policy/tests/ceiling.rs:1009`: `let mut check = |ch: &'static str, res: &'static str| {` becomes `let check = |...`. The closure is only called, never mutated. No behaviour change.

Test levels: unit, integration and end-to-end tests do not apply to a one-keyword lint fix. The check is that `cargo check -p kubeclaw-policy --tests` emits no `unused_mut` warning (run by the implementer; this spec's author did not run cargo).

## 9. Docs consolidated

| File | Section | Item |
|---|---|---|
| `docs/capability-author-guide.md` | 5e (line 651 and 692, size table 664), 5n (hook_config list, call table, retrieval, audio/document rules, new consume and large paragraphs), 5n-2 | A, B, C, D |
| `docs/capability-server-guide.md` | hooks section: Injected content (116), Size, Attachments bullet, failure paragraph | A, C, D |
| `docs/channel-adapter-guide.md` | 6 Consulted links; upload limits (365, 397, 407); `limits` (171); reply text | A, B, C |
| `docs/INSTALL.md` | env table (1962), Operating attachment handles (2537) + `### Large attachments`, limitations (2549) | B, C |
| `docs/ADMIN-API.md` | `hook_config` row (400) | C |
| `docs/tool-author-guide.md` | workspace sentence | C |
| `docs/specs/2026-10-28-v2-attachment-handles.md` | A13, 4.5 table, integration tests: `undeclared` becomes `not_declared` (matches `gateway/error.rs:130`) | doc fix |
| `crates/proto/schemas/` | `hook-on-attachment-args`, `hook-result`, `manifest-capability` | C, D |
| `CHANGELOG.md` | `[0.1.0]` (no tag exists yet) | all |
| `docs/PROJECT-STATE.md` | a row with this spec's path and the follow-ups | all |
| `e2e/tests/docs_small_interface_items.rs` | new docs gate (string presence, the `docs_task_complete_hook.rs` pattern): the env var names, marker, error text, `by_handle`, `handle`, `kubeclaw/consumed`, `attachment_too_large_to_read`, the 413/503 wording | all |

Existing tests that may need updating: any asserting the migration list or count (`0058`), the `hooks` or `hook_config` schema property lists, the args schema `required` list, the `StreamEvent::End` handling, `TurnDeps` literals, and the 5 MiB wording gates in `e2e/tests/docs_*attachment*.rs` and `attachment_hook_contract.rs`.

## 10. Review focus

The likeliest-to-bite inputs, for the reviewers and for the plan's test ordering:

1. **B4: a tool call cut at the limit that still parses.** `{}` or `{"a":1` followed by nothing. The parser cannot tell; the turn loop must drop EVERY tool call of a `max_tokens` response, and the stored assistant row must have no `tool_use` (an orphan breaks the next turn at the provider). Check the covered path (`finish_covered_turn` input `full_content`) and the in-memory tail (`ctxw.messages.push`) as well as the stored row.
2. **B4: the pending parser error and ordering.** Invalid JSON at block 0, a valid block 1, then `message_delta`. Two pending errors. A pending error followed by `message_start`/`ping`/`content_block_start` of the next block: the rule says any later event that is not a `message_delta` returns the error, so a second block after a cut one is an error, which is correct (a cut block is always the last). Pin it. Also the 1 MiB SSE buffer cap and the end-of-stream flush in `sse_to_events`.
3. **B4: marker before the guard, once.** The marker is appended before `final_text.push_str` (`:2239`); a double append (turn text and final text) or an append after the guard defeats the design. A multi-iteration turn: only the last (cut) response's text carries it.
4. **B4: marker on a retried or replayed turn.** The marker is in stored history, replayed into later model calls and into summaries. A context summary input will contain it. Accepted; confirm it does not break `choose_cut`.
5. **B2: `context_window / 4` with the real minimum.** At window 64000 the maximum is 16000; an operator who sets 20000 with a 64000 window must fail startup with the message naming both variables. Parse order: the window must be parsed first.
6. **C: the boundary sizes.** Exactly 5242880 bytes is NOT large (inline, tier off or on). 5242881 is large. Exactly `large_max_bytes` accepted, one more rejected. The 64 MiB DB CHECK boundary (67108864 accepted, +1 rejected). The reader checks `buf.len() + chunk.len() > cap`, so a single chunk can straddle 5 MiB: the permit and the C7 check must run on the crossing chunk, before it is appended.
7. **C: permit leaks.** The large permit must drop on every exit: success, 413, 408 timeout, client disconnect mid-body, a layer 1 DB error. Two leaked permits permanently disable the tier with 503.
8. **C: `resolved` and every consumer of it.** Large blobs are absent from `resolved`. Consumers: `attachment_descriptors` (errors on a missing sha, `turn/mod.rs:467-474`; must branch on `large` first), `build_workspace_attachments` (silent 0-byte file, C16), `resolve_attachment_blocks` inputs, `persist_user_row`. A forgotten consumer either errors every turn with a large file or silently drops it.
9. **C: the 8 MiB inline ceiling and the compile-time assert.** A large descriptor carries no `data`, so the payload stays small; the assert must stay tied to `MAX_ATTACHMENT_BYTES` (5 MiB), not the configured maximum. A mixed message (small items totalling 5 MiB inline + one large) is still bounded by the per-row ceiling.
10. **C7 layer 1 is global and layer 2 is per principal.** A user whose grants exclude the by_handle capability uploads successfully and then fails the turn with `AttachmentTooLargeUnhandled` and a stored, orphaned blob that the sweep reclaims by age. A message that is refused before the user row is persisted leaves the blob unreferenced until the sweep (age based, 1 h).
11. **C: same bytes uploaded small elsewhere.** A blob is keyed by (instance, sha256); `insert_blob` keeps the existing row on conflict. A 6 MiB file cannot already exist as a small one, but a file stored when the tier was on and re-sent after it is turned off is still in the table: the turn treats `size > 5 MiB` as large by the row, not by the current setting. With the tier off, a stored large blob is still handled by the same turn rules and the layer 2 failure may follow.
12. **C: `by_handle` plus `mime` filter plus no filter.** An absent `mime` filter means images and audio only (documents are opt-in), so a by_handle hook with no filter receives a large image or large audio but never a large PDF. State it in the guide; test the three combinations.
13. **C5/C14: a hook with `by_handle` receiving both kinds.** Index stability: `index` is the inbound position; a large item at index 1 and small at index 0 keep their indices. `received` is built from the selected set.
14. **A: link in a record that is skipped.** A record that is not `Ok`, or has nothing to say, stages no link. A record with a link and an `isError` result injects nothing. A converted link must not turn a "not handled" empty reply into an injected message (only a link makes `has_something_to_say` true, as today).
15. **A: link title and uri control characters, bidi, over-length.** These are the tool rules, reused; verify they are the SAME functions, not a copy.
16. **D: consume keyed by sha.** `resolved` and the inline image set are keyed by sha256; consumption is by index. The same file attached twice, or two hooks each receiving one of identical bytes, exercises the difference.
17. **D: consume plus covered-by-text for audio.** `received_audio` is set when the selected set has audio; a hook that consumed only receives credit for what it received. A hook that consumed a message where audio was filtered out of its payload does not cover that audio.
18. **D: the flag on a record from a failed-open `on_attachment`.** `on_attachment` is always fail-closed, so a failing record fails the turn before consume matters; confirm no path reads `_meta` from a non-`Ok` record.
19. **C17: registry lifetime and keying.** The guard must drop on EVERY exit (error, cancel, deadline, panic unwind); a leaked entry keeps serving a stale handle for a dead turn. The lookup must be keyed by the token's `turn_id` AND conversation, not by conversation alone, or one live turn's pending file leaks to another turn of the same conversation. Check the order: registered before the first `run_attachment_hooks` call, so the first hook can fetch; check a task-mode token never reaches the registry; check the allow audit row still precedes the bytes.
20. **C17: bytes loaded by sha.** The pending path loads by `(channel_instance_id, sha256)` from the registry, never by a value the caller supplied; the handle only selects among the turn's own pending shas.

## 11. Rollout and compatibility

- All three behaviour changes are inert by default: B changes nothing at the default except that a truncated reply now carries the marker; C is off until the variable is set and a `by_handle` capability is registered; D and A need a capability to opt in by returning the new shapes.
- Migration 0059 only relaxes a CHECK. Rolling back the coordinator leaves larger rows that an older coordinator never writes; they remain readable.
- Rollout order for C: roll all coordinators (they must know `by_handle` in `hook_config`: the manifest column is `deny_unknown_fields`, so an older coordinator reads a manifest with `by_handle` as malformed and fails closed, losing that capability's `hook_config`, as `include_result` did); then register the manifest; then set the variable.
- The args schema change (`data` optional) is additive for capabilities that never opt in: they never receive a data-less item.

## 12. Risks and out of scope

**Existing risks carried unchanged**
- **Risk 84: no upload quota.** Uploads are unmetered. The large tier raises the exposure (64 MiB per request, bytea). Mitigation this cycle: opt-in, 2 large permits, a global requirement that a by_handle capability exists, INSTALL warning. An upload quota stays a separate cycle.
- **Risk 144: citation verification.** Links from hooks are as unverified as links from tools. The channel guide says "not citations"; nothing here makes them so.

**Risks added**
- **Memory.** Worst case about 16 x 5 MiB + 2 x 64 MiB = 208 MiB of upload buffers, plus the gateway holds a whole large blob per in-flight fetch (the gateway permit bounds it). `bytea` reads copy.
- **Slow links.** 120 s for 64 MiB needs about 4.3 Mbit/s; slower clients get 408. Not chunked or resumable (C10).
- **Layer 1 is global (C7).** An accepted upload can still fail at turn time for a given principal. Documented.
- **In-flight registry (6.4, C17).** In-memory and single-replica (`docs/INSTALL.md:2336`; `turn/live.rs` header, risk 111); a restart drops it together with its turn. A leaked entry is bounded by turn liveness because the gateway checks `live_turns` first.
- **Truncation marker in history.** It replays to later turns and summaries.
- **No truncation signal to the user for a gateway caller.** Gateway callers set their own `max_tokens` and see the provider's own `stop_reason`; unchanged.
- **Hook links are untrusted text from a capability** shown to the model as `[link: <uri>]` and to the user as a link: a phishing surface equal to tool links. The channel renders them as "links the tools consulted".
- **Consume widens trust in a hook.** A hook can suppress an image reaching the model. It is operator-registered, fail-closed and could already return misleading text (D4).

**Out of scope**
- An upload quota (risk 84); a per-instance or per-model output limit; the context attribution prefix (A5); range requests (C8); chunked or resumable uploads, an object store or any extractor, summariser or RAG (C1); verifying citations (risk 144); a per-index consume array (D1); a consume audit row (D4); changing the summary token limit (B3); streaming a large body into the database; relaxing the 5 MiB outbound/tool-file rule; changing the reference HTTP adapter's 8 MiB body limit.
- Follow-ups worth recording in `PROJECT-STATE.md`: an upload quota (84, 131, 145); a per-index consume; a metrics endpoint (B6).

## Resolved open points

The first draft raised these questions; the coordinator ruled on each (2026-10-29). The ruling's home in this spec is named.

1. **Fetch timing.** Ruled: in-flight handles, decision C17 (section 3.3), mechanism in 6.4, tests in 6.9, Review focus 19-20. Persist is not reordered.
2. **E2E file size.** Accepted: 5767168 bytes (6.9 E2E).
3. **Counter.** Accepted: the `AtomicU64` static, B6.
4. **`Registered.limits.max_attachment_bytes`.** Ruled: advertises the configured `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` when the tier is enabled and 5242880 otherwise; documented that a 413 is still possible; part of the audit task with a test (6.7, 6.8, 6.9).
5. **Below-5-MiB values.** Accepted: a startup error naming the variable (6.1).
6. **`read_attachment` size-first path.** Accepted (6.3 item 6).
7. **Turn trail.** Accepted: D4 is a debug log only.
8. **`widened_by_handle`.** Kept: a security-relevant widening that mirrors `include_result` (6.5).
9. **Conformance kit.** Accepted: no change.
10. **Chosen strings.** Accepted (503 text, C16 text, startup messages, `admin registry hook by_handle widened`).
11. **Gateway error code.** The code returns `not_declared` (`crates/coordinator/src/gateway/error.rs:130`, test at `:569`), and the shipped author guide section 5e (`docs/capability-author-guide.md:699`) already says `not_declared`. The wrong text is in the cycle 2 spec `docs/specs/2026-10-28-v2-attachment-handles.md`: decision A13 (line 60), the section 4.5 refusal table (line 166) and the Integration tests list (lines 260 and 264) say `undeclared`. This cycle fixes those four spots to `not_declared` as a doc fix (also listed in section 9).
12. **Doc locations.** Corrected throughout: "Annotations on hook results are ignored" is author guide section 5e (`capability-author-guide.md:651`) and the server guide hooks section (`capability-server-guide.md:116`); the attachment-hook section is author guide 5n "Writing an attachment hook" (starts line 1617), with 5n-1 and 5n-2 after it; 5o is the task-completion hook.
13. **`FakeLlm`.** Accepted: only `reference/fake-llm` needs a directive.

C14, C15 and C16 are accepted as written.

> **Amended 2026-11-08** (`docs/specs/2026-11-08-v2-retained-attachment-text.md`): text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]`, for a capability whose `hook_config.retain` is true, IS now stored with the attachment (`message_attachment.retained`, migration `0065`) and returned by `kubeclaw/read_attachment`; where this document says hook-derived text is not kept, that now holds for injected text only.
