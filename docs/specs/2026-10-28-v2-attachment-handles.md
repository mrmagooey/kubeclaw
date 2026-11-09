# v2 attachment handles: naming, re-reading and fetching a conversation's attachments

Date 2026-10-28. Branch `feat/attachment-handles` off v2 (after the registration-policy merge). Cycle 2 of 4 in the scenario-gaps programme; closes forgejo #126.

## 1. Problem

A user attaches a PDF in one turn and in a later turn says "summarise the PDF I sent earlier". Three gaps stop that, and the same
gaps stop a RAG ingestion-by-upload scenario:

- **The model cannot name an earlier attachment.** The blob and its binding already persist: `blob` rows (Postgres BYTEA, at most
  5 MiB, `crates/store/migrations/0021_attachments.sql`) are bound to messages by `message_attachment`, and the message content keeps
  `kubeclaw_attachment` blocks with sha256, mime, size and name. But `resolve_attachment_blocks` (`crates/coordinator/src/turn/context.rs:531`)
  renders a real image or document part only for the current message. Every earlier block becomes the text
  `[attachment: <name>, <mime>, <size> bytes]` (`context.rs:592-595`), which carries no identifier.
- **The model cannot re-read one.** Nothing returns an older attachment to the model, so "summarise the PDF I sent earlier" fails.
- **Tools and capabilities cannot fetch one.** `GET /v1/blobs/:sha256` (`crates/coordinator/src/blob.rs:387`) accepts a channel credential
  only and sits on the adapter port 9001, which tools and capabilities cannot reach. The `on_attachment` hook sees the current turn,
  inline. A tool Job with `needs_workspace` gets the current turn's attachments only (`docs/specs/2026-09-30-v2-tool-attachments.md`
  A3, A13; `turn/workspace.rs:build_workspace_attachments`), because "no id-reference convention exists for a model to name one".
  A chunking summariser capability therefore cannot reach PDF bytes, and forgejo #126 was parked for that reason
  (`docs/specs/2026-10-19-v2-issue-triage-119-171.md:29`).

This spec adds the id-reference convention: a derived handle, a label that shows it to the model, two built-ins (`read_attachment`,
`list_attachments`), and a workload-gateway route that lets a declared capability or tool fetch the bytes. Storage, schema and
retention do not change.

## 2. Goals and non-goals

Goals:
- Every attachment the model sees carries a stable handle, on the turn it arrives and in all later turns.
- The model can re-read an earlier image or document natively (`read_attachment`) and list the conversation's attachments
  (`list_attachments`).
- A capability or tool that declares `uses.attachments` can fetch, by handle, the bytes of any attachment in the conversation it
  is acting for, and nothing outside that conversation.
- Every fetch is authorised by an existing delegation, quota-counted and audited.

Non-goals:
- A schema migration. Handles are derived from existing rows (A1).
- Uploads above 5 MiB, and the `on_attachment` "consume" flag. Both are cycle 4. (a background tool Job can now spill its final output as a blob: see `2026-10-30-v2-task-progress-and-output.md`)
- Changing the `needs_workspace` frame (A11), retention (A12), or the adapter blob route.
- Per-sender filtering inside group conversations (A8).
- Any summariser, chunker, RAG or PDF-parsing logic. Platform interfaces only.

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| A1 | **Handle = `att_` + the first 12 hex characters of the blob sha256.** It is resolved only against the attachments of the caller's conversation. `resolve` compares `left(sha256, 12) = $prefix` (no `LIKE`) over the DISTINCT sha256 values of that conversation's attachments. A prefix matching two different blobs there is refused `ambiguous_handle`. A file re-sent in the same conversation is one distinct sha256, so it is one row and not ambiguous. | Stable across turns, derivable from existing rows (no migration), short enough for a model to copy. Scoping makes the handle a capability within one conversation, not a global name. Authority comes only through `message_attachment` joined to `message` of the caller's conversation, never through the blob table alone (a blob shared by two conversations of one instance is not reachable from a third). Confidence medium: 48 bits is ample for one conversation, and a collision fails closed. |
| A2 | **Every attachment block the model sees carries its handle.** Current-turn parts get a short text label `[attachment att_xxx: name, mime, N bytes]` next to the native part. Earlier attachments render the same label instead of today's handle-less placeholder. | The model can only refer to what it can name. |
| A3 | **`kubeclaw/read_attachment {handle}` is a built-in that returns the attachment to the model as a native part.** An image becomes a model image part; a document becomes a `kubeclaw_document` part nested inside that tool call's `tool_result`. The Anthropic mapping emits a nested `kubeclaw_document` as a `document` block inside `tool_result.content`, replacing today's `[document omitted]` substitution (`crates/coordinator/src/llm/anthropic.rs:177-203`). There is no hoisting. The `supports_document` gate stays; other providers return an error text. | The Anthropic API accepts `text`, `image`, `document` and `search_result` blocks inside `tool_result.content` (verified 2026-10-28 against the tool-use "handle tool calls" doc, which nests a document block in a tool_result). So "summarise the PDF I sent earlier" works natively with no new turn-loop mechanism and no parallel-call ordering concern. Confidence medium. |
| A4 | **The bytes travel by a side channel, never through an MCP content block.** `read_attachment`'s handler records `{tool_use_id, sha256, mime, bytes}` into the turn's rich state (`TurnRichState.model_documents`, and `model_images` for images). Its MCP result carries only the label and metadata JSON. `normalize_tool_content` is unchanged for every source. | A capability cannot inject a document into the model's context, because the only producer is the built-in. `on_tool_result` hooks see only the label, never 5 MiB of base64. A negative test proves a capability result with any document-like block attaches nothing. |
| A5 | **Bytes live in memory for the producing turn only.** The persisted tool row holds only the neutral label `[attachment att_x: name, mime, N bytes — read in an earlier step]`. Within the producing turn the in-memory part is attached on every loop iteration (as images are today). A later turn sees only the label and may call `read_attachment` again. | This is the replay rule images already follow. Compaction then needs no change: no stored row holds bytes, so `choose_cut` is unchanged and a summary input never contains a media block. |
| A6 | **One per-turn media budget.** The cumulative budget is the existing native document budget (window/4 minus 2048 tokens, and 20 MiB base64), shared by the inbound documents of the turn and all documents `read_attachment` returns in it. At most 4 `read_attachment` media per turn (images and documents share this cap). Images also respect the existing turn cap of 10 images / 10 MiB. Whichever limit binds first refuses the read. A refused read returns the error text `attachment_too_large_for_this_turn` and never a part. The check runs in the built-in/dispatch layer, which has `deps.llm`, the window and the inbound native set, using the existing fits-native-budget helper. | Reuses the inbound rules, so a read cannot grow the context past what an upload could. Explicit and bounded; no silent context growth. |
| A7 | **Type matrix for `read_attachment`.** `image/*` is readable when the provider supports images. The 8 inbound document MIMEs are readable when `supports_document` maps that mime. Anything else (audio, unsupported document types, providers without document support) returns the error text `this model cannot read <mime> directly; pass the handle (att_…) to a tool that can`. | The model is told what to do next: hand the handle to a tool. |
| A8 | **Group (shared) conversations are conversation-wide.** An attachment posted to a conversation is resolvable by a capability acting for any participant of that conversation. Documented as a limitation (section 7). The fetch audit row records the sending message id for attribution. | It was posted to everyone in that conversation, and the model there already saw it on its turn. A per-sender filter needs a `native_identity`-to-principal mapping that adapters may not provide. Confidence low. `conversation.owner_principal` (migration 0045) is NULL for shared conversations and set for verified oidc_jwt non-group ones; the scope in either case is the conversation. |
| A9 | **`kubeclaw/list_attachments {}` lists the conversation's attachments.** The newest 50, each with handle, name, mime, size, sent_at. It returns an empty list when there are none. | Context compaction can drop labels, so the model needs a way to rediscover handles. Cheap and read-only. |
| A10 | **Both built-ins are always offered**, like the other built-ins (`offered_in` is synchronous and `TurnContext` has no attachment flag). They are authorised through the existing built-in path (`authorize_tool` on `tool:read_attachment` and `tool:list_attachments`). Grant seeding and reserved names follow the existing built-in precedent and are tested as theirs are. | Tool-list noise is accepted in exchange for no new gating mechanism. |
| A11 | **Workspace, size and retention are unchanged.** The `needs_workspace` frame stays current-turn-only (spec A3 of the tool-attachments spec keeps "never a model-chosen subset"). Blob size stays at 5 MiB until cycle 4. An attachment is fetchable while its message exists; conversation erasure or message deletion removes it (404). Docs point Jobs that need an older attachment at the gateway route. | Handles cover everything the frame does not. Already correct. |
| A12 | **Gateway route `GET /v1/attachments/:handle`**, authenticated by the existing delegation header. It returns the raw bytes. Section 4.5 has the contract. | The gateway already authenticates capabilities and Jobs on behalf of a principal in a turn. The adapter route `/v1/blobs/:sha256` stays unchanged. |
| A13 | **Declaration: manifest `uses.attachments: true`** on capability and tool manifests. The gateway refuses callers whose manifest lacks it (403 `not_declared`). For tool Jobs the flag also makes the Job receive `KUBECLAW_DELEGATION_TOKEN` and `KUBECLAW_GATEWAY_URL` even with no other `uses.*`. | The same pattern as `uses.embeddings` and `uses.chat`. The operator can see who reads attachments. |
| A14 | **No new grant.** Authorisation beyond declaration is the caller's existing delegation: scope is that delegation's `(channel_instance, conversation_ref)`. Turn-mode and task-mode delegations always carry both (`crates/broker/src/token.rs:447-480`, `turn/delegation.rs`, `gateway/tasks.rs:509`), so background tasks started from a conversation work the same. Service mode never carries them and is refused. | Least new surface, scoped by construction. |
| A15 | **Audit: one `authz_audit` row per fetch.** Principal is the delegation principal; resource `attachment:<channel_instance>:<conversation>:<handle>`; verb `read`; via `capability:<name>` or `tool:<name>`; the sending message id is recorded. Refusals are audited as deny. | Reading a user's files on their behalf must be visible. |
| A16 | **Quota: a new operation `attachment_fetch`.** The route runs in the gateway's ordered pipeline (authn, declared, quota, handler) and counts against the principal's quota bucket for this operation. Default is unlimited like other opt-in buckets, unless the plan finds an existing default convention; follow the gateway's per-operation quota pattern. | Bounds bulk downloads through the same mechanism as every other route. |
| A17 | **Guard hooks.** `read_attachment` results flow through the existing guarded built-in dispatch (`turn/mod.rs:704`), so `on_tool_result` hooks see them (label only, per A4). Gateway fetches by capabilities and Jobs are not hooked; the audit row is their record. | States the coverage honestly rather than implying a hook sees capability downloads. |
| A18 | **Placeholder renames.** The inbound label is `[attachment att_xxx: name, mime, N bytes]`. The outbound binary placeholder in `turn/rich.rs` (`binary_placeholder`) is renamed `[tool file: mime, N bytes]` so the two never share a prefix. | An inbound label and an outbound placeholder that both start `[attachment:` would be ambiguous to the model and to tests. |
| A19 | **No size or count limit beyond the existing ones, and no range support.** The blob is served in one response (at most 5 MiB today). The 1 MiB capability-result cap (`MAX_RESPONSE_BYTES`, `capability/mod.rs:174`) does not apply to gateway downloads. | YAGNI; cycle 4 handles large files. |

## 4. Interfaces

### 4.1 Handle module (coordinator)

```
handle_for(sha256: &str) -> String                       // "att_" + first 12 hex
resolve(conn, conversation_id, handle) -> Result<AttachmentRow, ResolveError>
ResolveError = NotFound | Ambiguous
```

`resolve` validates the shape (`att_` plus exactly 12 lowercase hex characters; anything else is `NotFound`), then selects
`DISTINCT sha256` over `message_attachment` joined to `message` (filtered to the conversation) where `left(sha256, 12) = $prefix`.
Zero rows is `NotFound`; two or more is `Ambiguous`; one joins `blob` for `(mime, size, bytes)`. `AttachmentRow` also carries the
name (from the message content block), the most recent sending message id and its `sent_at`. The channel instance is the
conversation's. A handle that exists only in another conversation is `NotFound`, indistinguishable from an unknown one.

### 4.2 Context labels (`turn/context.rs`)

- Current-turn attachment: the native part (image, or `kubeclaw_document` when the provider supports it) is preceded or followed by
  a text part `[attachment att_xxx: name, mime, N bytes]`.
- Earlier attachments (and any block that did not resolve to a native part): the same label text replaces
  `[attachment: name, mime, N bytes]` (`context.rs:592-595`). Names stay sanitised, with brackets replaced as today.
- The tool row written for a `read_attachment` call holds the label from A5.
- The plan greps for every consumer and test of the old placeholder (the compaction/summariser input path and the tests listed in
  section 6) and updates them. The channel-adapter guide changes only if History returned to adapters contains the label; the plan
  verifies.

### 4.3 Built-ins

`kubeclaw/read_attachment` input schema: `{ "handle": string }`, required.

Result (MCP content is one text item of JSON, metadata only):

```json
{ "handle": "att_0123456789ab", "name": "report.pdf", "mime": "application/pdf", "size": 183422,
  "status": "attached", "label": "[attachment att_0123456789ab: report.pdf, application/pdf, 183422 bytes — read in an earlier step]" }
```

`status` is `attached` when the native part was recorded in the side channel (A4). The model sees the native part nested in this
call's `tool_result` for the rest of the turn.

Error texts (returned as a tool error result, text only, never a part):

| Condition | Text |
|---|---|
| unknown handle in this conversation | `attachment_not_found: no attachment with this handle in this conversation` |
| handle prefix matches two blobs | `ambiguous_handle: more than one attachment matches; use list_attachments` |
| unsupported type or provider (A7) | `this model cannot read <mime> directly; pass the handle (att_…) to a tool that can` |
| per-turn budget or 4-read cap (A6) | `attachment_too_large_for_this_turn` |

`kubeclaw/list_attachments` input schema: `{}`. Result: JSON text, newest first, at most 50:

```json
{ "attachments": [
  { "handle": "att_0123456789ab", "name": "report.pdf", "mime": "application/pdf", "size": 183422, "sent_at": "2026-10-28T09:14:03Z" }
] }
```

An empty conversation returns `{ "attachments": [] }`. A file sent twice appears once (the most recent send's name and `sent_at`).

### 4.4 Side-channel media path and Anthropic mapping

- `read_attachment` writes a `ModelDocument {tool_use_id, sha256, mime, bytes}` into `TurnRichState.model_documents` (or the existing
  `ModelImage` into `model_images`). `normalize_tool_content` is not involved and is unchanged for every source.
- `attach_turn_images` is generalised to `attach_turn_media`. After the context is rendered and before the token estimate, it nests
  `kubeclaw_document` parts (and images, as today) into the `tool_result` row of the producing `tool_use_id`. Because it runs
  before estimation, `block_tokens` and `contains_media_block` price the media and compaction accounting stays correct.
- It runs on every loop iteration of the producing turn, so the part is re-sent each time (section 7). Nothing is persisted.
- `crates/coordinator/src/llm/anthropic.rs:177-203`: a `kubeclaw_document` inside a `tool_result` maps to an Anthropic `document` block in
  `tool_result.content` (PDF as a base64 source; the text types as a text source), where today it becomes `[document omitted]`.
  Images inside `tool_result` are unchanged. A provider without `supports_document` never receives the part (A7).
- Other LLM adapters (`fake.rs` and any other) are grepped for `kubeclaw_document` handling and made consistent: the fake adapter
  records the nested block in the request body it captures.

### 4.5 Gateway route `GET /v1/attachments/:handle`

New module `crates/coordinator/src/gateway/attachments.rs`, registered beside the routes at `gateway/mod.rs:~1003-1032`.

Pipeline (ordered): delegation authn, declared-uses check (`uses.attachments`), quota (`attachment_fetch`), handler.

Success, 200:

| Header | Value |
|---|---|
| `Content-Type` | the stored mime |
| `Content-Length` | the blob size |
| `X-Kubeclaw-Attachment-Name` | the attachment name, RFC 5987-encoded |
| `Cache-Control` | `no-store` |
| `X-Content-Type-Options` | `nosniff` |

The body is the raw bytes, read in one query (an erasure race yields bytes or 404, never a partial body). No range support.

Refusals (JSON error body `{"error": "<code>"}` in the gateway's existing error shape, `gateway/error.rs`):

| Status | Code | When |
|---|---|---|
| 401 | (existing authn codes) | missing, invalid or expired delegation |
| 403 | `no_conversation` | service-mode delegation, or any delegation without `channel_instance` and `conversation_ref` |
| 403 | `not_declared` | the caller's manifest lacks `uses.attachments` |
| 404 | `attachment_not_found` | unknown handle in the delegation's conversation, or one that exists only elsewhere (identical response) |
| 409 | `ambiguous_handle` | the prefix matches two distinct blobs in the conversation |
| (existing) | (existing quota code) | the `attachment_fetch` bucket is exhausted, following the gateway's quota refusal shape |

Every refusal after authn writes a deny audit row (A15). The route does not accept a full sha256: the handle form is the only name.

### 4.6 Manifest and Job env

- `crates/proto/schemas/manifest-tool.schema.json` and the capability manifest schema gain `uses.attachments` (boolean, default false)
  beside the existing `uses.*` booleans. Registration stores it as submitted; the gateway reads it from the registered manifest.
- A tool Job whose manifest sets `uses.attachments` receives `KUBECLAW_DELEGATION_TOKEN` and `KUBECLAW_GATEWAY_URL` even when no
  other `uses.*` is set. The Job spec is otherwise byte-identical to today's (a golden file pins the absent case).
- Capabilities already receive a delegation through the existing identity/delegation mechanism, so for them the flag gates the route
  only.
- Existing registrations read as false and are unchanged.

### 4.7 Quota operation

`attachment_fetch` is added to the gateway's operation list (`gateway/operation.rs`) with the default and bucket behaviour of the
other opt-in operations. The plan names the setting that tunes it if the existing pattern has one.

### 4.8 Audit row shape

```
principal: <delegation sub>
resource:  attachment:<channel_instance>:<conversation_ref>:<handle>
verb:      read
via:       capability:<name> | tool:<name>
decision:  allow | deny
detail:    { message_id: <sending message id>, reason: <refusal code, on deny> }
```

The built-in `read_attachment` and `list_attachments` calls are audited by the existing built-in tool authorisation path
(`tool:read_attachment`, `tool:list_attachments`), not by this row.

### 4.9 Placeholder renames

| Where | Before | After |
|---|---|---|
| inbound, earlier turn (`context.rs:592-595`) | `[attachment: name, mime, N bytes]` | `[attachment att_xxx: name, mime, N bytes]` |
| inbound, current turn | (no label) | `[attachment att_xxx: name, mime, N bytes]` beside the native part |
| `read_attachment` tool row (persisted) | n/a | `[attachment att_x: name, mime, N bytes — read in an earlier step]` |
| outbound binary placeholder (`rich.rs`, `binary_placeholder`) | `[attachment: mime, N bytes]` (plan verifies the current text) | `[tool file: mime, N bytes]` |

## 5. Docs to change

- `docs/capability-author-guide.md:688-691`: remove "Capability tools cannot fetch the user's attachments"; document `uses.attachments`,
  the route, the labels and handles, the error codes, and that the 1 MiB result cap does not apply to downloads. Update the
  worked example for chunked processing.
- `docs/tool-author-guide.md:21,32,268,276`: the workspace is still current-message only; add the gateway route for earlier
  attachments and the `uses.attachments` Job env. Update the wording of the fixed description sentence (spec A12) to mention that
  earlier attachments are fetched by handle; the sentence appended by the product is unchanged unless the plan decides otherwise.
- `docs/capability-server-guide.md` section 6 (hooks): state that gateway fetches are not hooked and that `read_attachment` results
  reach `on_tool_result` as a label.
- `docs/channel-adapter-guide.md`: placeholder format, only if History returned to adapters carries the label.
- `INSTALL.md`: `uses.attachments` in the manifest reference, `attachment_fetch` quota, the group-conversation exposure (A8).
- `docs/specs/2026-09-30-v2-tool-attachments.md`: an amendments note on A3, A12 and A13 (earlier-turn access now exists by handle
  through the gateway; the workspace frame is unchanged).
- `docs/specs/2026-10-19-v2-issue-triage-119-171.md:29`: update the #126 row to resolved by this spec.
- `CHANGELOG.md`: entry under `[0.1.0]` (no tag exists yet). `PROJECT-STATE`: record the cycle, the decisions and the limitations.
- Close forgejo #126 after the merge. ADMIN-API: not applicable (no admin endpoint).

## 6. Testing

### Unit

- `handle_for`: 12 hex, `att_` prefix, deterministic, lowercase.
- Handle shape validation: wrong prefix, wrong length, uppercase, non-hex all map to `NotFound`.
- Prefix resolution on `left(sha256, 12)`; a re-sent file (same sha256, two messages) resolves to one row; two distinct blobs with
  one prefix give `Ambiguous` (constructed with chosen sha256 values).
- Label rendering in `context.rs`: current-turn part plus label; earlier-turn label; names with brackets sanitised.
- `binary_placeholder` renamed; update existing assertions (`rich.rs:962,1028,1485`, `attachments_names.rs:350`,
  `context.rs:1324-1439,1654`) and the summariser input check.
- Anthropic mapping: a nested PDF `kubeclaw_document` becomes a `document` block (base64 source) inside `tool_result.content`; a
  nested `text/plain` document becomes a text source; no `[document omitted]` remains; images in `tool_result` unchanged; a
  provider without `supports_document` receives no document part.
- `attach_turn_media`: nests a document into the right `tool_result` row by `tool_use_id`; runs before the estimate so tokens are
  priced; images still attach as before.
- Budget (A6): an over-budget read is refused with `attachment_too_large_for_this_turn` and nothing is attached; the 5th media
  read is refused; inbound documents count toward the shared budget; images obey the 10 / 10 MiB cap.
- Type matrix (A7): audio and an unsupported document mime return the "cannot read directly" text.
- Side channel (A4): a capability tool result carrying a document-like block, or an image/document block of any shape, attaches
  nothing to `model_documents`; the `on_tool_result` payload for `read_attachment` contains the label and no base64.
- Manifest schema accepts and rejects `uses.attachments` (boolean only); Job spec with the flag carries the two env vars; golden
  Job spec without it is byte-identical.
- Gateway handler units: header set, RFC 5987 name encoding, each error code.

### Integration (real Postgres fixture)

- Gateway route: a turn-mode delegation fetches an attachment sent in an earlier message of the same conversation (bytes,
  `Content-Type`, `Content-Length`, name header all exact).
- Task-mode (background) delegation carrying the originating conversation fetches the same attachment.
- Service-mode delegation: 403 `no_conversation`.
- Manifest without `uses.attachments`: 403 `not_declared`.
- Unknown handle: 404 `attachment_not_found`. Blob shared by conversations A and B in one instance, delegation from conversation C
  that never had it: 404, with a response identical to the unknown-handle case.
- Ambiguous prefix in one conversation: 409 `ambiguous_handle`.
- Pipeline order: not_declared is refused before quota is charged; `attachment_fetch` quota exhaustion refuses.
- Audit rows: allow row has principal, resource, verb, via and sending message id; each refusal writes a deny row.
- Erasure: after conversation deletion the same handle returns 404.
- Built-ins through a turn-loop test: `read_attachment` of an earlier-turn PDF with a provider that supports documents nests the
  document in the request; with a provider without document support it returns the error text and attaches nothing;
  `list_attachments` returns the newest 50 in order and `[]` when none; both are authorised through `authorize_tool` and their
  grants are seeded as the other built-ins' are.
- Guard hooks: an `on_tool_result` hook sees the `read_attachment` label (and not the bytes).
- Compaction over a turn containing `read_attachment` yields a summary input with no media block.
- Context: a message from an earlier turn renders the handle label.

### End to end (cluster)

- A reference capability (and a reference tool with `uses.attachments`) fetches, via the gateway route, an attachment sent in an
  EARLIER turn of the same conversation and returns its sha256 and size; the values match the upload. A second conversation's
  delegation gets 404 for the same handle. The vehicles exercise the interface only; no summarising logic.
- Model-facing path via a fake-llm script: turn 1 sends a PDF; turn 2 the script calls `read_attachment` with the handle from the
  label. The test asserts the fake-llm request body contains a `document` nested in `tool_result.content` for the right
  `tool_use_id`, and that a still-later turn has only the label and no document block.
- E2E tests must call `ensure_control_plane()`; the new tests join the existing tier map in `e2e/gate.sh` (the plan names the
  tier).

## 7. Risks and accepted limitations

- **Group exposure (A8).** In a shared conversation any participant's capability can fetch any attachment posted to that
  conversation, including ones another participant sent. This is accepted: it was posted to everyone in the conversation and the
  model saw it. Mitigation is the audit row, which records the sending message id. A per-sender filter is possible only once
  adapters supply a sender-to-principal mapping.
- **Per-iteration re-send cost (A5).** A document read by `read_attachment` is re-sent to the provider on every loop iteration of
  the producing turn (as images already are). A document of up to 5 MiB can be re-sent many times in a long tool loop. The per-turn
  budget and the 4-read cap bound it; there is no cross-turn cost because nothing is persisted.
- **Service-mode refusal.** Service-mode delegations carry no conversation, so a service-mode workload cannot fetch attachments
  (403 `no_conversation`). That is deliberate scoping.
- **5 MiB cap until cycle 4.** Blobs are limited to 5 MiB and served in one response with no range support. Larger uploads and
  streaming arrive with cycle 4. (a background tool Job can now spill its final output as a blob: see `2026-10-30-v2-task-progress-and-output.md`)
- **Hook coverage.** Gateway downloads by capabilities and Jobs are not seen by `on_tool_result` or guard hooks; the audit row is
  the only record.
- **Handle collisions.** A 12-hex prefix could collide within one conversation; the result is a refusal (`ambiguous_handle`) and
  the model uses `list_attachments`, never a wrong file. Confidence medium.
- **Tool-list noise.** Both built-ins are offered in every conversation, including those with no attachments.
- **Model-copied handles.** A model can mistype a handle; `attachment_not_found` is the result and `list_attachments` is the recovery.
- **`needs_workspace` unchanged.** A Job that needs an older attachment must declare `uses.attachments` and fetch it; the
  workspace frame does not include earlier turns.

> **Amended 2026-11-08** (`docs/specs/2026-11-08-v2-retained-attachment-text.md`): text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]`, for a capability whose `hook_config.retain` is true, IS now stored with the attachment (`message_attachment.retained`, migration `0065`) and returned by `kubeclaw/read_attachment`; where this document says hook-derived text is not kept, that now holds for injected text only.
