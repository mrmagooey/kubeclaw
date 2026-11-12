# KubeClaw v2 — externally-deployed capabilities: workload identity and reach (interface gap G6a)

STATUS: APPROVED — auto-develop round 2 (round 1 rejected, round 2 approved,
2026-10-07). Base: `v2` @ `e485e8ae` (G5c merged). Branch
`feat/workload-identity`. Roadmap: `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`
(G6 row, split by this spec into G6a and G6b). Builds on
`docs/specs/2026-10-02-v2-capability-composition.md` (the workload gateway,
delegation tokens, service principals) and `docs/specs/2026-10-06-v2-background-tasks.md`
(G5b task delegation); it changes none of their wire contracts and adds one
gateway route, one manifest field, one migration and one network-policy clause.

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust
tiers; the broker is the only egress; capabilities are T2), the
capability-composition spec (D5-D9: a capability reaches the LLM only through
the gateway under a delegation token; service mode = `svc:<name>` principal +
epoch), the registry-manifests spec (put-time validation). This spec adds:
a capability installed by its OWN chart in its OWN namespace of the SAME
cluster is first-class, can obtain its gateway credential by exchanging a
Kubernetes ServiceAccount token (no copied secret), and is reachable by the
coordinator through a documented network contract.

## 1. Goal and non-goals

The user: *"For G6, I imagine most capabilities will come with their own helm
chart or manifest that defines the storage they need, I don't think it's
kubeclaws job to manage that. Kubeclaw needs to have the interfaces designed
so that these third party systems can safely be used by channels and other
capabilities, and so that any llm usage required by the capability can run
safely through kubeclaw."* The standing instruction is "keep developing until
all gaps addressed"; the aim is *"ensure that the foundational capabilities
and interfaces are designed so that kubeclaw can support a wide range of
agentic usage, not necessarily that rag is built into the product"*.

**Goal.** A third-party chart installs a capability (Deployment, Service,
ServiceAccount, its own storage, its own egress policy) into its own
namespace. An operator registers one manifest naming that namespace and
ServiceAccount (`workload`). The pod then (1) is dialled by the coordinator
at `<svc>.<ns>.svc.cluster.local`, (2) trades its kubelet-rotated projected
ServiceAccount token for a short-lived service-mode gateway token with one
HTTPS-less POST through the broker, and (3) uses that token exactly as it uses
a hand-minted one today (LLM, embeddings, chat, `/mcp`, task routes), billed
to `svc:<capability>`. KubeClaw manages no storage, no PVC and no
capability Deployment (the user's decision; G6 "storage" is closed).

**G6 decomposition (row 0).** G6a (this spec) = identity and reach: token
exchange, the cross-namespace network contract, endpoint validation, TLS
trust. G6b (next, NOT here) = capability health/readiness plus registry
status, declarative per-capability broker egress and credentials, mTLS, an
admission-enforced "LLM only via the gateway" variant.

**Channels** keep using third-party systems only through capabilities (tools,
hooks, task follow-ups). There is deliberately no channel-to-capability path:
the model/turn is the single policy point. This is documented in the channel
adapter guide, not built.

**Non-goals** (section 22 lists them again): off-cluster and multi-cluster
capabilities (the coordinator's egress policy and `restricted-dns` serve only
in-cluster targets; TokenReview validates only the local cluster's
ServiceAccounts); storage management; capability health/readiness (G6b);
mTLS (G6b); declarative broker egress/credentials for the capability (G6b);
verifying `image` for externally run images; re-validating stored manifests
at load; a per-pod (rather than per-ServiceAccount) identity; per-source rate
limits (the coordinator sees only the broker).

## 2. Decisions (binding: the approved decision log)

Row numbers are the decision log's.

| # | Decision | Section |
|---|----------|---------|
| 0 | **Scope.** G6 is split: G6a = identity and reach for a capability installed by its own chart in its own namespace; G6b = health/readiness + registry status, declarative per-capability broker egress/credentials. Channels stay mediated by capabilities. | 1 |
| 1 | **Where it runs.** Own namespace in the SAME cluster is first-class; the kubeclaw namespace stays as is (legacy); off-cluster and multi-cluster are explicit non-goals. | 1, 22 |
| 2 | **Manifest.** Optional `workload: { namespace, service_account }` (DNS-1123 names). Absent => legacy behaviour (kubeclaw namespace, manual service tokens). | 4 |
| 3 | **Service credential.** Kubernetes ServiceAccount token exchange: projected token with audience `kubeclaw` (recommended `expirationSeconds: 600`) posted to `POST /v1/service-token` through the broker's no-credential `kubeclaw-gateway` passthrough; the route sits OUTSIDE the delegation-auth pipeline. Order: body/size cap, cheap local pre-check (no apiserver call), per-(ns,sa) and global rate limits (in-memory token buckets, 429), TokenReview (`spec.audiences=["kubeclaw"]`; authenticated + audience match + pod-bound), map to the ONE capability, `svc:<cap>` exists and active, return a service-mode delegation (sub `svc:<cap>`'s id, current epoch) with `exp = min(SA token exp, now + 15 min)`. Positive TokenReview results cached by SHA-256 of the token until its exp (bounded LRU 1024). Every exchange and refusal audited. | 7, 8, 10, 14 |
| 4 | **RBAC.** One ClusterRoleBinding of the coordinator ServiceAccount to the built-in `system:auth-delegator`; in `deploy/base` and the e2e overlay. | 13 |
| 5 | **Principal lifecycle.** Registering a manifest with `workload` creates `svc:<cap>` if missing (active, no grants). `(namespace, service_account)` UNIQUE across manifests (refused at put, DB unique index); a dedicated SA per capability is required. REVOCATION = `user disable svc:<cap>` (immediate: the principal check on every gateway request) or removing `workload` from the manifest (exchange refused). `service-token rotate` bumps the epoch and invalidates every token issued so far (forces re-exchange; useful after a token leak, NOT after a workload compromise). `service-token mint` is REFUSED for a capability that declares `workload`; legacy capabilities keep manual mint/rotate unchanged. | 9 |
| 6 | **Endpoint validation (on PUT only).** Scheme http or https; with `workload` the host must be EXACTLY `<svc>.<workload.namespace>.svc.cluster.local` (label-wise, any port and path); without `workload` today's behaviour stays. | 5 |
| 7 | **TLS.** Optional `KUBECLAW_CAPABILITY_CA_BUNDLE` (PEM path; unreadable or invalid => coordinator startup fails) added as extra roots to the capability HTTP client; hostname verification always on; http stays allowed for in-cluster FQDNs (accepted risk, PROJECT-STATE); mTLS deferred to G6b. | 11 |
| 8 | **Network contract.** The operator labels a capability namespace `kubeclaw.io/capability-namespace: "true"`; `deploy/base` coordinator-egress gains ONE clause (pods `kubeclaw.io/role: capability` in labelled namespaces); no broker ingress change; the namespace is a trust boundary; KubeClaw ships a reference NetworkPolicy for the capability namespace; outside the kubeclaw namespace KubeClaw's workload egress policy does NOT apply (stated plainly). | 12 |
| 9 | **What the capability may call** is unchanged: gateway routes via the broker under service-mode or in-turn/task delegations, the service principal's grants and the manifest's `uses`; quota buckets as today. | 8 |
| 10 | **Channels and third-party systems:** no new channel-to-capability path; documented. | 19 |
| 11 | **Tests** at three levels. | 17 |
| 12 | **Docs.** | 19 |
| 13 | **Not covered here:** broker workload tokens for catalog credentials stay hand-minted (G6b); `restricted-dns` already resolves `<svc>.<ns>.svc.cluster.local` for every namespace (verified: Corefile `kubernetes cluster.local` plugin + cluster-wide ClusterRole `kubeclaw-restricted-dns`), no forward needed. | 12, 20 |

Round-2 clarifications (binding, folded in where they apply):

| # | Clarification | Where |
|---|---------------|-------|
| (a) | The SA token travels in the JSON body `{"token": "..."}` because the broker strips `Authorization` on every route (`strip_inbound_auth_headers`, `crates/broker/src/proxy.rs:838`). No per-source limits (the coordinator sees only the broker). | 7, 10 |
| (b) | The per-(ns,sa) bucket is charged on FAILED exchanges only; successes have their own allowance; the global limit stays. | 10 |
| (c) | A deleted pod's SA token stays exchangeable until its `exp` (at most 600 s with the documented snippet): risk R213. Test: disable after a cached success => the next exchange is refused. | 10, 17, 20 |
| (d) | Adding `workload` to an existing manifest BUMPS the service principal's epoch (revokes any manually minted token). | 9 |
| (e) | G5b tasks keep working: task delegations have their own ttl; the capability re-exchanges for `/complete` and `/delegation` calls; `rotate`/`disable` also kill outstanding task delegations (existing behaviour). | 8 |
| (f) | `(namespace, service_account)` uniqueness is a DB unique index. | 6 |
| (g) | Minimum Kubernetes 1.22 (bound ServiceAccount tokens); a missing pod-bound claim => refused, never skipped; the e2e overlay gets the auth-delegator ClusterRoleBinding. | 7, 13 |
| (h) | PROJECT-STATE notes: `image` unverified for externally run images; broker workload tokens for catalog credentials stay hand-minted (G6b); validation is put-only; the reference NetworkPolicy is advisory unless applied. | 20 |
| PLAN TASK 1 | Harness follow-up from G5c: e2e support code pins the `kubeclaw-v2` context for every `kubectl`/`minikube` call. | 18 |

Details the decision log left open, each marked **(spec decision)** where it
appears (all conservative, consistent with existing code):

| # | Spec decision |
|---|---------------|
| SD1 | The route is `POST /v1/service-token` on the gateway listener (9003); through the broker its URL is `http://broker.<ns>.svc.cluster.local:8443/kubeclaw-gateway/v1/service-token`. Method other than POST => the existing 405 shape. |
| SD2 | A new error `Reason` family (section 7.5) with fixed texts; every pre-authentication failure of the token itself returns ONE uniform body (`invalid_workload_token`), the specific cause lives only in the audit row and the coordinator log. |
| SD3 | Rate-limit numbers, cache bound and the 16 KiB body cap are code constants, not environment variables (YAGNI); every limiter takes an injected clock for tests. |
| SD4 | `workload.namespace` equal to the coordinator's own namespace is refused at put (the `coordinator`, `broker` and `restricted-dns` ServiceAccounts live there). `AdminState` gains the namespace (`KUBECLAW_NAMESPACE`, already read). |
| SD5 | The scheme rule (http/https) applies to every put, workload or not; the host rule and the userinfo ban only to `workload` manifests. A pre-existing stored endpoint is never re-validated. |
| SD6 | The epoch is bumped whenever the stored `(namespace, service_account)` pair CHANGES in any way (absent->set, set->different, set->absent), atomically with the manifest write; the decision log required it only for absent->set. |
| SD7 | `service-token rotate` on a workload capability bumps the epoch and returns `{"rotated": true, "epoch": N}` with NO token (one credential path); the admin CLI prints a one-line notice instead of a token. |
| SD8 | Put on a capability whose `svc:<cap>` is `disabled` leaves it disabled and returns a warning (an operator must `user enable` it); exchange then answers `principal_disabled`. |
| SD9 | Audit: unauthenticated refusals are written at most once per minute per `(resource, reason)` (as `ProbeLimiter` does); rows after a verified TokenReview are always written. The success row's `via` is `workload:<ns>/<sa>` (apiserver-verified); refusal rows before verification carry `via` NULL. |
| SD10 | A token with fewer than 5 s left is refused (the minted credential would be unusable). |
| SD11 | TokenReview timeout 5 s; an apiserver error is `503 token_review_unavailable`, never cached and never charged to any bucket. |
| SD12 | The `HttpMcpClient` is built ONCE in `main` and shared with the gateway state (`with_capabilities`), so the CA bundle applies to both the turn loop and `/mcp` callee dials. An empty bundle (zero certificates) is a startup failure. |
| SD13 | New reference vehicle `reference/capability-external` for e2e (throwaway, per "reference adapters are vehicles"). |
| SD14 | `kustomize` rewrites the ClusterRoleBinding subject namespace like the existing `kubeclaw-restricted-dns` binding; the e2e overlay renames the binding `-e2e` (cluster-scoped name collision) exactly as it does for the DNS bindings. |

## 3. User-visible behaviour

Operator, once per capability install:

```
kubectl label namespace acme-docs kubeclaw.io/capability-namespace=true
kubeclaw-admin registry put capability --file docs-index.json
kubeclaw-admin role put ... ; kubeclaw-admin binding create --subject svc:docs_index ...
```

`docs-index.json`:

```json
{
  "name": "docs_index",
  "image": "registry.example/docs-index@sha256:…",
  "endpoint": "http://docs-index.acme-docs.svc.cluster.local:8080/mcp",
  "credentials": [], "hooks": [],
  "uses": { "llm": true, "embeddings": true },
  "workload": { "namespace": "acme-docs", "service_account": "docs-index" }
}
```

1. `put` validates the shape, the endpoint host against `workload.namespace`,
   the uniqueness of `(acme-docs, docs-index)`, then stores the manifest,
   creates `svc:docs_index` if missing (active, no grants, default buckets),
   and bumps its epoch if the pair is new or changed.
2. The chart's pod mounts a projected token (audience `kubeclaw`, 600 s) and
   POSTs it to the exchange route through the broker. The reply is
   `{"token": "<delegation>", "expires_in": 900, "expires_at": 1790000000}`.
   The pod calls `/kubeclaw-gateway/v1/messages` etc. with that token in
   `x-api-key` or `x-kubeclaw-delegation`, unchanged.
3. The coordinator dials the capability across namespaces (the label opens
   its egress); the capability's own reference NetworkPolicy lets only the
   coordinator in and only the broker and cluster DNS out.
4. Revocation: `kubeclaw-admin user disable svc:docs_index` (immediate),
   or re-`put` without `workload` (exchange refused; epoch bumped so already
   exchanged tokens die too). `capability service-token rotate docs_index`
   forces every pod to re-exchange (and ends outstanding task delegations);
   it does NOT lock out a compromised workload, which simply re-exchanges.
5. `kubeclaw-admin capability service-token mint docs_index` is refused:
   `409 capability "docs_index" declares workload identity; obtain the service
   token by exchange, or remove "workload" from the manifest to use manual
   tokens`.

A capability WITHOUT `workload` behaves exactly as before (same namespace,
manual `mint`/`rotate`).

## 4. The manifest

`crates/proto/schemas/manifest-capability.schema.json` gains one optional
property (`additionalProperties: false` stays on the root; `required` is
unchanged, so a manifest without it validates and legacy rows are untouched):

```json
"workload": {
  "type": "object", "additionalProperties": false,
  "required": ["namespace", "service_account"],
  "properties": {
    "namespace": {
      "type": "string", "maxLength": 63,
      "pattern": "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$"
    },
    "service_account": {
      "type": "string", "maxLength": 253,
      "pattern": "^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$"
    }
  }
}
```

`namespace` is a DNS-1123 label, `service_account` a DNS-1123 subdomain
(Kubernetes' own rules); neither can contain `:`, so the TokenReview username
`system:serviceaccount:<ns>:<sa>` parses unambiguously (section 7.3).

Rust: `kubeclaw_store::registry::CapabilityManifest` gains
`#[serde(default, skip_serializing_if = "Option::is_none")] pub workload:
Option<WorkloadDecl>` with `WorkloadDecl { namespace, service_account }`
(`Debug, Clone, PartialEq, Eq, Serialize, Deserialize`). `get_capability`,
`list_capabilities` and `CAPABILITY_COLUMNS`/`CapabilityRow` carry the two new
columns; `kubeclaw-admin registry get capability` therefore round-trips it.
`put` is a FULL replace: a manifest without `workload` removes a stored one
(section 9).

Semantic checks in `validate_capability_manifest` (after the schema, in this
order, each a `400` with the message shown):

1. existing checks unchanged (reserved name, credentials, hooks, `uses`
   names, `identity_claims`);
2. `endpoint` rules (section 5);
3. **(spec decision SD4)** `workload.namespace == state.kubeclaw_namespace`
   => `workload.namespace must not be the kubeclaw namespace "<ns>"; a
   capability that runs there uses the legacy manual service-token path`.

`refuse_unregistered_uses` and `put_capability` run afterwards. A duplicate
`(namespace, service_account)` is `409` (section 6.3).

## 5. Endpoint validation (on PUT only)

Pure function `validation::endpoint_errors(endpoint: &str, workload:
Option<&WorkloadDecl>) -> Vec<String>`, no I/O, run by `put_capability_route`
only. A stored manifest is NEVER re-validated at load or by `get`/`list`
(R216). The parse uses `reqwest::Url` (the `url` crate, already linked).

Algorithm (all steps; return every failing message):

1. `Url::parse(endpoint)` fails => `endpoint is not a valid URL`.
2. `scheme` not `http` and not `https` => `endpoint scheme must be http or
   https, got "<scheme>"` (applies to every put, **spec decision SD5**).
3. If `workload` is `None`: stop. Today's behaviour stays (any host).
4. `url.username() != ""` or `url.password().is_some()` => `endpoint must not
   contain userinfo`.
5. `url.host()` is not `Host::Domain(d)` (an IP literal or none) => `endpoint
   host must be the service's DNS name, not an IP address`.
6. `d` (already lower-cased by the parser) is split on `.`; it must have
   EXACTLY 5 labels and match, label by label:
   `[svc, ns, "svc", "cluster", "local"]` where
   * `svc` is a DNS-1123 label (1..=63 of `[a-z0-9-]`, not starting or
     ending with `-`),
   * `ns` equals `workload.namespace`,
   * the last three are the literals `svc`, `cluster`, `local`.
   Anything else (short names `x.ns.svc` or `x`, a trailing dot, extra labels
   such as `x.ns.svc.cluster.local.attacker.example`, a different namespace,
   `ns.svc.cluster.local` with no service label, an empty label) =>
   `endpoint host must be exactly <service>.<workload.namespace>.svc.cluster.local
   (got "<d>")`. Rationale: the coordinator's `dnsConfig` has no search
   domains (`deploy/base/coordinator.yaml`: `nameservers: ["10.96.0.53"]`), so
   short names do not resolve; and a suffix match is spoofable.
7. Port (any, including none) and path/query (any) are accepted.

Label-wise parsing is a new helper next to the existing suffix test, **not**
a change to it: `kubeclaw_broker::dns_filter::cluster_local_service_parts(host:
&str) -> Option<(&str, &str)>` returns `(service, namespace)` only for
exactly `<service>.<namespace>.svc.cluster.local` (5 labels, each non-empty,
`service`/`namespace` DNS-1123 labels), re-exported from the broker crate root
(`pub use dns_filter::cluster_local_service_parts`). `is_cluster_local_exempt`
(`dns_filter.rs:50`, `host.ends_with(".svc.cluster.local")`) is unchanged; the
broker's behaviour does not move. The coordinator's `endpoint_errors` calls
the helper and then compares the namespace.

The legacy path: `http://capability-echo:8080/mcp` (the e2e reference) has no
`workload` and is accepted exactly as today. No already-registered legacy
endpoint is touched.

## 6. Data model — migration `crates/store/migrations/0031_workload_identity.sql`

Next number verified: `0030_background_jobs.sql` is the highest in the
worktree. Additive, nullable, no backfill:

```sql
-- G6a workload identity (docs/specs/2026-10-07-v2-workload-identity.md §6).
ALTER TABLE capability_manifest
  ADD COLUMN workload_namespace       TEXT,
  ADD COLUMN workload_service_account TEXT,
  ADD CONSTRAINT capability_workload_both_or_neither CHECK (
    (workload_namespace IS NULL) = (workload_service_account IS NULL)),
  ADD CONSTRAINT capability_workload_namespace_shape CHECK (
    workload_namespace IS NULL OR (char_length(workload_namespace) <= 63
      AND workload_namespace ~ '^[a-z0-9]([-a-z0-9]*[a-z0-9])?$')),
  ADD CONSTRAINT capability_workload_sa_shape CHECK (
    workload_service_account IS NULL OR (char_length(workload_service_account) <= 253
      AND workload_service_account ~ '^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$'));

-- Race-safe uniqueness (round-2 (f)); the exchange lookup is the same index.
CREATE UNIQUE INDEX capability_manifest_workload_idx
  ON capability_manifest (workload_namespace, workload_service_account)
  WHERE workload_namespace IS NOT NULL;
```

6.1 Locking: `ALTER TABLE` takes a brief ACCESS EXCLUSIVE lock on a tiny table
(one row per capability); the index build is trivial. Existing rows satisfy
every CHECK (both columns NULL).

6.2 `put_capability` (store, one transaction, under the existing per-name
advisory lock `capability:<name>`):

1. read the old row's `(credentials, identity_claims, workload_namespace,
   workload_service_account)` (the lock prevents a concurrent put of the SAME
   name);
2. upsert with the two new columns;
3. if the workload pair changed (old != new, including absent<->set; **SD6**)
   and a service principal `svc:<name>` exists (`kind = 'service'`): `UPDATE
   "user" SET token_epoch = token_epoch + 1` (same SQL as
   `rotate_service_token_epoch`);
4. if the new manifest has `workload` and the principal is missing: insert it
   exactly as `create_service_principal` does (`status 'active'`,
   `kind 'service'`, `ON CONFLICT (username) DO NOTHING`), so a crash cannot
   leave a workload manifest without its principal;
5. commit. `PutOutcome` is unchanged in shape; a pure
   `workload_change_requires_epoch_bump(old: Option<&WorkloadDecl>, new:
   Option<&WorkloadDecl>) -> bool` is unit-tested.

6.3 Duplicate pair: Postgres `23505` on `capability_manifest_workload_idx`
(two DIFFERENT capabilities racing the same pair, which the per-name lock does
not serialise) is mapped to a downcastable `kubeclaw_store::registry::
WorkloadTaken` error; `put_capability_route` answers `409 workload
(namespace, service_account) is already declared by another capability; use a
dedicated ServiceAccount per capability`. The same check therefore holds
sequentially and concurrently (test: 16 concurrent puts of the same pair under
different names => exactly one 201, fifteen 409).

6.4 The route, after a successful put with `workload`, calls the existing
`ensure_default_buckets` (60 `llm_call`/`tool_invocation`/`embedding_call`,
refill 60/h; no bucket = unmetered, so the registration path must not leave
the principal unmetered). The helper moves from `service_token_routes.rs` to a
shared `admin::service_principal` module; the mint route's behaviour is
unchanged. A failure here is `500`; the manifest is stored and an idempotent
re-put repairs it.

6.5 Delete: `delete_capability_route` already retires the principal (epoch
bump, disable, bindings deleted, `retire_service_principal`); deleting the row
frees the unique index. Re-registering the same name later finds the principal
`disabled` (SD8): the put response carries `{"warnings": ["service principal
svc:<name> is disabled; run `kubeclaw-admin user enable svc:<name>` before the
capability can exchange"]}` via the existing `put_response` warnings channel.

## 7. The exchange route

New module `crates/coordinator/src/gateway/exchange.rs` (handler, pre-check,
limiter, cache) and `crates/coordinator/src/gateway/token_review.rs` (the
reviewer seam). The router gains exactly:

```rust
.route("/v1/service-token", post(exchange::handler).fallback(method_not_allowed))
```

and the router doc comment lists it. The handler does **not** call
`authenticate`, `admit_session` or `admit_target`: there is no delegation
token yet. It is a separate authentication path, by design (decision 3).

Reachability: a workload pod has no broker credential, but the `kubeclaw-gateway`
catalog entry has no `credential_ref`, so `Entry::auth_required()` is false and
the broker proxies without a token (verified: `catalog.rs:274`). The broker
strips `Authorization` and the token header from every proxied request
(`strip_inbound_auth_headers`), which is why the SA token travels in the JSON
body (round-2 (a)). Path through the broker:
`POST http://broker.<ns>.svc.cluster.local:8443/kubeclaw-gateway/v1/service-token`.

### 7.1 Request

`POST`, body `{"token": "<projected ServiceAccount JWT>"}`; `Content-Type` is
not required. Body cap `EXCHANGE_BODY_CAP_BYTES = 16 * 1024` (**SD3**; a bound
ServiceAccount JWT is about 1-2 KiB). The body must be a JSON object with
EXACTLY the key `token` (a string, 1..=8192 bytes); a duplicate key
(`wire::has_duplicate_top_level_key`), an extra key, a non-object, a missing
or non-string `token` is `400 invalid_request_error: the body must be {"token":
"<service account token>"}`.

### 7.2 Response (200)

```json
{ "token": "<delegation JWT>", "expires_in": 900, "expires_at": 1790000000 }
```

Headers: `Content-Type: application/json`, `Cache-Control: no-store`.
`expires_in` = the whole seconds the token is valid for (`ttl`), `expires_at`
= `now_unix + expires_in` (the same instant `mint_delegation` encodes as
`exp`; `expiry_secs` is `now + ttl`, whole seconds). The token is never
logged.

### 7.3 Order of checks (each failure ends the request; no later step runs)

| # | Step | Failure => |
|---|------|------------|
| 0 | `GatewayState.token_reviewer` is `None` (not wired: a test or a stripped build) | `404 operation_not_configured` (existing `Reason::OperationNotConfigured`) |
| 1 | In-flight permit (`state.permits.try_acquire_owned`, the same 64-permit semaphore as every route) | `429 concurrency_cap` |
| 2 | Capped body read (`read_capped_body_with`, 16 KiB, `state.body_read_timeout` 30 s) | `413 request_too_large` / `408 request_timeout` / `400 invalid_request_error: the request body could not be read` |
| 3 | Parse (section 7.1) | `400 invalid_request_error` |
| 4 | **Pre-check, no apiserver call** (7.4) | `401 invalid_workload_token` |
| 5 | Registered-workload lookup (indexed point query on `capability_manifest_workload_idx`, bounded by the 64 permits) | not registered => `401 invalid_workload_token` (audit `precheck_unregistered_workload`, resource `service-token:unknown`); DB error => `500 internal_error` |
| 6 | **Rate limits** (section 10): per-(ns,sa) failure bucket, per-(ns,sa) success allowance | `429 exchange_rate_limited` + `Retry-After` |
| 7 | **Cache** lookup by `SHA-256(token)` (section 10.3). Hit and `exp > now` => skip 8-9 | |
| 8 | Global TokenReview bucket (section 10.1) | `429 exchange_rate_limited` |
| 9 | **TokenReview** (7.6) and validation of its answer | apiserver error/timeout => `503 token_review_unavailable`; any validation failure => `401 invalid_workload_token` (charges the failure bucket) |
| 10 | **Mapping** (7.7): `(ns,sa)` => exactly one capability and its principal | 0 rows => `401 invalid_workload_token` (charge); 2 rows => `500 internal_error` (`mapping_ambiguous`, error log); principal absent or `status != 'active'` => `403 principal_disabled` (charge) |
| 11 | Mint (section 8), charge the success allowance, audit `exchanged`, `200` | mint failure => `500 internal_error` |

7.4 **Pre-check** (pure function `precheck(token: &str, now: i64) ->
Result<Claimed, PrecheckError>`; the signature is NOT verified, TokenReview is
the authority; this step only refuses junk cheaply and decides whether the
apiserver is worth asking):

* three `.`-separated base64url segments, each non-empty; header and payload
  decode (no padding) and the payload is a JSON object; total length is
  already capped by the body;
* `aud` is the string `kubeclaw` or an array containing the string `kubeclaw`
  (array of strings; any non-string element => malformed);
* `exp` present, an integer, `exp > now` and `exp - now >= 5` (**SD10**; zero
  leeway);
* `sub` is a string of the form `system:serviceaccount:<ns>:<sa>` with exactly
  four `:`-separated parts, non-empty `<ns>` and `<sa>` that each satisfy the
  schema patterns of section 4 (so the later registered lookup cannot be fed
  an oversized or odd key);
* `alg` is not inspected and a token with `alg: none` simply fails TokenReview
  (the apiserver rejects it); the unverified payload is never used for any
  decision other than "worth asking" and the bucket key.

Failure => `401 invalid_workload_token`, audit resource `service-token:unknown`
(SD9) with reason `precheck_malformed | precheck_audience | precheck_expired |
precheck_subject`; never an apiserver call.

7.5 **Refusals: exact status and text.** New `Reason` variants in
`gateway/error.rs` (the match in `parts()` and `openai_type()` is total, so
each picks a type; the exchange renders the Anthropic shape):

| Variant | Status | `error.type` | Message (fixed, no detail) |
|---------|--------|--------------|----------------------------|
| `InvalidWorkloadToken` | 401 | `authentication_error` | `invalid_workload_token: the workload token was not accepted` |
| `ExchangeRateLimited { retry_after_secs }` | 429 | `rate_limit_error` | `exchange_rate_limited: too many exchange attempts; see retry-after` (with `Retry-After`) |
| `TokenReviewUnavailable` | 503 | `api_error` | `token_review_unavailable: the cluster could not verify the token; retry (never succeeds when KUBECLAW_JOB_RUNNER=none)` |

Reused unchanged: `ConcurrencyCap`, `BodyTooLarge`, `BodyReadTimeout`,
`InvalidRequest(..)`, `PrincipalDisabled` (403 `principal_disabled: the
principal behind this token is disabled`), `Internal`, `OperationNotConfigured`,
`MethodNotAllowed`. `openai_type`: `InvalidWorkloadToken => authentication_error`,
`ExchangeRateLimited => rate_limit_error`, `TokenReviewUnavailable =>
server_error`. A missing/disabled principal and a not-yet-registered
mapping share the existing texts on purpose: the caller has authenticated as a
real SA, so `principal_disabled` is not an oracle; every earlier failure is the
one uniform `invalid_workload_token` (SD2).

7.6 **TokenReview** (`TokenReviewer` trait, `async fn review(&self, token:
&str) -> anyhow::Result<ReviewOutcome>`; `K8sTokenReviewer` wraps the
coordinator's existing `kube::Client`; `FakeTokenReviewer` for tests, public
like `FakeCapability`).

Dependencies verified: `crates/coordinator/Cargo.toml` already has `kube =
{ version = "0.95", default-features = false, features = ["client",
"rustls-tls", "ws"] }` and `k8s-openapi = { version = "0.23", features =
["latest"] }` (Cargo.lock: k8s-openapi 0.23.0). `k8s_openapi::api::authentication::v1::TokenReview`
exists in 0.23.0 (`TokenReviewSpec { token, audiences }`, `TokenReviewStatus {
authenticated, audiences, error, user: UserInfo { username, extra, .. } }`),
with `type Scope = ClusterResourceScope`, so `kube::Api::<TokenReview>::all(client)
.create(&PostParams::default(), &review)` works with no new dependency and no
Cargo feature change. The `kube::Client` is the one `main` already builds
(`Client::try_default`, `kubeclaw-coordinator.rs:428`); it is cloned into the
reviewer.

Request: `spec.token = <token>`, `spec.audiences = ["kubeclaw"]`, 5 s timeout
(SD11). Validation of the answer, ALL required (a failed one is
`401 invalid_workload_token`, audit reason in parentheses):

1. `status.error` absent/empty and `status.authenticated == Some(true)`
   (`review_unauthenticated`);
2. `status.audiences` contains `"kubeclaw"` (a reviewer that ignored
   `spec.audiences` and returned an empty list is refused; the apiserver
   documents that a client setting `spec.audiences` must check this)
   (`review_audience`);
3. `status.user.username == "system:serviceaccount:<ns>:<sa>"` and it equals the
   pre-check's claimed `sub` exactly (`review_subject_mismatch`);
4. `status.user.extra["authentication.kubernetes.io/pod-name"]` is present with
   a non-empty first value (`review_not_pod_bound`). Round-2 (g): a missing
   claim is refused, never skipped. This rejects legacy long-lived Secret
   tokens and `kubectl create token` without `--bound-object-kind=Pod`.

7.7 **Mapping.** One query:

```sql
SELECT c.name, u.id, u.status, u.token_epoch
  FROM capability_manifest c
  LEFT JOIN "user" u ON u.username = 'svc:' || c.name AND u.kind = 'service'
 WHERE c.workload_namespace = $1 AND c.workload_service_account = $2
 LIMIT 2
```

Classified by a pure function `classify_mapping(rows) -> Mapped | None |
Ambiguous`. `Ambiguous` cannot occur while the unique index exists; it is a
defence against an operator dropping it and fails closed (`500`, error log,
audit `mapping_ambiguous`). The mapping uses the TokenReview-verified `(ns,sa)`
(not the unverified claim; they are equal by 7.6 step 3).

7.8 A **cached** positive review skips steps 8-9 only. Steps 10-11 (mapping,
principal active, epoch) ALWAYS run against the live database, so a disabled
principal or a removed `workload` is honoured on the very next exchange even
for a cached token (round-2 clarification (c) test).

## 8. The issued token

Exactly the claims `service_token_routes::mint` builds today, via
`keyring.mint_delegation`:

```rust
DelegationClaims {
    sub: <svc principal id>.to_string(),
    via: format!("capability:{capability}"),
    mode: DelegationMode::Service,
    turn_id: None, channel_instance: None, conversation_ref: None,
    depth: 1,
    epoch: Some(<token_epoch read in step 10>),
    task_id: None,
}
```

`ttl = min(sa_exp - now, 15 min)` in whole seconds (`EXCHANGE_MAX_TTL = 900
s`), so `exp = min(SA token exp, now + 15 min)`. The pre-check guarantees
`sa_exp - now >= 5`. The `exp` is bounded by the SA token's own `exp` because
it is a credential derived from it: the kubelet's rotation cadence (a projected
token is refreshed at 80% of its lifetime) re-exchanges before expiry.

Because it is an ordinary service-mode delegation, the existing gateway
`DelegationMode::Service` arm (`gateway/mod.rs:704`) applies on EVERY request:
`kind = 'service'`, `status = 'active'`, `claims.epoch >= token_epoch`. No
gateway code changes. It works on `/v1/messages`, `/v1/embeddings`,
`/v1/chat/completions`, `/mcp` (under `uses.capabilities`), and, for G5b,
`POST /v1/tasks/:external_id/complete` and `/delegation`.

Round-2 (e): G5b task delegations are minted separately (task-mode, their own
ttl up to the task deadline, carrying the service epoch) and keep working;
only the capability's own calls to `/complete` and `/delegation` need a fresh
service token, so the capability re-exchanges (same projected token, kubelet
rotated) on a `401`, or shortly before `expires_at`. `rotate` or `user
disable` also ends outstanding task delegations (the existing Task-mode
service-principal check at `gateway/mod.rs:660-700`).

Default quota: `svc:<cap>` has the default buckets created at registration
(6.4). Grants: none by default; the operator binds a role to `svc:<cap>` as
today (INSTALL.md service-token section). `uses` of the manifest bounds what
the principal may do (`admit_target` step 6, unchanged).

## 9. Service principal lifecycle

| Event | Effect |
|-------|--------|
| `put` with `workload`, principal missing | principal created (active, no grants, default buckets) in the put transaction |
| `put` with `workload`, principal exists and the pair is new or changed | epoch bumped (round-2 (d), **SD6**): any manually minted token, and any exchanged token for the OLD binding, is revoked |
| `put` with `workload`, same pair as before | no epoch change (re-puts are idempotent; changing `uses`/`endpoint` does not log pods out) |
| `put` WITHOUT `workload`, row had one | `workload` removed: exchange refused (no mapping), epoch bumped (SD6), manual `mint` re-enabled by the normal rules |
| `put` with `workload`, principal `disabled` | stays disabled; warning in the response (SD8) |
| `capability delete` | existing: principal retired (epoch bump, disabled, bindings removed); the unique index slot is freed |
| `user disable svc:<cap>` | immediate: every gateway request (`Service` arm) and every exchange (step 10) is refused |
| `capability service-token mint <cap>` | `409` for a `workload` capability (message in section 3); unchanged for legacy. Implemented in `mint_service_token_route` after the existing 404 check, using the manifest already loaded there |
| `capability service-token rotate <cap>` | bumps the epoch (existing); for a `workload` capability returns `200 {"rotated": true, "epoch": N}` with no token (SD7). The admin CLI prints `rotated svc:<cap> to epoch N; the workload re-exchanges for a fresh token` and writes no credential file |

Honest revocation story (also the documentation text): the credential is the
ServiceAccount, not a stored secret. `rotate` invalidates tokens issued so far
and forces re-exchange; a compromised workload re-exchanges immediately, so
`rotate` is not revocation. To cut a workload off: `user disable svc:<cap>`
(immediate), or remove `workload` (new exchanges refused, epoch bumped), or
delete/replace the ServiceAccount in its namespace (new TokenReviews fail;
already-cached reviews live until the SA token's `exp`, at most 600 s, R213).

Identity is per ServiceAccount, not per pod: every pod running under that SA
IS the capability, and anyone able to `create serviceaccounts/token` for it or
to run a pod under it in the capability namespace can act as it. A DEDICATED
ServiceAccount per capability is therefore a requirement (the unique index
enforces one capability per pair; the docs require that no other workload
uses the SA).

## 10. Rate limits, cache and abuse controls

All state is in memory in `GatewayState` (single coordinator replica is an
existing invariant; a restart resets it, R218). Numbers are constants (**SD3**).

### 10.1 Token buckets

`TokenBucket { capacity, refill_per_sec }`, `try_take(now) -> Result<(),
Duration>` (the `Err` is the wait until one token exists; `Retry-After` is its
ceiling in whole seconds, minimum 1). Keys of the per-(ns,sa) maps are ONLY
pairs that passed step 5 (registered), so the maps are bounded by the number
of registered workloads; each map is additionally capped at 1024 keys with
eviction of full (idle) buckets, and a still-full map refuses `429`, exactly
the `ProbeLimiter` discipline (`gateway/tasks.rs`).

| Bucket | Key | Capacity | Refill | Charged when | Gate |
|--------|-----|----------|--------|--------------|------|
| failure | `(ns, sa)` | 10 | 10/min (1 per 6 s) | an exchange FAILS after step 5 (401/403 at steps 9-10); NOT on 429 or 503 | step 6: refused `429` only when empty AND the token is not a cache hit |
| success | `(ns, sa)` | 20 | 20/min | an exchange SUCCEEDS (step 11) | step 6: refused `429` when empty |
| global TokenReview | none | 50 | 10/s | every actual TokenReview call (a cache MISS reaching step 9) | step 8: refused `429` when empty |

Round-2 (b): the per-(ns,sa) key comes from an UNVERIFIED `sub`; charging only
failures means a forger can only drain the failure bucket of a pair it names,
never the success allowance the legitimate pod uses. The cache-hit exemption
(10.3) means a pod whose current token was already verified is not blocked by a
drained failure bucket. A pod presenting a NEW projected token during a
sustained forged flood against its own pair can see `429`s until the flood
slows; the kubelet refreshes at 80% of 600 s so the old exchanged token
(15 min) normally outlives the gap, and the SDK retries with the `Retry-After`.
This residual (anyone who can reach the broker can forge the claim) is R214; the
fix is a broker ingress policy, which is out of scope (the broker has none
today; adding one would default-deny existing callers).

No per-source limit exists (round-2 (a)): the coordinator sees only the
broker.

### 10.2 Local pre-check before the apiserver

Section 7.4. An unregistered or malformed claim never costs a TokenReview and
never creates a limiter key.

### 10.3 Positive-review cache

`ReviewCache`: `HashMap<[u8; 32], CachedReview>` guarded by a `Mutex`, key =
`SHA-256(token)` (the token itself is never stored), value = `{ username,
exp }` where `exp` is the JWT `exp` already authenticated by the apiserver.
Bound `REVIEW_CACHE_MAX = 1024` with least-recently-used eviction (an access
counter and an O(n) scan on insert at the bound: n is 1024 and inserts are
rate-limited). An entry is valid while `exp > now`; an expired entry is removed
on lookup. Only POSITIVE, fully-validated reviews are stored (never failures:
no negative cache, which would let an attacker pin a legitimate pod's token as
bad). The cache stores authenticity of the TOKEN only; the mapping, the
principal status and the epoch are evaluated after it on every exchange (7.8).

## 11. TLS for capability endpoints

New optional environment variable `KUBECLAW_CAPABILITY_CA_BUNDLE`: a path to a
PEM file with one or more CA certificates.

* Read once in `main`, before any listener binds. Unset => exactly today's
  client. Set but the path is unreadable, the file is not valid PEM, or it
  yields ZERO certificates (`reqwest::Certificate::from_pem_bundle`, reqwest
  0.12.28 verified) => the coordinator **fails to start** with an error naming
  the variable and path (never ignored, never a silent fallback to system roots
  only).
* Each certificate is added with `ClientBuilder::add_root_certificate` to the
  `HttpMcpClient` (`capability/mcp.rs`): `HttpMcpClient::new(timeout)` is kept
  for tests; a new `HttpMcpClient::with_extra_roots(timeout, Vec<Certificate>)`
  builds the client. Built-in roots stay enabled (extra, not replacement).
* Hostname verification stays ON (reqwest's default); there is no
  `danger_accept_invalid_*` anywhere and no pin. An `https` endpoint therefore
  needs a certificate valid for `<svc>.<ns>.svc.cluster.local`.
* **SD12:** `main` builds the client ONCE (today it is built twice: once in
  `main`, once inside `GatewayState::try_new`) and passes the same
  `Arc<dyn CapabilityClient>` to the gateway with `.with_capabilities(..)`,
  so `/mcp` callee dials and turn-loop dials trust the same roots.
* A single bundle is global: any listed CA can vouch for any capability host
  (documented; per-capability trust is G6b with mTLS).
* `http` stays allowed for in-cluster FQDNs. Accepted risk R212: the identity
  JWT (60 s, audience = capability name) and the delegation token (35 s,
  audience `kubeclaw-gateway`) cross the cluster network in the clear; their
  short lives and audience binding bound a captured token. Recorded in
  PROJECT-STATE.

New dependencies: none for production. Tests add `rcgen` and `tokio-rustls`
as `dev-dependencies` of `kubeclaw-coordinator` for a generated CA and an https
fixture server (`tokio-rustls` is already in the lockfile via `sqlx`); if
`rcgen` cannot be resolved offline, the plan commits two fixture PEMs under
`crates/coordinator/tests/fixtures/ca/` with the generation command in a test
comment.

## 12. Network contract

### 12.1 Operator steps

1. Label the capability namespace: `kubectl label namespace <capns>
   kubeclaw.io/capability-namespace=true`.
2. The chart's capability pods carry `kubeclaw.io/role: capability` (what the
   coordinator clause selects) and run under the dedicated ServiceAccount named
   in the manifest.
3. Apply the reference NetworkPolicy (12.3) in the capability namespace and
   add the chart's own storage egress.

### 12.2 `deploy/base/coordinator.yaml`, policy `coordinator-egress`

The existing clause

```yaml
    - to:
        - podSelector:
            matchLabels:
              kubeclaw.io/role: capability
```

becomes ONE rule with two peers (a list of peers under one `to` is an OR; the
second peer is namespaceSelector AND podSelector):

```yaml
    - to:
        - podSelector:
            matchLabels:
              kubeclaw.io/role: capability
        - namespaceSelector:
            matchLabels:
              kubeclaw.io/capability-namespace: "true"
          podSelector:
            matchLabels:
              kubeclaw.io/role: capability
```

Any port, as the same-namespace peer already is. The `e2e` overlay inherits it
(no patch). No other `deploy/base` NetworkPolicy changes:

* **No broker ingress change.** The broker has no ingress policy today
  (`broker-egress` is `policyTypes: [Egress]`; `broker.yaml` carries none), so
  it is already reachable from every pod in the cluster and token checks are
  its protection. Adding an ingress allow-list now would create a default-deny
  for its ingress and could break channels, tool Jobs and the coordinator's own
  calls. Explicitly not done.
* `kubeclaw-workload-egress`'s ingress clause (`from: podSelector
  app=coordinator`, same namespace) keeps serving same-namespace capabilities
  and is irrelevant to a capability in its own namespace.
* `coordinator-gateway-ingress` (9003 only from `app=broker`) already admits
  the exchange (it arrives through the broker).

### 12.3 Reference NetworkPolicy for the capability namespace

Shipped as `deploy/reference/capability-namespace-networkpolicy.yaml` (NOT in
`deploy/base/kustomization.yaml`; a template the chart or operator applies; the
e2e test applies a rendered copy). Placeholders `KUBECLAW_NS` and
`CAPABILITY_PORT` are the only edits:

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: kubeclaw-capability
  # namespace: <the capability namespace>
spec:
  podSelector:
    matchLabels:
      kubeclaw.io/role: capability
  policyTypes: [Ingress, Egress]
  ingress:
    # the kubeclaw coordinator dialling the capability endpoint
    - from:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: KUBECLAW_NS
          podSelector:
            matchLabels:
              app: coordinator
      ports:
        - protocol: TCP
          port: CAPABILITY_PORT
  egress:
    # the kubeclaw broker: gateway route, /keys, exchange
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: KUBECLAW_NS
          podSelector:
            matchLabels:
              app: broker
      ports:
        - protocol: TCP
          port: 8443
    # cluster DNS (this pod uses its namespace's normal resolver, NOT restricted-dns)
    - to:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: kube-system
          podSelector:
            matchLabels:
              k8s-app: kube-dns
      ports:
        - protocol: UDP
          port: 53
        - protocol: TCP
          port: 53
    # the chart adds its OWN storage egress here (Postgres, Redis, a vector DB, ...)
```

Because the policy selects the pod for Egress, everything not listed is
denied, including the model providers and the in-cluster Service of any other
namespace.

### 12.4 What KubeClaw enforces and what it does not (stated in the docs)

* The capability namespace is a **trust boundary**. Anyone who can label a
  namespace (`patch namespaces`, cluster-admin class) or create pods labelled
  `kubeclaw.io/role: capability` in a labelled namespace can put a pod the
  coordinator is ALLOWED to dial. The coordinator still dials only registered
  endpoints (put-validated for `workload` manifests), but the egress opening is
  broader than one pod.
* Outside the kubeclaw namespace KubeClaw's workload egress policy
  (`kubeclaw-workload-egress`, selected by `kubeclaw.io/workload: "true"` in the
  kubeclaw namespace only) does **not** apply. "LLM usage only through the
  gateway" therefore holds because (a) the capability has no provider keys (it
  holds no credential KubeClaw gave it other than the gateway token) and (b)
  the operator applied the reference policy (default-deny egress except broker,
  DNS and chart storage). Without the policy a pod in a namespace that allows
  egress can call a provider directly with a key it brings itself. An
  admission-enforced variant is a G6b candidate. R215.
* The capability pod resolves names with its namespace's resolver, not
  `restricted-dns`; the reference policy permits only the cluster DNS Service,
  and resolution is not a restriction on what the pod may RESOLVE, only on
  what it may reach.
* DNS for the coordinator side: `restricted-dns` serves `cluster.local` from
  the `kubernetes` plugin with a cluster-wide ClusterRole
  (`deploy/base/restricted-dns.yaml`), so
  `<svc>.<ns>.svc.cluster.local` resolves for any namespace; **no forward is
  added** (decision 13 verification satisfied). The plan keeps an e2e
  assertion for it.
* Credentialed broker egress for the capability's own third-party calls
  (catalog Host entries, workload tokens) is unchanged and hand-configured
  (G6b, R217).

## 13. RBAC

`deploy/base/coordinator-rbac.yaml` gains:

```yaml
---
# G6a: TokenReview for the workload-identity exchange. `system:auth-delegator`
# is cluster-wide, so it validates ServiceAccounts of ANY namespace. It grants
# `create` on `tokenreviews` and (a superset the coordinator does not use)
# `subjectaccessreviews`; the plan checks for a narrower custom ClusterRole
# only if G6b wants one.
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: kubeclaw-coordinator-auth-delegator
subjects:
  - kind: ServiceAccount
    name: coordinator
roleRef:
  kind: ClusterRole
  name: system:auth-delegator
  apiGroup: rbac.authorization.k8s.io
```

The subject carries no `namespace` in base, like the existing
`kubeclaw-restricted-dns` ClusterRoleBinding; kustomize's namespace transformer
supplies it (SD14; the `install_render` test asserts the rendered subject
namespace). `e2e/manifests/kustomization.yaml` adds the same rename patch it
already applies to the DNS bindings:

```yaml
  - target:
      kind: ClusterRoleBinding
      name: kubeclaw-coordinator-auth-delegator
    patch: |-
      - op: replace
        path: /metadata/name
        value: kubeclaw-coordinator-auth-delegator-e2e
```

The `roleRef` is a built-in ClusterRole and is not renamed. Round-2 (g): the
binding is cluster-scoped and works for ServiceAccounts in every namespace, so
the e2e second namespace needs nothing further. `docs/INSTALL.md` states the
minimum Kubernetes version (1.22: BoundServiceAccountTokenVolume GA, the
`authentication.kubernetes.io/pod-name` extra) and that clusters without the
claim fail closed (R220).

Without the binding the coordinator's TokenReview gets `403`; the exchange then
returns `503 token_review_unavailable` and the coordinator logs the apiserver
error. The route does not fail startup (the binding is an install step, and
legacy capabilities do not need it).

## 14. Audit

Table `authz_audit` (`principal` is nullable and not foreign-keyed;
`verb IN ('invoke','read','admin')`). One new store writer
`audit::insert_exchange_audit(pool, principal: Option<Uuid>, resource, verdict,
reason, via: Option<&str>)` (the existing `insert_audit` takes a non-optional
principal). Verb `invoke`.

| Case | principal | resource | verdict | reason | via |
|------|-----------|----------|---------|--------|-----|
| success | `svc:<cap>` id | `service-token:<cap>` | allow | `exchanged` | `workload:<ns>/<sa>` |
| refusal after a verified TokenReview (mapping missing, principal disabled, ambiguous) | principal id if known | `service-token:<cap>` or `service-token:unknown` | deny | `mapping_missing`, `principal_disabled`, `mapping_ambiguous` | `workload:<ns>/<sa>` |
| refusal at TokenReview (unauthenticated, audience, subject mismatch, not pod-bound) | principal id of the claimed pair's capability, else NULL | `service-token:<cap>` for a registered claimed pair | deny | `review_unauthenticated`, `review_audience`, `review_subject_mismatch`, `review_not_pod_bound` (+ ` (unverified claim)`) | NULL |
| refusal in the pre-check or at the registered lookup | NULL | `service-token:unknown` | deny | `precheck_malformed`, `precheck_audience`, `precheck_expired`, `precheck_subject`, `precheck_unregistered_workload` | NULL |
| rate limited | NULL | as above | deny | `rate_limited_failure`, `rate_limited_success`, `rate_limited_global` | NULL |
| apiserver down | NULL | as above | deny | `review_unavailable` | NULL |

SD9: rows written with an UNVERIFIED claim (every row whose `via` is NULL) are
written at most once per minute per `(resource, reason)` by an in-memory
limiter (`ProbeLimiter`-style, 1024-key bound), so a flood costs a mutex, not a
table scan or unbounded audit growth; suppressed counts go to a `tracing::warn`
line (`suppressed = n`). Rows after a verified TokenReview (success and the
verified refusals) are always written: they are bounded by the failure bucket
and the success allowance. An audit write failure on a success fails closed:
`500 internal_error` and NO token is returned (the credential-issuing path is
never unaudited); on a refusal the refusal still stands.

Visible with `kubeclaw-admin audit authz --resource service-token:<cap>`
(existing exact-match `resource` filter). The `via` claim rule ("only from a
verified token") is respected: the only non-NULL `via` is apiserver-verified.

The exchange never logs the token, its hash or any claim value other than the
registered `(ns,sa)` pair; tracing fields are `ns`, `sa`, `capability`,
`outcome`.

## 15. Configuration

| Name | Where | Default | Meaning |
|------|-------|---------|---------|
| `KUBECLAW_CAPABILITY_CA_BUNDLE` | coordinator env | unset | PEM path of extra CA roots for capability endpoints; unreadable/invalid/empty => startup fails |
| `KUBECLAW_NAMESPACE` | coordinator env (existing) | `kubeclaw` | now also the `workload.namespace` refusal value (admin state) |
| label `kubeclaw.io/capability-namespace: "true"` | namespace | none | opens `coordinator-egress` to `role=capability` pods there |
| constants (SD3) | `gateway/exchange.rs` | see 7.1, 10 | `EXCHANGE_BODY_CAP_BYTES` 16 KiB, `EXCHANGE_MAX_TTL` 900 s, `TOKEN_REVIEW_TIMEOUT` 5 s, `MIN_REMAINING` 5 s, `REVIEW_CACHE_MAX` 1024, bucket numbers of 10.1 |

No other variable. The Deployment gains an optional Secret/ConfigMap volume for
the bundle only when the operator sets the variable (INSTALL documents the
mount; the base manifest does not mount one).

## 16. Security invariants

1. The exchange NEVER trusts the unverified JWT payload for an authorization
   decision: only TokenReview's answer (authenticated + audience `kubeclaw` +
   pod-bound + subject equals the claim) establishes the `(ns,sa)`.
2. A token without the pod-bound claim, with the wrong or no audience, or whose
   `status.audiences` does not echo `kubeclaw` is refused; the claim is never
   skipped.
3. A pair maps to AT MOST one capability (unique index; ambiguity fails
   closed). A put cannot steal another capability's pair (409).
4. The credential issued is an ordinary service-mode delegation; the gateway's
   per-request principal check (active, kind service, epoch) is the revocation
   point; the exchange adds no second authority.
5. `exp <= min(SA exp, now + 15 min)`; never longer than the SA token.
6. No cached decision outlives its token's `exp`; the cache never holds a
   failure; mapping, principal status and epoch are never cached.
7. The exchange is audited on success and on every refusal (rate-limited only
   for unverified rows); a success whose audit write fails returns no token.
8. The route is not reachable through `authenticate`/`admit_*`: a delegation
   token presented to it is just an unparseable SA token (`precheck_malformed`).
9. Two credential paths never coexist: `mint` is refused for a workload
   capability, `rotate` returns no token for it, adding `workload` bumps the
   epoch (kills earlier manual tokens), removing it bumps again.
10. A workload manifest's endpoint host is exactly
    `<svc>.<workload.namespace>.svc.cluster.local` (label-wise), without
    userinfo, over http(s); `workload.namespace` is never the kubeclaw
    namespace.
11. A bad `KUBECLAW_CAPABILITY_CA_BUNDLE` stops the coordinator at startup;
    hostname verification is never disabled.
12. The exchange stores/logs no token material (cache key is a SHA-256; logs
    carry only the registered pair).
13. The route adds no new default egress for any pod; the only network change
    is the single namespace-and-label-scoped coordinator egress peer.

## 17. Tests

Per the standing rule, all three levels. Every negative the decision log names
has a case; every "did not happen" has a positive control in the same test.

### 17.1 Unit (no cluster, no DB)

* **Manifest schema** (`kubeclaw_proto`): valid `workload`; missing
  `namespace`; missing `service_account`; extra key in `workload`; `namespace`
  uppercase / leading `-` / 64 chars / contains `:`; `service_account` with a
  `/`, 254 chars, `..`; a manifest without `workload` still validates; `workload`
  of the wrong type.
* **Endpoint validation matrix** (`validation::endpoint_errors`): table over
  `(endpoint, workload)`: accepted `http://x.ns.svc.cluster.local:8080/mcp`,
  `https://x.ns.svc.cluster.local/mcp`, no port, any path; refused short
  `x.ns.svc`, `x`, `x.ns`, trailing dot `x.ns.svc.cluster.local.`, extra label
  `a.x.ns.svc.cluster.local`, suffix attack
  `x.ns.svc.cluster.local.attacker.example`, wrong namespace
  `x.other.svc.cluster.local`, `ns.svc.cluster.local` (no service label), IPv4
  and IPv6 literals, userinfo `http://u:p@x.ns.svc.cluster.local/`, scheme
  `ftp`/`file`/`ws`, uppercase host (parser lower-cases: accepted), empty host,
  unparsable; legacy (no `workload`) `http://capability-echo:8080/mcp` and an
  arbitrary external host accepted; `ftp://…` refused even without `workload`
  (SD5).
* **`dns_filter::cluster_local_service_parts`**: exact, uppercase, trailing dot,
  4 and 6 labels, empty labels, non-DNS characters, and the unchanged
  `is_cluster_local_exempt` suffix tests still pass.
* **Namespace refusal**: `workload.namespace == kubeclaw namespace` refused,
  another accepted.
* **SA username mapping**: `system:serviceaccount:ns:sa` parse (valid; three
  parts; five parts; empty ns; empty sa; `system:node:x`;
  `system:serviceaccounts:ns` (group form)); `classify_mapping` for 0, 1, 2
  rows and for a row with a missing principal.
* **Pre-check matrix**: valid; two segments; four segments; bad base64; payload
  not an object; `aud` string / array / array with non-string / missing /
  `["other"]` / `"kubeclaw-gateway"`; `exp` missing / string / past / equals now
  / now+4 (refused, SD10) / now+5 (accepted); `sub` missing / wrong prefix /
  oversize; `alg: none` token passes the pre-check (and the fake reviewer
  rejects it).
* **ReviewOutcome validation**: authenticated false; `error` set; audiences
  empty / missing / lacks `kubeclaw`; username differs from the claim;
  `extra` missing; pod-name key absent; pod-name empty list; pod-name `[""]`;
  all fine.
* **exp clamp**: `ttl = min(sa_exp - now, 900)` for SA tokens with 5 s, 600 s,
  3600 s remaining; property: the minted `exp` never exceeds the SA `exp`.
* **Buckets / limiter**: failure bucket charged only on failures, success bucket
  only on success, global only on a TokenReview; empty failure bucket blocks a
  cache miss but not a cache hit; `Retry-After` is the ceiling of the wait and
  at least 1; key map bounded at 1024 (idle eviction; full map refuses); injected
  clock, no sleeping.
* **Review cache**: hit; miss on a different token; expiry; LRU eviction at 1024
  (oldest-accessed leaves first); key is the SHA-256 (the map never contains the
  token); failures never inserted.
* **Audit limiter**: one unverified row per `(resource, reason)` per minute;
  verified rows bypass it; suppressed count.
* **`Reason` table**: status, `error.type`, fixed message and `Retry-After` of
  the three new variants in both shapes; `code()` extraction.
* **CA bundle loader** (`load_extra_roots(path)`): missing file; empty file;
  garbage text; PEM with a private key only; one cert; two certs; trailing
  garbage after valid certs. Each error names the path.
* **Store pure fn** `workload_change_requires_epoch_bump`: absent->absent
  false, absent->set true, set->same false, set->other true, set->absent true.
* **Admin**: `mint` refused (409) and `rotate` response shape for a workload
  capability (route-level with a fake pool is integration; the pure decision
  function is unit).

### 17.2 Integration (real Postgres via `fresh_db()`, in-process gateway and admin, `FakeTokenReviewer`; `crates/coordinator/tests/workload_identity*.rs`, `crates/store/tests/workload_identity.rs`)

Registration:
* `put` with `workload` creates `svc:<cap>` (active, kind service, no role
  bindings, the three default buckets) in one go; a second identical put changes
  nothing (epoch stable).
* **Duplicate (ns,sa)** by a second capability => 409; the first is untouched;
  16 concurrent puts of the same pair under different names => exactly one
  success (the unique index, not a scan).
* A put with `workload` and a bad endpoint (wrong namespace, short name,
  userinfo, ftp) => 400 with the messages of section 5; `workload.namespace` ==
  the kubeclaw namespace => 400; a LEGACY stored manifest with an arbitrary
  endpoint still loads and is dialled (put-only validation).
* **Epoch (d)**: mint a manual token for a capability, then `put` adding
  `workload` => the manual token is refused `401 token_revoked`; a re-put of
  the same pair does NOT bump; changing the pair bumps; removing `workload`
  bumps and re-enables `mint` (200).
* **Mint refused** for a workload capability (409, exact text); `rotate`
  returns `{"rotated": true, "epoch": N}` and no `token`; legacy capability
  `mint`/`rotate` responses unchanged.
* Put on a capability whose principal is `disabled` leaves it disabled and
  returns the warning; after `user enable` exchange works.

Exchange (through the real router with `tower::ServiceExt::oneshot` and the
fake reviewer counting calls):
* **Valid exchange** => 200, claims `sub/via/mode/depth/epoch` as in section 8,
  `exp == min(sa_exp, now+900)`; the returned token is then used on
  `/v1/messages` (fake upstream) => 200 and billed to `svc:<cap>`
  (bucket decremented, audit `invoke llm:messages` allow with
  `via capability:<cap>`); and on `/v1/tasks/:id/delegation` and `/complete`
  (G5b task flow still works; the task delegation keeps working after the
  exchanged token expires).
* **Wrong audience** (pre-check) => 401, fake reviewer call count 0;
  **audience present but reviewer returns no `kubeclaw` audience** => 401.
* **Unknown SA** (not registered) => 401 `invalid_workload_token`, reviewer
  count 0, audit `precheck_unregistered_workload` / `service-token:unknown`.
* **Not pod-bound** (no `pod-name` extra) => 401; reviewer says unauthenticated
  => 401; username mismatch => 401.
* **Two manifests, one pair** is impossible through `put`; force it by dropping
  the unique index in a test-only SQL step and assert `500 internal_error`,
  audit `mapping_ambiguous`, no token.
* **Disabled principal** => 403 `principal_disabled`; `user enable` => 200.
* **Rotated epoch**: token T1 works; `rotate` => T1 gets `401 token_revoked` on
  the gateway; a fresh exchange (T2) works; and T2 carries the new epoch.
* **Disable after a cached success** (round-2 (c)): exchange once (reviewer
  count 1), `user disable`, exchange again with the SAME token => 403 and
  reviewer count still 1 (the cache was used, the principal check still ran).
* **Remove `workload` after a cached success** => next exchange 401
  (`mapping_missing`), reviewer count unchanged.
* **Flood**: 200 requests with junk tokens => every one 401, reviewer count 0,
  no limiter key created. 200 requests with a registered-but-forged `sub` and a
  fake reviewer that always says unauthenticated => the reviewer is called at
  most `failure capacity + refill during the test` times (<= 10 + 1) and the
  rest are `429 exchange_rate_limited` with `Retry-After`; **the success
  allowance of the same pair is untouched** (a valid exchange for that pair
  succeeds, via a cache-primed token, while the failure bucket is empty);
  global bucket: 100 distinct registered pairs each doing one cache miss in a
  burst => reviewer calls <= 50 + refill, the rest 429 (reviewer call counts,
  not wall time, with the injected clock).
* **apiserver error** => 503 `token_review_unavailable`, not cached, not
  charged (the next call with a healthy reviewer succeeds with full buckets).
* **Body** handling: 17 KiB body => 413; non-JSON, extra key, duplicate
  `token` key, `token` as number, empty => 400; slow body => 408; GET => 405;
  the 65th concurrent request => 429 `concurrency_cap`.
* **Audit**: every case above wrote the documented row (resource, verdict,
  reason, `via`); unverified rows are limited to one per minute per
  `(resource, reason)` and verified rows are not; a forced audit-write failure
  on a success returns 500 and no token.
* Reviewer absent (`token_reviewer = None`) => 404 `operation_not_configured`.
* `K8sTokenReviewer` against a fake apiserver (the `Client::new(service, ns)`
  technique already used in `jobs/k8s.rs` tests): the POST goes to
  `/apis/authentication.k8s.io/v1/tokenreviews` with `spec.audiences ==
  ["kubeclaw"]`, and the 5 s timeout yields `503`.

TLS / startup:
* `HttpMcpClient::with_extra_roots` against a generated-CA https fixture
  (`rcgen` + `tokio-rustls`): without the CA the call fails; with the CA it
  succeeds; a certificate for the WRONG host name fails even with the CA
  (hostname verification on).
* Startup: running the coordinator binary (the `gateway_startup.rs` /
  `rustls_crypto_provider_unification.rs` pattern, since green workspace tests
  have masked startup panics) with `KUBECLAW_CAPABILITY_CA_BUNDLE` pointing at
  a missing file / an empty file / garbage exits non-zero with an error naming
  the variable; with a valid bundle it boots (`cargo tree` per binary shows no
  new crypto-provider feature: this change adds no dependency to the
  coordinator).

Router/regression: the existing gateway routes and 404/405 behaviour are
unchanged (`gateway_pipeline.rs` stays green); the route table assertion lists
`/v1/service-token`.

### 17.3 End to end (minikube, `e2e/tests/workload_identity.rs`; cluster from `cd e2e && ./cluster-up.sh`; `--test-threads=1`)

Setup per test file: create namespace `kubeclaw-e2e-ext`, label it
`kubeclaw.io/capability-namespace=true`, apply `e2e/manifests/capability-external.yaml`
(NOT in the main kustomization: ServiceAccount `capability-external`, Deployment
with the projected `kubeclaw` token volume (`expirationSeconds: 600`) and
`automountServiceAccountToken: false`, Service, and the reference NetworkPolicy
rendered with `KUBECLAW_NS=kubeclaw-e2e`, `CAPABILITY_PORT=8080`; the pod
carries `kubeclaw.io/role: capability` but NOT `kubeclaw.io/workload`), the new
vehicle `reference/capability-external` (tools: `exchange` returns the
exchange HTTP status and body code; `llm_as_service` exchanges and calls
`/v1/messages` with the service token and returns both statuses;
`direct_llm` tries `http://fake-llm.kubeclaw-e2e.svc.cluster.local:8080/v1/messages`
directly and returns whether it connected). Register it with `workload:
{kubeclaw-e2e-ext, capability-external}`, grant `svc:external` an `invoke
llm:messages` role. Teardown deletes the namespace.

1. **Cross-namespace reach + restricted-dns**: a turn calls the vehicle's tool;
   the coordinator reaches `capability-external.kubeclaw-e2e-ext.svc.cluster.local`
   (only possible through the label clause, the capability's ingress
   rule and `restricted-dns` serving another namespace's FQDN: the coordinator's
   `dnsConfig` has no other resolver).
2. **Happy path**: tool `llm_as_service` => exchange 200, LLM 200; fake-llm
   `/debug/calls` delta exactly 1; audit rows `service-token:external` allow and
   `invoke llm:messages` allow for `svc:external` with `via capability:external`;
   `svc:external`'s bucket decreased (billed to the service principal).
3. **Not pod-bound**: `kubectl create token capability-external -n
   kubeclaw-e2e-ext --audience kubeclaw --duration 10m` (no bound object) =>
   exchange 401 `invalid_workload_token`; audit `review_not_pod_bound`. Positive
   control: the same command with `--bound-object-kind Pod --bound-object-name
   <pod> --bound-object-uid <uid>` => 200.
4. **Wrong audience**: a pod-bound token for audience `other` => 401, audit
   `precheck_audience`. **Unknown SA**: a pod-bound token for another SA in the
   namespace => 401, audit `service-token:unknown` /
   `precheck_unregistered_workload`.
5. **Rotate**: exchange T1, call the gateway with it => 200; `kubeclaw-admin
   capability service-token rotate external` (no token in the output; the CLI
   notice) => T1 gets `401 token_revoked`; a fresh exchange T2 => 200 and works.
6. **Disable**: exchange T; `kubeclaw-admin user disable svc:external` => T is
   refused `403 principal_disabled` and a new exchange is refused `403`; `user
   enable` => exchange works again.
7. **Mint refused**: `capability service-token mint external` => the 409 text;
   exit code non-zero.
8. **Duplicate pair**: registering a second capability `external2` with the same
   `workload` => 409 from the CLI; the first registration is unaffected.
9. **Put-time validation**: a manifest with `endpoint
   http://capability-external.kubeclaw-e2e.svc.cluster.local:8080/mcp` (wrong
   namespace) => 400 with the section-5 message.
10. **Remove `workload`** (re-put without it) => exchange refused (401
    `mapping_missing`) and an earlier exchanged token is refused `401
    token_revoked`; `mint` works again (200).
11. **Network contract**: (a) removing the namespace label makes the coordinator
    unable to dial the capability (its tool disappears from the turn's tool list,
    polling up to 60 s for Cilium propagation); restoring it brings the tool
    back. (b) the vehicle's `direct_llm` tool, with the reference policy applied,
    reports "could not connect" to `fake-llm` directly while `llm_as_service`
    via the gateway works (LLM only through the gateway, under the operator-applied
    policy; the test states in its header that without the policy this would not
    hold).
12. **Real projected-token path**: cases 1-2 and 5-6 use the pod's own mounted
    token (the real kubelet path); cases 3-4 use `kubectl create token`.

Flood and fake-reviewer cases are integration-only (a real-cluster flood would
mostly measure the apiserver). The CA-bundle behaviour is integration-only (no
https capability in e2e; the plan records that explicitly). Existing e2e suites
(`capability_composition`, `background_tasks`) stay green and prove the legacy
path is unchanged.

### 17.4 Mutation checks

Atomic mutate/test/restore with `touch` after restore (per the hygiene note),
each pair green unmutated and red mutated: skip the pod-bound check; skip the
audience echo check; skip the epoch bump on adding `workload`; allow `mint` for a
workload capability; make `exp` ignore the SA token's `exp`; check the
unverified `sub` instead of TokenReview's username in the mapping; drop the
unique index/409 mapping; charge the failure bucket on success; cache a
failure; skip the principal-active check on a cache hit; replace the label-wise
host match with `ends_with`.

## 18. Harness follow-up (PLAN TASK 1, from G5c)

First task of the plan, before any feature code: **the e2e support code pins
the `kubeclaw-v2` context for every `kubectl`/`minikube` call**, so a shared
current-context change (another agent running `kubectl config use-context` or a
second minikube profile) cannot redirect the tests.

Verified surface: `Command::new("kubectl")` appears in `e2e/tests/support/mod.rs`
(20 sites incl. `kubectl_with_stdin`, `kubectl_apply`, port-forward, secrets),
`egress.rs` (6), `range_egress.rs` (5), `install_render.rs` (4),
`attachments.rs` (2), `tunnel.rs` (2); `minikube` is invoked in
`support/mod.rs` (`minikube -p kubeclaw-v2 ssh`, lines ~624 and ~2477) and
`e2e/cluster-up.sh` (PROFILE `kubeclaw-v2`, 24 `kubectl` mentions) and
`cluster-down.sh` (2).

Design (**spec decision**): one shared `pub const KUBE_CONTEXT: &str =
"kubeclaw-v2"` (minikube names its kubectl context after the profile) and one
`pub fn kubectl_cmd() -> std::process::Command` in `support/mod.rs` that returns
`Command::new("kubectl")` with `.args(["--context", KUBE_CONTEXT])` already
applied; every site above builds its command from it (`egress.rs`,
`range_egress.rs`, `attachments.rs`, `tunnel.rs`, `install_render.rs` import it
from `support`; `egress.rs` and `range_egress.rs` have their own local helpers
that are rewritten onto it). The `kubectl port-forward` helper uses it too, so
the forward targets the pinned cluster. `minikube` calls keep `-p kubeclaw-v2`
and are verified to pass it everywhere. `cluster-up.sh`/`cluster-down.sh` define
`KUBECTL="kubectl --context ${PROFILE}"` and replace bare `kubectl`.
`install_render.rs`'s `kubectl kustomize` is client-side and takes
`--context` harmlessly; its `--dry-run=server` and `create namespace` sites are
the ones that mattered.

Tests: a unit test that greps the e2e sources for `Command::new("kubectl")`
outside `kubectl_cmd` and fails if one is found (a source-scan guard against
regression), a unit test that `kubectl_cmd()` carries `--context kubeclaw-v2`
as its first two args, and a test that the pinned context name equals the
`PROFILE` in `cluster-up.sh`. This task changes no product behaviour and is
verified by running the existing e2e smoke subset.

## 19. Documentation

* `docs/capability-author-guide.md`: new section **5h. Deploying your
  capability with its own chart** after 5g: namespace and dedicated
  ServiceAccount; the projected-token volume snippet (audience `kubeclaw`,
  `expirationSeconds: 600`, `automountServiceAccountToken: false`); the
  exchange call (`curl` through `…/kubeclaw-gateway/v1/service-token`, request
  and response, `expires_in`); re-exchange on `401` and before `expires_at`,
  and for G5b `/complete` and `/delegation` (round-2 (e)); the manifest
  `workload` field; the endpoint rules (FQDN only); the reference
  NetworkPolicy and what it enforces; TLS (`KUBECLAW_CAPABILITY_CA_BUNDLE`,
  hostname verification, plain http accepted risk); "KubeClaw manages no
  storage; your chart does"; the revocation story (rotate is not revocation).
  Section 6/7 gain the new error codes (`invalid_workload_token`,
  `exchange_rate_limited`, `token_review_unavailable`) in "Diagnosing a refusal".
* `docs/INSTALL.md`: new "Operating externally-deployed capabilities (G6a)"
  after the G5c section: the `system:auth-delegator` binding (in base; for custom
  overlays), minimum Kubernetes 1.22, the namespace label, the reference policy
  and the statement that it is advisory unless applied (outside the kubeclaw
  namespace KubeClaw's workload egress does not apply), `KUBECLAW_CAPABILITY_CA_BUNDLE`
  (and how to mount it), the trust-boundary warning, an existing-install
  checklist (migration 0031, new ClusterRoleBinding, no behaviour change for
  legacy capabilities). The existing service-token section notes `mint`'s
  refusal for workload capabilities.
* `docs/channel-adapter-guide.md`: one paragraph: a channel uses a
  third-party system through a capability's tools, hooks or task follow-ups,
  under the turn's authorization; there is deliberately no channel-to-capability
  path (decision 10).
* `docs/PROJECT-STATE.md`: a G6a row, risks R211-R220 (section 20), and the
  round-2 (h) notes; the reconciliation of the R3 comment in `registry_routes.rs`
  ("`endpoint` is not validated") with the new put-time rule for `workload`
  manifests (the comment is updated, legacy stays unvalidated).
* `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`: the G6 row becomes G6a
  (shipped, this spec) and G6b (health/readiness, declarative broker
  egress/credentials, mTLS, admission-enforced LLM-only-via-gateway); the
  storage question is marked closed per the user.
* `registry_routes.rs` comment at `validate_capability_manifest` and the
  `deploy/base/coordinator.yaml` clause comment are rewritten to match.

## 20. Accepted risks (continue PROJECT-STATE numbering; highest today is 210)

* **R211. `image` is unverified for externally run images.** The manifest's
  digest-pinned `image` is a provenance field only; KubeClaw never runs or
  checks the externally deployed image. Round-2 (h).
* **R212. Plain-http identity and delegation tokens in the cluster; one global
  CA bundle.** The identity JWT (60 s, audience = capability name) and
  delegation token (35 s, audience `kubeclaw-gateway`) cross the cluster in the
  clear over http endpoints; short TTLs and audience binding bound a captured
  token. With a CA bundle, any listed CA can vouch for any capability host.
  mTLS is G6b.
* **R213. A deleted pod's ServiceAccount token stays exchangeable until its
  `exp`.** Pod-bound validity is cached (and TokenReview itself reflects pod
  deletion only after the apiserver sees it), so the window is at most the SA
  token lifetime (600 s with the documented snippet). The exchanged token lives
  up to 15 min. Cut-off is `user disable` (immediate for gateway use and new
  exchanges) or removing `workload`.
* **R214. The exchange route is reachable by anything that can reach the
  broker, and a forged claim can delay a pair's re-exchange.** The broker has no
  ingress policy (adding one default-denies existing callers); the per-(ns,sa)
  failure bucket is keyed on an unverified `sub`, so a sustained forged flood
  naming a registered pair can 429 that pair's cache-miss exchanges (its success
  allowance is untouched, its already-exchanged token lasts 15 min, retries use
  `Retry-After`). The global TokenReview bucket bounds apiserver load but a
  flood can also delay OTHER pairs' cache-miss exchanges. Mitigation is a broker
  ingress policy (G6b).
* **R215. The capability namespace is a trust boundary and the reference policy
  is advisory unless applied.** `patch namespaces` or pod-create in a labelled
  namespace can expose a dialable pod; outside the kubeclaw namespace
  KubeClaw's workload egress policy does not apply, so "LLM only through the
  gateway" holds only because the capability has no provider keys and the
  operator applied the reference policy. Admission-enforced variant: G6b.
  Round-2 (h).
* **R216. Validation is put-only.** A later rename or deletion of the Service
  or namespace, or a stored legacy manifest with an arbitrary endpoint, is not
  re-checked; the coordinator-egress policy remains the runtime guard. Round-2
  (h).
* **R217. Broker workload tokens for catalog credentials stay hand-minted.**
  "No copied secrets" applies to gateway access only; a capability needing
  catalog-credentialed egress still needs a workload token seeded by hand
  (INSTALL.md). Declarative per-capability egress/credentials is G6b.
  Round-2 (h).
* **R218. Rate limits and the review cache are per process.** A coordinator
  restart resets them (single replica is an existing invariant); benign.
* **R219. Identity is per ServiceAccount, not per pod.** Anyone able to run a
  pod under the SA, or to `create serviceaccounts/token` for it, in the
  capability namespace acts as the capability; a dedicated SA per capability is
  a documented requirement the platform cannot verify.
* **R220. Clusters older than 1.22 (or any apiserver omitting the pod-bound
  extra) cannot use workload identity.** The check fails closed (an
  availability limit, not a security one); legacy manual tokens still work.

## 21. Open questions

None. Every point the approved decision log left open is a marked **(spec
decision)** above (SD1-SD14, plus the harness design in section 18).

## 22. Out of scope

* Storage of any kind (PVCs, Helm, operators) for capabilities.
* Capability health/readiness, registry status, deregistration hooks (G6b).
* mTLS, per-capability CA trust, certificate pinning (G6b).
* Declarative per-capability broker egress and credentials, broker workload
  token minting by the coordinator (G6b).
* An admission policy enforcing "LLM only through the gateway" (G6b).
* A broker ingress policy.
* Off-cluster and multi-cluster capabilities.
* A channel-to-capability path.
* Verifying the externally run `image`.
* Re-validating stored manifests; migrating legacy capabilities automatically.
* Any change to `authorize()`, delegation token claims, the gateway
  admission pipeline, the unverified ceiling, quota kinds or the channel proto.

## Appendix A. Code references verified against the worktree (`v2` @ `e485e8ae`, read-only)

* Gateway router and no-token routes: `crates/coordinator/src/gateway/mod.rs`
  `router` (:903-925; `/v1/messages`, `/v1/embeddings`, `/v1/chat/completions`,
  `/mcp`, `/v1/tasks/:external_id/{complete,delegation}`, `/healthz`),
  `authenticate` (:494), `refuse` (:536), `admit_session` (:595; `Service` arm
  :704-735 checks `kind='service'`, `status='active'`, `claims.epoch >= token_epoch`;
  `Task` arm :643-700), `BODY_CAP_BYTES` 4 MiB, `MAX_IN_FLIGHT` 64,
  `BODY_READ_TIMEOUT` 30 s (:34-39), `GatewayState::try_new` builds its own
  `HttpMcpClient::new(CAPABILITY_CALL_TIMEOUT)` (:426), `with_capabilities` (:437).
* Errors: `gateway/error.rs` `Reason::parts()`/`openai_type()` (total matches),
  `QuotaExceeded` renders `Retry-After` (:276). Body helpers: `gateway/wire.rs`
  `read_capped_body_with`, `has_duplicate_top_level_key`.
* Service tokens: `crates/coordinator/src/admin/service_token_routes.rs`
  (`mint` claims :49-66, `mint_service_token_route` :120, `rotate_service_token_route`
  :167, `ensure_default_buckets` :98, defaults 60 / 60 per hour :20-22, TTL
  30 d default / 90 d max :16-18); store `identity.rs`
  `create_service_principal` (:1044), `service_principal_status` (:1079),
  `rotate_service_token_epoch` (:1093), `retire_service_principal` (:1118).
* Registry: `admin/registry_routes.rs` `validate_capability_manifest` (:285;
  R3 comment :273-284 says endpoint is unvalidated), `put_capability_route`
  (:333), `put_response` warnings (:34); `validation.rs` `is_reserved_name`;
  store `registry.rs` `CapabilityManifest` (:193), `put_capability` (:413, per-name
  advisory lock), `CAPABILITY_COLUMNS` (:480); `capability.rs`
  `load_all_capability_manifests`; schema
  `crates/proto/schemas/manifest-capability.schema.json` (required name, image,
  endpoint, credentials, hooks; `additionalProperties: false`).
* Migrations: highest `0030_background_jobs.sql`; table
  `capability_manifest` from `0003_registry.sql:19`, `uses` 0025, `identity_claims`
  0026. `authz_audit.principal` nullable, not FK (`0004_audit_quota.sql`),
  `via` added in 0025; `audit::insert_audit` takes a non-optional principal.
* Broker: `strip_inbound_auth_headers` removes `Host`, the token header and
  `Authorization` unconditionally (`proxy.rs:838`); `auth_required()` false for a
  Host entry with no `credential_ref` (`catalog.rs:274`); catalog entry
  `kubeclaw-gateway` (`e2e/manifests/broker-catalog-patch.yaml`);
  `dns_filter.rs:50` `is_cluster_local_exempt` is a suffix test; `dns_filter`
  is `pub mod` and re-exported partially from `lib.rs:27`.
* Kubernetes client: `crates/coordinator/Cargo.toml:40-41` `kube 0.95`
  (`client`, `rustls-tls`, `ws`) and `k8s-openapi 0.23` (`latest`); the
  coordinator already builds `kube::Client::try_default()`
  (`bin/kubeclaw-coordinator.rs:428`); `TokenReview` and `ClusterResourceScope`
  confirmed in k8s-openapi 0.23.0 sources. reqwest 0.12.28 provides
  `Certificate::from_pem_bundle`.
* Capability client: `capability/mcp.rs` `HttpMcpClient::new(timeout)`
  (:116-124; default roots, no custom CA); built twice today
  (`bin/kubeclaw-coordinator.rs:506` and `gateway/mod.rs:426`).
* Manifests: `deploy/base/networkpolicy.yaml` (`kubeclaw-workload-egress`
  ingress `from: podSelector app=coordinator`, same namespace only),
  `deploy/base/coordinator.yaml` (`coordinator-egress`, capability clause
  `kubeclaw.io/role: capability`; `dnsConfig.nameservers ["10.96.0.53"]`, no
  searches), `deploy/base/coordinator-rbac.yaml` (Role `coordinator-jobs`),
  `deploy/base/restricted-dns.yaml` (`kubernetes cluster.local` Corefile,
  ClusterRole `kubeclaw-restricted-dns`, its ClusterRoleBinding has no subject
  namespace), `e2e/manifests/kustomization.yaml` (renames the DNS cluster-scoped
  objects `-e2e`), `e2e/manifests/capability-echo.yaml` (legacy vehicle: same
  namespace, `automountServiceAccountToken: false`, three labels).
* Harness: `e2e/tests/support/mod.rs` `kubectl_with_stdin` (:39), `kubectl`
  (:56), `kubectl_apply` (:78); `minikube -p kubeclaw-v2 ssh` (:624, :2477);
  `e2e/cluster-up.sh` `PROFILE="kubeclaw-v2"`.
* Docs present: `docs/capability-author-guide.md` (sections through 5g, 6, 7),
  `docs/INSTALL.md` (G5c section at ~948), `docs/channel-adapter-guide.md`,
  `docs/tool-author-guide.md`, `docs/PROJECT-STATE.md` (highest risk 210),
  roadmap G6 row at `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md:39`.

## Corrections from planning

Found by the plan pre-flight review (compile-checked against the worktree); they supersede the earlier sections where
they differ. Earlier sections are left as written.

* **P1 (SD11 wording).** SD11 and the Global-Constraints line say a `503 token_review_unavailable` is "never charged to
  any bucket". The section 10 table is the authority and the handler follows it: the exchange spends one token of the
  GLOBAL attempt bucket before the TokenReview is issued (that is what bounds apiserver load). What a 503 never touches is
  the pair's FAILURE bucket and the review cache. It does write one unverified audit row (reason `review_unavailable`,
  deduplicated per `(resource, reason)` per minute as section 14 and SD9 require), so the dedup slot IS used. Read SD11
  as "never cached and never charged to the pair's failure bucket".

* **F1 (audit principal of a refused TokenReview).** The section 14 row "refusal at TokenReview" says the principal is
  the claimed pair's capability principal. The final-review fix writes principal NULL instead: the claim is unverified,
  and a per-principal audit query must show only verified events. The reason suffix `(unverified claim)` and the resource
  `service-token:<cap>` are unchanged. Read the principal cell of that row as NULL.
* **F2 (test doubles).** `FakeTokenReviewer` (and `trusting()`) exist only under `cfg(any(test, feature = "test-fakes"))`
  of `kubeclaw-coordinator`; the crate's integration suites enable the feature through a self dev-dependency. No
  production build can construct a reviewer that trusts an unverified token.
* **F3 (R213 wording).** R213 in the risk list says the exchanged token lives up to 15 minutes. The implementation and
  `docs/PROJECT-STATE.md` risk 213 are the authority: the exchanged token never outlives the ServiceAccount token it
  came from and lives at most 15 minutes (`exp = min(SA exp, 15 min)`).
