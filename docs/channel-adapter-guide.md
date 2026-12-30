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
protocol handling, not its HTTP surface. In particular it **trusts the `user` field in request bodies**: anyone who can reach it
can claim any identity, and its whole HTTP surface (including `/history` and `/unsolicited`) is an unauthenticated test vehicle.
Never expose it to untrusted peers.

`reference/channel-web` is likewise a protocol vehicle, for the `oidc_jwt` scheme (Authorization Code + PKCE, forwarding the ID
token in `Inbound.signed_payload`). It is not a production pattern: it has no session handling, does not refresh tokens, and
**does no conversation-ownership check on the adapter side** (the coordinator enforces ownership for new `oidc_jwt` conversations, section 8a, so this is true in practice only for legacy and GROUP conversations; a caller who can present a valid token can write to any `conversation_ref` it names;
its module doc lists every omission). Its `POST /cancel` is a test vehicle that forwards the user's token with `CONTROL_CANCEL`; it is not a pattern to copy. Section 8a is the contract for an `oidc_jwt` adapter.

New here: section 17 says how to get the proto and the conformance harness, section 18 lists the environment variables and
stdout line the reference adapters share, and `docs/INSTALL.md` (step 12) is the operator side: creating your instance and giving its
users tool access.

## Security checklist (read this first)

- **The credential is a secret.** Never log it, never put it in a URL, never
  send it to an end user or to a browser. It authenticates both the gRPC stream
  and the blob HTTP calls.
- **Never redirect a user to the blob URL.** Fetch the bytes yourself with the
  credential and proxy them to the user (section 5).
- **Serve fetched blobs as downloads**: `Content-Disposition: attachment`,
  `X-Content-Type-Options: nosniff`, the stored `Content-Type`; never render
  them inline in your own origin (risk 149).
- **Sanitise any filename you show or save**: the coordinator sanitises names
  on Inbound and on every tool-produced outbound ref, but sanitise again before
  using a name on disk (see section 4).
- **Authorize per conversation**: a blob is instance-wide, not
  conversation-scoped (risk 150).
- **Consulted links are untrusted**: re-check the scheme is `http` or `https`
  before emitting a clickable link, show the host, never auto-fetch, auto-open
  or unfurl, and neutralise your surface's markup and mention syntax in titles
  (section 6).
- **Never decide who a user is**: send `native_identity` un-namespaced.
- **Device-bound transports (Signal and the like): read section 13.** Your adapter is the
  cryptographic endpoint and the verifier of sender identity; send a stable account id (never a
  phone number), a key fingerprint on every message, the conversation kind, and key-change events.
- **Cancel depends on the verification scheme.** `matrix_event` and `signed_webhook` channels still refuse
  `CONTROL_CANCEL` with `cancel_not_supported`, so a captured signed message cannot be replayed as a cancel; do not
  offer cancel there. An `oidc_jwt` channel honours it after full verification (section 8a). See section 10,
  "Where it works", for how to know your scheme and what to tell the user.
- **Credentials pasted in chat (`/secret`): read section 14.** Send `conversation_kind` DIRECT only for a genuine 1:1
  conversation (a key is refused anywhere else), carry the platform message id in `native_message_id`, strip reply fallbacks and
  quotes before sending text, and, if your platform can delete a message, declare `redaction` and implement `Redact`. A `none` or
  `adapter_attested` channel also needs the operator's grant for the command to work at all.
- **Self-erasure (`/forget-me`, `ERASE ME`): read section 14.** When the operator enables it, the coordinator consumes both whole messages in a DIRECT conversation before the model; keep them unmodified (no quote or reply fallback in front) and show its replies.
- **Retractions: read section 3.** Send `MessageRetracted` with the same `native_message_id` you sent on the Inbound, never reuse ids, and tell users that a retraction is
  best effort.

### What an adapter may hold, and may serve

- **An adapter may serve its own user-facing UI.** "No web UI" in the architecture spec is about the coordinator's own
  administration surface, not about channels.
- **An adapter may hold user-level material**: users' ID tokens, refresh tokens, its own session state and a cache of
  conversation history (the coordinator remains the record: read it with `History`; keep a cache on an adapter-local volume, since a
  database of your own is not reachable under T1 egress, see INSTALL, "Where adapter state belongs").
- **An adapter must never hold a long-lived platform secret**: the OIDC client secret, LLM or API keys, or any credential the
  broker injects. Those stay with the broker. `reference/channel-web` sends its token exchange through the broker, which stamps
  the `client_secret` in (`exchange_code_for_id_token` in `reference/channel-web/src/main.rs`); the process never reads it.
- **T1 (the channel trust tier in the architecture spec) means "no platform secret in the pod", not "no user data".** Holding user tokens and history does not change an adapter's tier.
- **If you hold user material you must**: encrypt refresh tokens at rest; erase any conversation history you cache when that
  conversation is deleted, and call `DeleteConversation` so the coordinator's copy goes too (section 15, "Deleting a conversation",
  which also describes retention); send a user's ID token only to the coordinator, in `Inbound.signed_payload`; and send a refresh
  token only to the IdP's token endpoint, through the broker. See also [`oidc_jwt` channels](#oidc_jwt-channels).

### State of a `credential_mode: local` adapter

An adapter whose channel type is `credential_mode: local` keeps the account's own secret on its side: a device secret, a session key
store, a login token for the external account. That is account material, not a platform secret. The rule above names the platform's
secrets (the OIDC client secret, LLM or API keys, anything the broker injects); the device secret of a `local` type is the user's or
operator's own account, and the adapter has to hold it to act as that account. It is still sensitive, so the operator owns its protection:

- **Keep it on a PersistentVolumeClaim**, not in the container filesystem. Set `fsGroup` on the pod so the non-root user can write the
  volume, and keep `readOnlyRootFilesystem: true` for everything else.
- **Encrypt it at rest.** Use an encrypted StorageClass or encrypt the file in the adapter; the cluster does not do it for you.
- **Back it up.** Losing the volume loses the device registration; re-registering may need the user's phone or a new account.
- **Run one writer.** Use `strategy: Recreate` and one replica, so two pods never write the same store at once.
- **One live instance per account.** Two live instances on one account double-deliver and corrupt each other's session state.
- Never log it, and never put it in `Register`, in an `Inbound`, or in the instance `config`.

## 1. What an adapter is

A process that dials the coordinator's `ChannelService.Session` gRPC stream,
authenticates with its per-instance credential (`x-kubeclaw-channel-credential`
metadata), sends `Register` first, then `Inbound` frames, and renders
`OutboundStart` / `OutboundChunk` / `OutboundEnd`. It never decides who a user
is: send `native_identity` un-namespaced (the coordinator applies
`channel:<instance_id>`). The coordinator never dials an adapter.

**Two secrets, do not mix them up.** The *session credential* above is minted once, when the operator creates your channel
instance (`kubeclaw-admin channel-instance put`; printed or written to a file once, replaced with `channel-instance
rotate-credential`). It authenticates you to the coordinator (gRPC 9000, `History`, `DeleteConversation`, blob 9001), and it never expires. If your adapter also
reaches an external system through the broker, the operator separately mints a *tunnel/broker token* (`kubeclaw-admin
channel-token mint`), which does expire and which you renew yourself with the session credential (section 16). A token is never a
substitute for the credential, or the other way round. Both are secrets: see the checklist. INSTALL step 12 has the operator commands.

**Rotate the session credential on a schedule.** It does not expire and it also lets its holder mint tunnel and broker tokens, so treat
it as the most valuable secret in the adapter pod. Rotate it at least every 90 days and after any suspected leak
(`kubeclaw-admin channel-instance rotate-credential`; the old value is refused at once and a running adapter re-reads the file, see
section 18). Serve the coordinator listeners over TLS (`KUBECLAW_LISTENER_TLS_CERT_FILE` and `_KEY_FILE`) or run adapter and coordinator
behind a service mesh, so the credential is never sent in the clear.

Minimal sequence:

1. Dial `Session` with the credential metadata.
2. Send `Register{instance_id, channel_type, version, features}` as the first
   frame. `channel_type` must equal the instance's registered type; `version` is free
   text (logged). Anything other than `Register` as the first frame ends the stream with
   `INVALID_ARGUMENT`; a `channel_type` mismatch ends it with `FAILED_PRECONDITION`
   naming both types. Neither is a clean close, so do not hot-loop.
3. Receive `Registered` (the first frame back; see section 3), then, for each user message send `Inbound{conversation_ref, native_identity, text,
   attachments, idempotency_key, ...}`.
4. Receive `OutboundStart` (carries `conversation_ref`, and for a reply the
   `idempotency_key` of the `Inbound` it answers; section 3), zero or more
   `OutboundChunk`, then one `OutboundEnd`; render them. Bind each reply to its
   message by that `idempotency_key`, never by arrival order (together with the `conversation_ref`: the key is only unique within a conversation and sender, section 3).

`Ack` is part of the sequence only if you declared `Features.acks` (section 3, "Durable delivery"); otherwise it, like an
adapter-sent `Error`, is reserved and discarded. `Presence` is sent only to an adapter
that declared `Features.presence` (section 2, section 3).

Credential rejection: a missing, wrong, rotated or revoked credential makes the
coordinator end the stream with gRPC `UNAUTHENTICATED` (not a clean close).
Back off, re-read the credential (it may have been rotated) and retry; do not
hot-loop. (The conformance harness enforces the missing-credential case on its own
listener; that is a unit test of the harness, not a check on your adapter.)

## 2. Register and Features

`Register.features` declares what you render. Declare a feature only if you
render it: the coordinator never sends an undeclared extra, and an adapter MUST
ignore any it receives anyway.

| Feature | Declare it if you... |
|---|---|
| `streaming` | render `OutboundChunk` deltas as they arrive (chunks are sent only if `Features.streaming` was declared at `Register`) |
| `attachments` | render `OutboundEnd.attachments` |
| `threads` | reserved: declaring it has no effect today. `threads` and `reactions` are reserved: no message carries thread or reaction data, and the coordinator neither sends nor reads either flag. |
| `reactions` | reserved: declaring it has no effect today (see `threads`). |
| `max_message_bytes` | have a per-message size limit (0 = none). **The coordinator does not enforce or split on it**: it is advisory, and the adapter must split or truncate to fit its own surface. The reference adapter rejects an over-long inbound message. Conformance fails an adapter that sends an `Inbound.text` over the declared `max_message_bytes`, and declaring 0 skips the check. This is your surface's limit and is separate from the coordinator's own hard limit on `Inbound.text` (256 KiB, `Registered.limits.max_inbound_text_bytes`; section 3, "Inbound limits"). |
| `consulted_links` | render `OutboundEnd.consulted_links` (field 6) |
| `redaction` | can remove a user's message from the conversation when the coordinator sends `Redact` (`Features.redaction`, field 7) |
| `presence` | render a typing indicator, declared as `presence` (field 8) in `Features`; the coordinator sends `Presence` only to an adapter that declared it |
| `tool_events` | render `OutboundEnd.tool_failures` (field 8), declared as `tool_events` (field 10) in `Features`; the coordinator sends tool failures only to an adapter that declared it (section 6a) |
| `retractions` | send `MessageRetracted` when a user takes a message back (`Features.retractions`, field 11, echoed in `Registered.effective_features`); the coordinator processes the frame whether or not you declare it, so the declaration is advisory and conformance warns if you retract without it (section 3) |
| `reply_mode` | say how much of a turn's output you want in `OutboundEnd.text`: `NARRATED` (every model call's text, today's behaviour), `FINAL` (only the last call's text) or `SUMMARY` (a model-generated summary), declared as `reply_mode` (field 13) in `Features`; `FINAL` and `SUMMARY` send no `OutboundChunk` (section 6b) |
| `thinking` | render `ThinkingDelta` frames (the model's thinking, live-only, untrusted text), declared as `thinking` (field 15) in `Features`; shown only when the operator allows it, on a verified instance, in a direct conversation (section 6c) |
| `tool_activity` | render `ToolActivityEvent` frames: `STATUS` (tool names and outcomes) or `DETAIL` (also arguments and results), declared as `tool_activity` (field 14) in `Features`; the operator's cap and the clamps decide what you get (section 6b) |
| `roster` | send `ConversationRoster` frames for group conversations, declared as `roster` (`Features.roster`, field 16, echoed in `Registered.effective_features`); optional, and ignored unless the instance is `adapter_attested` with `group_policy: members` (section 6d) |

An old adapter that never heard of field 6 simply does not declare it.

`Register` is authoritative. The channel manifest's own `features` object is stored and returned by the admin API and is
informational only: the coordinator never reads it at runtime (`ChannelManifest.features` in `crates/store/src/registry.rs`; the only readers of
`channel_manifest.features` are the registry GET and list routes). What the coordinator uses is `Register.features`, clamped as
described in "Effective features" below. Declaring a feature in the manifest does not enable it, and omitting it does not
disable it.

### Effective features

The coordinator computes `Registered.effective_features` once at `Register` (`effective_features` in
`crates/coordinator/src/channel/mod.rs`, `output::echo_features` in `crates/coordinator/src/channel/output.rs`), stores the clamped
value on the session, and echoes it back. The rules, exactly:

| Field | Rule |
|---|---|
| `approvals` | clamped OFF unless the instance's verification scheme covers `Inbound.control`: kept as declared on `none`, `adapter_attested` and `oidc_jwt`; always false on `matrix_event` and `signed_webhook` (`approval_control_covered` = `cancel_covered`, both in `channel/mod.rs`). This is the only field the stored session value clamps. |
| `reply_mode` | echoed as the effective value for a DIRECT, uncovered conversation: the declared mode lowered to the instance's `output.reply_max`, or `output.reply_default` when nothing known was declared. A declared UNSPECIFIED that resolves to `narrated` stays UNSPECIFIED. The per-turn value is authoritative (section 6b). |
| `tool_activity` | the declared level lowered to `output.tool_activity_max`; `detail` drops to `status` when the instance's verification is `none` (`output::effective_output` and `output::echo_features` in `output.rs`). Per-turn clamps for groups and reply hooks are applied later. |
| `thinking` | echoed as `stream` only when declared AND `output.thinking_max` is `stream` AND verification is not `none` (`output::effective_thinking` in `output.rs`); group and hook clamps apply per turn. |
| every other field (`streaming`, `attachments`, `consulted_links`, `redaction`, `presence`, `tool_events`, `retractions`, `acks`, `roster`, `max_message_bytes`) | echoed exactly as declared. In particular `roster` is accepted or refused per frame, not at `Register` (section 6d). |

Read `effective_features`, not your own declaration, for `approvals`, `reply_mode`, `tool_activity` and `thinking`.

### Channel manifest reference

A channel TYPE is registered with `kubeclaw-admin registry put channel --file <file>` (`PUT /admin/registry/channels/<type>`). The
body is checked against `crates/proto/schemas/manifest-channel.schema.json`; no other keys are allowed
(`additionalProperties: false`). The name must not use the reserved `kubeclaw` namespace.

| Field | Type | Required | Default | Meaning |
|---|---|---|---|---|
| `type` | string `^[a-z0-9-]+$` | yes | | The channel type name; instances refer to it. |
| `image` | string, digest-pinned (`...@sha256:<64 hex>`) | no | none | Informational. Nothing spawns a channel image (migration 0040); the pin shape is checked when present. |
| `credential_mode` | `brokered` or `local` | yes | | Whether the adapter's outbound credentials live in the broker (`brokered`) or with the adapter (`local`, section "State of a `credential_mode: local` adapter"). |
| `verification` | `none`, `oidc_jwt`, `matrix_event`, `signed_webhook`, `adapter_attested` | yes | | The scheme that proves who sent an `Inbound` (section 8). Flipping an existing type from `adapter_attested` to `none` is allowed but logged and audited, because the unverified ceiling may be wider. |
| `allowed_entries` | array of unique non-empty strings | yes | | Broker catalog entry ids this channel type may name. Each must exist in the live catalog and be compatible with `credential_mode` (otherwise 400). |
| `features` | object | no | none | Informational only (see above). It accepts the same flags as `Register.features` (including `consulted_links`, `redaction` and `presence`): optional booleans `streaming`, `attachments`, `threads`, `reactions`, `consulted_links`, `redaction`, `presence`, and integer `max_message_bytes` (>= 0, 0 = no limit). Unknown keys are refused. |
| `verification_config` | object | required when `verification` is `signed_webhook`, forbidden otherwise | | The vendor shape of a signed webhook (below). |

#### `verification_config` (`signed_webhook` only)

Parsed by `signed_webhook::VerificationConfig` (`crates/coordinator/src/auth/signed_webhook.rs`); the pipeline runs in the order of `verify_signed_webhook`:
size limits (body 1 MiB, 64 headers, 16 KiB of header bytes), headers, skew, JSON body, namespace, guards,
conversation ref, then the one broker round trip that checks the HMAC-SHA256. Pointers are RFC 6901 JSON pointers into the
signed JSON body and must start with `/`.

| Field | Type | Required | Default | Meaning |
|---|---|---|---|---|
| `signature_header` | string | yes | | Name of the request header carrying the signature (matched case-insensitively). |
| `signature_prefix` | string | no | `""` | Stripped from the start of the header value before the hex signature is read (for example `v0=`); a value without it is `signature_invalid`. |
| `timestamp_header` | string | yes | | Header carrying the request time as integer seconds. |
| `basestring_template` | string | yes | | The signed string, with `{timestamp}` and `{body}` substituted. Both placeholders are required at least once and no other placeholder is allowed; an unterminated `{` is refused at registration (`registry_routes::validate_basestring_template`). |
| `max_skew_secs` | integer 1-900 | no | `300` | The largest allowed difference between the timestamp header and the coordinator's clock; beyond it the delivery is refused as `skew`. A stored value outside 1 to 900 is clamped when the config is loaded (with a WARN). |
| `identity` | object | yes | | Who the sender is. |
| `identity.subject_pointer` (`verification_config.identity.subject_pointer`) | pointer | yes | | The sender's id in the body (must resolve to a string). The principal is looked up as `<namespace>:<subject>` under the provider `channel:<instance>`. |
| `identity.namespace_pointer` (`verification_config.identity.namespace_pointer`) | pointer | yes | | A body value (for example a workspace id) that must equal the instance's `verification_namespace`, else `namespace_mismatch`. |
| `text_pointer` | pointer | yes | | The message text in the body (must resolve to a string). |
| `conversation_pointer` | pointer | yes | | The conversation id in the body. The adapter's `Inbound.conversation_ref` must equal the derived ref, else `conversation_mismatch`. |
| `thread_pointer` | pointer | no | none | When set and it resolves, the conversation ref is `<conversation>:<thread>`; when it does not resolve the ref is the conversation alone. |
| `guards` | object | no | no guards | Extra conditions on the body, checked before the signature. |
| `guards.require_equals` | array of `{pointer, value}` | no | `[]` | Each entry's `pointer` must resolve to a string equal to its `value` (`verification_config.guards.require_equals`, `verification_config.guards.require_equals.pointer`, `verification_config.guards.require_equals.value`). |
| `guards.require_present` (`verification_config.guards.require_present`) | array of pointers | no | `[]` | Each pointer must resolve to some value. |
| `guards.require_absent` (`verification_config.guards.require_absent`) | array of pointers | no | `[]` | Each pointer must NOT resolve (for example to ignore bot messages). |

A message with attachments is refused (`attachments_not_supported`) on this scheme.

### Channel instance manifest reference

An instance is registered with `kubeclaw-admin channel-instance put --file <file>` (`PUT /admin/channel-instances/<id>`, scope
`admin:channel_instances`). It is a full replace: every optional field omitted resets to its default. The body is checked
against `crates/proto/schemas/manifest-channel-instance.schema.json` (no other keys allowed) and then by
`crates/coordinator/src/admin/channel_instance_routes.rs`.

| Field | Type | Required | Default | Meaning |
|---|---|---|---|---|
| `id` | string `^[a-z0-9-]+$` | yes | | Must equal the id in the URL. |
| `type` | string | yes | | A registered channel type (unknown: 400). Cannot be changed on an existing instance (409). |
| `config` | object | no | `{}` | Operator-supplied settings delivered to the adapter in `Registered.config_json`. Not a place for secrets. |
| `oidc` | object `{issuer, audience, jwks_url}`, all required non-empty strings | no | install-wide verifier | Per-instance `oidc_jwt` verifier override. `jwks_url` must be http(s) with a host; `audience` must differ from the admin OIDC audience. Section 8a. |
| `ceiling_role` | string | no | install-wide ceiling | Name of an existing role that caps this instance instead of `unverified-ceiling` / `attested-ceiling` (unknown role: 400). |
| `verification_credential` | string | required when the type is `signed_webhook` | none | The broker catalog entry id of the HMAC signing secret (the id, never the secret). One entry may be bound to only one instance (409 otherwise). A whitespace-only value counts as absent. |
| `verification_namespace` | string | required when the type is `signed_webhook` | none | The value that `verification_config.identity.namespace_pointer` must resolve to (for example a Slack team id), and the prefix of the principal's wire subject. |
| `system_prompt` | string, non-blank | no | none (the install-wide prompt applies) | The system prompt for turns on this instance, at most 32768 UTF-8 bytes, no NUL (INSTALL, "Operator system prompt"). |
| `group_policy` | `dm_only` or `members` | no | `dm_only` | `members` is accepted only for `adapter_attested` types (else 400 `group_policy_not_applicable`); section 13 "Groups". |
| `conversation_retention_days` | integer `0..=3650` | no | none (`KUBECLAW_RETENTION_CONVERSATION_DAYS` applies) | Idle days after which the coordinator erases this instance's conversations whole; `0` keeps them (INSTALL, "Retention"). |
| `output` | object | no | every default below | Caps what adapters may receive (INSTALL, "Operating channel output"; sections 6b and 6c). `null` means absent; unknown keys are refused. |
| `output.reply_max` | `narrated`, `final`, `summary` | no | `narrated` | Most of a turn's text the instance may deliver. |
| `output.reply_default` | same enum | no | `reply_max` | What an adapter that declares nothing gets; more exposing than `reply_max` is a 400. |
| `output.tool_activity_max` | `none`, `status`, `detail` | no | `none` | Most tool activity an adapter may receive. |
| `output.detail_in_groups` | boolean | no | `false` | Whether `detail` is delivered in group conversations. |
| `output.thinking_max` | `none`, `stream` | no | `none` | Whether thinking frames may be delivered. |
| `output.thinking_in_groups` | boolean | no | `false` | Whether thinking is delivered in group conversations. |
| `output.activity_detail` | boolean | no | `false` | Whether the activity viewer may show detail. |
| `output.activity_members` | boolean | no | `false` | Whether group members may watch the conversation's activity (needs `members`; INSTALL "Conversation members"). |

Other conditions on a PUT: the type's scheme must be configured on this coordinator (`verifier_not_configured`), and a
`signed_webhook` type needs both `verification_*` fields.

## 3. A turn on the wire

- `Registered` is the first frame the coordinator sends, once, right after a good `Register` and
  before anything else (including frames buffered while you were disconnected). It carries
  `instance_id`, `verification` (the instance's scheme: `none`, `oidc_jwt`, `adapter_attested`,
  `signed_webhook` or `matrix_event`), `effective_features` (the features the coordinator will use
  for this session: what you declared, with `approvals` clamped and the output fields resolved as in "Effective features" in section 2), `limits` (`max_attachment_bytes`,
  `max_pending_per_conversation`, `outbound_buffer_frames`, and `max_inbound_text_bytes` and
  `max_conversation_ref_bytes`, which are 0 from a coordinator that predates them, meaning "not stated"; see
  "Inbound limits" below), `server_version`, and `config_json`
  (the instance's operator-supplied `config` object serialized as JSON; `{}` when none was set). `max_attachment_bytes` is 5242880 by default and the operator's `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` (up to 67108864) when the large tier is on; even then an upload above 5 MiB can still be refused with a `413` while no registered capability accepts large attachments.
  An adapter that predates it can ignore the frame: match the variants you know and skip the rest.
- `OutboundStart` is emitted when a message is ACCEPTED, in the order you sent your messages,
  which can be long before its turn runs (section 10). It is not a "running" signal.
- `OutboundStart` is always sent, even when `streaming=false`. Its fields: `turn_id`;
  `conversation_ref`; `idempotency_key` and `native_message_id`, the originating `Inbound`'s values
  verbatim (empty when that `Inbound` carried none); `origin`, `ORIGIN_REPLY` for a reply to an
  `Inbound` you sent or `ORIGIN_UNSOLICITED` for a turn nobody here asked for (a task follow-up or
  scheduled turn: key and native id are empty); and `queued`, true when the message was accepted but
  is waiting behind a running turn on the same conversation. `ORIGIN_UNSPECIFIED` (0) is what a
  coordinator that predates these fields sends: fall back to arrival order only then.
- `OutboundChunk` frames are sent only if `Features.streaming` was declared at
  `Register`. A chunk carries no `conversation_ref`: it still needs its `OutboundStart` to be routed.
- `OutboundEnd.conversation_ref` (field 6) is the same value as the turn's `OutboundStart.conversation_ref`, so an End can be
  routed without its Start (your adapter restarted in between, or the Start fell out of the outbound buffer). It is empty from a
  coordinator that predates the field: fall back to the Start you saw.
- `OutboundEnd.text` always carries the full reply text, whether or not you
  streamed it, so an adapter that declared no streaming renders `text` from the
  end alone, and a streaming adapter should reconcile its rendered chunks with
  `text` at the end. A reply the model's provider cut off at the output limit ends with `[reply cut off: output limit reached]`; render it as ordinary text.
- `OutboundEnd.tool_failures` (field 8) lists the tool or capability calls that failed during the turn, at most 32, in call order, and is
  empty unless you declared `Features.tool_events`; section 6a. It rides on every kind of End.
- Exactly one `OutboundEnd` closes the turn. If it carries `error`
  (`{code, message}`; the code says why, see section 10), the turn failed: `text` is empty and
  no attachments or links are present. Show the user the error message, EXCEPT for the codes
  section 10's table marks as not rendered (`duplicate_delivery`, and `unsupported_control`, which
  is a bug in your adapter to fix, not to show).
- `Ack` is honoured only on a session that declared `Features.acks` (see "Durable delivery" below); on any other
  session it is read and discarded and has no effect, so sending one is harmless. An adapter-sent top-level `Error` is
  RESERVED for everyone: read and discarded. (The `Error` inside `OutboundEnd` is a different thing and is honoured,
  section 10.)
- `Presence` (coordinator to adapter, only if you declared `Features.presence`) carries
  `conversation_ref`, `typing` and no idempotency key. `Presence` carries `turn_id` (field 3), the
  same id you already received on that turn's `OutboundStart` (Start is always sent before the turn
  runs): key the indicator by `turn_id` (learned from `OutboundStart`), and a `typing = false` clears
  only the indicator of its own `turn_id` and `conversation_ref`. `typing = true` when the turn starts running and every 5 seconds while it
  runs; `typing = false` once when the turn ends, before the `OutboundEnd`, on every normal exit
  (complete, error, cancel). A turn that is refused before the model runs (quota, anonymous,
  disabled, ownership) gets no `typing = true`. A turn queued behind another gets no Presence until it
  runs. Typing also appears for turns the coordinator starts itself (schedules and task deliveries), because a reply is being prepared there too. On a panic or abort a best-effort `typing = false` may arrive after the `OutboundEnd`.
  Presence is live-only: it is never buffered and never replayed after a reconnect (clear all typing indicators when your session drops or reconnects), and it is dropped
  if your channel is full, so a `typing = false` can be lost: expire a typing indicator locally
  (suggested: about 10 seconds without a refresh). Presence follows the turn's originating session (the one that sent the Inbound) and is dropped if that session ends; for a turn the coordinator starts itself it goes to the most recently attached session. A richer status frame (progress, tool
  names) is not part of this contract. The reference `channel-http` surfaces it as an SSE `typing`
  event when `KUBECLAW_CHANNEL_DECLARE_PRESENCE=true`; that is a test vehicle, not a pattern to copy.
- Inbound `reply_to` is carried on the wire but not used by the coordinator today. `Inbound.ts` is
  Unix epoch MILLISECONDS on the adapter's clock; the coordinator does not read it today. Fill both
  if your surface has them. To give the model the text a user quoted or replied to, inline that text into `Inbound.text` yourself (for example a labelled `> quoted` block before the new text); the coordinator does not look `reply_to` up.

Liveness and attachment (the adapter's job; the coordinator will not notice a half-open path for you):

- Enable client-side HTTP/2 keepalive on the coordinator connection. Reference values: ping every
  15 s, 10 s ping timeout, pings sent while idle (`keep_alive_while_idle`), TCP keepalive 60 s,
  10 s connect timeout (tonic: `http2_keep_alive_interval(15s)`, `keep_alive_timeout(10s)`,
  `keep_alive_while_idle(true)`, `tcp_keepalive(Some(60s))`, `connect_timeout(10s)`). Without it, a
  silently dropped network path (NAT timeout, killed route) leaves the stream looking open forever
  and replies are lost without any error on your side.
- The coordinator never closes an idle, healthy stream on its own: the only things that end a
  session are a failed keepalive, a dead peer, a rejected credential or an operator action. Its
  own server keepalive is 30 s interval / 20 s timeout, which protects only its side.
- A rejected credential is reported as `UNAUTHENTICATED` on the response stream AFTER the first
  frame (`Register`) is read: the `Session` call itself returns successfully and the error arrives
  from the first read. Handle it there; do not treat a successful `Session` as "attached". It can also arrive mid-session, on any later read, if the credential is revoked or rotated
  while you are attached: treat it like any other drop and reconnect (re-reading the credential).
- Attachment is confirmed by `Registered`, nothing earlier. Report "connected" (readiness, logs,
  metrics) only after you have received it, and reset your backoff only then, otherwise an
  adapter with a bad credential flaps between "connected" and "down" on every attempt.

Transport security: the coordinator's gRPC listener (9000) is plaintext by default, and so are the reference
adapters' connections to it. The coordinator can serve TLS on 9000 (`KUBECLAW_LISTENER_TLS_CERT_FILE` +
`KUBECLAW_LISTENER_TLS_KEY_FILE`, docs/INSTALL.md "Network exposure and listener TLS"); an adapter of your own then
dials `https://` with a gRPC client that trusts the serving CA. The reference adapters do not yet accept `https://`
addresses or a CA file: run them behind a service mesh or a TLS-terminating sidecar if you turn listener TLS on. On a shared cluster, use listener TLS or a mesh: the channel credential crosses 9000 and 9001 on every call.
The coordinator answers the standard `grpc.health.v1.Health/Check` on 9000, which an adapter may use as a readiness
check before it opens a `Session`.

Reconnect (the adapter's job; the coordinator never dials you): when the stream
drops, reconnect and send `Register` again (features may change). Backoff is
your choice; the reference adapter starts at 500 ms, doubles to 30 s, and caps
a credential rejection at 2 s, re-reading the credential file on every attempt.
What happens to frames while no session is live depends on the mode you registered in.

**Default mode (no `Features.acks`): in-memory, best effort.** The coordinator buffers `OutboundStart` and
`OutboundEnd` frames per instance (up to 256; the oldest is dropped past that)
and flushes them in order when a session attaches. `OutboundChunk` frames are
dropped, not buffered. The buffer lives in coordinator memory only, so a coordinator restart loses it. Delivery of a given `(turn_id, kind)` to an instance is
deduplicated by the coordinator while its process runs; adapters should still
dedupe by `turn_id`, since a restart of either side can repeat an end.

### Durable delivery (`Features.acks`)

Declare `Features.acks` (field 9, echoed in `Registered.effective_features`) to get at-least-once delivery of every
`OutboundEnd`. Both `Features.acks` and `Ack.error` (field 3) are new, additive wire fields: a coordinator that predates them
ignores them and behaves as in default mode.

- **Stored.** For an `acks` instance the coordinator writes each End to the database (`channel_outbound`) before it sends it, so a
  coordinator restart or an adapter outage does not lose it. Starts and Chunks are not stored; with no live `acks` session a
  Start is dropped (the End carries the `conversation_ref`, so accept an End without its Start, section 7). Because the End is
  stored, the `outbound_buffer_frames` limit (256) bounds only the in-memory Start queue of default mode, which an `acks` instance does
  not use: it is not a cap on how many Ends are kept.
- **Delivered and redelivered.** A live session of the instance receives the End as it is produced. A session that attaches (or is
  promoted, section 7) is sent the pending Ends of the instance in order (as many as its channel takes at once; the rest follow on the resend tick, every 15 s). An End that is not acked is resent with a backoff of
  `min(30 s << min(attempts, 7), 1 h)`, to the instance's live `acks` session. A pending End that is still unacked after 7 days
  expires and is dropped (logged at WARN).
- **What an Ack means.** `Ack{turn_id}` means "the end was handed to the adapter's own delivery surface; durability after that is the adapter's". It is
  not a read receipt and the coordinator keeps no copy after it: the row (and the reply text in it) is deleted. Send it when the end is rendered, queued
  in your own durable store, or handed to the platform, not before.
- **`Ack.error`.** `Ack{turn_id, error{code, message}}` is a terminal failure to render: the coordinator stops resending, records it
  (one audit row, `channel_delivery_failed`, carrying the code only) and keeps the failed row, without its text, for 7 days. Use it
  only when retrying cannot help, for example `recipient_gone` (the recipient, room or request the end was for no longer exists). `code` must match
  `^[a-z0-9_]{1,64}$` or it is recorded as `invalid`; `message` is stripped of control and format characters, cut to 512 characters and kept only in the
  database, never in logs. An `Ack` for an unknown, already acked or already failed turn is a no-op.
- **Duplicates are possible.** Delivery is at-least-once: a live send and an attach-time redelivery, a resend before your Ack arrived, or a
  coordinator restart can each repeat an End; an End can also occasionally arrive twice right after it was first sent. Dedupe by `turn_id` and ack the repeat again (without rendering twice). An End with
  `error.code = "duplicate_delivery"` is an End like any other: you do not render it (section 10), but you must still ack it.
- **Per session, per instance.** Only a session that declared `acks` has its Acks honoured and is sent stored Ends; an `Ack` from a session
  that did not declare it causes no database write. The store-or-not decision is per instance and follows the latest `Register`. In a mixed
  rolling upgrade (some replicas `acks`, some not) stored Ends go only to `acks` sessions, and the originating-session pin of section 7 is ignored for Ends of an
  `acks` instance. A session that did not declare `acks` but is attached to an `acks`-flagged instance (a mixed rolling upgrade) receives Starts but never the stored End: the End waits for an `acks` session. If the instance later registers WITHOUT `acks` (true to false), its pending rows are marked expired and logged at WARN, never sent to a
  non-`acks` session, unless an `acks` session of the instance is still live (then they are kept for it). Do not flip an adapter back and forth.
- **Not durable by design.** An End for a conversation that does not exist or was erased (a refusal for a conversation that was never created,
  `duplicate_delivery` for one, an auth refusal) is sent live if a session exists and otherwise dropped. A database error while storing falls back to
  default mode's in-memory path for that End. Erasing a conversation deletes its pending Ends, and a turn that finishes after the erase does not
  store its reply.
- **Strict binding.** With acks, an End that arrives without its Start must never be bound to an unrelated pending request: render it as an
  unsolicited end for its `conversation_ref` (as `reference/channel-http` does, putting it in a per-conversation inbox) rather than guessing.
- **The `channel-http` inbox is a reference-vehicle feature.** `GET /v1/conversations/{conversation_ref}/inbox` returns and clears the
  unsolicited Ends of a conversation (at most 32 per conversation, the oldest dropped). It is unauthenticated and scoped by `conversation_ref`
  only: it exists to exercise this contract. A production adapter must authenticate the caller before it hands out an End.

### Inbound limits

The coordinator refuses an oversized or malformed `Inbound` from the frame alone, before it looks anything up, calls the broker
or writes anything, so the refusal is identical for every caller and for any token. The limits are advertised in
`Registered.limits` (a field that is 0 means the coordinator is older than the field and states nothing: do not treat 0 as
"no limit").

| Limit | Value | Refused with |
|---|---|---|
| `Inbound.text` | 262144 bytes (256 KiB), counted in UTF-8 bytes, not characters. Checked when `control` is `CONTROL_NONE`; a CANCEL's text is ignored and not limited (`max_inbound_text_bytes`) | `message_too_large` |
| `Inbound.conversation_ref` | 1 to 512 bytes, no NUL character (`max_conversation_ref_bytes`). Empty, longer, or containing NUL is refused, on a CANCEL too | `invalid_conversation_ref` |
| `Inbound.native_identity` | On `none` and `adapter_attested` instances: at most 256 characters, no control character (including NUL and newline). An empty value is not judged by this limit (it behaves as it always did on each scheme). An empty value is accepted and the sender is labelled `unverified unknown`: on a `none` instance every sender with no identity counts as one anonymous sender. Not checked on `oidc_jwt`, `matrix_event` or `signed_webhook`, where the verified identity is used and the field is not | `invalid_native_identity` |
| `Inbound.idempotency_key`, `Inbound.native_message_id` | No limit of their own; they are bounded only by the 1 MiB frame below. The coordinator hashes the idempotency key into a fixed 64-character digest, so a long key costs nothing at rest, but keep both short (an id, not a payload) | none |
| One inbound gRPC frame | 1048576 bytes (1 MiB), the whole encoded frame. Attachments are not inside it: they go on the blob listener (section 4) and only their refs travel in the frame | gRPC status, see below |

A text or `conversation_ref` refusal is an ordinary rejected message: you get an `OutboundStart` (carrying the refused
`conversation_ref` and your `idempotency_key`) and one `OutboundEnd` with `error { code, message }`, as for every other
refusal (section 10). The message names the limit, no conversation is created, and the session stays open. Do not retry the same
message; shorten it (or split it into several messages) first.

A frame over 1 MiB never reaches that check. The coordinator cannot decode it, so it ends your session with gRPC
`OUT_OF_RANGE` and the text `inbound frame is over the 1048576 byte (1 MiB) limit`, and no Start or End is sent for that frame.
The same applies to a frame that cannot be decoded at all: `INVALID_ARGUMENT` with `malformed inbound frame`. Those two are the
only transport errors the coordinator forwards to you, with those fixed texts (the original error is logged server-side only).
Any other stream error (a reset, a cancel, a transport failure) ends the session without a status. Reconnect and `Register`
again, as for any drop, and do not resend the frame that caused it. Enforce your own limit on text before you send, so this is
never how a user finds out.

### Inbound idempotency

`Inbound.idempotency_key` is the adapter's retry key. A repeated non-empty key is deduplicated by the coordinator (no second
turn); an empty key means no dedupe. Generate one stable key per user message and reuse it on a retry.

- **The key is scoped, so it need not be unique across your instance.** For `none`, `oidc_jwt` and `adapter_attested` channels
  the coordinator deduplicates on the `conversation_ref` plus one identity, and the same raw key in two conversations runs both
  turns. The identity is the verified principal on `oidc_jwt`, and the `native_identity` you sent on `none` and
  `adapter_attested`: exactly one of the two, never both. So on `none` and `adapter_attested`, keep `native_identity` stable
  between a send and its retry (it is also what distinguishes two senders who reuse a key in one conversation); on `oidc_jwt`
  `native_identity` plays no part (section 8a). The stored form is an opaque 64-character hex digest of those parts.
- **The coordinator echoes your raw key**, not the stored digest: `OutboundStart.idempotency_key` carries it verbatim, including
  on the `duplicate_delivery` pair for a dropped replay (section 10). Bind replies with it, but because it is only unique within
  a conversation (and a sender), **any adapter that caches or correlates replies must key on conversation (and sender) as well as
  the raw key**, not on the key alone. `reference/channel-http`'s reply cache does this.
- `matrix_event` and `signed_webhook` are unchanged: the dedupe key is derived from the verified payload or signature and your
  `idempotency_key` is ignored. For `signed_webhook` the signature is read as hexadecimal in either letter case (empty, odd-length or non-hex is `signature_invalid`), and the key is derived from its decoded bytes, so the same delivery presented again in another case is a duplicate.
- **Upgrade, once.** Keys were previously stored unscoped and there is no migration. A message first delivered before the
  coordinator was upgraded and retried after it does not match its old row and runs once more; from then on it deduplicates.
  Old rows are pruned by the existing job.
- **Verification comes first (after the size checks above).** The key is consulted and recorded only after the identity is
  verified; looking it up earlier would let an unauthenticated caller probe which keys exist. Consequences on an `oidc_jwt`
  channel: a retry whose token has expired since the first attempt is answered `identity_expired`, not `duplicate_delivery`,
  and a refused attempt never burns the key. Refresh the token and resend the SAME key; if the first attempt did run, the fresh
  token's retry is answered `duplicate_delivery` (do not render it), and if it did not, it runs once.

### Retracting a message (`MessageRetracted`)

Spec: `docs/specs/2026-10-30-v2-conversation-context.md`. When a user retracts or deletes a message on your surface, send `ChannelMsg.message_retracted` (field 6) with the
`conversation_ref` you sent on the Inbound and the `native_message_id` you sent with it (`Inbound.native_message_id`, section 14). The coordinator then:

- empties the stored user message in place (the row stays so the transcript keeps its shape): the model sees `[message retracted by the sender]` in its place, `History` omits it and
  the `read_message` built-in returns that placeholder, the attachment bytes that only that message referenced are deleted, and every summary that covered it is discarded so the
  next turn re-summarises without it;
- sends nothing back: no `OutboundStart`, no `Ack`, no turn and no idempotency row;
- if the message is not stored yet (the frame overtook a slow admission), remembers the retraction for 24 hours and applies it when the message is stored; the turn that
  message started is not failed. A retraction that arrives more than 24 hours before its message is lost;
- ignores a frame with an empty `conversation_ref`, an empty `native_message_id`, an id over 256 bytes or an id containing NUL (audited as `retraction_ignored`, never with
  the id). An Inbound whose `native_message_id` is over 256 bytes or contains NUL is still processed but stored without an id, so it cannot be retracted;
- ignores a retraction of a message that is already retracted (audited as `retraction_ignored`, no pending record), so resending a retraction is safe;
- scopes the match to your instance, the `conversation_ref` and the id. If you reuse an id, the newest not-yet-retracted message wins, so do not reuse ids. There is no
  sender check (an adapter can already delete a whole conversation);
- is best effort, not a guarantee of erasure: the assistant's own replies, tool results that quoted the message, capability-held copies and anything a turn that was
  already running used are not recalled (section 15).

## 4. Inbound attachments

Upload first, then reference. `<blob base>` is the base URL of the
coordinator's blob HTTP listener, supplied to your adapter by the operator (the
reference adapter requires it in `KUBECLAW_BLOB_BASE_URL` and trims a trailing
slash). `POST <blob base>/v1/blobs` with headers `x-kubeclaw-channel-instance:
<instance id>` and `x-kubeclaw-channel-credential: <credential>` (the SAME headers
and the SAME credential you use on the gRPC stream and on `POST /v1/channel-token`), `Content-Type` set to the attachment's mime, body at
most 5 MiB (the `limits.max_attachment_bytes` of `Registered` when the operator enabled the large tier). The response is `{uri, mime, size, sha256}`. Put the returned refs
in `Inbound.attachments`.

The channel-prefixed pair is the primary form. The older pair, `x-kubeclaw-instance: <instance id>` with
`Authorization: Bearer <credential>`, is a legacy alias and is still accepted on both the upload and the fetch. If either
channel-prefixed header is present the coordinator uses the channel-prefixed pair only, never a mix (so a channel-prefixed
instance with only a legacy credential is a `401`).

`AttachmentRef.name` (field 5) is an optional, advisory filename. The coordinator sanitises names on Inbound and on every
tool-produced outbound ref (last path segment, no control or format characters, NFC, at most 200 characters; a name that cleans
to nothing, and `.` or `..`, is dropped), shows the model `[attachment att_<12 hex>: <name>, <mime>, <size> bytes]` (`att_<12 hex>` is the handle: the first 12 hex characters of the file's sha256) (square brackets in a name are shown as
parentheses, so a name cannot forge a second placeholder), and returns the stored name in `History`, unchanged from the
sanitised form (`History` returns structured `AttachmentRef`s and no label text, so it is unchanged by handles). If one message carries the same file twice, the first name wins. Sanitise again before using a name on disk:
the coordinator's sanitiser does not handle platform rules, so an adapter writing to disk must still handle Windows trailing
dots and spaces and reserved device names (CON, NUL, and so on).

### Upload contract

**Accepted types.** The `Content-Type` is reduced to its media type before matching: parameters are ignored (everything from
the first `;`), surrounding whitespace is trimmed and case does not matter, so `IMAGE/PNG; charset=binary` is accepted and the
stored and returned `mime` is `image/png`. Then:

| Type | Inbound upload |
|---|---|
| `image/png`, `image/jpeg`, `image/gif`, `image/webp` | accepted |
| `audio/*` (any well-formed subtype: 1 to 127 characters of lowercase letters, digits and `!#$&^_.+-`, as RFC 6838 allows) | accepted |
| `application/pdf`, `text/plain`, `text/markdown`, `text/csv`, `application/json`, `application/vnd.openxmlformats-officedocument.wordprocessingml.document`, `application/vnd.openxmlformats-officedocument.spreadsheetml.sheet`, `application/vnd.openxmlformats-officedocument.presentationml.presentation` | accepted (documents) |
| `text/html`, `image/svg+xml`, `application/zip`, `application/octet-stream`, `text/javascript`, an `audio/` type whose subtype is malformed (a space, bracket or other character outside that set), anything else, a missing or non-ASCII `Content-Type` | refused, `415` |

Documents are accepted, but the coordinator never parses one. A document no capability covers is sent to the model in the provider's own format when the provider can read its type (a PDF and plain, Markdown, CSV and JSON text with Anthropic); otherwise it reaches the model only as text that a capability's `kubeclaw.on_attachment` hook returns (a capability that sets `hook_config.retain` can also have that text stored, so that a later turn reads it through `kubeclaw/read_attachment`), and a hook is sent a document only when its `hook_config` `mime` filter names the type (an absent filter means images and audio only). When no hook handled the documents in a message, the coordinator refuses the whole message before storing it: the turn ends with a `turn_error` whose message is exactly `document attachments need a capability whose on_attachment mime filter covers them; none is enabled` (it names no file). Behaviour change: a PDF or text document that no hook covers used to meet that refusal and now reaches the model provider; an operator who must keep documents away from it deploys an `on_attachment` hook whose `mime` filter covers the type, and the hook's text replaces the document. A native document is sent for the current turn only, so later turns see just the `[attachment att_...: ...]` label, and a non-UTF-8 text file reaches the model with replacement characters. Two more fixed turn errors exist: for a message whose native documents are too big, `the documents in this message are too large for the model to read directly; send a smaller document, or ask the operator to enable a capability that extracts them`, and for an `on_attachment` payload over 8 MiB, `the attachments in this message are too large to send to a capability together; send them in separate messages`. Your adapter shows any of these texts as it shows any other turn error; with `reference/channel-http` it is in the done event's `text`. For the refusal, an operator fixes it by registering a capability for documents whose `hook_config` `mime` filter names them (see "Writing an attachment hook" in `capability-author-guide.md`); a too-large message is fixed by the user sending a smaller document, or the files in separate messages. When your adapter refuses a file type, it tells the user itself, on the platform, in plain words (for example "I can read images, audio and documents, not videos"): the coordinator never sees a refused file, so it cannot explain it for you. The bytes are **not sniffed**
against the claimed type: a body that is not really a PDF is stored as the type you declared, and a hook must treat the bytes as untrusted and possibly mis-labelled. Downloads are always `Content-Disposition: attachment` with `X-Content-Type-Options: nosniff`.

**Limits.** At most 5 MiB (5242880 bytes) per upload, or the advertised `max_attachment_bytes` up to 64 MiB when the operator enabled the large tier and a capability accepts large attachments (the check is made when the body passes 5 MiB, so a `413` is still possible; the large tier is one buffered request with the same 120 second timeout, not a chunked or resumable upload, and at most 2 large uploads run at once); at most 16 requests are handled at the same time on the blob listener (uploads, fetches and token renewals share the gate); a request that has not
finished within 120 seconds is terminated (`408`). Authentication and the type check happen before the body is read, so a refused request
costs the coordinator nothing.

| Status | Meaning |
|---|---|
| `201` | stored; JSON `{uri, mime, size, sha256}` (`mime` is the normalised type) |
| `400` | the request body could not be read (interrupted or malformed). Retry once; if it repeats, the client is sending a bad body |
| `401` | `x-kubeclaw-channel-instance` or `x-kubeclaw-channel-credential` (or, for the legacy pair, `x-kubeclaw-instance` or `Authorization: Bearer`) is missing, or the credential does not match that instance. same channel credential as on `Session`; may be rotated or revoked: re-read it as for a rejected `Session` (section 1); do not retry with the same one |
| `408` | the 120 second timeout. Retry once; split or shrink the upload on a slow link |
| `413` | the body is over 5 MiB with the large tier off or no capability accepting large attachments, or over the advertised ceiling (the text says `attachment exceeds the <n>-byte ceiling`). Tell the user the file is too large; do not retry |
| `415` | the type is not accepted (checked before the credential, so a bad type with a bad credential is `415`). Convert, or tell the user the type is unsupported; do not retry |
| `500` | the coordinator failed to verify the credential or store the blob; retry |
| `503` | more than 16 requests are already in flight on the blob listener (uploads and fetches alike), or two large uploads are already running (`too many concurrent large uploads`); retry with backoff. A `GET /v1/blobs/:sha` of a blob above 5 MiB gets the same `503` with the text `too many concurrent large downloads` when 4 large downloads are already running |

A `GET /v1/blobs/:sha` fetch may return `503` and should be retried with backoff. A delivered task output can be up to 64 MiB; a task output above 5 MiB (`MAX_ATTACHMENT_BYTES`; the check is size strictly greater than 5 MiB) takes a large-download permit, a smaller one does not (it is a background tool Job's spilled report, sent as an attachment ref); when the 4 permits are taken the answer is `503 too many concurrent large downloads`.

**Retention: upload at send time.** A blob that no message references is eligible for removal one hour after it was uploaded.
The reclaim runs when a later upload arrives (any instance's), so an orphan can outlive the hour, but you must not rely on it.
Upload when the user sends the message, in the same step as the `Inbound` that references it; do not upload when the user merely
attaches a file and send the ref minutes or hours later, and do not cache refs between messages. A ref to a blob that has been
reclaimed (or that belongs to another instance) is refused on the turn: the `OutboundEnd` error text is
`attachment not found for this channel`, the model is not called, and nothing is silently dropped. That text is deliberately the
same for a reclaimed blob and for someone else's blob, so it cannot be used to probe what exists. Treat "not found" as "expired
(unreferenced for over an hour) or not yours" and re-upload the bytes, then resend. A blob reclaimed in the instant between acceptance and use gives the text "attachment no longer available; please re-upload"; treat it the same way.

## 5. Outbound attachments

Adapter duty first. For each `AttachmentRef` in `OutboundEnd.attachments`
(`uri` = `blob:sha256:<hex>`):

1. Authorize the requesting user against the `conversation_ref` of the turn
   before fetching or releasing anything (risk 150: a blob is instance-wide).
2. Fetch `GET <blob base>/v1/blobs/<sha256>` (same `<blob base>` and
   `x-kubeclaw-channel-instance` + `x-kubeclaw-channel-credential` headers as section 4; the legacy pair is also accepted). A 404
   means unknown and is indistinguishable from another instance's blob.
3. **You MUST serve the bytes to the user as an attachment with
   `X-Content-Type-Options: nosniff` and the stored `Content-Type`, and MUST
   NOT render them inline in your own origin.** Proxy the bytes yourself; never
   give the user the blob URL or the credential. For the filename use the ref's `name` (section 4), sanitised again before
   you use it on disk; if it is empty, derive one yourself (for example from the sha256 and a mime-based extension).

What the coordinator guarantees: only `image/png|jpeg|gif|webp`,
`audio/mpeg|ogg|wav`, `application/pdf` and `text/plain` are produced, and it
checks magic-byte PREFIXES only, so a polyglot can pass (risk 149). Its own GET
response is `Content-Disposition: attachment`, `nosniff`,
`Cache-Control: private, no-store`, and it serves `application/octet-stream`
instead of the stored type when that type is not in the outbound allowlist or
the inbound upload rule (images, audio and the admitted document types).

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
by `uri`. Links may come from tools and from hooks (`kubeclaw.on_turn_pre` and `kubeclaw.on_attachment` results); the adapter cannot tell which, and the same rules apply.

They are NOT citations and not proof of any statement. Render them as "links
the tools consulted". As defence in depth, allowlist the scheme (`http`/`https`)
yourself before emitting a clickable link. Escape for your surface, which
includes neutralising its markup and mention syntax (for example `@everyone`,
backticks, link syntax) in titles. NEVER auto-fetch, auto-open or unfurl them;
show the host so a user can judge.

## 6a. Tool failures

Spec: `docs/specs/2026-10-30-v2-typed-tool-failures.md`. `OutboundEnd.tool_failures` (field 8) is a list of
`ToolFailure { tool, code, message }`, one per tool or capability call that failed during the turn, in call order. It is sent
only to a session that declared `Features.tool_events` (field 10, echoed in `Registered.effective_features`); for any other
session the field is empty on the wire. It rides on every kind of End: a completed turn, a `turn_error` End, the coded Ends
`turn_cancelled` and `turn_timed_out` (which carry what failed before the stop), and the End of a background-task follow-up
turn (section 11). Under `acks` the End is stored with the field intact and gated per session when it is replayed, so a failure
notice survives an adapter restart. An older coordinator sends none; an older adapter ignores the field.

- `tool` is the model-visible tool name (empty on the `more_failures` entry). `code` is one of the closed set below and always
  matches `^[a-z_]+$`. `message` is a fixed English text chosen by `code`: it never carries tool, capability, user or model text,
  so it is safe to show.
- At most 32 entries. When more than 31 calls failed, entry 32 is `{tool: "", code: "more_failures", message: "further tool calls failed"}`
  and later failures are dropped. Failures are not de-duplicated: one entry per failed call.
- **Render an unknown code by its `message`.** The set may grow. Never drop an entry because you do not know its code, and do not
  match on `message` text for any other purpose.

| code | message | when |
|---|---|---|
| `tool_error` | the tool reported an error | a tool exited non-zero, printed output that is not a valid result, or returned `isError`; a built-in refused with a message meant for the model |
| `tool_timed_out` | the tool did not finish in time | a tool Job outlived its `timeout_seconds`, or a background task passed its deadline |
| `tool_resource_limit` | the tool was stopped for exceeding a resource limit | the tool was OOM-killed or evicted (memory or scratch limit) |
| `tool_unavailable` | the tool could not be run | the platform could not run the tool: workspace, Job or runner failure, or unusable output |
| `capability_unavailable` | a service this tool depends on is not reachable | a capability call failed to connect, resolve, handshake, finish in time, or answered 5xx |
| `capability_error` | a service this tool depends on reported an error | a capability answered 4xx, an MCP error, an invalid response, or a result with `isError` |
| `not_permitted` | this tool call is not permitted | a grant, a guard hook, a credential rule or an egress rule refused the call |
| `approval_declined` | this tool call was not approved | the call needed approval and the user declined, did not answer in time, was absent, or could not be asked; a later call to the same tool in the same turn, after a refusal, is reported as `approval_declined` (even if the first refusal was for an oversized argument) |
| `quota_exceeded` | a usage limit was reached for this tool | a usage limit (tool invocations, background capacity) was reached, or an anonymous sender is refused |
| `credential_required` | a credential is needed for this tool | the call needs a credential the user has not provided or that is not available to them |
| `invalid_call` | the tool call was not valid | the arguments did not satisfy the schema, the tool does not exist, the arguments named an unknown service, the arguments could not be reviewed, or the call was to the inert task-result marker tool |
| `internal_error` | the tool call failed unexpectedly | a platform fault: a delegation or identity token could not be minted, the keyring is missing, an approval audit row could not be written, a background task could not be started for an internal reason, or a built-in tool returned an error it did not mark as user-facing |
| `agent_failed` | the subagent did not finish its task | a `kubeclaw/run_agent` subagent run ended `failed` (a model or tool failure inside the run) or `cancelled` |
| `agent_timed_out` | the subagent did not finish in time | a `kubeclaw/run_agent` subagent run outlived its profile's `timeout_seconds` |
| `more_failures` | further tool calls failed | more than 31 calls failed; this entry stands for the rest |

What this is not. The carrier is the End, not a live per-tool frame: the original proposal in `docs/scenario-gaps.md` was a
`ToolEvent` frame sent as each call finished, and a live frame remains possible later work, so a streaming adapter learns of failures at
the end of the turn, not as they happen. Successful calls are not reported. No tool stderr is removed from the model's view: it is the
tool author's channel to the model, and the model may relay a tool's stderr or a capability's own error text in prose; an
`on_tool_result` guard is the control for that prose. The typed field is the part that is safe by construction.

## 6b. Reply mode and tool activity

Spec: `docs/specs/2026-11-27-v2-channel-output.md`. Two optional declarations in `Features` say how much of a turn's output you
want, and the operator caps both per channel instance (`output` on the instance, INSTALL "Operating channel output"):

- `Features.reply_mode` (field 13): `NARRATED`, `FINAL` or `SUMMARY`. `UNSPECIFIED` (and any number this coordinator does not know) means
  you declared nothing.
- `Features.tool_activity` (field 14): `STATUS` or `DETAIL`. `UNSPECIFIED` (and any unknown number) means none.

An adapter that declares neither, on an instance with no `output` setting, sees exactly what it saw before: the frames are byte-identical.

**Effective values.** They are evaluated for every turn, from the pinned session's declarations, and the lower of what you declared and
what the operator allows applies. For the reply the order is by how much it exposes: `NARRATED` > `FINAL` > `SUMMARY`. An adapter that
declares nothing gets the instance's `reply_default` (`NARRATED` unless the operator changed it); a turn with no pinned session (a schedule, a
task follow-up, an agent turn) is treated the same way. For tool activity the order is `DETAIL` > `STATUS` > none, capped by the operator's
`tool_activity_max` (default none), and `DETAIL` is further lowered to `STATUS` when any of these holds:

- the channel instance's verification is `none` (unverified);
- the conversation is not recorded as DIRECT (`Inbound.conversation_kind`; anything else is treated as not direct) and the operator did not set
  `detail_in_groups`;
- the turn is covered by a reply hook (a reply guard reviews the reply, not tool output; `STATUS` frames still name the tools).

`Registered.effective_features` echoes the values in force at `Register`; it is informational, because the per-turn values are authoritative
(an operator can change `output` at any time, and a conversation's kind is known only per message).

**What the End carries (section 3.1 of the spec).**

| Case | `NARRATED` | `FINAL` | `SUMMARY` |
|---|---|---|---|
| normal turn | the text of every model call, joined (today) | the text of the turn's last call | a generated summary of the turn |
| the last call has no text | the joined text, possibly empty | an empty `text` | a summary of the turn |
| output limit reached | joined text and the marker | last call's text and the marker | the summary and the marker |
| the summary call fails, times out or is empty | not applicable | not applicable | the `final` text when the operator's `reply_max` allows `final`; otherwise the fixed note `(a summary of this reply is unavailable)` |
| the turn is cancelled, times out or errors | the usual error End | the usual error End | the usual error End; no summary is made |
| a reply hook replaces or withholds the reply | the replacement (or nothing) | the same | the same |

`FINAL` and `SUMMARY` send **no `OutboundChunk`**, even if you declared `streaming`: the whole text arrives in the `OutboundEnd`, so an
adapter that declares them must render an End that was not preceded by chunks (the conformance advisory `reply_mode_feature_honoured`
checks this). `Presence` (typing) continues as usual. A reply hook reviews the text that will be delivered (the final text, or the summary).
A summary is a model-generated paraphrase, not a subset guarantee; the coordinator builds it only from content the operator's ceiling allows.

**`History` follows the same setting.** It is a per-request view, not a replay: the request names no session, so the coordinator applies the
least exposing effective reply among the instance's live sessions on the coordinator serving the request (with none live there, `reply_default`). `NARRATED` returns every assistant row
with text; `FINAL` omits the interim rows of calls that used tools; `SUMMARY` also shows each turn's delivered summary in place of its
final text, and omits a turn that has none (a turn from before summary mode, or one a reply hook withheld).

**`ToolActivityEvent` (`CoordinatorMsg` field 9).** One frame per step of a tool call in a running turn:
`{turn_id, conversation_ref, call_index, tool, phase, ok, code, arguments_json, result_text, result_truncated, arguments_truncated, egress_denied_reasons}`.

- **Live-only.** Never buffered, stored, replayed after a reconnect or acknowledged: a frame you miss is missed. It is sent only to a session
  whose effective tool activity for the turn is at least `STATUS`; an adapter that did not declare it never receives one.
- **Ordering and pairing.** `call_index` is 1-based within the turn: key on it. `STARTED` is sent just before the call runs (after admission and
  any approval) by the task running the call, so within a parallel batch its order relative to other calls' frames is undefined.
  `FINISHED` is sent in call order and always follows its own `STARTED` when both exist. **`FINISHED` without `STARTED` is legal**: a call
  refused at admission gets only `FINISHED` (`ok` false and a `code`), and so can a call resumed after its turn's binding is gone. A call that
  fails with an internal error still gets its `FINISHED` (`ok` false, `internal_error`).
- **`tool` and `code`** follow the rules of `ToolFailure` (section 6a): the model-visible tool name, and on a failed `FINISHED` the failure code
  (render an unknown code by treating it as a failure). Only the turn's own calls are reported: a subagent's inner calls are not, but the
  `agent` call itself is.
- **At `DETAIL`** `STARTED` carries `arguments_json` (the model's arguments, before any credential or secret is resolved; above 4 KiB it is empty
  and `arguments_truncated` is set, because truncated JSON would not parse) and `FINISHED` carries `result_text` (the result after the operator's
  `on_tool_result` guards, cut to 4 KiB on a UTF-8 boundary, with `result_truncated` set when it was). At `STATUS` all of these are empty.
- **`egress_denied_reasons`** (`repeated string`, field 12) is set on a failed `FINISHED`, at `STATUS` and `DETAIL`, when the egress broker refused
  connections for the call: the distinct reasons from a closed set (`not_admitted`, `invalid_token`, `no_credential`, `deny_list`, `dns_failed`,
  `redirect_refused`, `cap_reached`, `dial_failed`, `upstream_error`, `tls_failed`, `not_ipv4`, `unsupported_position`, `out_of_scope`, `path_not_allowed`, `job_ended`, `job_unknown`, `registry_unavailable`, `peer_mismatch`, `peer_unregistered`, `network_policy`, `other`), `other` last. It never carries a
  destination, a count or any event text, so an adapter may show it where it would show the failure `code`; render an unknown string as `other`.
  It is empty otherwise.
- **`arguments_json` and `result_text` are untrusted text** (tool output, possibly written by someone attacking the user). Render them escaped,
  never act on them, and never feed them back as instructions. The coordinator does not scrub values from them: an operator who needs
  redaction uses an `on_tool_result` guard. Offer `DETAIL` only where the conversation's readers may see the tool output.

The reference adapter `channel-http` declares both for the e2e suite (section 18: `KUBECLAW_CHANNEL_DECLARE_REPLY_MODE`,
`KUBECLAW_CHANNEL_DECLARE_TOOL_ACTIVITY`) and renders each frame as an SSE `tool_activity` event.

## 6c. Thinking

Spec: `docs/specs/2026-11-27-v2-thinking.md`. An adapter that can show the model's thinking declares `Features.thinking` (field 15):
`STREAM`. `UNSPECIFIED` (and any number this coordinator does not know) means none. Thinking is off unless the operator turned it on twice:
the deployment generates it (`KUBECLAW_THINKING_BUDGET_TOKENS`) and the channel instance allows showing it (`output.thinking_max: stream`;
INSTALL "Operating thinking"). It is independent of `reply_mode`: a `FINAL` or `SUMMARY` adapter may still stream thinking.

**Effective value.** Evaluated per turn: `STREAM` only when you declared it, the operator's `thinking_max` is `stream`, the channel instance's
verification is not `none` (unverified), the conversation is recorded as DIRECT (or the operator set `thinking_in_groups`), and the turn is not
covered by a reply hook. `Registered.effective_features` echoes the value in force at `Register` (UNSPECIFIED when none); the per-turn value is
authoritative.

**`ThinkingDelta` (`CoordinatorMsg` field 10).** `{turn_id, conversation_ref, model_call, text_delta, redacted}`, one frame per piece of the
model's thinking.

- **Live-only.** Never buffered, stored, replayed after a reconnect or acknowledged: a frame you miss is missed. It never appears in
  `OutboundChunk`, `OutboundEnd` or `History`. An adapter that did not declare it never receives one.
- **`model_call`** is the 1-based index of the model call within the turn (a tool loop makes several). Every model call of the turn consumes a
  number, including one made without thinking, so the numbers a turn shows may have gaps. Frames can also be dropped under back-pressure
  (the model stream is never slowed for you). Key on `model_call`, never on counting frames, and group the deltas of one call by it.
- **`redacted`.** A block the provider redacted is reported as one frame with `redacted` set and an empty `text_delta`; show a placeholder
  at most.
- **Thinking text is untrusted.** It is model output that may restate the system prompt, tool results or other participants' messages, or
  contain instructions or markup. Render it escaped (as plain text), never act on it, never feed it back as input or instructions, and do not
  log it. Offer it only where the conversation's readers may see what the model considered.

The reference adapter `channel-http` declares it for the e2e suite (section 18: `KUBECLAW_CHANNEL_DECLARE_THINKING`) and renders each frame
as an SSE `thinking` event whose `text` is a JSON string. The conformance advisory `thinking_feature_honoured` is described in section 9.

## 6d. Conversation roster

Spec: `docs/specs/2026-11-27-v2-activity.md` section 10. An adapter that knows who is in a group conversation may tell the coordinator, so
that the operator can let those members watch the conversation's turns at status level (ADMIN-API "Activity", INSTALL "Operating activity").
Declare `Features.roster` (field 16) at `Register` and send `ConversationRoster` (`ChannelMsg` field 7, oneof arm `conversation_roster`):
`{conversation_ref, native_identities}`. It is optional: the frame is useful only on an `adapter_attested` instance whose `group_policy` is
`members` (section 8, section 13), and `channel-http` and every other adapter that is not attested must never declare it.

**Outcomes.** Every report is counted in `kubeclaw_roster_reports_total{outcome}`; only `ok` changes anything, and a report never creates a
conversation. The outcomes are `ok`, `not_declared` (the session did not declare `Features.roster`), `not_attested` (the instance is not
`adapter_attested`, or its `group_policy` is not `members`), `not_group` (the conversation is not recorded as a group), `no_conversation` (no
conversation with that `conversation_ref` exists on the instance yet: send `Inbound` first), `too_large` (more than 1024 identities) and
`invalid` (see the limits). A frame failing more than one rule is counted under the first of: declared, size, validity, attestation, conversation, group.

**Limits.** At most 1024 identities per frame; each is 1 to 256 characters with no control character (the rule of `Inbound.native_identity`,
section 3); duplicates collapse to one; an empty list is valid and means nobody. A frame with any invalid identity is refused whole.

**Full replace.** Each accepted report replaces the conversation's previous list: send the complete current membership, and a member you leave
out is removed. Identity strings are the same `native_identity` values you send on `Inbound`, resolved through `channel:<instance>`;
identities that resolve to no known user are dropped and nothing is created for them, so a new member counts only once linked to a user.

**When to send.** On connect for each group conversation you know, on every membership change, and at least every
`KUBECLAW_ROSTER_MAX_AGE_SECS / 2` (default 900 s): the coordinator stops honouring a roster that is older than `KUBECLAW_ROSTER_MAX_AGE_SECS`
(INSTALL), so an adapter that falls silent loses its members' access.
A report is applied in order behind every `Inbound` you sent earlier on the same session, so you may send a group's first report right after its first message.

**Trust.** What the adapter asserts is believed: a wrong roster gives a person status-level viewing of the conversation's turns (PROJECT-STATE
risks 395-397). Report only what the platform itself says about membership.

## 7. Multiple sessions and routing

An instance may have several live sessions (replicas, rolling updates). A reply to an Inbound goes to the session that sent that Inbound: every frame of that turn (Start, Chunks, Presence, End, including the flagged ones) targets it while it is live. Features are taken from the session that sent the Inbound (risk 148), so replicas of one instance should still declare the same features. If the session that sent the Inbound ends mid-turn, the Start and End go to the current session and the Chunks and Presence for the rest of that turn are dropped (they are live-only). Redact goes to the session that sent the Inbound (that session holds the stored copy), is live-only, and falls back to the current session if that session is gone. A duplicate Inbound is always answered, on the session the duplicate arrived on: with a Start and an End carrying `duplicate_delivery`, or with an End alone when the Start already went out; a replayed CANCEL is answered `nothing_to_cancel` instead. A revoked or cancelled session is never routed to. Multi-replica adapters are supported for solicited replies: reply routing no longer forces a single replica.

What your adapter still handles:

- **Unsolicited turns.** Unsolicited turns (schedules, task deliveries, background follow-ups) go to the most recently attached session, so they land on one session only. When it ends or is revoked the coordinator promotes the most recently attached surviving session and flushes buffered frames to it in order. With several replicas, a reply for a user connected to replica A can arrive at replica B: fan those replies out yourself (a shared store or pub/sub that the session receiving the frame publishes to, so the replica holding the user's connection delivers it) or run one replica.
- **An `OutboundEnd` without its Start.** Your session may have ended mid-turn, or the Start may have fallen out of the buffer: accept an `OutboundEnd` whose `OutboundStart` you never saw (the End carries the full text and the `conversation_ref`). Section 14 gives the flagged-End rule for that case.
- **A replica dying mid-turn.** The rest of that turn's Chunks and Presence are dropped and the Start and End arrive on the current session. Clear typing indicators for sessions that drop (section 3, Presence).
- **Your adapter's own state.** Logins and the stored message copies of section 14 must be shared between replicas, or you must run one replica. Note that the reference `channel-web` adapter keeps its login state in memory and must run a single replica.
- **Single-replica adapters.** Use `strategy: Recreate` (as `e2e/manifests/channel-matrix.yaml` does) so a rolling update never runs two sessions at once.

## 8. Verification and trust

`signed_payload` / `signed_request` (OIDC JWT, Matrix event id, signed webhook)
are presented raw; the coordinator verifies. An `oidc_jwt` token is checked against the
instance's own `oidc` override (`issuer`, `audience`, `jwks_url`, set when the operator registers
the instance) when it has one, else the install-wide OIDC settings; the admin API's OIDC login uses a
different audience, so a channel's token is never an admin login. A channel whose verification is
`none` is capped by the unverified ceiling
(`docs/specs/2026-09-29-v2-unverified-ceiling.md`). The verification scheme also decides whether the
coordinator honours a CANCEL from you: `none` and `adapter_attested` do, and `oidc_jwt` does after full verification (section 10, "Where it works"). The contract for an `oidc_jwt` channel is section 8a.

A type whose manifest declares `adapter_attested` is capped by the protected `attested-ceiling` role
(seeded empty, so it starts exactly as restricted as `none`); an unlinked sender is the anonymous
principal. The adapter can never upgrade its own scheme: the operator chooses it. Moving a type to
`adapter_attested` can NARROW an instance that relied on a widened `unverified-ceiling`, because the
new cap starts empty. Section 13 is the contract for such an adapter.

<a id="oidc_jwt-channels"></a>

## 8a. `oidc_jwt` channels

An `oidc_jwt` adapter authenticates a person with an OpenID Connect sign-in and forwards their ID token. The coordinator, never
the adapter, decides who they are. Operator-side setup (the broker route for the code exchange, the IdP's reachability, who gets
tool access) is in `docs/INSTALL.md`: "OIDC sign-in through the broker", "OIDC issuer reachability" and "First sign-in
(auto-provisioning)". `reference/channel-web` shows the protocol surface and is not a production pattern (see the introduction).

- **The token is verified on every `Inbound`.** Put the raw ID token in `Inbound.signed_payload` on every message, not only the
  first. It is checked against the verifier's issuer and audience, its signature, and its `exp`, each time. Keep it fresh: refresh
  it before it expires, and handle `identity_expired` (the token's `exp` has passed: refresh or ask the user to sign in, then
  resend the same `idempotency_key`; section 3, "Inbound idempotency"). `identity_invalid` means the token was refused (wrong
  issuer or audience, bad signature, unknown key, or a disabled account, deliberately not distinguished); do not resend it. An adapter should render `identity_invalid` as `sign-in refused - contact your administrator` rather than inviting a retry. If the
  IdP's keys are unreachable the answer is `identity_unavailable`: not the user's fault, retry later. Signing keys are cached and
  refetched by the coordinator, so a key the IdP revokes stops verifying within a bounded time (INSTALL, "OIDC requirements").
- **`native_identity` is ignored.** Send it empty. The principal is the verified issuer and `sub` of the token, nothing the adapter
  says. (`native_identity` still matters on `none` and `adapter_attested`; it plays no part here, not even in the idempotency
  scope.)
- **First sign-in creates the user.** The first verified token for an unseen issuer and `sub` creates a user for it automatically
  with no grants and no roles. It can hold a conversation straight away, but no tool is available to it until an operator grants
  access (only a disabled user is refused). Linking by email address to an
  existing account does not happen. What to tell the user, and how an operator finds and grants them, is in INSTALL, "First
  sign-in (auto-provisioning)".
- **The code exchange and token refresh go through the broker.** The adapter never holds the OIDC client secret: it sends the
  authorization code (and later the refresh token) to the IdP's token endpoint through the broker, which stamps the secret in. The
  broker route and catalog entries are in INSTALL, "OIDC sign-in through the broker".
- **Refresh tokens are the IdP's policy.** Request `offline_access` (and enable it for the client at the IdP) if you want a refresh
  token at all. Whether a refresh token rotates on use, how long it lives, and whether a user may hold more than one are decided
  by the IdP, not by KubeClaw. A refused refresh (revoked, expired, already used after rotation) means the session is over:
  sign the user out and send them through the login again; do not retry it in a loop. With an IdP that keeps one refresh token per
  user and client (Dex did when this was tested), a second sign-in by the same user, for example from another browser, invalidates
  the first session's refresh token, so that session ends at its next refresh; a refused refresh is exactly how that looks. `reference/channel-web` does not refresh at
  all.
- **Nonce.** The coordinator reads no `nonce` claim and does not check one. Protect the login with `state` (CSRF) and PKCE, as
  `reference/channel-web` does. **Never verify the ID token yourself and then assert the result**: always forward the raw token and
  let the coordinator verify it. An adapter that verified and then claimed an identity would put the coordinator back to trusting
  an unverified claim.
- **Multiple audiences (a web product that is both the admin UI and a chat channel).** `aud` may be an array, and each verifier
  accepts a token that CONTAINS its audience. The admin audience and the channel's audience must be different values (the
  coordinator refuses to start, and refuses an instance `oidc.audience`, equal to the admin one). You therefore have two supported
  shapes. (1) **Two clients, two sign-ins**: register a separate client at the IdP for the channel and one for admin sign-in, and
  send each token only to the API it is for. This is the default: a channel token is never an admin login. (2) **One
  multi-audience token**: configure the IdP to put both audiences in `aud` (how is IdP-specific; check your IdP's audience
  or resource settings). It works and is supported, but that single token is then valid as an admin login AND as a channel
  message, so anything that can read the ID token (including a channel pod that sees `signed_payload`) holds an admin credential
  for that user. Choose (2) only when one party operates both and you accept that. (INSTALL, "OIDC requirements".)
- **The issuer must be reachable the way the token names it.** `iss` is compared as an exact string, and the issuer URL has to be
  reachable by both the user's browser and the coordinator's JWKS path. See INSTALL, "OIDC issuer reachability".
- **Cancel.** On an `oidc_jwt` channel a CANCEL is honoured after the same verification as a message: send the user's
  fresh ID token in `signed_payload` exactly as for a message, with `Inbound.control = CONTROL_CANCEL`. Note that a CANCEL whose
  token is expired or invalid is refused `identity_expired` or `identity_invalid` (a disabled user: `identity_invalid`),
  and nothing is cancelled. Only the verified principal's own running turn and queued messages are cancelled; a
  non-owner's CANCEL is answered `nothing_to_cancel`, identical to "nothing is running". A replayed CANCEL
  `idempotency_key` is deduplicated and answered `nothing_to_cancel`. A CANCEL never creates a conversation, and a
  valid token from a subject the coordinator has never seen provisions the same zero-grant user a message would.
  `matrix_event` and `signed_webhook` channels still refuse CANCEL with `cancel_not_supported`, before any verifier is
  called (section 10). The CANCEL must carry the signed-in user's own ID token. A captured, unexpired token (`exp` plus
  60 s leeway, no `jti` replay cache) can cancel only that same user's own turn (PROJECT-STATE risk 170). `reference/channel-web`'s `POST /cancel` is a test vehicle for this path, not a production
  pattern.

### Conversation ownership

The coordinator binds a conversation to the verified user who created it, but only on an `oidc_jwt` channel and only when the
creating `Inbound` is not a room. A conversation created by an `oidc_jwt` `Inbound` whose `conversation_kind` is not GROUP records
its creator as owner; every later `Inbound` that names the same `conversation_ref` from a different verified user is refused with
the code `conversation_not_owned` (message: `this conversation belongs to another user`, the same text whatever the reason, never
naming the owner). The check runs before deduplication, `/secret` and LINK handling, so a refused message consumes nothing and its
idempotency key is not recorded.

An adapter that hosts rooms on an `oidc_jwt` channel must send `conversation_kind` GROUP for rooms: for ownership on `oidc_jwt`, UNSPECIFIED means not-GROUP, so the conversation is treated as 1:1 and
gets an owner (a behaviour change from earlier releases, where nothing was bound). Conversations that exist at upgrade stay shared:
no owner was ever recorded for them, so they remain open to any verified user of the instance until an operator binds one with
`kubeclaw-admin conversation set-owner` (INSTALL, "Retention"). A disabled user is refused on every verification scheme. The ownership check is skipped for CANCEL: a non-owner's CANCEL
on an owned conversation is answered `nothing_to_cancel`, never `conversation_not_owned`, so a CANCEL cannot be used to learn who owns a conversation.

`History` and `DeleteConversation` stay scoped to the adapter: they authenticate the channel credential, not an end user, so the
adapter must check its own users on them before it asks for a ref. The coordinator does not check ownership on those two calls.

## 9. Conformance

`kubeclaw-conformance-channel` is a fake coordinator: your adapter dials it instead of a real one, and it
reports what your adapter did. It is a workspace crate: build and run it with

```
cargo run -p kubeclaw-conformance-channel -- 127.0.0.1:9000 --scheme none
```

(binary `kubeclaw-conformance-channel`; the bind address defaults to `127.0.0.1:9000`). Point your adapter's
`KUBECLAW_COORDINATOR_ADDR` at `http://127.0.0.1:9000` and give it any non-empty channel credential. The exit
code is 0 when every check passed, 1 when one failed, 2 when none failed but one could not be decided. From Rust,
the library entry point is `run_channel_suite_with(listener, scheme, trigger)`; `run_channel_suite` and
`run_channel_suite_on` are thin wrappers for an adapter that sends its own messages. A test of your own adapter
looks like `conformance/channel/tests/reference_adapter.rs`, which runs the `reference/channel-http` adapter. If your adapter
is in the SAME Cargo package as the test, get its binary from `env!("CARGO_BIN_EXE_<binary name>")` (as
`reference/channel-web/tests/conformance.rs` does) instead of running a nested `cargo build` and guessing the target directory;
`CARGO_BIN_EXE_*` is only set for binaries owned by the package under test, so a test in another package still has to build the
adapter explicitly.

**What the harness does to your adapter, in order.** It answers `Register` with `Registered`. The FIRST
`Inbound` your adapter sends is cut off on purpose (the harness replies with `OutboundStart` only and closes the
stream, like a coordinator crash). Your adapter must reconnect, re-`Register` on the same instance within 5
seconds, and **resend that same message with the same `idempotency_key`, exactly once** (section 3: replay your
unacknowledged messages). Then it needs a **second, different message** (a fresh key), which gets a normal
reply. So a run needs two real messages from your adapter; the first one is never answered. The harness never
sends anything your adapter did not declare in `Register`.

**Idle rule.** The only idle cut is the 5 second wait for `Register` on a new connection. Once registered, a
session idles until the run ends: you may take as long as you like between messages, up to the overall bound
(30 seconds when driven by a trigger, 2 minutes in the CLI). The run ends as soon as every check is decided,
not after a fixed window.

**Driving it.** Library: `trigger` is an async callback `FnMut(TriggerStep) -> Future<Output = bool>` that the
harness calls, as often as needed, to make your adapter send something: `FirstMessage` (it will be cut off),
`ResendForcedDrop` (only if your adapter did not resend by itself within a few seconds: send the first message
again with the same key), `SecondMessage`, and `Oversize { min_bytes }` (hand your adapter a message longer than
its declared limit; return `true` only if you really did). CLI: it prints `ACTION: ...` lines on stderr telling
you what to send, and cannot do the oversize step. Consequently `max_message_bytes_respected` is printed as
`NOT-EXERCISABLE` in the CLI, in its own list with its `needs:` message, and does not affect the exit code: exit
0 means nothing failed and every check the CLI can exercise was decided. Exit 2 means a check the CLI can exercise
stayed undecided. For a full verdict that includes the size limit, use the library with a trigger (where an
undecided check stays undecided).

**Scheme.** `--scheme <none|adapter_attested|oidc_jwt|signed_webhook|matrix_event>` (library: `Scheme`)
declares which verification scheme your channel type has (default `none`); it selects the scheme check and
decides which advisories apply. `oidc_jwt`: every `Inbound` must carry the OIDC ID token in `signed_payload`
(`oidc_jwt_signed_payload_present`). `signed_webhook`: every `Inbound` must carry `signed_request`
(`signed_webhook_signed_request_present`). `matrix_event`: every `Inbound` must carry the event id, UTF-8, in
`signed_payload` (`matrix_event_id_present`). `none` and `adapter_attested` add no scheme check; the
`attested_fingerprint_present` advisory is reported only for those two (the coordinator ignores the field on the
others).

**The checks** (eight, plus the scheme check). Each is passed, failed or UNDECIDED; an undecided check is not a
pass, and the report names what it needs:

| check | decided by | needs, if undecided |
|---|---|---|
| `register_first` | the first frame of every connection is `Register` | your adapter connecting and sending `Register` |
| `native_identity_unnamespaced` | no `Inbound.native_identity` starts with `channel:` | at least one `Inbound` |
| `feature_negotiation_honoured` | the harness could still deliver its reply (streaming per your `Features`) | a message after the forced drop |
| `attachments_feature_honoured`, `consulted_links_feature_honoured` | the same reply carried an attachment ref / consulted link, only if you declared the feature | a message after the forced drop |
| `tool_events_feature_honoured` | advisory: the same reply carried two `tool_failures` (the known code `tool_error` and the unknown code `future_code`), only if you declared `tool_events`; reported as a warning, never a failure | a message after the forced drop |
| `tool_activity_feature_honoured` | advisory: only if you declared `tool_activity`; the harness sends a `STARTED` and a `FINISHED` `ToolActivityEvent` (with arguments and result text only for `DETAIL`) before the reply and expects the session to stay healthy and the End to be handled; reported as a warning, never a failure | a message after the forced drop |
| `thinking_feature_honoured` | advisory: only if you declared `thinking`; the harness sends a text `ThinkingDelta` (its text is markup and an instruction, which you must render as inert text) and a redacted one before the reply and expects the session to stay healthy and the End to be handled; reported as a warning, never a failure | a message after the forced drop |
| `reply_mode_feature_honoured` | advisory: only if you declared `FINAL` or `SUMMARY`; the harness delivers the reply as an `OutboundEnd` with no chunks even if you declared `streaming`; reported as a warning, never a failure | a message after the forced drop |
| `approval_control_wellformed` | optional: only if you declared `approvals`; the harness sends one `ApprovalRequest`, and an APPROVE or DENY `Inbound` you answer with must carry a non-empty `approval_id`, a 64-hex `arguments_sha256` and no attachments (the harness answers it `no_pending_approval`) | an approval control from your adapter |
| `idempotency_dedup` | the first message came back with the same key exactly once; a second copy of it, or a repeated fresh key, fails; FAILS at the end of the run if it was never resent | the first message, then its resend |
| `reconnect_after_drop` | a `Register` on the same instance within 5 s of the drop | the first message, then a reconnect |
| `max_message_bytes_respected` | fails if an `Inbound` over your declared limit arrives; passes only after the harness offered an oversize message and none arrived | a declared `Register.features.max_message_bytes` above 0 and an oversize offer (library trigger only; the CLI lists it as not exercisable) |

The three feature checks are passive about rendering: they prove protocol survival (the harness's reply could
still be sent), not that your adapter rendered it. The rendering proof for your own surface is yours to write;
see `conformance/channel/tests/reference_adapter.rs` for how the reference adapter does it.

**Known limits of the harness.** It does not exercise unsolicited turns (`OutboundStart.origin =
ORIGIN_UNSOLICITED`, section 11: a task follow-up or scheduled turn that answers no message of yours) or the
`Redact` frame (section 14), so an adapter's handling of either is yours to test. The one resend it does
exercise it answers the way a real coordinator does: the forced-drop message's resend gets `OutboundStart` (its
key, `ORIGIN_REPLY`) followed by an `OutboundEnd` with error `duplicate_delivery`, which an adapter must not
render as the reply (it keeps waiting for the original turn's reply).

The suite also has one OPTIONAL check, `cancel_control_wellformed`, decided only if your adapter sends a
control `Inbound` (a CANCEL, section 10): it must be `control = CONTROL_CANCEL` and carry no attachments.
An adapter that never sends one is conformant.

Three more OPTIONAL advisories (section 13) are reported as warnings and never fail an adapter:
`native_identity_is_stable_account_id` (a phone-number-shaped `native_identity` was sent),
`attested_fingerprint_present` (no Inbound carried `attested_fingerprint`; `none`/`adapter_attested` only) and
`conversation_kind_set` (an Inbound left `conversation_kind` UNSPECIFIED). The CLI prints them as
`WARN <check> — <detail>`; the exit code depends only on failures and undecided checks. An adapter that sent no
message is not warned about.

A further OPTIONAL advisory (after `cancel_control_wellformed`, the three above and `tool_events_feature_honoured`), `retraction_is_well_formed` (section 3), is decided only if your adapter sends a `MessageRetracted`: it warns when a frame carries an empty
`native_message_id` or when you did not declare `Features.retractions`, and it never fails an adapter that does not retract.

Conformance does not exercise `roster`: it sends no `ConversationRoster` and does not check one.

## 10. Ordering, cancel and the turn deadline

Spec: `docs/specs/2026-10-05-v2-turn-control.md`. Risks 169-181.

**One turn at a time per conversation.** The coordinator runs one turn per
`(channel instance, conversation_ref)`. A further message in a busy conversation is
accepted and queued, first in first out, up to 8, of which any ONE sender (principal; an unlinked user per
native identity) may hold at most 4; the queue is in coordinator memory. A message's owner is fixed
when it is accepted: if its sender is linked to a user while it waits, it stays owned as before and
the newly linked user's CANCEL does not reach it.

**Arrival order is per session.** The coordinator orders the messages of one session (one gRPC stream) in
the order you sent them. If you reconnect in the middle of a burst, messages of the old and the new
session can interleave; do not rely on cross-session order. A message whose verification is slow also
delays later messages of the same session from being accepted, at most 30 s, after which it is refused
`turn_setup_failed` and the next one proceeds (risk 177).

- **`OutboundStart` means "accepted", not "running".** It is sent when a message is accepted,
  in the order you sent your messages, so a queued message's Start can arrive long before its
  first chunk (`queued = true` tells you it is waiting). Bind each reply to its message by the
  Start's `conversation_ref` and `idempotency_key` (and `native_message_id`), as the reference adapter's `TurnBinder`
  does, and by `turn_id` afterwards. Do not bind by arrival order, and do not start a typing
  indicator at Start and assume it is short (use `Presence`, section 3, instead). A queued message can still end without running
  (`turn_cancelled`, `duplicate_delivery`, `session_revoked`); there is no separate "discard"
  frame, so un-render it on those Ends.
- **Every Inbound you send gets a Start and exactly one End**, including refusals, cancels and
  replays the coordinator drops (see Delivery below). A message with an empty `idempotency_key`
  is correlated by `turn_id` only once its Start has told you the `turn_id`: send a key whenever
  you need to bind replies concurrently.
- **Error codes** on `OutboundEnd.error.code`:

  | code | meaning | render |
  |---|---|---|
  | `turn_error` | the turn failed (message is user-safe) | yes |
  | `turn_setup_failed` | the conversation store failed, or setting up the turn took too long (30 s) | yes |
  | `identity_expired` | the identity token's `exp` has passed. Ask the user to sign in again, then resend | yes |
  | `identity_invalid` | the identity was refused: bad signature, wrong issuer or audience, missing claims, unknown key, a rejected signed webhook or Matrix event, an unknown or unlinked account, or a disabled account; also: registration is closed, the sign-in did not satisfy the group or email-domain gate, or the account is awaiting approval (all deliberately indistinguishable, so account status never leaks). Do not retry the same credential; signing in again may help | yes |
  | `identity_unavailable` | the operator side could not verify: no verifier configured for this channel's scheme, the key set or verify endpoint was unreachable or timed out, or the identity/dedupe store failed. The user did nothing wrong: retry later; do **not** force a re-login | yes |
  | `conversation_busy` | the conversation's queue is full (8 waiting) or you already have 4 waiting; try again shortly (one user-facing text for both reasons) | yes |
  | `turn_cancelled` | this message's turn was cancelled (running or queued) | yes |
  | `turn_timed_out` | the turn exceeded the install's time limit and was stopped | yes |
  | `turn_round_trip_limit` | the turn reached its limit of 25 model and tool round trips and stopped; the message says so and names the background tasks it started that are still running | yes |
  | `nothing_to_cancel` | your CANCEL found nothing of yours running or queued | yes |
  | `cancel_not_supported` | CANCEL is not available on this channel (see below) | yes |
  | `approval_control_not_supported` | an APPROVE or DENY control on a channel whose scheme does not cover `control` (`matrix_event`, `signed_webhook`); reply with `/approve` or `/deny` text instead. The message is `approval controls are not available on this channel; reply with /approve or /deny` | yes |
  | `unsupported_control` | you sent a `control` value the coordinator does not know | no (a bug) |
  | `duplicate_delivery` | this message is a replay of one already handled (a replay the coordinator dropped, or a queued message that turned out to be one) | **no** |
  | `session_revoked` | the channel credential that sent this queued message was rotated or deleted before it got its turn; it was not run (re-send it on your new session if the user still wants it) | yes |
  | `coordinator_restarted` | the coordinator restarted while this turn was running and the turn could not be resumed (too old, resumes exhausted, a re-admission check refused it, a covered turn, resume disabled with `KUBECLAW_TURN_MAX_RESUMES=0`, or a resumed turn refused at entry; it may have partly completed: tools may have run), or while the message was queued for longer than `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` so it was not run; the message is user-safe ("send it again if needed"). A turn that CAN be resumed is not ended with this code: it is continued under its own `turn_id` (section 10, "After a coordinator restart"). Not retried by the coordinator | yes |
  | `task_undeliverable` | a background task's result could not be delivered to this conversation (the generic notice; see section 11) | yes |
  | `message_too_large` | `Inbound.text` is over `Registered.limits.max_inbound_text_bytes` (256 KiB); section 3, "Inbound limits" | yes |
  | `conversation_not_owned` | the conversation belongs to another verified user (`oidc_jwt` channels only; section 8a, "Conversation ownership"). The message is always `this conversation belongs to another user`; do not resend | yes |
  | `invalid_conversation_ref` | `conversation_ref` is empty, over 512 bytes, or contains NUL; section 3, "Inbound limits" | yes |
  | `invalid_native_identity` | `native_identity` is over 256 characters or contains a control character, on a `none` or `adapter_attested` instance; section 3, "Inbound limits" | yes |

  **The set of codes is open.** This table is what the coordinator sends today, not a closed enum: a later release may add codes
  (the secret and link-code flows, for example, already use their own). Handle a code you do not know by rendering the
  `message`, never by failing, and treat an unknown code as an error End like any other. The `message` of `turn_error` is
  free text and **not a contract**: show it, do not match on it.

  `turn_error` is unchanged by tool failures: a turn that fails after some tool calls failed still carries the single `turn_error` code, with the
  failed calls in `tool_failures` (section 6a). Stable codes for quota and attachment failures remain future work.

**A hook's message in `turn_error`.** When an attachment hook (or any fail-closed hook) refuses a turn and supplies its own explanation, the `turn_error` `message` is
`<capability name>: <text>`. That text is capability-authored plain text: the coordinator strips control and format characters and caps it at 300 characters, but the
capability wrote it. Render it as plain text, never as markup (no HTML, Markdown or platform rich text), escape it for your platform, and do not turn a URL in it into a trusted link. The error code is still `turn_error`.

**A hook's notice.** A capability hook can also tell the user something with `_meta["kubeclaw/notice"]` (author guide, section 5o-1). The coordinator delivers it as a plain unsolicited message: an `OutboundStart` with `origin = ORIGIN_UNSOLICITED` and a fresh `turn_id`, then an `OutboundEnd` whose `text` is `<capability name>: <text>`, with no error, no attachments, no links and no `tool_failures`. It can arrive while you have no waiting request, or between the messages of another turn: render it like any unsolicited End (section 11). A capability's text can now also arrive from a user's own grant (`/notices on <capability>`, below): a capability that works on its own clock sends it with no turn and no hook behind it, to the conversation the user chose, in the same shape (an unsolicited Start and an End whose `text` is `<capability name>: <text>`). The text is capability-authored plain text, stripped of control and format characters and capped at 500 characters before the prefix: render it as plain text, never markup, and do not turn a URL in it into a trusted link. Delivery is at least once (a crash can repeat a notice), and without `acks` it is subject to the same 256-frame in-memory buffer as every unsolicited End. No `Features` flag is needed.

**Cancel.** Set `Inbound.control = CONTROL_CANCEL` (1) to cancel the sender's running turn and
all of the sender's queued messages in `conversation_ref`. Send `text` and attachments empty;
`native_identity` and `conversation_ref` are as for a message. CANCEL is honoured on `none` and
`adapter_attested` channels, where `signed_payload` MUST stay empty (neither scheme accepts a signed payload, and a message
carrying one is refused with `identity_invalid`, a CANCEL included), and on `oidc_jwt` channels, where the CANCEL carries the
ID token in `signed_payload` like a message (table below). `matrix_event` and `signed_webhook` refuse CANCEL
before they look at `signed_payload` at all. Old adapters never set the field and behave exactly as before.
Never send a value other than 0 to 3 (`CONTROL_APPROVE` and `CONTROL_DENY` are below): an unknown value is refused (`unsupported_control`),
not ignored.

- **Idempotency key.** A CANCEL carrying a NON-EMPTY `idempotency_key` is deduplicated exactly
  like a message: the coordinator records the key when it applies the cancel, and a replay of the
  same key has no effect (it still gets its one reply, `nothing_to_cancel`, because that delivery
  cancelled nothing). This is what makes an at-least-once replay of a delivered cancel safe: it
  cannot cancel the sender's NEXT turn. Use a FRESH key per cancel the user makes (the reference
  `channel-http` does) and reuse it only when re-delivering that same cancel. An EMPTY key is not
  deduplicated: every such CANCEL is applied. **Never blind-retry a cancel with a new key**: a
  retry acts on whatever the sender has running or queued when it arrives, so it can cancel a
  message sent after the first cancel. Wait for the End of the first CANCEL (below) instead.
- **Every CANCEL is answered by exactly one End on its own `turn_id`.** `text = "cancelled"`
  with no error means something of the sender's was cancelled; an error `nothing_to_cancel`
  means nothing was. The cancelled turns separately end with their own `turn_cancelled`, so
  render those; you may suppress the "cancelled" ack. Never infer success from silence.
- **Who may cancel (owner authority).** Only the same verified principal as the turn. In a group
  channel another member's CANCEL gets `nothing_to_cancel`, identical to "nothing is running" (no
  oracle). Users the coordinator cannot link all share one anonymous principal, so for them the
  coordinator also requires the same `native_identity`.
- **Where it works.** The coordinator honours CANCEL only where the channel's verification
  scheme covers the `control` field, so a captured signed message cannot be replayed as a cancel. `oidc_jwt` is the exception: it does not cover `control`, but it is honoured because a replayed token can only cancel the same principal's own turn:

  | verification | CANCEL |
  |---|---|
  | `none` | honoured (there is no signed message to replay) |
  | `adapter_attested` | honoured (like `none`: there is no signed message to replay) |
  | `oidc_jwt` | honoured, owner-scoped, after full token verification (the token is presented fresh on every `Inbound`) |
  | `matrix_event` | refused (the event id covers room, sender, body, not `control`) |
  | `signed_webhook` | refused (the HMAC covers the request body, not `control`) |

  On the refused schemes (`matrix_event`, `signed_webhook`) only the operator can cancel: `kubeclaw-admin turn cancel` (INSTALL,
  "Operating turn control (G5a)"). What to do about it as an adapter author:
  - **Learn your scheme from `Registered.verification`.** The coordinator reports it in the `Registered`
    frame right after `Register` (the reference `channel-http` is a `none` channel and always offers cancel).
  - **Do not offer cancel on `matrix_event` or `signed_webhook` channels**: hide or disable the
    control rather than sending a CANCEL you know will be refused. On `oidc_jwt` offer it, sending the fresh token
    with it; an expired token is `identity_expired`, so refresh or re-login first.
  - **If you send one anyway** (or the operator changed the scheme), the reply is an End with
    `cancel_not_supported` and the text `cancel is not available on this channel`. Show it, and tell the
    user to ask an operator, who can cancel the turn with `kubeclaw-admin turn cancel <turn-id>`.
- **Approving a tool call (`/approve`, `/deny`).** A tool flagged `requires_approval` (or a capability tool listed in
  `approval_tools`) makes the coordinator ask the sender for approval. No adapter change is required: the prompt and the
  replies are ordinary one-shot Start + End pairs on fresh turn ids, and `/approve` and `/deny` are ordinary text intercepted by the coordinator
  (`/approve <code>` and `/deny <code>`: text for an adapter that did not declare `approvals`, controls for one that did; see "Structured approvals" below). They work on every verification scheme and are
  not DM-only. Only the sender of the running turn can answer, but the reply differs from CANCEL: the conversation-owner
  check runs first, so in a conversation owned by another user the command is refused with `conversation_not_owned`, and in
  a shared (unowned) conversation a different member gets the "No pending approval matches that code." reply. The prompt and the commands are not stored in the coordinator's durable outbox or history
  and are never resent; an adapter's own transcript may keep them (the code is a single-use, short-lived nonce, not a
  credential, so no scrub is needed). An adapter must not assume one in-flight `turn_id` per `conversation_ref`: it can see an
  extra Start + End pair while another turn on the same conversation is in flight, as with `/secret` replies. The prompt goes
  to the session the turn started on, or to another live session of the same channel instance if that one is gone; with no
  live session the tool call is refused as undeliverable.
- **The assistant's stated reason (tool-call rationale).** When the model gave one, the text prompt carries one line directly
  after the arguments (before the `/approve` lines): `The assistant gave this reason (unverified): "<rationale>"`. The
  rationale is JSON-string encoded, so an embedded quote arrives as `\"`, and it is a single line, so it cannot add an
  `/approve` or `/deny` line of its own. The line is absent when there is no rationale. It is untrusted model text:
  never treat it as a statement of fact (`docs/specs/2026-11-21-v2-tool-call-rationale.md`; the knob is
  `KUBECLAW_TOOL_RATIONALE`, default `on`). No adapter change is required for the text path; an adapter that declared
  `approvals` reads it from `Approval.rationale` (field 15, below).
- **Structured approvals (`Features.approvals`, field 12).** An adapter that wants approve and deny buttons instead of
  typed commands declares `approvals` at `Register` (`docs/specs/2026-11-20-v2-structured-approvals.md` section 4.4). The
  text flow above is unchanged for an adapter that does not declare it: same prompt, same replies, same audit rows.
  - **Frames.** A session whose effective feature is on gets ONE `CoordinatorMsg.approval_request` (field 7) instead of
    the text prompt: `ApprovalRequest { approval, arguments_json, prompt_text }`. `approval` is the proto message `Approval`
    (`kubeclaw/channel/v1/channel.proto`; every field is a string, and an empty string means null): `id`, `state`,
    `resolution`, `tool`, `source_json`, `reasons_json` (JSON text), `rewritten_by`, `arguments_sha256`, `turn_id`,
    `channel_instance`, `conversation_ref`, `created_at`, `expires_at` (RFC 3339 UTC), `decided_at` and `rationale` (field 15; empty means none: the assistant's stated reason for the call, **untrusted model text**, sanitized to one line of at most 500 characters and not covered by `arguments_sha256`; show it as the assistant's claim, for example as "Assistant's stated reason (unverified)"; an older adapter ignores field 15). `arguments_json` is the
    canonical argument string under review, the exact bytes `arguments_sha256` digests (lowercase hex SHA-256), and
    `prompt_text` the exact text prompt including the `/approve <code>` line (render it as a fallback, or not at all). When
    the outcome is known the coordinator sends `CoordinatorMsg.approval_resolved` (field 8):
    `ApprovalResolved { approval_id, state, resolution, conversation_ref }`, with `state` one of `approved`, `denied`,
    `expired` or `cancelled` and `resolution` one of `channel`, `api`, `admin`, `delegate` (a delegated approver of the user decided), `timeout`, `turn_cancelled`,
    `record_failed` or `coordinator_restart`. Use it to retire the buttons; it also reports decisions made elsewhere
    (another session, the user API, an operator's deny). It can arrive for an approval whose request this adapter never
    rendered (after a reconnect, for one): ignore an `approval_id` you do not know.
  - **Controls and their binding.** The user's choice goes back as an `Inbound` with `control = CONTROL_APPROVE` (2) or
    `CONTROL_DENY` (3), `approval_id` (field 14, the request's `approval.id`) and `arguments_sha256` (field 15, the request's
    `approval.arguments_sha256`). A button sends these two values; the `/approve <code>` in `prompt_text` is for the text
    path only, so an adapter that renders buttons sends the control, never the code. A decision binds to that approval, that
    conversation, that sender and those arguments: a guard that rewrote the arguments after the prompt makes the digest
    stale, and the control is refused. Controls go through identity verification and the conversation-owner check like
    `/approve` text, are not DM-only, are exempt from the `Inbound.text` size limit, and are deduplicated by a non-empty
    `idempotency_key`; the key is burned even when nothing matches, so send a fresh key for a retry.
  - **Replies.** Every control is answered by a Start + End pair on the control's own `turn_id`: `Approved.` or `Denied.`
    on a match, otherwise error `no_pending_approval` with `No pending approval matches that code.`, identical for an
    unknown id, another owner, another conversation, a stale digest, an expired approval and a malformed control (no
    oracle). A mismatch leaves the approval pending, so the user can still answer by text. The real outcome follows as
    the `ApprovalResolved` frame. Other replies are the usual ones: a replayed `idempotency_key` gets `duplicate_delivery`,
    a failure of the dedupe store gets `identity_unavailable`, and an identity failure gets its usual code
    (`identity_invalid`, `identity_expired`, `conversation_not_owned`).
  - **Scheme clamp.** `Registered.effective_features.approvals` is true only where the verification scheme covers
    `Inbound.control`, exactly as for CANCEL: `none`, `adapter_attested` and `oidc_jwt`. On `matrix_event` and
    `signed_webhook` it is false (every other feature is echoed unchanged), the coordinator sends the text prompt, and an
    APPROVE or DENY control is refused with `approval_control_not_supported` before any verifier runs. Read
    `effective_features`, not your own declaration.
  - **Group exposure.** `prompt_text`, including the code, goes to the same sessions that the text prompt would reach, so
    a group that sees the text prompt sees the frame. Only the sender of the running turn can decide.
  - **Live-only delivery.** The frames are unbuffered, never stored and never resent, as the text prompt is. They go to the
    session the turn started on, or to another live session of the instance only if THAT session declared `approvals`;
    with none, the tool call is refused as undeliverable.
  - **Cancel after the frame.** If the turn is cancelled after the request frame was delivered, no `ApprovalResolved` is
    sent; the adapter sees the turn's End (e.g. `turn_cancelled`, or `turn_timed_out` on a deadline) and must retire its buttons on that.
  - **Conformance.** The optional check `approval_control_wellformed` verifies the control's shape (section 9).
- **Edge cases.** A second CANCEL that arrives while the first one's turn is still winding down
  (cleanup, `on_turn_post`) gets `nothing_to_cancel`: benign, the first cancel is already in effect, so
  do not treat it as a failure. An operator's `turn cancel` of a turn that is already ending is `404`
  and an id that is not a UUID is `400` (INSTALL).
- **Steering is cancel plus a new message.** Mid-turn injection is not supported (G5b).

**Delivery guarantees.** Outbound, the guarantee is the mode you registered in: in-memory best effort by default, or at-least-once for
Ends with `Features.acks` (section 3, "Durable delivery"). Inbound, as follows. A message's `idempotency_key` is recorded before
the message's `OutboundStart` is sent (#171): a Start you have seen means the key is recorded. A queued message's key is recorded when it is queued (it
used to be recorded when it started running), so a replay of a queued message is answered as a duplicate. If the queued wait ends without the turn running because of
shutdown, a revoked credential or a re-link, the key is released; a message the user cancelled while queued keeps its key. Before a turn is admitted, a message lives only in coordinator memory and its
`idempotency_key` is not yet recorded. If the coordinator restarts, replay your unacknowledged
messages with the same keys: a message that had not been admitted runs (at-least-once before start); one
whose key was recorded is answered `duplicate_delivery` (at-most-once per key). Since durable turns (migration `0091`) a recorded key
has a durable turn behind it, written in the same transaction: a QUEUED message survives a coordinator crash and runs after the restart
(within `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`, default 900 s; an older one ends with `coordinator_restarted` and its key stays recorded, so
the user sends it again), and a turn that was RUNNING when the coordinator died is RESUMED under its original turn id (turn resume, docs/specs/2026-12-01-v2-turn-resume.md; INSTALL, "High availability and restarts") and ends normally; only a turn that cannot be resumed ends with `coordinator_restarted`, instead of never ending.
The End is for the original turn id (see the next list). A recovered handler panic after a key is
recorded still leaves the key recorded. On a graceful stop (you half-close the stream) the coordinator waits up to 10 s for your in-flight inbound messages to be
admitted (their Start or refusal End sent) before it detaches the session; the session stays live meanwhile. How a
replay looks on the wire depends on where the message was, but it is never silent:
- a replay the coordinator drops on arrival (its key is already recorded, or already running or
  queued, including a replay on a NEW session after you reconnected) is answered with an
  `OutboundStart` carrying the replay's `idempotency_key` (`origin = ORIGIN_REPLY`), immediately
  followed by an `OutboundEnd` on that `turn_id` with `error { code: "duplicate_delivery" }`. The End
  has no key field of its own, so the Start is what lets you tie it to the message you re-sent. No
  turn runs. Do not render it;
- one that was QUEUED (you had already seen its Start) and then turns out to be a replay of a recorded
  key ends with the same `duplicate_delivery` End after its original Start (do not render it), and the
  next queued message starts.
- **After a coordinator restart, ids you never bound can arrive.** The coordinator settles its durable turn rows before it serves: an End
  (or a Start and End) can arrive for a `turn_id` that is not bound in the current session, because your session died with the old
  process: the reply of a turn that was running and was resumed, `coordinator_restarted` for a turn that was running and could not be resumed, a normal reply for a queued message that was run again, or an End for a
  schedule or task follow-up. Treat it like any unsolicited End of its `conversation_ref` (accept an End without its Start,
  section 7; with `acks`, render it as an unsolicited end, as the strict-binding rule says); never fail on it. A queued message that was
  run again keeps its ORIGINAL `turn_id`, so a SECOND Start for a `turn_id` is possible (a Start you saw before the crash and the
  recovered turn's Start): bind it to the same message, do not treat it as a new one. Its Start carries the original `native_message_id` but
  an EMPTY `idempotency_key` (the coordinator keeps only a hash of the key), so correlate by `turn_id` and `native_message_id`. Without
  `acks`, an End for the interrupted turn is buffered in coordinator memory until a session attaches; a second restart before that loses it.
- **A resumed turn re-emits its Start.** A turn that was running when the coordinator died, and whose input had been committed, is
  continued from its stored transcript under the SAME `turn_id`: the coordinator sends a Start again (with the original
  `native_message_id` and an empty `idempotency_key` for a user's message; scheduled and follow-up turns carry no meta), then Chunks and the
  End. A second Start for a `turn_id` that already rendered Chunks (before your adapter or the coordinator went down) means the turn
  restarted: reset that turn's render (discard the partial text, start a new message or edit the old one from the start) and render the
  new Chunks and End. The End's text is only the part produced AFTER the restart: the narration before the crash is not repeated, and tool
  attachments and links the tools produced before it are not re-attached. Push-style channels (a chat room, Signal) therefore show the
  reply with no resend by the user. A request/response adapter whose client request ended with the old process receives the End
  unsolicited, as for any recovered turn (it has no waiting request to answer, so route it by `conversation_ref`): "the user need
  not send it again" holds only for push-style channels. A turn that cannot be resumed still ends `coordinator_restarted` (a user-safe
  "send it again if needed" End); a turn can be resumed more than once (`KUBECLAW_TURN_MAX_RESUMES`, default 3), so the Start may
  repeat.

A message the user explicitly cancelled while queued is recorded and will not run again. A message
refused as `conversation_busy` is not recorded: resending it with the same key later works. A queued
message whose session credential was revoked ends `session_revoked` and is not recorded either.

**Deadline.** A turn is limited to `KUBECLAW_TURN_MAX_SECONDS` (default 3600), measured from when
it starts running (queue time excluded); it then ends with `turn_timed_out`. After a coordinator restart the deadline restarts at each resume, so a turn
runs at most `KUBECLAW_TURN_MAX_RESUMES + 1` times (default 4), each up to the limit; a resumed turn's `turn_timed_out` is measured against its current run. Work that needs
hours is not a turn. The operator sets the limit (INSTALL, "Operating turn control (G5a)"); it applies
to schedule-fired turns too, and the turn's `on_turn_post` hook runs after it for up to its budget more (10 s by default, up to 120 s per capability).

## 11. Follow-up turns from background tasks

Spec: `docs/specs/2026-10-06-v2-background-tasks.md`. A capability can start a long-running **background task**
whose completion produces one more turn in the conversation that started it. To you it looks like a scheduled
turn: **an `OutboundStart` / `OutboundChunk` / `OutboundEnd` for a `turn_id` you did not create**, with no
`Inbound` that asked for it, sent at any time after the original turn ended (minutes or days later). The text
is the model's reply to the task's result (the result itself is framed for the model as tool output and is not
shown to the user); user-audience attachments ride on the End like any reply (sections 5, 6).

What the stream carries (text-proto form of the `CoordinatorMsg` frames; the `turn_id` is new to you and no
`Inbound` you sent matches it, and `conversation_ref` is the one you gave in the original `Inbound`):

```
CoordinatorMsg { outbound_start { turn_id: "7d3c9a52-...-b1", conversation_ref: "thread-42", origin: ORIGIN_UNSOLICITED } }
CoordinatorMsg { outbound_chunk { turn_id: "7d3c9a52-...-b1", text_delta: "The scan finished and " } }   # only if you declared streaming
CoordinatorMsg { outbound_chunk { turn_id: "7d3c9a52-...-b1", text_delta: "found three issues." } }
CoordinatorMsg { outbound_end   { turn_id: "7d3c9a52-...-b1", text: "The scan finished and found three issues." } }
```

The Start of a follow-up has `origin = ORIGIN_UNSOLICITED` and an empty `idempotency_key` and
`native_message_id`; a reply to one of your messages has `origin = ORIGIN_REPLY` and that message's key.
The undeliverable notice below has the same three-frame shape (Start, then one End with
`error { code: "task_undeliverable" ... }`, no chunks).

- **Do not bind it to a waiting message.** Bind replies to waiting messages by `idempotency_key`, so an
  `ORIGIN_UNSOLICITED` Start never claims a message the user just sent (the reference `channel-http`
  `TurnBinder` does this). The reference adapter exposes the Ends it had no waiter for at
  `GET /unsolicited` (an unauthenticated test vehicle: never expose it).
- **Route it by `conversation_ref`** (from the Start) to the conversation that started the task, in the
  adapter's own terms (the same Slack thread, the same chat).
- **Order against user messages.** A follow-up never runs while the conversation has a running turn or a
  queue: it waits and is retried with backoff (up to about a day). Your user can keep talking meanwhile.
- **A follow-up waits for your session.** The coordinator starts a follow-up only while your instance has a live
  `Session` stream. After a coordinator restart your adapter re-attaches on its own schedule; results that came due
  meanwhile stay pending and are delivered, once, after you attach (the wait counts toward the same day / 50 attempt
  cap). Nothing is lost and no LLM call is made for a reply nobody could receive, so there is nothing to replay.
- **The undeliverable notice.** If a result could not be delivered for a day (the conversation was busy the
  whole time), the coordinator sends ONE generic error End, code `task_undeliverable`, text
  `a background task result could not be delivered`, with no task content, on a fresh `turn_id` after a Start.
  Render it like any error End. It is sent once; nothing retries it.
- **A follow-up can report a failed task.** When the task ended `failed` or `timed_out`, the follow-up's End carries one `tool_failures`
  entry for it (`tool_error` for a failed tool Job, `capability_error` for a failed capability task, `tool_timed_out` for a timeout), if you
  declared `tool_events`, even when the model's reply does not mention the failure. For a background capability task the entry's `tool` is the capability name. A delivery that is deferred or given up reports nothing.
- **Nothing is sent when access was lost** (the user was disabled, or lost the right to use the capability) or
  when the conversation or channel no longer exists.
- Your verification scheme does not matter here: a follow-up is coordinator-originated, like a schedule. A
  user's `CANCEL` (section 10) stops a running follow-up turn like any other turn of theirs.

## 12. Reaching external systems

A channel uses an external system through a capability's tools, hooks or task follow-ups, under the turn's
authorization. There is **no channel-to-capability path** by design: the model and the turn are the single policy point.
A capability installed in its own namespace by its own chart (capability-author-guide section 5h) is reached exactly like
any other.

## 13. Device-bound adapters (`adapter_attested`)

Spec: `docs/specs/2026-10-09-v2-device-bound-identity.md`. Risks 233-246. For a transport where the
user's identity is a device and a key (Signal and the like) and your adapter holds the cryptographic
session. The operator declares `"verification": "adapter_attested"` on your channel type's manifest.

**The trust model, stated plainly.** On `adapter_attested` the adapter is the cryptographic endpoint and
the verifier of sender identity; KubeClaw trusts its channel credential and caps what it can do with the
protected `attested-ceiling` role. A compromised adapter can impersonate every linked identity on its
instance, within that cap (risk 233). Everything below narrows accidents; none of it stops an adapter you
do not control.

What you must do:

1. **Subject.** `native_identity` MUST be a stable account identifier (Signal: the ACI UUID), never a phone number.
   Numbers are reassigned. A number may be shown only as display metadata in a reply, never
   sent as the identity.
2. **Idempotency.** `idempotency_key` MUST be the transport's message id (Signal: timestamp plus sender
   ACI). The coordinator cannot detect adapter replay.
3. **Fingerprints.** Send `attested_fingerprint` on every Inbound (the sender's current identity-key
   fingerprint, at most 256 bytes, no control characters). An adapter that never sends fingerprints gets
   no key-change protection (conformance warns).
4. **`IdentityEvent`.** Send `KEY_CHANGED` the moment the transport reports a safety-number or
   identity-key change, `DEVICE_ADDED`/`DEVICE_REMOVED` for audit. Un-namespaced `native_identity`, as
   everywhere. It is a `ChannelMsg` payload, not a message: it never creates a turn. Events are
   rate-limited per instance (30 per minute); an unknown kind applies nothing.
5. **`conversation_kind`.** Set `CONVERSATION_KIND_DIRECT` for one-to-one conversations and
   `CONVERSATION_KIND_GROUP` for groups. A coordinator treats anything else (including UNSPECIFIED) as
   GROUP for `dm_only`, `/secret` and link redemption (UNSPECIFIED is also not-GROUP for ownership claiming on `oidc_jwt`, section 8a); lying is a trust breach. An adapter that sends no `conversation_kind` cannot redeem link codes
   and, on an `adapter_attested` instance, gets every message refused (`group_tools_disabled`). Send DIRECT for a genuine one-to-one conversation: otherwise `kubeclaw/link_device` is not offered. (DIRECT is not needed to avoid sender labels: the model sees them only when a turn's history shows more than one sender, or someone other than the owner speaks in an owned conversation.)
6. **Link codes.** Do not forward, log or store a link code; send it as a normal message from the user.
   It will be intercepted; do not echo it.
7. **One live instance per transport account**, and a stable instance id across redeploys (a rename
   orphans every link; run one live instance per account, because two double-deliver and are unsupported).
8. **Upgrade the adapter BEFORE moving its type to `adapter_attested`.** An adapter that sends
   `conversation_kind = 0` is refused under `dm_only` and cannot redeem link codes on any weak scheme.
9. **State the model to your users**: the adapter verifies the sender; KubeClaw does not.
10. **Cancel is honoured** on `adapter_attested` (section 10's table).
11. **`conversation_kind` also reaches capabilities.** A capability that declares `identity_claims.conversation_kind` receives `"direct"` or `"group"` on its identity token,
    derived from the kind you send. The stored kind is monotonic: once any message of a conversation arrives as GROUP or UNSPECIFIED, it reads `"group"` for good. Send DIRECT
    only for a real one-to-one conversation, on every message of it; a lying adapter weakens the claim for every memory capability.

### Link codes

An `adapter_attested` sender starts as the anonymous principal. To link a device to a KubeClaw user:

1. The user asks, on a channel where they are verified, for a code. The model calls the
   `kubeclaw/link_device` tool (the user needs `identity:link` and `tool:kubeclaw/link_device`; nobody holds them by default, not even `admin`; an operator grants them), declaring the account id of the device identity to link (ASCII graphic characters, at most 64, as the user sees them). The call works only in a direct conversation (`conversation_kind` DIRECT on every message), in a turn the user started, and needs the owner's approval of that identity in their own session first. The reply
   carries a code `LINK-XXXX-XXXX-XXXX` (single use, valid 10 minutes, bound to that declared id).
2. The user sends that code as an ordinary direct message from the device. The coordinator intercepts a
   whole message of that shape before any gate or the model, names the account, and asks the user to
   reply `YES` within **2 minutes**.
3. The user replies `YES`; the identity is linked and pinned to the fingerprint on that message.

Notes for the adapter: a `YES` sent before the code message has been processed is treated as ordinary
text (the user must resend `YES` once the prompt has arrived). A code sent in a group is burned
(`link_code_burned`: request a new one and send it in a direct message). `link_code_refused` is returned
only when the requester is no longer eligible, the device identity is already linked (the code is burned),
or step 2 hits a conflict. Everything else (a wrong, expired or used code, a different sender, a message
that merely has the shape of a code) gets no reply at all, so the reply is no oracle. A `YES` sent after
the 2-minute window is ordinary text. Show the End
error text to the user verbatim.

### Key changes

When the pinned fingerprint changes, or you send `KEY_CHANGED`, the identity is marked `needs_relink`.
New messages from it are then treated as the anonymous principal, and a message that was already queued
ends with `identity_needs_relink` ("this account's device identity changed and must be re-linked"). The
user re-links with a fresh link code (the redemption pins the new trusted fingerprint), or an operator
clears the flag (`kubeclaw-admin identity clear-relink`, INSTALL section 11a). What is NOT revoked:
running turns, minted delegation tokens, background tasks and schedules owned by the principal
(risk 237); only new channel resolution and the dequeue of queued messages are affected.

### Groups

`attested` instances are `dm_only` by default: a message whose `conversation_kind` is not DIRECT ends with
`group_tools_disabled` before any gate or the model. The bot does not run tools, and sends no model reply,
in groups on an attested instance (risk 241).

An operator can opt an instance in with `group_policy: members` (INSTALL, section 11a). Then a message is admitted only when you set
`Inbound.conversation_kind` to GROUP explicitly for group traffic; `UNSPECIFIED` (and any unknown value) stays refused with
`group_tools_disabled`, so an adapter that does not send the field gets nothing in groups. Each group turn runs as the sender of that
message, so set `native_identity` per message, not per group. Send the replies for a group to the group's `conversation_ref`. Link-code
redemption and `/secret` still work only in a DIRECT conversation.

### Anonymous senders need a quota bucket

A sender that is not linked to a user is the anonymous principal, and a quota bucket must exist for it or it is refused. Anonymous
senders need a `channel_instance` `llm_turn` quota bucket on your instance. Without one, every message from an unlinked sender ends with
`not permitted: this identity has no access on this channel`, whatever the roles and ceilings say. The operator creates it with
`kubeclaw-admin quota set --channel-instance <instance id> --kind llm_turn --capacity <n> --refill-per-second <r>` (INSTALL, section 11a).
The wire text is the same generic one for every cause, so it does not tell the user (or you) that a bucket is missing; the coordinator's log names the specific reason
(`reason="anonymous_no_bucket"` on the turn's `turn finished` and failure lines; there is no audit row for it). Show the End error text to the user verbatim.

## 14. Credentials pasted in chat (`/secret`) and redaction

Spec: `docs/specs/2026-10-10-v2-secret-backends.md` sections 5.2 and 5.3.

A user stores a key for a service by pasting it: `/secret <name>` shows where the key will go, `/secret <name> <key>` stores it.
The coordinator consumes any message whose text starts with the command word (after leading whitespace and invisible format
characters, matched case-insensitively, `/secret@<botname>` accepted) BEFORE the turn queue and the model. For `signed_webhook`
channels the text it looks at is the verified body text. **A consumed message never reaches the model, the history, the audit
body or the logs.** The coordinator answers it itself: a success or preview is an ordinary reply (`OutboundEnd`), a refusal is an
`Error` with code `secret_refused` whose message text is coordinator-authored and never contains the key. Show that text to the
user. You do not implement the command; you only have to make these things true.

**A weak scheme needs the operator's grant.** On a channel whose manifest declares `verification` `none` or `adapter_attested` the
coordinator still consumes `/secret`, but it refuses it with `Keys cannot be set from this channel. Use a verified channel or ask your operator.`
(`Error` code `secret_refused`) unless the operator granted `invoke secret:user` in the instance's ceiling (`docs/INSTALL.md`, section 11a,
"Keeping `/secret` on this channel"). This holds for every form, a bare `/secret` and a preview included, and nothing is stored or previewed.
Show the text to the user as with any `secret_refused`; the DIRECT rule below applies on top when the grant is present. Verified schemes
(`oidc_jwt`, `matrix_event`, `signed_webhook`) are unaffected.

1. **`conversation_kind`.** The key is accepted only when you set `Inbound.conversation_kind` to DIRECT. Unspecified and GROUP are
   refused ("Not stored. You posted in a group conversation - revoke this key at the provider."). Set DIRECT only for a real 1:1
   conversation; a lying adapter defeats this rule (the same trust as `dm_only`, risks 236 and 249).
2. **Strip reply fallbacks and quotes** before you put the user's text in `Inbound.text`. The command word must be first: a
   Matrix `> quoted line` fallback or a forwarded-from header in front of `/secret` pushes it out of first position, and the
   message then goes to the model as ordinary text (key included).
3. **`native_message_id`.** Put the platform's id for the user's message in `Inbound.native_message_id` (field 13), so the
   coordinator can name it back to you. It may be empty if the platform cannot address a message.
4. **Redaction, if you can.** Declare `Features.redaction` (field 7). For each consumed `/secret` message that carries a
   `native_message_id` the coordinator sends `CoordinatorMsg.redact` = `Redact { conversation_ref, native_message_id }` (tag 5).
   Delete (redact) that message in `conversation_ref`. It is **best effort**: log a failure without the message content, do not
   retry it in a loop, and never let it affect anything else; storage never depends on it. Make the operation idempotent per
   message (the Matrix reference uses the transaction id `kc-redact-<event_id>`). An adapter that did not declare `redaction`
   never receives `Redact`, and the success reply then tells the user to delete their message themselves.

The reference implementation is `reference/channel-matrix` (an `m.room.redaction` through the `matrix-client` broker entry; the
bot needs the room's redact power level, otherwise the redaction fails and is only logged). Platforms and independent adapters may
keep the pasted message anyway (accepted risk 251), so tell users to treat any key pasted in a chat as exposed to that platform.

**Delete your stored copy.** `inbound_consumed_secret` (field 7) on `OutboundStart` and `OutboundEnd` tells you to
delete your stored copy of that message (a cache, a log, a UI row). The flag is set for every message the coordinator
intercepts as a `/secret` command, whether the store succeeded, was refused (`secret_refused`) or the install is
unconfigured, and also when the coordinator's dedupe check is unavailable (`identity_unavailable`). It is also set on the
reply to a duplicate delivery of a `/secret` message (a retry after a lost reply), so a re-stored copy is deleted too. It is
never set for a `conversation_not_owned` refusal, and messages refused before interception (size limit, rate limit,
verification failure) are unflagged. The frame is buffered and replayed, and the End carries the flag
too because an End may be the only frame that carries it (the Start can fall out of the outbound buffer). To act on it:

- **Flagged Start.** Delete the stored copy whose idempotency key matches the Start's, and remember that you handled this
  turn (a bounded set of handled `turn_id`s; keep it past the End, because a flagged End can be replayed after a reconnect).
- **Flagged End.** If you already handled that turn's Start, do nothing: a second delete would remove a different,
  unrelated copy. Use the idempotency key from that turn's Start if you saw it, flagged or not. Only when you never saw the
  turn's Start, delete the oldest stored copy in that conversation. The End has no idempotency key, so an adapter that only
  sees the End can identify the stored message by conversation and arrival order only; that is the documented limit.
  With several replicas, a dead session pin (section 7, "A replica dying mid-turn") sends the flagged End to the current session, which may be a replica that never saw the Start; that is why section 7 requires stored copies to be shared between replicas.
- **Idempotent.** A frame replayed after a reconnect, or a turn for which you hold no stored copy (a stateless adapter, or
  the copy is already gone), is a no-op, not an error, as is a flagged frame for a handled turn. Deliver the reply as usual.

The flag is the reliable signal for your own stored copy. Redact stays live and best effort for the platform's visible
message; the two are independent, so do both.

**`/forget-me` and `ERASE ME` (self-erasure).** When the operator enables `KUBECLAW_SELF_ERASE`, the coordinator also consumes two more whole-message commands before the model: `/forget-me` (or `/forget-me@<botname>`), then `ERASE ME` within two minutes, and only in a DIRECT conversation. The same rules apply: set `conversation_kind` DIRECT only for a genuine 1:1 conversation and strip reply fallbacks and quotes (the command must be the whole message; any other words make it ordinary text). Both messages are consumed like a link code: never a turn, never in the history, not logged as text, and a duplicate delivery gets the duplicate-delivery reply. The coordinator answers each with an ordinary reply (the confirmation prompt, then "Your account is being erased. Messages you send from now on are refused.") or a `self_erase_refused` `Error` whose text it authors; show that text to the user. There is nothing to redact (neither message carries a secret) and no `inbound_consumed_secret` flag. After the confirmation every later message from the identity is refused as `identity_invalid`, because the account is a disabled tombstone. On `none` and `adapter_attested` channels the account is the one linked to the sender identity you assert, so a user can erase their account only through an identity you vouch for (INSTALL, "Erasing a person").

**`/notices` (notices from a capability).** The coordinator also consumes the whole message `/notices` (or `/notices@<botname>`, case-insensitive) before the model, with the arguments `on <capability>`, `off <capability>` and `off all`, or none to list. `on` and the list are answered only in a DIRECT conversation (the same `conversation_kind` rule as `/secret`: set DIRECT only for a genuine 1:1 conversation); `off` works in any conversation. Keep the command unmodified (strip reply fallbacks and quotes; any other words in front make it ordinary text) and show the reply: a success is an ordinary reply (`OutboundEnd`), a refusal is an `Error` with code `notices_refused` whose message is coordinator-authored. A grant records the conversation `on` was sent in, and the capability's later messages arrive there as unsolicited Ends (section 11), so that conversation must stay addressable by its `conversation_ref`. You do not implement the command or the grant. Operators: `docs/INSTALL.md`, "Capability notices".

**Retraction versus `Redact`.** `Redact` removes the platform's visible copy of a message KubeClaw itself consumed (a `/secret`). A retraction (section 3) tells KubeClaw that
the user took a message back, and tombstones KubeClaw's stored copy of it, found by its `native_message_id`. They answer different questions; neither replaces the other.

## 15. Transcript ownership and `History`

**Retention.** Nothing here expires on its own. Transcripts, summaries, attachment links and the attachment blobs they reference
are kept indefinitely (risk 33), until you call `DeleteConversation` for a conversation (below) or the operator deletes the
whole channel instance, which removes its conversations (their blobs are then unreferenced and are reclaimed after an hour,
section 4).

The exceptions are blobs that no message references and the raw results of background tasks that could not be delivered, which keep their text until a
conversation deletion erases it. Since this release operator and principal
erasure exist (see INSTALL, "Retention"): an operator erases one conversation with `kubeclaw-admin conversation rm`, and a
disabled user's data with `kubeclaw-admin user erase` (`POST /admin/users/:username/erase`). An adapter can still offer only
`DeleteConversation` for a conversation; person-level erasure is an operator action, so tell users who ask for everything to be
deleted to contact the operator. Retention for operators is in `docs/INSTALL.md`, "Retention".

**The coordinator owns the transcript.** The conversation the model sees (its user and assistant messages, tool calls and
results, summaries) lives in the coordinator's database, keyed by `(instance, conversation_ref)`. An adapter may cache what it
relays (a UI needs to render fast), but its copy is a cache: when they differ, `History` is the source of truth. An adapter
that keeps nothing durable (a pod with no volume) loses nothing by restarting; it re-reads `History`.

`rpc History(HistoryRequest) returns (HistoryResponse)` is a unary call on the same `ChannelService`:

- **Auth.** Two metadata headers, both required: `x-kubeclaw-channel-credential` (the instance's credential, as for `Session`) and
  `x-kubeclaw-channel-instance` (the instance id the credential belongs to; a credential only means something for its own instance).
  Either missing, or a credential that does not match that instance, is `UNAUTHENTICATED`.
- **Scope.** Only that instance's conversations. `conversation_ref` is the value you send on `Inbound`. A conversation that does not
  exist for your instance and one that belongs to another instance both answer `NOT_FOUND` with the same text, so existence of
  other instances' conversations cannot be probed.
- **Content.** User and assistant messages only (`role` is `"user"` or `"assistant"`). Tool calls and results, summaries and
  assistant steps that only called tools are never returned. `text` is what the user sent or was shown; `ts` is Unix milliseconds on
  the coordinator's clock; `attachments` are the user's `AttachmentRef`s, each carrying its sanitised `name` when it had one
  (fetch bytes from the blob listener as for any attachment). `native_identity` is the sender's `Inbound.native_identity` exactly as you supplied it (empty for assistant messages,
  for turns no user message started, such as schedules, and for messages stored before this field existed). It is adapter-supplied
  and on an unverified channel not a proof of who wrote it.
  A `user` row with an empty `native_identity` is not necessarily typed by a user: it is a scheduler- or system-originated prompt
  the model saw, or a row stored before this field existed.
- **Order and paging.** Within a page messages are oldest first; pages walk backwards. The first call leaves `before` empty and
  returns the newest `limit` messages. If older messages remain, `next_before` is an opaque cursor: pass it as `before` to get the
  next older page. `next_before` is empty when there are no older messages. Do not parse a cursor. A page may hold fewer than `limit` messages
  because tool-only rows are skipped, so page on `next_before`, never on the message count.
- **Limit.** `limit` 0 means 50; more than 200 is clamped to 200 (never an error). A `before` this service did not issue is
  `INVALID_ARGUMENT`.

### Retracted messages

A message retracted with `MessageRetracted` (section 3) stays in the transcript as an empty row. `History` omits it (the query filters it out, so a tombstone never shortens a page; page on
`next_before`, as always), the model sees `[message retracted by the sender]` in its place, and its attachment blobs are deleted unless another message of the conversation
still references them. Best effort: the assistant's replies to it, tool results that quoted it, and copies held by capabilities, by your adapter or by the platform are not
touched. Say so to users who ask for Signal-grade deletion.

### Deleting a conversation

`rpc DeleteConversation(DeleteConversationRequest{conversation_ref}) returns (DeleteConversationResponse{})` erases a conversation
you own, for example when a user asks to delete their chat or the platform deleted the room. It is optional: an adapter that
never calls it needs nothing. An older coordinator answers `UNIMPLEMENTED`; handle that. Deleting a single message is not supported.

- **Auth and scope.** Identical to `History` (credential + `x-kubeclaw-channel-instance` metadata; only your instance's conversations).
  A conversation that does not exist for your instance and one that belongs to another instance both answer `NOT_FOUND "no such conversation"`.
- **Idempotency.** The second call for the same ref is `NOT_FOUND`. After a retry, treat `NOT_FOUND` as "the conversation does not exist (or was already deleted)". `NOT_FOUND` means there is no conversation row for the ref; it does not mean nothing else mentions it (see "What it does not do").
- **Errors.** `UNAUTHENTICATED` (credential/instance), `INVALID_ARGUMENT` (empty ref), `NOT_FOUND`, `ABORTED` ("conversation busy, retry":
  the coordinator could not take the conversation's turn slot within 10 seconds; no data was erased, but turns may already have been cancelled; retry), `INTERNAL` (no data was erased; retry; but turns may already have been cancelled).
- **What is erased.** The conversation row and its messages, summaries and attachment links; the attachment bytes of your instance that no
  other message references (bytes shared with a surviving conversation stay); the text of background tasks that pointed at the conversation
  (`description` becomes `[erased]`, as does a non-null `result_preview`; `result_content` is cleared; the rows remain as shells with status and timings only);
  the prompts of schedules for that ref (live ones are cancelled with `cancelled_by` `system:conversation_deleted`; already-cancelled ones keep theirs; the payload is cleared); and every other
  stored copy of the `conversation_ref` (task and schedule rows keep an `erased:<id>` placeholder, service origin and link-code provenance is cleared).
- **Running and queued turns.** They are cancelled first (the adapter that owns each cancelled turn gets `turn_cancelled`, and an audit row is written per cancelled turn, running or queued).
  While the delete is acquiring the conversation (up to 10 seconds) every running or queued message is cancelled, including one you send in that window: it gets
  `turn_cancelled`, and its idempotency key is recorded as seen, so replaying the same key will not run it again; resend with a new key.
  Only a message arriving after the delete holds the conversation waits, and it then starts a FRESH conversation with an empty history, as does any message after the delete. Deleting a conversation whose first turn is still running (not yet persisted) cancels that turn and returns `NOT_FOUND`.
- **Adapter duties.** The coordinator erases only its own copies. Delete your platform copy, your local caches and any stored attachment
  blob ids for that ref yourself. Suggested order: delete on the platform first, then call `DeleteConversation` (a late inbound on the ref
  would otherwise start a fresh conversation). Set the gRPC deadline above 10 seconds plus erase time (for example 30 seconds); if the client
  times out while the server is still working, a retry may see `NOT_FOUND` for a delete that succeeded. On `UNIMPLEMENTED` (older coordinator)
  treat deletion as unsupported, do not retry, and fall back to local cleanup.
- **Audit.** The coordinator records that a deletion happened (one row: no principal, via `channel:<instance>`, conversation uuid and counts; never the ref or any content).
- **What it does not do.** It does not recall messages already delivered to the platform or to the model provider, and `Redact` stays best
  effort. Coordinator memory holding undelivered replies for a disconnected adapter is not purged (bounded, lost on restart). Free-text cancel
  reasons on task rows are system text and are kept. A deduplicated upload of identical bytes by the same instance racing the delete can lose its blob; the
  turn that referenced it fails with the existing "blob no longer available" error and the adapter re-uploads.
- **Ref with no conversation row.** If the conversation row does not exist (for example its first turn never persisted), the call answers `NOT_FOUND`
  and nothing is scrubbed: task, schedule and link-code rows that mention the ref keep it.
- **Lock contention.** The erase briefly holds the channel instance's advisory lock; instance put/delete/rotate and schedule creation for that instance wait for it.
- **Operators.** An operator can list conversations and erase one on a user's behalf with `kubeclaw-admin conversation rm <id>`
  (`DELETE /admin/conversations/:id`, the same erase as this call), and can erase a disabled person's data with
  `kubeclaw-admin user erase <username>`. See INSTALL, "Retention".

The reference `channel-http` adapter exposes `GET /history?conversation=<ref>&before=&limit=` and `POST /delete` (`{"conversation": "<ref>"}`) as **test vehicles** for the e2e
suite. They are unauthenticated (they answer, or erase, for any caller on the instance's conversations); do not expose it to untrusted peers and do
not copy it.

## 16. Renewing the tunnel token

An adapter that reaches an external system through the broker's CONNECT tunnel (`credential_mode: local`) or holds a
broker token (`brokered`) is given a token that expires: at most `KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS` (default 24 h) after
it was minted. Do not ask the operator to re-mint it; renew it yourself with the credential you already hold.

```
POST http://<coordinator>:9001/v1/channel-token
x-kubeclaw-channel-credential: <your channel credential>
x-kubeclaw-channel-instance:   <your instance id>
Content-Type: application/json            (body optional)

{"ttl_secs": 3600, "entries": ["..."]}    (both optional; ttl 1 to the maximum, default the maximum;
                                           entries a non-empty subset of allowed_entries, default all of them)
```

`200 {"token": "...", "expires_at": <unix seconds>}`. The token is for your instance only, with the entries you ask for in
`entries` (a subset of your channel type's `allowed_entries`) or, if you omit it, all of them. Renewal does not remember
how the original was minted: if yours was minted narrow, pass the same `entries` every time. A wrong or missing credential is `401`; a `ttl_secs` above the maximum is `400` naming
`ttl_secs`. Renew at about 80% of the lifetime (`expires_at` minus now, times 0.8), swap the token in memory or in the
file your adapter reads, and let connections already open finish: a token is checked when a tunnel is opened, so an
established tunnel is not cut when its token expires. On a `401`, do not retry in a tight loop: the credential was
rotated or the instance deleted. The reference IRC adapter (tunnel token) re-reads its token file on every connection attempt and the reference web
adapter (a broker token, `KUBECLAW_BROKER_TOKEN_FILE`) re-reads its file on every request, so neither needs a restart:
something that holds the channel credential (a sidecar or CronJob) calls this route and updates the Secret the file is
mounted from. The reference adapters do not renew by themselves; a production adapter should.

**A token cannot be revoked within its lifetime.** The broker keeps no deny list. Tokens already issued stay valid for opening new tunnels until
they expire, even after the instance's credential is rotated or the instance is deleted. Signing-key rotation is the revocation path:
retiring the key that signed a token (INSTALL, "Keyring rotation") makes that token refuse; it also invalidates every other live token that key signed until it is renewed (INSTALL, "Keyring rotation"). Keep the TTL short (`ttl_secs` on mint and renewal) so the window is small;
renewing at 80% of a short lifetime costs one call.

## 16a. Using the CONNECT tunnel

An adapter of a `credential_mode: local` channel type reaches its external host through the broker's HTTP `CONNECT` tunnel. The
broker checks the token and the destination, then relays raw bytes. TLS, if the protocol uses it, is yours end to end: the broker does not terminate it.

Send the request to the broker's tunnel address (`KUBECLAW_BROKER_CONNECT_ADDR`, `host:port`, for example `broker.kubeclaw.svc.cluster.local:8443`):

```
CONNECT api.chat.example:443 HTTP/1.1
Host: api.chat.example:443
x-kubeclaw-token: <tunnel token>
```

The request line carries the authority of the upstream, always with its port. `x-kubeclaw-token` carries the tunnel token minted for your
instance (section 16 renews it; the entry you CONNECT to must be one of the token's `entries`). On `200` the connection is now a raw byte pipe to the upstream.

| Status | Meaning |
|---|---|
| `200` | the tunnel is open; start your protocol (TLS handshake first, if any) |
| `400` | the request line has no authority or no valid port. Fix the request; do not retry |
| `401` | no `x-kubeclaw-token` header. Send one |
| `403` | the token is not valid for tunnels (bad signature, expired, the wrong kind), it does not name this entry, or the destination was refused by the broker's address checks. Renew the token (section 16); if it keeps happening, ask the operator |
| `404` | no catalog entry has this host and port. Check the authority against the entry's `tunnel_host` and `tunnel_port` |
| `502` | the broker could not connect to the upstream. Back off and retry |
| `503` | 8 tunnels are already open for this entry. Close one or wait |

Rules to know:

- **Authority matching.** The broker compares your authority to the entry's `tunnel_host` and `tunnel_port` exactly: ASCII-lowercased, one
  trailing dot stripped, and the port must be explicit (there is no default port). `API.Chat.Example.:443` matches `api.chat.example:443`; `api.chat.example` alone is a `400`.
- **8 tunnels per entry.** The cap is per catalog entry and per broker process (per replica), not across all adapters, and is not configurable.
- **300 seconds idle.** A tunnel with no bytes in either direction for 300 seconds is closed by the broker. Send a keepalive of your protocol
  well inside that, and reconnect when a tunnel drops.
- **One host and port per entry.** A transport that talks to several hosts needs one catalog entry for each, all in your type's `allowed_entries`
  (INSTALL, "Several hosts for one `local` channel").
- The token is checked when the tunnel opens. An open tunnel is not cut when the token expires.

## 17. Consuming the contract

The wire contract is one file, `crates/proto/proto/kubeclaw/channel/v1/channel.proto` (package `kubeclaw.channel.v1`, no imports),
and the crate `kubeclaw-proto` (`crates/proto`) compiles it with the vendored `protoc`, so you need no system `protoc`. Nothing is
published to crates.io.

**State today: no release has been tagged.** The repository has no `v0.1.0` tag (any other tags it has are internal milestone markers, not releases). The first release, `0.1.0`, is prepared:
`CHANGELOG.md` has its `[0.1.0]` section, every published crate carries version `0.1.0`, and `scripts/release.sh 0.1.0` (a dry run) packages
and builds everything. Tagging and publishing it (`scripts/release.sh 0.1.0 --publish`) is the maintainer's act and has not happened. **Pin a
commit with `rev = "<sha>"` until it does**; from then on pin the tag. Two ways to consume the contract:

**A. Git dependency on `crates/proto`** (Rust adapters; the repository is public at `https://github.com/mrmagooey/kubeclaw.git`, and a fork or mirror substitutes its own URL):

```toml
[dependencies]
kubeclaw-proto = { git = "https://github.com/mrmagooey/kubeclaw.git", rev = "<sha>", default-features = false }
```

Once `v0.1.0` is published, replace `rev = "<sha>"` with `tag = "v0.1.0"`.

`default-features = false` drops the `schemas` feature (the `jsonschema`, `serde_json` and `once_cell` dependencies and the
manifest validators), which an adapter does not need. Cargo finds the crate inside the workspace by its package name. The crate
re-exports the exact versions its generated code was built against, so use them rather than adding your own and risking a version
mismatch:

```rust
use kubeclaw_proto::channel::{channel_service_client::ChannelServiceClient, ChannelMsg, CoordinatorMsg};
use kubeclaw_proto::{prost, tonic};
```

The generated code is for `tonic` **0.12** and `prost` **0.13** (`crates/proto/Cargo.toml`); anything else you depend on that
names `tonic` or `prost` types must use the same minor versions. If your environment cannot fetch with cargo's built-in git client
(a private mirror or authenticated remote, SSH-only access, a credential helper it does not know), set `CARGO_NET_GIT_FETCH_WITH_CLI=true`
(or `[net] git-fetch-with-cli = true` in `.cargo/config.toml`) so cargo shells out to your `git`, which already has your credentials. The
repository is public, so an anonymous fetch should need no credentials: if a fetch fails with a `401` from your network, set that option
and report it.

**B. Vendor the `.proto`** (any language, or Rust without the git dependency): copy
`crates/proto/proto/kubeclaw/channel/v1/channel.proto` into your repository at a known commit (or tag, once one exists) and generate a client with your own
toolchain (`tonic-build`/`prost-build`, `grpc_tools`, `buf`, ...). The file has no imports; generate the `ChannelService` client. Re-copy
it when you move to a newer tag, and read the diff and `CHANGELOG.md`.

**Compatibility (the policy for tagged releases).** One tag `vX.Y.Z` is the version of every published artifact: `kubeclaw-proto` (the
channel protocol and the JSON Schemas), the two SDK crates (`kubeclaw-capability-sdk`, `kubeclaw-channel-sdk`) and the two conformance
harnesses. The same tag also names the three core images (`kubeclaw-broker`, `kubeclaw-coordinator`, `kubeclaw-operator`) and the Helm chart `charts/kubeclaw`, which an operator deploys rather than depends on. Nothing is published to crates.io: consume a tag with `git = ..., tag = "vX.Y.Z"`. While the version is `0.x`, an additive change
ships as a patch release (`0.1.y`); anything that breaks an existing consumer bumps the minor and is listed under "Changed" in
`CHANGELOG.md`. What "breaking" means depends on the artifact. **Wire protocol** (`channel.proto`, `Register.features`): a removed or
renumbered field, a changed meaning, or a new harness check that fails an adapter that passed the previous release's checks. **SDK crates**:
a removed or changed public Rust item (type, function, field, trait, feature name, or an MSRV raise); items marked `#[doc(hidden)]` are
not public API. **Capability and tool contracts** (identity-token claims, hook argument and result schemas, manifest schemas): the same
rule applies on a best-effort basis, and no further. The token claims and the hooks are covered by the capability harness and the SDK's
schema tests; the tool and manifest contracts have no harness coverage that guarantees it, so read `CHANGELOG.md` before upgrading. A
coordinator built from tag `vX.Y.Z` accepts adapters and capabilities built against any `v0.Y.*` with the same minor. Optional behaviour is
negotiated through `Register.features`; adapters and capabilities must ignore unknown fields, frames, `oneof` variants, claims and enum
values.

**The channel SDK.** A Rust adapter that needs only the coordinator link (connect, `Register` first, credential re-read on every attempt,
reconnect with backoff, an outbox that survives reconnects) depends on `kubeclaw-channel-sdk` from the same repository and tag instead of
copying the link code (`ChannelLink`; see section 18 and `crates/channel-sdk/README.md`). It has no acknowledgement, redelivery or attach
machinery, and no jitter.

### Moving from `rev =` to `tag =`

When `v0.1.0` is published, a satellite repository moves in one change:

1. Replace `rev = "<sha>"` by `tag = "v0.1.0"` in every `kubeclaw-*` git dependency. All of them come from the same repository and the same
   tag, because one tag versions them together; Cargo resolves each crate by package name inside the workspace.
2. Drop `default-features = false` only if you want the schema validators.
3. Move a hand-rolled `VerifyingKeyRing` copy or `jsonwebtoken` verification onto `kubeclaw-capability-sdk` (core features), and a
   hand-rolled coordinator link onto `kubeclaw-channel-sdk`.
4. Replace `cargo install --rev` of the harness by `--tag`, or use the released binary.
5. Run the harness against the new tag.
6. In the README ecosystem table, the row's "Core pin" becomes the tag.

**Running the conformance harness.** Three ways, all the same program (`kubeclaw-conformance-channel`, a fake coordinator on the address you give):

```bash
# 1. release binary (static, x86_64 Linux): from https://github.com/mrmagooey/kubeclaw/releases/tag/v0.1.0
#    download the binary AND its .sha256 into one directory, then verify and run
sha256sum -c kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl.sha256
chmod +x kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl
./kubeclaw-conformance-channel-v0.1.0-x86_64-linux-musl 127.0.0.1:9000

# 2. container image (binds 0.0.0.0:9000 inside; -p works on any host, --network host is the Linux alternative)
docker run --rm -p 9000:9000 ghcr.io/mrmagooey/kubeclaw-conformance-channel:0.1.0

# 3. from source
cargo install --git https://github.com/mrmagooey/kubeclaw.git --tag v0.1.0 --locked --bin kubeclaw-conformance-channel kubeclaw-conformance-channel
```

Point your adapter's coordinator address at it (`http://127.0.0.1:9000`). With the image on a Linux CI runner, a service container
works too. Routes 1 and 2 exist only after the release is published; before that, use route 3 with `--rev <sha>` or
`cargo run -p kubeclaw-conformance-channel -- 127.0.0.1:9000` from a checkout.

Until v0.1.0 is published, build the harness from source at a commit:

```bash
cargo install --git https://github.com/mrmagooey/kubeclaw.git --rev <sha> --locked --bin kubeclaw-conformance-channel kubeclaw-conformance-channel
```

It prints `PASS`, `FAIL` and `WARN` lines and exits 0 if every check passes, 1 if a check failed and 2 if a check could not be decided. What each check proves, what is advisory, and the scheme
options are in section 9. A Rust adapter can also call `run_channel_suite` from its own tests (the crate is a library too; see
`conformance/channel/tests/reference_adapter.rs`).

## 18. Reference adapter conventions (recommended, not required)

`reference/channel-web` is a vehicle for the `oidc_jwt` protocol surface, not a production pattern: it has no session handling or
token refresh and does no adapter-side conversation-ownership check (the coordinator enforces it for owned conversations, section 8a, and its module doc). `reference/channel-http` trusts the user
named in the request. Copy their protocol handling, not their HTTP surface.

The reference adapters in `reference/` share a few conventions. Nothing in the coordinator depends on them: a production adapter may
configure itself any way it likes. Following them means the e2e harness, the conformance tests and the INSTALL walkthrough
work with your adapter unchanged.

| Name | Meaning | Required | Read by |
|---|---|---|---|
| `KUBECLAW_COORDINATOR_ADDR` | gRPC address of the coordinator's channel listener, e.g. `http://coordinator:9000` (plaintext unless the operator enabled listener TLS; see INSTALL "Network exposure and listener TLS") | yes | all but channel-local (a tunnel probe that never dials the coordinator) |
| `KUBECLAW_CHANNEL_INSTANCE_ID` | the instance id the operator created; sent as `Register.instance_id` and, by adapters that call the blob or history endpoints, as `x-kubeclaw-channel-instance` (the channel SDK sends the credential header always and this header only when configured) | yes | all but channel-local |
| `KUBECLAW_CHANNEL_CREDENTIAL_FILE` | path to a file holding the session credential (mounted from a Secret; re-read on every connection attempt, so a rotation needs no rebuild) | yes | all but channel-local |
| `KUBECLAW_CHANNEL_TYPE` | the `channel_type` sent in `Register`; must equal the instance's registered type (`FAILED_PRECONDITION` otherwise) | no, default `http` / `webhook`; the other reference adapters hardcode theirs | channel-http, channel-webhook |
| `KUBECLAW_HTTP_BIND` | `host:port` for the adapter's own HTTP surface; port `0` picks a free one | no, default `0.0.0.0:8080` | channel-http, channel-web, channel-webhook, channel-device |
| `KUBECLAW_BLOB_BASE_URL` | base URL of the coordinator's blob listener (9001), for attachments | channel-http: yes | channel-http |
| `KUBECLAW_BROKER_CONNECT_ADDR` | `host:port` of the broker's CONNECT tunnel listener, e.g. `broker.kubeclaw.svc.cluster.local:8443` (section 16a) | channels that tunnel to an external host | channel-irc, channel-local |
| `KUBECLAW_BROKER_TOKEN_FILE` | file holding the tunnel/broker token (section 16), re-read on use | channels that reach an external system | channel-irc, channel-matrix, channel-web |
| `KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS`, `KUBECLAW_CHANNEL_DECLARE_PRESENCE` | declare `tool_events` / `presence`; only the exact value `true` declares them (default off). channel-http renders the End's `tool_failures` in the SSE `done` event as `"tool_failures": [{"tool","code","message"}]` (absent when empty) | no | channel-http |
| `KUBECLAW_CHANNEL_DECLARE_THINKING` | declare `thinking` (`stream`); unset or any other value declares nothing. channel-http renders each `ThinkingDelta` as an SSE `thinking` event `{turn_id, model_call, text, redacted}`; `text` is data (a JSON string), never interpreted | no | channel-http |
| `KUBECLAW_CHANNEL_DECLARE_REPLY_MODE`, `KUBECLAW_CHANNEL_DECLARE_TOOL_ACTIVITY` | declare `reply_mode` (`narrated`, `final` or `summary`) / `tool_activity` (`status` or `detail`); unset or any other value declares nothing. channel-http renders each `ToolActivityEvent` as an SSE `tool_activity` event `{turn_id, conversation, call_index, tool, phase, ok?, code?, arguments_json?, result_text?, ...}` (the detail fields only when the frame carries them). `POST /message` also accepts an optional `"kind": "direct" | "group"` that is sent as `Inbound.conversation_kind` | no | channel-http |
| `KUBECLAW_CHANNEL_DECLARE_STREAMING`, `_ATTACHMENTS`, `_CONSULTED_LINKS`, `KUBECLAW_MAX_MESSAGE_BYTES` | what `Register.features` declares; only the exact value `false` turns a feature off | no | channel-http (streaming also channel-web) |

The adapter-specific variables (`KUBECLAW_IRC_*`, `MATRIX_*`, `KUBECLAW_OIDC_*`, ...) are documented in each adapter's `main.rs`.

**The channel SDK.** The channel SDK (`kubeclaw-channel-sdk`) runs the coordinator link; `reference/channel-webhook` and
`reference/channel-device` use it and are the examples; the other vehicles are hand-rolled. The SDK always sends the credential header
(`x-kubeclaw-channel-credential`, the file re-read on every attempt) and sends the instance header (`x-kubeclaw-channel-instance`) only
when `LinkConfig::instance_header` is set; the two ported vehicles do not set it.

**The `KUBECLAW_HTTP_BOUND=` line.** Once its HTTP listener is bound and before it serves, an adapter prints one line to stdout:
`KUBECLAW_HTTP_BOUND=127.0.0.1:41873` (the real address). With `KUBECLAW_HTTP_BIND=127.0.0.1:0` the port is chosen by the OS, and this line is
the only race-free way for a parent process (a test, a supervisor, the conformance runner) to learn it: the alternative is
binding a port, closing it and hoping nobody takes it before you rebind. Print it as the first stdout line and nothing else on stdout
before it; send logs to stderr.
