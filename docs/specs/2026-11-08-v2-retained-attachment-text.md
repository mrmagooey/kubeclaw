# v2 retained on_attachment text: `_meta["kubeclaw/retain"]`, `hook_config.retain` and `read_attachment` text reads

Status: approved (auto-develop; design coherence review passed in round 2 after eight round-1 concerns, folded in below).
Cycle B of the November scenario-gap work (`docs/scenario-gaps.md`, scenario 4 "PDF summary", the "text derived by an
`on_attachment` hook is not retained across turns" item). Date 2026-11-08. Base: `v2` @ `429524b3`. This is the authoritative
spec; it states the reconciled decisions only. Section 16 lists the places where the design's assumptions did not match the tree and
how each was resolved.

## 1. Problem

An `on_attachment` hook turns an attachment into text (a PDF extractor, a transcriber). The coordinator splices that text into the
current turn and drops it: in `run_turn_body` (`crates/coordinator/src/turn/mod.rs`, the "Step 7" comment) the hook output goes
through `hooks::injected_content_with_links` into `injected_context`, and the comment above it states the rule: "Injected context
is never persisted via `append_message` ... a stale or since-revoked hook's output must not leak into later turns." The persisted
user row holds a text block plus `kubeclaw_attachment` reference blocks, and a later turn shows the model only the label
`[attachment att_x: name, mime, N bytes]`.

The model can go back to the bytes with `kubeclaw/read_attachment` (`crates/coordinator/src/turn/attachment_tools.rs`), but that
tool refuses a blob above 5 MiB (`attachment_too_large_to_read`, checked before anything else) and refuses a MIME type the
provider cannot read natively (`cannot_read_text`: audio, docx, xlsx and pptx on Anthropic). So a 40 MiB PDF that a `by_handle`
hook extracted on turn 1 is unreachable on turn 2 unless the user sends it again, and a voice note a hook transcribed is
unreachable altogether.

This is a platform interface gap, not a content feature (project rule: foundations, not features). The hook derives the text;
core only stores it against the attachment and gives it back on request. Core adds no extractor, no retrieval and no automatic
re-injection.

## 2. Goals and non-goals

Goals:
- An `on_attachment` hook the operator has opted in can return, per attachment, text that the coordinator stores with that
  attachment in the conversation.
- `kubeclaw/read_attachment` returns that text where the bytes path would refuse, and on request.
- A hard per-attachment size cap, a per-turn read bound shared with media reads, and no unbounded growth of a conversation.
- Retention follows the attachment: conversation erase, message retraction and blob garbage collection remove the text with no new
  deletion code.
- Revoking or de-opting a capability stops later reads of its text.
- Reference vehicle (capability-echo), docs, and tests at unit, integration and end-to-end level.

Non-goals (recorded in sections 13 and 14):
- Automatic re-injection of retained text on later turns (it would need a per-conversation budget and would contradict the
  "stale hook output must not leak" rule at Step 7).
- Capping the text a hook injects into the current turn (the unrelated IRREDUCIBLE hazard, scenario-gaps follow-up).
- Recalling copies that already left the table: tool rows and summaries made from a read (D13), and anything a capability keeps.
- Any extractor, chunker, index or search inside core.
- Retention from any hook other than `kubeclaw/on_attachment`.
- Per-user scoping of retained text finer than the attachment handle (D20).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | Storage is one nullable column, `message_attachment.retained JSONB NULL` (migration `0065_retained_attachment_text.sql`): an array of `{"by": "<capability>", "text": "<text>"}` in capability-name order. A column on the binding row is cleaned by conversation erase (the `message` cascade), by `tombstone_row` (which deletes the binding rows) and by blob GC (a blob a binding still references is not collected, a collected blob has no binding). A table keyed on the blob would leak across conversations and principals, because a blob is shared per channel instance by sha256. |
| D2 | Wire shape: `_meta["kubeclaw/retain"]` on a successful `kubeclaw/on_attachment` result is an array `[{"index": n, "text": "…"}]`. `index` is the descriptor `index` the hook received; `text` is a string. One form only. A hook may retain more than it injects, or retain while consuming. |
| D3 | A malformed value is ignored per entry, never an error: a non-array drops the whole value, a bad entry (not an object, `index` not a non-negative integer, `index` not one the hook received, `text` not a string) drops that entry, good entries stay. Each drop is a `tracing::warn!` naming the capability and the reason, never the text. |
| D4 | Opt-in: `hook_config.retain`, exactly JSON `true`, on `kubeclaw/on_attachment` only (either spelling of the key). PUT rejects a non-boolean (schema) and any other hook (semantic check), and logs `admin registry hook retain widened` when a PUT newly turns it on. Without the opt-in the value is ignored with a `debug` log. Removing the opt-in later stops new retention and, through D19, reads. |
| D5 | Several capabilities retaining the same item keep one part each, in capability-name order. At read time the surviving parts are joined, each headed `[retained by <capability>]`. |
| D6 | `RETAIN_MAX_CHARS = 24_000` characters per item, counted over the sum of the stored parts' text (not the read-time headers, not the JSON envelope). Over the cap, parts are kept whole in name order until the budget runs out, the part where it runs out is cut at a char boundary, later parts are dropped, and the marker `\n[… N chars not retained …]` (U+2026, `N` the exact number of cut characters in decimal) is appended to the last kept part. The marker is not counted against the cap. One `warn` (worded `retained text cut`) names the capability owning the last kept part, the index and `N`. |
| D7 | Text hygiene: strip U+0000 only (Postgres JSONB and TEXT cannot hold it), keep everything else verbatim. A part whose text is empty after that is not stored. |
| D8 | `read_attachment` stays bytes-first: a small readable item behaves exactly as today. Retained text is returned only when (a) the bytes path would refuse, a blob over 5 MiB (`original: "too_large"`) or a MIME the provider cannot read (`original: "unreadable"`), or (b) the call passes `"text": true` (`original: "available"`). When the model reads bytes and retained text exists, the existing `attached` result gains `"retained_text_available": true` (live only, never persisted: `persisted_label` already replaces the row with the label). |
| D9 | A retained-text result is `{handle, name, mime, size, status: "retained_text", original, retained_by, text}` with `isError` false. `persisted_label` rewrites only `"attached"`, so this result is stored verbatim as an ordinary tool row, passes `on_tool_result` guards, and is subject to render capping, `read_message` paging, compaction and summarisation like any tool result. It takes one of the turn's `MAX_ATTACHMENT_READS_PER_TURN` (4) read slots, shared with media reads, through a new `TurnRichState` method (section 7.4). The fifth read of any kind returns the existing `attachment_too_large_for_this_turn`. |
| D10 | Lookup: among this conversation's bindings of the handle's sha256 whose `retained` IS NOT NULL, order by `m.created_at DESC, m.id DESC` (mirroring `attachment_handle::lookup`, plus a trailing `ma.ord DESC` so two bindings of one blob inside one message are deterministic) and take the first. `name` and `size` still come from `lookup`'s newest binding, so the newest binding may have no text while an older one does. |
| D11 | Write path: the retained parts ride `NewUserRow` into `append_user_row` and are written by the same `INSERT INTO message_attachment` that binds the attachment, in the same transaction as the message insert. A turn refused before the user row (closed `on_attachment`, audio check, uncovered large item, document refusals, a guard deny) therefore stores nothing. |
| D12 | The descriptor `index` maps to the binding `ord` through `owned_blobs` order. Both are the position in `owned_blobs` today; a unit test pins it, including a blob that appears twice. |
| D13 | Retraction, erase and GC rely on D1, with tests. Text already copied into a tool row (a `retained_text` read) or into a summary is not recalled: the existing best-effort rule of `docs/specs/2026-10-30-v2-conversation-context.md` D15, documented. Retracting one send of a file does not remove text retained under an earlier send of the same file in the same conversation (D10); INSTALL says so. |
| D14 | Discoverability: `list_attachments` items gain `retained: bool`, true when at least one part passes D19. The tool descriptions gain the sentence about retained text. The label format is unchanged (strings pinned across many tests and docs). |
| D15 | Vehicle: capability-echo returns `_meta["kubeclaw/retain"]` for an attachment named `retain-me` and a 40_000-character text for `retain-big` (section 10). |
| D16 | Observability: after the user row is persisted, one `tracing::info!` per stored item with the capabilities, the index, the character count and whether it was truncated; never the text, no audit row (the hook call is already audited). |
| D17 | Schema: `hook-result.schema.json` `_meta.properties["kubeclaw/retain"]`, `manifest-capability.schema.json` `hook_config.retain`, `read_attachment`'s input schema gains `text`. Drift pins as for the other `_meta` keys. |
| D18 | Docs: named in section 11. A docs pin `docs_retained_attachment_text` (no cluster). |
| D19 | Read-time gate, applied to every part by both `read_attachment` and `list_attachments`: a part is returned only if its capability is currently registered, still declares `kubeclaw/on_attachment`, and that row still has `hook_config.retain` exactly `true`, read from a fresh `load_all_capability_manifests(pool)` at call time inside the builtin (the builtins hold a `PgPool`; there is no per-turn manifest set in them). Failing parts are skipped; if none survives, retained text is absent. Rows are not deleted, so re-registering restores reads; erase and retraction stay the deletion paths. Reads do not recheck `hook_scope` or the invoke grant. |
| D20 | Group conversations: accepted. A handle is conversation-wide (attachment-handles spec A8), so retained text from one participant's attachment is readable by any participant's turn, exactly as the bytes are. `read_attachment` is grant-gated (`tool:kubeclaw/read_attachment`, not seeded). Documented. |
| D21 | Revocation stops new reads only. Text already read into tool rows or summaries stays (D13). Documented plainly. |

## 4. Hook side

### 4.1 Opt-in

`crates/store/src/hook_config.rs`: `HookConfig` (`#[serde(deny_unknown_fields)]`) gains

```rust
/// `on_attachment` only: opt in to the coordinator storing the text this hook returns in `_meta["kubeclaw/retain"]`.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub retain: Option<bool>,
```

`hook_config_from_db` reads a `"retain"` member like `by_handle`: a boolean is kept, anything else warns
(`stored hook_config retain is not a boolean; read as false`) and is dropped. New `retain_for(config, kind) -> bool`: only
`HookKind::OnAttachment`, only an exact `Some(true)` (beside `by_handle_for`). `CapabilityRow::hook_retain(&self, kind)` in
`crates/store/src/capability.rs` delegates to it (beside `hook_by_handle`).

`crates/proto/schemas/manifest-capability.schema.json`, `hook_config.additionalProperties.properties`:

```json
"retain": { "type": "boolean", "description": "on_attachment only: store the text this hook returns in _meta[\"kubeclaw/retain\"], per attachment, so kubeclaw/read_attachment can return it on a later turn (at most 24000 characters per attachment). Checked at PUT by hook_config_errors." }
```

`crates/coordinator/src/admin/validation.rs`:
- `hook_config_errors` gains, beside the `by_handle` check, `hook_config retain is only allowed on kubeclaw.on_attachment, not {hook}`
  (the same shape as the by_handle sentence, `HookKind::OnAttachment.dotted()` and `kind.dotted()`); the doc comment of the function
  lists `retain`.
- `widened_retain(old, new) -> Vec<HookKind>` beside `widened_by_handle`: `[OnAttachment]` when `new` turns retain on where `old` had
  it off or absent; narrowing or no change is not an event.
- `crates/coordinator/src/admin/registry_routes.rs`: `log_retain_widening`, called where `log_by_handle_widening` is called, logging
  `admin registry hook retain widened` at `info` with `admin`, `kind`, `name`, `hook`.

### 4.2 The record carries the opt-in

`HookRecord` (`turn/hooks.rs`) gains `pub retain: bool`, set where `run_phase_in` builds the record (the `HookRecord { .. }` at the
"Declared spelling" site, ~line 1987) from the snapshotted row: `row.hook_retain(kubeclaw_store::hook_names::HookKind::OnAttachment)`. `hook_retain` already answers true only for `on_attachment`, so there is no separate `kind ==` test.
The record built on the fail-closed policy path (~line 1640) and every test constructor take `retain: false`. Capturing it at call
time (not at persist time) means a revocation between the hook call and the user-row insert cannot store text for a row that was
opted in when called and is not now, and cannot lose text for one that was; the call-time snapshot is the authority for writes.

### 4.3 The reader

`hooks::RETAIN_META_KEY: &str = "kubeclaw/retain"` and one reader, in the style of `consumed_value` / `consumed_by`:

```rust
pub fn retained_texts(records: &[HookRecord]) -> BTreeMap<usize, Vec<RetainedPart>>   // index -> parts in capability-name order
```

Rules, in order, per record:
1. Only `outcome == HookOutcome::Ok` records are read; any other outcome never consults its `_meta`.
2. A record with `_meta["kubeclaw/retain"]` present and `retain == false` logs at `debug` ("kubeclaw/retain ignored: hook_config.retain
   is not set", capability and hook, never the value) and contributes nothing. A record whose `_meta` lacks the key is silent.
3. The value must be an array; otherwise `warn` (`kubeclaw/retain is not an array; ignored`, capability name only).
4. Each entry must be an object with `index` a JSON integer >= 0 (a float such as `1.0`, a string or a negative number is bad),
   `index` in `record.received`, and `text` a JSON string. A bad entry warns with the capability and a fixed reason word
   (`not_an_object`, `bad_index`, `index_not_received`, `bad_text`) and is skipped; later entries are still read.
5. A second entry for an index this capability already retained is skipped with a `warn` (`duplicate_index`): the first wins.
6. NUL characters are removed (D7); an empty result is skipped silently.

Records arrive in capability-name order (`run_phase_in` sorts the rows by name), so each index's parts are already ordered; the
function does not re-sort. The hook-kind guard mirrors consumed: a `kubeclaw/retain` key on any other hook kind logs at `debug`
beside the existing "consumed ignored on this hook" line (`kind != HookKind::OnAttachment`), never above.

`retained_texts` is pure apart from logging.

Retained text rides the hook's own response, so it counts against the transport ceiling `capability::MAX_RESPONSE_BYTES` (1 MiB,
`crates/coordinator/src/capability/mod.rs:199`, enforced in `capability/mcp.rs`), together with the injected `content`. An oversized
hook response fails the turn, because `on_attachment` is fail-closed; retention is no exception. Hook authors should send only what
they intend to keep (the author guide says so, section 11).

### 4.4 The cap

```rust
pub const RETAIN_MAX_CHARS: usize = 24_000;
pub fn cap_retained(parts: Vec<RetainedPart>) -> (Vec<RetainedPart>, usize /* chars not retained */)
```

Counts `char`s, never bytes, so a cut cannot split a UTF-8 sequence. With `total` the sum of the parts' character counts:
`total <= RETAIN_MAX_CHARS` returns the parts unchanged and `0` (exactly 24_000 characters is unchanged, no marker). Otherwise the
parts are walked in order with the remaining budget: a part that fits is kept whole; the first part that does not fit is cut to the
remaining budget (which can be zero only if the previous part used it all, in which case the marker goes on that previous part and
this part is dropped); every later part is dropped. `N = total - RETAIN_MAX_CHARS` counts every dropped character. The marker
`\n[… N chars not retained …]` is appended to the last kept part. Stored text is therefore at most `RETAIN_MAX_CHARS` plus the
marker. A `warn` worded `retained text cut` names the capability that owns the last kept part (the one carrying the marker), the index and `N`.

## 5. Data model and migration

`crates/store/migrations/0065_retained_attachment_text.sql` (0064 is `parallel_tool_calls`):

```sql
-- docs/specs/2026-11-08-v2-retained-attachment-text.md section 5: text an on_attachment hook derived, kept with the binding.
-- Metadata-only: one nullable column, no default, no backfill, no index (reads go through the existing (instance, sha256) index
-- and the message join).
ALTER TABLE message_attachment ADD COLUMN retained JSONB NULL;
COMMENT ON COLUMN message_attachment.retained IS 'array of {by, text}, in capability-name order; NULL when nothing was retained; removed with the binding row';
```

Compatibility: an older coordinator selects and inserts `message_attachment` by explicit column lists, so it runs against the new
column unchanged and simply never writes it; rollback is `ALTER TABLE message_attachment DROP COLUMN retained`, which loses the
retained text only. No Rust or test file hardcodes the latest migration number (checked at `429524b3`).

Store types (`crates/store/src/attachment.rs`):

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedPart { pub by: String, pub text: String }
pub struct RetainedText { pub ord: usize, pub parts: Vec<RetainedPart> }
```

`retained_from_db(value) -> Vec<RetainedPart>` is the tolerant reader: a non-array is empty, a member that is not an object with
string `by` and `text` is skipped, each with a `warn` (the lenient-readers convention of `hook_config_from_db` and
`approval_tools_from_db`). The writer never produces anything else.

## 6. Write path

1. `run_turn_body` declares `let mut retained: Vec<RetainedText> = Vec::new();` and a small `retained_summary: Vec<RetainedLog>`
   (capabilities, index, character count, truncated) beside `consumed_shas`. Inside the `if !owned_blobs.is_empty()` block, after
   every refusal check (the audio check, the unhandled large item, the document decisions, `native_documents_fit`) and next to
   `injected_context.extend(attachment_injected)`, it fills them: `retained_texts(&records)`, each index's parts through
   `cap_retained`, one `RetainedText { ord: index, parts }` per index in ascending order. The records and their `received` indices
   exist only inside that block, which is why the values are hoisted. `cap_retained`'s cut `warn` is emitted at this merge time and
   reads `retained text cut` (capability, index, `N`), since nothing is stored yet. The per-item `info` line of D16 (`retained text
   stored`) is emitted only after `persist_user_row` returns `Ok`, from `retained_summary`, so a turn refused between the merge and
   the insert (an `on_turn_pre` deny, a quota or insert failure) logs no "stored" line.
   With attachments `user_message` is always `Some`: the only caller that passes attachments is the channel path,
   `run_turn(deps, ctx, Some(m.text), m.attachments)` (`crates/coordinator/src/channel/mod.rs:2221`; the other callers pass
   `Vec::new()`), so the persist skip at `match &user_message { Some(text) => .., None => None }` (`turn/mod.rs`, "The user row is
   persisted only now") cannot drop `retained`. If a future caller ever passed attachments with `None`, no user row would exist, hence
   no binding to hold text, and dropping `retained` would be harmless; the code does not special-case it.
2. `persist_user_row` gains a `retained: &[RetainedText]` argument and passes it as `NewUserRow.retained`. Its content and
   sha-list construction is factored into a pure `user_row_content(text, owned_blobs, names) -> (Value, Vec<String>)` so the
   `index == ord` mapping (D12) is testable without a database. The call site at "The user row is persisted only now" passes
   `&retained`.
3. `kubeclaw_store::conversation::NewUserRow` gains `pub retained: &'a [RetainedText]`. Its eight other construction sites
   (`append_user_message_with_attachments`, `crates/store/tests/{retraction_locking,message_retraction,task_group}.rs`,
   `crates/coordinator/tests/message_retraction.rs`) pass `&[]`.
4. `append_user_row` calls `crate::attachment::bind_attachments_retained(&mut tx, id, row.instance, row.attachment_shas,
   row.retained)`. `bind_attachments` keeps its signature and delegates with `&[]`, so its other callers (`task.rs`,
   `task_group.rs`, `attachment.rs` outbound binding, tests) are untouched. The insert becomes
   `INSERT INTO message_attachment (message_id, channel_instance_id, sha256, ord, retained) VALUES ($1,$2,$3,$4,$5)` with `$5` a
   `Option<serde_json::Value>` (JSONB) from the `RetainedText` whose `ord` matches, else NULL. A `RetainedText` whose `ord` is not
   below the sha-list length is ignored with a `warn` (it cannot happen through `run_turn_body`); it is never an error. Blob locking,
   `ord` and the `BlobGone` downcast are untouched.
5. When a pending retraction matches (`matched` in `append_user_row`), `tombstone_row` runs in the same transaction and deletes the
   binding rows, so a message stored already retracted keeps no text.

Nothing about `persist_user_row`'s position changes (a refused message must stay out of history, spec 7.2 of the message
retraction work).

## 7. Read path

### 7.1 Store

`crates/store/src/attachment_handle.rs`:

```rust
pub async fn retained_for_shas(pool: &PgPool, conversation: ConversationId, shas: &[String])
    -> anyhow::Result<HashMap<String, Vec<RetainedPart>>>
```

```sql
SELECT DISTINCT ON (ma.sha256) ma.sha256, ma.retained
FROM message_attachment ma JOIN message m ON m.id = ma.message_id
WHERE m.conversation_id = $1 AND ma.sha256 = ANY($2) AND ma.retained IS NOT NULL
ORDER BY ma.sha256, m.created_at DESC, m.id DESC, ma.ord DESC
```

One row per sha: the newest binding in this conversation that has text (D10). A sha with no such binding is absent from the map.
The conversation scoping is the join; text bound only to another conversation is invisible, like the bytes.

### 7.2 The D19 gate

`crates/coordinator/src/turn/attachment_tools.rs`:

```rust
async fn visible_parts(pool: &PgPool, parts: Vec<RetainedPart>) -> anyhow::Result<Vec<RetainedPart>>
```

loads `kubeclaw_store::capability::load_all_capability_manifests(pool)` once, and keeps a part when a row named `part.by` exists,
`hook_names::declared_spelling(&row.hooks, HookKind::OnAttachment).is_some()` and `row.hook_retain(HookKind::OnAttachment)`. It
is called only when `retained_for_shas` returned something, so a conversation without retained text never pays the manifest load.
There is no "enabled" flag on a capability manifest (section 16, C1): "registered" means the row exists and the retain opt-in is
read from the same fresh load.

### 7.3 `read_attachment`

Input schema gains `"text": {"type": "boolean", "description": "Return the text a capability retained for this attachment instead of the file."}`;
only JSON `true` counts, any other value is read as absent. The description gains: "If a capability retained text for the
attachment, that text is returned when the file itself cannot be read (too large, or a type this model cannot read) or when you
pass text: true (`original` then says "available"). A text read counts toward the four reads per turn."

Flow, replacing the body of `call_with_media` (every step not named is unchanged):

1. Handle string else `NOT_FOUND_TEXT`; `resolve_summary` (NotFound, Ambiguous, Db as today).
2. `parts = visible_parts(retained_for_shas(conversation, [summary.sha256]))`, `None` when empty.
3. Compute `too_large = summary.size > MAX_ATTACHMENT_BYTES`, and `unreadable` from the summary's MIME (image: `!llm.supports_images()`,
   else `!llm.supports_document(mime)`), which needs no bytes.
4. `text == true`: with parts, return the retained result with `original: "available"` (this value means exactly "explicitly requested
   with `text: true`", also for an item that is over 5 MiB or unreadable; `too_large` and `unreadable` are reserved for the fall-back
   cases of steps 5 and 6); without parts, a new fixed error
   `no_retained_text: no text was retained for this attachment` (an explicit request never falls through to the bytes).
5. `too_large`: with parts, the retained result with `original: "too_large"`; without, `TOO_LARGE_TO_READ_TEXT` as today.
6. Otherwise fetch the bytes as today (a blob erased meanwhile is `NOT_FOUND_TEXT`); then if `unreadable`: with parts, the retained
   result with `original: "unreadable"`; without, `cannot_read_text` as today. Keeping the fetch before the `unreadable` refusal
   preserves today's error precedence when there are no parts.
7. A readable item stages media and returns the `attached` result as today, plus `"retained_text_available": true` when `parts` is
   `Some`.

The retained result takes its read slot only when it is about to be returned (section 7.4); a refusal consumes nothing. Shape:

```json
{"handle": "att_…", "name": "<sanitised or null>", "mime": "…", "size": 123,
 "status": "retained_text", "original": "too_large" | "unreadable" | "available",
 "retained_by": ["capability-a", "capability-b"],
 "text": "[retained by capability-a]\n…\n\n[retained by capability-b]\n…"}
```

`text` joins the surviving parts, each as `[retained by <capability>]\n<text>`, separated by a blank line (D5); a single part still
carries its header. `retained_by` lists the surviving capabilities in the same order. `name` goes through
`rich::sanitise_attachment_name` as today. The headers and the JSON envelope are not counted against `RETAIN_MAX_CHARS` (spec-time
note D).

Result guards: the retained result flows through the same guarded built-in dispatch as every `read_attachment` result, so
`on_tool_result` hooks see it, and a guard that opted into `include_content` receives the text (the `attached` result is a label, so
this is new for this status). `persisted_label` returns `None` for `status: "retained_text"` and the turn stores the result text
verbatim (D9). `the_fixed_error_texts_are_exact` gains the new constant.

Budget statement (honest, D6): at the 64k minimum window `render_budget_chars` is 32_000. A single `read_attachment` result of at
most 24_000 characters of text plus the envelope (a few hundred characters) fits that budget when it is the only result of its
assistant message and the text is not escape-heavy. Text full of quotes or newlines grows under JSON escaping and can exceed it. A
group of N results shares one budget (`render` splits it across the group, and parallel tool calls make N > 1 likely). In both
cases `render`'s existing head/tail marker applies and the full row is paged back with `kubeclaw/read_message`, as for any large
tool result. Tests pin a group of one (not elided) and a group of two at 64k (elided, and `read_message` pages it back).

### 7.4 The shared read counter

`crates/coordinator/src/turn/rich.rs` gains

```rust
/// A retained-text read takes one of the turn's read slots without staging media. `false` = the fifth read; state unchanged.
pub(crate) fn take_attachment_read_slot(&mut self) -> bool {
    if self.attachment_reads >= MAX_ATTACHMENT_READS_PER_TURN { return false; }
    self.attachment_reads += 1;
    true
}
```

`add_attachment_document` and `add_attachment_image` are unchanged; all three share `attachment_reads`. A `false` is
`user_bail!(TOO_LARGE_TEXT)` (`attachment_too_large_for_this_turn`). Its wording speaks of size, but the string is pinned by
`the_fixed_error_texts_are_exact` and by existing docs, and it already means "the turn's read budget is spent" for the fifth media
read; the docs say it also covers a fifth text read. `discard_tool_media` refunds only staged media, so a guard that withholds a
retained-text result does not refund its slot (conservative; accepted, section 13).

### 7.5 `list_attachments`

After `attachment_handle::list`, call `retained_for_shas` for the listed shas; only when it returns something, load the manifests
once and apply `visible_parts`. Each item gains `"retained": <bool>`, true when at least one part of that blob's newest-with-text
binding passes D19. Items without retained text read `false` (the key is always present). The description gains "and whether a
capability retained text for each".

## 8. Errors

Retain-specific handling never fails a turn and never changes the `on_attachment` failure policy. (A hook whose response is refused for
other reasons, including the transport ceiling below, fails the turn as `on_attachment` always has.)
- A malformed or unopted `kubeclaw/retain` value is ignored with a `warn` or `debug` (4.3). The hook's injected answer still reaches
  the turn.
- A text over the cap is cut with a marker and a `warn` (4.4); it is not an error and not a refusal.
- `bind_attachments_retained` fails exactly as `bind_attachments` does (`BlobGone` downcasts at the caller); no new failure mode.
- On read: `no_retained_text: no text was retained for this attachment` for an explicit `text: true` with nothing readable; the
  existing refusals otherwise; `attachment_too_large_for_this_turn` for the fifth read.
- A manifest load failure inside `visible_parts` is an infrastructure `Err` (the call fails as an internal error, logged), never a
  silent "no text": a gate that cannot be evaluated does not open.

## 9. Security and privacy

- **Opt-in widens a write.** A capability could otherwise start writing derived, possibly PII-bearing text to the database. The
  opt-in follows `by_handle` and `include_text`: the operator decides per capability, the PUT is logged.
- **Retained text is third-party text read by the model later.** It is the same trust class as hook-injected text today, with
  one improvement: it reaches the model through a tool result, so `on_tool_result` guards see it. A hook can embed a line that looks
  like a `[retained by …]` header; the model is told nothing stronger about such text than about any tool output. Core adds no
  sanitising (model-facing text is passed raw, only NUL is stripped).
- **Never logged.** The text appears in no log line and no audit row; logs carry capability, index, counts.
- **Erasure.** Conversation erase (channel delete, admin `conversation delete`, principal erase through `erase_by_id`) removes the
  text with the binding rows (cascade from `message`). A retraction (`tombstone_row`) deletes the message's binding rows and the
  text with them. Blob GC cannot strand text (a referenced blob is kept, an unreferenced blob has no binding). Not recalled:
  a `retained_text` tool row already persisted, summaries that folded one, a copy the capability itself keeps (there is no
  on-retraction hook), provider-side logs. INSTALL's retention lists say so.
- **Retraction of a resend.** Text retained under an earlier send of the same file survives the retraction of a later send, and is
  returned for the handle (D10, D13).
- **Revocation (D19, D21).** De-opting or removing a capability hides its parts from later reads and from `list_attachments`;
  nothing is deleted; reads by already-open turns that loaded the manifests earlier are unaffected. Text already read into history
  stays.
- **Reads do not recheck `hook_scope` or the invoke grant** (spec-time note C). The only gates are the conversation scope of the
  handle, the `tool:kubeclaw/read_attachment` grant and D19. INSTALL says so.
- **Groups (D20).** Any participant's turn can read text derived from any participant's attachment in the conversation.
- **Size.** 24_000 characters per item bounds TOAST cost per row; there is no per-message or per-conversation total beyond the per-item cap
  and however many attachments one message may carry.

## 10. Test vehicles

`reference/capability-echo/src/main.rs`, `on_attachment_result` (beside `CONSUME_NAME`, `consume-me`):
- the result's `_meta["kubeclaw/retain"]` holds one entry per received attachment whose `name` is `retain-me` or `retain-big`, each
  with its own `index`; other attachments get none. A `retain-me` entry's `text` is `retained <name> <size>`, where `size` is the
  descriptor's `size` (a change from the design's `<len>`, which was ambiguous between bytes and characters); a `retain-big` entry's
  `text` is `"r".repeat(40_000)`;
- `consume-me` is unchanged and does not retain; combining the two triggers is not in the vehicle;
- both work in the inline mode and in `on_attachment_by_handle` (the large-item path), because the trigger is read from the
  descriptor `name` that both paths carry;
- the tool description of the hook (the string near "Triggers: an attachment named `consume-me` is consumed ...") lists the two
  names; unit tests sit beside the `consume-me` one (~line 3284).

`reference/fake-llm` needs no change: `CALL_TOOL:kubeclaw/read_attachment:{"handle":"att_…","text":true}` is the existing directive
(used by `attachment_handles.rs`).

## 11. Docs

Every one of these changes in the implementation. Pinned phrases (below) are kept as prefixes so existing pins still pass, and each
new claim is pinned in the new docs test.

- `docs/capability-author-guide.md`:
  - 5n "Writing an attachment hook": the `hook_config` list (~L1690-1700) gains `retain`; a new paragraph "Retaining text for later
    turns" documents the shape `[{"index": n, "text": "…"}]`, the opt-in, the 24_000-character cap and marker, the capability-name
    order of several parts, that malformed entries are ignored with a warn, and that revocation stops reads only;
  - the sentence "Injected content is not stored in the conversation ..." (~L1750) keeps that wording and gains: "Text you return in
    `_meta[\"kubeclaw/retain\"]` is the exception: it is stored with the attachment."
  - "The hook results are not persisted with the conversation" (~L1781) becomes "... , except text you retain (see "Retaining text
    for later turns")."
  - "Handling an attachment without describing it" (consumed) gains that retain works with consume; and, in the retain paragraph, that retained text counts against the 1 MiB response ceiling and an
    oversized hook response fails the turn (`on_attachment` is fail-closed): send only what you intend to keep;
  - 5e "Attachment handles" (~L712-729): `read_attachment` semantics (`text: true`, the three `original` values, `retained_by`, the
    four-read counter, `retained_text_available`), and that a >5 MiB item is readable only as retained text;
  - L1467 retraction paragraph: the retained copy is deleted with the message, and a resend caveat.
- `docs/capability-server-guide.md`: section 6 hook table row and `hook_config` row (~L83, L96) gain `retain`; L121 "Injected
  content ... not stored" gains the retain exception; L126 keeps "`kubeclaw/read_attachment` results reach `on_tool_result` as a
  label, never the bytes" and appends "; a `retained_text` result reaches it as the retained text".
- `docs/channel-adapter-guide.md` section 4 (~L410-425): "otherwise it reaches the model only as text that a capability's
  `on_attachment` hook returns" gains that a later turn can read text a capability retained, through `read_attachment`; the sentence
  "later turns see just the `[attachment att_...: ...]` label" is unchanged (the label is still all a later turn sees until it reads).
- `docs/INSTALL.md`: "Attachment handles" (~L2560-2576: grants, the "Limitations" line saying `read_attachment` refuses a blob above
  5 MiB, which gains "unless a capability retained text for it"); "Large attachments" (~L2576+); the Retention section (~L1582)
  lists retained text in the erase lists and in "Other retention behaviour" (copies in tool rows and summaries are not recalled;
  a resend caveat; revocation hides, does not delete; groups; reads do not recheck scope or grant); the migration notes for `0065`.
- `docs/ADMIN-API.md` (~L400): the `hook_config` row gains `retain` (boolean, `on_attachment` only, default false) and the PUT
  rejection text.
- `docs/tool-author-guide.md` (~L120): "`read_attachment` refuses items over 5 MiB" keeps that phrase and gains "(text a capability
  retained for the attachment is still returned)".
- `docs/scenario-gaps.md` #4 (the PDF summary scenario) and its summary row: the retained-text gap is closed; the injected-text cap
  stays open.
- `docs/PROJECT-STATE.md`: the handles row (~L321), the limitation at ~L2218-2222, migration `0065`, the risks and follow-ups of
  section 13 and 14.
- `CHANGELOG.md` `[0.1.0]` (the tag does not exist): a "Retained attachment text" entry.
- `crates/proto/schemas/hook-result.schema.json`: `_meta.properties["kubeclaw/retain"]`:
  ```json
  "kubeclaw/retain": { "type": "array", "items": { "type": "object", "required": ["index", "text"], "properties": { "index": { "type": "integer", "minimum": 0 }, "text": { "type": "string" } } }, "description": "kubeclaw/on_attachment only, and only for a capability whose hook_config.retain is true: text to store with each attachment (by descriptor index) for kubeclaw/read_attachment. Malformed entries are ignored." }
  ```
  The `_meta` description enumerating semantics gains the key. The schema is documentation and a pinned contract; runtime reading
  stays lenient (4.3).
- Amendment notes (a dated "Amended 2026-11-08" line, not a rewrite), added wherever a spec states that hook text is not kept; at least:
  `2026-10-23-v2-document-followups.md` 4.3 ("neither is any hook text"), `2026-10-22-v2-inbound-documents.md` 6.3,
  `2026-10-19-v2-attachment-hook-contract.md` section 8, `2026-10-28-v2-attachment-handles.md` A3, A5, A7, A11,
  `2026-10-29-v2-small-interface-items.md` C6, `2026-10-30-v2-conversation-context.md` D15.
- Code comments: the "Injected context is never persisted" comment at Step 7 gains one sentence pointing at this spec for the
  retain exception; the `read_attachment` module header.

Existing docs-pin tests the change touches (greps of `e2e/tests/docs_*.rs` at `429524b3`). None breaks if the pinned substrings stay
as written; the doc edits above are worded so they do:
| Pin | File and line | Pinned phrase | Handling |
|---|---|---|---|
| `docs_attachment_hook_contract` | `e2e/tests/docs_attachment_hook_contract.rs` ~L64 | "Injected content is not stored in the conversation" | stays true; the retain exception is a following sentence |
| same | ~L74 | "The hook results are not persisted with the conversation" | kept as a prefix, then ", except text you retain ..."; the pin is extended to include the exception |
| `docs_attachment_handles` | `e2e/tests/docs_attachment_handles.rs` ~L65 | "`kubeclaw/read_attachment` results reach `on_tool_result` as a label, never the bytes" | kept as a prefix; the sentence adds the `retained_text` carve-out; the pin is extended to include it |
| same | ~L74-75 | "later turns see just the `[attachment att_...: ...]` label" | unchanged; stays true |
| `docs_task_progress_output` | `e2e/tests/docs_task_progress_output.rs` ~L43 | "`read_attachment` refuses items over 5 MiB" | kept as a prefix, then a clause on retained text (`tool-author-guide.md`) |
| `docs_small_interface_items` | `e2e/tests/docs_small_interface_items.rs` ~L42, L101 | "`attachment_too_large_to_read`" | unchanged; still the refusal when nothing was retained |
| `docs_document_followups` | `e2e/tests/docs_document_followups.rs` ~L70-85 | channel guide "later turns see just the label"; `assert!(!channel.contains("but the coordinator never reads one"))` | unchanged |
| `docs_system_prompt_turn_pre_args` | `e2e/tests/docs_system_prompt_turn_pre_args.rs` ~L81 | "Retrieval before the model", "not stored" (author guide retrieval section) | a different section; untouched |
No test pins the phrase "neither is any hook text" (it appears only in the document-followups spec). The new
`e2e/tests/docs_retained_attachment_text.rs` pins the new text (section 12).

## 12. Testing

Unit (no database):
- `crates/store/src/hook_config.rs`: `retain_for_reads_only_an_exact_true_on_on_attachment` (true, false, absent, on every other kind,
  both key spellings); `hook_config_from_db_drops_a_non_boolean_retain_with_a_warn`; the round trip of `retain` through serde.
- `crates/store/src/attachment.rs`: `retained_from_db_is_tolerant` (non-array empty; a member without string `by` or `text`
  skipped; a valid array kept in order).
- `crates/coordinator/src/admin/validation.rs`: `retain_is_only_allowed_on_on_attachment_with_the_exact_text` (both spellings
  accepted on `on_attachment`; every other hook refused with `hook_config retain is only allowed on kubeclaw.on_attachment, not
  {hook}`); `retain_non_boolean_is_a_schema_error`; `widened_retain_only_when_newly_on` (the table of `widened_by_handle`: none,
  bare, off, on, respelled, narrowing).
- `turn/hooks.rs`, the reader matrix for `retained_texts` (each row a separate assertion, each negative paired with a positive):
  - `a_valid_array_is_read_per_index_in_capability_name_order` (two capabilities, two indices);
  - `no_opt_in_is_ignored` (a record with `retain: false` and a perfectly valid value yields nothing, and the `debug` path, not
    `warn`, is taken);
  - `a_non_ok_record_is_never_read` (each `HookOutcome` other than `Ok`);
  - `a_non_array_value_is_ignored_with_a_warn`;
  - `malformed_entries_are_ignored_and_good_entries_kept` (not an object; `index` missing, a string, a float, negative; `index` not
    in `received`; `text` missing or non-string; each next to a good entry that survives);
  - `a_duplicate_index_from_one_capability_keeps_the_first`;
  - `nul_is_stripped_and_an_empty_result_is_skipped`;
  - `the_retain_key_on_another_hook_kind_is_ignored_at_debug`;
  - `retain_key_constant_matches_the_schema_and_the_runtime_string` (drift pin like `consumed`: `RETAIN_META_KEY` equals
    `"kubeclaw/retain"` equals a `hook-result.schema.json` `_meta.properties` key whose type is `array`).
- `turn/hooks.rs`, the cap: `exactly_24000_chars_is_unchanged_with_no_marker`; `one_char_over_is_cut_and_marked_with_n_1`;
  `the_marker_text_is_exact` (`"\n[… 16000 chars not retained …]"` for a 40_000-character part);
  `a_cut_never_splits_a_multibyte_char` (a 3-byte and a 4-byte character at the boundary);
  `earlier_parts_are_kept_whole_and_the_last_is_cut` (two parts, the second cut; `N` counts only cut characters);
  `later_parts_are_dropped_and_counted_in_n` (three parts); `a_budget_spent_exactly_at_a_part_boundary_marks_the_previous_part`;
  `the_marker_is_not_counted_against_the_cap` (stored length is the cap plus the marker's length).
- `turn/mod.rs`: `retained_ord_equals_descriptor_index_for_duplicate_blobs` (a message with the same sha twice and a filtered
  neighbour: `user_row_content`'s sha list position equals `attachment_descriptors`' `index` for every blob), and
  `a_retained_text_for_an_out_of_range_ord_is_ignored` is store-side (below).
- `turn/attachment_tools.rs`:
  - `the_retained_text_result_is_persisted_verbatim_and_only_attached_is_relabelled` (`persisted_label` is `None` for
    `retained_text`, `Some` for `attached`; a `retained_text_available` field on an `attached` result does not change the label);
  - `the_joined_text_headers_each_part` (`[retained by <capability>]`, blank line between parts, a single part still headed);
  - `retained_by_lists_the_surviving_capabilities_in_order`;
  - `the_fixed_error_texts_are_exact` extended with `no_retained_text: no text was retained for this attachment`;
  - `only_json_true_counts_for_text` (`"true"`, `1`, `null` are read as absent);
  - the gate: `a_part_is_visible_only_when_registered_declaring_and_opted_in` over a fixed manifest vector (absent row, row without
    the hook, hook without `retain`, `retain: false`, `retain: true` with both spellings of the hook).
- `turn/rich.rs`: `take_attachment_read_slot_shares_the_counter_with_media_reads` (two media reads plus two text reads reach 4; the
  fifth read of either kind is refused and leaves the state unchanged; it stages no media); `discard_tool_media_does_not_refund_a_text_slot`.
- `crates/proto/tests/schemas.rs`: `hook_result_schema_describes_kubeclaw_retain` (array of objects requiring `index` and `text`);
  `capability_manifest_hook_config_retain_accepts_bool_refuses_string_and_null`.
- `reference/capability-echo`: `an_attachment_named_retain_me_returns_the_retain_meta` (index, text `retained <name> <size>`);
  `retain_big_returns_40000_chars`; `retain_me_by_handle_also_retains`; `consume_me_is_unaffected`; the tool description lists the
  names.

Integration (real Postgres via `kubeclaw_test_support`):
- Store, `crates/store/tests/attachment.rs` and `attachment_handle.rs`:
  - `bind_attachments_retained_writes_the_column_for_the_matching_ord_only` (three bindings, text for ords 0 and 2, `NULL` for 1);
  - `bind_attachments_without_retained_leaves_the_column_null` (the existing signature);
  - `an_out_of_range_retained_ord_is_ignored_and_does_not_fail_the_bind`;
  - `retained_for_shas_takes_the_newest_binding_with_text` (two sends, both with text: the newer wins, `ma.ord DESC` breaks a tie
    inside one message);
  - `the_newest_binding_without_text_falls_back_to_an_older_one_that_has_text` (the D10 spec-time pin: `lookup` still reports the
    newest binding's name and size, `retained_for_shas` returns the older text);
  - `retained_text_in_another_conversation_is_invisible`;
  - `migration_0065_adds_the_nullable_column_with_no_default` (`crates/store/tests/retained_attachment_text.rs`, mirroring
    `migration_0064_adds_both_columns_with_the_documented_defaults` in `parallel_tool_calls.rs`: `information_schema.columns` shows
    `retained`, `jsonb`, nullable, no default);
  - `rows_that_predate_migration_0065_read_no_text` (insert by raw SQL naming no new column).
- Store erasure, `conversation_erase.rs`, `message_retraction.rs`, `retraction_locking.rs`, `principal_erase.rs`:
  - `erasing_a_conversation_removes_retained_text` (the column is gone with the rows; a second conversation holding the same blob
    and its own retained text keeps its text; the blob survives while referenced);
  - `a_principal_erase_removes_the_retained_text_of_every_owned_conversation`;
  - `retracting_a_message_removes_its_retained_text` (`tombstone_row`; the binding rows are gone, `retained_for_shas` is empty);
  - `a_message_stored_already_retracted_keeps_no_text` (`append_user_row` with a matching `pending_retraction` and retained parts);
  - `retraction_of_a_resend_leaves_text_retained_under_the_earlier_send` (D13 accepted limit pinned);
  - `blob_gc_after_the_last_binding_leaves_no_text` (`delete_unreferenced_blobs` is `pub(crate)`, so the test goes through the public
    `retract_message`, which calls it: after the retraction no binding, no text and no blob remain; and a second blob whose binding
    carries text is not removed by the public `sweep_orphaned_blobs`);
  - `retraction_locking` still passes with `retained` populated (lock order unchanged).
- Coordinator, `crates/coordinator/tests/capability_hooks.rs` (hook level) and `read_attachment_turn.rs` (turn level), fake LLM
  and fake capabilities:
  - `a_retaining_hook_with_the_opt_in_stores_text_on_the_user_row` (a real turn; the column holds `[{by, text}]` for the right
    `ord`);
  - `a_hook_without_the_opt_in_stores_nothing_and_the_turn_succeeds` (no opt-in ignored);
  - `malformed_retain_entries_are_ignored_with_a_warn_and_good_ones_stored` (a log-capturing layer asserts the capability name and
    reason are logged and the text is not);
  - `a_refused_turn_stores_nothing` (a closed `on_attachment` that errors, an uncovered large item, an audio check failure, each leaves no
    user row and no `retained` value);
  - `two_capabilities_retaining_one_item_store_two_parts_in_name_order`;
  - `a_text_over_the_cap_is_stored_cut_with_the_marker`;
  - `read_attachment_returns_retained_text_for_a_large_item` (`original: "too_large"`, `retained_by`, `text` headed), and the same
    call before retention (a control turn without the opt-in) is `attachment_too_large_to_read`;
  - `read_attachment_returns_retained_text_for_an_unreadable_mime` (`original: "unreadable"`; with no text, `cannot_read_text`);
  - `text_true_on_a_too_large_item_reports_original_available` (a >5 MiB item with retained text read with `text: true`:
    `original` is `"available"`, not `"too_large"`; the same for an unreadable MIME);
  - `text_true_returns_the_text_of_a_small_readable_item` (`original: "available"`, no media staged) and
    `a_small_readable_item_without_text_true_still_attaches_and_reports_retained_text_available`;
  - `text_true_with_nothing_retained_is_the_fixed_error_not_the_bytes`;
  - `the_newest_binding_without_text_still_serves_the_older_text` (turn level, name and size from the newest);
  - `a_de_opted_capability_is_hidden_from_read_and_list` (turn 1 stores; then the manifest is re-put without `retain`: `text: true`
    errors, a large item is back to `attachment_too_large_to_read`, `list_attachments` says `retained: false`; re-putting with
    `retain: true` restores the read, rows untouched);
  - `a_removed_capability_is_hidden_from_read_and_list`;
  - `revocation_does_not_scrub_history` (a `retained_text` tool row persisted on turn 2 is still in `load_context` after the
    capability is de-opted, and a summary that folded it is unchanged);
  - `the_fifth_read_is_refused_and_text_reads_share_the_counter` (two text reads and two image reads in one turn, then the fifth,
    of either kind, is `attachment_too_large_for_this_turn`);
  - `a_retained_text_result_reaches_on_tool_result_guards_as_text` (an `include_content` guard sees the text; the withheld result
    still stored as the guard's replacement; its slot not refunded);
  - `list_attachments_reports_retained_per_item`;
  - `reads_in_a_group_conversation_return_another_participants_retained_text` (D20 pinned);
  - `render_does_not_elide_a_group_of_one_at_the_64k_window` (a stored 24_000-character retained result, group size 1, window
    64_000: `elided` is `None` and the text is whole);
  - `render_elides_a_group_of_two_at_the_64k_window_and_read_message_pages_it` (two stored 24_000-character retained results in one
    group: the rendered row carries the `chars elided; full content retained as message M` marker AND a `read_message` call for
    that id returns the full text page by page, spec-time note E);
  - `a_hook_that_retains_for_an_unreceived_index_stores_nothing_for_it`;
  - the existing `capability_hooks.rs` and `read_attachment_turn.rs` suites pass unchanged.
- Admin, `crates/coordinator/tests/admin_registry.rs`: `put_accepts_retain_on_on_attachment_and_get_returns_it`;
  `put_refuses_retain_on_another_hook_with_the_exact_text`; `put_refuses_a_non_boolean_retain`; `a_put_that_turns_retain_on_logs_the_
  widening_once` (not on an unchanged re-PUT).

End-to-end (`e2e/tests`, cluster, `ensure_control_plane()`, `--test-threads=1`, the shape of `small_interface_items.rs`: `Suite::start`
with the large-attachment ceiling, capability-echo registered with `by_handle` and, for these tests, `retain`):
- `e2e/tests/retained_attachment_text.rs`:
  - `a_large_pdf_retained_on_turn_one_is_readable_on_turn_two`: upload a PDF above 5 MiB named `retain-me` through `by_handle`;
    turn 2 sends `CALL_TOOL:kubeclaw/read_attachment:{"handle":…}`; the reply contains `retained_text`, `too_large` and
    `retained retain-me <size>` where `read_attachment_refuses_a_large_handle_by_size` today sees
    `attachment_too_large_to_read`;
  - `retain_big_is_truncated_with_the_marker`: a `text/plain` document named `retain-big` (inline: a document of a few bytes is
    far below 5 MiB), the echo registered with `hook_config` `{"kubeclaw.on_attachment": {"mime": ["text/plain"], "retain": true}}`
    (a document reaches a hook only through an explicit `mime` entry; the value mirrors `attachment_hook_contract.rs`'s
    `{"kubeclaw.on_attachment": {"mime": ["audio/*"]}}`); turn 2 sends `CALL_TOOL:kubeclaw/read_attachment:{"handle":…,"text":true}`.
    fake-llm replies `tool result received: <JSON>` (`reference/fake-llm/src/lib.rs`, "tool result received"), so the marker reaches the
    test inside a JSON string, newline escaped as `\n`. The assertions are on `[… 16000 chars not retained …]` (no newline) and on
    the escaped form `\n[… 16000 chars not retained …]`, plus the `original":"available"` fragment, and that the reply holds 24_000 `r`
    characters. The e2e coordinator uses the default `KUBECLAW_CONTEXT_WINDOW_TOKENS` of 200000 (no override in the e2e cluster
    configuration; INSTALL.md env table), so `render_budget_chars` is 200000 / 8 * 4 = 100_000 characters and the 24_000-character
    result is not elided; the reply the test sees is the live tool result in any case, not a rendered history row;
  - `an_unopted_capability_retains_nothing`: the same upload without `retain`; turn 2 is `attachment_too_large_to_read`;
  - `de_opting_the_capability_hides_the_text`: store, then re-PUT the capability without `retain`; the same read is refused again.
- `e2e/tests/docs_retained_attachment_text.rs` (no cluster): the section 11 sentences are pinned on each doc named there
  (the retain shape, the opt-in, the cap and marker, `status: "retained_text"` and the three `original` values, `retained_by`,
  `retained_text_available`, the shared four-read counter, `list_attachments` `retained`, the `[retained by <capability>]`
  header, revocation stops new reads only, reads do not recheck scope or grant, groups, the resend caveat, migration `0065`);
  the amended pinned phrases of the table in section 11; the new error text and the two constants are present in the source.
- Gate wiring: `retained_attachment_text` joins the e2e tier map (`e2e/gate/affected.map` rules for `crates/coordinator/src/turn/*`,
  `crates/store/src/*`, `crates/store/migrations/*`, `reference/capability-echo/*`), a measured line in
  `e2e/gate/baseline-durations.txt`, `docs_retained_attachment_text` in `e2e/gate/no-cluster.txt`, and `e2e/tests/gate_selection.rs`
  (which pins the no-cluster list).
- Existing e2e files that touch the changed surfaces and must still pass: `small_interface_items` (the large-refusal test,
  `read_attachment_refuses_a_large_handle_by_size`), `attachment_handles`, `attachment_hook_contract`, `attachments`,
  `capability_conformance` (echo tool and description list), `parallel_tool_calls` (echo is shared).
- Not covered at e2e: retraction and erase, which need adapter support for retraction and a read of the table; they are pinned at
  store and coordinator integration level, where the rows can be inspected directly. This is stated here rather than skipped.

Per-task test tiers follow the repository convention: the changed packages and reverse dependencies per task (`store`, `proto`,
`coordinator`, `capability-echo`); the migration and the `HookRecord` and `NewUserRow` shape changes are shared foundations, so the
end-of-cycle tier runs the whole workspace plus the feature e2e, the mapped e2e and the smoke set.

## 13. Risks and accepted limits

Accepted:
- **Hook text is capability-authored.** The model reads it later like any tool output; the coordinator does not vouch for it.
- **Revocation hides reads; it does not delete.** A de-opted or removed capability's rows stay until erase or retraction, and are
  restored by re-enabling. Text already read into tool rows or summaries stays (D13, D21).
- **A retraction of a resend does not remove earlier-send text** (D10, D13).
- **Gate failure falls to the newest-with-text binding only.** If the newest binding with text has only parts that fail D19, the item
  has no text even when an older binding's parts would pass. Chosen for a simple, explainable rule.
- **Group conversations share text as they share bytes** (D20).
- **A fifth read is refused with a size-flavoured string** (7.4), pinned by existing tests.
- **A guard-withheld text read keeps its slot** (7.4).
- **Escape-heavy text and parallel batches are elided by `render`** and paged with `read_message` (7.3). 24_000 is a bound on stored
  text, not a promise of whole delivery in every group.
- **No cap on injected (non-retained) hook text.** Unchanged; the IRREDUCIBLE hazard stays a separate gap.
- **No per-message or per-conversation total** beyond the per-item cap and the attachment-count limit.
- **Reads do not recheck `hook_scope` or the invoke grant** (9).
- **One manifest load per read or list that finds text** (a small read of one table); a conversation without retained text pays none.

Follow-ups (recorded in `docs/PROJECT-STATE.md`, none built here):
1. A cap (and typed error) on the text a hook injects into the current turn (scenario-gaps).
2. A per-conversation total for retained text, if a deployment sees abuse.
3. An `on_message_retracted` hook so a capability can drop its own copy.
4. Retaining text for assistant-sent attachments, or from `on_tool_result`.
5. Routing an earlier attachment to a by-handle capability again (no re-invocation of `on_attachment` for an earlier message exists).

## 14. Migrations

One file, `0065_retained_attachment_text.sql` (section 5). The definition there is final.

## 15. Amendments

None yet.

## 16. Spec-time corrections (design assumptions that did not match the tree at `429524b3`)

| # | Design assumption | Tree | Resolution here |
|---|---|---|---|
| C1 | D19: a capability must be "registered, enabled" | `capability_manifest` has no enabled flag (no migration adds one; only the runtime health breaker exists, which is not a registry fact) | "Registered" means the row exists and still declares the hook; "enabled" is dropped. The breaker is not consulted (7.2) |
| C2 | `retained_texts(&records, &rows)` takes the manifest rows | `run_phase_in` loads the rows and drops them; `run_turn_body` holds only the `HookRecord`s | `HookRecord` gains `retain: bool`, set from the snapshotted row at call time; `retained_texts(&records)` (4.2, 4.3) |
| C3 | D11: thread the text through `bind_attachments` | `bind_attachments` has four production callers (`conversation.rs:624`, `task.rs:1227`, `task_group.rs:382`, `attachment.rs:356`) plus tests; only the user-row append needs text | New `bind_attachments_retained`; `bind_attachments` delegates with `&[]` (6) |
| C4 | D12: `persist_user_row` mapping is testable | The content and sha construction is inline in an `async fn` that needs a database | Factored into a pure `user_row_content` (6) |
| C5 | The records are available at `persist_user_row` | `records` and the descriptor indices live inside the `if !owned_blobs.is_empty()` block; `persist_user_row` runs after `on_turn_pre` | The result is hoisted into `retained`, filled at the end of that block, after every refusal (6) |
| C6 | D10': `m.created_at DESC, m.id DESC` is a total order | Two bindings of one blob in the same message share both keys | A trailing `ma.ord DESC` is added; the first two keys are verbatim (D10, 7.1) |
| C7 | D3/D7: strip NUL because TEXT cannot hold it | The column is JSONB, which also refuses U+0000 | Same strip, stated for JSONB (D7) |
| C8 | D9': "reuse TOO_LARGE_TEXT; check its wording fits" | The string `attachment_too_large_for_this_turn` is size-flavoured and pinned by `the_fixed_error_texts_are_exact` and docs | Reused unchanged; docs say it also covers a fifth text read (7.4) |
| C9 | D9': a guard that withholds a result refunds its read | `discard_tool_media` refunds staged media only; a text read stages none | No refund for a withheld text read; accepted (7.4, 13) |
| C10 | D18: GC removes text | Blob GC only collects blobs with no binding, so it never meets text; text leaves with the binding on erase and tombstone | Tests pin that a tombstone-then-GC leaves nothing and that the sweep never collects a blob whose binding carries text (12) |
| C11 | D6'/D8': "marker appended to the part that was cut" for several parts | When the budget is spent exactly at a part boundary no part is "the one that was cut" | The marker goes on the last kept part; later parts are dropped and counted in `N` (4.4) |
| C12 | D19 note: "ReadAttachmentBuiltin and ListAttachmentsBuiltin hold a PgPool" | True for both (`ReadAttachmentBuiltin::new(pool)`, `ListAttachmentsBuiltin::new(pool)`) | Used as written (7.2) |
| C14 | D8' leaves open what `text: true` does with nothing retained | An explicit request must never fall back to the bytes | The fixed error `no_retained_text: no text was retained for this attachment` (7.3 step 4, 8) |
| C15 | D3/D5 do not say what a repeated `index` from one capability means | Two parts for one (capability, index) would break the one-part-per-capability rule | Keep the first, `warn` `duplicate_index` (4.3 rule 5) |
| C16 | D8' `original: "available"` could be read as "the bytes are readable" | A too-large or unreadable item can also be read with `text: true` | `"available"` means only "explicitly requested with `text: true`", whatever the item's size or type (7.3) |
| C13 | Migration number 0064 (design text) | 0064 is `0064_parallel_tool_calls.sql` | `0065_retained_attachment_text.sql` |
