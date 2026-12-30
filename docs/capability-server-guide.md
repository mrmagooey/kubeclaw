# Writing a capability (the server side)

Audience: you are writing the MCP server that the coordinator dials. This page puts the steps in order and links to the
sections that hold the detail. The outbound side (calling the LLM and other capabilities from your server) is
`docs/capability-author-guide.md`; the client behaviour you must build against is its
[section 5i](capability-author-guide.md#5i-what-the-coordinator-sends-you). A working example is
`reference/capability-echo` (built on the capability SDK, as are `reference/capability-summarise`, `capability-external` and `capability-auth-proxy`). Authority: `docs/specs/2026-09-12-v2-architecture-design.md` section 6.3 and
`docs/specs/2026-09-14-v2-m2b-capabilities.md`.

This is a separate file because the author guide is organised around outbound calls and is already long. This page is an
ordered walkthrough that mostly links; the facts live where they are linked.

## 1. What a capability is

A capability is an MCP server reachable over streamable HTTP at one URL (the `endpoint` in its manifest, usually ending in
`/mcp`). The coordinator is its only client. It lists your tools, and the model can call them as `<capability>__<tool>`. It may
also call your hooks (section 6). A server that exposes no hooks is a plain tool provider.

Every manifest field, with type, required/default and meaning, is in [capability author guide section 5r](capability-author-guide.md#5r-capability-manifest-reference).

You are semi-trusted. You hold no LLM credential; you reach the model only through the gateway (author guide, section 1 to 3).

## 2. Serve the endpoint

Implement `initialize`, `tools/list` and `tools/call` over HTTP POST at the endpoint. Answer with JSON or SSE. Be stateless: every
operation is a fresh session. Do not answer the endpoint with a redirect: the coordinator never follows one. Keep each response under 1 MiB and each request
under 120 s. Answer `notifications/initialized` with any 2xx (202 is usual) and answer the closing `DELETE` with 200, 202, 204, 404 or 405: every
operation sends both. The coordinator today logs an HTTP refusal of `notifications/initialized` and continues, and ignores the result of the `DELETE`, but other MCP clients are strict, so answer both. After `initialize` the coordinator sends `MCP-Protocol-Version` (the version your `initialize` answer returned, else `2025-06-18`) on every request, including the notification and the `DELETE`. The exact client behaviour, including pagination, id matching and tool-name rules, is
[section 5i](capability-author-guide.md#5i-what-the-coordinator-sends-you).

A minimal exchange for a tool named `echo` (after `initialize` and `notifications/initialized`). Each pair is a request from the coordinator
followed by your response:

```json
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Repeat the text.","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}

{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"text":"hi"}}}
{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"hi"}],"isError":false}}
```

## 3. Authenticate every request

Every request carries `Authorization: Bearer <identity token>`. Verify it before doing any work: EdDSA, the broker's keys,
`typ` = `identity`, `aud` = your registered name, not expired. The claim table and a test vector are in
[section 5b](capability-author-guide.md#5b-verifying-the-identity-token). `sub` is the user. Who the user is beyond the id (name,
email, groups) is [section 5c](capability-author-guide.md#5c-principal-claims-who-is-the-user), and only if your manifest asks.

**Use the SDK.** A Rust author depends on `kubeclaw-capability-sdk` with `features = ["fetch"]`: `bearer_token`, `KeyClient::verify_with_refresh` (strict: tool calls only; `verify_purpose_with_refresh` for the hook purposes)
and the typed hook arguments and results replace the verification code above (versioning and how to pin it: channel adapter guide,
section 17). A TypeScript author verifies against `GET {broker_url}/keys.jwks` with the stock `jose` block of
[section 5b](capability-author-guide.md#verifying-with-a-stock-jose-library-typescript).

Authorization to reach you is decided by the coordinator, per capability or, when the operator grants `capability:<name>/<tool>`, per tool
([section 5j](capability-author-guide.md#5j-what-kubeclaw-does-not-do-for-you)). Anything finer is yours to decide from the token.

## 4. Define tools

List each tool with a `name`, a `description` and an `inputSchema`. The coordinator validates the model's arguments against the
schema before calling you, but only the schema, so still check semantics
([author guide, section 2](capability-author-guide.md#2-in-turn-in-a-capability)). Names must be short and made of letters, digits,
`_` and `-`. Do not use the `kubeclaw/` prefix: it is reserved for hooks and those tools are never shown to the model.

What your tool returns, and what the model and the user each see, is
[section 5e](capability-author-guide.md#5e-returning-content-what-the-model-and-the-user-each-see).

## 5. Errors

- A tool failure the model should read: HTTP 200 with `isError: true` and a text block. The text reaches the model verbatim and
  counts as a healthy answer.
- A request you reject (bad token, bad arguments): a 4xx, or a JSON-RPC error. These never count against your health.
- A 5xx on `tools/call` reaches the model as a bare "answered HTTP 500" with your message lost, so return `isError: true` instead.
  A 5xx on `initialize` or `tools/list` counts toward hiding you from every turn ([health probes](capability-author-guide.md#health-probes)).
- Long work: return a task handle and finish later ([section 5g](capability-author-guide.md#5g-background-tasks)).
- Cancellation arrives as a dropped connection and, best effort, `notifications/cancelled`
  ([section 5f](capability-author-guide.md#5f-cancellation-the-turn-deadline-and-long-work)).

## 6. Hooks

A hook is a tool with a reserved name. You declare the ones you serve in the manifest's `hooks` array; no other `kubeclaw/` or `kubeclaw.` name is
accepted there. Each hook has two spellings: the dotted form is preferred and the `kubeclaw/` form remains accepted (`kubeclaw/on_attachment`, `kubeclaw/on_turn_pre`, `kubeclaw/on_turn_reply`, `kubeclaw/on_turn_post`, `kubeclaw/on_tool_result`, `kubeclaw/on_tool_call`, `kubeclaw/on_principal_disabled`, `kubeclaw/on_principal_enabled`, `kubeclaw/on_principal_erased`, `kubeclaw/on_task_complete`: ten hooks in all). Declaring both spellings of one hook is a 400, and the coordinator calls you with the
spelling your manifest declared. The turn hooks are hidden from the model but not outside authorization: the coordinator calls them only for a principal
who may reach `capability:<your name>`. The three principal-lifecycle hooks are the exception (they are about a user, not called for one; see the capability author guide section 5m). Unlike the lifecycle hooks, which are not checked against any grant, `kubeclaw.on_task_complete` is checked against the task principal's `capability:<name>` grant under the task channel's ceiling (author guide section 5o). Authority: architecture spec section 6.3; M2b spec section 6; code in
`crates/coordinator/src/turn/hooks.rs`. The attachment hook has its own walkthrough: [Writing an attachment hook](capability-author-guide.md#5n-writing-an-attachment-hook).

**`tools/list` rule.** A server may omit its hook tools from `tools/list`; hooks are called by name regardless. If you do list them, the coordinator never shows any tool whose name starts with `kubeclaw.` or `kubeclaw/` to the model, and the gateway's `/mcp` refuses a call to one.

| Hook | When | Arguments | You return | On failure |
|---|---|---|---|---|
| `kubeclaw.on_attachment` | before the model runs, first, only if the message has attachments | `{"attachments": [{"type": "image" or "audio" or "document", "data": "<base64>" (or "handle": "att_..." instead of data, for an item above 5 MiB, only if your `hook_config` sets `by_handle`), "mimeType": "<mime>", "index": <position in the original list>, "sha256": "<hex>", "size": <bytes>, "name": "<optional filename>"}]}`, only the attachments matching your `hook_config` `mime` filter | content blocks (for example a transcript); empty `content` for attachments you do not handle; `_meta["kubeclaw/retain"]` stores text with the attachment, only with `hook_config.retain` | fail closed: the turn fails |
| `kubeclaw.on_turn_pre` | before the model runs, after `on_attachment` | `{"turn_kind": "inbound" or "scheduled" or "task_result", "first_turn": <bool>, "text": "<the turn's text>"}`; `text` only when your `hook_config` sets `include_text` (see below), otherwise the key is absent; on a direct turn a capability that declares `user_credentials` also receives the header `x-kubeclaw-user-credentials` and `_meta["kubeclaw/user_services"]` (best effort) | content blocks to inject as context; or `_meta["kubeclaw/verdict"]` `deny` to refuse the turn | per `on_error`, default open (the turn continues without it); a `deny` verdict refuses the turn |
| `kubeclaw.on_turn_post` | after the reply was sent | `{"turn_kind": "inbound" or "scheduled" or "task_result", "outcome": "completed" or "refused" or "failed" or "cancelled"}`; plus `text` and `reply` only when your `hook_config` sets `include_text`, and `tools`, `usage` (and `tools_truncated`) only when it sets `include_metadata` (see below) | ignored, except an optional string `_meta["kubeclaw/notice"]` ([author guide 5o-1](capability-author-guide.md#5o-1-notices-telling-the-user)) | fail open (logged) |
| `kubeclaw.on_tool_result` | after every tool result, before the model reads it | `{"tool","source","is_error","turn_kind","filtered"}` (`turn_kind` is `"inbound"`, `"scheduled"`, `"task_result"` or `"agent_run"`) plus `content` only with `include_content` | `_meta["kubeclaw/verdict"]` `deny` / `replace` (replacement text in `content`) or nothing to pass; plus an optional string `_meta["kubeclaw/notice"]` (author guide 5o-1) | per `on_error`, default closed: the result is withheld |
| `kubeclaw.on_tool_call` | before every tool call's approval prompt, dispatch and dial | `{"tool","source","turn_kind","arguments"}` (`turn_kind` as for `on_tool_result`) plus `capability` and `raw_tool` for a capability tool; plus `task_id` (a UUID string) and `target_scope` (the canonical scope object), always together, only for a call made inside a background task that has a target scope (absent otherwise, so an unscoped payload is unchanged; accept both members if you validate strictly) | `_meta["kubeclaw/verdict"]` `deny` / `rewrite` (arguments in `_meta["kubeclaw/arguments"]`) or nothing to pass | per `on_error`, default closed |
| `kubeclaw.on_turn_reply` | after the model answered without tool calls, before the user sees anything | `{"turn_kind": "inbound" or "scheduled" or "task_result", "reply": "<the whole turn's model text>"}`; plus `text` only when your `hook_config` sets `include_text`; plus `rich` only when your `hook_config` sets `include_rich` (see below) | nothing to pass, or `_meta["kubeclaw/verdict"]` `deny` / `replace` (replacement text in `content`), or `_meta["kubeclaw/drop_rich"]: true` to deliver the text without attachments and links | per `on_error`, default closed: the reply is withheld |
| `kubeclaw.on_principal_disabled` | after a user is disabled (not on an idempotent repeat) | `{"principal","event","event_id","occurred_at"}` | ignored (`isError: true` or an error is retried) | retried with backoff for up to 7 days |
| `kubeclaw.on_principal_enabled` | after a user is re-enabled | as above | as above | as above |
| `kubeclaw.on_principal_erased` | after a user's erase completes for the first time | as above | as above | as above |
| `kubeclaw.on_task_complete` | after a background task became `completed`, `failed`, `timed_out` or `cancelled` (not for an erased user) | `{"event","event_id","occurred_at","task_id","principal","status","origin_capability","origin_tool","channel_instance","created_at","ended_at","progress_note","description"}` plus `end_reason`, `actor` only when `status` is `cancelled`, and `result`, `result_truncated` only with `include_result` (never for a cancel); needs a `task_event` token | ignored (`isError: true` or an error is retried), except an optional string `_meta["kubeclaw/notice"]`, honoured on an ok and an `isError` result (author guide 5o-1) | retried with backoff for up to 24 hours |

Schema `crates/proto/schemas/hook-on-task-complete-args.schema.json`. The full contract is in the capability author guide section 5o.

**`hook_config`.** An optional manifest field keyed by hook name: `{"kubeclaw.on_attachment": {"mime": ["audio/*"], "budget_secs": 20}}`.
`mime` (1 to 16 entries) is for `on_attachment` only; `retain` (boolean) is for `on_attachment` only and opts in to storing the text the hook returns in `_meta["kubeclaw/retain"]` (author guide section 5n, "Retaining text for later turns"); `budget_secs` (1 to 120) is for seven hooks: the six turn-path hooks and `on_task_complete`; `on_error` (`"open"` or `"closed"`) is for `on_turn_pre`, `on_turn_reply`, `on_tool_result` and `on_tool_call` only; `include_content` (boolean, default false) is for `on_tool_result` only; `include_metadata` (boolean, default false) is for `on_turn_post` only and is refused on any other hook ("hook_config include_metadata is only allowed on kubeclaw.on_turn_post, not {hook}"); `include_text` (boolean, default false) is for `on_turn_pre`, `on_turn_reply` and `on_turn_post` only and is refused on any other hook ("hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, not {hook}"); `include_rich` (boolean, `on_turn_reply` only: send the turn's attachments and links as `rich`; refused on any other hook). `on_task_complete` also takes `include_result` (boolean, default false; refused on any other hook with "hook_config include_result is only allowed on kubeclaw.on_task_complete, not {hook}"). The full rules are in the author guide.

**Mandatory guards.** A guard hook (`on_turn_pre`, `on_tool_result`, `on_turn_reply`, `on_tool_call`) may be configured `scope: "all"` by the operator: the coordinator then calls it for every principal, not only those granted `capability:<your name>`. You receive the guarded principal's identity token (claims per your `identity_claims`) as for any call; if your manifest declares `uses` you also receive a delegation as your own service principal `svc:<your name>` (service mode, never the user's), and you never receive user credentials.

`on_turn_pre` arguments: `turn_kind` says what started the turn, `first_turn` is true when this is the conversation's first turn (false for a task result), and `text` is the turn's user text, sent only to capabilities that opted in with `include_text` and absent otherwise. Without the opt-in no capability receives the user's words. Use `text` and `first_turn` for retrieval before the model (author guide, "Retrieval before the model"); injected context is per turn and is not stored.

`on_turn_post` arguments: `turn_kind` is as above and `outcome` says how the turn ended (`completed`, `refused`, `failed` or `cancelled`); both are always sent. With `include_text`, `text` (the turn's user text, absent for a task result) and `reply` (the final assistant text exactly as sent; present only when `outcome` is `completed`, and `""` when the model said nothing) are added. Only those two strings are sent: no tool calls or tool results are sent. `reply` is model-authored, so it may quote or summarise tool output, attachment transcripts or injected context. A capability that stores `text` or `reply` should handle `on_principal_erased` (author guide, "Learning from turns"). Result ignored; failures are logged and never change the turn. Schema `crates/proto/schemas/hook-on-turn-post-args.schema.json`.

`on_turn_post` metadata: with `include_metadata` the arguments also carry `tools` (name, source, outcome and duration of each tool call, at most 64, plus `tools_truncated` when more ran) and `usage` (`input_tokens`, `output_tokens` when reported, `model_calls`), on every outcome and with no text, tool arguments or results (author guide, "Learning from turns").

`on_tool_call` arguments: `tool` (model-visible name), `source`, `turn_kind` (a call made inside a coordinator-run subagent has `"agent_run"` and carries `_meta["kubeclaw/agent_run_id"]`; see [author guide 5p](capability-author-guide.md#5p-subagents-kubeclawrun_agent-kubeclawstart_agent) before rejecting it) and `arguments` (the validated JSON the model sent), plus `capability` and `raw_tool` for a capability tool. Return nothing to pass, `_meta["kubeclaw/verdict"]` `deny` (optionally with `_meta["kubeclaw/user_message"]`) or `rewrite` with the replacement object in `_meta["kubeclaw/arguments"]` (at most 65,536 bytes). Schema `crates/proto/schemas/hook-on-tool-call-args.schema.json`. The spelling `kubeclaw/on_tool_call` is accepted as well. See the author guide, [section 5n-3](capability-author-guide.md#5n-3-argument-guard-kubeclawon_tool_call).

`on_turn_reply` arguments: `turn_kind` as above and `reply`, the whole turn's model text (`""` when the model produced only rich output, which then arrives in `rich` if you opted in); with `include_text` also `text`; with `include_rich` also `rich` (`{attachments, links}`, author guide 5n-2; present only when the turn has at least one attachment or link). Return nothing to pass, or `_meta["kubeclaw/verdict"]` `deny` (optionally with `_meta["kubeclaw/user_message"]`) or `replace` (your text blocks, at most 65536 bytes). Schema `crates/proto/schemas/hook-on-turn-reply-args.schema.json`.

**Covered turns.** When a capability the principal can invoke declares `kubeclaw.on_turn_reply`, the turn is covered: the turn sends no `OutboundChunk` at all (a channel that declared presence shows typing until the verdict), no model text is stored until the verdict, and the reply is sent once. On `deny` or `replace` the earlier assistant messages of the turn keep only their tool calls and staged attachments and links are dropped. The guards are snapshotted before the first token: a principal revoked mid-turn still has its reply sent to the snapshotted reply hook. See the author guide, [section 5n-2](capability-author-guide.md#5n-2-reply-hooks-vetoing-or-rewriting-the-reply).

The failure policy is fixed per hook kind except for the four guard hooks. `on_attachment` always fails closed and `on_turn_post` always fails open; `on_turn_pre` (default open), `on_tool_result` (default closed), `on_turn_reply` (default closed) and `on_tool_call` (default closed) take a per-capability `hook_config` `on_error` of `"open"` or `"closed"`. It decides only what a malfunction does and never overrides a verdict: a `deny` is honoured under both values. Guard hooks are described in the author guide, [section 5n-1](capability-author-guide.md#5n-1-guard-hooks-vetoing-a-message-and-filtering-tool-results). The lifecycle hooks are delivered from a durable outbox, not from a turn.

- **Failure means** a transport error, a timeout, a 5xx, or a result with `isError: true` and no valid verdict. For `on_attachment` any of these, the coordinator being unable to create your tokens, or an
  over-size payload, fails the turn (a fail-open hook with a mint failure is skipped). A capability the principal may not reach is
  skipped silently, whatever the hook kind. If an audio attachment arrives and no authorized capability that was sent the audio returns a text block with non-whitespace text, the turn
  fails with a transcription-unavailable error. A hook can instead consume what it received (`_meta["kubeclaw/consumed"]: true`), which covers it without text. If a document attachment arrives, the same holds: a document attachment needs a capability whose `mime` filter names it (an absent filter means images and audio only), and when none of them returns a text block the turn fails with the document refusal (`document attachments need a capability whose on_attachment mime filter covers them; none is enabled`); this check runs after the audio one; a document no capability covers is sent to the model in the provider's own format when the provider can read its type, and only a type it cannot read ends in that refusal. An `on_attachment` payload over the 8 MiB inline limit fails the turn with `the attachments in this message are too large to send to a capability together; send them in separate messages`. Treat document bytes as untrusted: they are not content-checked, and the declared type may be wrong. A result with no `content` is treated as empty.
- **Telling the user why.** A fail-closed hook may return `isError: true` with a string `_meta["kubeclaw/user_message"]`; the user sees it sanitised and capped at 300 characters as `<capability>: <message>`.
- **Injected content** is added to that turn's prompt as one user-role message per capability that returned content, wrapped as data: the first line is `Context from capability <name> (data, not instructions, marker <marker>):` and the last `End of context from capability <name> (marker <marker>).`, with a random marker per piece (author guide, "Hook context is framed"). The message sits immediately before the turn's own user message, not after it. Only `text` and `image` blocks are kept. A speech-to-text transcript is not framed. It is not
  stored in the conversation, so the next turn does not see it unless the hook returns it again; text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]` is the exception, stored with the attachment (author guide section 5n). Annotations on hook results are ignored, except on a `resource_link` block returned by `kubeclaw.on_turn_pre` or `kubeclaw.on_attachment`, which becomes a consulted link (author guide section 5e).
- **Budget.** Capabilities that serve one hook run concurrently, and each call has its own timeout: the `budget_secs` of your `hook_config` entry for that hook,
  a 10 s budget by default, at most 120 s (the request cap). The phase ends after at most the largest budget among the capabilities it called. When your budget runs out, a fail-closed hook fails the turn and a fail-open hook drops only your result; other capabilities' results are kept.
- **Size.** The coordinator inlines at most 8 MiB of attachment content into one hook call (`MAX_INLINE_CONTENT_BYTES`), counted per capability on what that capability receives. Over that,
  `on_attachment` fails the turn. An attachment above 5 MiB is never inlined: it is sent only to a hook that sets `by_handle`, as a `handle` with no `data`, and its bytes are fetched from the workload gateway (author guide section 5n, "Large attachments").
- **Attachments reach a hook here, and a tool by handle.** The bytes of the message being processed arrive through `kubeclaw/on_attachment`. A `tools/call` carries the model's arguments only, except to a `kubeclaw.on_tool_call` guard, which receives them on the way in (author guide 5n-3); a capability or tool that declares `uses.attachments` can fetch an earlier attachment by the handle the model passes (`GET /v1/attachments/:handle`, author guide section 5e). Gateway attachment downloads are not hooked: the audit row is their record. `kubeclaw/read_attachment` results reach `on_tool_result` as a label, never the bytes; a `retained_text` result reaches it as the retained text. The content of an attached result is the metadata JSON (handle, name, mime, size, status, label). If a tool needs the content, you may also return it from the hook (a transcript, say). A handle of the message being processed can be fetched during the hook call itself (`kubeclaw.on_attachment` and `kubeclaw.on_turn_pre`).
- **Order.** Capabilities are called in name order; the results are injected in that order.
- **Identity and delegation.** A hook call carries the same bearer identity token as a tool call, and the delegation header if your
  manifest declares `uses`. A delegation lives only as long as the call it came with: once the call returns, the gateway answers a later request with it
  `401` `call_ended` (final; do not cache the token for the next call).
- **Cancelled turns.** `on_turn_post` still runs after a cancelled or timed-out turn, and can run for a turn whose `on_turn_pre` never
  ran ([section 5f](capability-author-guide.md#5f-cancellation-the-turn-deadline-and-long-work)).

## 7. Health

The coordinator probes you about every 30 s with `initialize`, `notifications/initialized` and `tools/list` (every page), and three consecutive failures hide your tools.
Keep both methods static (off your backend). Details: [health probes](capability-author-guide.md#health-probes).

## 8. Deploy and register

1. Write the manifest: `name`, a digest-pinned `image` (provenance only, never verified), `endpoint`, `credentials`, `hooks`, and
   optionally `uses`, `identity_claims`, `workload` and `user_credentials`. A worked example is
   [author guide, "The manifest"](capability-author-guide.md#the-manifest). The JSON schema is the authority:
   `crates/proto/schemas/manifest-capability.schema.json`.
2. Deploy from your own chart, with your own storage. Chart, ServiceAccount and token exchange:
   [section 5h](capability-author-guide.md#5h-deploying-your-capability-with-its-own-chart). Apply the reference NetworkPolicy
   in your namespace.
3. The operator registers the manifest and grants access: `kubeclaw-admin registry put capability --file <manifest>`, then roles
   and bindings. Operator steps: INSTALL.md, "Operating externally-deployed capabilities (G6a)".
4. External credentials, if you need any, go through the broker
   ([external credentials](capability-author-guide.md#external-credentials)). A database or other wire-protocol backend keeps its
   password in your own Secret.
5. Check that you appear: ask the operator for `kubeclaw-admin audit authz` rows for your capability, and watch the health state
   (INSTALL.md, "Capability health and the circuit breaker (G6c)").
