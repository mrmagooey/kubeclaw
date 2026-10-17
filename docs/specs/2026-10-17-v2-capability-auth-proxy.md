# v2 capability auth sidecar (forgejo #115)

Status: approved (auto-develop; coherence review round 2 = coherent). Branch `feat/capability-auth-proxy` off `v2` @ `d94abce4`.

## 1. Problem and decision

The coordinator sends every capability request with `Authorization: Bearer <KubeClaw identity JWT>`
(`crates/coordinator/src/capability/mcp.rs`), plus `x-kubeclaw-delegation` on `tools/call`. Unmodified upstream MCP
servers (GitHub, GitLab, Grafana, ...) read their OWN credential from `Authorization`, so they cannot be registered
directly (#115). The maintainer's decision: resolve #115 with an **auth sidecar** pattern, documented and proven by a
reference vehicle. **No core change.** Per-user upstream identity is out of scope (#118).

`reference/` components are test vehicles that exercise core interfaces, not products.

## 2. Deliverables

1. Crate `reference/capability-auth-proxy` (workspace member, `publish = false`) with two bins:
   - `capability-auth-proxy` — the sidecar (section 3).
   - `fake-upstream-mcp` — a TEST FIXTURE standing in for an unmodified upstream (section 4). Its module doc says so.
2. e2e image `capability-auth-proxy:e2e` holding BOTH binaries (stage in `e2e/images.Dockerfile`, `-p capability-auth-proxy`
   in the builder, both bins in the copy loop, entry in `e2e/build-images.sh`). Distroless, no shell: each container sets
   its own `command:`.
3. e2e manifest `e2e/manifests/capability-auth-proxy.yaml` (NOT in the kustomization; applied by the test) and e2e test
   `e2e/tests/capability_auth_proxy.rs` (section 6).
4. `docs/capability-author-guide.md` new section `## 5k. Fronting an unmodified MCP server` (section 7), a CHANGELOG
   `[0.1.0]` entry citing #115, and a docs-check test asserting the heading/anchor and its links.

## 3. The sidecar (`capability-auth-proxy`)

Config (env):

| Var | Required | Default | Meaning |
|---|---|---|---|
| `KUBECLAW_BROKER_URL` | yes | – | broker base; keys at `<url>/keys` |
| `KUBECLAW_CAPABILITY_NAME` | yes | – | the expected `aud` (the registered capability name) |
| `UPSTREAM_URL` | no | `http://127.0.0.1:9090/mcp` | where `/mcp` is forwarded |
| `UPSTREAM_TOKEN_FILE` | yes | – | file holding the upstream bearer |
| `PROXY_TIMEOUT_SECS` | no | `30` | connect timeout and maximum idle gap between response chunks (a stalled upstream fails the call; a long, steadily streaming response is not cut) |
| `KUBECLAW_HTTP_BIND` | no | `0.0.0.0:8080` | listen address |

Behaviour:

- **Startup.** Binds immediately; fetches `/keys` in a background retry loop (1 s backoff, capped 10 s) until it
  succeeds. Never exits because the broker or the token file is unavailable.
- **`GET /healthz`.** No token, never forwarded. `200 ok` once keys are loaded, `503` before. Readiness probe uses it.
- **`/mcp` (POST, GET, DELETE).** In order:
  1. Bearer missing or invalid → `401`, nothing forwarded. Verification exactly as guide §5b: `VerifyingKeyRing::verify_identity`
     with `aud = KUBECLAW_CAPABILITY_NAME`, not expired; on failure refresh keys once and retry once (same shape as
     `reference/capability-external` `verify_with_refresh`). Keys not yet loaded → `401` (no forward). Probe tokens
     (minted by the coordinator's health prober, same `aud`) are ordinary valid identity tokens and pass.
  2. Read `UPSTREAM_TOKEN_FILE` (every request — rotation needs no restart); trim surrounding whitespace. Missing,
     unreadable or empty → `503` with a short plain-text body, nothing forwarded. Never forwards without a bearer.
  3. Forward to `UPSTREAM_URL` with the same method. **Inbound header allowlist:** `Accept`, `Content-Type`,
     `Mcp-Session-Id`, `MCP-Protocol-Version`, `Last-Event-ID`; plus `Authorization: Bearer <upstream token>`.
     Everything else is dropped (all `x-kubeclaw-*`, the original `Authorization`, `Host`, hop-by-hop, `Origin`, ...).
     Request body: read with a 4 MiB cap (`413` above it), forwarded as-is.
  4. Response: status, `Content-Type`, `Mcp-Session-Id` (the response allowlist), body **streamed** without buffering
     (SSE works; a `202` with empty body and a DELETE answer pass through unchanged).
  5. Upstream connect error or timeout → `502`. Redirects are never followed (`redirect::Policy::none()`); a 3xx is
     returned to the caller as-is.
- Never logs either token.
- Out of scope: forwarding user claims, multiple upstreams, OAuth, TLS termination.

## 4. The fixture (`fake-upstream-mcp`)

KubeClaw-agnostic MCP streamable-HTTP server on `127.0.0.1:9090` (env `FAKE_UPSTREAM_BIND`), path `/mcp`.

- Requires `Authorization: Bearer <token>` where token = trimmed contents of `FAKE_UPSTREAM_TOKEN_FILE`; anything else →
  `401` (this is the negative control: a KubeClaw JWT is rejected).
- `initialize` → result + a new `Mcp-Session-Id`; `notifications/*` → `202` empty; `tools/list` → one tool `whoami`
  (valid name, `inputSchema` `{"type":"object"}`); `tools/call whoami` → one text block
  `upstream_auth=<Bearer value seen> kubeclaw_headers=<none|comma list of x-kubeclaw-* names seen> requests=<n>`;
  DELETE `/mcp` with a session → `200`, unknown session → `404`.
- Response mode: SSE (`text/event-stream`, one `data:` event echoing the request id) when the request's `Accept`
  includes `text/event-stream` and the request is a `tools/call`; JSON otherwise. (Both modes are exercised through
  the proxy.)
- `requests` counts every request that reached the fixture, authorised or not.

## 5. Pod and wiring (e2e)

- Namespace `kubeclaw-e2e-proxy`, labelled `kubeclaw.io/capability-namespace=true`; created and deleted by the test.
- One Deployment, two containers from `capability-auth-proxy:e2e` (`imagePullPolicy: Never`), each with its own
  `command:`. Pod label `kubeclaw.io/role: capability`, NOT `kubeclaw.io/workload`. `automountServiceAccountToken: false`;
  no projected token (the proxy only verifies).
- Secret `upstream-token` (created by the test) mounted read-only into both containers. (In a real deployment the
  upstream server reads its credential from wherever it normally does; the proxy needs its own copy.)
- Service `capability-auth-proxy` → port 8080 (proxy) only. The fixture binds 127.0.0.1 and is not exposed.
- `deploy/reference/capability-namespace-networkpolicy.yaml` rendered with `KUBECLAW_NS` = the e2e namespace and
  `CAPABILITY_PORT=8080`, applied in the namespace.
- Readiness: `httpGet /healthz :8080` on the proxy; tcp on the fixture is not needed (localhost).
- Registered capability: name `authproxy`, endpoint
  `http://capability-auth-proxy.kubeclaw-e2e-proxy.svc.cluster.local:8080/mcp`, placeholder digest-pinned image
  (provenance only), `credentials: []`, `hooks: []`, no `workload`, no `uses`. If the manifest validator refuses this
  shape, follow the `capability-external` precedent and record the ruling.

## 6. Tests

**Unit** (in the crate):
- header allowlist (inbound + response): kept, dropped, replaced Authorization, case-insensitivity.
- verification: good, wrong `aud`, expired, foreign key, malformed/empty, probe token, unknown-kid refresh once (wiremock
  `/keys`), keys-not-loaded.
- credential read: trims newline, missing → error, empty/whitespace → error, changed between reads.
- fixture: bearer check, `whoami` text format, counter.

**Integration** (`reference/capability-auth-proxy/tests/`, in-process proxy + fixture on ephemeral ports, real
`KeyRing`-signed tokens, wiremock `/keys`):
- initialize → notifications/initialized (202) → tools/list → tools/call whoami in JSON and SSE; `whoami` shows the
  upstream token and `kubeclaw_headers=none` even when the caller sent `x-kubeclaw-delegation` and another `x-kubeclaw-*`.
- `Mcp-Session-Id` round-trips; DELETE of the session passes through (the coordinator's end-of-turn session guard).
- bad / missing / wrong-aud token → 401 and the fixture counter is unchanged.
- missing and empty credential file → 503, counter unchanged; rewriting the file between two requests → the second
  request uses the new token (rotation).
- upstream down → 502; body over 4 MiB → 413.
- negative control: the fixture alone rejects the KubeClaw JWT with 401.
- `/healthz` 503 before keys, 200 after.

**e2e** (`e2e/tests/capability_auth_proxy.rs`; calls `ensure_control_plane()` like every e2e test; serial):
- real turn: `CALL_TOOL:authproxy__whoami:{}` through a local channel-http adapter (pattern: `workload_identity.rs`
  `drive_turn`) → reply contains `upstream_auth=Bearer <secret value>` and `kubeclaw_headers=none`.
- the coordinator's health prober reports `authproxy` healthy (admin health surface used by `capability_health.rs`).
- a POST to the proxy Service through a port-forward with no token and with a forged token → 401, and the `whoami`
  counter (read via an authorised call) shows those requests never reached the fixture. Comment: the port-forward
  bypasses NetworkPolicy; this proves the proxy's check, not the policy.
- Credential rotation is **not** e2e: kubelet's Secret volume sync takes ~60 s; unit + integration cover it. The test
  file's module doc says so.

## 7. Guide §5k content

- Why: the coordinator's identity token occupies `Authorization`; unmodified servers need it for their own credential.
- The pattern (diagram), what the sidecar must do (verify per §5b, fail closed, inject the credential, header allowlist,
  stream, `/healthz`), and that the health prober's calls go through it too.
- Network: the Service targets the sidecar port only; the upstream binds localhost. The operator opens the upstream's
  own egress in the reference policy's "chart adds its OWN egress" slot. The reference e2e's upstream is a localhost
  stand-in with no backend, so it does not exercise that egress rule.
- **Shared-credential warning:** every KubeClaw user acts as the one upstream account; the upstream cannot tell users
  apart; do not front a per-user service this way where that leaks data across users. Per-user credentials: #118.
- Pointer to `reference/capability-auth-proxy` (the sidecar) and a note that `fake-upstream-mcp` is a test fixture.

## 8. Done when

Workspace gate and e2e gate green (each run reviewed), merged to `v2`, pushed to forgejo, #115 closed with a comment
linking the guide section and #118.
