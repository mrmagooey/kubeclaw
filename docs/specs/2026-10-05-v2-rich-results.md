# KubeClaw v2 — rich results and routing fallback (interface gaps G3 + G8)

STATUS: APPROVED — auto-develop round 2 (round 1 of the independent
coherence review rejected, round 2 approved, 2026-10-05). Base: `v2` @
`e659243f`. Roadmap: `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`
(G3; G8 is folded into this cycle).

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust
tiers, authorization = grants ∩ channel ceiling), the channel-protocol
design (§6.1 of the M2a spec: features are declared at `Register`, the
coordinator never sends what a channel did not declare) and the attachments
spec (`docs/specs/2026-09-27-v2-attachments.md`: blobs are content-addressed
and instance-owned). This spec does not change `authorize()`, the
unverified-ceiling, quota kinds, the workload gateway, or what a capability
or tool is *allowed* to be called. It changes what a tool's *result* can
carry back to the model and to the user.

## 1. Why

The user's aim: *"ensure that the foundational capabilities and interfaces
are designed so that kubeclaw can support a wide range of agentic usage, not
necessarily that rag is built into the product"*, and *"Kubeclaw needs to
have the interfaces designed so that these third party systems can safely be
used by channels and other capabilities, and so that any llm usage required
by the capability can run safely through kubeclaw."*

Today a tool or capability can return only text to the model, and the user
can receive only the model's own text:

- `tool_result_block` (`crates/coordinator/src/turn/mod.rs` ~234-259) keeps
  only the **first** content block's text and stringifies anything else —
  including base64 image data — into the model's `tool_result`. A
  multi-block result silently loses every block after the first; an image
  becomes a wall of base64 text in the prompt.
- `job_result_to_content` (~185-201) passes a registry Job's `Ok` value
  through verbatim, so a non-MCP-shaped result renders as `null`
  (PROJECT-STATE risk 143). Built-ins were fixed in G2 (`mcp_wrap_builtin_result`);
  registry tools were not.
- The LLM message model (`crates/coordinator/src/llm`) is text + `tool_use`
  only; there is no way for a tool's image to reach a vision model.
- `OutboundSink::send_end(turn_id, text, error)` carries no attachments and
  `RegistryOutboundSink` hard-codes `attachments: vec![]`, although the wire
  type `OutboundEnd.attachments` and the `Features.attachments` flag exist.
  A chart a tool produced, or a PDF, cannot reach the user.
- `OutboundEnd` has no field for "the sources the model consulted", so a
  citation-bearing capability (RAG, search) has nowhere to put them for an
  adapter that can render them.
- PROJECT-STATE risk 130: routing never falls back to an older live session.
  A replicated or reconnecting adapter whose newest session ends while an
  older one is healthy buffers every reply until the next `attach`. This is
  a channel-touching defect and is folded in here (roadmap G8).

All of it is *interface*: what tool results may contain, how they reach the
model and the user safely, and how a channel declares it can take them. What
a capability builds on top (citation rendering, a RAG UI, cards) is out of
scope.

## 2. Decisions

| # | Decision |
|---|----------|
| D1 | **One cycle**: tool-result normalisation for the model + outbound attachments + consulted links + G8 routing fallback. |
| D2 | **Audience** (MCP `annotations.audience`): the MODEL sees a block unless the audience is exactly `["user"]`; the USER receives a block iff the audience contains `"user"`; `[]` or `["assistant"]` ⇒ model-only; a user-only block leaves the model a fixed placeholder (§4.3, no tool-supplied text). |
| D3 | **One conversion point.** A single `normalize_tool_content` (§4) is applied to capability results, built-in results and registry-tool Job results alike. A non-conforming Job result gets the G2-style wrap first (closes risk 143). Malformed annotations ⇒ treated as absent (model-only), logged, never a panic. Hook output never yields user-audience blocks (annotations ignored for hooks). |
| D4 | **Model rendering.** All text blocks concatenated in order; images become a provider-neutral `ContentPart::Image { mime, data }`; Anthropic maps it to an `image` block inside `tool_result`; a provider without image support gets a text placeholder; images are MIME-allowlisted, magic-byte checked and size-capped; audio and resource blobs are never inlined (text reference only); base64 never goes into text. On **replay** (later turns' history) a tool-result image collapses to a text placeholder — the image is kept only for the producing turn. |
| D5 | **Outbound attachments.** User-audience blocks are held in memory (bounded by D7) and, on a SUCCESSFUL turn end, stored as blobs OWNED by the turn's channel instance and linked to the persisted assistant message via `message_attachment` (exempt from the orphan sweep; retention = conversation history; conversation/instance deletion cascades the links and the sweep reclaims the bytes); delivered as `AttachmentRef` on `OutboundEnd` only to channels with `Features.attachments`, else one fixed note line appended to the text; adapters fetch through the instance-owned blob server; on error or cancel nothing is stored; a buffered or redelivered `OutboundEnd` references already-linked blobs. `OutboundSink::send_end` gains an attachments parameter. |
| D6 | **MIME trust.** Allowlist `image/png|jpeg|gif|webp`, `audio/mpeg|ogg|wav`, `application/pdf`, `text/plain`; the magic bytes must match the claimed type; SVG, HTML and any mismatch are rejected and replaced by a fixed note (no tool-supplied text). Adapter guide: serve as an attachment with `nosniff`. |
| D7 | **Limits.** 5 MiB per attachment, 10 MiB total per turn, ≤ 10 attachments per turn; a single tool result > 16 MiB decoded is rejected (tool error). The per-instance blob quota will absorb outbound blobs when it lands; until then it is an accepted risk (storage grows across turns, bounded only by the per-turn caps; risks 84/131/145). |
| D8 | **Consulted links.** A new tool-result block `resource_link` `{uri, title}`; carried as `consulted_links` (`repeated Link{uri,title}`) on `OutboundEnd` field 5; `Features.consulted_links = 6`; only from SUCCESSFUL tool calls; `http`/`https` only (else dropped); deduplicated by URI; ≤ 20; the proto comment and the adapter guide say: tool-supplied, UNVERIFIED, not citations, never auto-fetch; adapters without the feature silently do not receive them; no snippet. A malformed link in an otherwise-conforming result drops that link only. |
| D9 | **G8.** Each live session stores its own sender (and features). Promotion happens only among sessions still in the live list AFTER `cancel_sessions` removed revoked ones; `revoke(None)` (instance delete) clears all and promotes nothing; on rotation only survivors (which by construction hold the new hash) can be promoted; the most recently attached survivor is promoted and pending messages are flushed to it. A revoked session is never promoted, even when it is the only other session. |
| D10 | **Docs.** New `docs/channel-adapter-guide.md`; a capability-author-guide section on returning content (audience rule, allowlist, limits, links). |
| D11 | **Vehicles and conformance.** `channel-http` emits attachments and links in its JSON; the conformance harness gains attachment, link and old-adapter (feature not declared) cases. |
| D12 | **Tests** at all three levels with positive controls and mutation checks (§11). |

### Resolutions of details the approved design left open (binding)

| # | Resolution |
|---|------------|
| R1 | **Text blocks and audience.** A `text` block whose audience contains `"user"` is delivered to the user as one `text/plain` attachment (UTF-8, no NUL; counts against the D7 caps); a text block whose audience is exactly `["user"]` is withheld from the model with the placeholder. Text blocks without `"user"` are never delivered (the model's own reply is the user's text channel). |
| R2 | **`resource_link` and audience.** The USER receives a link unless the (well-formed) audience does not contain `"user"`: an absent or malformed audience delivers the link (links are low-risk metadata and most tools are not audience-aware). The MODEL sees a link unless the audience is exactly `["user"]`. This is the one deliberate exception to D2's "user receives iff contains user". |
| R3 | **Embedded `resource` blocks.** `{"type":"resource","resource":{uri,mimeType,text|blob}}`: a `text` payload is model-visible text (audience permitting) and is delivered to the user as `text/plain` only when `mimeType` is absent or `text/plain`; a `blob` payload follows the binary path (§4.4) and is NEVER inlined for the model (placeholder only). |
| R4 | **The blob server has no fetch route today** (`crates/coordinator/src/blob.rs` exposes only `POST /v1/blobs`; the design log's "existing instance-owned blob endpoint" refers to the ownership model, not an existing route). This spec adds `GET /v1/blobs/:sha256` with the same instance credential check (§6.4). |
| R5 | **`send_end` signature.** One new parameter, `rich: OutboundRich { attachments: Vec<AttachmentRef>, consulted_links: Vec<Link> }`, carries both outbound extras (a second parameter for links would make every one of the other 11 sink implementations change twice). Error paths pass `OutboundRich::default()`. |
| R6 | **Model-visible images are bounded too.** Images held in memory for the producing turn are capped at 10 MiB total and ≤ 10 per turn (the D7 numbers); an image over the cap is rendered as its text placeholder, exactly like a replayed image. |
| R7 | **A result with `isError: true` delivers nothing**: no attachments, no links. Its user-audience blocks become the fixed `NOT_DELIVERED_ERROR_TEXT` placeholder for the model; its other blocks render as usual. |
| R8 | **Feature gating lives in the sink.** `RegistryOutboundSink::send_end` reads the instance's declared `Features` at send time; `unwrap_or_default()` on the instance's recorded features is DEFENSIVE ONLY: an instance with none has never attached, so `route_end` answers `UnknownInstance` and nothing is sent either way (the opposite of `send_chunk`'s legacy default, which is unchanged); a channel that registered with `features` absent decodes to all-false, which the (false, false) row of the gating test covers. |
| R9 | **Empty content.** A result whose `content` array is empty renders as the fixed `EMPTY_RESULT_TEXT`; a `content` that is not an array renders as the fixed `MALFORMED_RESULT_TEXT` (replacing today's stringified JSON). |
| R10 | **Link validation (no `url` crate).** `uri` ≤ 2048 bytes, no whitespace, control or Unicode-format characters, prefix `http://` or `https://` (ASCII case-insensitive), a non-empty authority (the text up to the first `/`, `?` or `#`) that contains no `@` (userinfo is the classic display-deception trick). `title` = the block's `title`, else `name`, else `""`; Unicode format characters (category Cf: bidi embeddings/overrides/isolates U+202A–202E and U+2066–2069, zero-width and mark characters U+200B–200F, U+2060–2064, U+FEFF, soft hyphen, the tag block) are REMOVED, other control characters become spaces; truncated to 200 characters. `uri` is rejected if it contains any control, whitespace or Cf character. |
| R11 | **The neutral image block.** In `Message.content` JSON the provider-neutral image part is `{"type":"kubeclaw_image","mime":<m>,"data":<base64>}` (the `kubeclaw_attachment` naming convention of `context.rs`); `llm::ContentPart` is its typed form. The persisted `tool_result` content stays a plain STRING that already carries the image placeholder — so replay needs no logic: history rows never contain image bytes. |
| R12 | **The conformance harness is passive** (it cannot see what an adapter renders). Its new checks prove the adapter survives and stays conformant when handed rich `OutboundEnd`s and that the harness never sends undeclared extras (a harness-side gating function with its own unit test); the rendering proof lives in the reference-adapter integration test, as for streaming today. |
| R13 | **Outbound blob identity.** Identical bytes within one turn are one attachment (deduplicated by SHA-256; first claimed MIME wins). A blob whose `(instance, sha256)` row already exists keeps the stored row's `mime` and `size` (the A5 rule); the `AttachmentRef` reports the stored values. |

## 3. Wire formats

### 3.1 `crates/proto/proto/kubeclaw/channel/v1/channel.proto` — exact diff

```proto
 message Features {
   bool streaming = 1;
   bool attachments = 2;
   bool threads = 3;
   bool reactions = 4;
   uint32 max_message_bytes = 5;
+  // The adapter can render `OutboundEnd.consulted_links`. A coordinator
+  // never sends links to an adapter that did not declare this.
+  bool consulted_links = 6;
 }
```

```proto
+// A web link a tool reported the turn consulted.
+//
+// TOOL-SUPPLIED and UNVERIFIED: the coordinator checks only that `uri` is a
+// well-formed http(s) URL (no whitespace, no userinfo, <= 2048 bytes) and
+// that `title` is at most 200 characters with control characters removed.
+// It does NOT fetch the URL, does NOT check that the page says what the
+// model claimed, and does NOT check that the model used it. A Link is
+// NOT a citation and NOT an endorsement: render it as "links the tools
+// consulted", never as proof of a statement. Adapters must treat `uri` and
+// `title` as untrusted input (escape for the target surface, never
+// auto-fetch, never auto-open, never unfurl without the user's action).
+message Link {
+  string uri = 1;
+  string title = 2;
+}
+
 message OutboundEnd {
   string turn_id = 1;
   string text = 2;
   repeated AttachmentRef attachments = 3;
   Error error = 4;
+  // Links the turn's successful tool calls reported as consulted, at most
+  // 20, deduplicated by uri. Present only for adapters that declared
+  // `Features.consulted_links`. See `Link`: tool-supplied, UNVERIFIED, not
+  // citations.
+  repeated Link consulted_links = 5;
 }
```

`AttachmentRef` is unchanged (`uri` = `blob:sha256:<hex>`, `mime`, `size`,
`sha256`). Every Rust struct literal of `Features` and `OutboundEnd` (25
sites across `crates`, `reference`, `conformance`) gains the new field; the
mechanical fix is a trailing `..Default::default()` (prost types derive
`Default`). Proto3 field additions are wire-compatible: an old adapter
ignores field 5 and field 6 of `Register.features` is `false` for an old
adapter, which is exactly "not declared".

### 3.2 `crates/proto/schemas/tool-result.schema.json` — exact change

Additive and MCP-compatible (`annotations` and `resource_link` are MCP
2025-06 content features). The current schema has no `additionalProperties:
false` on content items, so existing results stay valid; what changes is
that the new members are typed.

```json
        "properties": {
          "type": { "enum": ["text", "image", "audio", "resource", "resource_link"] },
          "text": { "type": "string" },
          "data": { "type": "string" },
          "mimeType": { "type": "string" },
          "uri": { "type": "string" },
          "name": { "type": "string" },
          "title": { "type": "string" },
          "resource": { "type": "object" },
          "annotations": {
            "type": "object",
            "properties": {
              "audience": {
                "type": "array",
                "items": { "enum": ["user", "assistant"] }
              },
              "priority": { "type": "number" }
            }
          }
        },
        "allOf": [
          { "if": { "properties": { "type": { "const": "text" } } },
            "then": { "required": ["text"] } },
          { "if": { "properties": { "type": { "const": "resource_link" } } },
            "then": { "required": ["uri"] } }
        ]
```

The schema is the *tool author's* contract (`conformance/tool` validates a
tool's output against it) and is deliberately strict about `audience` items.
The coordinator's runtime is deliberately lenient (§4.2: malformed ⇒ absent):
it never rejects a result for a malformed annotation.

## 4. Normalisation

### 4.1 Module, types and signature

New file `crates/coordinator/src/turn/rich.rs` (`pub mod rich;` in `turn/mod.rs`).

```rust
/// Everything the turn loop needs from one tool result, in the shape the
/// persisted `tool_result` row and the next prompt use.
pub struct Normalized {
    /// The text the model sees (and the persisted row stores): segments
    /// joined with "\n". Contains image PLACEHOLDERS, never image bytes.
    pub text: String,
    pub is_error: bool,
}

/// One turn's accumulated side outputs. Created empty in `run_turn_body`,
/// filled by `normalize_tool_content`, consumed at the turn's successful end.
#[derive(Default)]
pub struct TurnRichState { /* private fields; accessors below */ }

pub fn normalize_tool_content(
    tool_use_id: &str,
    result: &serde_json::Value,   // MCP-shaped: {"content": [...], "isError": bool}
    state: &mut TurnRichState,
    images_enabled: bool,         // deps.llm.supports_images()
) -> Normalized;

/// Wraps a non-MCP-shaped value as one compact-JSON text block; an
/// already MCP-shaped value (`content` is an array) passes through.
/// (Moved from `turn/mod.rs::mcp_wrap_builtin_result`, behaviour unchanged.)
pub fn wrap_non_mcp(v: serde_json::Value) -> serde_json::Value;

pub struct OutboundBlob   { pub sha256: String, pub mime: String, pub bytes: Vec<u8> }
pub struct ModelImage     { pub mime: String, pub data_b64: String, pub size: usize }
pub struct ConsultedLink  { pub uri: String, pub title: String }
```

`TurnRichState` accessors: `deliveries(&self) -> &[OutboundBlob]`,
`links(&self) -> &[ConsultedLink]`, `model_images(&self) ->
&HashMap<String, Vec<ModelImage>>` (keyed by `tool_use_id`), and
`into_parts(self) -> (Vec<OutboundBlob>, Vec<ConsultedLink>)`.

Callers: `run_turn_body`'s tool loop, once per tool call, on the
`serde_json::Value` that `run_one_tool_call` returns — which is MCP-shaped
for every source because `job_result_to_content` and the built-in arm both
call `wrap_non_mcp`, and the capability arm builds
`{"content": result.content, "isError": result.is_error}`. Every
deny/quota/error literal inside `run_one_tool_call` is already MCP-shaped
text and passes through unchanged. **There is no second conversion point.**
`tool_result_block` becomes `tool_result_block(tool_use_id: &str, text: &str,
is_error: bool)` and no longer inspects a `Value`.

Hook output (`turn/hooks.rs`) does not go through `normalize_tool_content`:
hooks keep returning `call.content` for injection, annotations are never
read, and nothing a hook returns can reach `TurnRichState`.

### 4.2 Algorithm

1. `is_error` fails CLOSED: only an absent `isError` or JSON `false` is success; any other value (string, number, null, object) is an error, so such a result delivers no attachments and no links (R7 applies).
2. `content` not an array ⇒ `Normalized { text: MALFORMED_RESULT_TEXT, is_error }`.
3. Estimated decoded size (sum over `image`/`audio` `data` and `resource.blob`
   of `len/4*3`) > `MAX_RESULT_DECODED_BYTES` ⇒ `Normalized { text:
   RESULT_TOO_LARGE_TEXT, is_error: true }`; nothing is delivered.
4. For each block in order, by `type`, produce one segment (§4.4-§4.6); an
   unknown or missing `type`, or a known type missing a required member ⇒
   segment `UNSUPPORTED_BLOCK_TEXT`.
5. `text` = segments joined with `"\n"`; zero segments ⇒ `EMPTY_RESULT_TEXT`.
   A single text block therefore renders byte-identically to today.

Audience parsing (`parse_audience`): `annotations.audience` absent ⇒
`Absent`; present but not an array of strings ⇒ `Malformed` (logged at
`warn`, Debug-escaped, no block content); else `Set` of the strings
(duplicates and unknown strings are kept in the set, so `["user","admin"]`
is NOT user-only). `Absent` and `Malformed` are both treated as "no
annotation".

### 4.3 Audience matrix

`model` = the block is rendered to the model; `user` = the block is
delivered to the user (subject to `isError`, the caps and the MIME check).

| `annotations.audience` | model sees | user receives | model-visible text when user-only |
|---|---|---|---|
| absent | yes | no | — |
| malformed (not an array of strings) | yes (logged) | no | — |
| `[]` | yes | no | — |
| `["assistant"]` | yes | no | — |
| `["user"]` | **no** | yes | placeholder (below) |
| `["user","assistant"]` (any order, any extra strings) | yes | yes | — |
| `["assistant","admin"]` / unknown strings only | yes | no | — |
| `["user","admin"]` | yes (not exactly `["user"]`) | yes | — |

"User-only" is: the set of strings equals `{"user"}` exactly. `resource_link`
differs only in the "user receives" column for `absent` and `malformed`
(R2): both deliver. A result with `isError: true` delivers nothing (R7).

The user-only placeholder is persisted in the history row BEFORE the turn is known to succeed, so its wording must not claim delivery: it says the content is user-facing (`[user-facing attachment: …]`), which stays true whether or not the turn later errors or is cancelled. It is chosen by what happened to the block:

| outcome | model sees (fixed, §4.7) |
|---|---|
| delivered | `[user-facing attachment: <mime>, <size> bytes]` (`<mime>` is the canonical allowlisted type, `<size>` the decoded byte count) |
| rejected (not allowlisted, magic mismatch, bad base64, empty, > 5 MiB, or a per-turn cap) | `WITHHELD_TEXT` |
| the result had `isError: true` | `NOT_DELIVERED_ERROR_TEXT` |

### 4.4 Binary blocks (`image`, `audio`, embedded `resource.blob`)

`accept_binary(kind, claimed_mime, data)`:

1. `data` and the claimed MIME must both be present strings, else the block is `UNSUPPORTED_BLOCK_TEXT` (a missing required member, §4.2 step 4), not "withheld". Everything from step 2 on that fails is `WITHHELD_TEXT`.
2. `canonical_mime` = trim, ASCII-lowercase, strip any `;parameters`.
3. It must be in `ALLOWED_MIME` (§4.5); `image` blocks need an `image/*`
   type, `audio` blocks an `audio/*` type (`resource` accepts any allowed).
4. Estimated decoded length ≤ `MAX_ATTACHMENT_BYTES` *before* decoding;
   then strict standard-alphabet base64 decode; empty or over-cap ⇒ rejected.
5. `magic_ok(mime, bytes)` (§4.5) must hold.

Accepted ⇒ the block may be delivered and/or shown. For the model:

- an `image/png|jpeg|gif|webp` block that is model-visible, with
  `images_enabled`, within the R6 model-image budget ⇒ the image is stored in
  `TurnRichState.model_images[tool_use_id]` **and** the segment is the image
  placeholder (the persisted text; the current turn additionally gets the
  image part, §5);
- any other model-visible accepted block ⇒ `[image: …]` for images (provider
  lacks support, or over budget) or `[attachment: …]` for audio / PDF /
  text / resource blobs — **bytes never inlined, never base64 in text**;
- a model-visible rejected block ⇒ `WITHHELD_TEXT`.

For the user: if the audience contains `"user"`, `isError` is false and the
block was accepted ⇒ `deliver()` (SHA-256; dedupe within the turn, R13; then
the per-turn caps: `deliveries.len() < MAX_TURN_ATTACHMENTS` and
`delivery_bytes + len <= MAX_TURN_ATTACHMENT_BYTES`; a block that would breach
a cap is refused whole and leaves the state unchanged).

### 4.5 MIME allowlist and magic bytes

| Claimed type | Inline to model | Magic-byte rule (`bytes` is the decoded payload) |
|---|---|---|
| `image/png` | yes | starts with `89 50 4E 47 0D 0A 1A 0A` |
| `image/jpeg` | yes | starts with `FF D8 FF` |
| `image/gif` | yes | starts with `GIF87a` or `GIF89a` |
| `image/webp` | yes | `bytes[0..4] == "RIFF"` and `bytes[8..12] == "WEBP"` (len ≥ 12) |
| `audio/mpeg` | no | starts with `ID3`, or `bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0` |
| `audio/ogg` | no | starts with `OggS` |
| `audio/wav` | no | `bytes[0..4] == "RIFF"` and `bytes[8..12] == "WAVE"` (len ≥ 12) |
| `application/pdf` | no | starts with `%PDF-` |
| `text/plain` | no | valid UTF-8 and no `0x00` byte |

Anything else — in particular `image/svg+xml`, `text/html`,
`application/javascript`, `image/jpg`, `audio/x-wav` — is rejected. The
allowlist is strict string equality on the canonical form (no `image/*`
wildcard). Magic bytes are a *prefix* check, not a content validator
(accepted risk 149); the second line of defence is the adapter guide's
serve-as-attachment-with-nosniff rule.

### 4.6 Links

`resource_link` ⇒ `valid_link_uri(uri)` (R10) else segment
`UNSUPPORTED_BLOCK_TEXT` and the link is dropped (the rest of the result is
unaffected). A valid link: delivered iff `!is_error` and R2's audience rule;
`add_link` deduplicates by exact `uri` string and stops accepting at
`MAX_CONSULTED_LINKS`. Model segment: `[link: <uri>]` unless the audience is
exactly `["user"]`, then `LINK_USER_ONLY_TEXT`.

### 4.7 Constants and fixed strings (verbatim; no tool-supplied text except the validated `uri` in `[link: …]`)

```rust
pub const MAX_ATTACHMENT_BYTES: usize = crate::blob::MAX_ATTACHMENT_BYTES; // 5 MiB
pub const MAX_TURN_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TURN_ATTACHMENTS: usize = 10;
pub const MAX_RESULT_DECODED_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TURN_MODEL_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TURN_MODEL_IMAGES: usize = 10;
pub const MAX_CONSULTED_LINKS: usize = 20;
pub const MAX_LINK_URI_BYTES: usize = 2048;
pub const MAX_LINK_TITLE_CHARS: usize = 200;

pub const RESULT_TOO_LARGE_TEXT: &str = "[tool result rejected: too large]";
pub const MALFORMED_RESULT_TEXT: &str = "[tool result had an unsupported shape]";
pub const EMPTY_RESULT_TEXT: &str = "[no content]";
pub const UNSUPPORTED_BLOCK_TEXT: &str = "[unsupported content block]";
pub const WITHHELD_TEXT: &str = "[attachment withheld: type or size not allowed]";
pub const NOT_DELIVERED_ERROR_TEXT: &str = "[not delivered: the tool reported an error]";
pub const LINK_USER_ONLY_TEXT: &str = "[user-facing link]";
// formats (the placeholders):
//   image_placeholder(mime, size)       "[image: {mime}, {size} bytes]"
//   binary_placeholder(mime, size)      "[attachment: {mime}, {size} bytes]"
//   user_only_placeholder(mime, size)   "[user-facing attachment: {mime}, {size} bytes]"
//   no_attachments_note(n)              "[{n} attachment(s) not shown: this channel does not support attachments]"
//   attachments_undeliverable_note(n)   "[{n} attachment(s) could not be delivered]"   (store failure only)
```

`MAX_ATTACHMENT_BYTES` stays defined once in `blob.rs`; `rich.rs` re-exports
it by `pub use`, not by a second literal. The model-image placeholder
deliberately equals the replay placeholder (R11): the persisted text and the
current turn's text part are the same string.

## 5. Model rendering

### 5.1 `crates/coordinator/src/llm`

```rust
// llm/mod.rs
/// One part of a tool result in the provider-neutral message model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentPart {
    Text(String),
    Image { mime: String, data_b64: String },
}
impl ContentPart {
    /// The `Message.content` JSON form: {"type":"text","text":…} or
    /// {"type":"kubeclaw_image","mime":…,"data":…}.
    pub fn to_block(&self) -> serde_json::Value;
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream>;
    /// Whether this provider can take `kubeclaw_image` parts. Default
    /// `false`: a provider must opt in, so a new provider can never be
    /// handed bytes it cannot read.
    fn supports_images(&self) -> bool { false }
}
```

- `AnthropicProvider::supports_images` ⇒ `true`. `build_request_body` maps,
  inside every `tool_result` block whose `content` is an array, each
  `kubeclaw_image` part to `{"type":"image","source":{"type":"base64",
  "media_type":<mime>,"data":<data>}}` (and leaves every other block
  byte-identical). A `kubeclaw_image` anywhere else is dropped to the text
  placeholder `[image omitted]` rather than sent unmapped.
- `FakeLlm` gains `images: bool` (default `true`) and `FakeLlm::without_images()`;
  `supports_images` returns it. `FakeLlm` keeps recording requests verbatim, so
  tests assert on the neutral part.

### 5.2 Prompt construction and replay

- The persisted `tool_result` block is `{"type":"tool_result","tool_use_id",
  "content": <Normalized.text as a STRING>, "is_error"}` — unchanged shape
  (so `read_message`, `context::extract_text`, `render` and compaction are
  untouched) and it contains image placeholders only. **History rows never
  contain image bytes.**
- `build_prompt` gains `model_images: &HashMap<String, Vec<ModelImage>>`
  (from `TurnRichState`). After `context::render`, a new pure function
  `context::attach_turn_images(rendered: &mut [Message], messages:
  &[StoredMessage], images)` rewrites, for each `Tool`-role row whose
  `tool_result.tool_use_id` is a key of `images`, that block's `content` from
  the string `S` to `[{"type":"text","text":S}, <kubeclaw_image parts…>]`.
  It runs before `context::estimate` so the estimate sees the final shape.
  When `images_enabled` is false `model_images` is empty (nothing was
  collected, §4.4) — the placeholder text is all the provider gets.
- **Replay rule.** The image parts exist only in the in-memory
  `TurnRichState` of the turn that produced them. A later turn loads
  `load_context` from the database, whose rows carry only the placeholder
  string, so the image is gone by construction. (No flag, no rewrite pass.)
  Compaction renders history without images and is unaffected.
- `context::tokens_of` / `image_aware_tokens` / `contains_image_block` price
  a `kubeclaw_image` part at `IMAGE_BLOCK_TOKENS` exactly like an `image`
  block, and recurse into a `tool_result` block's `content` array, so a
  base64 payload never inflates the estimate by its length.

## 6. Outbound attachments

### 6.1 Collection and storage

`TurnRichState.deliveries` (§4.4) is bounded by the D7 caps, so memory per
turn is ≤ 10 MiB of attachment bytes (+ ≤ 10 MiB model-image base64).

At the turn's **successful end** — in `run_turn_body`, at the existing
`if tool_calls.is_empty() { return Ok(final_text) }`, where the final
assistant message has just been persisted with id `assistant_id` — a new
`finish_turn` stores and links every delivery in ONE transaction
(`kubeclaw_store::attachment::store_outbound_attachments`):

```rust
// crates/store/src/attachment.rs
pub struct NewOutboundBlob<'a> { pub sha256: &'a str, pub mime: &'a str, pub bytes: &'a [u8] }

/// Inserts each blob under (`channel_instance_id`, sha256) (dedupe: the
/// existing row's mime/size win, created_at refreshed), then binds them all
/// to `message_id` in order via `bind_attachments` — same transaction, same
/// FOR UPDATE locking, so the orphan sweep can never see them unreferenced.
/// Returns the stored rows in input order. Empty input ⇒ `Ok(vec![])`, no
/// transaction.
pub async fn store_outbound_attachments(
    pool: &PgPool,
    channel_instance_id: &str,
    message_id: i64,
    blobs: &[NewOutboundBlob<'_>],
) -> anyhow::Result<Vec<BlobRow>>;
```

`finish_turn` returns the turn output the caller needs:

```rust
pub struct TurnOutput { pub text: String, pub rich: OutboundRich }
```

`run_turn_body` returns `anyhow::Result<TurnOutput>`; `run_turn` passes
`out.rich` to `send_end`. On any error path (`Err` from `run_turn_body`, a cancelled/preempted turn future that is
dropped before `finish_turn`) **nothing is stored**: the transaction never
began or rolled back, and `TurnRichState` is dropped with the turn. A store failure inside `finish_turn` is NOT an error end (the assistant message is already persisted): it is logged at warn and the reply is delivered as text plus the fixed `attachments_undeliverable_note(n)` ("[{n} attachment(s) could not be delivered]", never the channel-support note), with no `AttachmentRef`s (links still per features).

### 6.2 Ownership, linking, retention, cascade

- **Owner**: the blob row key is `(ctx.channel_instance, sha256)` — the same
  instance-owned key inbound uploads use. There is no cross-instance
  visibility: an identical file produced for two instances is two rows.
- **Link**: `message_attachment (message_id, channel_instance_id, sha256,
  ord)` with `message_id` = the final assistant message and `ord` = delivery
  order. No migration: the table is role-agnostic and its FK to `blob` is
  `ON DELETE RESTRICT`, so a linked blob can never be swept.
- **Retention** = the life of the linking message, i.e. conversation
  history. The orphan sweep (`sweep_orphaned_blobs`, > 1 h unreferenced)
  never touches a linked blob.
- **Cascade**: deleting a conversation (`conversation.channel_instance_id ON
  DELETE CASCADE`, so deleting an instance too) cascades `message` →
  `message_attachment` (`ON DELETE CASCADE`); the now-unreferenced blob rows
  are reclaimed by the next sweep (≤ 1 h of `created_at` age + the next
  upload that triggers it — the existing A7 behaviour, restated, not
  changed).
- **Dedupe with inbound**: a produced file whose bytes equal an earlier
  inbound upload of the same instance reuses that row (R13).

### 6.3 `OutboundSink::send_end` and the sink

```rust
// crates/coordinator/src/turn/mod.rs
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutboundRich {
    pub attachments: Vec<AttachmentRef>,
    pub consulted_links: Vec<kubeclaw_proto::channel::Link>,
}

async fn send_end(
    &self,
    turn_id: &str,
    text: &str,
    error: Option<String>,
    rich: OutboundRich,
) -> anyhow::Result<RouteOutcome>;
```

`RegistryOutboundSink::send_end` (the only gate, R8):

```rust
let features = registry.features(&instance_id).unwrap_or_default(); // none declared
let (attachments, text) = match (rich.attachments.is_empty(), features.attachments) {
    (true, _) => (vec![], text.to_string()),
    (false, true) => (rich.attachments, text.to_string()),
    (false, false) => (vec![], append_note(text, &no_attachments_note(rich.attachments.len()))),
};
let consulted_links = if features.consulted_links { rich.consulted_links } else { vec![] };
```

`append_note(text, note)` = `note` alone when `text` is empty, else
`format!("{text}\n\n{note}")`. The note carries only the attachment COUNT
(a number the coordinator computed), never a file name or MIME type. The sink enforces the error rule itself: when `error` is `Some`, `rich` is replaced by `OutboundRich::default()` before gating, so an error end never carries attachments, links or the note, whatever the caller passed (and `run_turn` passes none).

Features are read at send time. A buffered `OutboundEnd` is queued in the
shape built at that time and redelivered unchanged by `attach` (or by the
G8 flush) — its `AttachmentRef`s name blobs that are already linked (§6.1),
so a late fetch works. Every other `OutboundSink` implementation (the 11
non-production sinks: ten test files including `tests/common`, and the
in-crate `NullSink`) adds the parameter and ignores it; the production
`RegistryOutboundSink` is the only one that acts on it.

### 6.4 Blob fetch route (R4)

`crates/coordinator/src/blob.rs` router gains `GET /v1/blobs/:sha256`:

- Auth is the upload route's: `x-kubeclaw-instance` + `Authorization: Bearer
  <credential>` verified with `verify_channel_credential`; missing/invalid ⇒
  401 with the same bodies as upload, **before any database read of blobs**.
- `:sha256` must match `^[0-9a-f]{64}$`, else 404 (not 400: no format oracle).
- Lookup is `fetch_owned_blob` + `fetch_blob_bytes` under the **credential's
  instance** — never an instance named by the path or a query. Unknown and
  other-instance-owned are the identical `404` with an empty body.
- 200 headers: `Content-Type: <stored mime>`, `Content-Length`,
  `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff`,
  `Cache-Control: private, no-store`. The body is the stored bytes.
- It rides the router's existing request-timeout and concurrency layers (a
  download holds one of the 16 permits for its duration; accepted).

An adapter that received an `AttachmentRef` fetches `GET <blob base>/v1/blobs/<sha256>`
with its own credential and must serve the bytes to the user as an
attachment with `nosniff` (adapter guide §5).

## 7. Consulted links

- Source: only `resource_link` blocks of a tool result with `isError: false`
  (a successful call), under R2's audience rule (§4.6). Collected in
  `TurnRichState.links` in call order, deduplicated by `uri`, ≤ 20 (the 21st
  and later are dropped silently).
- Delivery: `OutboundRich.consulted_links` on a successful turn end, converted
  to `Link { uri, title }`, gated by `Features.consulted_links` in the sink
  (§6.3). An error turn carries none.
- Not persisted: links exist only for the outbound message of the turn that
  produced them (a coordinator restart while the end is buffered loses the
  buffered message as a whole today; restated, not changed).
- No snippet, no fetch, no verification, no relation to which links the
  model's text mentions (accepted risk 144).

## 8. G8 — routing fallback

### 8.1 Data model

```rust
// crates/coordinator/src/channel/registry.rs
struct LiveSession {
    token: Arc<CancellationToken>,
    hash: String,                       // credential hash it verified with
    sender: mpsc::Sender<Reply>,
    features: Features,
}
// InstanceState.sessions: Vec<LiveSession>   (oldest first)
// InstanceState.sender / .cancel / .features stay: they are the CURRENT
// routing slot, i.e. a copy of one live session's sender/token/features.
```

`attach` pushes a `LiveSession` and makes it current (unchanged behaviour),
then drains pending to it.

### 8.2 Promotion algorithm

```rust
/// Called whenever the current routing slot became empty. Picks the most
/// recently attached session still in `state.sessions` whose sender is open,
/// makes it current (sender, cancel, features) and flushes `pending` to it.
/// Returns true if one was promoted.
fn promote(&self, instance_id: &str, state: &mut InstanceState) -> bool
```

Triggers (exactly these three call sites):

1. `cancel_sessions` (shared by `revoke` and `revoke_self`) — **after** its
   `retain` has removed every cancelled session, if the current session was
   among them.
2. `disconnect` — after removing the ending session's entry, if that session
   was current.
3. Nothing else. `attach` never promotes (it installs the newest session
   directly).

Rules (the contract the tests pin):

- **Survivors only.** Candidates are `state.sessions` as it stands *after*
  removal; a cancelled/revoked session is no longer in the list, so it can
  never be promoted — including when it is the only other session
  (`revoke(Some("new"))` with sessions `[old, old]` cancels both ⇒ nothing to
  promote ⇒ routing buffers).
- **`revoke(None)` (instance delete)** cancels every session ⇒ list empty ⇒
  no promotion, `pending` stays buffered.
- **Rotation** `revoke(Some(new))` cancels sessions whose hash ≠ `new`; the
  survivors all hold `new`, so only a new-hash session can be promoted. With
  `[A(new), B(old)]` and B current: B is cancelled, A is promoted.
- **`revoke_self(hash)`** cancels sessions holding `hash`; survivors (other
  hashes) are eligible: they were verified at their own `attach` and are not
  revoked.
- **Most recent first**: `state.sessions.iter().rev()`; a session whose
  `sender.is_closed()` is skipped (its own `disconnect` will remove it), and so
  is one whose token `is_cancelled()` (defence in depth: revoked sessions are
  already out of the list).
- **Flush**: the same drain loop `attach` uses (factored into one helper,
  including the `on_redelivered` hook for redelivered `OutboundEnd`s and the
  `delivered` set bookkeeping).
- Log: `tracing::info!(instance_id, "promoted live channel session")`
  (the e2e waits on this line).
- If nothing is promotable the slot stays empty and routing buffers, as
  before.

### 8.3 Existing tests that encoded risk 130 (updated in the plan)

- `disconnect_in_the_reverse_order_detaches_and_the_stale_token_stays_inert`:
  when B (newest) ends while A is still live, A is now promoted; the t1 reply
  is delivered to A, not buffered for C.
- `rotation_cancels_a_stale_latest_session_and_keeps_an_older_current_one`:
  the surviving older new-hash session receives the next reply
  (`Delivered`), no longer `Buffered`.

PROJECT-STATE risk 130 is rewritten as resolved (§12).

Accepted risks (pre-existing, unchanged by G8): the per-instance `delivered`
dedup set is unbounded. A full session channel during a drain leaves the
overflow queued in order; the next `route` retries it.

## 9. Reference vehicles and conformance

### 9.1 `reference/channel-http`

- `Features`: `attachments` and `consulted_links` come from env
  `KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS` / `KUBECLAW_CHANNEL_DECLARE_CONSULTED_LINKS`
  (default `true`; only the exact value `false` turns them off — the same rule
  as `KUBECLAW_CHANNEL_DECLARE_STREAMING`).
- The terminal SSE event becomes `{"done":true,"text":…}` plus, **only when
  non-empty**, `"attachments":[{"uri","mime","size","sha256"}…]` and
  `"consulted_links":[{"uri","title"}…]`. The adapter does not fetch; a client
  fetches from the blob server itself (the adapter echoes refs).
- The idempotency cache stores the whole terminal payload so a replayed key
  returns the same attachments and links.
- Doc comment on `dispatch`: attachments are only requested when declared; the
  adapter ignores rich fields it did not declare (defence in depth).

### 9.2 `reference/capability-echo` and `reference/fake-llm` (e2e vehicles)

- `capability-echo` gains tool `rich` (`{"kind": "user_png"|"model_png"|"bad_mime"|"link"|"failed_link"}`)
  returning MCP content with annotations/links per kind (§11.3).
- `fake-llm`: when the last message's `tool_result` content is an ARRAY, the
  reply names what it carried: `tool result image <media_type> <decoded_len>
  text: <text>` if an `image` block is present, else the existing text echo.

### 9.3 `conformance/channel`

New public checks (`ALL_CHECKS` grows from 7 to 9):
`ATTACHMENTS_NEGOTIATION` = `"attachments_feature_honoured"` and
`CONSULTED_LINKS_NEGOTIATION` = `"consulted_links_feature_honoured"`. The
final `OutboundEnd` of every harness reply carries one `AttachmentRef` iff the
adapter declared `attachments`, and one `Link` iff it declared
`consulted_links` (`rich_extras_for(&Features)` — pure, unit-tested: nothing
undeclared is ever produced). The checks pass when the stream stayed open
through the send, with the same documented limit as `FEATURE_NEGOTIATION`
(R12). The reference-adapter integration test is the rendering proof: declared
⇒ the keys are present in the SSE `done` event; not declared (env `false`) ⇒
keys absent (the old-adapter case); a `channel-http` unit test proves the
adapter ignores undeclared extras even if a coordinator sent them.

## 10. Documentation

- New `docs/channel-adapter-guide.md` (no adapter guide exists today):
  session protocol, `Register`/`Features` (incl. `consulted_links`), streaming,
  attachments inbound and outbound, `GET /v1/blobs/:sha256`, serve-as-attachment
  with `nosniff`, consulted links as untrusted, verification, multi-session
  routing and promotion, conformance.
- `docs/capability-author-guide.md`: new §5e "Returning content" after §5d
  (audience rule, allowlist, limits, `resource_link`, what the user and the
  model each see, the replay rule).
- `docs/PROJECT-STATE.md`: risks 144-150 (§12), risk 130 rewritten as
  resolved, risk 143 marked resolved, G3/G8 status.
- Roadmap: G3 / G8 status.

## 11. Tests

New shared helpers go in the shared places, never copied:
`crates/coordinator/tests/common/mod.rs` (`RecordingSink`, `rich_deps`,
`seed_capability`, `grant_both`, `tool` — the last two MOVED from
`capability_tools.rs`), `crates/test-support/src/fixtures.rs` (none needed),
`e2e/tests/support/mod.rs` (`ChannelHttpProcess::say_events`).
**Rule for this cycle (lesson of G2, whose live e2e found a rendering bug the
handler-level tests missed): every new or changed tool-result path has a
TURN-LOOP-level test — through `run_turn` + `FakeLlm` asserting on the
recorded `CompletionRequest`s and the sink's recorded `send_end` — in
addition to its pure/unit test.**

### 11.1 Unit
- `rich.rs`: audience matrix table (every row of §4.3, including both-audience,
  `["user","admin"]`, malformed ⇒ absent with a positive control that the same
  fixture with a well-formed audience behaves differently); `parse_audience`;
  `canonical_mime`; `magic_ok` per type, each with a passing and a failing
  fixture (SVG, HTML, `image/jpg`, PNG bytes claimed as JPEG, text with NUL);
  `accept_binary` (bad base64, empty, 5 MiB + 1, kind/mime mismatch);
  caps: 10 attachments pass and the 11th is refused with state unchanged,
  10 MiB total, dedupe by hash; links: scheme filter (`javascript:`,
  `ftp:`, `data:` dropped), `@` in authority dropped, whitespace dropped,
  2048-byte boundary, dedupe, the 21st dropped, title sanitation/truncation;
  a non-boolean `isError` fails closed (string, number, null ⇒ error, nothing
  delivered; absent and `false` deliver); format/bidi characters are stripped
  from link titles and reject a URI; a missing `data`/`mimeType` is
  `UNSUPPORTED_BLOCK_TEXT`;
  `isError` delivers nothing (and the same fixture delivers when not an
  error — positive control); `wrap_non_mcp` (moved tests); every fixed string
  is asserted verbatim; segment joining and `EMPTY`/`MALFORMED`/`TOO_LARGE`.
- `context.rs`: `attach_turn_images` (image attached only to the matching
  `tool_use_id`, text part preserved verbatim, other rows untouched);
  `tokens_of` prices a nested `kubeclaw_image` at `IMAGE_BLOCK_TOKENS`
  (a 1 MB base64 payload does not change the estimate).
- `llm`: `ContentPart::to_block`; `build_request_body` maps `kubeclaw_image`
  inside `tool_result` to an Anthropic `image` block and leaves a plain-string
  `tool_result` byte-identical; a stray `kubeclaw_image` elsewhere becomes
  `[image omitted]`; `FakeLlm::without_images().supports_images()` is false.
- `sink.rs`: feature gating table (attachments × feature, links × feature,
  unknown instance ⇒ none), note text appended exactly (empty-text and
  non-empty-text cases), error end carries nothing, note carries only a count.
- `registry.rs`: the promotion cases of §8.2 (disconnect, rotation, revoke,
  revoke_self, delete, closed-sender skip, revoked-never-promoted, flush +
  `on_redelivered`), plus the two rewritten tests.
- `proto`: `OutboundEnd` / `Features` round trip with the new fields; an
  old-shape `Features` (no field 6) decodes to `consulted_links == false`;
  tool-result schema accepts `annotations`/`resource_link`, rejects a bad
  `audience` item and a `resource_link` without `uri`, still accepts every
  pre-existing valid fixture.

### 11.2 Integration (real Postgres via `kubeclaw_test_support::fresh_db()`)
Store (`crates/store/tests/attachment.rs`): `store_outbound_attachments`
links in one transaction and survives a sweep that deletes an unlinked
control blob; dedupe keeps the stored mime/size; rollback on a failing blob
leaves no `message_attachment` row (positive control: the same call without
the poison blob links); conversation delete cascades the links and the next
sweep reclaims the bytes.

Blob server (`crates/coordinator/tests/blob.rs`): `GET /v1/blobs/:sha256` —
200 with the exact bytes and the four security headers for the owner;
the identical empty 404 for unknown and for another instance's blob
(positive control: that other instance fetches it); 401 without credential;
bad hash shape ⇒ 404.

Turn loop (`crates/coordinator/tests/rich_results.rs`, new; all through
`run_turn` + `FakeLlm` + `RecordingSink`):
- parity: the same MCP content (two text blocks, one image, one user-only
  PNG) returned by a capability, a built-in and a registry Job produce the
  **identical** model-visible `tool_result` text and the identical delivered
  attachment; a non-MCP Job result renders as compact JSON text, not `null`
  (risk 143).
- the model gets an image part (`kubeclaw_image`) for a model-visible PNG in
  the producing turn; the NEXT turn's request (same conversation) carries only
  the placeholder string (replay rule); a provider without images
  (`FakeLlm::without_images()`) gets the placeholder and no part.
- a user-only PNG: the model's request has the `[user-facing attachment: …]`
  placeholder and NO image bytes anywhere; the sink's `send_end` carries
  exactly one `AttachmentRef` whose blob exists, is owned by the channel
  instance, and is linked to the final assistant message.
- `Features.attachments = false` channel (via the real `RegistryOutboundSink`
  over a `ConnectionRegistry`): no attachment on the wire, the exact note
  appended; positive control: the same turn on an attachments-declaring
  channel delivers the ref.
- error turn: a tool delivers a user PNG, then the turn fails (the second LLM
  call errors): the sink sees an error end with an empty `OutboundRich`, and
  `blob`/`message_attachment` hold no outbound row (positive control: the same
  script without the failure links it).
- mismatched MIME (PNG header claimed `image/jpeg`; SVG; HTML) are rejected:
  the model sees `WITHHELD_TEXT`, nothing is stored (positive control: the
  matching PNG is stored).
- caps: 11 distinct user PNGs ⇒ 10 delivered, the 11th withheld; 10 MiB total.
- links: from a successful call delivered; from an `isError` call not
  (positive control in the same turn); `javascript:` dropped; duplicates
  collapse; a channel without `consulted_links` receives none (positive
  control: with it, the same turn delivers).
- hook output with a user-audience image yields no delivery (`capability_hooks`
  fixture, positive control: the same block from a tool call delivers).
- cancel: a turn future dropped before its end stores nothing.
Registry/gRPC (`crates/coordinator/tests/channel_promotion.rs`, new, real
`ConnectionRegistry` + `RegistryOutboundSink` + in-process channels): promotion
on disconnect, on rotation, a revoked session is never promoted (only other
session), delete clears all, buffered replies flush to the promoted session.
Conformance (`conformance/channel/tests/reference_adapter.rs`): both new checks
pass for the reference adapter declared and undeclared; the SSE `done` event
carries the keys when declared and lacks them when not (old-adapter case).

### 11.3 End to end (minikube, existing harness; `e2e/tests/rich_results.rs`)
Through the real `channel-http` adapter, the mock LLM's `CALL_TOOL:`
directive and the real `capability-echo` `rich` tool (`echo__rich`):
1. `user_png`: the reply's `done` event carries one attachment (mime
   `image/png`, the exact sha256 of the fixture) and the fetched bytes equal
   the fixture; DB: the blob row exists, owned by the instance, linked to an
   assistant message; the model's reply text shows the user-only placeholder.
2. `model_png`: the mock LLM replies `tool result image image/png <len>` —
   proof the model received an image part; nothing is delivered to the user.
3. `bad_mime`: the reply carries the `WITHHELD_TEXT`; no attachment; no new blob.
4. `link` ⇒ `consulted_links` in `done`; `failed_link` (a link on an `isError`
   result) ⇒ none (positive control: `link` in step 4).
5. A second adapter instance started with
   `KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS=false` gets the note line instead of
   an attachment (positive control: step 1).
6. G8: two adapter processes on one instance; kill the newer; the coordinator
   logs `promoted live channel session`; a message posted through the older
   adapter gets its reply (pre-G8 it would buffer forever).

### 11.4 Mutation checks (atomic mutate/test/restore; mktemp backup + `cp` restore + `touch`)
1. Make `audience_of` always return `model: true` ⇒ the T2 unit tests
   `the_audience_matrix_matches_the_spec_table` and
   `a_user_only_png_is_delivered_and_the_model_gets_only_the_placeholder` fail,
   and (re-run under the same mutant in Task 6) the turn-loop tests
   `a_user_only_png_is_stored_linked_delivered_and_never_shown_to_the_model` and
   `a_user_only_png_never_reaches_the_model_and_a_model_png_does` fail.
2. Make `magic_ok` return `true` ⇒ the T2 unit tests
   `magic_bytes_accept_the_matching_type_and_reject_every_mismatch` and
   `rejected_binaries_become_the_fixed_note_and_nothing_is_delivered` fail, and
   (re-run in Task 6) the turn-loop test
   `mismatched_and_unsafe_media_are_withheld_and_the_matching_png_is_stored`
   fails. Every mutation is run as a PAIR: the named tests PASS unmutated, then
   FAIL mutated.
3. Keep cancelled sessions in the live list (`retain` closure returns `true`
   for them) ⇒ the "revoked session is never promoted" registry and
   integration tests fail.
4. Remove `&& !is_error` from the link delivery condition ⇒ the
   "links from a failed call" turn-loop test fails.
5. Replace the attachments feature check in the sink with `true` ⇒ the
   "attachments delivered to a channel without the feature" test fails.
6. Bypass `wrap_non_mcp` in `job_result_to_content` ⇒ the Job parity test fails.
7. Drop the per-turn count cap (`>= MAX_TURN_ATTACHMENTS`) ⇒ the cap test fails.
8. Remove the ownership predicate from the blob GET (look up by `sha256`
   alone) ⇒ the cross-instance 404 test fails.
9. Allow `@` in the authority in `valid_link_uri` ⇒ the link-filter unit test fails.
10. Skip `attach_turn_images` ⇒ the "model gets an image part" turn-loop test fails.
11. Put the image's base64 into the persisted placeholder text ⇒ the
    replay-rule test and the placeholder unit tests fail.

## 12. Accepted risks (continue PROJECT-STATE §4 numbering; highest today is 143)

144. **Consulted links are tool-supplied and unverified.** The coordinator
     checks scheme/shape only; a tool can report any http(s) URL and title. A
     link is not a citation and does not prove the model used it. Adapters
     must render with that caveat. Follow-up: citation verification (out of
     scope).
145. **Outbound blobs share the missing upload quota (restates 84/131).**
     Produced attachments are stored for the life of the conversation; storage
     grows across turns bounded only by the per-turn caps (10 MiB, 10 files).
     They will join the per-instance quota when it lands.
146. **A tool-result image is visible to the model only in the turn that
     produced it.** Replay shows a text placeholder; the model cannot
     re-inspect the image in a later turn (it must call the tool again).
     Conscious trade: bounds context-window cost.
147. **Audience is tool-controlled.** A tool that marks a block `["user"]`
     hides it from the model; a tool that marks text `["user"]` makes the user
     receive a `text/plain` file. The coordinator enforces the matrix, not the
     tool's honesty.
148. **Features are evaluated at send time.** A buffered `OutboundEnd`
     redelivered (reconnect or G8 promotion) to a session with different
     features keeps the shape it was built with: an attachment the new session
     cannot render is ignored by it, with no note. Likewise a buffered end keeps
     the gating of the features known at send time: a reconnect with different
     features gets the old gating.
149. **Magic bytes are a prefix check.** A polyglot that starts with a valid
     PNG header passes. Defence in depth is the adapter guide's
     serve-as-attachment + `nosniff` rule and that images are never rendered
     by the coordinator.
150. **Blob fetch is instance-wide, not conversation-scoped.** Any live
     session of an instance (and anyone holding its credential) can fetch every
     blob of that instance by hash. An adapter serving several conversations
     must authorize by conversation itself before handing bytes to a user.
151. **`finish_turn` stores up to 10 MiB per turn even for channels that never
     declared `Features.attachments`.** Blobs are stored and linked before the
     features gate (which only drops the refs from the end), and there is no
     per-principal storage quota yet (links risk 84), so any granted tool can
     grow the database this way. Cheap follow-up: thread the features into
     `finish_turn` and skip storage when the channel cannot render attachments.
152. **A backlog behind a live-but-full session drains only on the next
     route/attach/promotion.** There is no wake when the receiver drains, so
     pending replies queued behind a full channel wait for the next event that
     runs the drain loop.

Risk 130 is **resolved** by G8 (§8) and rewritten in place; risk 143 is
**resolved** (registry Job results are wrapped by `wrap_non_mcp`).

## 13. Out of scope

- Citation verification, snippets, link fetching or reputation.
- Rendering in the matrix, irc or web reference adapters (only `channel-http`
  is extended; the others keep ignoring the new fields).
- A per-instance blob quota (risks 84/131/145).
- Streaming of attachments or partial results; attachments on non-final
  messages; the model creating attachments itself (only tool results do).
- Re-inspectable images across turns (risk 146).
- Changes to `authorize()`, the unverified-ceiling, quota kinds, the workload
  gateway, or capability/tool registration.

## 14. Plan-time corrections

Review-time evolutions of the implementation (the code is authoritative):

- **C1.** A failure storing outbound attachments does not turn the end into an
  error: the text is delivered followed by `[{n} attachment(s) could not be
  delivered]`. Supersedes the §6 error-end behaviour.
- **C2.** The persisted placeholder for a user-only block is
  `[user-facing attachment: {mime}, {size} bytes]`.
- **C3.** `GET /v1/blobs/:sha256` serves `application/octet-stream` when the
  stored mime is outside both `ALLOWED_MIME` and the inbound upload rule.
- **C4.** A non-boolean `isError` fails closed (treated as an error).
- **C5.** Promotion (G8) skips revoked, cancelled and closed sessions; a full
  channel keeps the remaining pending replies in order.
- **C6.** Link URIs also reject backslashes; titles also convert whitespace to
  spaces and drop Unicode format/bidi characters.
- **C7.** C4 now also holds for capability (MCP) tools: the capability client
  parses `isError` fail-closed (only absent or JSON `false` is success); it
  previously coerced a non-boolean to `false` before normalisation.
- **C8.** An image on an `isError` result is never attached for the model (the
  placeholder text only), and `attach_turn_images` attaches only to
  `tool_result` rows persisted in the current turn (id after the turn-start
  boundary), so a reused `tool_use_id` cannot reach an older history row.
- **C9.** When an outbound blob dedupes onto an existing row whose stored mime
  is outside `ALLOWED_MIME` (e.g. an earlier inbound upload), the returned
  `AttachmentRef.mime` is `application/octet-stream`, matching what the blob
  GET serves.
- **C10.** `drain_pending`, on a session channel that closes mid-drain,
  re-queues the unsent message at the front and stops, keeping the backlog
  (instead of discarding it).
- **C11.** The fake-llm reference provider reports an unmeasurable tool-result
  image as an explicit `image:INVALID(<reason>)` marker, never as a plausible
  length or mime.
