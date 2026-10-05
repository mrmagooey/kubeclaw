# KubeClaw v2 — OpenAI-compatible chat through the gateway (interface gap G4b)

STATUS: APPROVED — auto-develop round 1 (design decision log approved
2026-10-05). Base: `v2` @ `f07d2be6` (G4 merged). Roadmap:
`docs/plans/2026-10-04-v2-interface-gaps-roadmap.md` (G4b).

Binding authority: `docs/specs/2026-10-05-v2-gateway-embeddings.md` (the
gateway `Operation` abstraction §4, the `UpstreamClient` §3.4, the error shapes
§3.5, the configuration rules §3.6, the quota kinds §3.7, `uses` and
authorization §3.8, the Job environment §3.9, the pipeline §5) and
`docs/specs/2026-10-02-v2-capability-composition.md` (delegation tokens, the
`uses` ∩ `authorize` intersection, the ordered pipeline of §4.7, the per-turn
nested budget, the credential-less `kubeclaw-gateway` passthrough). This spec
changes none of `authorize()`, the unverified-ceiling rule, the broker,
`POST /v1/messages`, `POST /v1/embeddings` or the turn loop. It adds one gateway
operation (OpenAI chat completions) as the third implementation of `Operation`,
and generalises the pieces the second operation hard-coded to "embeddings" so a
third did not copy them.

## 1. Why

The user's aim: *"Kubeclaw needs to have the interfaces designed so that these
third party systems can safely be used by channels and other capabilities, and
so that any llm usage required by the capability can run safely through
kubeclaw."*

After G4 the gateway can forward an Anthropic Messages call and an OpenAI
embeddings call. A capability that needs a non-Anthropic CHAT model (an OpenAI,
vLLM, Ollama, Mistral or Azure-style endpoint, any server that speaks
`/v1/chat/completions`) still has no route: it would have to hold a provider key
itself or reach the provider directly, and with it bypass the user's grant, the
channel ceiling, the per-turn budget, the quota and the audit row. Chat is the
operation every OpenAI SDK, LangChain-style framework and agent library opens
with, so it is the one whose absence turns a third-party agent runtime into a
non-starter.

All of it is *interface*: how a workload names the model call, how the operator
declares which upstream and models serve it, how it is declared, granted,
charged and audited, and how an unmodified OpenAI SDK reaches it. What a
capability builds on top (an agent loop, tool execution, prompt construction) is
out of scope; the turn loop does **not** use this route.

## 2. Decisions

| # | Decision |
|---|----------|
| D1 | **Scope.** `POST /v1/chat/completions` as a third gateway `Operation` on the G4 abstraction: a typed validator, an operator-configured upstream and model allow-list, an authz resource, a quota kind, a streaming usage scanner, the OpenAI error shape. No other OpenAI route (`/v1/completions`, `/v1/responses`, `/v1/models`, audio, images, files, batch) is added. |
| D2 | **Wire.** OpenAI-compatible request and response; the body is forwarded VERBATIM and the response (JSON or SSE) is returned unchanged. The gateway validates a small set of fields and passes everything else through deliberately unvalidated (§3.2). |
| D3 | **Upstream.** `KUBECLAW_GATEWAY_CHAT_UPSTREAM` (a broker catalog entry id, also the credential id minted into the coordinator's token), `…_PATH` (default `/v1/chat/completions`), `…_MODELS` (required when the upstream is set), `…_MAX_RESPONSE_BYTES`: the identical rules and the identical startup catalog check as embeddings, implemented ONCE (§3.6). Unset upstream ⇒ `404 operation_not_configured` (OpenAI shape) before the permit, the body read and authentication, no audit row. |
| D4 | **Authorization.** Resource `llm:chat`, authorized independently of `llm:messages` and `llm:embeddings`; manifest `uses.chat: bool` (omitted from the serialised JSONB when false); effective authority = declared ∩ `authorize(Invoke, llm:chat)`, channel ceiling in turn mode. The grant is **not** seeded onto any role: an unverified channel (empty `unverified-ceiling`) gets no chat by default through the existing intersection; a test pins it. No change to `authorize()`. |
| D5 | **Quota.** Kind `llm_call`, **shared** with `/v1/messages` (§3.7). One principal who mixes Anthropic and OpenAI calls spends one budget. A chat call is one nested call in the per-turn budget (shared with messages, embeddings and `/mcp`; G4 risk 160). No new kind, no migration. |
| D6 | **Credential headers: unchanged.** `x-api-key` or `x-kubeclaw-delegation`; two differing values ⇒ `400 conflicting_credentials`; neither ⇒ `401 no_token`; `Authorization` is never read on any gateway route and never forwarded. The broker `forward_authorization` prerequisite that the G4 spec §11 named for G4b is **WITHDRAWN** (R1): chat authenticates exactly like embeddings. |
| D7 | **Validation.** Typed and streaming (no `serde_json::Value` tree): JSON object, no duplicate top-level keys (case-folded, §12), `model` exact-match allow-listed, `messages` a non-empty array of objects, `max_tokens` and/or `max_completion_tokens` REQUIRED (at least one) and each present one ≤ `KUBECLAW_GATEWAY_MAX_TOKENS_CAP`, `n` absent or exactly 1, `stream` a boolean when present, `stream_options` an object when present. Everything else passes through unvalidated and is priced upstream (§3.2). |
| D8 | **Streaming.** SSE is passed through unchanged via the shared `StreamGuard` (the in-flight permit is held for the life of the stream and released on completion AND on client disconnect; the completion line is written on drop). The gateway does NOT rewrite the body (it never injects `stream_options.include_usage`). Usage is read from the one chunk that carries a non-null `usage` object (OpenAI's final usage chunk has an empty `choices`), the `data: [DONE]` sentinel is not JSON and is ignored, and usage is logged only when present (§3.4). |
| D9 | **Errors and headers.** OpenAI error shape (G4 §3.5, no new `Reason`); no extra upstream header (`anthropic-version` is NOT sent on this route); `x-request-id` echoed and logged like embeddings. |
| D10 | **Delivery.** `uses.chat` makes `uses` non-empty, so delegation delivery to tool calls and hooks and the gateway's child delegation need no change. A tool Job with `uses.chat` gets `KUBECLAW_CHAT_BASE_URL` and the SAME single `KUBECLAW_DELEGATION_TOKEN` entry embeddings uses (set once when either is declared); `KUBECLAW_CHAT_BASE_URL` joins `RESERVED_DELEGATION_ENVS`. |
| D11 | **Vehicles.** `reference/fake-llm` gains a deterministic `POST /v1/chat/completions` (JSON, SSE with OpenAI framing, a failing model, loud rejection of malformed input); `reference/capability-echo` gains a `chat` tool (fail-closed parsing); the e2e overlay gains the `chat` catalog entry and the coordinator env. |
| D12 | **Tests** at all three levels with positive controls and mutation checks (§8, §9). |

### Resolutions of details the approved design left open (binding)

| # | Resolution |
|---|------------|
| R1 | **`forward_authorization` withdrawn (ruling).** The G4 spec §11 said chat needed a broker catalog flag so an OpenAI SDK's `Authorization: Bearer <key>` could reach the gateway. The broker strips `Authorization` on every route and workloads reach the gateway only through the broker, so no such flag is built and none is needed: an OpenAI SDK user passes a placeholder `api_key` and `default_headers={"x-kubeclaw-delegation": token}` (exactly the embeddings recipe, author guide §3a). A client that cannot add a default header cannot use the gateway; that is documented, not worked around. The G4 spec carries a correction note (§12 of that file). |
| R2 | **Output-token bound.** OpenAI has two spellings, `max_tokens` (legacy) and `max_completion_tokens` (current, required by reasoning models). At least one MUST be present, and EVERY present one must be a non-negative JSON integer ≤ `KUBECLAW_GATEWAY_MAX_TOKENS_CAP` (the same knob `/v1/messages` uses). A request carrying `max_tokens: 1` and `max_completion_tokens: 1000000` is refused: the upstream may honour either. The refusal message names both fields and the gateway cap (the cap's value is not interpolated: refusal texts are fixed strings, G4 §3.5). The gateway guarantees only that a bounded value was *sent*; an upstream that ignores it is not policed (risk 166). |
| R3 | **`n` is 1.** `n` multiplies the completion cost of one metered call, defeating the per-call cap; absent or exactly the integer 1 is accepted, anything else (0, 2, `"1"`, `1.0`, `null`) is refused. |
| R4 | **`stream` is a strict boolean.** A non-boolean `stream` (`"true"`, `1`) would let the gateway buffer a response (cap: 8 MiB, ending in a 502) that the upstream treats as a stream, so it is refused; `stream_options`, when present, must be an object (it is otherwise passed through, `include_usage` included). |
| R5 | **`anthropic-version` is not sent** on this route (`forward_headers` is empty, like embeddings). An operator who points the chat upstream at an Anthropic OpenAI-compatibility endpoint gets a working (if pointless) route: that endpoint does not require the header. Not a risk, recorded for clarity. |
| R6 | **Shared quota is documented, not hidden.** `llm_call` is charged per principal + channel instance in turn mode and per `sub` in service mode (G4 §3.7, unchanged). `kubeclaw-admin quota set --kind llm_call` bounds Anthropic and OpenAI chat together; an operator who wants them apart is a later `chat_call` kind (a one-line `QuotaKind` addition plus a migration like 0028; deliberately not built). |
| R7 | **`KUBECLAW_GATEWAY_ALLOWED_MODELS` does not apply** to chat (those are Anthropic model names, exactly as for embeddings); the chat allow-list is `KUBECLAW_GATEWAY_CHAT_MODELS`. Match is exact (no trim, no case-fold). |
| R8 | **One catalog entry may serve several operations.** `KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM` and `KUBECLAW_GATEWAY_CHAT_UPSTREAM` may name the SAME entry id (one `openai` entry, two paths): the minted token names the entry, the path selects the route. Allowed, tested at config and startup level. |
| R9 | **Response caps.** Buffered responses (non-stream, and any non-2xx) are bounded by `…_CHAT_MAX_RESPONSE_BYTES` (default 8 MiB, `[1024, 16 MiB]`), over cap ⇒ `502 upstream_response_too_large`. A 2xx streamed response has no byte cap (as for `/v1/messages`), only the 300 s upstream client timeout and the held permit (risk 167). |
| R10 | **Shared plumbing is moved, not copied.** G4 R13 named a third operation as the trigger to move the wire helpers: `has_duplicate_top_level_key`, `has_duplicate_key_in_request_or_params`, `read_capped_body` and the typed-walk primitives (`Scalar`, `Skip`, `UsageShape`, `walk`) move to `gateway/wire.rs`; `EmbeddingsConfig` becomes the shared `UpstreamConfig` (embeddings keeps its name as a type alias) parsed and catalog-checked by one pair of functions parameterised by an `OperationEnv`; the Job base-URL derivation is one function parameterised by the `uses` key. The embeddings behaviour, error texts and tests are unchanged and are the regression gate. |
| R11 | **`messages` items.** Each item must be a JSON object; roles, `content` shape (string, parts, images, audio), `tool_calls`, `tool_call_id` and `name` are NOT inspected (priced upstream). |
| R12 | **Tools and the rest pass through.** `tools`, `tool_choice`, `parallel_tool_calls`, `functions`, `function_call`, `response_format`, `logprobs`, `top_logprobs`, `logit_bias`, `modalities`, `audio`, `prediction`, `reasoning_effort`, `web_search_options`, `service_tier`, `store`, `metadata`, `user`, `seed`, `stop`, … are not inspected. Recorded as risk 163. |

## 3. Wire formats

### 3.1 Route

| Method | Path | Handler | Notes |
|---|---|---|---|
| `POST` | `/v1/chat/completions` | `operation::handler::<Chat>` | OpenAI request/response. Any other method ⇒ the existing 405 fallback (Anthropic-shaped, pre-route). |

The router becomes: `/v1/messages` (`Messages`), `/v1/embeddings`
(`Embeddings`), `/v1/chat/completions` (`Chat`), `/mcp`, `/healthz`; everything
else stays the existing 404.

### 3.2 Request validation (`Chat::validate`, pipeline step 3a, no database)

The body is walked ONCE by serde visitors that record only the SHAPE of the
fields below (no `serde_json::Value` tree; a 4 MiB body of small integers costs
no more than its bytes); the same bytes are forwarded. Unknown fields are
skipped under the same 128-deep recursion limit as embeddings.

| Check | Rule | Refusal |
|---|---|---|
| well-formed | parses as JSON | 400 `invalid_request_error: body is not valid JSON` |
| shape | top-level value is an object | 400 `invalid_request_error: body must be a JSON object` |
| duplicate keys | `wire::has_duplicate_top_level_key(body)` is false (parser differential, as G4 §3.2; keys are compared under Unicode case folding, §12) | 400 `invalid_request_error: duplicate keys in the request body` |
| `model` | a JSON string, **exactly** equal to one entry of `chat.models` | not a string / absent: 400 `invalid_request_error: model must be a string`; otherwise 400 `model_not_allowed` |
| `messages` | an array with ≥ 1 item, every item an object | 400 `invalid_request_error: messages must be a non-empty array of objects` |
| token bound present | `max_tokens` or `max_completion_tokens` exists | 400 `invalid_request_error: max_tokens or max_completion_tokens is required` |
| `max_tokens` type | when present: a non-negative JSON integer (`u64`) | 400 `invalid_request_error: max_tokens must be a non-negative integer` |
| `max_completion_tokens` type | when present: a non-negative JSON integer | 400 `invalid_request_error: max_completion_tokens must be a non-negative integer` |
| token cap | every present one ≤ `max_tokens_cap` | 400 `invalid_request_error: max_tokens and max_completion_tokens must not exceed the gateway cap` |
| `n` | when present: the integer `1` | 400 `invalid_request_error: n must be 1` |
| `stream` | when present: a JSON boolean | 400 `invalid_request_error: stream must be a boolean` |
| `stream_options` | when present: a JSON object | 400 `invalid_request_error: stream_options must be an object` |
| every other field | not inspected | — |

A request is refused by the FIRST failing row, in the table's order, all in
memory, before any database work (spec §4.7 step 3a). `null` for any checked
field is "present and wrong type" (refused), never "absent". `ParsedChat
{ model: String, stream: bool }` is what the rest of the pipeline needs.
Unlike embeddings there is no early abort (a chat body has no item cap beyond
the 4 MiB body cap), so the duplicate-key pass always runs after a complete walk.

### 3.3 Credential headers

Unchanged and identical to G4 §3.3 for every route, including
`/v1/chat/completions`. `Authorization` is never a credential and is never
forwarded. SDK recipe (author guide §3a/§3b):

```python
client = OpenAI(api_key="placeholder", base_url=gateway_base + "/v1",
                default_headers={"x-kubeclaw-delegation": token})
client.chat.completions.create(model="<an allowed model>", max_completion_tokens=256,
                               messages=[{"role": "user", "content": "hi"}])
```

The SDK's own `Authorization: Bearer placeholder` is ignored by the gateway and
stripped by the broker. `max_tokens`/`max_completion_tokens` MUST be set: the
SDK does not set either by default and the gateway refuses a request with
neither.

### 3.4 Upstream request, response and usage

The upstream request is `POST {broker}/{entry_id}{path}`, headers built only
from the client's allow-list: `x-kubeclaw-token` (a freshly minted coordinator
token naming the configured entry id, 300 s), `content-type: application/json`,
and no extras (`Chat::forward_headers` is empty). The upstream never sees
`x-api-key`, `x-kubeclaw-delegation`, `authorization`, `openai-organization`,
`openai-project`, `anthropic-version` or any other caller header.

Response: status and body pass through; headers exactly `content-type`,
`retry-after` and `x-request-id` (≤ 128 bytes, else dropped). One attempt, no
retry, redirects never followed.

**Buffered responses** (non-stream, and any non-2xx): read up to
`max_response_bytes`; over cap ⇒ `502 upstream_response_too_large` and reading
stops at the cap. For a 2xx body that is a JSON object (an array, even of objects, yields no usage) usage is read with a typed lenient parse of
the top-level `usage` object: `prompt_tokens`, `completion_tokens` and
`total_tokens`, each only when a non-negative JSON integer (an ill-typed count
is omitted, its well-typed siblings kept; a missing or null `usage` omits all).

**Streamed responses** (2xx and the request's `stream` is `true`): the bytes
are forwarded unchanged and in order; a copy is scanned by the shared SSE
splitter (events end at a blank line `\n\n`), and for each event block:

| Input | Behaviour |
|---|---|
| block with no `data:` line (comment `: keep-alive`, `event:`/`id:`/`retry:` only) | ignored |
| `data: [DONE]` (the sentinel; optional space after the colon; surrounding whitespace trimmed) | ignored: it is not JSON, never parsed, never an error, never usage |
| `data:` payload that is not a JSON OBJECT (garbage, a string, a number, an array, **including an array of objects such as `[{"total_tokens":4}]`**) | ignored; never panics, never aborts the caller's stream. Only a payload whose first non-blank byte is `{` is parsed, because a derived deserialiser would otherwise read a positional array as the usage struct and invent usage |
| JSON object whose `usage` is absent or `null` (every content chunk of a stream that requested usage) | ignored |
| JSON object whose `usage` is an object (the final usage chunk, whose `choices` is `[]`; a provider that repeats usage on every chunk) | the three counts are read as for buffered bodies; if **at least one** is well-typed the event REPLACES the usage seen so far (last wins), otherwise it is ignored |
| `choices`, `delta`, `finish_reason`, `id`, `model` | never inspected |

The scan stops (the stream is unaffected) once its buffer exceeds
`MAX_SSE_BUFFER_BYTES`, exactly like the messages route. An event framed with
`\r\n\r\n` never matches the `\n\n` splitter and therefore yields no usage;
that omits usage and never invents it (risk 165). Usage is for the LOG LINE only
(token metering stays accepted risk 115).

### 3.5 Error mapping

G4 §3.5 verbatim: the OpenAI shape
`{"error":{"message":"<code>: …","type":T,"code":"<code>"}}`, the same statuses
and codes as the messages route, `404 not_found_error operation_not_configured`
for an unconfigured chat operation. No new `Reason` is introduced.

### 3.6 Configuration (coordinator environment; `GatewayConfig::from_env`)

| Env var | Default | Rule (a violation aborts coordinator start) |
|---|---|---|
| `KUBECLAW_GATEWAY_CHAT_UPSTREAM` | unset (`404 operation_not_configured`) | Blank = unset. Set ⇒ `^[a-z0-9_-]{1,63}$`, not `kubeclaw-gateway`; at startup it must name a `Host` entry of the loaded catalog. It may equal the embeddings upstream (R8). |
| `KUBECLAW_GATEWAY_CHAT_PATH` | `/v1/chat/completions` | The G4 §3.6 path rules (one leading `/`, ≤ 256 bytes of `[A-Za-z0-9/_.~-]`, no `..`, `//` or `.` segment). |
| `KUBECLAW_GATEWAY_CHAT_MODELS` | none — **required** when the upstream is set | Comma list, items trimmed, blanks dropped, non-empty. Exact match (R7). |
| `KUBECLAW_GATEWAY_CHAT_MAX_RESPONSE_BYTES` | `8388608` | Integer in `[1024, 16777216]`. |

Any of `…_PATH`, `…_MODELS`, `…_MAX_RESPONSE_BYTES` set (non-blank) while
`…_UPSTREAM` is unset is a config error naming the stray variable. The startup
`WARN` for a catalog entry without `credential_ref` applies to the chat upstream
too (it names the operation). `KUBECLAW_GATEWAY_MAX_TOKENS_CAP` (default 8192),
`…_MAX_NESTED_CALLS_PER_TURN` and `…_MAX_DEPTH` apply to chat; `…_ALLOWED_MODELS`
does not (R7). Fixed: 4 MiB request body cap, 64 in-flight requests (shared).

### 3.7 Quota

`Chat::quota_kind()` = `QuotaKind::LlmCall`. Charging is the existing step 9
(`check_and_consume(pool, principal, channel_if(charges_channel), LlmCall)`): a
chat call and a messages call drain the same principal bucket and, in turn
mode, the same channel-instance bucket. Service-token mint already ensures a
default `llm_call` bucket, a named human without a bucket stays unrestricted
(risk 115/155 posture) and anonymous stays denied. A quota refusal is not
audited; the nested-budget step runs first (8-then-9, unchanged).

### 3.8 Manifest field, resource and authorization

```rust
pub struct Uses {
    #[serde(default)] pub llm: bool,
    #[serde(default, skip_serializing_if = "is_false")] pub embeddings: bool,
    /// May call `POST /v1/chat/completions` through the workload gateway (G4b).
    #[serde(default, skip_serializing_if = "is_false")] pub chat: bool,
    #[serde(default)] pub capabilities: Vec<String>,
}
impl Uses { pub fn is_empty(&self) -> bool { !self.llm && !self.embeddings && !self.chat && self.capabilities.is_empty() } }
```

Both manifest JSON Schemas gain `"chat": { "type": "boolean" }` under
`uses.properties`. `Uses` keeps `deny_unknown_fields`: an OLDER coordinator that
reads a manifest with `uses.chat: true` treats it as declaring nothing
(fail-closed, with the existing `warn!`); roll the coordinators before
registering such manifests (risk 159 restated for chat). A manifest that does
not declare `chat` serialises byte-identically to today.

`Target::Chat`: `resource()` = `"llm:chat"`; the declared check (step 6) reads
`uses.chat` of the LIVE manifest of `via`. Steps 4-9 are shared. The grant is an
ordinary `invoke llm:chat`, not seeded by any migration; an operator grants it
(`kubeclaw-admin role put … {"verb":"invoke","resource":"llm:chat"}`) and, for an
unverified channel, widens `unverified-ceiling` deliberately. The three grants
`llm:messages`, `llm:embeddings`, `llm:chat` are independent.

### 3.9 Tool Job environment and reserved names

```rust
pub const RESERVED_DELEGATION_ENVS: &[&str] = &[
    "ANTHROPIC_API_KEY", "KUBECLAW_DELEGATION_TOKEN",
    "KUBECLAW_EMBEDDINGS_BASE_URL", "KUBECLAW_CHAT_BASE_URL",
];
```

| `uses` | env set on the container |
|---|---|
| `chat` | `KUBECLAW_DELEGATION_TOKEN` (secretKeyRef → `delegation`), `KUBECLAW_CHAT_BASE_URL` (a literal URL) |
| `chat` + `embeddings` | ONE `KUBECLAW_DELEGATION_TOKEN` entry, `KUBECLAW_EMBEDDINGS_BASE_URL`, `KUBECLAW_CHAT_BASE_URL` |
| `chat` + `llm` | `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`, `KUBECLAW_DELEGATION_TOKEN`, `KUBECLAW_CHAT_BASE_URL` |
| other combinations | as G4 §3.9 |

`KUBECLAW_CHAT_BASE_URL` is the value of the `kubeclaw-gateway` catalog entry's
`base_url_envs["ANTHROPIC_BASE_URL"]` (the same value as
`KUBECLAW_EMBEDDINGS_BASE_URL`; computed by the coordinator, not folded, so a
chat-only tool receives no `ANTHROPIC_BASE_URL`); the tool appends
`/v1/chat/completions`. A missing gateway entry or key fails only that tool call.
`KUBECLAW_DELEGATION_TOKEN` is one env entry whenever `embeddings` OR `chat` is
declared (never two entries of the same name); the token is never a literal.
Run-time and registration-time reserved-env guards use the constant, so the new
name is covered by both with no further change. The seed flags `--tool-uses` /
`--capability-uses` accept `{"chat":true}` (they validate through `Uses`).

### 3.10 Usage log line

One `tracing::info!` per chat request that reaches the upstream, target
`gateway.chat`, message `gateway chat request completed`, written when a
buffered response completes, when an oversize refusal is issued (status 502, no
usage), and — for a stream — when the `StreamGuard` drops (normal end or client
disconnect):

| Field | Value |
|---|---|
| `sub`, `via`, `mode`, `model`, `status`, `request_id` | as embeddings (G4 §3.10) |
| `prompt_tokens`, `completion_tokens`, `total_tokens` | the usage of §3.4, each omitted when absent, never `0` |

The line never contains a credential header value, a token, a prompt, a
completion, a tool argument or any request/response body text.

## 4. The operation

`Chat` is a zero-sized type implementing the G4 `Operation` trait:

| Item | Value |
|---|---|
| `NAME` | `"chat"` |
| `ERROR_SHAPE` | `ErrorShape::OpenAi` |
| `REQUEST_ID_HEADER` | `x-request-id` |
| `OVERSIZE` | `Reason::UpstreamResponseTooLarge` |
| `target()` | `Target::Chat` |
| `quota_kind()` | `QuotaKind::LlmCall` |
| `route` / `max_response_bytes` | from `GatewayConfig.chat` (unconfigured: `OperationNotConfigured` / cap 0, never unlimited) |
| `validate` | §3.2 |
| `wants_stream` | the parsed `stream` flag |
| `forward_headers` | none |
| `usage_from_body` / `scan_sse_block` | §3.4 |
| `log_completed` | §3.10 |

No change to `operation.rs`'s pipeline, `StreamGuard` or `UpstreamClient`.

## 5. Pipeline for `/v1/chat/completions`

G4 §5 with `Embeddings` replaced by `Chat`, `llm:embeddings` by `llm:chat`,
`uses.embeddings` by `uses.chat` and `embedding_call` by `llm_call`: step 0
`operation_not_configured`; 1 permit and 4 MiB body; 2-3 credentials and
verification; 3a validation; 4-5 depth and mode; 6 declared; 7 authorize
(audited, names `via`); 8 nested budget; 9 quota `llm_call`; 10 forward,
pass-through, usage log. Every refusal after step 3 writes the existing
`write_gateway_refusal` audit row with resource `llm:chat` and the token's `via`.

## 6. Reference vehicles

- `reference/fake-llm`: `POST /v1/chat/completions` records `{path: "/v1/chat/completions", headers}`
  into `/debug/calls` and replies deterministically. Request: a JSON object with a string
  `model` (default `fake-chat-1`), a non-empty `messages` array of objects, optional `stream`
  (boolean) and `stream_options.include_usage`; anything else malformed is `400` with a fixed
  text (a loud rejection, never a defaulted reply). Reply text `fake chat reply to: <last
  message's text>`, echoed EXACTLY (no whitespace normalisation), where a message's text is its string `content`, or the
  `text` parts joined with one space; EVERY message must have one or the other, a message with neither is `400` even when it
  is not the last. `completion_tokens` counts whitespace-separated words of the reply. Usage: `prompt_tokens` = 3 × the number of messages, `completion_tokens` = the
  number of whitespace-separated words of the reply, `total_tokens` = their sum. Non-stream:
  `{"id":"chatcmpl-fake","object":"chat.completion","created":0,"model":M,"choices":[{"index":0,
  "message":{"role":"assistant","content":R},"finish_reason":"stop"}],"usage":{…}}`. Stream
  (`text/event-stream`): a role chunk, one content chunk per word, a final chunk with
  `finish_reason:"stop"`, then — only when `stream_options.include_usage` is `true` — a usage
  chunk with `"choices":[]` and the `usage` object, then `data: [DONE]`; every chunk except the
  usage chunk carries `"usage":null`. The model `fake-chat-fail` answers `500` with the body
  `chat backend exploded` (the non-2xx pass-through case).
- `reference/capability-echo`: tool `chat` `{prompt: string}` calls `{gateway_url}/v1/chat/completions`
  with the inbound `x-kubeclaw-delegation`, model `KUBECLAW_CHAT_MODEL` (default `fake-chat-1`),
  `max_tokens: 64`, one user message, non-stream, and returns `chat reply from <model>: <content>`.
  It FAILS CLOSED: a non-2xx is an `isError` result carrying the gateway's `code`; a 2xx whose body
  is not JSON, or lacks a non-empty string `model`, a non-empty `choices` array, or a non-empty
  string `choices[0].message.content`, is an `isError` result naming the defect, never a
  plausible-looking reply. The shared gateway-call code with `embed` is one function.
- e2e overlay: catalog entry `chat` → `fake-llm:8080` (credential `anthropic-fake-key`, the
  `embeddings` precedent); coordinator env `KUBECLAW_GATEWAY_CHAT_UPSTREAM=chat`,
  `KUBECLAW_GATEWAY_CHAT_MODELS=fake-chat-1,fake-chat-fail`. The overlay is applied only by
  `cluster-up.sh` (`kubectl apply -k e2e/manifests`); every chat e2e test begins with a
  precondition that reads the coordinator Deployment's env and fails fast with the
  `kubectl apply -k e2e/manifests` instruction when `KUBECLAW_GATEWAY_CHAT_UPSTREAM` is absent.

## 7. Documentation

- `docs/capability-author-guide.md`: `uses.chat` in §1 and the reserved-env list; a new §3b "Chat
  (`POST /v1/chat/completions`)" beside §3a (request, required token bound, `n`, streaming and
  usage, SDK setup incl. the placeholder key + default header, shared `llm_call` quota, errors);
  §3a's "not available yet" text corrected; §4 gains `KUBECLAW_CHAT_BASE_URL`; §5 notes the shared
  bucket; §7 gains `llm:chat` rows.
- `docs/INSTALL.md`: the gateway env table gains the four chat variables; the chat catalog /
  environment / grant steps (an OpenAI-style entry, one entry serving both operations); the
  "not available yet" text removed.
- `docs/PROJECT-STATE.md`: risks 163-167 (§10), a section for G4b.
- `docs/specs/2026-10-05-v2-gateway-embeddings.md`: correction (§12) that the `forward_authorization`
  prerequisite of §11 / R1 is withdrawn.
- Roadmap: G4b state.

## 8. Tests

### 8.1 Unit

- `gateway/wire.rs` (moved tests keep their assertions): the duplicate-key detector, the
  `read_capped_body` error classification; new: `Scalar` classifies bool/object/other, `walk`
  maps malformed JSON, a non-object and an abort sentinel correctly, `UsageShape` reads three
  counts and keeps the well-typed ones.
- `gateway/mod.rs`: chat config — unset ⇒ `None`; defaults; overrides; upstream without models ⇒
  error; stray `…_PATH`/`…_MODELS`/`…_MAX…` without upstream ⇒ error naming it; ONE rule matrix
  run over BOTH operations (`for env in [EMBEDDINGS_ENV, CHAT_ENV]`: id charset, `kubeclaw-gateway`,
  path rules, size bounds 1023/1024/16 MiB/16 MiB+1) so the rules cannot drift; the same entry id
  for both operations parses; `check_catalog` (chat missing, Tunnel, Verify, Host ok; chat checked
  independently of embeddings); the credential-less warning names the operation.
- `gateway/chat.rs`: §3.2 row by row (every refusal; each token field alone, both, null, negative,
  float, string, cap and cap+1; `n` 0/1/2/"1"/null; `stream` types; `stream_options` types;
  `messages` empty/non-array/non-object item; model case and whitespace; duplicate `model`; nested
  duplicates pass; unknown and deeply nested fields pass; an over-deep body is "not valid JSON"; a
  4 MiB-class `messages` array validates); `usage_from_body` (present, absent, wrong type, partial);
  `scan_sse_block` (usage chunk with empty `choices`; `usage: null` chunks; `[DONE]` before and
  after usage; keep-alive comments; non-JSON and non-object data; `event:` lines; an ill-typed usage
  does not erase a good one; a later good usage replaces an earlier one); the operation's wire
  contract; a configless gateway never validates (fails closed).
- `jobs/k8s.rs`, `admin/validation.rs`, `turn/delegation.rs`, `store` (`Uses`), `proto` schemas,
  `quota.rs` (nothing new: `llm_call` unchanged), `kubeclaw-coordinator` seed-flag error text.
- `reference/fake-llm`, `reference/capability-echo`: the new route and tool.

### 8.2 Integration (real Postgres via `fresh_db()`; `crates/coordinator/tests/gateway_pipeline.rs` helpers reused or generalised, never copied)

Startup (`tests/gateway_startup.rs`): a bad chat config, a chat upstream missing from the catalog,
a non-`Host` entry each abort; the credential-less warning for the chat upstream; one entry serving
both operations passes. Registry/admin: `uses.chat` round-trips for tools and capabilities and a
non-boolean is 400; the Job and delegation-delivery rows. Gateway (`gateway_pipeline.rs`, wiremock
upstream at `/chat/v1/chat/completions`):

- `chat_happy_path_is_byte_identical_and_the_upstream_sees_only_the_coordinators_token` — body
  forwarded byte for byte, response unchanged, the upstream sees the coordinator token naming `chat`,
  content-type, and NONE of `x-api-key`, `x-kubeclaw-delegation`, `authorization`,
  `openai-organization`, `anthropic-version`, `x-custom-leak`; no header value contains the token.
- `authorization_is_ignored_on_every_gateway_route_and_never_forwarded` EXTENDED with
  `/v1/chat/completions` (the single permitted edit of an existing test; its positive control grows
  from two accepted upstream calls to three).
- `chat_credential_headers_follow_the_two_header_rule`.
- `chat_undeclared_is_not_declared_and_audited`,
  `chat_without_the_grant_is_not_permitted_and_the_three_grants_are_independent` (`llm:messages` or
  `llm:embeddings` alone never admits chat; `llm:chat` alone never admits the others),
  `chat_unverified_channel_is_denied_until_the_ceiling_is_widened`.
- `chat_model_must_match_exactly`, `chat_token_bound_is_required_and_capped_on_both_fields` (through
  the listener: the upstream received NOTHING for each refusal, positive controls at the cap),
  `chat_n_above_one_and_non_boolean_stream_never_reach_the_upstream`,
  `chat_duplicate_keys_never_reach_the_upstream`,
  `chat_validation_runs_before_the_database_steps`.
- `chat_is_charged_llm_call_not_embedding_call_and_shares_the_bucket_with_messages` (a 3-token
  `llm_call` bucket drains jointly across messages and chat; the `embedding_call` bucket is untouched;
  the channel bucket is independent through the shared helper; a quota refusal writes no deny row),
  `chat_in_service_mode_is_charged_to_the_service_principal`,
  `chat_shares_the_per_turn_nested_budget_with_llm_and_embeddings`.
- `chat_streaming_passes_through_in_order_with_its_content_type_and_logs_usage_from_the_usage_chunk`
  (events complete and in order, `[DONE]` last; the log line carries all three counts),
  `chat_stream_without_a_usage_chunk_logs_no_usage_and_done_never_invents_any` (positive control: the
  same stream with a usage chunk logs it),
  `dropping_a_streaming_chat_response_releases_the_permit_and_still_logs` (the messages test and this
  one share one extracted helper).
- `chat_response_over_the_cap_is_a_502_upstream_response_too_large`,
  `chat_unconfigured_is_a_404_operation_not_configured_before_authentication`,
  `chat_errors_are_openai_shaped`, `chat_completion_log_has_usage_when_present_and_omits_it_when_absent`,
  `chat_upstream_non_2xx_passes_through_unchanged_and_is_never_retried`,
  `chat_pre_auth_refusals_are_openai_shaped`.
- `a_callee_declaring_only_chat_gets_a_child_delegation_through_mcp` and `delegation_delivery.rs`
  rows for chat-only `uses`.
- Listener-level tests of the untrusted UPSTREAM: `chat_junk_upstream_events_still_stream_to_the_client_and_log_no_usage`
  (junk, non-JSON, non-object, array-of-objects and ill-typed events stream through byte for byte and log no usage;
  positive control: the same junk plus a usage chunk logs it),
  `chat_stream_true_with_a_non_2xx_upstream_passes_the_error_through_buffered` (verbatim, never retried, an error body's
  `usage` never read; control: a 200 streams) and `chat_oversize_response_stops_reading_at_the_cap_and_logs_completion`.
- The existing `GatewayConfig` struct literals gain `chat: None`; **every other existing gateway test
  must pass unchanged** (the embeddings tests are the regression gate of the generalisation).
  **Extraction ruling:** an existing embeddings test may be turned into a shared `assert_*` helper (so chat runs the
  identical assertions) ONLY if every assertion is preserved verbatim (same macros, same expected values, same messages;
  the parameter substitutions `op.path`/`op.upstream_path`/`op.resource`/`op.log_target`/`(op.body)()`/`(op.cfg)()` are the
  only edits) and the original test remains as a one-line caller. The plan lists each rewritten test and states
  "assertions unchanged"; a chat-only strengthening is an ADDITION, never a weakening.

### 8.3 End to end (minikube; `e2e/tests/capability_composition.rs`, the embeddings tests' helpers generalised)

1. `a_capability_chats_through_the_gateway_in_turn_mode` — a turn in which the model calls
   `echo__chat`; the reply shows `chat reply from fake-chat-1: fake chat reply to: <prompt>`; exactly
   one `llm:chat` allow row `via capability:echo`; fake-llm saw exactly one `/v1/chat/completions`
   call (plus the turn's own two `/v1/messages`), carrying the broker-stamped key and neither the
   delegation nor an `eyJ` value.
2. `a_service_token_chats_through_the_gateway_without_a_turn` — `svc:summarise` with `uses.chat`
   and the grant: 200 JSON through the broker route (usage present), then a streamed call with
   `include_usage` whose body ends with `data: [DONE]` and contains the usage chunk, and a second streamed
   call without it (no usage chunk: the gateway never injects it); three upstream
   chat calls (one JSON, two streamed), zero `/v1/messages`; audit rows attributed `svc:summarise via capability:summarise`.
3. `chat_is_refused_when_not_granted_and_the_upstream_is_never_called` (positive control: grant it).
4. `chat_is_refused_not_declared_when_the_capability_omits_uses_chat` (positive control: declare it).
5. `the_llm_call_quota_is_shared_by_chat_for_a_service_principal` — the `llm_call` bucket at 0 ⇒ chat
   429 with `retry-after` (and the `embedding_call` bucket untouched); refilled ⇒ 200.

Every chat e2e test first checks the operation is configured (`CHAT.configured()` on the `GatewayOp` descriptor) (fails fast with the `kubectl apply -k
e2e/manifests` instruction). The implementer compiles the e2e crate but does not run it.

## 9. Mutation checks (atomic mutate/test/restore; mktemp backup + `cp` restore + `touch`; every one a PAIR: green unmutated, red mutated)

1. **Charged the wrong kind.** `Chat::quota_kind()` returns `QuotaKind::EmbeddingCall` ⇒
   `chat_is_charged_llm_call_not_embedding_call_and_shares_the_bucket_with_messages` fails.
2. **`llm:messages` admits chat.** `Target::Chat`'s `resource()` returns `"llm:messages"` ⇒
   `chat_without_the_grant_is_not_permitted_and_the_three_grants_are_independent` fails.
3. **Cap not enforced for `max_completion_tokens`.** The cap loop in `Chat::validate` checks only
   `max_tokens` ⇒ the validator unit test and `chat_token_bound_is_required_and_capped_on_both_fields` fail.
4. **`n > 1` admitted.** The `n` check accepts any integer ⇒ the validator unit test and
   `chat_n_above_one_and_non_boolean_stream_never_reach_the_upstream` fail.
5. **`[DONE]` invents usage.** The sentinel branch of `scan_sse_block` writes zero counts ⇒ the scanner
   unit test and `chat_stream_without_a_usage_chunk_logs_no_usage_and_done_never_invents_any` fail.
6. **`[DONE]` crashes.** The sentinel branch is deleted and the JSON parse is unwrapped ⇒ the scanner
   unit test fails (a panic on `[DONE]` or on non-JSON data).
7. **`Authorization` forwarded.** (Two files, one command.) `ALLOWED_EXTRA_HEADERS` gains
   `authorization` and `Chat::forward_headers` returns the caller's `authorization` ⇒ the extended
   `authorization_is_ignored_on_every_gateway_route_and_never_forwarded` fails.
8. **Stream flag ignored.** `Chat::wants_stream` returns `false` ⇒
   `dropping_a_streaming_chat_response_releases_the_permit_and_still_logs` and the streaming
   pass-through test fail (the gateway buffers an endless stream).
9. **Model allow-list bypass.** `Chat::validate` skips the model membership test (or compares with
   `eq_ignore_ascii_case`) ⇒ `chat_model_must_match_exactly` and the validator unit test fail.
10. **Declared check skipped.** `admit_target` treats `Target::Chat` as declared ⇒
    `chat_undeclared_is_not_declared_and_audited` fails.
11. **Response cap disabled.** `UpstreamConfig::response_cap` returns `usize::MAX` ⇒
    `chat_response_over_the_cap_is_a_502_upstream_response_too_large` and the embeddings equivalent fail.
12. **Duplicate-key guard dropped** from `Chat::validate` ⇒ the validator test and
    `chat_duplicate_keys_never_reach_the_upstream` fail.
13. **Reserved name removed.** `KUBECLAW_CHAT_BASE_URL` leaves `RESERVED_DELEGATION_ENVS` ⇒ the
    reserved-env run-time and registration tests fail.
14. **Duplicate token entry.** `build_job_spec` pushes `KUBECLAW_DELEGATION_TOKEN` once for
    embeddings and again for chat ⇒ the both-declared Job env test fails.
15. **Config rules drift.** The chat env path rule is bypassed (the shared `valid_upstream_path` call
    skipped when `env.name == "chat"`) ⇒ the both-operations rule matrix fails.
16. **Positional array read as usage.** The object-only guard of the usage parser is removed ⇒ the scanner and
    buffered-usage unit tests and the junk-upstream listener test fail (`[{"total_tokens":4}]` would "have" usage).

## 10. Accepted risks (continue PROJECT-STATE §4 numbering; highest today is 162)

163. **Chat requests and responses are not inspected beyond §3.2.** `messages`
     content, images, audio, `tools`, `tool_choice`, `response_format`,
     `web_search_options`, `modalities`, `service_tier`, `store`, `metadata`,
     `user` and every other field pass to the operator-chosen upstream untouched
     and are priced there. A granted capability can therefore spend on provider
     tools (search, code interpreter style features), ask the provider to store
     the exchange (`store: true`), or stamp an end-user id of its choosing into
     the provider's abuse monitoring (`user`). Completions come back
     uninspected. Third-party data handling is the operator's choice of upstream.
164. **Chat shares the `llm_call` budget and the per-turn nested budget.** The
     quota is count-based, not token-metered (restates 115/154): one call with a
     4 MiB prompt and the maximum `max_completion_tokens` costs one `llm_call`.
     A capability that mixes Anthropic and OpenAI calls spends one bucket and one
     per-turn budget of 32 (risk 160 restated); a named human without an
     `llm_call` bucket is unrestricted (risk 155 restated). No separate
     `chat_call` kind exists (R6).
165. **Stream usage is best-effort and only as good as the upstream.** The
     gateway does not inject `stream_options.include_usage` (the body is
     forwarded verbatim), so a caller that does not request it produces no usage
     line. An upstream that frames events with `\r\n\r\n`, or a stream whose
     scan buffer exceeds `MAX_SSE_BUFFER_BYTES`, also yields none. Absent usage
     is omitted, never invented or zeroed. Usage never meters anything.
166. **The output-token cap is validated, not enforced.** The gateway proves a
     bounded `max_tokens`/`max_completion_tokens` and `n = 1` were SENT; an
     upstream that ignores the field, counts it differently (reasoning tokens),
     or rejects the legacy spelling is not policed. `max_tokens: 0` passes the
     gateway like it passes `/v1/messages`.
167. **A stream holds an in-flight permit for its whole life.** The 64-permit
     pool is shared by every route, and a chat stream may run until the 300 s
     upstream client timeout (no byte cap on a 2xx stream, R9), so a burst of
     long streams can starve messages, embeddings and `/mcp` (restates 158; there
     are no per-operation pools).

## 11. Out of scope

- Any other OpenAI route (`/v1/completions`, `/v1/responses`, `/v1/models`, audio, images, files,
  batch, assistants), the Realtime API.
- A `chat_call` quota kind or token metering (R6, risk 115); cost accounting.
- Multiple upstreams per operation, per-model routing or fallback (risk 156).
- Gateway-side injection or rewriting of any request field (`stream_options.include_usage`, `n`,
  token caps): the body is forwarded verbatim.
- A broker `forward_authorization` catalog flag (R1: withdrawn, not deferred) and any Bearer/
  `Authorization` handling on the gateway.
- Any use of chat by the turn loop; tool execution, an agent loop or prompt construction (capabilities
  build those).
- A `uses.operations[]` manifest shape (a later manifest version bump, as G4 D5).
- Changes to `authorize()`, the unverified-ceiling, the broker, `/v1/messages`, `/v1/embeddings` or
  the migrations.

## 12. Plan-time corrections

(the code is authoritative)

- **Case-fold parser differential (final review).** D7 and the §3.2 duplicate-key row now read:
  the top-level guard refuses any two top-level keys that are equal under Unicode simple case
  folding (each char upper- then lower-cased, so U+017F and U+212A fold), not only byte-identical
  repeats, with the same 400 `invalid_request_error: duplicate keys in the request body`. Reason:
  Go-style upstreams (Ollama and many OpenAI-compatible proxies) match JSON keys
  case-insensitively with last-key-wins, so `{"model":"allowed","MODEL":"other"}` or
  `"MAX_TOKENS":999999999` would pass the exact-match allow-list and cap. The guard is the shared
  `wire` one, so `/v1/messages`, `/v1/embeddings` and `/mcp` inherit it. Recorded as PROJECT-STATE
  risk 168.
