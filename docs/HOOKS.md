# Hooks

A hook is a `kind: 'hook'` capability — an admin-registered container that channel pods
call over HTTP at specific points in the tool-call lifecycle, so it can **allow**, **deny**,
or **mutate** the call.

**Register hooks via the admin shell's `install_capability`, or via the Helm
`capabilities:` values block — both go through the same path.** There is no separate
Helm-rendered pod: capability pods (hook or otherwise) are created dynamically by the
orchestrator against the live K8s API, never by a Helm template. `install_capability`
sends its spec over Redis IPC; a `capabilities:` values entry reaches the same
`installCapability()` (`src/capabilities/registry.ts`) via a one-shot startup ingest of
the `CAPABILITIES_VALUES` env var (`src/index.ts`) that the orchestrator Deployment
template sets from `.Values.capabilities` (`helm/kubeclaw/templates/orchestrator.yaml`).
Either way the spec is validated, persisted, reconciled (a Deployment + Service applied
directly to the cluster), health-probed, and broadcast to channels for discovery. The
channel pod then talks to the hook container directly — the orchestrator does not relay
hook traffic.

Design background: `docs/superpowers/specs/2026-08-26-hook-capability-kind-design.md`.

**Split note:** the hook *registration* side stays in `kubeclaw-core` —
`src/capabilities/types.ts` (`HookCapabilitySpec`) and
`src/capabilities/registry.ts` (`specToDiscoveryEntry`, where defaults are
applied). The hook *dispatch* side (wire contract, HTTP client, dispatcher,
and the tool-call-loop call site) left with the channel host and now lives
in `kubeclaw-channel-template`. Every `src/hooks/*` and `src/runtime/*` path
referenced below is in that template repo, not in `kubeclaw-core` — this
document predates the split and hasn't been re-pathed per-reference.

## The two hook points

| Point | Fires | Can do |
| --- | --- | --- |
| `tool.pre` | Before a tool call executes | `allow`, `deny`, `mutate` (rewrite `arguments`) |
| `tool.post` | After a tool call executes | `allow`, `mutate` (rewrite `result`) |

`deny` is only valid at `tool.pre`. By the time `tool.post` fires the tool has already run
with real side effects, so a "deny" that only changes the string shown to the LLM would
falsely imply the call was undone. A post-hook that wants to blank or redact a result uses
`mutate` with a replacement string instead. Sending `deny` at `tool.post` is treated as a
malformed response and resolved through the hook's `failurePolicy`.

At `tool.post`, the `tool.arguments` in the request are the **executed** arguments — i.e.
post-`tool.pre`-mutation, not whatever the LLM originally emitted.

## Registering a hook

### Via the admin shell

```json
{
  "spec": {
    "kind": "hook",
    "name": "tool-guard",
    "image": "example/tool-guard:1",
    "hookPoints": ["tool.pre", "tool.post"],
    "failurePolicy": "fail"
  }
}
```

Call `install_capability` with that spec. The result message for any `kind: 'hook'`
install carries a fixed notice (`src/admin-shell.ts`):

> Note: tool calls made inside a running agent job are not individually hooked. The
> execute_agent dispatch itself is hooked, so a hook can deny or mutate the whole job and
> inspect its task prompt.

See [Limitations](#limitations-v1) below for what that means.

### Via Helm values

```yaml
capabilities:
  tool-guard:
    kind: hook
    image: example/tool-guard:1
    hookPoints: [tool.pre, tool.post]
    order: 0
    failurePolicy: fail      # 'ignore' for audit/logging hooks
    timeoutMs: 3000
    # tools: [search_web]    # omit = all tools that execute outside the channel pod
```

See the commented example above the `capabilities:` block in `helm/kubeclaw/values.yaml`.
`helm upgrade`/`helm install` sets this map as the `CAPABILITIES_VALUES` env var on the
orchestrator Deployment (`helm/kubeclaw/templates/orchestrator.yaml`, converting the
`capabilities:` map to a JSON array and injecting each key as the spec's `name`); the
orchestrator ingests it once at startup (`src/index.ts`) and calls the same
`installCapability()` the admin shell path calls. The spec is validated, persisted,
applied to the cluster (Deployment + Service), health-probed, and broadcast to channels —
identically to registering it through the admin shell. There is no separate
Helm-rendered pod to worry about being unregistered: `helm template` shows only the
`CAPABILITIES_VALUES` env var, not a rendered Deployment/Service for the capability
itself, because the orchestrator — not Helm — creates that pod.

One practical difference from the admin shell path: `CAPABILITIES_VALUES` is only
ingested once, at orchestrator startup (`src/index.ts`) — there is no watch or live
reload. A `helm upgrade` that changes a `capabilities:` entry changes the env var's value
in the Deployment's pod template, which Kubernetes rolls out as a fresh orchestrator pod
automatically, so the new spec does take effect without any extra manual step — but only
because the pod restarts, not because the running orchestrator noticed the change.
Removing an entry from `capabilities:` and running `helm upgrade` does **not** call
`removeCapability` for it — the startup ingest only installs/updates what is present in
the env var, it never diffs against what was previously registered. Use the admin shell's
`remove_capability` to actually deregister a capability.

## Spec fields and defaults

`HookCapabilitySpec` extends the common `CapabilityBase` (`name`, `image`, `channels`,
`resources`, etc. — see `src/capabilities/types.ts`) with:

| Field | Type | Default | Notes |
| --- | --- | --- | --- |
| `hookPoints` | `HookPoint[]` | — (required) | `'tool.pre' \| 'tool.post'`. Must name at least one to ever fire. |
| `order` | `number` | `0` | Ascending dispatch order within a point; ties broken by capability name. |
| `failurePolicy` | `'fail' \| 'ignore'` | `'fail'` | See [Failure policy](#failure-policy). |
| `timeoutMs` | `number` | `3000` | Per-call timeout. Clamped to a hard cap of `10000` — a larger value is silently reduced, not rejected. |
| `tools` | `string[]` | unset | Exact tool names. See [Scope rule](#scope-rule-which-tools-get-hooked). |
| `port` | `number` | `8080` | Container port. |
| `path` | `string` | `/hook` | POST path on the hook container. |

`installCapability` (`src/capabilities/registry.ts`) validates hook specs before
persisting: `hookPoints` must be present, an array, non-empty, and contain only known
points; `tools`, if present, must be non-empty (omit it instead to mean "default scope").
A spec that fails either check is rejected with an error naming the capability and the
problem, and nothing is persisted, deployed, or broadcast. `timeoutMs` is the one field
this guard does not police — `specToDiscoveryEntry` **clamps** an out-of-range value to
the `10000` cap rather than rejecting it, per the design's chosen behaviour.

## Wire contract

Request — `POST {endpoint}{path}`:

```jsonc
{
  "version": 1,
  "point": "tool.pre",           // or "tool.post"
  "group": "<groupFolder>",
  "channel": "<channel name>",
  "tool": { "name": "search_web", "arguments": { "q": "..." } },
  "result": "..."                // tool.post only
}
```

Response — validated by `parseHookResponse` in `src/hooks/types.ts`:

| Point | Valid responses |
| --- | --- |
| `tool.pre` | `{"decision":"allow"}` · `{"decision":"deny","reason":"..."}` · `{"decision":"mutate","arguments":{...}}` |
| `tool.post` | `{"decision":"allow"}` · `{"decision":"mutate","result":"..."}` |

Anything else — an unknown `decision`, `deny` at `tool.post`, `mutate` at `tool.pre`
without an `arguments` object, `mutate` at `tool.post` without a string `result`, or a
non-2xx / non-JSON HTTP response — is a **malformed response** and resolved through the
hook's `failurePolicy` exactly like a timeout.

## Scope rule: which tools get hooked

Two filters apply, both must pass:

1. **`channels[]`** (from `CapabilityBase`) — the same ACL every other capability kind
   uses. Empty/unset means all channels.
2. **`tools[]`** — when present, exact names only. When **omitted**, the default scope is
   every tool name that executes *outside* the channel pod: everything not in the
   union of static built-in tools and this runner's registered local tools, **plus
   `execute_agent`** (re-included by name — it's a static branch, but its effect is
   external execution). `approve_tool_credential` is **never hookable**, even if named
   explicitly in `tools[]` — its arguments carry a one-time credential-approval token and
   a leak to a third-party container is unrecoverable.

In-process tools (`schedule_task`, `propose_skill`, `list_credentials`, `update_profile`,
`read_user_profile`, `set_reminder`, `find_tools`, `deploy_mcp_server`, …) are excluded by
default and only fire a hook if an admin names them explicitly in `tools[]` — several
carry PII or credential metadata that shouldn't reach a third-party container by accident.

This is implemented as a rule (`isHookableTool` in `src/hooks/types.ts`), not a maintained
allowlist, so a future static/local tool is excluded by default automatically.

## Failure policy

Per-hook `failurePolicy`, default `'fail'`, mirroring Kubernetes'
`ValidatingWebhookConfiguration` semantics. A timeout, an unreachable pod, a non-2xx
response, or a malformed/invalid decision all count as a failure:

- `'fail'` at `tool.pre` → the tool call is denied.
- `'fail'` at `tool.post` → the result the LLM sees is replaced with an error string
  (`Tool result withheld: ...`).
- `'ignore'` → the hook is skipped for this call and the chain continues to the next hook.

The default is fail-**closed** deliberately: a security or redaction hook that silently
no-ops while its container is down would leak exactly what it was registered to prevent.
Set `failurePolicy: ignore` explicitly for audit/logging-only hooks where availability
should never block a tool call.

**This is distinct from what happens if hooks cannot be enumerated at all** (a corrupt
capability row, a DB error reading the local mirror). That failure mode is indistinguishable
from "no hooks registered," so the dispatcher fails **open**: it logs at `error`, records a
`kubeclaw_channel_hook_calls_total{hook="<enumeration>",decision="error"}` metric, and lets
the tool call proceed as if zero hooks existed. Denying every tool call for every operator
who never registered a hook, the moment the registry hiccups, would be worse than this
narrow bypass. An individual *registered* hook that fails at call time still fails closed
through its own `failurePolicy` as above — enumeration failure and per-hook failure are not
the same thing.

## Timeouts and the chain budget

- Per-hook `timeoutMs`: default `3000`, hard cap `10000`.
- Chain budget: **10000ms per hook point per tool call** — `tool.pre` and `tool.post` each
  get their own independent budget (`HOOK_CHAIN_BUDGET_MS` in `src/hooks/types.ts`). Once
  the budget for a point is spent partway through a chain, the remaining hooks at that
  point are not called — they resolve immediately via their own `failurePolicy` (`fail`
  denies/errors, `ignore` skips).

## Ordering

Hooks at a point are sorted ascending by `order` (default `0`), ties broken by capability
name (`getHookEntries` in `src/capabilities/client.ts`). Mutations chain: each hook in the
sequence sees the previous hook's output, not the original request. The first `deny` at
`tool.pre` short-circuits the rest of the chain.

## Observability

- Metric: `kubeclaw_channel_hook_calls_total{hook, point, decision}` — a counter,
  `decision` is one of `allow` / `deny` / `mutate` / `error`. The synthetic hook name
  `<enumeration>` marks the fail-open path above rather than any real registered hook.
- Every `deny` is logged at `info` with its reason — denials are security-relevant events
  and must be visible without a debug flag.
- Enumeration failures log at `error`.
- A failing hook under `failurePolicy: ignore` logs at `warn`.

## Adding a new hook point

v1 ships `tool.pre` / `tool.post` only. To add one:

1. Add the new point to the `HOOK_POINTS` array in `src/capabilities/types.ts` — `HookPoint`
   is derived from it, so this is the only place to edit.
2. Add a payload/response shape for it in `src/hooks/types.ts` (extend `HookRequest`/
   `HookResponse` or branch `parseHookResponse` if the new point has different valid
   decisions — e.g. a point with no `deny` concept, the way `tool.post` has none).
3. Add a new exported dispatch function in `src/hooks/dispatcher.ts`, analogous to
   `dispatchPreToolHooks`/`dispatchPostToolHooks`. Those two are **not** generic over
   `HookPoint` — each hardcodes its point as a literal (`applicable(a, 'tool.pre')`,
   `point: 'tool.pre'` in the request) and is typed to tool-call-shaped `PreArgs`/`PostArgs`.
   The point-agnostic part — scope filtering, ordering, the chain budget, failure-policy
   resolution — already lives in the private `applicable()` helper in that file, which the
   new function reuses; only the request-shape and decision-handling wrapper around it is new.
4. Add exactly one call site where that action already happens, calling the new dispatch
   function (mirroring the `dispatchPreToolHooks`/`dispatchPostToolHooks` call sites around
   the tool-call loop in `src/runtime/direct-llm-runner.ts`).

`src/hooks/client.ts` needs no change — `callHook` is already generic over `HookPoint` (it
just POSTs a `HookRequest` and validates the response via `parseHookResponse(req.point, ...)`).
No capability-pipeline changes are needed either — `specToDiscoveryEntry` and
`getHookEntries` already carry `hookPoints: HookPoint[]` and filter generically.

## Limitations (v1)

- **Tool calls made inside a running agent job are not individually hooked.** Agent jobs
  (spawned via `execute_agent`) run their own tool dispatch loop in
  `container/agent-runner/src/tool-server.ts`, a separate path the channel-pod hook
  dispatcher never sees. The `execute_agent` dispatch itself *is* hooked (it's a static
  tool re-included via the `execute_agent` exception in the scope rule above), so a hook
  can still deny or mutate the whole agent job and inspect its task prompt — it just can't
  see or intervene on the individual tool calls the job makes internally. Installing a
  `kind: 'hook'` capability surfaces this as an explicit notice in the install result.
- **Only `tool.pre` and `tool.post` ship.** Message- and LLM-level hook points are
  deferred. The existing inbound-preprocessor chain (`src/runtime/preprocessors/`) is
  hardcoded in `buildDefaultPreprocessors()` and is not admin-registerable today; a future
  `message.pre` point would likely subsume it.
- **Group-level hook scoping is deferred.** `channels[]` is the only isolation boundary; a
  hook registered for a channel applies to every group on that channel.
- **The admin shell's own tool-call loop is deliberately not hooked.** The admin shell
  (`src/admin-shell.ts`, its own `for (const call of msg.tool_calls)` loop) is a separate
  code path from the channel runner's hooked loop in `direct-llm-runner.ts` and never
  calls `dispatchPreToolHooks`/`dispatchPostToolHooks`. This is intentional: a bad or
  misconfigured hook must not be able to deny `remove_capability` and lock an operator
  out of fixing it.
- **`capabilities_update` is Redis pub/sub with no replay.** It is broadcast only at
  orchestrator startup and on `install_capability`/`remove_capability`, not stored or
  redelivered. A channel pod that starts (or restarts) after the last broadcast has an
  empty local capability store and dispatches no hooks — of any kind — until the next
  install or remove triggers a fresh broadcast. This is inherited architecture shared by
  every capability kind (`mcp`/`service`/`http`/`workflow`/`hook`), not a
  hook-specific defect.
- **Hook dispatch is UNVERIFIED — and likely broken — under `credentialInjection.mode:
  "sidecar"`, the chart's default for new installs.** In that mode a channel pod installs
  a global `EnvHttpProxyAgent` (`installProxyDispatcher()` in `channel-runner.ts`) and
  gets `HTTP_PROXY=http://127.0.0.1:<sidecarPort>`. Hook endpoints are bare Service names
  (`http://kubeclaw-cap-<name>:<port>`, from `endpointFor` in `capabilities/registry.ts`),
  which match none of the chart's `NO_PROXY` entries (`localhost,127.0.0.1,kubeclaw-redis,
  kubeclaw-credential-broker,ollama,.svc,.svc.cluster.local,.cluster.local` — none of
  these are suffixes of a bare hostname), so a hook POST would route through the Envoy
  credential sidecar rather than direct to the hook pod. Live-testing this (temporarily,
  outside the committed suite) surfaced that the question is moot as currently shipped:
  **a channel pod cannot boot at all under `mode: "sidecar"`**, for two pre-existing
  reasons unrelated to hooks:
  1. The `credential-sidecar` (Envoy) container crash-loops on every start. Its
     `dynamic_forward_cluster` needs the system CA bundle to validate real upstream TLS
     (`trusted_ca: { filename: /etc/ssl/certs/ca-certificates.crt }` in
     `envoy-sidecar-config.yaml`), but `sidecarVolumeMounts()`
     (`src/credential-injection/sidecar-spec.ts`) mounts the `kubeclaw-egress-ca-tls`
     Secret at `/etc/ssl/certs`, which *replaces* that whole directory (Kubernetes Secret
     volumes project only their own keys) and deletes the base image's CA bundle. Envoy
     then exits immediately: `critical main error initializing config
     '/etc/envoy/envoy.yaml': Invalid path: /etc/ssl/certs/ca-certificates.crt`.
  2. Independently, `channel-pods.yaml` only renders a channel's `envVars` (e.g.
     `HTTP_CHANNEL_USERS`, the HTTP channel's own Basic Auth secret — not an LLM
     credential) inside `{{- if or (eq .Values.credentialInjection.mode "off")
     .Values.credentialInjection.auditOnly }}`. Under `mode: "sidecar"` (non-audit) that
     block is skipped, so the HTTP channel container logs `HTTP_CHANNEL_USERS must be set`
     and never starts serving.

  Both were found by installing a real, isolated release with `credentialInjection.mode:
  sidecar` and a real HTTP channel and reading the pod logs directly — no e2e test
  exercises this combination today (the existing sidecar-mode e2e suites either talk to
  the broker directly via a probe pod, or only `helm template`-render the channel
  Deployment; none `helm install` a channel pod together with `mode: sidecar`). Since the
  pod never becomes Ready, hook dispatch cannot be exercised live under sidecar mode at
  all right now — independent of whether the `NO_PROXY` gap above would also deny hook
  calls once the pod could boot. Code inspection says it would: an unrecognized
  destination host falls through `resolver.find()` and `resolveSubstitutionMapAsync()` in
  the broker's `ext-authz.ts` (now in the kubeclaw-infra repo) to `unknown_destination` →
  HTTP 403 from the broker's `ext_authz` check → the hook POST fails as a network error → the default
  `failurePolicy: 'fail'` denies (at `tool.pre`) or errors (at `tool.post`) every eligible
  tool call.

  **This is not hook-specific.** MCP capability traffic takes the identical path: the MCP
  SDK's `StreamableHTTPClientTransport`/`SSEClientTransport` (`src/runtime/mcp-manager.ts`)
  use the Node global `fetch` with no custom dispatcher, so they're subject to the same
  `EnvHttpProxyAgent`, and MCP capability endpoints are bare Service names from the same
  `endpointFor()` — so `mcp`/`service`/`http`/`workflow` capabilities would hit the
  same wall. And the pod-boot failures above mean the channel pod cannot even start
  regardless of capability kind. These are pre-existing bugs in `credentialInjection.mode:
  "sidecar"` itself, not introduced by this branch — they simply had no live e2e coverage
  before now. This is flagged here, not fixed: the fix touches shared credential-injection
  infrastructure, not hook-specific code.

## Worked example: deny-list hook server

A dependency-free Node hook server that denies `search_web` when the query matches a
deny-list, and allows everything else. Runnable as-is with `node server.js`; response
shapes match what `parseHookResponse` (`src/hooks/types.ts`) accepts.

The orchestrator health-probes capability pods on `GET /health`, but that probe only
governs K8s pod readiness — it is not consulted by hook dispatch. Neither
`getHookEntries` nor the dispatcher's `applicable()` check reads pod health or
lifecycle state, so an unhealthy hook **is still dispatched to**: the POST fails, and
under the default `failurePolicy: 'fail'` that denies (at `tool.pre`) or errors (at
`tool.post`) every eligible tool call until the pod recovers. The server below answers
`GET /health` with 200 anyway, both to satisfy the K8s readiness probe and *before* it
ever tries to parse a request body as the `POST /hook` JSON payload.

```js
// server.js — example tool.pre hook: deny search_web for banned terms.
const http = require('node:http');

const DENY_LIST = ['banned-term-one', 'banned-term-two'];

http
  .createServer((req, res) => {
    if (req.method === 'GET' && req.url === '/health') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ status: 'healthy' }));
      return;
    }

    let body = '';
    req.on('data', (chunk) => (body += chunk));
    req.on('end', () => {
      let payload;
      try {
        payload = JSON.parse(body);
      } catch {
        res.writeHead(400).end();
        return;
      }

      res.setHeader('content-type', 'application/json');

      if (payload.point !== 'tool.pre' || payload.tool.name !== 'search_web') {
        res.end(JSON.stringify({ decision: 'allow' }));
        return;
      }

      const q = String(payload.tool.arguments.q ?? '').toLowerCase();
      const hit = DENY_LIST.find((term) => q.includes(term));
      if (hit) {
        res.end(
          JSON.stringify({ decision: 'deny', reason: `query matches deny-list term "${hit}"` }),
        );
        return;
      }

      res.end(JSON.stringify({ decision: 'allow' }));
    });
  })
  .listen(8080, () => console.log('tool-guard hook listening on :8080'));
```

Deploy it with `hookPoints: [tool.pre]` and default `path: /hook`, `port: 8080` — either as
a Helm `capabilities:` entry or via `install_capability` through the admin shell as shown
above. Both paths register the hook and make it fire; pick whichever fits your deployment
workflow.
