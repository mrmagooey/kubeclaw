# v2 inbound document attachments

Status: approved (auto-develop; design coherence review passed in round 2). Roadmap item G5a of the interface-gaps programme.
Date 2026-10-22. Base: v2 after the guard-hooks merge (`cf3e3c07`).

## 1. Problem

A user can send the model an image or a voice note, and a capability can turn it into content (a caption, a transcript) through
`kubeclaw.on_attachment`. A user cannot send a PDF, a spreadsheet or a Word file: the blob upload answers `415` for every type
that is not an image or `audio/*`, and the `on_attachment` argument schema only knows `image` and `audio`. The outbound side
already carries `application/pdf` and `text/plain`, so the asymmetry is a missing inbound interface, not a policy about
documents.

Foundations, not features: core must not read documents. The platform needs a content-free interface that admits a fixed set
of document types, hands their bytes to a capability that asked for them (extraction, indexing, summarising is that
capability's job), and refuses honestly when nothing handled them. No parsing, no RAG and no scanning in core.

## 2. Goals and non-goals

Goals:
- A fixed admitted list of document MIME types on `POST /v1/blobs`.
- One mapping `attachment_kind(mime)` from an admitted MIME to `Image`, `Audio` or `Document`, used by upload and by the turn,
  so no admitted type can be silently skipped.
- A hook block `type: "document"`, a schema rule for it, and opt-in routing: a document reaches only a hook that explicitly
  asked for its MIME.
- Per-kind coverage and a static, actionable refusal when no hook handled the documents.
- Docs, a reference-vehicle change, and tests at unit, integration and e2e level.

Non-goals (stated again in section 8):
- Content sniffing or any validation of the bytes against the declared type (images and audio have none either).
- Native provider document blocks (an Anthropic `document` block). Deferred; not precluded.
- Per-item coverage accounting.
- Attachment fetch handles for tools (#126, parked).
- Any change to the outbound allow-list (`kubeclaw_store::attachment::ALLOWED_MIME`) or to the 5 MiB upload cap.
- An operator-configurable admitted list.

## 3. Admission

### 3.1 The admitted list

`crates/coordinator/src/blob.rs` gains `ALLOWED_DOCUMENT_MIME`, exactly these eight types:

| MIME | Typical content |
|---|---|
| `application/pdf` | PDF |
| `text/plain` | plain text |
| `text/markdown` | Markdown |
| `text/csv` | CSV |
| `application/json` | JSON |
| `application/vnd.openxmlformats-officedocument.wordprocessingml.document` | .docx |
| `application/vnd.openxmlformats-officedocument.spreadsheetml.sheet` | .xlsx |
| `application/vnd.openxmlformats-officedocument.presentationml.presentation` | .pptx |

Matching is exact on the normalised media type (`normalize_mime`: trim, lowercase, drop everything from the first `;`). So
`text/csv; charset=utf-8` is admitted and stored as `text/csv`, and `TEXT/Plain` is stored as `text/plain`. There are no
wildcards: `text/*` and `application/*` are NOT admitted types.

### 3.2 The single kind mapping

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind { Image, Audio, Document }

/// The kind of an ALREADY normalised MIME, or `None` when inbound uploads do not admit it.
pub fn attachment_kind(mime: &str) -> Option<AttachmentKind>;
pub fn mime_allowed(mime: &str) -> bool; // normalise, then attachment_kind(..).is_some()
```

- `Image`: the four `ALLOWED_IMAGE_MIME` types (unchanged).
- `Audio`: any `audio/*` (unchanged).
- `Document`: the eight types of 3.1.

`mime_allowed` is exactly "the normalised MIME has a kind". The turn's `attachment_descriptors` and the audio/document
coverage checks use `attachment_kind`, never a second `starts_with` ladder. A unit test asserts every admitted MIME maps to a
kind. The warn-and-skip branch of `attachment_descriptors` remains only for a legacy stored row whose MIME has no kind.

### 3.3 Types that stay refused (`415`)

`text/html`, `image/svg+xml`, `application/zip`, `application/octet-stream` and `text/javascript` stay `415`, with nothing
stored, as do near-misses (`application/pdfx`, `application/pdf+evil`, `text/plainx`), an empty type and a missing
`Content-Type`. The list is closed on purpose: it admits no type a browser or a script engine treats as active content.

### 3.4 Upload and download

`POST /v1/blobs` behaviour is otherwise unchanged: auth before body, 5 MiB cap, dedupe by SHA-256, `201 {uri, mime, size,
sha256}` with the normalised `mime`. `GET /v1/blobs/:sha256` echoes the stored type when `mime_allowed` or the outbound
`ALLOWED_MIME` knows it (so all eight document types are now echoed, three of them already were via the outbound list) and
otherwise serves `application/octet-stream`. Every download is `Content-Disposition: attachment`, `X-Content-Type-Options:
nosniff`, `Cache-Control: private, no-store`. None of the eight types is renderable-active in a browser under those headers.

## 4. The hook payload

### 4.1 `type: "document"`

`attachment_descriptors` emits, for an attachment whose kind is `Document`, a block of the same shape as image and audio, with
`"type": "document"`:

```json
{ "type": "document", "data": "<base64>", "mimeType": "application/pdf", "index": 0,
  "sha256": "<64 hex>", "size": 12345, "name": "report.pdf" }
```

`index`, `sha256`, `size` and `name` mean what they mean for the other kinds. The 8 MiB inline ceiling
(`MAX_INLINE_CONTENT_BYTES`) applies to what a hook receives, unchanged; a 5 MiB document base64-encodes to about 6.7 MiB and
fits (the compile-time assertion in `blob.rs` already proves it).

### 4.2 Schema

`crates/proto/schemas/hook-on-attachment-args.schema.json`:
- the `type` enum becomes `["image", "audio", "document"]`;
- `allOf` gains the POSITIVE rule: `type` const `document` requires `mimeType` to match `^(application|text)/`.

The positive form is deliberate: a document block can never carry an `image/*` or `audio/*` MIME, without a negative-lookahead
pattern. The existing image and audio rules stay. `crates/proto/tests/schemas.rs` covers it (section 11).

## 5. Opt-in routing

A document is a new data class that existing hooks never consented to receive. A transcription or captioning capability
deployed before this change declares `kubeclaw.on_attachment` with an absent `mime` filter and its server may reject or
mis-handle a type it never expected.

Rule, per capability, for each attachment of the message:
- `hook_config.mime` PRESENT: the attachment is selected iff some filter entry matches its MIME (`type/*` prefix or exact), for
  every kind. Unchanged.
- `hook_config.mime` ABSENT: the attachment is selected iff its kind is `Image` or `Audio`. A `Document` is NEVER selected.

So an absent filter now means "every image and audio attachment" (it used to mean "every attachment", which was the same set
because nothing else was admitted). A document reaches a hook only through an explicit entry: the exact type, `application/*`
or `text/*`. A capability whose selection is empty is not called. `mime_entry_error` already accepts `application/*`; this
spec adds no new filter syntax. Documented consequence: `application/*` receives pdf, json and the three OOXML types, and
`text/*` receives plain, markdown and csv.

Filters only ever see admitted MIMEs, because upload already refused the rest.

## 6. Coverage and the refusal

### 6.1 Per-kind records

`HookRecord` gains `received_document: bool` beside `received_audio`: whether the payload that capability received contained at
least one `Document` block.

`documents_covered(records)` mirrors `audio_covered` exactly: some record with `received_document` and outcome `Ok` has a
`content` array holding at least one `text` block whose text is not blank. An empty reply is the documented "not handled".
Coverage is per KIND and independent: a capability that received audio but no document does not cover documents, and the
reverse.

### 6.2 The refusal

In `run_turn_body`, after `run_attachment_hooks`, in this order:

1. any `Audio` attachment and not `audio_covered`: `AudioTranscriptionUnavailable` (unchanged);
2. otherwise any `Document` attachment and not `documents_covered`: the new `DocumentExtractionUnavailable`.

Both run before the user row is persisted (guard-hooks spec 7.2): a refused message leaves no row in the history, and the model
is never called. When audio AND documents are both uncovered the audio error wins, because its check runs first. When audio is
covered and a document is not, the document error is raised.

`DocumentExtractionUnavailable`'s `Display` is the static wire text, exactly:

```
document attachments need a capability whose on_attachment mime filter covers them; none is enabled
```

It echoes no filename, MIME or capability name. `wire_error_text` maps it next to the audio downcast so it reaches the channel
verbatim as the `turn_error` message (it is not a policy refusal, so `is_refusal` is false and the turn outcome is `failed`,
as for audio). The wording names what the operator or capability author must fix: the opt-in filter.

### 6.3 Splicing

The text a covering hook returns is spliced into the turn's prompt as for images and audio (`injected_content`, one user-role
message per capability, not persisted). The persisted user row keeps the generic placeholder `[attachment: name, mime, N
bytes]` for the document. The model never sees document bytes from core.

## 7. Everything else is unchanged

- Persistence and history: the user row is inserted after `on_attachment` and `on_turn_pre` pass; the stored attachment
  reference carries `mime`, `size`, `sha256`, `name`; historical turns show the placeholder.
- Image blocks: only an `image/*` attachment of the CURRENT turn reaches the model as an image block; a document never does.
- Group and task turns, principal erasure, orphan-blob sweep: type-agnostic, unchanged.
- `on_attachment` stays fixed fail-closed; its budget and `user_message` rules are unchanged.
- Workspace attachments for `needs_workspace` tools take the blob rows as before; a document is just another blob.

## 8. Stated limitations (documented)

- **Per kind, not per item.** One covering hook text satisfies every document in the message, exactly as one transcript
  satisfies every audio file today. A capability that must account for each file puts the `index` or `name` in its text.
- **No content sniffing.** The declared type is attacker-controlled and the bytes are not checked against it, as for images and
  audio. A hook must treat document bytes as untrusted and possibly mis-labelled (a `.pdf` that is an executable, a `.docx`
  that is a zip bomb). The download route never renders them (3.4).
- **No native provider document blocks.** The model sees hook text only. A future provider-native `document` block is a
  separate decision.
- **Fetch handles are parked (#126).** A tool still cannot fetch an attachment; bytes arrive only through the hook.
  *Amended by docs/specs/2026-10-28-v2-attachment-handles.md: a tool or capability declaring `uses.attachments` can now fetch by handle.*
- **Opt-in upgrade effect.** A deployed hook whose filter is `text/*` or `application/*` starts receiving documents when the
  coordinator is upgraded. A deployed hook with an absent filter, or with `audio/*` / `image/*` entries, does not.

## 9. Reference vehicle

`reference/capability-echo` answers `on_attachment` with its proof text only when some block is `image` or `audio`; otherwise it
returns empty content. It gains `document`, so the e2e can drive a document through a real hook: the first line is
`echo attachment <mimeType> <decoded length>` and each block adds `[<index>] name=<name> mimeType=<mime>`, as today. The
conformance kit's C17 sample is unchanged.

## 10. Docs

- `docs/channel-adapter-guide.md` upload contract (~380-408): the accepted-types table gains the eight documents, the
  "Inbound documents are not supported" paragraph is replaced by the new contract (documents are accepted, need a covering
  hook, and the refusal is a `turn_error` with the static text), and the adapter-refusal advice is rewritten.
- `docs/ADMIN-API.md` `POST /v1/blobs` (~677): the `Content-Type` sentence names images, `audio/*` and the eight document
  types.
- `docs/capability-author-guide.md` section 5n (~1558-1640): the `type` row of the block table, the `mime` filter bullet (absent
  filter = images and audio; documents need an explicit entry; `application/*` / `text/*` effect), a "Documents" paragraph
  (opt-in, per-kind coverage, no sniffing, untrusted bytes), the coverage sentence next to "Audio needs a transcript".
- `docs/capability-server-guide.md` (~83, ~102): the `on_attachment` row's `type` and the failure sentence.
- `CHANGELOG.md` `[0.1.0]` (section 12).
- Docs gate `e2e/tests/docs_inbound_documents.rs` (pure file reads, like `docs_guard_hooks.rs`) pins the exact refusal text, the
  eight MIME types, the `"document"` type, the opt-in rule, the limitations, the stale-phrase removals and the CHANGELOG entry.

## 11. Tests

Unit:
- `blob.rs`: every document MIME admitted (plain and with `; charset=utf-8`, mixed case); `attachment_kind` maps every admitted
  MIME to a kind (images, `audio/wav`, each of the eight documents); `mime_allowed` equals "has a kind"; negatives stay refused
  (`text/html`, `image/svg+xml`, `application/zip`, `application/octet-stream`, `text/javascript`, `application/pdfx`,
  `text/plainx`, empty); the existing normalisation tests are updated (`application/pdf; image/png` and `text/plain;
  charset=utf-8` now normalise to admitted types and are moved out of the refused list).
- `hooks.rs`: the filter selection rule (`attachment_selected`): absent filter selects image and audio, never a document;
  `["application/pdf"]`, `["application/*"]`, `["text/*"]` select the right documents; `["audio/*"]` does not select a document;
  `documents_covered` mirrors `audio_covered` (empty text, whitespace, non-text block, `IsError`, a hook that received only
  audio, positive); audio coverage does not cover a document and the reverse.
- `turn/mod.rs`: `attachment_descriptors` emits `type: "document"` for an admitted document and still skips a MIME with no
  kind; real payload validates against the on-attachment schema; `DocumentExtractionUnavailable` wire text is exactly 6.2 and
  is not a refusal.
- `crates/proto/tests/schemas.rs`: a `document` block with `application/pdf` and `text/csv` validates; `document` with
  `image/png` or `audio/wav` is refused; `image` with `application/pdf` stays refused.
- `reference/capability-echo`: a `document` block yields the proof text.

Integration (`crates/coordinator/tests`, real Postgres, `FakeCapability`, `FakeLlm`):
- `blob.rs`: each admitted document type uploads `201` with the normalised stored mime and bytes round-trip on GET with the
  echoed type, `attachment` disposition and `nosniff`; the five negative types stay `415` with nothing stored.
- `attachments_turn.rs`: a PDF with a hook whose filter covers it: the hook receives a `document` block (arguments inspected),
  its text is spliced and the turn completes; a PDF with a hook that has an absent filter: the hook is NOT called and the turn is
  refused with the static text and no user row; a PDF with a covering hook that returns no text: refused; audio uncovered AND
  document uncovered: the audio error wins; audio covered by an audio hook and a PDF not covered: the document error; an image
  plus a PDF with only an image hook (absent filter): refused with the document error.

End to end (`e2e/tests/attachment_hook_contract.rs`, real cluster, channel-http, `capability-echo`):
- A PDF through channel-http with echo declared `kubeclaw.on_attachment` and `hook_config` `mime: ["application/pdf"]`: the
  reply carries `echo attachment application/pdf <len>` and `[0] name=<name> mimeType=application/pdf`.
- The same PDF with echo's plain manifest (absent filter): the done event's `text` is the `Error { code: "turn_error", message:
  "<static text>" }` rendering with the exact 6.2 text.

Docs gate: `e2e/tests/docs_inbound_documents.rs`.

## 12. CHANGELOG

One entry under `[0.1.0]`, "Added": inbound document attachments (the eight types, `type: "document"`, schema, opt-in routing,
per-kind coverage, the refusal text), noting the upgrade effect: a deployed `on_attachment` hook whose `hook_config.mime` filter
is `text/*` or `application/*` starts receiving documents when the coordinator is upgraded, while an absent filter keeps meaning
images and audio only. It also notes that the reference `capability-echo` now answers documents.

> **Amended 2026-11-08** (`docs/specs/2026-11-08-v2-retained-attachment-text.md`): text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]`, for a capability whose `hook_config.retain` is true, IS now stored with the attachment (`message_attachment.retained`, migration `0065`) and returned by `kubeclaw/read_attachment`; where this document says hook-derived text is not kept, that now holds for injected text only.
