# Attachment-hook contract update (#122 #123 #124 #125 #130 #131 #132 #140 #145 #146 #147)

Status: approved direction (user, 2026-10-19): per-hook budget declared in the manifest,
capped at the 30 s request cap (#122); dotted hook-name aliases accepted alongside
`kubeclaw/…`, dotted preferred (#130); opt-in `_meta["kubeclaw/user_message"]` on a hook's
`isError` result, sanitised, capped and labelled (#146). The rest follows the triage
rulings (`docs/specs/2026-10-19-v2-issue-triage-119-171.md` on the batch A branch).
Base: `v2` @ f623c84a; rebased onto v2 after batch A merges, before its gate.
Design input (code map with file:line): scratchpad `triage/b-design-input.md`.

## 1. Hook names (#130)

- The six reserved names gain dotted aliases: `kubeclaw.on_turn_pre`,
  `kubeclaw.on_turn_post`, `kubeclaw.on_attachment`, `kubeclaw.on_principal_disabled`,
  `kubeclaw.on_principal_enabled`, `kubeclaw.on_principal_erased`. Both spellings are valid in
  a manifest's `hooks`; declaring both spellings of the same hook is a 400. A manifest stored with both
  (the CLI seed path skips validation) makes the coordinator call that hook once, using the
  dotted spelling.
- One shared mapping (in the store crate, used by coordinator, store and conformance kit):
  `canonical(name) -> HookKind` and `is_reserved_hook_prefix(name)` for both prefixes.
- Manifests are stored as declared (GET echoes what was PUT). The coordinator calls the
  capability with the spelling the manifest declared.
- Lifecycle outbox enqueue matches either spelling (`hooks && ARRAY[slash, dotted]`). The
  outbox row stores no hook string, so delivery resolves the spelling from the manifest at
  delivery time (it may differ from enqueue time) and calls that; the
  `hook_not_declared` give-up check accepts either spelling.
- Every `kubeclaw/` prefix guard also covers `kubeclaw.`: the model-facing tool filter
  (`turn/tools.rs`), the gateway fence (`gateway/mcp.rs`, security), conformance `is_reserved`.
  The runtime rule: any tool name starting with `kubeclaw.` or `kubeclaw/`, whether or not it is
  one of the six hook names, is dropped from the model's tool list and refused on the gateway's
  `/mcp` with `HookNotCallable`. Tool names are not registered, so nothing changes at PUT.
- Schema hooks enum lists all 12; the pin test ties it to the Rust list.
- Docs: SG and AG show the dotted form first and say `kubeclaw/` remains accepted; SG states
  the `tools/list` rule (a server may omit hook tools from `tools/list`; if listed, the
  coordinator never shows them to the model; hooks are called by name regardless).

## 2. Per-hook configuration (#122, #123) — migration 0048

- New optional manifest field `hook_config`: an object keyed by hook name (either spelling;
  the key must canonicalise to a hook in `hooks`; two keys that canonicalise to the same hook are
  a 400), values objects with:
  - `budget_secs` (integer 1–30) — allowed for the three turn hooks; refused for lifecycle hooks.  - `mime` (array of 1–16 strings, each `type/*` or `type/subtype`) — allowed only for
    `on_attachment`. Entries must be lowercase, with no whitespace, no parameters (`;`) and not
    `*/*`; duplicates are accepted and deduplicated. `type/*` matches any MIME starting with
    `type/`; others match exactly (upload MIME types are already normalised). Absent = every
    attachment (today's behaviour); `[]` is refused.
- Stored as `capability_manifest.hook_config JSONB NOT NULL DEFAULT '{}'` (migration 0048,
  commented like 0046). Schema, Rust types, registry put/get, store row, validation updated.
  Omitted from GET when empty, so existing bodies are byte-identical. The migration comment
  documents the shape. `put_capability`'s change detection (which resets health) includes the
  column, compared as JSONB so key order does not matter.

## 3. Hook execution (`turn/hooks.rs`)

- Each capability's call gets its own timeout: its `budget_secs` for that hook, default 10;
  the phase therefore ends after at most the largest budget among the called capabilities. The
  30 s cap bounds the whole per-capability call (the HTTP client's own timeout applies to each
  request inside it). This is a deliberate behaviour change: today one 10 s timeout for the
  phase discards every result; now a fail-open hook drops only the capability that timed out
  (logged), and the fail-closed `on_attachment` fails the turn if any called capability times
  out (as today). The AG and SG "one 10 s budget for the phase" text and the unit test that pins
  the phase-timeout message change with it. Lifecycle hooks are unaffected.
- The 8 MiB oversize check applies per capability, to the payload that capability receives.
- `on_attachment` payload is built per capability: only the attachments matching its `mime`
  filter; a capability with no matching attachment is not called.
- Hooks are called with `call_tool_with_meta` so the result's `_meta` is available.
  `run_hooks` returns one record per called capability (name, declared hook spelling, whether
  it received an audio attachment, content, `_meta`, outcome).
- #146: when a fail-closed hook returns `isError: true` and its result `_meta` has a string
  `kubeclaw/user_message`, the turn fails with a typed `HookFailed { capability,
  user_message }`. Sanitising: NFC-normalise (`unicode-normalization` is already a
  coordinator dependency), remove control (Cc) and format (Cf) characters, which covers bidi
  overrides and zero-width characters, collapse whitespace, then truncate to 300 characters (not
  bytes). It is shown to the user as `<capability>: <message>`, as plain text: the adapter guide
  says adapters must not render it as markup, and that it is third-party text (it may contain a
  URL). A non-string value, or one empty after sanitising, falls back to the generic text. The
  raw message is never logged above DEBUG; the audit/log record names the capability only.
  Without it the user sees today's generic `turn_error` text. The wire code stays `turn_error`.
  Transport errors, timeouts and oversize results stay generic.

## 4. Attachment payload (#123, #124, #125, #132)

- Each block carries `type`, `data`, `mimeType` (unchanged) plus `index` (position in the
  inbound's attachment list, 0-based), `sha256`, `size` (bytes), and `name` when the inbound
  supplied one (omitted otherwise; two attachments with identical bytes both carry the
  first name, since names are keyed by content hash).
- `type` is derived explicitly: `image/*` → `image`, `audio/*` → `audio`; any other MIME is not
  sent to hooks (logged; unreachable with today's upload allow-list).
- #132 hardening: the payload builder returns an error instead of `unwrap_or_default` for a
  blob missing from the resolved set (an invariant violation fails the turn).
- #124: the turn fails with `AudioTranscriptionUnavailable` when the message has an audio
  attachment and no capability that received an audio attachment returned at least one text
  block with non-whitespace text. An empty `content` (the documented "not handled" reply) does
  not count, so an image captioner that received the audio but returned nothing for it no longer
  satisfies the check.
- Docs say a capability returns empty `content` for attachments it does not handle.

## 5. Hook schemas (#131)

`crates/proto/schemas/hook-on-attachment-args.schema.json`,
`hook-lifecycle-args.schema.json` and `hook-result.schema.json` (MCP content plus the optional
`_meta["kubeclaw/user_message"]`), with `SchemaKind` variants and pin tests that validate the
real builder output (attachment payload, lifecycle outbox arguments) against them.

## 6. Vehicles

- `reference/fake-llm` (#147): when echoing, the message it echoes today (the last trailing user
  message) is echoed with every one of its text blocks joined by newlines, instead of only the
  first. Which message is echoed does not change, and directive/TOOL_TRIGGER detection runs
  exactly as today, before the join, so injected hook text is never treated as a directive.
  `extract_text` (used by PAD/RECALL) is not changed. The plan lists every exact-match `echo:`
  assertion on a turn whose echoed message can have several text blocks, and each must still pass.
- `reference/capability-echo`: declares the dotted spellings; its `on_attachment` reports how many
  attachments it received and, per block, `index`, `name` and `mimeType`; returns empty content
  for non-audio/non-image; and can be told (by an attachment named `fail-user-message`) to return
  `isError` with `_meta["kubeclaw/user_message"]`, and (by an attachment named `sleep-<n>`) to
  sleep n seconds before answering, for the budget test. No other triggers. Keeps answering the
  slash spellings too.

## 7. Conformance kit (#140 hook part)

One opt-in check appended after the last existing check (batch A adds purpose-fence checks;
this one is numbered after them at rebase, and the AG check table and its docs gate change
together): with `--hook kubeclaw.on_attachment` (either spelling), the kit calls the hook with a
built-in sample payload (one small PNG and one short WAV, both under 64 KiB, with every §4 field)
and expects a non-error result whose content is MCP content. SKIP without the flag. Lifecycle-hook
checks are not in this batch (they would need a new lifecycle-purpose token helper). The reserved-name check
accepts both prefixes. The kit's self-test runs once more against capability-echo with the
hook flag.

## 8. Docs (#145)

New AG section "Writing an attachment hook": payload fields, MIME filter, budget, returning
empty content for unhandled attachments, multiple attachments and ordering, error posture,
`kubeclaw/user_message`, what the user sees, one injected message per capability, results not
persisted. SG hook table updated for aliases, `hook_config` and the payload fields. AG conformance
table rows. CHANGELOG `[0.1.0]`.

## 9. Tests

- Unit: name mapping and both-spellings refusal; `hook_config` validation (ranges, hook
  membership, kind restrictions, `[]`); MIME matching; payload fields; sanitise/truncate;
  fake-llm join; echo handlers.
- Integration: registry put/get round trip including `hook_config` and alias echo; lifecycle
  outbox enqueue for a dotted declaration and delivery to the dotted name; hooks with per-capability
  budgets (a slow capability times out without discarding a fast one's result); MIME filter skips a
  capability; audio check per §4; `HookFailed` message reaches the channel `Error`; schema pins.
- Unit/integration additions from review: a capability without a filter receives audio and
  returns `[]` → `AudioTranscriptionUnavailable`; non-string and blank `user_message` fall back to
  the generic text; bidi and zero-width characters are stripped; a manifest that changes spelling
  between lifecycle enqueue and delivery gets the new spelling; a seeded both-spellings manifest is
  called once; duplicate `hook_config` keys after canonicalisation are refused.
- e2e (every test calls `ensure_control_plane()`): an image + audio message with capability-echo
  declared with a dotted `on_attachment` and an audio-only filter (echo reports receiving one
  attachment, the audio, by `name` and `index`), a `fail-user-message` attachment surfacing
  `capability-echo: …` to the channel, a gateway `/mcp` call to `kubeclaw.on_turn_pre` refused like
  the existing `kubeclaw/on_turn_pre` case; a docs gate.

> **Amended 2026-11-08** (`docs/specs/2026-11-08-v2-retained-attachment-text.md`): text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]`, for a capability whose `hook_config.retain` is true, IS now stored with the attachment (`message_attachment.retained`, migration `0065`) and returned by `kubeclaw/read_attachment`; where this document says hook-derived text is not kept, that now holds for injected text only.
