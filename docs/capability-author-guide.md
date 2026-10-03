# Using the LLM and other capabilities from a capability or tool

Audience: authors of capabilities (MCP servers the coordinator dials) and tool
images (OCI Jobs). Authority: `docs/specs/2026-10-02-v2-capability-composition.md`
(§6, §13 C10). Cycle 1 covers LLM calls (`POST /v1/messages`); calling other
capabilities through `/mcp` arrives with cycle 2.

## How it works

Your workload never holds an LLM credential. The coordinator mints a
short-lived **delegation token** for the call and your workload presents it to
the coordinator's *workload gateway* through the broker's `kubeclaw-gateway`
route. The gateway acts with the **intersection** of the invoking user's grants
and what your manifest declares in `uses`, charges the user's quota, and
forwards to the model.

## 1. Declare `uses`

Add the optional `uses` property to your tool or capability manifest (absent
means nothing is declared):

```json
"uses": { "llm": true, "capabilities": ["other_capability"] }
```

- `llm`: boolean, allows `POST /v1/messages`.
- `capabilities`: unique names matching `^[a-z0-9_]+$`; each must be registered
  at `put` time, must not be your own name and must not be a reserved name
  (`kubeclaw`, `kubeclaw_*`, `kubeclaw-*`). (Calling them is cycle 2.)
- A tool with `uses.llm` must not declare a credential whose catalog entry
  sets a `base_url_envs` key that the gateway entry also sets (for example
  `ANTHROPIC_BASE_URL`); `put` refuses it with 400 naming the key.

`uses` changes only through a re-`put`. Operators review it at registration:
declaring `uses` asks for spend authority.

## 2. In-turn, in a capability

The coordinator adds the header `x-kubeclaw-delegation: <token>` to the
`tools/call` request (and to hook calls) when your manifest's `uses` is
non-empty. It is not sent on `initialize` or `tools/list`.

- Read it from the inbound request and use it as the gateway credential.
- Never log it and never persist it; it dies with the turn.
- Do not cache it across calls.

**Where the gateway URL comes from.** A capability Deployment is NOT given
`ANTHROPIC_BASE_URL` (only tool Jobs are). The operator must supply the gateway
route in the capability's own configuration:
`http://broker.<ns>.svc.cluster.local:8443/kubeclaw-gateway`. The reference
reads `KUBECLAW_BROKER_URL` and appends `/kubeclaw-gateway`
(`reference/capability-summarise/src/main.rs`, `Config::from_env`, with an
optional `KUBECLAW_GATEWAY_URL` override).

**Minimal request** (what the reference sends,
`reference/capability-summarise/src/main.rs`, `summarise`):

```
POST {gateway_url}/v1/messages
x-api-key: <the inbound x-kubeclaw-delegation value>
anthropic-version: 2023-06-01
content-type: application/json

{"model": "<an allowed model>", "max_tokens": 64,
 "messages": [{"role": "user", "content": "..."}]}
```

**Verified example (Rust/axum).** `reference/capability-summarise` reads the
header and calls the gateway with a plain HTTP client configured with only a
base URL and an API key (its `delegation_header` function plus the wiremock
tests are the conformance fixture):

```rust
fn delegation_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-kubeclaw-delegation")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}
```

See `reference/capability-summarise/src/main.rs`.

**Other languages.** This repository pins no TypeScript, Python or `rmcp` MCP
SDK version and has no conformance fixture for them, so no snippets are given.
The wire contract is all you need: the header is `x-kubeclaw-delegation`,
case-insensitive as for any HTTP header, and its value is the opaque token.
Consult your MCP SDK's documentation for reading request headers inside a tool
handler.

## 3. Calling the gateway with a stock SDK

A stock Anthropic SDK needs only two settings:

- `base_url`: the value of `ANTHROPIC_BASE_URL`, i.e. the broker's
  `kubeclaw-gateway` route (for example
  `http://broker.<namespace>.svc.cluster.local:8443/kubeclaw-gateway`). The SDK
  appends `/v1/messages`.
- `api_key`: the delegation token. The SDK sends it as `x-api-key`; the gateway
  also accepts `x-kubeclaw-delegation`. `Authorization: Bearer` is **not** read.

No custom client code is required. Set `max_tokens` (the gateway refuses a
missing value or one above its cap) and use a model from the install's
allow-list.

## 4. In a tool Job

When the tool's `uses.llm` is true the Job gets `ANTHROPIC_API_KEY` (the
token, injected from a Secret key reference, never a literal) and
`ANTHROPIC_BASE_URL` automatically, so a stock SDK with its default constructor
just works. The token is also available as a file at
`/var/run/kubeclaw/delegation` (the canonical channel; a tool with a non-empty
`uses` that is not `llm` gets only the file). The token is valid for the tool's
timeout plus a small slack.

## 5. Background work (service mode)

For calls outside any turn, ask the operator for a service token:
`kubeclaw-admin capability service-token mint|rotate <capability>`. Store it as
a Secret, mount it into your Deployment and present it exactly like a turn
token (`x-api-key` or `x-kubeclaw-delegation`).

- The principal is `svc:<capability>` and it starts with **no grants**. The
  operator must bind `invoke llm:messages` and any `capability:<Y>` you call
  (otherwise every call is 403 `not_permitted`). It has default 60/h
  `llm_call` and `tool_invocation` buckets.
- Your manifest's `uses` still applies: anything not declared is refused even
  if the principal is granted it.
- There is no turn, so there is no `turn_ended`. After `rotate`, older tokens
  get 401 `token_revoked`; if the operator disables `svc:<cap>` you get 403
  `principal_disabled`; deleting the capability retires the principal.
- Tokens expire (default 30 days, 90 maximum) and then return 401; ask the
  operator to re-mint or rotate and redeploy the Secret.
- In service mode the identity token sent to callee capabilities has empty
  `channel_instance` and `conversation_ref`.

## 6. What to expect

All refusals have the Anthropic error shape
`{"type":"error","error":{"type":T,"message":M}}`. Upstream model errors pass
through verbatim.

| Status | Meaning |
|---|---|
| 401 `authentication_error` | no or invalid token; `turn_ended` after the turn ends (do not cache the token); `token_revoked` |
| 403 `permission_error` | anything undeclared in `uses`, not permitted for the **user** (a capability that declares `uses` still fails for a user who cannot use the target; the user needs `invoke llm:messages`), depth exceeded, disabled principal, unknown target |
| 400 `invalid_request_error` | bad JSON, duplicate top-level keys, missing or over-cap `max_tokens`, a model outside the install's allow-list, or both `x-api-key` and `x-kubeclaw-delegation` present with different values |
| 408 `request_timeout` | the body was not fully received within 30 s |
| 413 `request_too_large` | body over 4 MiB |
| 429 `rate_limit_error` | quota exhausted (honour `retry-after`), the turn's nested-call budget used up, or the gateway's concurrency cap |
| 500 / 502 `api_error` | internal failure / upstream or broker transport failure |

## 7. Diagnosing a refusal

403 `permission_error` messages are fixed strings that name the reason code but
not the principal or resource; the audit row has the detail. The operator reads
the authorization audit, which the operator can read with
`kubeclaw-admin audit authz --verdict deny [--user <username>] [--resource
llm:messages] [--since <RFC3339>]` (needs `admin:audit`); each row carries the
`reason` and, for gateway calls, `via` (`capability:<name>` or `tool:<name>`).
Common causes:

| Symptom | Cause and fix |
|---|---|
| 403 `not_declared` | the manifest lacks `uses` (or the target): re-`put` the manifest with `uses` |
| 403 `not_permitted` on `llm:messages` | the **user** (or `svc:<cap>`) lacks `invoke llm:messages`: grant it in a role they hold |
| 403 for a user on a `verification: none` channel | the unverified-ceiling role lacks `invoke llm:messages`: add it deliberately, or use a verified channel |
| 400 model not allowed | the model is not in `KUBECLAW_GATEWAY_ALLOWED_MODELS` |
| 400 `max_tokens` | missing, or above `KUBECLAW_GATEWAY_MAX_TOKENS_CAP` (default 8192) |
| 429 `nested_budget_exceeded` | the turn used its `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN` budget |
| 429 quota | the principal's or channel instance's `llm_call` bucket is empty; honour `retry-after` |
| 403 `depth_exceeded` | call chain deeper than `KUBECLAW_GATEWAY_MAX_DEPTH` |

If the coordinator cannot mint a delegation token for a call (for example an
empty conversation reference), your capability hook or tool call is skipped or
returns a per-call error and the turn continues (a failed `on_attachment` hook aborts the turn); code defensively for a missing header.
