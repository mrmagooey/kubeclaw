# KubeClaw v2 — Architecture Design

Status: proposed
Date: 2026-09-12
Supersedes: v1 (branch `main`) in full. v2 is a clean-slate rewrite; v1 is reference only.

## 1. Purpose

A secure, multi-user, agentic execution environment that uses Kubernetes for
isolation rather than reimplementing it. Users reach the system through
pluggable **channels**; a central **coordinator** runs the agent loop; agents
call **tools** (ephemeral, untrusted) and **capabilities** (long-lived,
conversation-augmenting). Access to every tool, capability and credential is
governed by one RBAC system. No workload ever holds a plaintext secret.

## 2. Locked decisions

| Decision | Rationale |
|---|---|
| Coordinator in Rust, state in PostgreSQL | Security-critical mediator; multi-user concurrency rules out v1's SQLite |
| Coordinator runs the agent loop | One policy chokepoint. Inverts v1, where the channel pod owned the loop |
| Channels + capabilities out-of-process; tools are OCI images run as Jobs | Third-party code never shares the coordinator's memory or credentials |
| Capabilities speak MCP streamable-HTTP | Don't invent a protocol that already exists; every off-the-shelf MCP server is a capability |
| Tools use a bespoke stdin/stdout contract | A process that runs once needs no handshake, session, or framing |
| Channel adapters assert native identity; coordinator maps to a principal | Adapters stay thin; identity resolution stays in the trusted tier |
| RBAC built-in and SQL-backed, behind a pluggable `authorize()` seam | No new dependency now; OPA/Cedar can land later without touching call sites |
| All workload classes are credential-brokered | One mechanism, no "off" mode, no exceptions to audit |
| Milestone 1 is contracts + registry + conformance | Interfaces are the deliverable; see §11 for how they get pressure-tested |

## 3. Topology and trust tiers

One namespace per install. Five pod classes:

| Tier | Pod | K8s API | Holds | Egress |
|---|---|---|---|---|
| T0 trusted | `coordinator` | Jobs + pod status, own ns only | DB creds, token signing key, blob bytea rows (amended 2026-09-27, A1) | Postgres, K8s API, broker, capabilities |
| T1 semi | `channel-<instance>` | none | nothing (brokered) or a local device credential | broker, coordinator |
| T2 low | `capability-<name>` | none | nothing | broker (see the note below) |
| T3 untrusted | tool Job pod | no SA token mounted | nothing | broker |
| — | `broker` | none | **every plaintext secret** | catalogued upstreams only |
| — | `postgres` | none | state | none |

> Note (2026-10-16, #114): the T2 egress cell is the in-cluster default. A capability deployed from its own chart (a `workload`
> capability, `docs/capability-author-guide.md` section 5h) also needs egress to its OWN storage, which the author adds to the
> reference NetworkPolicy; the broker and cluster DNS stay the only other destinations.

> Note (2026-10-15, #81): "nothing (brokered)" means no platform secret (client secret, LLM/API keys, broker-injected credentials). A T1
> adapter may hold user-level material (ID and refresh tokens, session state, cached conversation history) without changing tier; see the
> adapter guide, "What an adapter may hold, and may serve".

The coordinator is the only mediator. No channel talks to a capability. No
tool talks to a channel or to the coordinator. Capabilities are dialled by the
coordinator and never dial out except through the broker.

> **Amended 2026-10-02** (`docs/specs/2026-10-02-v2-capability-composition.md`,
> R4): workloads (T2, T3) may reach exactly one coordinator surface in
> addition to the broker's routes — the workload gateway listener
> (`gateway_bind`, default `:9003`) — and only through the broker's
> `kubeclaw-gateway` passthrough route, never directly. The listener serves
> only `/v1/messages`, `/mcp` (from cycle 2) and `/healthz`, enforces a 4 MiB body cap and a
> global concurrency cap of 64 before authentication, and authenticates every
> request with a coordinator-signed `typ:"delegation"` token that no workload
> can mint and the broker refuses. "No tool talks to the coordinator" is
> restated as: no tool talks to the coordinator except this one authenticated,
> broker-fronted surface.

### 3.1 The single NetworkPolicy

Every workload pod (T1, T2, T3) gets one static, identical policy:

```
egress ALLOW → broker:8443, restricted-dns:53
egress ALLOW → coordinator:9000 (gRPC), coordinator:9001 (blob upload)   -- T1 only
ingress ALLOW ← coordinator                                              -- T2 only
egress DENY   → everything else
```

This policy is written once and never generated. Manifests **cannot** declare
raw egress hosts — a tool needing arbitrary web fetch uses a *passthrough
catalog entry* (a broker route with no credential attached), so the allow-list
lives in operator-managed broker config rather than in generated CRDs. This is
the single most important simplification in the design: v1's pain was dynamic
per-workload egress config generation, and this removes the requirement rather
than relocating it.

A channel whose credential cannot be brokered (`credential_mode: local`, §5.5)
is **not** given a NetworkPolicy exception. It reaches its provider through a
passthrough catalog entry that forwards TCP without stamping anything. The
broker sees an opaque TLS session it cannot inspect, which is the honest
description of what is happening — but the destination allow-list still holds,
and there is still exactly one egress policy in the system.

The coordinator is subject to its own egress policy. It is not exempt from the
model it enforces.

> **Amended 2026-10-02** (same spec, R4): the static workload policy is
> unchanged — workload egress is still `broker:8443, restricted-dns:53` only.
> The coordinator gains one ingress rule: `ingress ALLOW ← broker on
> coordinator:9003`, and nothing else may reach 9003. The gateway is a
> *passthrough catalog entry* (`kubeclaw-gateway`, no `credential_ref`), the
> same mechanism §3.1 already prescribes for any destination a workload needs;
> the allow-list stays in operator-managed broker config.

> **Amended 2026-10-26 (egress profiles, `docs/specs/2026-10-26-v2-egress-profiles.md`):** T3 egress is `broker:8443, restricted-dns:53` only, unless the infra operator binds the tool's image to an egress profile. In that case the pod additionally gets whatever the operator's own NetworkPolicy for that profile allows (selected by the pod label `kubeclaw.io/egress-profile`). "Exactly one egress policy" now reads: exactly one policy KubeClaw ships, plus any the operator writes for a profile. The manifest still cannot declare raw egress hosts, and KubeClaw never generates a NetworkPolicy; the binding lives in operator-managed config, not in the registry.

### 3.2 DNS

Workload pods resolve against a dedicated CoreDNS instance with **no upstream
forwarding** — it answers cluster-internal names only. Since the only reachable
destination is the broker's Service, workloads need almost no resolution, and
DNS-tunnel exfiltration from a compromised tool closes at near-zero cost.

> **Amendment (2026-09-27, `docs/specs/2026-09-27-v2-install.md` I5):**
> this section's "no upstream forwarding" applies to workload pods (T1-T3)
> and the coordinator, exactly as written above. The broker is a separate
> row in §3's trust-tier table ("catalogued upstreams only") and needs to
> resolve a catalogued external hostname to do its job at all — it is
> repointed at `broker-dns`, a second, forwarding CoreDNS instance no
> other pod may query (NetworkPolicy-scoped to `app: broker` alone). A
> broker Host-entry dial's resolved address is still checked against the
> same internal-range deny-list Range/Tunnel entries already use
> (`crates/broker/src/dns_filter.rs`), so a DNS answer cannot be used to
> rebind a catalogued external name onto an internal address.

> **Amendment (2026-10-26, egress profiles):** a pod bound to a profile with `dns: cluster` uses the `ClusterFirst` DNS policy (the cluster's DNS, with its forwarding) instead of the pinned `restricted-dns`; this reopens DNS tunnelling and Service enumeration for that pod only, by the operator's choice. All other workload pods are unchanged.

### 3.3 Workload authentication

Channel and capability instances authenticate to the coordinator with a
per-instance credential minted at install time and stored as a Kubernetes
Secret. It is rotatable and revocable, and it is the identity of the
*connection* — never something the payload claims.

## 4. Identity, principals and RBAC

### 4.1 Schema

```sql
user(id, username, email, status)
identity(provider, subject, user_id)   -- ('oidc:okta', sub) | ('channel:slack-prod', 'U123')
group(id, name)
group_member(group_id, user_id)
role(id, name)
role_permission(role_id, verb, resource)
role_binding(role_id, subject_kind, subject_id)   -- subject_kind: user | group | channel_instance
```

One `identity` table covers OIDC subjects and channel-native IDs, so linking a
Slack account is the same operation as linking an identity provider.

Resources are prefixed strings: `tool:web_search`, `tool:*`, `capability:rag`,
`channel:slack-prod`, `credential:brave_search`, `admin:users`.
Verbs: `invoke`, `read`, `admin`.

### 4.2 Composition

```
effective = grants(user) ∪ grants(user's groups)   ∩   ceiling(channel_instance)
```

A channel is a **ceiling, never a grantor**. Being present in a permissive
channel cannot widen what a user may do; it can only narrow it. Without this,
"add the bot to a channel" is a privilege-escalation primitive.

There is no deny primitive. Grants are allow-only and the ceiling is the sole
restriction mechanism — a deliberate simplification, since a deny effect is not
representable in the schema above and nothing in scope requires one.

Unlinked channel identities resolve to a built-in `anonymous` principal bound
to nothing. A stranger in a group chat gets a conversation and zero tools.

### 4.3 The seam

```rust
trait PolicyEngine {
    fn authorize(&self, req: &AuthzRequest) -> Decision;   // Allow | Deny { reason }
}

struct AuthzRequest {
    principal: PrincipalId,
    verb:      Verb,
    resource:  ResourceRef,
    channel:   Option<ChannelInstanceId>,
}
```

Every decision — allow or deny — writes an audit row (principal, resource,
verdict, reason, turn id). That table answers "why couldn't Bob use the browser
tool" and is the compliance record.

No decision cache. A Postgres point-query is sub-millisecond and is noise
against a multi-second Job spawn (§7).

### 4.4 Quota

A token bucket per principal and per channel instance is checked alongside
`authorize()`, covering LLM turns and tool invocations. One compromised or
spammy channel instance must not be able to exhaust the provider budget for the
whole install.

> **Amended 2026-10-02** (`docs/specs/2026-10-02-v2-capability-composition.md`, §4.3): a new bucket kind `llm_call` is consumed once per workload-gateway LLM request, against the principal and, in turn mode, the channel instance. A service principal's default buckets are `llm_call` and `tool_invocation`, capacity 60 refilling 60 per hour, ensured (insert-if-absent, never overwriting tuned values) on every `service-token mint`/`rotate`.

### 4.5 Channel identity assertion — trust and verification

A channel instance may only assert identities under its own instance id;
`slack-prod` asserting `signal:+61...` is rejected at the edge. This is
enforced structurally: `Inbound.native_identity` is un-namespaced on the wire
and the coordinator applies the `channel:<instance_id>` prefix itself.

Namespacing does **not** prevent impersonation *within* a namespace. A
compromised `channel-slack-prod` pod can claim to be any Slack user in that
workspace. This is the same shape as v1's spoofable `isMain`/`groupFolder`
flaw, and it is addressed rather than documented away:

A channel manifest declares `verified_identity: true | false`.

- `true` — the adapter forwards the provider's signed payload (Slack signing
  secret, Telegram webhook secret token) and the **coordinator** verifies the
  signature before resolving a principal. The adapter cannot forge an identity
  it did not receive.
- `false` — the adapter's assertion is taken on trust. Policy caps unverified
  channel instances to a restricted ceiling.

Each adapter earns its trust level. Verification code for a given provider
lives in the coordinator, but only for adapters that opt in. This is opt-in
*per adapter*, not open-ended: the verification scheme itself is a closed
set (`channel_manifest.verification`, migration
`0014_channel_verification.sql`) dispatched by a `match` in the
coordinator — a wholly new cryptographic scheme needs a coordinator code
change and a migration, not just a new adapter (PROJECT-STATE risk 97).

**Amended 2026-09-29** (`docs/specs/2026-09-29-v2-unverified-ceiling.md`,
D4): the "restricted ceiling" above is now concrete. A per-install role
named `unverified-ceiling` (seeded empty, migration `0023`) caps every
`verification: 'none'` channel instance's ceiling: `effective_ceiling =
ceiling(channel_instance) ∩ permissions(unverified-ceiling)`, enforced at
the single `authorize()` chokepoint (`crates/policy/src/sql.rs`), before
the principal's own grants are intersected in. `verification:
'oidc_jwt'`/`'matrix_event'` channels are unaffected. `unverified-ceiling`
is an ordinary, operator-editable role (`PUT /admin/roles/unverified-
ceiling`) — protected only from `DELETE` and from ever being bound to a
subject, so it can only ever act as this one structural cap, never as a
grant. Empty by default: an unverified channel confers nothing until an
operator deliberately widens it (`docs/INSTALL.md`). **Added 2026-09-30**
(U9, same spec): a schedule's own fire-time re-authorization on its
`schedule:<uuid>` resource is exempt from this cap — its id cannot be
pre-named in `unverified-ceiling`, and schedule creation plus every
in-turn tool/capability call remain fully capped regardless.

**Amended 2026-10-01** (`docs/specs/2026-10-01-v2-signed-webhook.md`):
a fourth scheme, `signed_webhook`, covers shared-secret, per-request-
signed webhook vendors (Slack, GitHub, Stripe-style). Unlike `oidc_jwt`
(public-key) or `matrix_event` (re-fetch from source of truth), the
coordinator verifies a keyed HMAC — computed by the broker, never the
coordinator — over the raw request the adapter relayed. Parameterised
per channel *type* (`verification_config`) and per channel *instance*
(`verification_credential`, `verification_namespace`), it still adds no
coordinator code per vendor: a new vendor is a manifest, not a `match`
arm. Risk 97 is RESOLVED for this scheme family; the closed-set
rationale is kept for any future proof type that doesn't fit this shape.

## 5. Credential broker

**Invariant: the broker is the only component in the system holding a plaintext
secret.** Not the coordinator, not any workload. There is no "off" mode.

The coordinator routes its own LLM calls through the broker like any other
workload. Consequently, compromise of the coordinator lets an attacker *use*
credentials but never *extract* them.

### 5.1 Pieces

**Catalog** — operator-declared upstreams, carried over from v1's `CatalogEntry`
because that part worked: `id`, upstream `host`/`port`, an optional `scheme`
(`https` by default), credential position (header or body), and `base_url_envs`
(the env vars that point a workload's SDK at the broker instead of the real
service). A catalog entry with no credential is a *passthrough* route (§3.1).

**Amended 2026-09-12.** `scheme` was added after the e2e work found the broker
could only ever reach publicly-CA-signed HTTPS hosts: the upstream URL was
hardcoded to `https://` and the client carried no custom trust store. That
made it structurally unable to front an in-cluster service on plain HTTP,
which is a primary use case — a RAG capability or an internal API is normally
reached over the cluster network, not the public internet. The default stays
`https`, so nothing about the workload→broker leg changes: that leg is still
plain HTTP, which is what allows header stamping without distributing a MITM
CA. Trusting a *private* CA for a self-signed HTTPS upstream remains
unsupported and is deferred to M2.

**Capability token** — a short-lived signed token listing the credential ids a
workload may use, bound to the workload identity and (for a tool Job) the turn
it serves. It contains no secret. Exfiltrating it yields a list of *names*, and
it dies with the job. Tokens carry a `kid`; the last N signing keys stay valid
for verification so rotation doesn't strand in-flight tokens.

**Amended 2026-09-15 (M2c ruling M2c-1).** This paragraph used to say the
coordinator mints a token "when it creates a tool Job, or a channel or
capability Deployment". It creates tool Jobs; it does **not** create channel or
capability Deployments — operator-authored manifests do, and growing a
Deployment controller is a change nothing in this system needs. So minting
splits by who owns the workload's lifecycle:

- **Tool Jobs** — minted by the coordinator at Job-creation time, per turn,
  automatically (`jobs/k8s.rs`). Unchanged.
- **Channel and capability Deployments** — minted **once, offline, by an
  operator** via `kubeclaw-coordinator mint-workload-token`, then seeded into a
  Secret the workload mounts. This is the same bootstrap shape the broker
  signing key itself already uses (a value generated outside the cluster, then
  `kubectl create secret`). A capability that only ever calls the broker's
  *passthrough* routes needs no token at all, which is why `capability-echo`
  has never had one.

The security properties are identical either way — the token still names only
credential ids, still carries a `kid`, still verifies against the same keyring.
What changes is that a long-lived workload's token is long-lived too, and is
revoked by rotating the signing key rather than by the token expiring. That is
recorded as an accepted risk rather than solved here.

**Broker** — a reverse proxy with one route per catalog entry. A workload calls
`http://broker/anthropic/v1/messages` presenting its capability token; the
broker verifies the signature, checks `anthropic` is in the allowed set, reads
the real key from its Secret, stamps the credential, originates TLS to
`api.anthropic.com`, and streams the response back. WebSocket upgrades are
stamped at the handshake, after which the connection is a byte pipe.

**Amended 2026-09-30** (`docs/specs/2026-09-30-v2-broker-websocket.md`, gap D3).
This was unimplemented until this date — `proxy_handler` had no upgrade
machinery and `reqwest` (its outbound client) has no client-side upgrade
API. Implemented as a third parallel branch in `BrokerService::call`,
alongside the existing CONNECT branch: a catalog entry must explicitly opt
in (`websocket: true`, Host entries only, header credential position
only); the credential is stamped once, at the handshake, exactly as this
paragraph already said; there is no maximum pipe lifetime (an idle
timeout and a per-entry concurrency cap still apply), so a pipe outlives
its token's later expiry or revocation by design, the same accepted
tradeoff the CONNECT tunnel (§5.5) already makes.

### 5.2 Why a central Deployment, not a per-pod sidecar

A NetworkPolicy is scoped to a *pod*, not a container. With a sidecar it cannot
distinguish the workload container from the proxy container — which is why
Istio requires a `NET_ADMIN` init container doing iptables REDIRECT, and why
v1's `sidecar` mode was broken as the default while Helm renders stayed green.
A central broker makes the enforcement boundary a pod boundary, which is the
boundary the tooling actually has. No `NET_ADMIN`, no iptables, no per-job proxy
config generation.

### 5.3 Interfaces

```rust
trait CredentialBroker {
    /// Fails closed if the principal lacks any requested credential.
    fn mint(&self, workload: WorkloadId, principal: PrincipalId,
            requested: &[CredentialId], ttl: Duration) -> Result<WorkloadToken>;
}

trait SecretStore {
    fn get(&self, r: &SecretRef) -> Result<SecretValue>;
}
// SecretRef { kind: "Secret", name, key } — v1's shape. Vault/ESO slot in behind the trait.

trait LlmProvider {
    async fn complete(&self, req: CompletionRequest) -> Result<CompletionStream>;
}
// Documentation only in M1 — the trait's shape is fixed here, but no M1 crate owns
// it and no code is owed; it lands in the coordinator crate in M2 together with the
// first impl (Anthropic Messages), because nothing in M1 drives a turn. Provider
// credentials are catalog entries, so adding a provider is a catalog row plus an
// impl, not a coordinator change.
```

### 5.4 RBAC integration

Credentials are first-class resources: `credential:brave_search`. A tool
manifest *declares* what it needs; the coordinator refuses to mint a token for
a credential the invoking principal does not hold. "Who can spend the Brave API
quota" is the same question as "who can use the browser tool", answered by the
same table.

> **Amended 2026-10-02** (D0, same spec §5): this is now enforced at tool dispatch. Before any Job — and therefore any broker token — exists, the coordinator calls `authorize(principal, invoke, credential:<id>, channel)` for every credential the tool declares and fails the tool call (a per-call `isError` result naming the denied credential ids) on any deny; every decision is audited. Pinned by `a_tool_job_is_not_run_for_a_credential_the_principal_lacks_control_granted_runs` in `crates/coordinator/tests/turn_loop.rs`. Behaviour-changing for installs that granted `tool:X` without `credential:<C>` (see PROJECT-STATE upgrade notes).

### 5.5 Limits

- Brokering requires an upstream whose client honours a base-URL override. A
  tool hardcoding `https://api.example.com` is denied by the NetworkPolicy.
  Upgrade path, if a real tool ever demands it: a transparent MITM proxy with a
  cluster CA trusted only by T3 pods.
- Protocols whose credential is a device registration or private key rather
  than a bearer token (Signal, iMessage) cannot be brokered. Those channel
  manifests declare `credential_mode: local` so the exception is visible in the
  registry rather than implicit. Such a channel holds its own credential and
  egresses via a passthrough route (§3.1); the broker enforces the destination
  but cannot inspect or stamp the session.

## 6. Contracts

### 6.1 Channel protocol — gRPC bidi stream, channel dials coordinator

The channel dials in. The coordinator never reaches into a channel pod, so
nothing has to discover anything and adapters may run outside the cluster.

```proto
service ChannelService {
  // Named Session, not Connect: tonic generates a `connect(dst)` client
  // constructor, and an rpc named Connect collides with it (E0592).
  rpc Session(stream ChannelMsg) returns (stream CoordinatorMsg);
}

// channel → coordinator
message Register { string instance_id = 1; string channel_type = 2;
                   string version = 3; Features features = 4; }
message Features { bool streaming = 1; bool attachments = 2; bool threads = 3;
                   bool reactions = 4; uint32 max_message_bytes = 5; }
message Inbound  { string conversation_ref = 1;   // opaque, channel-defined
                   string native_identity = 2;    // un-namespaced by design
                   string text = 3;
                   repeated AttachmentRef attachments = 4;
                   string reply_to = 5; string idempotency_key = 6;
                   int64 ts = 7;
                   bytes signed_payload = 8; }    // when verified_identity = true
message Ack      { string turn_id = 1; string native_message_id = 2; }

// coordinator → channel
message OutboundStart { string turn_id = 1; string conversation_ref = 2; }
message OutboundChunk { string turn_id = 1; string text_delta = 2; }
message OutboundEnd   { string turn_id = 1; string text = 2;
                        repeated AttachmentRef attachments = 3; Error error = 4; }
message Presence      { string conversation_ref = 1; bool typing = 2; }
```

`Features` at registration lets the coordinator degrade: a non-streaming
channel receives one buffered `OutboundEnd` rather than each adapter faking it.

Backpressure is gRPC flow control. A channel that stops reading stalls its own
stream, not the coordinator; the coordinator drops `OutboundChunk`s for a
stalled stream past a bounded buffer and delivers the complete text in
`OutboundEnd`.

### 6.2 Tool contract — OCI image, JSON on stdin/stdout

```
stdin   {"tool":"web_search","arguments":{...},"turn_id":"...","workspace":"/workspace"}
stdout  {"content":[{"type":"text","text":"..."}],"isError":false}
stderr  logs; captured into the error on non-zero exit
exit 0  success
/var/run/kubeclaw/token   capability token — a file, not an env var, because env
                          leaks to `ps`, crash dumps and child processes
env                       base-url overrides from the credential catalog
/workspace                attachments materialised as files (see §6.5 --
                          built, docs/specs/2026-09-30-v2-tool-attachments.md)
```

**The `/workspace` attachments contract (built,
`docs/specs/2026-09-30-v2-tool-attachments.md`):** opt-in only, via the
existing `needs_workspace: true` manifest flag (no new schema field, no
change to the `ToolInvocation` JSON above) — a tool without it gets an
unchanged Job spec and no files under `/workspace` at all. When opted in
and the current message carries at least one attachment the calling
principal owns, the coordinator materialises every one of that message's
owned attachments (never an earlier turn's, never a model-chosen subset)
under `<workspace>/attachments/` before the tool container starts, plus a
`<workspace>/attachments/manifest.json` — a JSON array, one object per
attachment in the same order, each `{"path","mime","size","sha256"}`
(`path` the absolute path as the tool itself sees it). Every file,
`manifest.json` included, is written mode `0444` (read-only — a tool is
handed an attachment, never expected to modify it). The call is capped at
8 files / 20 MiB total decoded size; breaching either cap fails only that
tool call with a fixed message naming the breached limit's own value, and
no partial materialisation is attempted. A tool that finds no
`manifest.json` should treat that identically to an empty array, rather
than distinguishing "no attachments" from "the flag isn't set."

The payload shapes deliberately mirror MCP's `CallToolResult` even though the
transport is not MCP, so a tool can later be lifted into an MCP server without
reshaping anything.

Non-JSON on stdout, a non-zero exit, a timeout, or an OOM kill all surface to
the model as a tool error carrying the captured stderr tail.

> **Amended 2026-10-02** (same spec §4.6): when the tool manifest's `uses` is non-empty the coordinator also places the gateway delegation token at `/var/run/kubeclaw/delegation` (a file, same reasoning as `token`); when `uses.llm` is true it additionally sets `ANTHROPIC_API_KEY` (from a Secret key reference, never a literal) and `ANTHROPIC_BASE_URL` (from the `kubeclaw-gateway` catalog entry).

### 6.3 Capability contract — MCP streamable-HTTP, hooks as reserved tool names

A capability serves `/mcp`; the coordinator is its only client. The hook
extension costs zero protocol surface — a hook is an MCP tool with a reserved
name:

| Reserved name | Returns | Default `on_error` |
|---|---|---|
| `kubeclaw/on_turn_pre` | context to inject | fail_open |
| `kubeclaw/on_attachment` | derived content (e.g. transcription) | fail_closed |
| `kubeclaw/on_turn_post` | ignored | fail_open |

At connect the coordinator lists tools; `kubeclaw/on_*` become hooks and are
hidden from the model. A vanilla off-the-shelf MCP server exposes none of them
and works as a pure tool provider.

The entire `kubeclaw/` prefix is reserved: a capability registering any other
tool under it is rejected at registration, so a capability cannot smuggle
itself a hook.

Additive hooks fail open — a RAG outage degrades the answer rather than taking
the system down. Content-*transforming* hooks fail closed — an agent silently
receiving an empty audio message is worse than an error.

> **Amended 2026-10-02** (same spec §4.2, §4.6): a capability whose manifest declares `uses: {llm: bool, capabilities: [names]}` receives the header `x-kubeclaw-delegation` on `tools/call` (hooks included) and presents it to the workload gateway as a stock SDK `api_key`. The aggregated stateless `/mcp` (spec §4.9) lets a capability whose manifest declares `uses.capabilities` call those capabilities with the same token; tools are named `<capability>__<tool>` (`turn::tools::qualify`), `kubeclaw/` hook names are never listed and are refused `403 hook_not_callable`, and each hop mints the callee a fresh identity token plus (iff the callee declares `uses`) a child delegation at `depth + 1`, bounded by `gateway.max_depth` (default 3).

### 6.4 Registry

Postgres tables, also expressible as Helm values for GitOps. Images pinned by
digest.

```
tool_manifest       name, image@digest, description, args_json_schema,
                    credentials[], resources, timeout, needs_workspace
capability_manifest name, image@digest, endpoint, credentials[], hooks[]
                    (+ uses, identity_claims, workload: see the Amended note below)
channel_manifest    type, image@digest, credential_mode(brokered|local),
                    verified_identity, features
channel_instance    id, type, config, credential_ref, ceiling_role_id
```

**Amended 2026-10-16 (#114):** the `capability_manifest` line above is the original shape. The authority is
`crates/proto/schemas/manifest-capability.schema.json`, which also carries `uses` (`llm`, `embeddings`, `chat`, `tasks`,
`capabilities`), `identity_claims` and `workload`. The digest-pinned `image` is stored and logged but never verified against a running
pod (PROJECT-STATE risk 211).

**Amended (registry cycle 2, `docs/specs/2026-09-25-v2-registry-authz.md`
A1):** the `channel_instance` row above still lists `ceiling_role_id` —
that column is DROPPED by migration 0019. It was always dead: nothing
read it, and the policy engine's ceiling was already computed from
`role_binding` rows with `subject_kind='channel_instance'`. A channel's
ceiling is the set of roles bound to its instance via `role_binding`, not
a column on `channel_instance` itself. `credential_ref` is unchanged in
shape (still a single TEXT column) but now holds a SHA-256 hex digest of
the bearer credential, not the credential itself.

No `egress_hosts` field anywhere — see §3.1.

`description` and `args_json_schema` are what the model sees, so adding a tool
is a registry row, not a coordinator change. That is what "arbitrary tool usage
once authorised" means in practice.

Registering a tool is itself a privileged, reviewed action. A tool's declared
credentials are inherited by every principal permitted to invoke it; combined
with prompt injection steering a legitimately-invokable tool's arguments, this
is a real residual exfiltration path. It is accepted, and it is why
`admin:tools` should be granted narrowly.

### 6.5 Attachments

Attachments are content-addressed. The wire carries a reference, never bytes:

```proto
message AttachmentRef { string uri = 1; string mime = 2;
                        uint64 size = 3; string sha256 = 4; }
```

A channel uploads bytes to a coordinator HTTP endpoint (authenticated with the
same per-instance credential as its gRPC stream), which streams straight to a
PVC without buffering whole objects in memory. Blobs never leave the trusted
tier by URL, because T2 and T3 pods cannot reach the coordinator:

- **Tools** get their attachments materialised as files under `/workspace`.
- **Capabilities** receive content inline in the MCP call, using MCP's native
  image and audio content blocks.

Size is capped by `Features.max_message_bytes`. Blobs are garbage-collected
with their conversation.

> **Amended 2026-09-27** (`docs/specs/2026-09-27-v2-attachments.md`, gap/attachments
> milestone): storage is Postgres `bytea`, not a PVC (A1) — a PVC is RWO and pins
> the coordinator to one node; `bytea` reuses the only datastore the coordinator
> already reaches, bounded by a 5 MiB per-attachment ceiling. Size is capped at
> 5 MiB raw, independent of `Features.max_message_bytes` (A2) — that field is the
> inbound wire/text cap (M2b), not a fit for a photo's realistic size. GC is an
> opportunistic sweep of unreferenced blobs older than a 1 hour grace, not a
> conversation-delete cascade (A7) — no code path deletes a conversation today,
> so in practice a referenced blob lives exactly as long as its message history
> does; the sweep reclaims bytes the moment that changes. The "Tools get their
> attachments materialised as files under `/workspace`" bullet above is design
> intent, not yet built: this milestone threads attachments to the LLM and to
> capabilities only (§6.5's other bullet, and `on_attachment`); `/workspace`
> materialisation for tool Jobs needs a new injection mechanism and is out of
> scope here (accepted risk R3, `docs/specs/2026-09-27-v2-attachments.md` §7;
> PROJECT-STATE risk 83).

> **Amended 2026-09-30** (`docs/specs/2026-09-30-v2-tool-attachments.md`,
> gap/tool-attachments milestone): `/workspace` materialisation for tool
> Jobs is now built, closing PROJECT-STATE risk 83. Opt-in via the
> existing `needs_workspace` manifest flag (no new schema field) — the
> coordinator pushes the current turn's owned attachments into a new,
> coordinator-owned init container (`kubeclaw-workspace-init`) over the
> same `Api::attach` primitive that feeds the main container's stdin,
> never a network pull from inside the pod (no NetworkPolicy change: T3
> egress stays broker+DNS only). Capped at 8 files / 20 MiB per call
> (new, enforced in the coordinator before any Job is created); a tool
> finds files under `<workspace>/attachments/` plus a `manifest.json`
> describing them.

## 7. A turn, end to end

1. `Inbound` arrives on an authenticated channel stream.
2. If the manifest sets `verified_identity`, verify `signed_payload` first.
3. Resolve `channel:<instance>/<native_id>` → principal, or `anonymous`.
4. Load or create the conversation, keyed on `(instance_id, conversation_ref)`.
5. Check quota (§4.4).
6. Build the tool list: `(registry ∪ coordinator built-ins) ∩ principal grants
   ∩ channel ceiling`. Unauthorised tools are **invisible** to the model, not
   denied — the model doesn't burn turns on them and the tool inventory isn't
   leaked.

   **Amended 2026-09-12 (M2a).** The union with coordinator built-ins was
   added when `kubeclaw/schedule_turn` was designed: a built-in needs
   coordinator state, so it is deliberately never a `tool_manifest` row (that
   schema rightly rejects `/` in names), yet the model must be able to call
   it. Note this is the *opposite* of the other `kubeclaw/`-prefixed tools —
   capability hooks are hidden from the model, built-ins are offered to it.
   Both still pass through the grants-and-ceiling intersection unchanged, so
   a built-in is no more reachable than any registry tool: invisibility and
   re-authorisation at step 9 both still apply.
7. Run `on_attachment`, then `on_turn_pre` hooks.
8. LLM call via `LlmProvider`, credentials stamped by the broker.
9. On a tool call: **re-authorize** (grants can change mid-conversation), then
   either call the capability over MCP, or mint a capability token and spawn a
   Job.
10. Stream deltas as `OutboundChunk`; run `on_turn_post`; persist; write audit
    rows.

Conversations are scoped to `(channel_instance, conversation_ref)`. There is no
cross-conversation memory in the coordinator, which bounds content fetched
under a high ceiling from resurfacing in a low-ceiling conversation. Long-term
memory is a capability, and capability access is itself under the ceiling.

### 7.1 Tool latency

A cold Job costs roughly 2–5s warm-node with a pre-pulled digest-pinned image,
and 10s+ on a cold pull, before the tool binary runs. A turn making two or
three sequential tool calls therefore carries seconds of infrastructure
latency. **This is an accepted v2 constraint, not a defect.** The upgrade path
is a warm pod pool claimed per call and destroyed after use; it will not be
built until a real workload demands it.

### 7.2 Failure modes

| Failure | Behaviour |
|---|---|
| Channel disconnects mid-turn | Coordinator buffers; redelivers on reconnect, deduplicated by `turn_id` |
| Job timeout / OOM | Tool error to the model with stderr tail; Job reaped |
| Capability unreachable at connect | Logged, capability's tools omitted from the turn (fail open) |
| Declared hook errors mid-turn | Per §6.3 defaults, by hook kind |
| LLM 429 / overload | Bounded retry with backoff, then a turn error to the channel |
| Tool emits non-JSON on stdout | Tool error; raw output captured in the audit record |

## 8. Administration

The coordinator ships a CLI and a REST API, authenticated by OIDC or local
accounts. **No web UI, ever, in v2.**

> Note (2026-10-15, #81): this applies to the coordinator's own administration surface. A third-party channel adapter may serve its
> own user-facing UI; see the adapter guide, "What an adapter may hold, and may serve".

The install refuses to start without an admin credential configured — v1's
"password unset ⇒ open to everyone" degenerate case does not get to exist.

**Amended 2026-09-12.** M1 contains no coordinator (§11), so there is no
process to host an admin API; the REST surface and the full CLI move to M2
alongside it. The security invariant does **not** move: M1's migrate/seed CLI
requires an explicit admin credential argument and has no default, so there is
never a window in which an install exists with an unset admin password.

## 9. Accepted residual risks

1. **Coordinator compromise** yields use of every credential and control of
   every conversation, but not extraction of any secret (§5), and the
   coordinator is egress-restricted like any other pod (§3.1).
2. **Unverified channel adapters** can impersonate users within their own
   namespace. Bounded by a restricted ceiling (§4.5).
3. **Tool registration** is a privileged action; a registered tool's
   credentials reach every principal permitted to invoke it (§6.4).
4. **Non-brokerable protocols** (Signal, iMessage) keep a local credential,
   declared in the manifest (§5.5).
5. **A long-lived workload's capability token is long-lived** (added M2c, §5.1
   amendment). A channel or capability Deployment's token is minted once by an
   operator and mounted as a Secret, so unlike a tool Job's per-turn token it
   does not expire with the work it serves. It still names only credential ids
   and still carries no secret; revoking it means rotating the broker signing
   key. Acceptable because the token grants no more than the Deployment's
   manifest already declares, and because the alternative — a coordinator that
   provisions and re-provisions Deployments — is a controller this system
   deliberately does not have.

## 10. Non-goals for v2

Federation across clusters; multi-namespace tenancy (a single install spanning namespaces or tenants; **erratum (scenario 8):** several installs, one per tenant and one namespace each, in one cluster are supported, `docs/specs/2026-12-03-v2-multi-install.md`); a web UI; warm tool pools;
transparent TLS interception; cross-conversation memory in the coordinator.

## 11. Milestone 1 — contracts, registry, conformance

Deliverables:

1. `proto/` — channel protocol; JSON Schemas for the tool contract, the
   manifests, and the broker catalog.
2. Postgres schema and migrations for identity, RBAC, registry, audit.
3. `PolicyEngine` with the SQL-backed implementation and the ceiling rule.
4. Broker: catalog loading, token mint/verify with `kid` rotation, one
   credentialled route and one passthrough route.
5. Conformance harnesses — a fake coordinator that drives any channel adapter
   through the protocol, and a tool harness that runs an image against the
   stdin/stdout schema.

The conformance harnesses ship with **real** reference implementations, not
mocks: one HTTP channel adapter and one tool image. Each contract is therefore
exercised by a real counterparty rather than by a test double written against
the same assumptions as the code under test. This is a direct response to v1's
recurring failure mode, where green Helm renders and e2e runs against a
disabled code path concealed a broken default for a long time.

**Amended 2026-09-12.** This paragraph previously also named a fake LLM and
claimed the three together formed "a working vertical slice". That was
incoherent: a vertical slice implies something drives a turn, and the thing
that drives a turn is the coordinator loop — which this same milestone
excludes. M1 therefore validates each contract *in isolation* against a real
counterparty, and does not claim end-to-end turn coverage. The fake LLM and the
turn-level slice move to M2 with the loop.

The honest consequence, stated rather than hidden: in M1 the channel gRPC
contract is exercised only by the conformance harness, and no M1 code resembles
the production consumer that will eventually sit behind it. That risk is
accepted as the cost of the locked contracts-first ordering, and it is the
first thing M2 retires.

**Amended 2026-09-30.** M2's turn loop has since merged, and the
coordinator is now a real production consumer of the channel gRPC
protocol — proven live in `e2e/tests/{turn,matrix,irc,identity}.rs`. The
M1-era risk this paragraph describes no longer holds at HEAD; it was
retired exactly as promised.

## 12. Testing

- **Unit** — policy evaluation (the ceiling rule especially), manifest
  validation, token mint/verify and rotation, catalog matching.
- **Integration** — coordinator against real Postgres, a fake channel, a fake
  job runner and a fake MCP server.
- **End-to-end** — kind or minikube with real Jobs, real NetworkPolicies, a
  real broker, and the restricted resolver. Egress denial is asserted
  positively: a test tool that *tries* to reach a non-catalogued host must
  fail.
- **Conformance** — the two harnesses above, run against every adapter and tool
  image in the registry.

No level is skipped silently. New behaviour needs tests at all three levels; a
bug fix needs a regression test at the level where it surfaced.

Where a level genuinely does not apply in M1, it is named here rather than
omitted:

- **`PolicyEngine` / the ceiling rule has no M1 e2e coverage.** Its only
  end-to-end surface is a coordinator turn deciding which tools are visible,
  and M1 has no turn loop. Covered at unit and integration level in M1;
  e2e coverage lands with the coordinator in M2.
- **The channel gRPC contract has no M1 e2e coverage** for the same reason —
  the reference adapter is exercised by the conformance harness at integration
  level only.
- **The manifest JSON Schemas (§6.4) have no M1 e2e coverage.** Their real
  consumer is the admin API that registers manifests, which ships in M2. They
  are pure validation functions and are covered exhaustively at unit level in
  M1, including rejection cases. The tool *payload* schema (§6.2) is the
  exception: it does have an M1 consumer, the tool conformance harness, and is
  covered at integration level.

  **Amended 2026-09-30.** The admin API this bullet deferred to M2 has
  since shipped (both registry milestone cycles). e2e now does cover
  schema-rejection end to end: `e2e/tests/registry.rs`'s malformed-manifest
  test asserts a `PUT` through `kubeclaw-admin` is rejected with
  `"manifest rejected"`. This bullet's "no M1 e2e coverage" is still true
  of M1 itself, but is no longer true of HEAD.
