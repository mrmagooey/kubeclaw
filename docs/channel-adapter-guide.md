# Channel adapter guide

For authors of a channel adapter (a process that connects a chat surface to
KubeClaw). Normative detail lives in the specs; this guide links rather than
duplicates them: `docs/specs/2026-10-05-v2-rich-results.md` (outbound content,
links, routing fallback) and the proto
`crates/proto/proto/kubeclaw/channel/v1/channel.proto`. Risk numbers cited
below are in `docs/PROJECT-STATE.md` §4.

**Worked example:** `reference/channel-http/src/main.rs` is a complete adapter
(Register, inbound upload, streaming, attachments, links, reconnect, idempotency).
It is a vehicle for the core interfaces, not a production adapter; copy its
protocol handling, not its HTTP surface.

## Security checklist (read this first)

- **The credential is a secret.** Never log it, never put it in a URL, never
  send it to an end user or to a browser. It authenticates both the gRPC stream
  and the blob HTTP calls.
- **Never redirect a user to the blob URL.** Fetch the bytes yourself with the
  credential and proxy them to the user (section 5).
- **Serve fetched blobs as downloads**: `Content-Disposition: attachment`,
  `X-Content-Type-Options: nosniff`, the stored `Content-Type`; never render
  them inline in your own origin (risk 149).
- **Sanitise any filename you show or save**: attachment refs carry no trusted
  name; derive one yourself (for example from the sha256 and a mime-based
  extension) and never use a path from a tool.
- **Authorize per conversation**: a blob is instance-wide, not
  conversation-scoped (risk 150).
- **Consulted links are untrusted**: re-check the scheme is `http` or `https`
  before emitting a clickable link, show the host, never auto-fetch, auto-open
  or unfurl, and neutralise your surface's markup and mention syntax in titles
  (section 6).
- **Never decide who a user is**: send `native_identity` un-namespaced.

## 1. What an adapter is

A process that dials the coordinator's `ChannelService.Session` gRPC stream,
authenticates with its per-instance credential (`x-kubeclaw-channel-credential`
metadata), sends `Register` first, then `Inbound` frames, and renders
`OutboundStart` / `OutboundChunk` / `OutboundEnd`. It never decides who a user
is: send `native_identity` un-namespaced (the coordinator applies
`channel:<instance_id>`). The coordinator never dials an adapter.

Minimal sequence:

1. Dial `Session` with the credential metadata.
2. Send `Register{instance_id, channel_type, version, features}` as the first
   frame.
3. For each user message send `Inbound{conversation_ref, native_identity, text,
   attachments, idempotency_key, ...}`.
4. Receive `OutboundStart` (carries `conversation_ref`), zero or more
   `OutboundChunk`, then one `OutboundEnd`; render them.
5. Send `Ack{turn_id, native_message_id}` once rendered (optional today; see
   section 3).

Credential rejection: a missing, wrong, rotated or revoked credential makes the
coordinator end the stream with gRPC `UNAUTHENTICATED` (not a clean close).
Back off, re-read the credential (it may have been rotated) and retry; do not
hot-loop. The conformance check `missing_credential_rejected` covers the
missing case.

## 2. Register and Features

`Register.features` declares what you render. Declare a feature only if you
render it: the coordinator never sends an undeclared extra, and an adapter MUST
ignore any it receives anyway.

| Feature | Declare it if you... |
|---|---|
| `streaming` | render `OutboundChunk` deltas as they arrive (chunks are sent only if `Features.streaming` was declared at `Register`) |
| `attachments` | render `OutboundEnd.attachments` |
| `threads` | support threaded conversations |
| `reactions` | support reactions |
| `max_message_bytes` | have a per-message size limit (0 = none). **The coordinator does not enforce or split on it**: it is advisory, and the adapter must split or truncate to fit its own surface. The reference adapter rejects an over-long inbound message. |
| `consulted_links` | render `OutboundEnd.consulted_links` (field 6) |

An old adapter that never heard of field 6 simply does not declare it.

## 3. A turn on the wire

- `OutboundStart` is always sent, even when `streaming=false`; it carries
  `conversation_ref`.
- `OutboundChunk` frames are sent only if `Features.streaming` was declared at
  `Register`.
- `OutboundEnd.text` always carries the full reply text, whether or not you
  streamed it, so an adapter that declared no streaming renders `text` from the
  end alone, and a streaming adapter should reconcile its rendered chunks with
  `text` at the end.
- Exactly one `OutboundEnd` closes the turn. If it carries `error`
  (`{code, message}`, code `turn_error`), the turn failed: `text` is empty and
  no attachments or links are present; show the user the error message.
- `Presence` exists in the proto (typing indicator) but the coordinator does
  not send it today; ignoring it is correct.
- `Ack` and `Error` frames from the adapter are read and discarded by the
  coordinator today; sending `Ack` is harmless and forward-compatible.
- Inbound `reply_to` and `ts` are carried on the wire but are not used by the
  coordinator today; fill them if your surface has them.

Reconnect (the adapter's job; the coordinator never dials you): when the stream
drops, reconnect and send `Register` again (features may change). Backoff is
your choice; the reference adapter starts at 500 ms, doubles to 30 s, and caps
a credential rejection at 2 s, re-reading the credential file on every attempt.
While no session is live the coordinator buffers `OutboundStart` and
`OutboundEnd` frames per instance (up to 256; the oldest is dropped past that)
and flushes them in order when a session attaches. `OutboundChunk` frames are
dropped, not buffered. Delivery of a given `(turn_id, kind)` to an instance is
deduplicated by the coordinator while its process runs; adapters should still
dedupe by `turn_id`, since a restart of either side can repeat an end.

Inbound idempotency: `Inbound.idempotency_key` is the adapter's retry key. For
channels with verification `none` or `oidc_jwt`, a repeated non-empty key is
deduplicated by the coordinator (no second turn); an empty key means no dedupe.
For `matrix_event` and `signed_webhook` the dedupe key is derived from the
verified payload/signature and your `idempotency_key` is ignored. Generate one
stable key per user message and reuse it on a retry.

## 4. Inbound attachments

Upload first, then reference. `<blob base>` is the base URL of the
coordinator's blob HTTP listener, supplied to your adapter by the operator (the
reference adapter requires it in `KUBECLAW_BLOB_BASE_URL` and trims a trailing
slash). `POST <blob base>/v1/blobs` with headers `x-kubeclaw-instance:
<instance id>` and `Authorization: Bearer <credential>` (the SAME credential you
use on the gRPC stream), `Content-Type` set to the attachment's mime, body at
most 5 MiB. The response is `{uri, mime, size, sha256}`. Put the returned refs
in `Inbound.attachments`.

## 5. Outbound attachments

Adapter duty first. For each `AttachmentRef` in `OutboundEnd.attachments`
(`uri` = `blob:sha256:<hex>`):

1. Authorize the requesting user against the `conversation_ref` of the turn
   before fetching or releasing anything (risk 150: a blob is instance-wide).
2. Fetch `GET <blob base>/v1/blobs/<sha256>` (same `<blob base>` and
   `x-kubeclaw-instance` + `Authorization: Bearer` headers as section 4). A 404
   means unknown and is indistinguishable from another instance's blob.
3. **You MUST serve the bytes to the user as an attachment with
   `X-Content-Type-Options: nosniff` and the stored `Content-Type`, and MUST
   NOT render them inline in your own origin.** Proxy the bytes yourself; never
   give the user the blob URL or the credential. Choose the filename yourself.

What the coordinator guarantees: only `image/png|jpeg|gif|webp`,
`audio/mpeg|ogg|wav`, `application/pdf` and `text/plain` are produced, and it
checks magic-byte PREFIXES only, so a polyglot can pass (risk 149). Its own GET
response is `Content-Disposition: attachment`, `nosniff`,
`Cache-Control: private, no-store`, and it serves `application/octet-stream`
instead of the stored type when that type is not in the outbound allowlist or
the inbound upload rule (images and audio).

If you did not declare `attachments`, the coordinator appends one fixed note
line to the text instead (`[N attachment(s) not shown: this channel does not
support attachments]`); show the text as is. If storing the attachments failed,
the turn still delivers its text, followed by `[N attachment(s) could not be
delivered]`; that is not an error end.

## 6. Consulted links

`OutboundEnd.consulted_links` (declare `Features.consulted_links`) are
**tool-supplied and UNVERIFIED**. The coordinator checks: scheme `http`/`https`,
no userinfo, no whitespace or backslash, at most 2048 bytes, no control or
Unicode format/bidi character in the URI. Titles have whitespace and control
characters turned to spaces, format/bidi characters (U+202A-202E,
U+2066-2069, U+200B-200F, U+FEFF, ...) removed, and are cut to 200 characters.
Nothing more: a title is still untrusted text. At most 20 links, deduplicated
by `uri`.

They are NOT citations and not proof of any statement. Render them as "links
the tools consulted". As defence in depth, allowlist the scheme (`http`/`https`)
yourself before emitting a clickable link. Escape for your surface, which
includes neutralising its markup and mention syntax (for example `@everyone`,
backticks, link syntax) in titles. NEVER auto-fetch, auto-open or unfurl them;
show the host so a user can judge.

## 7. Multiple sessions and routing

An instance may have several live sessions (replicas, rolling updates). Replies
go to the most recently attached session. When it ends or is revoked, the
coordinator promotes the most recently attached surviving session and flushes
buffered replies to it, in order (a full channel keeps the remainder pending,
order preserved). A revoked or cancelled session is never promoted, and
deleting an instance promotes nothing. Features are taken from the session that
is current at send time (risk 148): replicas of one instance should declare the
same features.

## 8. Verification and trust

`signed_payload` / `signed_request` (OIDC JWT, Matrix event id, signed webhook)
are presented raw; the coordinator verifies. A channel whose verification is
`none` is capped by the unverified ceiling
(`docs/specs/2026-09-29-v2-unverified-ceiling.md`).

## 9. Conformance

`kubeclaw-conformance-channel` (`run_channel_suite`) runs nine checks:
`register_first`, `native_identity_unnamespaced`, `feature_negotiation_honoured`,
`idempotency_dedup`, `reconnect_after_drop`, `max_message_bytes_respected`,
`missing_credential_rejected`, `attachments_feature_honoured`,
`consulted_links_feature_honoured`. It is passive (the last two only prove your
adapter survived a reply carrying an attachment ref / a consulted link, not that
it rendered them): it proves protocol survival
(for the feature checks, only that the harness's reply could still be sent), not
rendering. The rendering proof for your own surface is yours to write; see
`conformance/channel/tests/reference_adapter.rs` for how the reference adapter
does it.
