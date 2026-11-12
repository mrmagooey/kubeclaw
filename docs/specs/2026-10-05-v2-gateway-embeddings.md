# KubeClaw v2 — gateway embeddings and the operation shape (interface gap G4)

STATUS: APPROVED — auto-develop round 1 (design decision log approved
2026-10-05). Base: `v2` @ `90cfddc5`. Roadmap:
`docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G4; the OpenAI-compatible
chat follow-up is tracked there as G4b).

Binding authority: `docs/specs/2026-10-02-v2-capability-composition.md` (the
workload gateway: delegation tokens, the `uses` ∩ `authorize` intersection,
the ordered pipeline of §4.7, per-turn nested budget, quota charging, the
credential-less `kubeclaw-gateway` broker passthrough) and
`docs/specs/2026-09-12-v2-architecture-design.md` (the coordinator holds no
provider key; the broker injects it; authorization = grants ∩ channel
ceiling). This spec does not change `authorize()`, the unverified-ceiling
rule, the broker, `POST /v1/messages`' wire contract, or the turn loop. It
adds one gateway operation (embeddings) and extracts the shape that lets the
next one be additive.

## 1. Why

The user's aim: *"ensure that the foundational capabilities and interfaces
are designed so that kubeclaw can support a wide range of agentic usage, not
necessarily that rag is built into the product"*, and *"Kubeclaw needs to
have the interfaces designed so that these third party systems can safely be
used by channels and other capabilities, and so that any llm usage required
by the capability can run safely through kubeclaw."*

Today the workload gateway is one operation hard-wired end to end:

- `POST /v1/messages` is the only model route
  (`crates/coordinator/src/gateway/mod.rs` `router()`); an embeddings call —
  the first thing any retrieval-style capability needs — has no route, so a
  capability that needs one must hold a provider key itself or bypass the
  gateway, and with it the user's grant, the channel ceiling, the per-turn
  budget, the quota and the audit row.
- The upstream is hard-coded: `AnthropicProvider::forward`
  (`crates/coordinator/src/llm/anthropic.rs` ~151) posts to
  `{broker}/anthropic/v1/messages` and mints a token naming the constant
  credential `anthropic` (`ANTHROPIC_CREDENTIAL`, line 32). Nothing about the
  gateway pipeline (permit → body cap → token → validate → depth → mode →
  declared → authorize → budget → quota → forward) is Anthropic-specific, yet
  it is written inside `messages.rs`, so a second operation would copy it.
- The quota kinds, the manifest's `uses` (`{llm, capabilities}`), the
  resource namespace (`llm:messages`) and the error shape (Anthropic's
  `{"type":"error","error":{…}}`) all assume one operation. A stock OpenAI
  embeddings client cannot talk to the gateway at all.

All of it is *interface*: which operations a workload may call through
KubeClaw, how they are declared, granted, charged and audited, and how a
third party reaches them with an unmodified SDK. What a capability builds on
top (chunking, an index, retrieval) is out of scope; the turn loop does **not**
use embeddings.

## 2. Decisions

| # | Decision |
|---|----------|
| D1 | **Scope.** One typed operation, embeddings, plus an internal gateway `Operation` abstraction (validator, upstream route, authz resource, quota kind, usage extractor, error shape, forwarding headers) so a further operation is additive. OpenAI-compatible **chat** is a tracked follow-up (G4b) reusing the abstraction. Multiple upstreams per operation and per-model routing are out of scope. The turn loop never calls embeddings: this is an interface for capabilities and tools, not built-in RAG. |
| D2 | **Wire.** `POST /v1/embeddings`, OpenAI-compatible request and response (`{model, input, encoding_format?, dimensions?, user?}` → `{object, data:[{object, embedding, index}], model, usage}`); unknown request fields pass through untouched (the body is forwarded verbatim). |
| D3 | **Upstream.** `KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM` = a broker catalog entry id (which is also the credential id minted into the coordinator's token); `KUBECLAW_GATEWAY_EMBEDDINGS_PATH` (default `/v1/embeddings`); `KUBECLAW_GATEWAY_EMBEDDINGS_MODELS` (comma allow-list, required non-empty when the upstream is set). Upstream unset ⇒ the route answers `404 operation_not_configured` in the OpenAI shape. Model match is exact (no case-folding, no trimming of the request value). |
| D4 | **Forwarding.** `AnthropicProvider::forward` is generalised to a generic `UpstreamClient::forward(route, body, extra_headers)` with identical guarantees: verbatim body; the upstream request carries ONLY the coordinator's token, `content-type` and the operation's allow-listed extra headers; one attempt, no retry; redirects never followed; 300 s timeout. `POST /v1/messages` stays byte-for-byte unchanged on the wire; the existing `crates/coordinator/tests/gateway_pipeline.rs` tests are the regression gate. |
| D5 | **Authorization.** Resource `llm:embeddings`; manifest `uses.embeddings: bool` (consistent with `uses.llm`; moving to `uses.operations[]` later is a manifest version bump — recorded, not built). Effective authority = declared ∩ `authorize(Invoke, llm:embeddings)` with the channel ceiling in turn mode. The grant is **not** seeded onto existing roles, so an unverified channel (empty `unverified-ceiling`) gets no embeddings by default; no ceiling code changes — the existing intersection does it and a test pins it. One embedding call counts as one nested call in the shared per-turn budget (intended, documented). |
| D6 | **Credential headers: unchanged.** `/v1/embeddings` uses exactly the existing two-header rule of `/v1/messages` and `/mcp`: `x-api-key` or `x-kubeclaw-delegation`; both present with different values ⇒ `400 conflicting_credentials`; neither ⇒ `401 no_token`. `Authorization` is never read on ANY gateway route (it is ignored, never a credential, never forwarded). An OpenAI-SDK user sets a placeholder `api_key` and passes the token as `default_headers={"x-kubeclaw-delegation": token}`. (The approved design's Bearer acceptance was DROPPED, see R1.) |
| D7 | **Validation and bounds.** JSON object, no duplicate top-level keys; `model` allow-listed (exact); `input` a non-empty string, or a non-empty array of ≤ 256 items each a string or an array of integers; shared 4 MiB body cap; buffered response cap `KUBECLAW_GATEWAY_EMBEDDINGS_MAX_RESPONSE_BYTES` (default 8 MiB, same as messages); over cap ⇒ `502 upstream_response_too_large`; no streaming. |
| D8 | **Quota and metering.** New quota kind `embedding_call` (count-based), charged per principal + channel instance in turn mode and per `sub` in service mode (exactly `llm_call`'s rule); migration widens the `quota_bucket.kind` CHECK (named constraint, precedent 0007/0025); service-token mint creates a default `embedding_call` bucket with `llm_call`'s defaults; a named human without a bucket stays unrestricted and anonymous stays denied (existing rules). Usage (`prompt_tokens`, `total_tokens`) is parsed for the log line only, omitted when absent, never invented. Token metering stays accepted risk 115. |
| D9 | **Error shape.** Errors on `/v1/embeddings` are OpenAI-shaped `{"error":{"message":"<code>: …","type":<mapped>,"code":"<code>"}}` with the same statuses and codes as the messages route; `/v1/messages` and `/mcp` are unchanged. Pre-route errors (unknown path 404, wrong method 405) keep their current Anthropic-shaped behaviour, except `404 operation_not_configured` on `/v1/embeddings`. |
| D10 | **Delivery.** Capabilities already receive `x-kubeclaw-delegation` on `tools/call` and hook calls whenever `uses` is non-empty; `uses.embeddings` makes `uses` non-empty, which covers RAG-in-a-hook. Tool Jobs with `uses.embeddings` get `KUBECLAW_EMBEDDINGS_BASE_URL` and `KUBECLAW_DELEGATION_TOKEN` (the same single delegation token as `ANTHROPIC_API_KEY` when both are declared); both names join the reserved-env guard. |
| D11 | **Vehicles.** `reference/fake-llm` gains a deterministic `POST /v1/embeddings` that `/debug/calls` records; `reference/capability-echo` gains an `embed` tool that embeds through the gateway with its delegation token; the e2e broker catalog gets an `embeddings` entry → fake-llm and the e2e coordinator gets the embeddings env. |
| D12 | **Tests** at all three levels with positive controls and mutation checks (§8, §9). |

### Resolutions of details the approved design left open (binding)

| # | Resolution |
|---|------------|
| R1 | **Bearer is not implemented (ruling after design approval).** The broker strips `Authorization` on every route, passthroughs included (`crates/broker/src/proxy.rs` `strip_inbound_auth_headers`, unconditional), and workloads reach the gateway only through the broker, so a Bearer path would be dead code with its own risk. The gateway keeps ignoring `Authorization` exactly as `/v1/messages` does today (`extract_token` never reads it); a regression test pins that for every route. (Withdrawn, see §12: G4b needed no broker change.) |
| R2 | **Job base URL.** `KUBECLAW_EMBEDDINGS_BASE_URL` is the value of the `kubeclaw-gateway` catalog entry's `base_url_envs["ANTHROPIC_BASE_URL"]` (the one gateway base URL every install ships). It is computed by the coordinator, not folded from the entry's other env keys, so an embeddings-only tool does not receive `ANTHROPIC_BASE_URL` (which would suggest `uses.llm`). A missing entry or key fails only that tool call, like a missing gateway entry for `uses.llm`. The value is the gateway base without `/v1`: the tool appends `/v1/embeddings`. |
| R3 | **OpenAI error types.** 5xx ⇒ `server_error`; 408 and 413 ⇒ `invalid_request_error`; quota, budget and concurrency 429 ⇒ `rate_limit_error`. Table in §3.5. No `param` member (the approved shape has none; SDKs tolerate its absence). |
| R4 | **Input strictness.** Array items must be non-empty (an empty string, or an empty integer array, is refused 400), integers must be JSON integers in `0..=u32::MAX`; `encoding_format`, `dimensions` and `user` are type-checked when present (§3.2). Everything else is a pass-through. |
| R5 | **Config rules.** Any of `…_PATH`, `…_MODELS`, `…_MAX_RESPONSE_BYTES` set (non-blank) while `…_UPSTREAM` is unset is a config error (a typo in one name must not silently disable the operation); the upstream may not be `kubeclaw-gateway` (a loop); at startup the id must name a `Host` entry of the loaded catalog; `…_MAX_RESPONSE_BYTES` is bounded to `[1024, 16 MiB]` (worst case 64 in flight × 16 MiB). |
| R6 | **Migration backfill.** Migration 0028 also inserts the default `embedding_call` bucket (60 / 60 per h) for every EXISTING service principal, because a named principal without a bucket is unrestricted and `ensure_default_buckets` only runs on the next mint/rotate. |
| R7 | *Withdrawn* (was the Bearer parsing rule; see R1). The number is kept so cross-references stay stable. |
| R8 | **`operation_not_configured` precedes everything.** It is answered before the in-flight permit, the body read and authentication (no token needed, nothing audited, no body consumed). It is a property of the gateway, not of a caller. |
| R9 | **Response header pass-through.** Embeddings: exactly `content-type`, `retry-after` and `x-request-id` (≤ 128 bytes, else dropped). Messages: unchanged (`content-type`, `retry-after`, `request-id`). |
| R10 | **Oversize code is per operation.** The embeddings route answers `upstream_response_too_large`; the messages route keeps answering `upstream_unavailable` for an over-cap response (zero behaviour change). |
| R11 | **fake-llm vectors** are derived from a 64-bit FNV-1a hash of each input (no new dependency; sha256 was only an example in the design). |
| R12 | **e2e placement.** The embeddings e2e tests live in `e2e/tests/capability_composition.rs` (its private `Admin`, `drive_turn_with`, `gateway_post`, `llm_call_list` helpers are reused, not copied). |
| R13 | **Shared wire helpers stay where they are.** `has_duplicate_top_level_key` and `read_capped_body` remain in `gateway/messages.rs` (already `pub(crate)`); a third operation is the trigger to move them (`ponytail:` comment). |
| R14 | **`uses` serialisation.** `Uses.embeddings` is `#[serde(default, skip_serializing_if = "is_false")]`: a manifest that does not declare it serialises byte-identically to today (no `"embeddings": false` noise in stored JSONB or admin output). |
| R15 | **Registration-time reserved-env check.** Every tool (whatever its `uses`, matching the run-time guard) is refused at `put` (400) when a declared credential's catalog entry sets any reserved env name (§3.9), generalising today's gateway-collision check; the run-time check remains. |

## 3. Wire formats

### 3.1 Route

| Method | Path | Handler | Notes |
|---|---|---|---|
| `POST` | `/v1/embeddings` | `operation::handler::<Embeddings>` | OpenAI request/response. Any other method ⇒ the existing 405 fallback (Anthropic-shaped, pre-route). |

The gateway router becomes: `/v1/messages` (`Messages`), `/v1/embeddings`
(`Embeddings`), `/mcp`, `/healthz`; everything else stays the existing 404.

### 3.2 Request validation (`Embeddings::validate`, pipeline step 3a — no database)

The body is parsed once as `serde_json::Value`; the same bytes are forwarded.

| Check | Rule | Refusal |
|---|---|---|
| well-formed | parses as JSON | 400 `invalid_request_error: body is not valid JSON` |
| shape | top-level value is an object | 400 `invalid_request_error: body must be a JSON object` |
| duplicate keys | `messages::has_duplicate_top_level_key(body)` is false (parser differential: `Value` keeps the LAST repeated key, an upstream may honour the FIRST) | 400 `invalid_request_error: duplicate keys in the request body` |
| `model` | present, a JSON string, **exactly** equal (byte-for-byte; no trim, no case-fold) to one entry of `embeddings.models` | not a string / absent: 400 `invalid_request_error: model must be a string`; otherwise 400 `model_not_allowed` |
| `input` present | key exists | 400 `invalid_request_error: input is required` |
| `input` string | non-empty (`len() >= 1`) | 400 `invalid_request_error: input must not be empty` |
| `input` array | length `1..=256` | 400 `invalid_request_error: input must have between 1 and 256 items` |
| array item | a **non-empty** string, or a **non-empty** array of integers each `0 ..= u32::MAX` (`Value::as_u64`, so floats, negatives and out-of-range are refused) | 400 `invalid_request_error: input items must be non-empty strings or non-empty arrays of integers` |
| `input` other | number, bool, null, object | 400 `invalid_request_error: input must be a string or an array` |
| `encoding_format` | when present: the string `"float"` or `"base64"` | 400 `invalid_request_error: encoding_format must be "float" or "base64"` |
| `dimensions` | when present: a positive integer `1 ..= 65536` | 400 `invalid_request_error: dimensions must be an integer between 1 and 65536` |
| `user` | when present: a string | 400 `invalid_request_error: user must be a string` |
| every other field | not inspected | — |

Order matters and is the order of the table: a request is refused by the
FIRST failing row, all in memory, before any database work (spec §4.7 step
3a), exactly like `messages::validate`. The body cap (4 MiB) and the response
cap are separate rows of §3.6. `ParsedEmbeddings { model: String }` is what the
rest of the pipeline needs (the log line); `wants_stream` is always false.

### 3.3 Credential headers (`extract_token(headers)`, unchanged; pipeline steps 2-3)

Candidates: `x-api-key` (A) and `x-kubeclaw-delegation` (D), each trimmed, blank =
absent. *No candidate ⇒ `401 no_token`; both present with different values ⇒
`400 conflicting_credentials`; otherwise the common value.* `Authorization` is not a
candidate on any route: alone it yields `401 no_token`, beside a real credential it is
ignored (no conflict) and never forwarded. Embeddings behaves exactly like messages:

| A | D | `Authorization` | every route (`/v1/messages`, `/v1/embeddings`, `/mcp`) |
|---|---|---|---|
| — | — | — | 401 `no_token` |
| a | — | — | token `a` |
| — | d | — | token `d` |
| a | a | — | token `a` |
| a | d≠a | — | 400 `conflicting_credentials` |
| — | — | `Bearer x` | 401 `no_token` (ignored) |
| a | — | `Bearer other` | token `a` (ignored, no conflict) |
| — | d | `Bearer other` | token `d` (ignored, no conflict) |

No code change to `extract_token` or `authenticate` is made by G4. Nothing about a
header value is ever returned or logged.

### 3.4 Upstream request and response

The upstream request is `POST {broker}/{entry_id}{path}` — for the default
install `POST {broker}/embeddings/v1/embeddings`. Headers, built only from an
allow-list:

| Operation | Always | Per operation | Never |
|---|---|---|---|
| `Messages` | `x-kubeclaw-token` (a freshly minted coordinator token naming the entry id `anthropic`, 300 s), `content-type: application/json` | `anthropic-version` (the caller's, else `2023-06-01`) | `x-api-key`, `x-kubeclaw-delegation`, `authorization`, `anthropic-beta`, any other caller header |
| `Embeddings` | `x-kubeclaw-token` (naming the configured entry id), `content-type: application/json` | none | `x-api-key`, `x-kubeclaw-delegation`, `authorization`, `openai-organization`, `openai-project`, any other caller header |

`UpstreamClient::forward` enforces the allow-list itself: an operation-supplied
extra header is sent only if its name is on the client's own allow-list
(`anthropic-version` and nothing else); any other name (`authorization`,
`x-api-key`, `x-kubeclaw-delegation`, `x-kubeclaw-token`, `cookie`, `host`,
`content-length`, `content-type`, `openai-organization`, ...) returns `Err` and
the request is not sent, so the allow-list is enforced by the client, not only
by each operation's discipline (see §12; this replaced an earlier denylist).

Response: status and body pass through; headers per R9; no retry; a 2xx or
non-2xx body is buffered up to the operation's cap (`MAX_BUFFERED_RESPONSE_BYTES`
= 8 MiB for messages, `embeddings.max_response_bytes` for embeddings); over the
cap ⇒ the operation's oversize refusal (R10) and the permit is released. A
transport error ⇒ `502 upstream_unavailable`.

### 3.5 Error mapping (`Reason` → status → OpenAI `type`; `code` is the message prefix)

The body is `{"error":{"message":"<code>: <fixed text>","type":"<type>","code":"<code>"}}`;
the Anthropic shape on `/v1/messages` and `/mcp` is unchanged. `retry-after` is
set exactly as today for `quota_exceeded`. Messages are fixed strings (no
internal detail, no claim values, no header values).

| `code` | status | OpenAI `type` | Anthropic `type` (unchanged) |
|---|---|---|---|
| `no_token` | 401 | `authentication_error` | `authentication_error` |
| `invalid_token` | 401 | `authentication_error` | `authentication_error` |
| `turn_ended` | 401 | `authentication_error` | `authentication_error` |
| `token_revoked` | 401 | `authentication_error` | `authentication_error` |
| `conflicting_credentials` | 400 | `invalid_request_error` | `invalid_request_error` |
| `invalid_request_error` | 400 | `invalid_request_error` | `invalid_request_error` |
| `model_not_allowed` | 400 | `invalid_request_error` | `invalid_request_error` |
| `depth_exceeded` | 403 | `permission_error` | `permission_error` |
| `principal_disabled` | 403 | `permission_error` | `permission_error` |
| `via_unknown` | 403 | `permission_error` | `permission_error` |
| `not_declared` | 403 | `permission_error` | `permission_error` |
| `not_permitted` | 403 | `permission_error` | `permission_error` |
| `wrong_kind` | 403 | `permission_error` | `permission_error` |
| `anonymous_denied` | 403 | `permission_error` | `permission_error` |
| `target_unknown`¹ | 403 | `permission_error` | `permission_error` |
| `hook_not_callable`¹ | 403 | `permission_error` | `permission_error` |
| `operation_not_configured` (new) | 404 | `not_found_error` | — (OpenAI shape only) |
| `not_found`² | 404 | `not_found_error` | `not_found_error` |
| `method_not_allowed`² | 405 | `invalid_request_error` | `not_found_error` |
| `request_timeout` | 408 | `invalid_request_error` | `request_timeout` |
| `request_too_large` | 413 | `invalid_request_error` | `request_too_large` |
| `nested_budget_exceeded` | 429 | `rate_limit_error` | `rate_limit_error` |
| `quota_exceeded` | 429 | `rate_limit_error` | `rate_limit_error` |
| `concurrency_cap` | 429 | `rate_limit_error` | `rate_limit_error` |
| `internal_error` | 500 | `server_error` | `api_error` |
| `upstream_unavailable` | 502 | `server_error` | `api_error` |
| `upstream_response_too_large` (new) | 502 | `server_error` | `api_error` (never produced on `/v1/messages`, R10) |
| `gateway_timeout`¹ | 504 | `server_error` | `timeout_error` |

¹ Not reachable on the embeddings route (the mapping is a total `match`, so it
exists anyway). ² Rendered by the router's pre-route fallbacks, which stay
Anthropic-shaped (D9); the OpenAI row exists because the mapping is total.

### 3.6 Configuration (coordinator environment; read by `GatewayConfig::from_env`)

| Env var | Default | Rule (a violation aborts coordinator start) |
|---|---|---|
| `KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM` | unset (operation disabled: `404 operation_not_configured`) | Blank = unset. Set ⇒ must match `^[a-z0-9_-]{1,63}$` (a conservative charset) and must not equal `kubeclaw-gateway`; at startup it must name a `Host` entry of the loaded catalog (`GatewayConfig::check_catalog`). |
| `KUBECLAW_GATEWAY_EMBEDDINGS_PATH` | `/v1/embeddings` | Starts with exactly one `/`; ≤ 256 bytes; characters `[A-Za-z0-9/_.~-]` only (so no `?`, `#`, `\`, whitespace or control character); at least one segment; no `..` anywhere, no `//`, no empty or `.` segment. |
| `KUBECLAW_GATEWAY_EMBEDDINGS_MODELS` | none — **required** when the upstream is set | Comma list, items trimmed, blanks dropped; must be non-empty after that. Matching a request is exact (D3). |
| `KUBECLAW_GATEWAY_EMBEDDINGS_MAX_RESPONSE_BYTES` | `8388608` (8 MiB) | Integer in `[1024, 16777216]`. |

An operator-named entry id is a credential the coordinator will spend (the operator is trusted); the id and path rules above keep a typo from naming another credential or escaping the upstream URL.

Setting `…_PATH`, `…_MODELS` or `…_MAX_RESPONSE_BYTES` (non-blank) without
`…_UPSTREAM` is a config error naming the stray variable (R5). The existing
gateway settings (`KUBECLAW_GATEWAY_ALLOWED_MODELS`, `…_MAX_TOKENS_CAP`,
`…_MAX_NESTED_CALLS_PER_TURN`, `…_MAX_DEPTH`) are unchanged and apply to
embeddings where they make sense (`MAX_NESTED_CALLS_PER_TURN`, `MAX_DEPTH`);
`ALLOWED_MODELS` does **not** apply (the embeddings allow-list is its own).
Fixed (not configurable): 4 MiB request body cap, 64 in-flight requests.

### 3.7 Quota kind and migration

```rust
// crates/coordinator/src/quota.rs
pub enum QuotaKind { LlmTurn, ToolInvocation, ScheduleCreate, ScheduleFire, LlmCall, EmbeddingCall }
// as_str: "embedding_call"; parse("embedding_call") => Some(EmbeddingCall)
impl QuotaKind {
    /// Kinds charged to the channel instance as well as the principal (turn mode).
    pub fn charges_channel(self) -> bool { matches!(self, Self::LlmCall | Self::EmbeddingCall) }
}
```

`crates/store/migrations/0028_gateway_embeddings.sql`:

```sql
-- G4 gateway embeddings (docs/specs/2026-10-05-v2-gateway-embeddings.md §3.7).
-- Widens the quota_bucket kind CHECK exactly as 0007 and 0025 did, and gives
-- every EXISTING service principal the default embedding_call bucket (a named
-- principal without a bucket is unrestricted; mint/rotate only ensures the
-- bucket on the NEXT call). Defaults mirror llm_call: capacity 60, refill 60/h.
ALTER TABLE quota_bucket DROP CONSTRAINT quota_bucket_kind_check;
ALTER TABLE quota_bucket ADD CONSTRAINT quota_bucket_kind_check CHECK (kind IN
  ('llm_turn','tool_invocation','schedule_create','schedule_fire','llm_call','embedding_call'));
INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second)
SELECT id, 'embedding_call', 60, 60, 60.0 / 3600 FROM "user" WHERE kind = 'service'
ON CONFLICT DO NOTHING;
```

Charging (pipeline step 9) is `quota::check_and_consume(pool, principal,
channel_if(kind.charges_channel()), kind)` — the previous `kind ==
QuotaKind::LlmCall` special case in `admit_target` becomes
`kind.charges_channel()`. Service-token mint/rotate
(`admin/service_token_routes.rs::ensure_default_buckets`) ensures
`[LlmCall, ToolInvocation, EmbeddingCall]` with the existing
`DEFAULT_BUCKET_CAPACITY = 60.0` and `DEFAULT_BUCKET_REFILL_PER_SECOND = 60.0 / 3600.0`,
insert-if-absent, never overwriting tuned values. `kubeclaw-admin quota set|delete
--kind embedding_call` works because the admin route validates through
`QuotaKind::parse`; the CLI help text lists the kind. A quota refusal is not
audited (as for `llm_call`); the nested-budget step runs first (spec §4.7
8-then-9, unchanged).

### 3.8 Manifest field and authorization

`crates/store/src/registry.rs`:

```rust
pub struct Uses {
    #[serde(default)] pub llm: bool,
    /// May call `POST /v1/embeddings` through the workload gateway (G4).
    #[serde(default, skip_serializing_if = "is_false")] pub embeddings: bool,
    #[serde(default)] pub capabilities: Vec<String>,
}
impl Uses { pub fn is_empty(&self) -> bool { !self.llm && !self.embeddings && self.capabilities.is_empty() } }
```

Both manifest JSON Schemas (`crates/proto/schemas/manifest-{tool,capability}.schema.json`)
gain `"embeddings": { "type": "boolean" }` under `uses.properties`
(`additionalProperties: false` stays). `Uses` keeps `deny_unknown_fields`: an
OLDER coordinator reading a stored manifest with `uses.embeddings: true` treats
it as declaring nothing (fail-closed, with the existing `warn!`) — roll the
coordinators before registering such manifests (accepted risk 159).

`Target::Embeddings` joins `Target::{Llm, Capability}`: `resource()` =
`"llm:embeddings"`; the declared check (step 6) reads `uses.embeddings` of the
LIVE manifest of `via`. Steps 4-9 are unchanged and shared. Because `uses`
non-empty is what makes the coordinator mint a delegation
(`turn::delegation::turn_delegation`) and the gateway mint a child delegation
(`gateway/mcp.rs` `cap.uses.is_empty()`), both follow `Uses::is_empty()` with
no further change.

The grant is an ordinary `invoke llm:embeddings` (a valid `kind:name`
resource). Migration 0028 does **not** seed it. An operator grants it like any
role permission (`kubeclaw-admin role put … {"verb":"invoke","resource":"llm:embeddings"}`);
for an unverified channel they must widen `unverified-ceiling` deliberately.

### 3.9 Tool Job environment and reserved names

```rust
// crates/coordinator/src/jobs/mod.rs (pub, shared with admin validation)
pub const RESERVED_DELEGATION_ENVS: &[&str] =
    &["ANTHROPIC_API_KEY", "KUBECLAW_DELEGATION_TOKEN", "KUBECLAW_EMBEDDINGS_BASE_URL"];
```

For a tool Job with a delegation mounted:

| `uses` | env set on the container |
|---|---|
| `llm` | `ANTHROPIC_API_KEY` (secretKeyRef → `delegation`), `ANTHROPIC_BASE_URL` (folded from the gateway entry, as today) |
| `embeddings` | `KUBECLAW_DELEGATION_TOKEN` (secretKeyRef → the SAME `delegation` key), `KUBECLAW_EMBEDDINGS_BASE_URL` (R2, a literal URL) |
| both | all four; one token, two names |
| neither (capabilities only) | the file `/var/run/kubeclaw/delegation` only, as today |

The token is never a literal in the Job spec. At run time any resolved
`base_url_envs` (credential-derived or gateway-entry) naming one of the three
reserved names refuses the call (`tool_job_failed`, before any Secret exists);
the check runs before the coordinator inserts `KUBECLAW_EMBEDDINGS_BASE_URL`.
At registration (R15, widened in the final fix wave to match the run-time guard) ANY
tool whose declared credential's entry sets a reserved name is refused 400. The kubeclaw seed
flags `--tool-uses` / `--capability-uses` accept `{"embeddings":true}`
(they validate through `Uses`).

### 3.10 Usage log line

One `tracing::info!` line per embeddings request that reaches the upstream
(i.e. after the pipeline admitted it and the upstream answered), target
`gateway.embeddings`, message `gateway embeddings request completed`:

| Field | Value |
|---|---|
| `sub` | the verified token's `sub` (Display) |
| `via` | the verified token's `via` |
| `mode` | `turn` or `service` |
| `model` | the request's `model` (validated, so allow-listed) |
| `status` | upstream status code |
| `request_id` | upstream `x-request-id` when present and ≤ 128 bytes, else omitted |
| `prompt_tokens` | `usage.prompt_tokens` (a JSON non-negative integer) of a **2xx** body, else omitted |
| `total_tokens` | `usage.total_tokens`, same rule |

Absent usage is omitted, never `0`. The line never contains a credential
header value, a token, the input text or a vector. The messages line
(`gateway.llm`, `input_tokens`/`output_tokens`) is unchanged.

## 4. The operation abstraction

New `crates/coordinator/src/gateway/operation.rs` owns the pipeline that
`messages.rs` contained, generic over a zero-sized operation type:

```rust
pub(crate) trait Operation: Send + Sync + 'static {
    /// What validation extracts that later steps need (the log line's model, the stream flag).
    type Parsed: Send + 'static;
    /// Operation-specific usage, read from the response for the log line only.
    type Usage: Default + Copy + Send + 'static;

    const NAME: &'static str;                 // "messages" | "embeddings"
    const ERROR_SHAPE: ErrorShape;            // Anthropic | OpenAi
    const REQUEST_ID_HEADER: HeaderName;      // which upstream header is echoed and logged
    const OVERSIZE: Reason;                   // refusal for an over-cap buffered response

    fn target() -> Target;                    // resource + declared-check (step 6-7)
    fn quota_kind() -> QuotaKind;             // step 9
    /// The upstream, or `Err(OperationNotConfigured)` (answered before any other step).
    fn route(state: &GatewayState) -> Result<UpstreamRoute, Reason>;
    fn max_response_bytes(state: &GatewayState) -> usize;
    fn validate(config: &GatewayConfig, body: &[u8]) -> Result<Self::Parsed, Reason>; // step 3a
    fn model(parsed: &Self::Parsed) -> &str;
    fn wants_stream(parsed: &Self::Parsed) -> bool;
    /// The ONLY caller-derived headers that travel upstream (beyond token + content-type).
    fn forward_headers(caller: &HeaderMap) -> Vec<(HeaderName, HeaderValue)>;
    fn usage_from_body(body: &[u8]) -> Self::Usage;            // 2xx buffered bodies
    fn scan_sse_block(block: &str, usage: &mut Self::Usage);   // streamed responses
    fn log_completed(log: &RequestLog, usage: Self::Usage);    // the operation's own tracing target
}

pub(crate) async fn handler<Op: Operation>(State(state): State<Arc<GatewayState>>,
    headers: HeaderMap, body: Body) -> Response;
```

What stays shared and operation-independent (one implementation): the
in-flight permit and 4 MiB body read (`read_capped_body`), token extraction and
verification, `admit` (steps 4-9: depth, mode, declared, authorize, nested
budget, quota), the refusal audit row, the generic forward and response
pass-through, the buffered cap, SSE tee and `StreamGuard` (permit + log line on
drop), and error rendering in the operation's `ErrorShape`.

What an operation supplies: exactly the trait above. Adding G4b's chat is a new
unit struct implementing it, one `Target` variant, one `Uses` field (or the
`operations[]` bump), and one route line.

`Messages` is the existing behaviour moved behind the trait with **zero wire
change except** a failure to mint the upstream token (or a refused header), which is
now `500 internal_error` instead of `502 upstream_unavailable` (unreachable in practice:
the keyring is present at startup; §12): `route` = (`anthropic`, `/v1/messages`); `target` = `Target::Llm`;
`quota_kind` = `LlmCall`; `forward_headers` = `anthropic-version`;
`REQUEST_ID_HEADER` = `request-id`; `OVERSIZE` = `Reason::UpstreamTransport`;
Anthropic error shape.

`Embeddings`: `route` from `GatewayConfig.embeddings`; `target` =
`Target::Embeddings`; `quota_kind` = `EmbeddingCall`; `forward_headers` = none;
`REQUEST_ID_HEADER` = `x-request-id`; `OVERSIZE` =
`Reason::UpstreamResponseTooLarge`; OpenAI error
shape; `wants_stream` = false.

`GatewayState.upstream` changes type from `Arc<AnthropicProvider>` to
`Arc<UpstreamClient>` (`crates/coordinator/src/llm/upstream.rs`):

```rust
pub struct UpstreamRoute { pub entry_id: String, pub path: String }   // entry id == credential id
pub struct UpstreamClient { /* broker_base_url, http (300 s, no redirects), keyring */ }
impl UpstreamClient {
    pub fn new(broker_base_url: String, keyring: KeyRing) -> Self;
    pub async fn forward(&self, route: &UpstreamRoute, body: bytes::Bytes,
                         extra_headers: &[(HeaderName, HeaderValue)]) -> anyhow::Result<reqwest::Response>;
}
```

`AnthropicProvider::forward` is deleted (its only caller was the gateway); the
turn loop's `AnthropicProvider::complete` path (retries, SSE decoding) is
untouched.

## 5. Pipeline for `/v1/embeddings` (spec §4.7, specialised)

0. `Embeddings::route(state)` — unconfigured ⇒ `404 operation_not_configured` (R8).
1. In-flight permit (64) ⇒ `429 concurrency_cap`; body read with the 4 MiB cap and 30 s deadline ⇒ 413/408/400.
2. Credentials (§3.3) ⇒ 401 `no_token` / 400 `conflicting_credentials`.
3. `KeyRing::verify_delegation` (audience `kubeclaw-gateway`) ⇒ 401 `invalid_token`.
3a. `Embeddings::validate` (§3.2) ⇒ 400s, in memory.
4-5. Depth and mode (turn: live turn set; service: active `svc:` principal, epoch) — shared `admit_session`.
6. Declared: the LIVE manifest of `via` has `uses.embeddings` ⇒ else 403 `not_declared` (audited).
7. `authorize(Invoke, "llm:embeddings")`, channel ceiling in turn mode ⇒ else 403 `not_permitted` (audited; the audit row names `via`).
8. Per-turn nested budget (turn mode; shared with `/v1/messages` and `/mcp`) ⇒ 429 `nested_budget_exceeded`.
9. Quota `embedding_call` ⇒ 429 `quota_exceeded` (+`retry-after`) / 403 `anonymous_denied`.
10. Forward (§3.4), buffer ≤ cap, pass through, log (§3.10).

Every refusal after step 3 writes the existing `write_gateway_refusal` audit
row with resource `llm:embeddings` and the token's `via`.

## 6. Reference vehicles

- `reference/fake-llm`: `POST /v1/embeddings` records `{path: "/v1/embeddings", headers}` into the existing
  `/debug/calls` list and replies deterministically:
  `{"object":"list","data":[{"object":"embedding","embedding":[f,f,f,f],"index":i}…],"model":<request model>,"usage":{"prompt_tokens":N,"total_tokens":N}}`
  where each vector is 4 `f64` in `[0,1)` derived from a 64-bit FNV-1a hash of
  the input string (token-array inputs hash their decimal-joined text) with four
  fixed seeds (R11), and `N` = the number of inputs × 3. Same input ⇒ same
  vector. `encoding_format: "base64"` is answered with the same floats (the fake
  does not implement base64 packing — documented). A request whose `model` is
  `fake-embed-fail` answers `500` with body `embedding backend exploded`
  (non-2xx pass-through case).
- `reference/capability-echo`: tool `embed` `{input: string | [string]}` calls
  `{gateway_url}/v1/embeddings` with the inbound `x-kubeclaw-delegation` value
  as `x-kubeclaw-delegation`, model `KUBECLAW_EMBED_MODEL` (default
  `fake-embed-1`), and returns `embedded <n> vectors, dim <d>, first=<f0,f1,f2,f3>`
  as text (an `isError` result with the gateway's `code` on a non-2xx). It
  reads `KUBECLAW_GATEWAY_URL` (default `{KUBECLAW_BROKER_URL}/kubeclaw-gateway`).
- e2e catalog (`e2e/manifests/broker-catalog-patch.yaml`): entry `embeddings`
  → `fake-llm:8080`, `scheme: http`, credential `anthropic-fake-key` (the
  `ws-echo` precedent: one secret value, a different mintable id). e2e
  coordinator: `KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM=embeddings`,
  `KUBECLAW_GATEWAY_EMBEDDINGS_MODELS=fake-embed-1,fake-embed-fail`.

## 7. Documentation

- `docs/capability-author-guide.md`: `uses.embeddings` in §1; a new
  "Embeddings" section (request, accepted headers, OpenAI-SDK settings: a
  placeholder `api_key`, `default_headers={"x-kubeclaw-delegation": token}` and
  `base_url` = the gateway; limits, errors, the shared per-turn budget); §3 notes
  that `Authorization` is never read on any route; §4 gains the new Job env; §5 lists the default
  `embedding_call` bucket; §7 gains `llm:embeddings` denial rows.
- `docs/INSTALL.md`: the gateway env table gains the four embeddings variables
  with their rules, the `embedding_call` quota and the grant step, the
  unverified-channel note.
- `docs/PROJECT-STATE.md`: risks 153–160 (§10), a section for G4.
- Roadmap: G4 state, new G4b row.

## 8. Tests

### 8.1 Unit

- `llm/upstream.rs`: URL = `{base}/{entry}{path}`; the minted token verifies and
  names exactly `[entry]` with workload `coordinator`; only token,
  content-type and the supplied extras are sent; an operation-supplied extra whose name is not
  on the client's allow-list (`anthropic-version` only; e.g. `authorization`, `x-api-key`,
  `x-kubeclaw-delegation`, `x-kubeclaw-token`, `cookie`, `host`, `content-length`,
  `content-type`, `openai-organization`) is refused with `Err` and nothing is sent (positive
  control: an allowed extra is sent);
  a 302 is returned, not followed; a down broker is `Err`.
- `gateway/operation.rs`: `bounded_request_id` (moved test). `gateway/messages.rs`: a `Messages`
  contract test pinning route, buffered cap, target, quota kind, default and caller
  `anthropic-version`, oversize reason. `gateway/mod.rs`: `extract_token` with `Authorization`
  beside a real credential is ignored (no conflict) and alone is `no_token`.
- `gateway/mod.rs`: embeddings config — unset ⇒ `None`; defaults; overrides;
  upstream without models ⇒ error; stray `…_PATH`/`…_MODELS`/`…_MAX…` without
  upstream ⇒ error naming it; upstream id rules (`kubeclaw-gateway`, uppercase,
  slash, empty segment); path rules; max-bytes bounds (1023 refused, 1024 and
  16 MiB accepted, 16 MiB + 1 refused); `check_catalog` (missing, Tunnel, Verify,
  Host ok); `extract_token` row by row of §3.3 (unchanged function; `Authorization` never a
  candidate).
- `gateway/error.rs`: the §3.5 table row by row (status, OpenAI type, code),
  the OpenAI body shape and `retry-after` only for quota, the Anthropic shape unchanged for every pre-existing reason (and byte-identical
  messages for `no_token`/`conflicting_credentials` on both shapes).
- `gateway/embeddings.rs`: the §3.2 table row by row (every refusal and the
  boundaries 255/256/257 items, `u32::MAX` / `u32::MAX + 1` token ids,
  `dimensions` 0/1/65536/65537, model case and whitespace, duplicate `model`),
  `usage_from_body` (present, absent, wrong type, non-2xx handled by the caller).
- `quota.rs`: `embedding_call` round trip (`as_str`/`parse`), `charges_channel`
  for every variant.
- `store`: `Uses` — `embeddings` defaults false, is omitted from serialisation
  when false and present when true, `{"embeddings":true}` parses, an unknown key
  still fails closed (`uses_from_db` warns and returns `Uses::default()`),
  `is_empty` is false for embeddings-only.
- `proto` schemas: both manifest schemas accept `uses.embeddings: true`, reject
  `"yes"` and still reject an unknown `uses` key.
- Startup (`tests/gateway_startup.rs`): a bad embeddings config, an upstream missing from the catalog and a non-`Host` entry each abort; a good config passes both checks.
- `jobs/k8s.rs`: Job env for each row of §3.9 (and, on a Job built by `attempt`, `KUBECLAW_EMBEDDINGS_BASE_URL` = the computed value with NO `ANTHROPIC_BASE_URL` for an embeddings-only tool) (token by secretKeyRef, never a
  literal; same secret key for both names; base URL literal; embeddings-only
  has no `ANTHROPIC_API_KEY`/`ANTHROPIC_BASE_URL`); reserved names refused at run
  time with no Secret created (positive control: the same tool without the
  collision reaches Job create); a missing gateway entry or key fails only that
  call.
- `admin/validation.rs`: the R15 registration check.
- `turn/delegation.rs`: an embeddings-only `uses` mints a delegation.
- `kubeclaw-admin`: `quota set --kind embedding_call` parses.
- `reference/fake-llm`, `reference/capability-echo`: the new route/tool.

### 8.2 Integration (real Postgres via `kubeclaw_test_support::fresh_db()`; `crates/coordinator/tests/gateway_pipeline.rs` helpers reused)

Store: `migration_0028_widens_the_quota_kind_and_backfills_service_buckets`
(`embedding_call` accepted, a bogus kind still refused, `llm_call` still
accepted, an existing service principal gets exactly one 60/60-per-h bucket, a
human gets none, a pre-existing tuned bucket is untouched, the migration is
re-runnable).
Admin: `put_quota_accepts_embedding_call…`; `service_tokens.rs` — mint creates
THREE default buckets, tuned values survive a rotate, a missing
`embedding_call` bucket is repaired.
Registry: `uses.embeddings` round-trips through put/get for tools and
capabilities; the admin route accepts it and refuses a non-boolean.
Gateway (`gateway_pipeline.rs`, `wiremock` upstream at `/embeddings/v1/embeddings`):

- `embeddings_happy_path_is_byte_identical_and_the_upstream_sees_only_the_coordinators_token` — the body is forwarded byte-for-byte (odd whitespace, unknown field), the response returned unchanged, the upstream sees the coordinator token naming `embeddings` + content-type and NONE of `x-api-key`, `x-kubeclaw-delegation`, `authorization`, `openai-organization`, `x-custom-leak`, and no header value contains the delegation.
- `authorization_is_ignored_on_every_gateway_route_and_never_forwarded` — `Authorization: Bearer <valid token>` alone ⇒ 401 `no_token` on `/v1/messages`, `/v1/embeddings` and `/mcp`; beside a real `x-api-key` it is neither a conflict nor ever forwarded (the upstream received no `authorization` header; positive control: the request reached it with the coordinator token header).
- `embeddings_credential_headers_follow_the_two_header_rule` — §3.3 rows end to end over HTTP.
- `embeddings_undeclared_is_not_declared_and_audited` and `embeddings_without_the_grant_is_not_permitted_and_the_grants_are_independent` — `uses.llm` without `uses.embeddings` ⇒ 403 `not_declared`; `llm:messages` granted but not `llm:embeddings` ⇒ 403 `not_permitted`; the reverse ⇒ the messages route still passes; audit rows name `llm:embeddings` and `via`; positive control each time.
- `embeddings_unverified_channel_is_denied_until_the_ceiling_is_widened` — the channel-ceiling mutation of the existing `unverified_channel_denies_nested_llm…` test for the new resource.
- `embeddings_model_must_match_exactly` — `Test-Embed`, ` test-embed`, `test-embed ` ⇒ 400 `model_not_allowed` and the upstream is never reached; the exact name passes.
- `embeddings_input_validation_runs_before_the_database_steps` — a malformed body with a token whose `via` has no manifest is 400, not 403 `via_unknown` (control: a valid body reaches step 6).
- `embedding_call_is_charged_not_llm_call_and_the_channel_bucket_is_independent` — a 2-token `embedding_call` bucket: two calls pass, the third is 429 with `retry-after`; the principal's `llm_call` bucket is untouched (control: its token count unchanged and `/v1/messages` still passes); a channel `embedding_call` bucket exhausts independently; the quota refusal writes no deny row.
- `embeddings_share_the_per_turn_nested_budget_with_llm_calls` — budget 2: one messages + one embeddings pass, the third call of either kind is 429 `nested_budget_exceeded`.
- `embeddings_in_service_mode_are_charged_to_the_service_principal` — service mode charges `sub` (no channel): a 3-token `embedding_call` bucket passes three calls and the fourth is 429 with `retry-after`; that the mint route creates the default 60/60-per-h bucket is pinned in `service_tokens.rs`.
- `embeddings_response_over_the_cap_is_a_502_upstream_response_too_large` — exactly the cap passes, cap + 1 ⇒ 502 `upstream_response_too_large` in the OpenAI shape; the in-flight permit is released.
- `embeddings_unconfigured_is_a_404_operation_not_configured_before_authentication` — no credentials, no body ⇒ 404 OpenAI shape, nothing audited, upstream never reached (control: configured gateway ⇒ the same request gets 401).
- `embeddings_errors_are_openai_shaped_and_messages_errors_stay_anthropic_shaped` — one request per class on each route.
- `embeddings_completion_log_has_usage_when_present_and_omits_it_when_absent` — fields of §3.10; no token, no input text.
- `embeddings_upstream_non_2xx_passes_through_unchanged_and_is_never_retried` (status, body, `retry-after`, `x-request-id` pass; `set-cookie` does not; one attempt) and `embeddings_duplicate_keys_never_reach_the_upstream`. A redirect is not followed by either operation: pinned once, in the shared client's unit test (`llm/upstream.rs`).
- `a_callee_declaring_only_embeddings_gets_a_child_delegation_through_mcp` and `delegation_delivery.rs` — a capability with `uses.embeddings` only receives `x-kubeclaw-delegation` on `tools/call` and hook calls; a tool Job with `uses.embeddings` is handed a delegation.
- The three existing `GatewayConfig` struct literals gain `embeddings: None`; **every other existing gateway test must pass unchanged** (the regression gate of D4).

### 8.3 End to end (minikube, existing harness; `e2e/tests/capability_composition.rs`)

1. `a_capability_embeds_through_the_gateway_in_turn_mode` — a turn in which the model calls `echo__embed`; the reply text shows `embedded 2 vectors, dim 4`; the audit has exactly one `llm:embeddings` allow row `via capability:echo`; fake-llm saw exactly one `/v1/embeddings` call (plus the turn's own two `/v1/messages`), carrying the broker-stamped provider key and neither the delegation token nor `x-kubeclaw-delegation`.
2. `a_service_token_embeds_through_the_gateway_without_a_turn` — `svc:summarise` with `uses.embeddings` and the grant: 200 through the broker route, one upstream call, the default `embedding_call` bucket row exists (capacity 60), audit row attributed `svc:summarise via capability:summarise`.
3. `embeddings_are_refused_when_not_granted_and_the_upstream_is_never_called` — the user without `llm:embeddings`: the tool result carries `not_permitted`, no `/v1/embeddings` call reached fake-llm; positive control: grant it ⇒ one call.
4. `the_embedding_call_quota_is_enforced_for_a_service_principal` — bucket tokens set to 0 ⇒ 429 with `retry-after`; reset ⇒ 200.

The implementer compiles the e2e crate (`cd e2e && … cargo test --no-run`) but does
not run it; the controller runs e2e at the gate.

## 9. Mutation checks (atomic mutate/test/restore; mktemp backup + `cp` restore + `touch`; every one run as a PAIR: green unmutated, red mutated)

1. Model allow-list bypass: make `Embeddings::validate` skip the `embeddings.models` membership test (or compare with `eq_ignore_ascii_case` / `trim()`) ⇒ `embeddings_model_must_match_exactly` and the validator model-rule unit test fail.
2. `embedding_call` not charged: make `Embeddings::quota_kind()` return `QuotaKind::LlmCall` ⇒ `embedding_call_is_charged_not_llm_call_and_the_channel_bucket_is_independent` fails (the `llm_call` bucket drains, the `embedding_call` one does not). A second mutant makes `charges_channel` return false for `EmbeddingCall` ⇒ the channel-bucket half of the same test fails.
3. Declared check skipped: make `admit_target` treat `Target::Embeddings` as declared (`true`) ⇒ `embeddings_undeclared_is_not_declared_and_audited` fails.
4. Response cap disabled: make `Embeddings::max_response_bytes` return `usize::MAX` ⇒ `embeddings_response_over_the_cap_is_a_502_upstream_response_too_large` fails.
5. Skip authorize for embeddings (grant ignored) ⇒ `embeddings_without_the_grant_is_not_permitted_and_the_grants_are_independent` and the unverified-ceiling test fail.
6. Drop the duplicate-key guard from `Embeddings::validate` ⇒ the validator duplicate-key unit test and an integration case (`{"model":"ok",…,"model":"evil"}` reaching the upstream) fail.
7. Remove `KUBECLAW_DELEGATION_TOKEN` from `RESERVED_DELEGATION_ENVS` ⇒ the reserved-env run-time and registration tests fail.
8. Make `operation_not_configured` run after authentication ⇒ the unconfigured test fails (no credentials ⇒ 401 instead of 404).
9. Make the Anthropic route render OpenAI-shaped errors (swap `Messages::ERROR_SHAPE`) ⇒ `embeddings_errors_are_openai_shaped_and_messages_errors_stay_anthropic_shaped` and the existing `body_cap_and_routes_are_pre_auth_and_errors_are_anthropic_shaped` fail.
10. Drop `EmbeddingCall` from the CHECK constraint in migration 0028 (a test-time transient: atomic backup/restore of the migration file with `touch crates/store/src/lib.rs` before each run, because `sqlx::migrate!` embeds the SQL at compile time; never committed) ⇒ the migration test fails.

## 10. Accepted risks (continue PROJECT-STATE §4 numbering; highest today is 152)

153. **Embedding inputs and vectors are not inspected.** The gateway
     validates shape and size only; whatever text a granted capability embeds
     goes to the operator-chosen upstream, and the vectors come back
     uninspected (no content filtering, no dimension or NaN validation of the
     response). Third-party data-handling is the operator's choice of upstream.
154. **Embedding quota is count-based, not token-metered.** One call with 256
     long inputs costs one `embedding_call`; bounded by the 4 MiB body cap and
     the 256-item cap, not by tokens (restates 115). Usage is logged only.
155. **A named human without an `embedding_call` bucket is unrestricted.** The
     existing "missing bucket ⇒ unrestricted for a named principal" rule
     applies; migration 0028 and the mint route provision service principals
     only. Operators must `quota set --kind embedding_call` for humans they want
     bounded; anonymous without a bucket is denied.
156. **One upstream and one model allow-list per operation.** No per-model
     routing, no fallback upstream; a model alias that the upstream rewrites is
     matched on the name the caller sent. Out of scope here (G4b+).
157. **`operation_not_configured` is visible before authentication.** Any
     caller that can reach the gateway listener (workloads, only through the
     broker) can learn whether the embeddings operation is enabled. The answer
     is a property of the gateway, not of a principal, and no secret is involved.
158. **The embeddings response is buffered up to the cap and not validated.**
     Worst case memory is 64 in-flight × `…_MAX_RESPONSE_BYTES` (≤ 16 MiB ⇒ 1 GiB);
     the default is 8 MiB (the same worst case as messages today). A 2xx body
     that is not an embeddings response passes through unchanged.
159. **Rollout order.** An older coordinator that reads a manifest with
     `uses.embeddings: true` treats it as declaring nothing (the existing
     fail-closed `deny_unknown_fields` posture, with a `warn!`); roll all
     coordinators before registering such a manifest. A rolled-back coordinator
     also cannot serve `/v1/embeddings` (404 from the router).
160. **Embeddings share the per-turn nested-call budget.** A capability that
     embeds many chunks in one turn can exhaust the default budget of 32 and
     starve its own LLM calls in that turn. Batch inputs (≤ 256 per call) or
     raise `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN`; per-operation budgets
     are not built.

## 11. Out of scope

- **G4b — OpenAI-compatible chat completions** through the same abstraction: SHIPPED, see
  `docs/specs/2026-10-05-v2-gateway-chat.md` (the `forward_authorization` prerequisite named here was withdrawn).
- Multiple upstreams per operation, per-model routing or fallback.
- Token metering (risk 115) and cost accounting.
- Any use of embeddings by the turn loop (context retrieval, memory); chunking,
  an index, retrieval, a vector store (capabilities build those; G6 is the
  storage gap).
- Streaming embeddings; the `/v1/models` listing; the Responses API.
- Changes to `authorize()`, the unverified-ceiling, the broker, or `/v1/messages`'
  wire behaviour (the single exception, a mint failure answering 500 instead of 502, is in §12); seeding `invoke llm:embeddings` onto any existing role.
- A `uses.operations[]` manifest shape (a later manifest version bump).

## 12. Plan-time corrections

Review-time evolutions of the implementation (the code is authoritative):

- **Config validation (Task 1 review ruling).** The embeddings upstream entry id is restricted to lowercase ASCII alphanumerics, `-` and `_` (non-empty, ≤ 63), and the path must start with exactly one `/` and contain no `?`, `#`, `\`, `..`, `//`, whitespace or control characters; a violation is a config error (§3.6 amended; implemented in `valid_catalog_id` / `valid_upstream_path`). `Reason::OperationNotConfigured` (404 `not_found_error`) was added in Task 2.
- **Credential headers and upstream headers (review rulings).** `Authorization` is never read on any gateway route (ignored beside a real credential; alone it is `no_token`) and never forwarded. `UpstreamClient` enforces an allowlist of extra upstream request headers (`anthropic-version` only); an operation asking for another is refused before any I/O. A refused header or a failure to mint the upstream credential is `500 internal_error`, not a 502.
- **Upstream id / path charsets.** Id `[a-z0-9_-]{1,63}`; path starts with one `/`, at most 256 bytes of `[A-Za-z0-9/_.~-]`, no `..`, empty or `.` segment (`valid_catalog_id` / `valid_upstream_path`). The upstream must name a `Host` catalog entry.
- **Risk 161 added** (PROJECT-STATE §4): whole-body `Value` parse in validation. `Embeddings::validate` is typed and streaming (final fix wave): serde visitors record only the shape of `model`, `input`, `encoding_format`, `dimensions`, `user`; unknown fields are skipped under the same 128-deep recursion limit as before; the walk stops at the 257th `input` item. Ordering consequence: for an over-cap `input` the rest of the body is never read, so the verdict is `model_not_allowed`/invalid model when `model` precedes `input` and is bad, otherwise "input must have between 1 and 256 items", and the duplicate-key pass is skipped for such a body (refused either way). The embeddings usage read is typed too (an ill-typed count is omitted, its well-typed sibling kept).
- **Final fix wave (whole-branch review).** (a) The oversize-response 502 writes the completion line (`status=502`, the upstream's request id, no usage) and reading stops at the cap. (b) A startup `WARN` (not an error: unauthenticated local providers are legitimate) when the embeddings upstream catalog entry has no `credential_ref`. (c) The registration-time reserved-env guard (R15) covers every tool, as the run-time guard always did. (d) §3.4/§8.1 describe the allow-list `UpstreamClient` (not the earlier denylist), and a failure to mint the upstream credential or a refused header on `/v1/messages` is `500 internal_error` where it was `502 upstream_unavailable` (the one wire difference of the `Messages` refactor; unreachable with a loaded keyring). (e) The `MAX_RESPONSE_BYTES` floor error names the floor (1024).
- **G4b correction (2026-10-05).** The broker `forward_authorization` catalog flag that §11 and R1 named as a prerequisite for OpenAI chat is WITHDRAWN: chat authenticates with `x-kubeclaw-delegation` exactly like embeddings (`docs/specs/2026-10-05-v2-gateway-chat.md` D6/R1), so no broker change was built.
- **Case-fold parser differential (G4b final review).** The §3.2 duplicate-keys row also refuses two top-level keys equal under Unicode simple case folding (`model` / `MODEL`, U+017F, U+212A), because case-insensitive upstreams treat them as one field with last-wins. Same 400 and message; the guard lives in `gateway/wire.rs` (see the chat spec §12 and PROJECT-STATE risk 168).
