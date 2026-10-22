# Changelog

All notable changes to the KubeClaw channel contract (`kubeclaw-proto`) and conformance harnesses
(`kubeclaw-conformance-channel`, `kubeclaw-conformance-capability`) are recorded here. Format: Keep a Changelog. Versions: see
`docs/channel-adapter-guide.md` section 17 (the compatibility policy).

## [Unreleased]

## [0.1.0] - 2026-10-15

First tagged release. One repo-wide tag covers the proto and the harness built from the same commit.

### Added
- Broker credential positions: a catalog entry's `position` can be `{"type":"header","name":N}` (the raw secret in header N, no `Bearer ` prefix; the bare `"header"` stays `Authorization: Bearer`), `{"type":"query","param":P}` (a percent-encoded query parameter; every caller pair that an upstream could read as P is removed first) or `{"type":"json_body","field":F}` (a top-level JSON body field; the caller's members of that name are removed, other members keep their exact text). Dynamic and per-user services accept the same through `kubeclaw-admin service add --auth` and the `service_add` tool as `query:<param>` and `json:<field>`. WebSocket entries accept header, named header and query. A broker older than this change refuses a token descriptor carrying a new position, so ship the broker and coordinator together. Upstream transport errors are logged with the URL removed.
- `kubeclaw/on_turn_post` arguments `{"turn_kind": "inbound" | "scheduled" | "task_result", "outcome": "completed" | "refused" | "failed" | "cancelled"}` (always), plus `text` and `reply` (the final assistant text as sent, present only when `outcome` is `completed`) for a capability whose `hook_config` sets `include_text` on `kubeclaw.on_turn_post`; `include_text` is now allowed on `on_turn_pre` and `on_turn_post` and refused elsewhere with "hook_config include_text is only allowed on kubeclaw.on_turn_pre and kubeclaw.on_turn_post, not {hook}". Schema `hook-on-turn-post-args`; `capability-echo` serves `on_turn_post` and the conformance kit's `--hook` accepts it. Upgrade note: `on_turn_post` was called with `{}` and is now called with `turn_kind` and `outcome`, so a hook server whose `inputSchema` forbids extra properties fails the call (the hook fails open, with a WARN per turn) until the schema allows them. No capability receives `text` or `reply` without the opt-in.
- Operator system prompt: a channel-instance `system_prompt` field (at most 32768 UTF-8 bytes, not blank, no NUL; migration `0050_channel_instance_system_prompt.sql`) and a deployment default `KUBECLAW_DEFAULT_SYSTEM_PROMPT` (blank is unset; over the cap the coordinator refuses to start). Precedence is instance, then default, then none. It is read per turn and sent as the model request's `system` on turns only, never on compaction, and never reaches capabilities, hooks, channels or logs; the admin `GET` and list return it. INSTALL "Operator system prompt".
- `kubeclaw/on_turn_pre` arguments `{"turn_kind": "inbound" | "scheduled" | "task_result", "first_turn": bool, "text"?: string}`; `text` is sent only to a capability whose `hook_config` sets `include_text: true` (allowed on `on_turn_pre` only). Schema `hook-on-turn-pre-args`; capability guide "Retrieval before the model". `fake-llm` answers `SHOW_SYSTEM` with the system it received and `capability-echo` reports the arguments it got.
- Deploy templates for broker egress: `deploy/components/tunnel-egress/` (an opt-in `broker-tunnel-egress` NetworkPolicy component, one clause per Tunnel catalog entry) and `deploy/reference/broker-egress-to-capability-namespace.yaml` (a clause for an in-cluster upstream such as a capability); INSTALL section 8, "Several hosts for one `local` channel" (#149).
- `kubeclaw-admin conversation get <id>` and `GET /admin/conversations/:id` (admin:conversations Read) return one conversation row (#121).
- The broker serves `GET /keys.jwks`, the same key ring as `/keys` as a standard JWK Set (OKP, Ed25519, `use: sig`, `alg: EdDSA`); the capability conformance kit serves it too (#141).
- Blob upload and fetch accept the channel-prefixed header pair `x-kubeclaw-channel-instance` and `x-kubeclaw-channel-credential`, the same as the gRPC `Session` and `POST /v1/channel-token`; the legacy `x-kubeclaw-instance` plus `Authorization: Bearer` pair still works, and a mix of the two is refused (#160).
- The channel manifest schema accepts `presence` in `features` (#159).
- The coordinator log names `reason="anonymous_no_bucket"` when an unlinked sender is refused for want of a `channel_instance` `llm_turn` quota bucket (#151).
- The capability conformance kit is released as a static binary, its sha256 and a container image, next to the channel harness (#141).
- Attachment-hook contract: hooks accept dotted names (`kubeclaw.on_attachment`, ...) beside the `kubeclaw/` spellings, dotted preferred; any tool named `kubeclaw.*` or `kubeclaw/*` is hidden from the model and refused on the gateway `/mcp` (#130).
- Manifest `hook_config` (migration `0048_capability_hook_config.sql`): a per-hook `budget_secs` (1 to 30, default 10) replaces the single 10 s phase budget, so a slow fail-open hook drops only its own result, and an `on_attachment` `mime` filter sends a capability only the attachments it asks for (#122, #123).
- `on_attachment` blocks carry `index` (position in the original list), `sha256`, `size` and `name` when the inbound supplied one; audio needs a transcript from a capability that was actually sent the audio (#124, #125, #132).
- A fail-closed hook may return `_meta["kubeclaw/user_message"]`; the user sees it sanitised and capped as `<capability>: <message>` (#146).
- JSON Schemas for hook arguments and results (`hook-on-attachment-args`, `hook-lifecycle-args`, `hook-result`) and the capability guide section 5n, "Writing an attachment hook" (#131, #145).
- Reference vehicles: `fake-llm` echoes every text block of the message, and `capability-echo` reports attachment `index`/`name`/`mimeType` and has failure and sleep triggers (#147).
- Durable channel delivery with acknowledgement: new wire fields `Features.acks` (field 9) and `Ack.error` (field 3), additive. An adapter that declares `acks` gets every `OutboundEnd` stored (`channel_outbound`, migration `0049_channel_delivery_ack.sql`) and delivered at-least-once, redelivered on attach and resent with backoff until it sends `Ack{turn_id}` (or a terminal `Ack{turn_id, error}`, audited as `channel_delivery_failed`); unacked Ends expire after 7 days. Other adapters keep the in-memory best-effort path. `reference/channel-http` declares `acks` and serves `GET /v1/conversations/{conversation_ref}/inbox`; adapter guide section 3 "Durable delivery" (#155, #171)
- Principal lifecycle hooks: a capability may declare `kubeclaw/on_principal_disabled`, `kubeclaw/on_principal_enabled` and `kubeclaw/on_principal_erased`; the event is written to a durable outbox in the same transaction as the status change or first complete erase and delivered at-least-once, in per-user order, with a `purpose = "lifecycle"` identity token (`sub = kubeclaw-lifecycle`), retried with backoff for 7 days and audited; enabling an erased user is `409 user_erased`; migration `0047_principal_lifecycle.sql`; capability guide section 5m (#99).
- Per-user capability credentials: a capability manifest may declare `user_credentials` (operator `per_user` service templates); on each model-visible `tools/call` the coordinator sends a 120 s broker token in the sensitive header `x-kubeclaw-user-credentials` and the service URLs in `params._meta["kubeclaw/user_services"]`, so the capability acts upstream as the calling user through the broker; the broker audit line gains `turn=<id>`; migration `0046_capability_user_credentials.sql`; capability guide "Per-user credentials" (#118).
- Conformance suite `kubeclaw-conformance-capability` (`conformance/capability`): a raw-HTTP MCP client with its own `/keys` server that checks a capability's initialize, tools/list, tool-call and token-verification behaviour (PASS/FAIL/SKIP, exit 0 iff none FAIL); capability guide section 5l (#109).
- Conformance suite: opt-in `--hook kubeclaw.on_attachment` (or `kubeclaw/on_attachment`; `on_turn_pre` is accepted too) check (C17) that calls the attachment hook with a built-in sample payload and expects a valid, non-error hook result; SKIP without the flag, so existing runs are unchanged (#140).
- Capability `tools/call` carries `params._meta` with `kubeclaw/turn_id`, `kubeclaw/tool_use_id` and `kubeclaw/max_response_bytes`; a successful result may report `_meta["kubeclaw/truncated"] = {"omitted_bytes": N}` and the model sees a truncation line; the 1 MiB abort message now says how to proceed (#95, #116).
- Channel contract `kubeclaw.channel.v1` (`crates/proto/proto/kubeclaw/channel/v1/channel.proto`) and the
  `kubeclaw-proto` crate, with the `schemas` default feature (disable with `default-features = false`)
  and `tonic`/`prost` re-exports.
- Conformance harness `kubeclaw-conformance-channel`: a fake coordinator your adapter dials; prints
  PASS/FAIL/WARN and exits 0 / 1 / 2 (`--scheme` selects the verification scheme).
- Release artifacts: a static x86_64 Linux binary and a container image
  (`ghcr.io/mrmagooey/kubeclaw-conformance-channel:0.1.0`).
- `Presence.turn_id` (field 3), `Features.presence` (field 8) and the Presence semantics: typing true at turn start, refreshed every 5 s, false before the End; opt-in, live-only (#59).
- Capability guide section 5k, "Fronting an unmodified MCP server": the auth-sidecar pattern for upstream MCP servers that need `Authorization` for their own credential, with the reference sidecar `reference/capability-auth-proxy` (#115). It uses one shared upstream account; for per-user upstream credentials see the capability guide "Per-user credentials" (#118).
- `AttachmentRef.name` (field 5), a coordinator-sanitised advisory filename on inbound and tool-produced outbound refs and in `History` (#64), and `inbound_consumed_secret` (field 7) on `OutboundStart` and `OutboundEnd`, telling the adapter to delete its stored copy of a consumed `/secret` message (#67).
- Conversation ownership on `oidc_jwt` channels: the coordinator records the verified creator of a conversation (migration
  `0045_conversation_owner.sql`) and refuses any other user with the refusal code `conversation_not_owned`
  (`this conversation belongs to another user`). Conversations created before migration 0045 stay shared until an operator binds them.
- An `oidc_jwt` adapter must send `conversation_kind` GROUP for rooms: an adapter that sends `conversation_kind` UNSPECIFIED for rooms gets owned conversations.
- `oidc_jwt` CANCEL is honoured: it runs the full verifier (`identity_expired`, `identity_invalid`) and cancels only the verified principal's own turn; anyone else gets `nothing_to_cancel`. `matrix_event` and `signed_webhook` refuse it (`cancel_not_supported`).
- Admin routes `GET /admin/conversations`, `DELETE /admin/conversations/:id`, `PUT /admin/conversations/:id/owner` and
  `POST /admin/users/:username/erase` (principal-level erasure; keeps a disabled tombstone), the grant `admin:conversations`, and the
  `kubeclaw-admin` verbs `conversation ls|rm|set-owner` and `user erase`.
- In multi-session instances replies are routed to the session that sent the Inbound (was: the most recently attached session), so multi-replica adapters work for solicited replies; unsolicited turns still go to the most recently attached session (guide section 7, #54).

### Changed
- **Upgrade notes: system prompt and `on_turn_pre` arguments.** A channel-instance `PUT` is a full replace, so a channel-instance `PUT` without `system_prompt` clears it (read the instance with `channel-instance get` and send it back whole). `on_turn_pre` is now called with arguments instead of `{}`: a hook server whose `inputSchema` forbids extra properties fails the call, and the hook fails open, until the schema allows `turn_kind`, `first_turn` and `text`. No capability receives `text` until its manifest sets `hook_config` `include_text`.
- **Capability conformance suite is now 16 checks (#137).** C10 now tests the `typ` check alone (a validly signed broker-typ and a tunnel-typ token with the correct `aud` must be refused), and new C15 and C16 test the purpose fence (a `purpose = "probe"` or `"lifecycle"` token must be refused on `tools/call`). A capability that passed the earlier suite may now fail C10, C15 or C16. The reference `capability-auth-proxy` and `capability-echo` now refuse probe and lifecycle tokens on `tools/call` (a lifecycle token may still call the three `kubeclaw/on_principal_*` hooks).
- **CLI errors carry the code (#120, #170).** Every `kubeclaw-admin` server error now appends ` (<code>)` to the message, and a `404` is prefixed `not found: `. Erasing, disabling or enabling your own account is `409` with `cannot_erase_self`, `cannot_disable_self` or `cannot_enable_self`.
- **Capability names are validated on `PUT` (#133, #134, #136).** A name must match `^[a-z0-9]+(_[a-z0-9]+)*$` and be at most 61 characters, so a re-`PUT` of a capability with a legacy name (containing `__`, a leading or trailing `_`, or over 61 characters) is now refused. Stored manifests are not re-checked. `user_credentials` names must match `^[a-z0-9][a-z0-9-]{0,62}$`, and a `put` with an `http` endpoint returns a `warnings` entry.
- The coordinator sends `MCP-Protocol-Version` (the version the capability's `initialize` returned, else `2025-06-18`) on every request after `initialize` (#129).
- The broker's proxy body limit is 8 MiB (was 2 MiB). Unauthenticated callers can make the broker buffer up to 8 MiB before authentication. `/verify` keeps its own cap (#127).
- `Inbound.native_identity` on `none` and `adapter_attested` instances is bounded to 256 characters with no control characters, refused as `invalid_native_identity`; an empty value behaves as before (#164).
- **Inbound dedupe key is recorded before the Start is sent (#171, all adapters).** A queued message's `idempotency_key` is now recorded when it is queued, not when it starts, so its replay is answered as a duplicate; a graceful stream half-close waits up to 10 s for in-flight inbound messages to be admitted. Two crash windows are documented, not fixed (adapter guide "Delivery guarantees") (#155, #171)
- **Deploy hardening (#100, #101, #103, #104).** `coordinator-gateway-ingress` now admits the coordinator's 9000 (gRPC) and 9001
  (blob) only from same-namespace pods labelled `kubeclaw.io/workload: "true"` or `kubeclaw.io/coordinator-client: "true"`, not
  from any pod. **Behaviour change:** an unlabelled third-party channel adapter is now refused; give its pod template
  `kubeclaw.io/coordinator-client: "true"` (an adapter in another namespace needs a `namespaceSelector` peer, see
  `docs/INSTALL.md`, "Network exposure and listener TLS"). A new `postgres-ingress` policy admits 5432 only from the
  coordinator and from same-namespace pods labelled `kubeclaw.io/postgres-client: "true"` (operator and seed pods), and the platform Postgres image is pinned by digest. The coordinator, broker and Postgres pods now run with
  `runAsNonRoot`, a read-only root filesystem, no privilege escalation, all capabilities dropped and the `RuntimeDefault`
  seccomp profile. The broker's 8443 port is renamed `https` to `http` (the listener is plain HTTP).
- **MCP client lifecycle (#91, #92, #93).** The coordinator now sends `notifications/initialized` after `initialize` on every operation (list,
  call, hook, probe, task-ended) and a best-effort session `DELETE` at the end. An HTTP refusal of the notification is logged and the
  operation continues; a transport failure fails it. Plain-JSON answers are matched by JSON-RPC id (a mismatch is refused).
- **`tools/list` pagination (#94).** The coordinator follows `nextCursor` (at most 20 pages, 4 s after the first page, 1000 tools per
  capability). A tool without a `name` is skipped with a warning. A tool whose `<capability>__<tool>` name is not `^[a-zA-Z0-9_-]{1,64}$`,
  or a duplicate name, is hidden from the turn and gateway `/mcp` tool listings.
- **Argument validation (#102).** Model-produced arguments are validated against the tool's `inputSchema` before dispatch; a violation
  is a retryable tool error. `format` is annotation-only; built-in tools and `/mcp` calls are not checked; a schema that does not
  compile is not enforced.
- **Capability author docs (#93, #96-#99, #101, #105, #107, #108, #111-#114, #117).** New `docs/capability-server-guide.md`; the identity token claims table now has a pinned test
  vector. The reference `capability-echo` is a strict MCP server that paginates 3 tools per page; `capability-summarise` and
  `capability-external` answer `notifications/*` with 202 and an empty body.
