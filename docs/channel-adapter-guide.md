# Channel adapter guide

For authors of a channel adapter (a process that connects a chat surface to
KubeClaw). Normative detail lives in the specs; this guide links rather than
duplicates them: `docs/specs/2026-10-05-v2-rich-results.md` (outbound content,
links, routing fallback) and the proto
`crates/proto/proto/kubeclaw/channel/v1/channel.proto`.

## 1. What an adapter is

A process that dials the coordinator's `ChannelService.Session` gRPC stream,
authenticates with its per-instance credential (`x-kubeclaw-channel-credential`
metadata), sends `Register` first, then `Inbound` frames, and renders
`OutboundStart` / `OutboundChunk` / `OutboundEnd`. It never decides who a user
is: send `native_identity` un-namespaced (the coordinator applies
`channel:<instance_id>`).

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
| `max_message_bytes` | have a per-message size limit (0 = none) |
| `consulted_links` | render `OutboundEnd.consulted_links` (field 6) |

An old adapter that never heard of field 6 simply does not declare it.

## 3. A turn on the wire

- `OutboundStart` is always sent, even when `streaming=false`; it carries
  `conversation_ref`.
- `OutboundChunk` frames are sent only if `Features.streaming` was declared at `Register`.
- Exactly one `OutboundEnd` closes the turn. If you are disconnected it is
  buffered and redelivered once on reconnect; dedupe by `turn_id`.
- Send `Ack` (`turn_id`, `native_message_id`) once you have rendered it.

## 4. Inbound attachments

Upload first, then reference: `POST <blob base>/v1/blobs` with headers
`x-kubeclaw-instance: <instance id>` and `Authorization: Bearer <credential>`,
`Content-Type` set to the attachment's mime, body at most 5 MiB. The response
is `{uri, mime, size, sha256}`. Put the returned refs in `Inbound.attachments`.

## 5. Outbound attachments

`OutboundEnd.attachments` are `AttachmentRef`s (`uri` = `blob:sha256:<hex>`).
Fetch `GET <blob base>/v1/blobs/<sha256>` with the same
`x-kubeclaw-instance` + `Authorization: Bearer` headers. A 404 means unknown
and is indistinguishable from another instance's blob.

**You MUST serve the bytes to the user as an attachment with
`X-Content-Type-Options: nosniff` and the stored `Content-Type`, and MUST NOT
render them inline in your own origin.** The coordinator allowlists
`image/png|jpeg|gif|webp`, `audio/mpeg|ogg|wav`, `application/pdf` and
`text/plain`, and checks magic-byte PREFIXES only (risk 149). The GET response
itself is `Content-Disposition: attachment`, `nosniff`,
`Cache-Control: private, no-store`; a stored mime outside the allowlist (and
the inbound image/audio rule) is served as `application/octet-stream`.

A blob is instance-wide, not conversation-scoped (risk 150): if you serve
several conversations, authorize the requesting user against the
`conversation_ref` of the turn before handing bytes over.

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
the tools consulted"; escape for your surface; NEVER auto-fetch, auto-open or
unfurl them; show the host so a user can judge; treat `title` as untrusted
text.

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
`consulted_links_feature_honoured`. It is passive: it proves protocol survival
(for the feature checks, only that the harness's reply could still be sent), not
rendering. The rendering proof for your own surface is yours to write; see
`conformance/channel/tests/reference_adapter.rs` for how the reference adapter
does it.
