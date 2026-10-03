# KubeClaw v2 — capability composition: a workload gateway for nested LLM and capability calls

STATUS: PROPOSED (2026-10-02)

Base: `v2` @ `d9d9b58b`. Binding authority:
`docs/specs/2026-09-12-v2-architecture-design.md` (§3, §3.1, §4.4, §5.4, §6.2,
§6.3). This spec **amends §3 and §3.1** (verbatim text in §11) and extends
§4.4, §5.4, §6.2 and §6.3. Every file/line reference below was read against
the code at the base commit.

## 1. Why

User request: "Consider how installed capabilities are able to use other
capabilities, and how a capability that requires llm access to work can
integrate with kubeclaw." Today neither is possible, by design:

- A T2 capability or T3 tool Job can reach exactly one destination, the
  broker (§3.1). The broker's `anthropic` entry is a credentialled route a
  workload could in principle be granted, but nothing sits between that
  grant and the user: no per-user authorization, no per-user quota, no audit
  of *who* the spend was for, no bound on a runaway loop.
- A capability has no route to another capability at all: the coordinator is
  the only MCP client (§6.3), and a capability's identity token proves who a
  call is *for*, not that the capability may call onward.

A third-party RAG capability needs an embedding/LLM call on ingest; a digest
capability needs an LLM and a mail capability on a nightly schedule; a
research capability wants to call a search capability mid-turn. All of them
must work with **stock SDKs** (U1) and in both in-turn and background modes
(U2), without weakening the single-egress model or the "one authorization
function" property.

**Design.** The coordinator gains a *workload gateway*: a second HTTP
listener, reachable by workloads only through a broker passthrough route,
serving an Anthropic-compatible `POST /v1/messages` and (cycle 2) an
aggregated stateless `/mcp`. Callers authenticate with a coordinator-signed
`typ:"delegation"` token. On every request the gateway applies the
**intersection rule** (U3): a nested call is allowed only if the calling
capability's *live* manifest declares the target (`uses`) **and** the charged
principal may use the target under the existing `authorize()` (including the
channel ceiling in turn mode). The call is charged to the principal's quota
and audited as user-via-capability.

**Rejected alternatives (recorded as rationale):**

1. *MCP sampling in-turn + a separate gateway for background.* Two
   mechanisms for one need; sampling requires a persistent server-to-client
   MCP stream that `HttpMcpClient` deliberately lacks (mcp.rs:87-93 sets
   `capabilities: {}`, one stateless POST per call, no server-to-client
   requests); MCP defines no capability-to-capability standard; a T3 tool Job
   is not an MCP server at all and could use neither.
2. *Broker-only: grant an `anthropic` catalog credential to capabilities and
   meter in the broker.* The broker holds no user identity and no policy
   engine: it cannot apply the intersection (it does not know the invoking
   user or the capability's declared `uses`), cannot honour the channel
   ceiling, cannot write `authz_audit`, and cannot bound a per-turn call
   tree. Every property U3 asks for lives in the coordinator.

## 2. Scope and cycles

One spec, two cycles (D1).

**Cycle 1:** D0 prerequisite (§5); delegation token and plumbing (§4.1,
§4.6); manifest `uses` (§4.2); service principals and admin verbs (§4.10);
gateway listener, pipeline and `/v1/messages` (§4.4, §4.7, §4.8); quota kind
`llm_call` (§4.3, §4.7); audit (§4.11); depth/budget (§4.7); the D9 `llm`
grant migration; catalog entry + NetworkPolicy (§4.5); `reference/
capability-summarise` calling the LLM endpoint (§7); architecture amendment
(§11).

**Cycle 2:** the aggregated `/mcp` (§4.9) and extending the reference vehicle
to call `capability-echo` through it.

Out of scope: §10.

## 3. Decisions

Final values only. D-numbers trace to the design decision log; a row marked
"+Rn" folds in the coherence-review round's replacement.

| # | Decision |
|---|---|
| D0 | **Prerequisite, cycle 1 task 1:** a failing test establishes whether a tool Job is minted a broker token for a credential the invoking principal lacks (§5). |
| D1 | One spec, two cycles (§2). |
| D2 | **Network path:** new coordinator listener `gateway_bind`; operator catalog entry `kubeclaw-gateway` (Host `coordinator.<ns>.svc.cluster.local:<gateway port>`, `scheme: http`, no `credential_ref`, `base_url_envs`); coordinator ingress from the broker on the gateway port only (§4.4, §4.5). |
| D3+R2 | **Caller auth:** `typ:"delegation"` token from `x-api-key` (what the stock Anthropic SDK sends for `api_key`) OR `x-kubeclaw-delegation`; both present and different → 400. |
| D4+R6 | **Claims** (§4.1): `typ`, `aud:"kubeclaw-gateway"` (required), `sub`, `via`, `mode`, `turn_id`, `channel_instance`, `conversation_ref` (turn only), `depth`, `epoch` (service only), `exp`. Signed by the coordinator keyring; refused by the broker and by capability identity verification. |
| D5+R2 | **Delivery, turn mode:** minted only if the callee's manifest `uses` is non-empty. Capabilities get inbound header `x-kubeclaw-delegation` on `tools/call`; tool Jobs get a file and (when `uses.llm`) env (§4.6). **Hooks get it too** — same rule as tools (§4.6). |
| D6+R3 | **Background identity:** service principal = `user` row with `kind` (`human`\|`service`), name `svc:<capability>`, `user.token_epoch`; admin verbs mint/rotate; default buckets; kind=service refused on every human auth path (§4.10). |
| D7 | **Manifest `uses: {llm: bool, capabilities: [names]}`** on tool and capability manifests (§4.2). |
| D8 | **Gateway authorization on every request:** live manifest re-read for `via` AND `authorize(sub, invoke, target, channel)` with target `capability:<Y>` or `llm:messages` (§4.7). |
| D9+R5 | **Explicit `llm` grant** for every principal; migration seeds it into every role that grants any `tool:`/`capability:` invoke, with a per-role `RAISE NOTICE` (§4.3). |
| D10 | **LLM endpoint:** Anthropic Messages-compatible `POST /v1/messages` incl. `stream:true` SSE pass-through; body forwarded verbatim after validation (§4.8). |
| D11+R1 | **Metering:** quota kind `llm_call`; per-turn nested budget; turn tokens valid only while the turn is live; `replicas: 1` recorded as an accepted risk (§4.7). |
| D12 | **Recursion:** depth, child tokens, shared turn budget (§4.9). |
| D13 | **Audit:** nullable `authz_audit.via`; structured LLM log line (§4.11). |
| D14 | **(cycle 2) `/mcp`:** stateless streamable-HTTP MCP server on the gateway listener (§4.9). |
| D15/D16 | Callers are capabilities (T2) and tool Jobs (T3); tool Jobs are **not** `/mcp` targets this milestone (risk 114). |
| D17 | Gateway fails closed on every check; Anthropic-shape errors (§4.12). |
| R4 | Arch amendment: workloads reach the gateway only via the broker passthrough route; pre-auth limits (§4.4, §11). |
| D18 | Reference vehicle `reference/capability-summarise` (§7). |
| D19 | Testing (§8). |

## 4. Exact formats

### 4.1 Delegation token

`crates/broker/src/token.rs` gains (beside `TYP_BROKER`/`TYP_IDENTITY`/
`TYP_TUNNEL`, token.rs:22-24):

```rust
pub const TYP_DELEGATION: &str = "delegation";
pub const GATEWAY_AUDIENCE: &str = "kubeclaw-gateway";
```

Wire claims (private `DelegationTokenClaims`, same pattern as
`IdentityTokenClaims`, token.rs:53-62; every field below except the optional
ones is **required** — a missing field is a deserialize error, i.e. fail
closed, exactly as for `typ`):

| Claim | Type | Meaning |
|---|---|---|
| `typ` | string | `"delegation"`; checked by hand after decode (the token.rs:168 discipline) |
| `aud` | string | `"kubeclaw-gateway"`; required twice: as a required claim field (a missing `aud` is a deserialize error) AND via `set_audience` + `set_required_spec_claims(["exp","aud"])`. jsonwebtoken validates `aud` only when present, so the field/required-claims layer is what refuses a missing `aud` and `set_audience` is what refuses a wrong one |
| `sub` | string | the **charged principal's** user id (UUID string; the same form `mint_identity` uses). The human in turn mode, the `svc:<capability>` row in service mode |
| `via` | string | the calling workload: `capability:<name>` or `tool:<name>` (kind-prefixed because tool and capability names share the charset `^[a-z0-9_]+$` and may collide) |
| `mode` | `"turn"`\|`"service"` | |
| `turn_id` | string, turn mode only | the turn this call tree belongs to |
| `channel_instance`, `conversation_ref` | string, turn mode only | pinned turn context, from `TurnContext`, never from call arguments |
| `depth` | u8, ≥ 1 | 1 for a coordinator→workload call; +1 per gateway-minted child |
| `epoch` | i32, service mode only | the principal's `token_epoch` at mint |
| `exp` | i64 | seconds; no leeway (`validation.leeway = 0`, as token.rs:157) |

Shape rules enforced at **mint and verify**: turn mode requires non-empty
`turn_id`/`channel_instance`/`conversation_ref` and no `epoch`; service mode
requires `epoch` and none of the three turn fields; `depth ≥ 1`.

API (all on the coordinator-side `KeyRing`; `VerifyingKeyRing` — what
capabilities receive from broker `GET /keys` — gets **no** delegation verify
method, so a capability cannot even accidentally validate one):

```rust
pub struct DelegationClaims { pub sub: String, pub via: String, pub mode: DelegationMode,
    pub turn_id: Option<String>, pub channel_instance: Option<String>,
    pub conversation_ref: Option<String>, pub depth: u8, pub epoch: Option<i32> }
impl KeyRing {
    pub fn mint_delegation(&self, c: &DelegationClaims, ttl: Duration) -> anyhow::Result<String>;
    pub fn verify_delegation(&self, token: &str) -> anyhow::Result<DelegationClaims>;
}
```

`verify_delegation` is fail-closed on unknown `kid`, signature, expiry,
`typ != "delegation"`, absent/other `aud`, and shape-rule violations.

**Confusion matrix (all must be `Err`, each its own test, §8):** an
identity token, a broker token and a tunnel token presented to
`verify_delegation`; a delegation token presented to `KeyRing::verify`
(broker, token.rs:464), to `verify_tunnel` (token.rs:489) and to
`VerifyingKeyRing::verify_identity` (token.rs:168). The broker therefore
refuses a delegation token through its **existing** typ-mismatch fail-closed
path; no broker code changes.

### 4.2 Manifest `uses`

Both `manifest-tool.schema.json` and `manifest-capability.schema.json` gain
an optional property (absent ≡ `{"llm":false,"capabilities":[]}`):

```json
"uses": {
  "type": "object", "additionalProperties": false,
  "properties": {
    "llm": { "type": "boolean" },
    "capabilities": { "type": "array", "uniqueItems": true,
                      "items": { "type": "string", "pattern": "^[a-z0-9_]+$" } }
  }
}
```

Storage: migration §4.3 adds `uses JSONB NOT NULL DEFAULT
'{"llm":false,"capabilities":[]}'` to `tool_manifest` and
`capability_manifest`; `ToolManifestRow`/`CapabilityRow` and the registry
store functions carry it. Admin validation (`admin/validation.rs`, beside
`unknown_credential_ids`) refuses a `put` where: a referenced capability is
not registered (400, names the missing ones); the list names the manifest's
own name (self-use); any name satisfies `is_reserved_name` (validation.rs:17,
`kubeclaw`/`kubeclaw_*`/`kubeclaw-*`); or (tools only) `uses.llm` is true
**and** a declared credential's catalog entry has `base_url_envs` with a key
that the `kubeclaw-gateway` entry also sets (env collision, §4.6) — 400 naming
the key. Changing `uses` is a manifest change like any other: it takes effect
only through a re-`put` by a caller holding the route's existing grant
(`admin:tools` for `put_tool_route`, registry_routes.rs:100;
`admin:capabilities` for `put_capability_route`, registry_routes.rs:246).
Deleting a capability that another manifest's `uses` names is allowed; the
gateway's live re-read (D8) then refuses the nested call (`target_unknown`).

### 4.3 Migration `0025_workload_gateway.sql` (next free number)

```sql
-- user kind + token epoch (D6)
ALTER TABLE "user"
  ADD COLUMN kind TEXT NOT NULL DEFAULT 'human' CHECK (kind IN ('human','service')),
  ADD COLUMN token_epoch INTEGER NOT NULL DEFAULT 0,
  ADD CONSTRAINT user_service_no_password CHECK (kind = 'human' OR password_hash IS NULL),
  ADD CONSTRAINT user_service_name CHECK (kind = 'human' OR username ~ '^svc:[a-z0-9_]+$');
-- DB-level refusal of the human auth paths (defence in depth under the
-- application checks in §4.10): a service principal may not gain an
-- identity row or a group membership.
CREATE FUNCTION refuse_service_principal() RETURNS trigger AS $$
BEGIN
  IF (SELECT kind FROM "user" WHERE id = NEW.user_id) = 'service' THEN
    RAISE EXCEPTION 'service principals cannot have % rows', TG_TABLE_NAME;
  END IF; RETURN NEW; END $$ LANGUAGE plpgsql;
CREATE TRIGGER identity_no_service BEFORE INSERT OR UPDATE ON identity
  FOR EACH ROW EXECUTE FUNCTION refuse_service_principal();
CREATE TRIGGER group_member_no_service BEFORE INSERT OR UPDATE ON group_member
  FOR EACH ROW EXECUTE FUNCTION refuse_service_principal();

-- manifest `uses` (D7)
ALTER TABLE tool_manifest       ADD COLUMN uses JSONB NOT NULL DEFAULT '{"llm":false,"capabilities":[]}';
ALTER TABLE capability_manifest ADD COLUMN uses JSONB NOT NULL DEFAULT '{"llm":false,"capabilities":[]}';

-- audit attribution (D13)
ALTER TABLE authz_audit ADD COLUMN via TEXT;

-- quota kind (widened exactly as 0007 widened it)
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call'));

-- D9: explicit `llm` grant. Every role that already grants any tool:/capability:
-- invoke gets `invoke llm:messages`, so nothing that could use a tool silently
-- loses nested-LLM access on upgrade -- and, equally, so the grant is a visible
-- row an operator can remove (risk 117).
DO $$ DECLARE r RECORD; BEGIN
  FOR r IN SELECT DISTINCT ro.id, ro.name FROM role ro JOIN role_permission p ON p.role_id = ro.id
           WHERE p.verb = 'invoke' AND (p.resource LIKE 'tool:%' OR p.resource LIKE 'capability:%')
  LOOP
    INSERT INTO role_permission (role_id, verb, resource) VALUES (r.id, 'invoke', 'llm:messages')
      ON CONFLICT DO NOTHING;
    RAISE NOTICE 'D9: granted invoke llm:messages to role %', r.name;
  END LOOP; END $$;
```

Notes: `llm:messages` is a valid resource string
(`rbac::valid_resource_string`, rbac.rs:448, needs `kind:name`; a bare `llm`
as written in the decision log is not — see §12 note 2); `llm:*` also works
and the existing `matches_pattern` wildcard rule covers it. Channel-ceiling
roles (roles bound to a `channel_instance`) are seeded by the same rule, so
the ceiling intersection keeps working; the empty `unverified-ceiling` role
(0023) matches no row and stays empty, so unverified channels cannot spend
nested LLM — correct, fail closed. Buckets: no human buckets are created
(missing bucket = unrestricted for named principals, quota.rs; risk 115).
`authz_audit.via` is nullable and unindexed. `QuotaKind::LlmCall` /
`"llm_call"` is added to `as_str`/`parse` (quota.rs:12-45) so the admin quota
routes accept it.

### 4.4 Listener and configuration

`CoordinatorConfig` gains `gateway_bind: SocketAddr`
(`KUBECLAW_GATEWAY_BIND`, default `0.0.0.0:9003` — **not** 9002, which is
already `admin_bind`, config.rs:145-148 and `deploy/base/coordinator.yaml`
:80-82) and a `GatewayConfig`:

| Key | Env | Default |
|---|---|---|
| `gateway.allowed_models` | `KUBECLAW_GATEWAY_ALLOWED_MODELS` (comma list) | `[TurnDeps.model]` |
| `gateway.max_tokens_cap` | `KUBECLAW_GATEWAY_MAX_TOKENS_CAP` | 8192 |
| `gateway.max_nested_calls_per_turn` | `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN` | 32 |
| `gateway.max_depth` | `KUBECLAW_GATEWAY_MAX_DEPTH` | 3 |
| body cap (fixed) | — | 4 MiB |
| global concurrency cap (fixed) | — | 64 in-flight |

The listener routes exactly `POST /v1/messages`, `POST /mcp` (cycle 2: 404
until then) and `GET /healthz`; any other path or method is 404/405. The
4 MiB body limit and the 64-permit concurrency semaphore apply **before**
authentication (R4). A gateway that has no `KeyRing`, or no broker base URL,
refuses to start the listener (fail closed). `coordinator.yaml` gains the
`gateway` containerPort/Service port 9003 and the env var.

Note: the broker route (proxy.rs `proxy_handler` takes `body: Bytes`, no
`DefaultBodyLimit` anywhere in `crates/broker/src`) inherits axum's 2 MiB
default, so a body reaching the gateway *through the broker* is effectively
≤ 2 MiB; the 4 MiB gateway cap is a ceiling on the listener, not a promise
(§12 note 5). Raising the broker limit is out of scope.

### 4.5 Catalog entry and NetworkPolicy

Operator catalog entry, shipped in `deploy/base/broker.yaml`'s catalog
ConfigMap and in `e2e/manifests/broker-catalog-patch.yaml`:

```json
{ "id": "kubeclaw-gateway", "host": "coordinator.<ns>.svc.cluster.local", "port": 9003,
  "scheme": "http", "base_url_envs": {
    "ANTHROPIC_BASE_URL": "http://broker.<ns>.svc.cluster.local:8443/kubeclaw-gateway" } }
```

(exact field spelling per `catalog.schema.json`'s Host arm; no
`credential_ref`, so `auth_required()` is false and the broker proxies
without a token, catalog.rs:274). The `*.svc.cluster.local` name takes the
existing plain-HTTP, address-filter-exempt path (dns_filter.rs:50). The
broker strips `Host`, `x-kubeclaw-token` and `Authorization`
(proxy.rs:838) and passes `x-api-key` and `x-kubeclaw-delegation` through
untouched. A stock SDK with `base_url=…/kubeclaw-gateway` and
`api_key=<delegation token>` therefore reaches `POST /v1/messages` with the
token in `x-api-key`.

New NetworkPolicy `coordinator-gateway-ingress` in
`deploy/base/coordinator.yaml`, selecting `app: coordinator`, ingress only:

```yaml
ingress:
  - ports: [{protocol: TCP, port: 9000}, {protocol: TCP, port: 9001}, {protocol: TCP, port: 9002}]
  - from: [{podSelector: {matchLabels: {app: broker}}}]
    ports: [{protocol: TCP, port: 9003}]
```

The coordinator has **no** ingress policy today (only `coordinator-egress`),
so any ingress policy selecting it default-denies everything not listed.
The first rule therefore deliberately re-states today's behaviour for
9000/9001/9002 (any source — unchanged, not widened); only the new port is
source-restricted. Workload egress is unchanged (broker + DNS only, §3.1), so
a T2/T3 pod cannot name 9003 at all except through the broker.

### 4.6 Delivery to the callee (turn mode)

A delegation token is minted **only if** the callee's live manifest `uses` is
non-empty (`llm` true or `capabilities` non-empty). `via` = `capability:<n>`
or `tool:<n>`; `mode = turn`; `depth = 1`; `sub`, `turn_id`,
`channel_instance`, `conversation_ref` from the pinned `TurnContext`
(turn/mod.rs:40-46), never from model arguments.

**Capabilities.** Header `x-kubeclaw-delegation: <token>` on the `tools/call`
request only (not on `initialize` or `tools/list`, which never need nested
authority). `CapabilityClient::call_tool` (capability/mod.rs:50) gains a
`delegation: Option<&str>` parameter; `HttpMcpClient::send` (mcp.rs:68) adds
the header when `Some`; `FakeCapability` records it. TTL = the
`HttpMcpClient` request timeout + 5 s. Call sites: `turn/mod.rs:467`
(model-invoked tool) and `turn/hooks.rs:133` (hooks).

**Hooks get it.** A hook is a capability tool with the same identity
contract (hooks.rs:97 mints the same `mint_identity` token as a tool call;
§6.3 "a hook is an MCP tool with a reserved name"), and the headline use case
— RAG embedding in `on_turn_pre`/`on_attachment` — is a hook. A hook
delegation is minted under the same rule (callee `uses` non-empty). To keep
`on_turn_post` meaningful, the turn stays *live* (§4.7) until `on_turn_post`
returns (`run_turn`, turn/mod.rs:1229-1283, step 10 runs after `send_end`).

**Tool Jobs.** `JobRunner::run` (jobs/mod.rs) gains
`delegation: Option<&str>`; the turn loop mints it with TTL
`timeout_seconds + TIMEOUT_SLACK` (k8s.rs:32, made `pub(crate)`) so it
outlives exactly what the run's outer timeout allows. `K8sJobRunner::attempt`
adds a Secret key `delegation` beside `token` (k8s.rs:~764 `stringData`) and
mounts it at `/var/run/kubeclaw/delegation` (a file, same reasoning as the
`token` file in §6.2). When the tool's `uses.llm` is true it additionally sets:

- `ANTHROPIC_API_KEY` — from `secretKeyRef` on that Secret key, **not** a
  literal env value, so the token never appears in the Job spec;
- `ANTHROPIC_BASE_URL` — from the `kubeclaw-gateway` catalog entry's
  `base_url_envs`, folded in by `resolve_base_url_envs` (k8s.rs:242). A
  missing `kubeclaw-gateway` entry fails only this tool call
  (`tool_job_failed`), like a dangling credential. The env config is
  resolved BEFORE the token Secret is created, so a config refusal never leaves
  a Secret behind.

Separately, for ANY tool (not only `uses.llm` ones), a resolved
`base_url_envs` that would set `ANTHROPIC_API_KEY` is refused
(`tool_job_failed`): the name is reserved for the delegation token.

Env exposure of a short-lived, audience-pinned token is accepted for stock-SDK
compatibility (risk 118's bearer-token family); the file remains the
canonical channel.

**Background (service mode):** no per-call delivery. The operator stores the
token minted by `service-token mint` (§4.10) as a Secret and mounts it into
the capability's Deployment however it likes; the capability presents it
exactly as it would a turn token.

### 4.7 Gateway request pipeline

Every gateway request, in this order; any failure ends the request with the
error in §4.12 and **no later step runs**:

1. Concurrency permit (64) and body cap (4 MiB) — pre-auth.
2. Extract the token from `x-api-key` and/or `x-kubeclaw-delegation`; both
   present and different → 400; neither → 401.
3. `verify_delegation` (§4.1) → 401 on any failure.
3a. Request-shape validation for the endpoint (§4.8 for `/v1/messages`, §4.9
   for `/mcp`) → 400. Cheap, in-memory, before any DB work.
4. `depth ≤ max_depth` → else 403 `depth_exceeded`. For `/mcp tools/call` the
   callee's token will be `depth+1`, so additionally require `depth <
   max_depth` (§4.9).
5. Mode check, one DB read (`SELECT kind, status, token_epoch FROM "user"
   WHERE id = sub`): turn mode → `turn_id` must be in the coordinator's
   **live-turn set**, else 401 `turn_ended` (also refuses replay before
   `exp`); service mode → `kind = 'service'` (else 403), `status = 'active'`
   (else 403 `principal_disabled`), `claims.epoch ≥ token_epoch` (else 401
   `token_revoked`). Turn mode relies on `authorize()` for disabled-human
   denial (it denies every decision for a disabled user — the existing
   DB-anchored rule — so step 7 refuses it).
6. **Declared check:** re-read the **live** registered manifest for `via`
   (`tool_manifest` or `capability_manifest` by kind prefix; no snapshot in
   the token) and require it declares the target: `uses.llm` for
   `/v1/messages`, `uses.capabilities ∋ Y` for a capability target. Missing
   `via` manifest → 403 `via_unknown`; undeclared → 403 `not_declared`.
7. **Authorize:** `PolicyEngine::authorize(AuthzRequest { principal: sub,
   verb: Invoke, resource: <target>, channel, via })` where target is
   `llm:messages` or `capability:<Y>`; turn mode passes `channel =
   channel_instance` (ceiling applies), service mode passes `None`.
   `AuthzRequest` gains `via: Option<String>`; `authorize()` writes it to
   `authz_audit.via` on **every** decision (allow and deny). Deny → 403
   `not_permitted`. Steps 4–6 refusals after a verified `sub` also write a
   deny row via a small `audit_gateway_refusal(sub, via, resource, reason)`
   (same table), so a refused nested call is never invisible.
8. **Turn budget** (turn mode): in-process counter keyed by `turn_id`,
   incremented once per request that reached this step, shared by LLM and
   `/mcp` calls across the whole call tree; over
   `max_nested_calls_per_turn` → 429 `nested_budget_exceeded`. Counter is
   best-effort (risk 111).
9. **Quota:** `quota::check_and_consume(pool, sub, channel, kind)` with
   `QuotaKind::LlmCall` for `/v1/messages` (against `sub` **and**, in turn
   mode, `channel_instance`) and `QuotaKind::ToolInvocation` for `/mcp
   tools/call` (against `sub`). `Exceeded` → 429 `rate_limit_error` with
   `retry-after`; `AnonymousDenied` → 403. Quota refusals are not audited
   (`quota.rs` header: only authz writes audit rows).
10. Perform the operation (§4.8 / §4.9).

**Live-turn set.** `TurnDeps` gains `live_turns: Arc<LiveTurns>`
(`Mutex<HashMap<String /*turn_id*/, AtomicU32 /*budget used*/>>`).
`run_turn` registers `ctx.turn_id` first and removes it through an RAII guard
after `on_turn_post` returns, on every exit path including panic/early
return. A coordinator restart empties the set, so every outstanding turn
token dies (fail closed). Budget counters live in the same map entry and are
dropped with it. A turn whose id is already live is refused: an `error!` is logged, no
LLM, tool or hook work runs, no tokens are minted, and the channel gets a fixed
generic terminal error. The first turn's live entry and budget are untouched.

### 4.8 `POST /v1/messages`

Request validation is §4.7 step 3a — after token verification, **before** any
DB work; a failure is the 400 below. The body must parse as a JSON object; `model` a string in
`gateway.allowed_models` else 400 `model_not_allowed`; `max_tokens` an
integer ≤ `gateway.max_tokens_cap` (absent or larger → 400
`invalid_request_error`); `messages` an array. No other inspection: the body
is forwarded **byte-for-byte** (tools, system, `stream`, metadata pass
through).

Upstream call: `AnthropicProvider` gains `forward(body: Bytes, version:
Option<&str>) -> reqwest::Response`, posting to
`{broker_base_url}/anthropic/v1/messages` with the coordinator's own broker
token (`mint_token`, anthropic.rs:141, sent in `TOKEN_HEADER` as at
anthropic.rs:449) and `anthropic-version` taken from the caller or the
provider default. No caller header (`x-api-key`, `x-kubeclaw-delegation`,
`anthropic-beta`, anything else) is forwarded. The 300 s request timeout
(anthropic.rs:58) applies.

Response: a `stream: true` request streams the upstream SSE body to the
caller unchanged (chunked tee that also scans `message_start`/`message_delta`
`usage` using the existing `decode_sse_event`'s usage parsing for the log
line only; scan buffer capped by the existing `MAX_SSE_BUFFER_BYTES`
discipline). A non-streaming response is buffered up to 8 MiB (larger → 502)
to read `usage`, then returned unchanged. **Upstream non-2xx responses
(including 429/529 and their `retry-after`) pass through status, body and
`retry-after` unchanged.** The upstream `request-id` response header, when present,
is also passed through to the caller and logged as `request_id` on the `gateway.llm`
line (omitted when absent); no other upstream header is forwarded. A transport failure to the broker → 502 with the
§4.12 shape. The gateway never retries.

### 4.9 `/mcp` (cycle 2)

Stateless streamable-HTTP MCP on `POST /mcp`, same auth as §4.7 steps 1–7
(`GET /mcp` → 405; no session ids are issued, none are read). Methods:

- `initialize` → `protocolVersion` echoed from the client when supported
  (else the coordinator's `MCP_PROTOCOL_VERSION`), `capabilities:
  {tools: {}}`, `serverInfo.name: "kubeclaw-gateway"`. `notifications/*` →
  202 empty. `ping` → `{}`.
- `tools/list` → for each capability `Y` in the **live** `uses.capabilities`
  of `via` that exists and for which `authorize(sub, invoke, capability:Y,
  channel)` allows (one audited decision per `Y`), the coordinator calls `Y`'s
  `tools/list` with a fresh identity token and returns its tools named
  **`<Y>__<tool>`** — `tools::qualify` (turn/tools.rs:89) is the one place the
  turn loop builds model-visible capability tool names (the architecture
  spec's `<capability>/<tool>` shape is not used: `/` is not legal in the
  Anthropic tool-name charset an MCP client may forward to a model, §12 note
  4). Names `kubeclaw/…` are never listed; if two listed tools qualify to the
  same name, both are omitted (mirrors the turn loop's collision rule). An
  unreachable `Y` is skipped (fail open on enumeration, fail closed per call,
  as for hooks).
- `tools/call` → resolve `name` to `(Y, raw)` by longest prefix `Y__` over
  `uses.capabilities` (deterministic; the remainder is passed verbatim). A
  raw name starting `kubeclaw/` → 403 `hook_not_callable`. Then §4.7 steps
  6–9 for target `capability:Y` (`tool_invocation` quota against `sub`).
  The callee is invoked through the **existing** `HttpMcpClient::call_tool`
  with: a fresh identity token `mint_identity(sub, channel_instance,
  conversation_ref, aud=Y)` — in service mode both context strings are the
  empty string `""` (the identity token has no optional fields,
  token.rs:53-62; documented in §6) and `sub` is the service principal's id —
  and, iff `Y`'s live `uses` is non-empty, a **child delegation** token:
  `via = capability:Y`, same `sub`/`mode`/`turn_id`/`channel_instance`/
  `conversation_ref`/`epoch`, `depth = claims.depth + 1`, TTL =
  `min(parent remaining, call timeout + 5 s)`. The callee is unchanged: it
  verifies identity as today and reads `x-kubeclaw-delegation` only if it
  wants nested authority. A transport error becomes `isError: true` content
  (turn/mod.rs:476-490 behaviour); the callee's `CallToolResult` is otherwise
  returned unchanged.

**Depth.** Coordinator→X is depth 1. X→`/mcp`→Y mints Y at depth 2; Y→Z at 3;
Z→W would be 4 > `max_depth` (3) and is refused at the gateway (403
`depth_exceeded`) before `W` is dialled. The turn budget (§4.7 step 8) is
shared by the whole tree because every hop carries the same `turn_id`.

### 4.10 Service principals and admin verbs

A service principal is a `user` row (`kind = 'service'`, username
`svc:<capability>`) so it composes with roles, quota buckets, disable/enable
and audit unchanged. `:` is excluded from human usernames by
`valid_username` (rbac.rs:32), which is exactly what lets this namespace be
un-claimable by a human; a new `store::identity::create_service_principal`
(validating `^svc:[a-z0-9_]+$`) is the only creator, and admin routes keyed by
username (disable/enable, role bind, quota) accept the `svc:` form via a
`valid_service_principal_name`; no `valid_principal_name` helper exists (it was
dropped as having no caller).

Admin routes and verbs (all `require_admin_grant("admin:capabilities")`, so
each is audited by `authorize()`):

- `kubeclaw-admin capability service-token mint <cap> [--ttl-secs N]` —
  the capability must be registered. Creates `svc:<cap>` if absent
  (idempotent) **and**, on creation only, default buckets `llm_call` and
  `tool_invocation` (capacity 60, refill 60 per hour = `60/3600` per second).
  Mints a `mode: service` delegation token (`via = capability:<cap>`,
  `epoch = token_epoch`, `depth = 1`). `--ttl-secs` default 2 592 000 (30
  d), max 7 776 000 (90 d), larger → 400. Output via the existing
  `CredentialOutArg` (stdout or file; never logged).
- `… service-token rotate <cap>` — `token_epoch += 1` in one `UPDATE …
  RETURNING`, then mints a new token at the new epoch. Old tokens are refused
  immediately by step 5 (`epoch < token_epoch`).
- Disable/enable reuse `kubeclaw-admin user disable|enable svc:<cap>`; step 5
  checks `status` on every request.
- `capability delete <cap>` additionally bumps `token_epoch` and disables
  `svc:<cap>` if it exists (a later re-registration under the same name must
  not inherit a stale principal's grants or live tokens).
- The operator grants the principal capabilities exactly as for a human:
  `role put` + `role bind --user svc:<cap>`. Roles bind **only directly**:
  `kind='service'` is refused by local password login and `set-password`
  (`password_hash` stays NULL; DB CHECK), OIDC login/auto-provision,
  `link_identity`, and group `add_member` (application check returning 400,
  plus the DB triggers of §4.3).

### 4.11 Audit and logs

`authz_audit.via` holds `capability:<n>` / `tool:<n>` for every gateway
decision and `NULL` for all pre-existing paths; `AuditRowResponse`
(`admin/audit_routes.rs`) and `kubeclaw-admin audit` expose it. A gateway
LLM request also emits one structured `tracing::info!` line on completion:
`target="gateway.llm"` with `sub`, `via`, `mode`, `model`, `status`,
`input_tokens`, `output_tokens` (absent usage → fields omitted, never `0`).
Refusals before a verified `sub` (steps 1–3) emit a `warn!` with the reason
and no token material.

### 4.12 Errors

Every refusal is an Anthropic-shape body `{"type":"error","error":{"type":
T,"message":M}}`; messages are fixed strings (no internal detail, no claim
values).

| Status | `error.type` | Cause |
|---|---|---|
| 400 | `invalid_request_error` | bad JSON; `/mcp`: duplicate keys in the request or `params`, unknown tool name, `ambiguous tool name`; `max_tokens` missing/over cap; both headers present and different (`conflicting_credentials`); `model_not_allowed` carries that message |
| 401 | `authentication_error` | no token; any `verify_delegation` failure; `turn_ended`; `token_revoked` |
| 403 | `permission_error` | `depth_exceeded`; `principal_disabled`; `via_unknown`; `not_declared`; `not_permitted`; `hook_not_callable`; `target_unknown` (§13 C5: a `uses.capabilities` entry no longer registered); wrong `kind`; `AnonymousDenied` |
| 404/405 | `not_found_error` | unknown path/method |
| 408 | `request_timeout` | the request body was not fully received within 30 s (pre-auth); other body-read errors are 400 `invalid_request_error` |
| 413 | `request_too_large` | body over 4 MiB (the only 413 cause); a `Content-Length` over the cap is refused 413 up front, before any body is read, on both `/v1/messages` and `/mcp` |
| 429 | `rate_limit_error` | quota (`retry-after`); `nested_budget_exceeded`; concurrency cap |
| 500 | `api_error` | internal failure (e.g. database) |
| 502 | `api_error` | broker/capability transport failure |
| 504 | `timeout_error` | `/mcp` request exceeded its 35 s overall deadline (`gateway_timeout`) |

Upstream LLM errors pass through verbatim (§4.8).

Also: a request whose top-level JSON object repeats a key is 400 `invalid_request_error` (so a duplicate `model`/`max_tokens` cannot slip past the allow-list), and the gateway never follows upstream redirects.

## 5. D0 — the §5.4 prerequisite (cycle 1, first task)

Arch §5.4: "the coordinator refuses to mint a token for a credential the
invoking principal does not hold." The code survey for this spec found **no**
runtime enforcement: the only `credential:<id>` string in coordinator code is
the e2e *seeding* command (`bin/kubeclaw-coordinator.rs:987-1013`, granting
the credential alongside the tool); `K8sJobRunner::attempt` mints from
`credential_ids(tool, catalog)` (jobs/k8s.rs:746-756, jobs/mod.rs:140) which
checks tunnel/verify entries only; `run_one_tool_call` re-authorizes
`tool:<name>` only (turn/mod.rs:355-363). This is **unverified at runtime**,
so task 1 is a failing test:

> Principal P holds `tool:X` but not `credential:C`; tool X declares
> credential C. Run the turn loop's tool call for X. Assert the minted broker
> token does **not** name C and the call fails closed with an `isError`
> result.

- If it fails (expected): enforce in the turn loop, before `jobs.run`
  (turn/mod.rs, in the `ToolSource::Registry` arm), `authorize(principal,
  invoke, credential:<id>, channel)` for **every** declared credential
  (audited by `authorize()`); any deny refuses the tool call with an
  `isError` result naming the credential id, no Job created. Positive
  control: P additionally granted `credential:C` → the call proceeds and the
  token names C. Mutation: remove the check → the negative test fails.
- If it passes: record the file:line evidence of the existing check in
  `docs/PROJECT-STATE.md`, keep the test as a regression test, and move on.

Either way the nested-call design assumes this invariant: delegation lets a
tool Job reach the gateway, never to spend a credential its user lacks.

## 6. Author contract (documented for third parties, U1)

New `docs/` section "Using the LLM and other capabilities from a
capability or tool". Declare `uses` in the manifest (§4.2). Then:

**In-turn, in a capability.** The coordinator's `tools/call` carries
`x-kubeclaw-delegation`. Read it from the inbound request and use it as the
credential for the gateway; do not log it, do not persist it (it dies with the
turn). Snippets (each verified by the plan against the pinned SDK version in a
conformance fixture, or the doc line is dropped):

- TypeScript (`@modelcontextprotocol/sdk`): in the tool handler,
  `extra.requestInfo?.headers['x-kubeclaw-delegation']`.
- Python (`mcp` FastMCP, streamable-http): `ctx.request_context.request.headers
  .get("x-kubeclaw-delegation")` (the Starlette request).
- Rust (`rmcp`): the `http::request::Parts` in the request-context
  extensions, `.headers.get("x-kubeclaw-delegation")`.

Then call the gateway with a stock client:
`Anthropic(base_url=f"{BROKER}/kubeclaw-gateway", api_key=<token>)` /
`new Anthropic({baseURL, apiKey})`. Because the SDK appends `/v1/messages`,
no custom client code is needed. For another capability, speak MCP
streamable-HTTP to `{BROKER}/kubeclaw-gateway/mcp` with the token in
`x-kubeclaw-delegation` (or `x-api-key`) — cycle 2.

**In a tool Job.** `ANTHROPIC_API_KEY` and `ANTHROPIC_BASE_URL` are set when
`uses.llm` (a stock SDK with default constructor just works); the token is
also at `/var/run/kubeclaw/delegation`.

**Background (service mode).** Ask the operator for a service token
(`capability service-token mint <cap>`), store it as a Secret, present it the
same way. The principal is `svc:<cap>`: its grants and quota are whatever the
operator bound; in service mode the identity token sent to callee
capabilities has empty `channel_instance` and `conversation_ref`.

**What a caller must expect:** 401 `turn_ended` after the turn ends (do not
cache the token), 429 with `retry-after`, 403 for anything undeclared or not
permitted for the *user* — a capability that declares `uses` still fails for
a user who cannot use the target. A model not in the install's allow-list is
400.

## 7. Reference vehicle (D18)

`reference/capability-summarise` (Rust, axum, modelled on
`reference/capability-echo/src/main.rs`: broker `GET /keys` identity
verification unchanged): one tool `summarise {text}`. It reads
`x-kubeclaw-delegation` from the request and POSTs a hand-built Anthropic
Messages body with a plain `reqwest` client configured with **only** a base
URL and an api key header (`x-api-key`) — the same wire behaviour as an
unmodified SDK, no kubeclaw crate beyond identity verification. Manifest:
`uses: {llm: true}`. Cycle 2 adds a second tool `summarise_via_echo` that
calls `capability-echo` through `{BROKER}/kubeclaw-gateway/mcp` (manifest
`uses.capabilities: ["echo"]`). Reference adapters are test vehicles, not
products — no polish, no retries. An `e2e/manifests/capability-summarise.yaml`
mirrors `capability-echo.yaml`; the e2e mock LLM (`reference/fake-llm`) is
the upstream.

## 8. Tests

All three levels. Every "X did not happen" assertion has a **positive
control** (the identical request, minimally changed so it must succeed);
every security property has a **mutation check** (§8.4).

### 8.1 Unit

- `token.rs`: `mint_delegation`/`verify_delegation` round trip; shape rules
  (turn without `turn_id`; service without `epoch`; service with
  `channel_instance`; `depth = 0`); `aud` required (token minted without
  `aud` refused; wrong `aud` refused); expiry (no leeway); unknown `kid`;
  **typ confusion in every direction** (§4.1 matrix) — each as a
  well-formed-and-correctly-signed token differing only in `typ`, the
  token.rs:810/866/960 discipline, so only the `typ` check can reject it,
  plus a positive control per direction.
- `quota.rs`: `LlmCall` `as_str`/`parse` round trip; admin route accepts
  `llm_call`.
- `admin/validation.rs`: `uses` refusals (unknown capability, self, reserved
  name, env collision) each with a positive control.
- `rbac.rs`: `valid_resource_string("llm:messages")`/`("llm:*")` true.
- Gateway pure logic: **intersection matrix** — (declared ∈ {yes,no}) ×
  (authorize ∈ {allow,deny}) × (mode ∈ {turn,service}) for both targets: only
  yes/allow passes; channel ceiling honoured in turn mode (principal holds
  `llm:messages`, channel ceiling does not → deny; positive control: ceiling
  grants it); depth boundary (`max_depth` ok, `+1` refused; `/mcp` boundary
  `depth = max` refused); budget boundary (32nd ok, 33rd 429, counter shared
  between an LLM and an `/mcp` call); `turn_ended` (turn removed → 401;
  positive control while live); epoch (`epoch == current` ok,
  `current - 1` refused); both-headers conflict/equal; request validation
  (model, `max_tokens` cap boundary); name resolution by longest prefix and
  `kubeclaw/` refusal.

### 8.2 Integration (real Postgres, fake LLM upstream, fake capability)

- Migration `0025`: applies on a populated DB; D9 seeds exactly the roles
  that had a `tool:`/`capability:` invoke (role with only `admin:users` is
  not seeded — positive control: its sibling is), emits one NOTICE per
  seeded role; DB triggers/CHECKs refuse an `identity` row, `group_member`
  row and `password_hash` for a service principal and a malformed `svc:` name.
- Gateway against the real policy engine and pool: `/v1/messages` happy path
  returns the fake upstream's body byte-identically and asserts the upstream
  saw the **coordinator's** broker token and neither `x-api-key` nor
  `x-kubeclaw-delegation`; SSE stream passes through chunk-ordered; upstream
  429 + `retry-after` passes through; `llm_call` bucket: N allowed then 429,
  channel bucket exhausted independently; `authz_audit` row has `via` on
  allow and deny; human-auth refusals for service kind (password login,
  OIDC provision, `link_identity`, `add_member`); service disable/enable
  flips behaviour on the next request; rotate refuses the old token
  immediately and accepts the new; `capability delete` disables `svc:<cap>`;
  live manifest re-read: re-`put` removing `uses.llm` refuses the next call
  with the *same* token.
- D0 test (§5) and its positive control.
- Cycle 2: `/mcp` against a fake capability: `tools/list` shows only the
  intersection; hook names absent and refused; `tools/call` forwards a fresh
  identity token (sub = charged principal) and a child delegation at
  `depth+1` only when the callee `uses` something (fake records headers);
  depth-4 chain refused before the fake is dialled (positive control:
  depth-3 chain reaches it); `tool_invocation` quota against `sub`.
- Turn loop: a delegation header reaches a fake capability only when its
  `uses` is non-empty (negative: empty `uses` → header absent; positive
  control: non-empty → present); hooks likewise; tool Job spec has the Secret
  key, the file mount and `secretKeyRef` env only when `uses.llm`; turn guard
  removes the id on early return and panic.

### 8.3 End-to-end (minikube + Cilium, mock LLM)

Positive: user with `capability:summarise` and `llm:messages`; the
`summarise` capability (via broker, T2) answers a turn using the mock LLM;
`authz_audit` shows the user-via-capability row; the mock LLM saw exactly one
upstream call with the coordinator's credential. Background: a minted service
token drives the same call without any turn.

Negatives (each paired with a positive control as above):
`uses` undeclared (manifest without `uses.llm` → 403 `not_declared`); user
lacking `llm:messages` (→ 403 `not_permitted`, mock LLM saw **zero** calls);
disabled service principal; rotated service token (old 401, new 200); depth
exceeded (cycle 2); post-turn replay (token captured during the turn,
replayed after → 401 `turn_ended`, within `exp`); the **broker refuses** a
delegation token (`x-kubeclaw-token: <delegation>` to any credentialled route
→ rejected, upstream saw nothing); **T3 cannot reach the gateway directly**:
a T3 pod's request to `coordinator:9003` times out, while the same request
through `broker/kubeclaw-gateway/…` with a valid token succeeds (positive
control); and `9003` ingress admits only the broker (a plain non-broker pod
in the namespace without egress restrictions is refused at 9003 but reaches
9002 as before — proving the new policy narrowed only the new port).

### 8.4 Mutation checks (atomic mutate / test / restore, then `touch`)

Each: apply the mutation, confirm the named test fails, restore, confirm it
passes. (1) skip the `typ` check in `verify_delegation` → typ-confusion test;
(2) drop `set_audience` → missing-`aud` test; (3) skip the live-turn check →
post-turn replay (unit and e2e); (4) skip the epoch comparison → rotated
token test; (5) skip the declared check → undeclared-`uses` test; (6) skip
`authorize` → user-lacking-grant test; (7) ignore `channel` in `authorize` →
ceiling test; (8) skip the depth check → depth test; (9) skip the budget
increment → budget test; (10) skip `llm_call` consumption → quota test; (11)
forward the caller's `x-api-key` upstream → header-hygiene test; (12) leave
out `via` in the audit insert → audit test; (13) drop the service-kind
refusal on any one human path → that path's test; (14) drop the D0 credential
check → D0 test; (15) widen the NetworkPolicy ingress to any source → e2e
9003 test; (16) list `kubeclaw/` hooks → hook test. The plan must record each
mutation's before/after result.

## 9. Accepted risks (continuing PROJECT-STATE §4 numbering from 111)

111. **`replicas: 1` assumption.** The per-turn budget counter and the
     live-turn set are in coordinator memory. With more than one replica a
     turn token could be presented to a replica that does not know the turn
     (refused — fail closed) but the budget could be split across replicas.
     The quota buckets (Postgres) remain the hard bound; the counter is
     best-effort. Revisit with any multi-replica coordinator work.
112. **`via` attribution is best-effort under workload collusion.** `via` is
     the manifest the coordinator minted the token for; a capability that
     hands its delegation token to another workload lets that workload act
     "as" it until the turn ends or the token expires. The *charged
     principal* is never forgeable; only the `via` label and the `uses`
     declaration it implies can be lent.
113. **Offline `mint-workload-token` has no allow-list for capability
     Deployments** (pre-existing): an operator with the keyring can mint any
     broker token; unchanged by this spec, noted because delegation makes a
     capability's network position more valuable.
114. **Tool Jobs are not `/mcp` targets** (D16). A tool Job can *call* the
     gateway but cannot be called by another workload; future work.
115. **Quota counts calls, not tokens.** One `llm_call` is one request
     regardless of size; `max_tokens_cap` and the body cap bound a single
     call's cost, and a named human with no `llm_call` bucket is
     unrestricted by the existing missing-bucket rule (bounded only by the
     per-turn budget and `llm_turn`).
116. **Service tokens are bearer credentials until rotated or expired.**
     Anyone holding one can act as `svc:<cap>` within that principal's
     grants and buckets for up to 90 days; mitigations are rotate-on-demand,
     disable, short `--ttl-secs`, and the default 60/h buckets.
117. **The D9 migration grants nested-LLM spend broadly.** Every role that
     could use any tool or capability can, after upgrade, let a *declared*
     capability spend LLM calls on its users' behalf. It is explicit, visible
     in `role get`, and removable per role; the alternative (no seeding)
     would silently break every installed capability that later declares
     `uses.llm`.
118. **Delegation tokens traverse the broker and (for tool Jobs) the process
     environment.** They are short-lived, audience-pinned to the gateway,
     refused by the broker for credential spending, and die with the turn;
     but a capability or tool that logs its `ANTHROPIC_API_KEY`/inbound header
     leaks a token valid until turn end.

## 10. Out of scope

MCP sampling; an OpenAI-compatible endpoint; token-based metering; a
multi-replica coordinator (risk 111); tool Jobs as `/mcp` targets (risk 114);
per-model or per-user model allow-lists; response caching; gateway-side
retries; a UI for service tokens.

## 11. Docs and amendments (the implementation makes these edits)

**Architecture spec §3** — append after "…never dial out except through the
broker.":

> **Amended 2026-10-02** (`docs/specs/2026-10-02-v2-capability-composition.md`,
> R4): workloads (T2, T3) may reach exactly one coordinator surface in
> addition to the broker's routes — the workload gateway listener
> (`gateway_bind`, default `:9003`) — and only through the broker's
> `kubeclaw-gateway` passthrough route, never directly. The listener serves
> only `/v1/messages`, `/mcp` and `/healthz`, enforces a 4 MiB body cap and a
> global concurrency cap of 64 before authentication, and authenticates every
> request with a coordinator-signed `typ:"delegation"` token that no workload
> can mint and the broker refuses. "No tool talks to the coordinator" is
> restated as: no tool talks to the coordinator except this one authenticated,
> broker-fronted surface.

**Architecture spec §3.1** — append to the policy block and text:

> **Amended 2026-10-02** (same spec, R4): the static workload policy is
> unchanged — workload egress is still `broker:8443, restricted-dns:53` only.
> The coordinator gains one ingress rule: `ingress ALLOW ← broker on
> coordinator:9003`, and nothing else may reach 9003. The gateway is a
> *passthrough catalog entry* (`kubeclaw-gateway`, no `credential_ref`), the
> same mechanism §3.1 already prescribes for any destination a workload needs;
> the allow-list stays in operator-managed broker config.

Also: **§4.4** — new bucket kind `llm_call`, one per gateway LLM request, and
service principals' default buckets; **§5.4** — the credential check at mint
(D0), cited with its test; **§6.2** — the tool contract lists
`/var/run/kubeclaw/delegation` and the `uses.llm` env pair; **§6.3** — the
capability contract documents `x-kubeclaw-delegation`, `uses`, and the
aggregated `/mcp`.

**PROJECT-STATE:** §4 risks 111–118 (§9); an **upgrade note** (also in
`docs/INSTALL.md`) stating that migration 0025 grants `invoke llm:messages` to
every role holding any tool/capability invoke, with the NOTICE lines to look
for, that `gateway_bind` defaults to 9003 and the `kubeclaw-gateway` catalog
entry must be present for tool Jobs with `uses.llm`; the gate numbers; the D0
outcome with evidence.

**Docs:** the §6 author-contract section; an operator section for
`service-token mint|rotate`, `uses` review at registration (granting `uses`
is granting spend authority), and the `gateway.*` settings.

## 12. Code-vs-decision notes (resolutions baked into the sections above)

1. **Gateway port.** The decision log's `:9002` collides with the existing
   admin listener (`crates/coordinator/src/config.rs:145-148`,
   `deploy/base/coordinator.yaml:80-82`); resolved to `9003`.
2. **Resource string.** `llm` alone is not a valid grant
   (`crates/store/src/rbac.rs:448`, `valid_resource_string` requires
   `kind:name`); resolved to `llm:messages` (`llm:*` also works).
3. **Admin grant for `uses`.** Capability `put` is gated by
   `admin:capabilities` (`admin/registry_routes.rs:246`), tool `put` by
   `admin:tools` (`:100`); each keeps its own grant.
4. **Tool naming.** The turn loop qualifies capability tools as
   `<capability>__<tool>` (`turn/tools.rs:89`); `/mcp` uses the same.
5. **Body cap.** The broker has no `DefaultBodyLimit` (`proxy.rs`
   `proxy_handler` takes `Bytes`), so axum's 2 MiB default bounds anything
   arriving via the route; the 4 MiB gateway cap is a listener ceiling.
6. **Principal name.** `svc:<capability>` is outside `valid_username`
   (`rbac.rs:32`) on purpose (no human can claim it); admin routes accept the
   `svc:` form directly (a `valid_principal_name` helper was planned and
   removed: no caller).
7. **Flag name.** Existing mint verbs use `--ttl-secs`
   (`bin/kubeclaw-admin.rs`, channel-token mint); the new verbs match.
8. **Coordinator ingress.** No ingress policy exists today
   (`deploy/base/coordinator.yaml` has only `coordinator-egress`); the new one
   re-states the existing ports to avoid default-denying them.
9. **D0.** No runtime credential check found (§5); proven by test, not
   assumed.
10. **Identity token fields.** `IdentityTokenClaims` has no optional fields
    (`token.rs:53-62`); service-mode identity tokens carry empty strings.
11. **`via` format.** Kind-prefixed (`capability:`/`tool:`) because tool and
    capability names share one charset and can collide.

## 13. Plan-time corrections (2026-10-02, binding; supersede the sections cited)

Found while writing `docs/plans/2026-10-02-v2-capability-composition.md`
and verified against the code by the controller.

- **C1 (§4.5) — catalog entry needs `position`.** `catalog.schema.json`
  lists `position` as required on the Host arm; the `kubeclaw-gateway`
  entry carries `"position": "header"` (inert: no `credential_ref`).
- **C2 (§4.5) — broker egress.** `broker-egress` in
  `deploy/base/networkpolicy.yaml` admits DNS only; every upstream needs its
  own `to:` clause. Add one for `app: coordinator` on TCP 9003, in the base
  and in `e2e/manifests/broker-egress-patch.yaml` (which replaces the whole
  list). Without it the passthrough route cannot connect.
- **C3 (§4.5) — base catalog.** The base catalog is deliberately empty
  (`deploy/base/broker.yaml`, INSTALL §8). The `kubeclaw-gateway` entry ships
  in the base with the `kubeclaw` namespace in its host; INSTALL tells
  operators on another namespace to edit it, as for every other entry.
- **C4 (§4.8) — usage scanning.** `decode_sse_event` yields only the
  cache-summed `input_tokens` and never reads `message_delta.usage.output_tokens`.
  The gateway uses its own small scanner for raw `input_tokens` and
  `output_tokens`; absent fields are omitted from the log line, never `0`.
- **C5 (§4.12) — `target_unknown`.** Added to the error table: 403
  `target_unknown` when a `uses.capabilities` entry names a capability that is
  no longer registered. Internal DB failure → 500 `api_error`.
- **C6 (§5) — D0 is behaviour-changing.** An install whose users hold
  `tool:X` but not `credential:<C>` for X's credentials fails closed after
  upgrade. PROJECT-STATE and INSTALL upgrade notes say so, beside the D9 note.
- **C7 (§4.3, D9) — seeding vs `unverified-ceiling`.** The D9 rule seeds any
  role with a `tool:`/`capability:` invoke, so an operator-widened
  `unverified-ceiling` is seeded too; the default empty role is not, so
  nested LLM from `verification: none` channels is denied by default.
- **C8 (§4.10) — retirement deletes grants.** `capability` delete's
  `retire_service_principal` bumps the epoch, disables, **and deletes the
  principal's direct `role_binding` rows** in one transaction, so a
  re-registered capability of the same name inherits neither tokens nor
  grants even if its principal is re-enabled.
- **C9 (§8.3) — e2e fixtures.** `seed-e2e-fixture` gains test-only
  `--capability-uses`/`--tool-uses`, and fake-llm gains a test-only call
  counter, so e2e can set `uses` and assert "no upstream call happened".
- **C10 (§6) — SDK snippets.** No MCP SDK version is pinned in this repo, so
  only the Rust vehicle's header read is documented as verified; the
  TypeScript/Python lines are omitted rather than shipped unverified.
- **C11 (§4.9) — target-less `/mcp` methods.** `initialize`, `ping` and
  `notifications/*` run §4.7 steps 1–5 only (no target to declare or
  authorize). A `tools/call` name matching no `<Y>__` prefix in the live
  `uses` → 400 `invalid_request_error`. Child-delegation TTL = the parent's
  remaining `exp`, read from the already-verified token.
