# Third-party MCP servers through the broker (`upstream`)

**Date:** 2026-11-09. **Base:** `v2` after the approval-ceiling merge. **Scenarios:** `docs/scenarios.md` #10 (an admin
registers a new MCP server) and #6 (sending an email). **Design log:** decisions D1-D14 and revisions R1-R8 below.

## 1. Problem

A capability is an MCP server the coordinator dials directly at `manifest.endpoint`
(`crates/coordinator/src/capability/mcp.rs`), sending `Authorization: Bearer <KubeClaw identity token>` (audience = the
capability name) on every request, plus `x-kubeclaw-delegation` / `x-kubeclaw-user-credentials` headers and `kubeclaw/*`
`_meta` keys when they apply. A third-party MCP server that needs its own static API key therefore cannot be registered
without a sidecar pod that swaps the bearer (`reference/capability-auth-proxy`), and registering any non-cluster endpoint
sends the KubeClaw identity token and identity claims to that host. Admin PUT checks only the endpoint scheme unless a
`workload` is declared (`admin/validation.rs` `endpoint_errors`).

## 2. Decisions

| # | Decision |
|---|---|
| D1 | New optional manifest object `upstream: {"credential": "<catalog entry id>"}`, `additionalProperties: false` |
| D2 | For a capability with `upstream`, every MCP request goes to `<broker base>/<entry id><path and query of endpoint>` with a broker token minted for the entry in `kubeclaw_proto::TOKEN_HEADER` (the `llm/upstream.rs` `UpstreamClient` pattern); the broker strips the caller's `Authorization` and stamps the entry's `credential_ref`; the key never reaches the coordinator |
| D3 | `endpoint` stays a full URL; with `upstream` its scheme, host and port must equal the entry's (port defaulting by scheme) and it must carry no userinfo or fragment |
| D4 | The entry must be a catalog `Host` entry, with or without `credential_ref` (a passthrough entry stamps nothing: the server sees no credential, and the broker does not verify the token); `range`, `tunnel`, `verify`, `public` and `tcp` entries are refused |
| D5 | An upstream capability receives nothing KubeClaw-minted: no identity bearer, no `x-kubeclaw-*` header, no `kubeclaw/*` key in request `_meta` |
| D6 | `upstream` is refused together with a non-empty `hooks`, `user_credentials`, `credentials`, `uses`, or a present `identity_claims` or `workload` |
| D7 | `approval_tools`, `parallel_tools` and per-tool grants apply unchanged |
| D8 | When neither `workload` nor `upstream` is present, PUT warns if the endpoint host is not a cluster-local service name (`<svc>.<ns>.svc.cluster.local`, `<svc>.<ns>.svc`, `<svc>.<ns>`, or one DNS label) or is an IP literal. Warning, not refusal (existing deployments) |
| D9 | Every MCP caller resolves the same transport from the manifest: turn listing, turn tool calls, the workload gateway `/mcp`, and the health prober |
| D10 | Call timeout, listing budget and response caps are unchanged |
| D11 | Per-user upstream keys (#118) are not built (follow-up) |
| D12 | SMTP AUTH from tools is not built: mail goes through HTTP mail APIs on catalog `Host` entries (already credentialed); an `smtp` entry kind is a tracked follow-up |
| D13 | Broker egress to the remote host is the operator's broker egress policy, as for every Host entry |
| D14 | GET/PUT responses echo `upstream` like any other manifest field |
| R1 | Initialize, tools/call (JSON and SSE responses) and the session DELETE all work through the broker hop, `Mcp-Session-Id` round-tripping |
| R2 | `admin:capabilities` PUT rights let an admin bind any `Host` entry's credential to a capability (the same trust as `credentials` today); documented; a per-entry allow flag is a follow-up |
| R4 | For an upstream capability the coordinator sends no task-ended notify and ignores every `kubeclaw/*` key in a result's `_meta` (no task start, no notice); background tasks and joins do not apply |
| R5 | A broker refusal (e.g. a catalog entry removed after registration; stored manifests are not re-validated) is the ordinary capability failure, its message naming the entry |
| R8 | The broker base is the one the gateway's `UpstreamClient` uses (derived from the required `KUBECLAW_BROKER_ANTHROPIC_BASE_URL`); no new setting |

## 3. Manifest and storage

- `crates/proto/schemas/manifest-capability.schema.json`: `"upstream": {"type": "object", "additionalProperties": false,
  "required": ["credential"], "properties": {"credential": {"type": "string", "minLength": 1, "maxLength": 63}}}`.
- Migration `0066_capability_upstream.sql`: `ALTER TABLE capability_manifest ADD COLUMN upstream JSONB NULL;`.
- `CapabilityManifest` and `CapabilityRow` (store crate) carry `upstream: Option<Upstream { credential: String }>`;
  absent column value reads as `None`; GET/PUT echo it.

## 4. Admin PUT validation (`validate_capability_manifest`)

With `upstream` present, in this order, each a 400 with `error: "invalid_manifest"` and a message naming the problem:
1. `upstream.credential` is not a catalog entry id: `upstream credential <id> is not in the broker catalog`.
2. The entry is not a `Host` entry: `upstream credential <id> is a <kind> entry; upstream needs a host entry`.
3. The endpoint's scheme, host or port differs from the entry's: `endpoint <scheme>://<host>:<port> does not match upstream
   credential <id> (<scheme>://<host>:<port>)`.
4. The endpoint has userinfo: `endpoint must not contain userinfo`.
5. A refused companion field (D6): `upstream cannot be combined with <field>` (first offending field in the order hooks,
   user_credentials, credentials, uses, identity_claims, workload).
Warnings: the existing plain-http warning applies when the entry's scheme is http. Without `upstream` and without
`workload`, the D8 warning: `endpoint host <host> is not a cluster service name: the KubeClaw identity token for this
capability is sent to it; register a third-party server with upstream`.

## 5. Coordinator transport

- A resolver turns a `CapabilityRow` into `Direct { url: endpoint }` (identity bearer, today's behaviour, byte for byte) or
  `Broker { url: "<broker base>/<entry id><endpoint path, default '/'><?query>", entry: <id> }`.
- `HttpMcpClient` sends, for `Broker`: the minted broker token in `TOKEN_HEADER` (token for `[CredentialId(entry)]`,
  workload `coordinator`, a TTL covering the call timeout), no `Authorization`, no `x-kubeclaw-delegation`, no
  `x-kubeclaw-user-credentials`, and request `_meta` without `kubeclaw/*` keys (other `_meta` untouched). The token is
  minted per request, never cached across turns.
- Result handling for `Broker`: `kubeclaw/*` keys in the result `_meta` are ignored (R4); no `notify_task_ended`.
- Callers: turn listing (`turn/tools.rs`), turn calls (`turn/mod.rs`), workload gateway `/mcp`, the health prober. Hooks
  cannot target an upstream capability (D6).
- Errors: broker or upstream HTTP errors are the existing capability failure path (typed failure as today); the message
  names the entry for broker refusals and never contains a secret.

## 6. Documentation

- `docs/capability-author-guide.md`: a section "Registering a third-party MCP server (`upstream`)": the catalog Host entry
  (operator, with `credential_ref` and `position`), the manifest, what is sent and not sent, the refused companions, R2's
  trust statement, R4's consequences, the sidecar remaining the route for per-user keys, and the D8 warning.
- `docs/ADMIN-API.md`: field row, the seven refusals, the warning.
- `docs/INSTALL.md`: broker egress for remote MCP hosts.
- Email: in the place the docs describe sending mail (tool-author-guide tcp section / capability guide), state that mail
  goes through an HTTP mail API on a Host entry and SMTP AUTH injection is not provided.
- `CHANGELOG.md` `[0.1.0]`; `docs/PROJECT-STATE.md` (built; accepted limits: warning not refusal for non-cluster endpoints,
  admin PUT implies use of any Host credential, no tasks/notices from upstream capabilities; follow-ups: per-user upstream
  keys, OAuth, `smtp` entry kind, per-entry allow flag); code-map row.

## 7. Tests

- **Unit:** schema accepts/refuses `upstream` shapes; PUT validation matrix (unknown id, each non-Host kind, scheme/host/port
  mismatch incl. default ports, userinfo, each companion field, a passthrough Host accepted, the plain-http warning); D8
  warning cases (`a.b.svc.cluster.local`, `a.b.svc`, `a.b`, `echo` no warning; `mcp.example.com`, `10.0.0.5`, `[::1]` warn;
  no warning with `workload` or `upstream`); resolver URL join (path, root, query); header and `_meta` suppression for Broker
  and unchanged Direct requests.
- **Integration:** a stub broker HTTP server: a turn lists and calls an upstream capability; the stub sees the token header
  for the entry, no `Authorization`, no `x-kubeclaw-*`, no `kubeclaw/*` `_meta`; an SSE `tools/call` response and the
  session DELETE pass with `Mcp-Session-Id` echoed; the prober probes the same URL; a result carrying `kubeclaw/task`
  starts no task; a 403 from the stub is a capability failure naming the entry; admin PUT round-trips `upstream` and refuses
  each invalid case against a test catalog.
- **e2e:** vehicle `fake-upstream-mcp` (from `reference/capability-auth-proxy`) as its own Deployment + Service in the e2e
  namespace, bound `0.0.0.0`, requiring a static bearer from a Secret; a catalog Host entry `mcp-static` with that
  Secret as `credential_ref`. Register a capability with `upstream: {credential: "mcp-static"}`: a turn calls its tool and
  the reply carries the tool output. The same server registered WITHOUT `upstream` is refused by the server (the KubeClaw
  token is not its key) : it answers 401 to every probe and listing, so the capability shows health healthy with last_error http_401 (a 4xx answer counts as reachable) and its tools are never listed to the model. A PUT with a non-cluster endpoint returns the D8 warning.
