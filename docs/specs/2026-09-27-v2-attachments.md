# KubeClaw v2 — Attachments (blob path)

STATUS: PROPOSED (2026-09-27)
Base: `v2` @ `25165c8`. Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (§6.5, §3.1, §6.3). This spec implements §6.5 and amends it where recorded below.

## 1. Why

A gap audit (2026-09-27) found the attachment path orphaned: the proto has been complete since M1 (`AttachmentRef`, `Features.attachments`, `Inbound.attachments`, `OutboundEnd.attachments`), and M2b's `on_attachment` hook is built, fail-closed and unit-tested, but **nothing binds the blob port 9001**. `config.blob_bind` is read and never served, and `Inbound.attachments` is never threaded into the turn (`turn/mod.rs` step 7). No milestone owns it. The user's original request names transcription as an example capability, and transcription needs audio input. This milestone makes attachments arrive, reach the model and reach capabilities, with the narrowest slice that does so.

## 2. Scope

In scope:
- A blob upload server on `blob_bind` (:9001), storage, and GC.
- Threading attachments into the turn: images go to the LLM, and every attachment goes to `on_attachment` hooks.
- One reference channel that uploads (`channel-http`).
- Tests at all three levels.

Out of scope, with the reason for each:
- **Tool `/workspace` materialisation.** T3 cannot reach the coordinator, so this needs a new injection mechanism, such as an init container fed by the coordinator or a per-turn volume. That is a separate design; see risk R3.
- **Outbound attachments** (`OutboundEnd.attachments`). No provider path produces files today.
- **Matrix media download.** The vehicle principle applies: one channel exercises the interface, and Matrix media is adapter glue over existing seams.
- **Multipart upload, content sniffing, and PDF/document blocks.** YAGNI.

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| A1 | **Storage is Postgres `bytea`, not a PVC** (amends §6.5's "streams straight to a PVC"). | A PVC is RWO: it pins the coordinator to one node and makes multi-replica impossible. It also needs a second GC system kept in sync with the DB. `bytea` reuses the only datastore the coordinator already reaches, and GC is one SQL sweep in the same database (A7). The cost of `bytea` is buffering one object in memory. That cost is bounded by A2's 5 MiB ceiling, which is set by what the consumers (the LLM image block and MCP inline content) can accept. |
| A2 | **Attachment size ceiling = 5 MiB raw per attachment (`MAX_ATTACHMENT_BYTES = 5 * 1024 * 1024`), independent of `Features.max_message_bytes`** (amends §6.5's "capped by `max_message_bytes`"). A compile-time assertion checks that its base64 size plus a 64 KiB JSON envelope stays under `hooks::MAX_INLINE_CONTENT_BYTES` (8 MiB). The upload is read with that limit enforced while streaming: the body is rejected with 413 as soon as it exceeds 5 MiB, not after buffering it. | M2b already ruled that `max_message_bytes` is the inbound *wire/text* cap (channel-http defaults it to 64 KiB, IRC to 4096). Tying attachments to it would reject ordinary photos. 5 MiB is Anthropic's own per-image limit. Base64 inflates by 4/3, so 5 MiB encodes to about 6.7 MiB, which fits one attachment inside the 8 MiB hook ceiling. An 8 MiB raw cap would have failed closed on every file over about 6.3 MiB. Several attachments on one message can still exceed the hook ceiling together; the hook then fails closed with its existing clear error (R6). |
| A3 | **Upload API:** `POST /v1/blobs` on :9001. The body is raw bytes, `Content-Type` is the mime type, and the channel authenticates with headers `x-kubeclaw-instance` + `authorization: Bearer <credential>`, verified by the **same** `auth::verify_channel_credential` the gRPC `Register` uses. The response `201` is an `AttachmentRef` JSON: `{uri: "blob:sha256:<hex>", mime, size, sha256}`. The server computes sha256 and size. | §6.5 says: "authenticated with the same per-instance credential as its gRPC stream". Server-side hashing means the channel cannot lie about content. |
| A4 | **Mime allow-list:** `image/png`, `image/jpeg`, `image/gif`, `image/webp` and `audio/*`. Anything else gets 415. | Images are the only type the LLM consumes inline. Audio exists for `on_attachment` (transcription). Rejecting everything else keeps the store from becoming a general file drop. |
| A5 | **Ownership:** a blob row is keyed `(channel_instance_id, sha256)`. An `Inbound` may reference only blobs its own channel instance uploaded. Any other reference makes the coordinator reject the inbound, log it Debug-escaped, and answer the channel with a turn error. The coordinator takes `mime`/`size` from its own row and ignores the values the channel sent (`sha256` must match). | Content addressing without ownership would let any channel probe for or reuse another channel's content by hash. |
| A6 | **Binding to a conversation:** when a turn accepts an inbound with attachments, it inserts `message_attachment(message_id → message ON DELETE CASCADE, channel_instance_id, sha256)`, in the same transaction that stores the user message. The user message's stored `content` holds a **reference block** (`{"type":"kubeclaw_attachment","sha256","mime","size"}`), never bytes. | This keeps bytes out of `message.content`, which `load_context` reads on every turn. It ties a blob's lifetime to the messages referencing it (see A7). |
| A7 | **GC:** a blob is deleted when no `message_attachment` row references it and it is older than 1 hour (the orphan grace for uploads never followed by an inbound). The sweep is one `DELETE` statement run opportunistically on each upload. **Retention statement:** `DeleteConversation` (#50) deletes, in the same transaction as the conversation, the blobs this conversation referenced that nothing else references now. The 1-hour upload-time sweep remains the only reclaim path for blobs orphaned any other way; message deletion still does not exist, so otherwise a referenced blob lives as long as the message history does. `blob.channel_instance_id` is plain TEXT with **no FK**, so deleting a channel instance never cascades into (or is blocked by) referenced history. | This needs no scheduler. The ceiling is that orphans linger until the next upload (`ponytail:` comment). Earlier drafts had a cascade from `channel_instance`, which would have conflicted with the RESTRICT reference and blocked instance deletion. |
| A8 | **Prompt construction:** for the **current** turn's user message, each image reference block is resolved to an Anthropic image content block (`{"type":"image","source":{"type":"base64","media_type","data"}}`). In **historical** messages, reference blocks render as the text placeholder `[attachment: <mime>, <size> bytes]`. Audio never goes to the LLM as bytes. | The model sees an image on the turn it is asked about. Re-sending every past image each turn would blow the context-window estimate and cost; the placeholder keeps history coherent. **New estimator logic (in scope):** `turn/context.rs` `tokens_of` today serialises the JSON and divides chars by 4, which would count a base64 image as millions of tokens. It must count each `{"type":"image"}` block at a fixed 1,600 tokens (`ponytail:` conservative constant) and each reference block or placeholder by its text. This needs a unit test. |
| A9 | **`on_attachment` hook:** at step 7, if the inbound has attachments, `run_hooks(OnAttachment, payload)` runs (the existing function, unchanged) *before* `on_turn_pre`. The payload is one MCP content block per attachment (`image` or `audio`, base64, `mimeType`). Hook output is spliced as injected context the same way `on_turn_pre` output is. The hook stays fail-closed. | This is §6.3 as written. The M2b note says whoever builds the blob path owns wiring it; this milestone does, and deletes that paragraph and PROJECT-STATE risk 8. |
| A10 | **Audio with no `on_attachment` hook ⇒ turn error** to the channel: "audio attachments need a transcription capability; none is enabled". | Consistent with fail-closed: the agent must not silently receive an empty audio message (§6.3's own words). |
| A11 | **Authorization:** no new RBAC resource. A channel that registers `Features.attachments = true` may upload. The existing ceiling and capability grants govern the hooks. | Uploading is part of delivering a message, which the channel is already trusted to do (T1). A new grant kind would govern nothing extra. |
| A12 | **Reference channel:** `channel-http` declares `attachments: true`. `/message` accepts an optional `attachments: [{mime, data_base64}]`. Axum's `Json` extractor defaults to a 2 MB body limit, so the `/message` route sets `DefaultBodyLimit::max(8 MiB)` (enough for one base64-encoded 5 MiB attachment plus text). The adapter uploads each attachment to :9001, then sends `Inbound{text, attachments}`. The coordinator's blob route enforces its own 5 MiB limit while streaming and does not rely on axum's default. | This is the smallest wire change to an adapter that already exists. |

## 4. Schema (one migration)

```sql
CREATE TABLE blob (
  channel_instance_id TEXT NOT NULL,  -- no FK: see A7
  sha256      TEXT NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
  mime        TEXT NOT NULL,
  size        BIGINT NOT NULL CHECK (size > 0 AND size <= 5242880),
  bytes       BYTEA NOT NULL,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (channel_instance_id, sha256)
);
CREATE TABLE message_attachment (
  message_id  <message PK type> NOT NULL REFERENCES message(id) ON DELETE CASCADE,
  channel_instance_id TEXT NOT NULL,
  sha256      TEXT NOT NULL,
  ord         INT NOT NULL,
  PRIMARY KEY (message_id, ord),
  FOREIGN KEY (channel_instance_id, sha256) REFERENCES blob ON DELETE RESTRICT
);
```

A blob that is still referenced cannot be deleted. GC deletes only unreferenced blobs.

## 5. Network

§3.1 already allows T1 → coordinator:9001, and the e2e coordinator Service already declares 9001. The implementer must verify with `kubectl get netpol` that T1 is allowed and T2/T3 are not. The server only needs binding. The e2e manifest gets a `KUBECLAW_BLOB_BIND` value only if one is missing.

## 6. Tests

- **Unit:**
  - mime allow-list;
  - the 5 MiB ceiling, plus the compile-time assertion against the hook ceiling;
  - `tokens_of` counts an image block at 1,600, not by base64 length;
  - reference-block ⇄ image-block resolution;
  - the historical placeholder;
  - the audio-without-hook decision.
- **Integration** (real Postgres; in-process axum on :0; fake channel credential):
  - upload round trip: sha256/size computed and dedupe returns the same ref;
  - 413 over the 5 MiB ceiling, positive control just under (also through channel-http's `/message`, to prove the raised body limit);
  - 415 on a disallowed mime;
  - 401 on a bad credential, positive control on a good one;
  - an inbound referencing another instance's blob is rejected, positive control on an own blob;
  - a turn with an image delivers an image block to the fake provider;
  - history shows the placeholder;
  - deleting the referencing `message` rows directly in SQL (standing in for a future conversation delete, since none exists; see A7) frees the references, and the next sweep reclaims the blob once past the grace period;
  - the orphan sweep respects the 1 h grace;
  - `on_attachment`: capability output is spliced, and hook failure produces a turn error (fail-closed, positive control on success);
  - audio with no hook produces a turn error.
- **E2E:**
  - channel-http posts a small PNG with text. `fake-llm` echoes proof that it received an image block (media_type and byte length) and the reply shows it.
  - An audio attachment with `capability-echo` registered for `kubeclaw/on_attachment`: the reply shows the echoed hook content.
  - A negative: a short-lived probe pod labelled as T3 (the same `kubeclaw.io/tier` labels the coordinator stamps on tool Jobs, so the same NetworkPolicy selects it) cannot connect to coordinator:9001. A probe pod labelled T1 can (positive control). The NetworkPolicy selects by label, so labelled probe pods test exactly what real pods get. channel-http itself runs as a local subprocess in e2e and reaches :9001 through a port-forward, like its gRPC stream does today.
- **Vehicle changes these tests need (in scope):**
  - `fake-llm`: when the last user message contains an image block, the reply text includes `saw image <media_type> <decoded byte length>`;
  - `capability-echo`: a `kubeclaw/on_attachment` hook that returns `echo attachment <mimeType> <byte length>`, registered in its manifest for the audio e2e.
- **Mutation checks:**
  - ownership check (A5);
  - size cap;
  - credential check;
  - hook fail-closed.

## 7. Accepted risks

- **R1 (Postgres as blob store).** Large binaries in Postgres grow WAL and backups. Mitigation: the 5 MiB ceiling and the image/audio-only allow-list. Upgrade path: swap in object storage behind the same A3 API.
- **R2 (channel-declared mime).** The mime type is channel-declared and not sniffed, so a channel can label bytes wrongly. The consumers (the Anthropic API, the MCP capability) reject malformed content themselves. The trust boundary is unchanged: T1 already sends arbitrary text.
- **R3 (tools see no attachments).** §6.5's `/workspace` materialisation is unbuilt. The tool path fails safe: the tool simply doesn't receive the file.
- **R4 (no upload quota).** Uploads are not quota-metered, only size-capped. A misbehaving authenticated channel can fill the table until the orphan sweep reclaims it after an hour.

- **R5 (blob retention).** A referenced blob is retained as long as the message history (A7), except that `DeleteConversation` (#50) deletes the blobs this conversation referenced that nothing else references now, in the erase transaction; message deletion still does not exist.
- **R6 (several attachments on one message).** Several attachments on one message can exceed the 8 MiB hook payload ceiling together; `on_attachment` then fails closed with a clear error, and the user can resend fewer.

## 8. Docs

- Amend arch §6.5 with an "Amended 2026-09-27" note for A1, A2 and A7.
- PROJECT-STATE:
  - retire risk 8;
  - add R1–R6;
  - update §2 and §3.
- Delete the M2b "implemented but not yet reachable" paragraph's claim, or mark it resolved.
