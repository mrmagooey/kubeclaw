# Changelog

All notable changes to the KubeClaw channel contract (`kubeclaw-proto`) and conformance harness
(`kubeclaw-conformance-channel`) are recorded here. Format: Keep a Changelog. Versions: see
`docs/channel-adapter-guide.md` section 17 (the compatibility policy).

## [Unreleased]

## [0.1.0] - 2026-10-15

First tagged release. One repo-wide tag covers the proto and the harness built from the same commit.

### Added
- Channel contract `kubeclaw.channel.v1` (`crates/proto/proto/kubeclaw/channel/v1/channel.proto`) and the
  `kubeclaw-proto` crate, with the `schemas` default feature (disable with `default-features = false`)
  and `tonic`/`prost` re-exports.
- Conformance harness `kubeclaw-conformance-channel`: a fake coordinator your adapter dials; prints
  PASS/FAIL/WARN and exits 0 / 1 / 2 (`--scheme` selects the verification scheme).
- Release artifacts: a static x86_64 Linux binary and a container image
  (`ghcr.io/mrmagooey/kubeclaw-conformance-channel:0.1.0`).
- `Presence.turn_id` (field 3), `Features.presence` (field 8) and the Presence semantics: typing true at turn start, refreshed every 5 s, false before the End; opt-in, live-only (#59).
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
- **Deploy hardening (#100, #101, #103, #104).** `coordinator-gateway-ingress` now admits the coordinator's 9000 (gRPC) and 9001
  (blob) only from same-namespace pods labelled `kubeclaw.io/workload: "true"` or `kubeclaw.io/coordinator-client: "true"`, not
  from any pod. **Behaviour change:** an unlabelled third-party channel adapter is now refused; give its pod template
  `kubeclaw.io/coordinator-client: "true"` (an adapter in another namespace needs a `namespaceSelector` peer, see
  `docs/INSTALL.md`, "Network exposure and listener TLS"). A new `postgres-ingress` policy admits 5432 only from the
  coordinator and from same-namespace pods labelled `kubeclaw.io/postgres-client: "true"` (operator and seed pods), and the platform Postgres image is pinned by digest. The coordinator, broker and Postgres pods now run with
  `runAsNonRoot`, a read-only root filesystem, no privilege escalation, all capabilities dropped and the `RuntimeDefault`
  seccomp profile. The broker's 8443 port is renamed `https` to `http` (the listener is plain HTTP).
