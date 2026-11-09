# v2 inbound-document follow-ups: native delivery, per-document coverage, size errors

Status: approved (auto-develop coherence review, round 3, 2026-10-23). Follows `2026-10-22-v2-inbound-documents.md`.

## 1. Request

"Implement the follow ups" from the inbound-documents cycle:

1. Pass documents to the model in the provider's own format.
2. Check each document individually rather than per kind.
3. Give a specific error when attachments exceed the 8 MiB hook payload limit (today: a generic turn error).

Out of scope: attachment fetch handles (#126, parked by design); hook coverage declarations; OOXML conversion; mapping
provider errors; native audio; migrating current-turn images to the neutral part; unrelated lint cleanups.

Constraint: foundations not features. Core never parses, extracts or converts a document. It forwards bytes to a
provider that declares it can read them, or to a capability that opted in.

## 2. Provider interface

- 2.1 `LlmProvider` gains `fn supports_document(&self, mime: &str) -> bool`, default `false`, so a provider must opt
  in, exactly like `supports_images`.
- 2.2 Provider-neutral part: `{"type":"kubeclaw_document","mime":<mime>,"data":<base64>,"name"?:<sanitised name>}`.
  Core emits it only at the top level of the current turn's user message.
- 2.3 Anthropic: `supports_document` is true for `application/pdf`, `text/plain`, `text/markdown`, `text/csv` and
  `application/json`, and false for the OOXML types.
  - PDF maps to `{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":…}}`.
  - The four text types map to `{"type":"document","source":{"type":"text","media_type":"text/plain","data":<decoded
    bytes, lossy UTF-8>}}`. Lossy decoding is documented: a non-UTF-8 text file reaches the model with replacement
    characters.
  - A `name` becomes `"title"`.
  - `map_neutral_blocks` maps `kubeclaw_document` only at the top level of a user message. Anywhere else (tool_result
    content, assistant message) and for any unsupported MIME it becomes the text `[document omitted]`, so a malformed
    block is never sent.
- 2.4 Current-turn images are unchanged: core still emits Anthropic `image` blocks for them directly.

## 3. Per-document coverage

- 3.1 `HookRecord` records which descriptor indices each capability was sent (`received: Vec<usize>`, from the
  descriptor `index`).
- 3.2 A DOCUMENT is covered when some record that received that document's index answered `Ok` with a non-blank text
  block. This replaces the per-kind `documents_covered`.
- 3.3 Known limitation, documented: one hook's non-blank text covers every document that hook received. The guide
  tells capability authors to return empty or blank text for attachments they did not handle. Non-blank text replaces
  everything the hook received.
- 3.4 Audio is unchanged: per kind (`audio_covered`). Its contract and tests are not touched.

## 4. Native delivery

- 4.1 After the attachment hooks run, in step 7, still before the user row persists:
  1. Audio check (unchanged): uncovered audio gives `AudioTranscriptionUnavailable`.
  2. For each document in index order:
     - covered: the model gets the hook text (as today), not the document;
     - otherwise, if `deps.llm.supports_document(mime)`: marked native;
     - otherwise: `DocumentExtractionUnavailable` (text unchanged).
  3. Native budget (section 5) over the native set: `DocumentTooLargeForModel`.
- 4.2 The native set (blob sha256s) is passed through `build_prompt` to `resolve_attachment_blocks`. That function emits
  `kubeclaw_document` for a native document of the CURRENT message only and the existing placeholder in every other
  case. `supports_document` is the gate in step 7; `resolve_attachment_blocks` only renders the set it is handed.
- 4.3 Current turn only:
  - Native documents are re-sent in every tool-loop iteration of the turn, as current-turn images are.
  - Later turns, and any summary, see the `[attachment: …]` placeholder. The document is not kept, and neither is any
    hook text.
  - If a mid-turn compaction folds the current user message into the summary, the document drops out of later
    iterations of that turn. This is documented and is consistent with the current-turn-only rule.
- 4.4 Deliberate behaviour change (CHANGELOG and guides): a PDF or text document that no hook covers used to be refused
  and never reached the model provider. It is now sent to the provider. The operator's control is an `on_attachment`
  hook whose `mime` filter covers the type. Its text then replaces the document.

## 5. Native budget and estimation

- 5.1 Estimates are a safety bound, not a prediction. The provider's reported count anchors later requests.
  - text document: decoded byte length / 3, rounded up;
  - PDF: `PDF_TOKENS_PER_KIB = 50` × ceil(bytes / 1024).
- 5.2 Budget: the sum of the native estimates must be ≤ `context_window_tokens / 4 − SUMMARY_MAX_TOKENS`, and the sum of
  their base64 lengths must be ≤ 20 MiB. Otherwise the turn fails with `DocumentTooLargeForModel`, before the user row
  persists. Wire text:
  "the documents in this message are too large for the model to read directly; send a smaller document, or ask the
  operator to enable a capability that extracts them".
  Why a quarter of the window: `threshold(W)` is 3W/4, and `choose_cut` keeps an unfoldable tail of up to W/4.
- 5.3 `context::tokens_of` / `block_tokens` recognise `kubeclaw_document` and `document` blocks and use the 5.1
  estimate. They never count base64 by chars/4. `render` leaves document blocks untouched.
- 5.4 The PDF 100-page limit is the provider's to enforce, and its rejection is a generic turn error (documented).

## 6. Hook payload ceiling error

- 6.1 When an `on_attachment` capability's payload exceeds `MAX_INLINE_CONTENT_BYTES`, the turn fails with the typed
  `AttachmentsTooLarge`, mapped to its static wire text:
  "the attachments in this message are too large to send to a capability together; send them in separate messages".
  `on_attachment` is always fail-closed (`row_policy`), so this covers every on_attachment row and every kind (image,
  audio, document). No user row is persisted.
- 6.2 Other hook phases keep their current ceiling behaviour: guards record `NotCalled`, and `on_turn_post` is skipped.
- 6.3 Order of errors: hook run (ceiling error) → audio coverage → document coverage and native marking → native budget.

## 7. Tests

- Unit:
  - `supports_document` defaults to false;
  - Anthropic mapping for PDF and text, including lossy decoding, title, and the omitted cases (unsupported MIME,
    tool_result, assistant);
  - per-item coverage;
  - `resolve_attachment_blocks`: native, placeholder and history cases;
  - `tokens_of` on `[kubeclaw_document 5 MiB, text]` uses the estimator;
  - `render` keeps a document block;
  - budget arithmetic at `MIN_CONTEXT_WINDOW_TOKENS` and 200k;
  - wire texts;
  - a guard-phase ceiling hit is unchanged.
- Integration (`crates/coordinator/tests/attachments_turn.rs` and similar, real Postgres):
  - PDF, no hook, doc-capable fake: the turn completes and the LLM request carries `kubeclaw_document`;
  - same with a fake lacking document support: refused;
  - docx with no hook: refused;
  - a hook covering the PDF: no native block, hook text spliced;
  - two hooks with different filters where the docx is received by nobody: refused even though the PDF is covered;
  - an over-budget document: `DocumentTooLargeForModel`, no user row;
  - two ~5 MiB documents to an `application/*` hook: `AttachmentsTooLarge`, no user row;
  - a near-budget document plus substantial history completes without the irreducible error, including one tool-loop
    iteration.
- e2e (cluster, channel-http):
  - a small PDF with no document hook: fake-llm replies "saw document application/pdf <bytes>";
  - two ~5 MiB documents to the echo capability with an `application/*` filter: the static size text.
- Docs: a pin file `e2e/tests/docs_document_followups.rs`. Run every `e2e/tests/docs_*.rs`.

> **Amended 2026-11-08** (`docs/specs/2026-11-08-v2-retained-attachment-text.md`): text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]`, for a capability whose `hook_config.retain` is true, IS now stored with the attachment (`message_attachment.retained`, migration `0065`) and returned by `kubeclaw/read_attachment`; where this document says hook-derived text is not kept, that now holds for injected text only.
