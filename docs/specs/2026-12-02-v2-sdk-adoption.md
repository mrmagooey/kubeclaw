# SDK adoption by the reference capabilities (remediation R3b-1)

Status: approved (auto-develop remediation R3b-1 after the goal review; decision log r1, revision r2 and approval amendments N1-N5 merged
below). Closes goal-review finding G2 (medium) of the 2026-11-29 architectural-review programme (integration branch
`programme/arch-review`) and rewords accepted risk 430. Branch `feat/sdk-adoption`. Builds on `docs/specs/2026-12-01-v2-extension-sdk.md`
(its erratum E5 is superseded here) and the style of `docs/specs/2026-12-02-v2-structure.md`. Release tooling and the chart are R3b-2, a
separate cycle.

## Request and goal

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios", then, after scenario 6: "Once finished, task fable reviewers to re review the implementations vs their stated goals".
Goal item: "extension ecosystem (release tags, SDK)". Constraints: no outward action; merge only into the local `programme/arch-review`;
follow existing patterns; YAGNI; conformance and e2e behaviour preserved unless a change is a named security fix.

**G2 (medium).** The SDK's typed `hooks` module and its strict verifiers have no consumer. `capability-echo` and `capability-summarise` call
`KeyClient::verify_any_purpose_with_refresh` (whose own README says "unsafe for tool calls") and echo hand-rolls the purpose fence;
`capability-external` and `capability-auth-proxy` hand-roll key fetch and refresh; no guide shows a hook handler written with the SDK types.
**Risk 430** says it plainly: "No ported vehicle consumes them", so a mismatch between a hook schema and the SDK types is caught only by
schema tests. The cycle makes the reference capabilities real consumers, and adds one compiled example that the guide quotes.

## Facts verified in the tree on this branch

- **SDK** (`crates/capability-sdk/src`). `VerifyingKeyRing`: `verify_identity` (any purpose), `verify_call` (no purpose),
  `verify_probe`, `verify_lifecycle`, `verify_task_event`, `verify_purpose`. `KeyClient` (`fetch.rs`, feature `fetch`): `new` (empty ring,
  `:61`), `from_ring`, `with_min_refresh_interval`, `with_fetch_timeout` (`:92`), `fetch` (one `GET /keys`, 10 s timeout, 1 MiB cap, empty
  set is an error), `connect` (`:143`, blocks with 500 ms to 30 s backoff until keys), `verify_with_refresh` (STRICT = `verify_call`),
  `verify_purpose_with_refresh`, `verify_any_purpose_with_refresh` (`:196`), `ring()`. A refresh happens only on `VerifyError::UnknownKid`,
  single-flight, 5 s minimum interval. Hook types (`hooks.rs`): `LifecycleArgs` (`:442`), `OnToolCallArgs` (`:361`), `OnTaskCompleteArgs`
  (`:404`), `OnAttachmentArgs`, `OnTurnPreArgs`, `OnTurnPostArgs`, `OnToolResultArgs`, `OnTurnReplyArgs`; results `HookResult` (`:526`),
  `HookMeta` (`:478`: `user_message`, `verdict`, `consumed`, `retain`, `notice`, `arguments`), `Content` (`:456`: `kind`, `text` only),
  constructors `Content::text`, `HookResult::text`, `veto`, `not_handled`; every struct `#[non_exhaustive]`.
- **Contract gap.** `crates/proto/schemas/hook-result.schema.json` documents `kubeclaw/user_message`, `verdict`, `consumed`, `retain`,
  `notice`, `arguments` but not `kubeclaw/drop_rich` (documented only in the author guide, `:2062`) and its content item has no `uri` or `title`
  although `resource_link` is a content kind a hook returns (`tool-result.schema.json:15,37` requires `uri` for `resource_link`). The hook
  result schema is deliberately open (no `additionalProperties: false`).
- **Conformance.** C11 requires a PROBE token to be accepted at `initialize` and `tools/list`; C15 requires a probe token refused on
  `tools/call` (a refusal at `initialize` is a FAIL); C16/C18 tolerate or accept lifecycle/task_event tokens at `initialize`; echo is the
  oracle and must pass every check.
- **Echo** (`reference/capability-echo/src/main.rs`, 3577 lines). `mcp_handler` (`:1319`) verifies any-purpose at the top for every method
  (`:1334`), then `purpose_fence(tool, purpose)` (`:83`, refusal texts at `:88-97`) on `tools/call` only (`:1371-1373`); `mcp_delete`
  (`:1497`) verifies any-purpose; hooks are raw `serde_json::Value` (`record_lifecycle :135`, `record_task_complete :102`,
  `on_tool_call_result :320`, `on_attachment_result :469`, `on_turn_pre_result :951`, `on_turn_reply_result :366`,
  `on_tool_result_result :392`, `rich_verdict :356`); results are `json!` literals. Raw reflection is the oracle: `on_turn_pre args: <json>`
  and `last on_turn_post args` (`:951-980`) are parsed by e2e tests. The `_meta` keys echo emits: `kubeclaw/drop_rich` (`:360`, a hook
  result), `kubeclaw/task` (`slow_task_result :983`) and `kubeclaw/truncated` (`echo_meta`, `:918`) (ordinary tool results), plus a
  `resource_link` block in `on_turn_pre` (`:972`, a hook result) and in the ordinary `rich` tool (`rich_result :1009`). The fence unit
  tests are `:2900-3044` and the C17 tests of hook arguments pass PARTIAL objects.
- **Summarise** (`reference/capability-summarise/src/main.rs`, 721 lines): `mcp_handler` (`:213`) verifies any-purpose (`:223`) and has NO
  purpose fence (a probe or lifecycle token can call `summarise`); `dispatch` (`:234`); only ordinary tools; no hooks.
- **External** (`reference/capability-external/src/main.rs`, 1200 lines): hand-rolled `RwLock<VerifyingKeyRing>` (`:91`), `fetch_keys`
  (`:123`, no timeout beyond the client's, no body cap, an empty set is accepted), `verify_with_refresh` (`:134`, refetch on ANY failure, no
  rate limit), `main` loops 1 s until a fetch works (`:517-526`), `mcp` (`:451`) verifies BEFORE parsing the body and answers HTTP 401 on
  rejection; NO purpose fence. Its tests build `App` from a ring (`app_with :584`, `app_for :925`) and assert one `/keys` fetch (`:707`).
- **Auth-proxy** (`reference/capability-auth-proxy/src/proxy.rs`, 874 lines): `RwLock<Option<VerifyingKeyRing>>` (`:67`) plus
  `last_refresh`, `fetch_keys` (`:93`, 5 s timeout), `verify_with_refresh` (`:107`, refetch on any failure at most every 10 s),
  `load_keys_until_ready` (`:134`, 1 s doubling to 10 s), `keys_loaded` (`:89`; `/healthz` 503 and 401 "identity keys not loaded yet"),
  `fenced_purpose_call` (`:167`, the JSON-RPC body fence: batch, unparseable, exact names), `mcp` (`:202`). It needs `claims.purpose`
  because it fences by body. `e2e/tests/docs_capability_auth_proxy.rs:77` reads `proxy.rs` text for the env names and defaults.
- **Docs pins.** `e2e/tests/docs_ecosystem.rs` pins guide sentences (`:176-195`: server guide "**Use the SDK.**", the author guide's
  `verify_lifecycle` sentence and `LifecycleArgs`) and the 429-433 risks (`:248`). `docs/specs/2026-12-01-v2-extension-sdk.md` E5 (`:556-561`)
  says echo and summarise "keep their previous behaviour by calling `verify_any_purpose_with_refresh`; external and auth-proxy have their own
  verifier and are unchanged". Highest accepted risk today is 449 (`docs/PROJECT-STATE.md:2546`), pinned in `docs_governance.rs:18`,
  `docs_runtime_safety.rs:98` and the `install_render.rs:1511-1514` guard ("no risk 450").

## Scope

In: the per-request verifier choice (fail-closed) in echo, summarise and external; echo's typed lifecycle and `on_tool_call` consumers and
typed result builders; the SDK additions the contract needs (`KeyClient::load`, `HookMeta.drop_rich`, `Content` `uri`/`title`,
`Content::resource_link`) and the hook-result schema edit that comes first; the auth-proxy and external ports to `KeyClient`; one compiled
example with an integration test; docs, tests, one reworded and one new risk.
Out: release tooling and the chart (R3b-2); typed results for ordinary (non-hook) tool results; typed parsing of `on_turn_pre`,
`on_turn_post`, `on_tool_result`, `on_turn_reply`, `on_task_complete`, `on_attachment` arguments in echo; the channel SDK; multi-LLM (scenario 7);
any change to the coordinator, broker, store, proto messages, migrations or operator environment variables.

## Decision table (effective set; A1-A8, the r2 rows A1'-A8' and N1-N5 of the log collapse into S ids)

| # | Question | Chosen | Why |
|---|---|---|---|
| S1 | Contract first | Edit `hook-result.schema.json` before any Rust: `_meta."kubeclaw/drop_rich"` (boolean; honoured on `on_turn_reply` only, drops rich content from the channel render) and the content-item members `uri` and `title` (strings), with `uri` required when `type` is `resource_link` by an `allOf`/`if`/`then` mirroring `tool-result.schema.json:37`. The schema stays OPEN (no `additionalProperties`): the edit documents the contract | The SDK must express what the contract documents; schema first, types second |
| S2 | SDK additions (additive, `#[non_exhaustive]`-safe, SDK 0.1.0 unreleased) | `HookMeta.drop_rich: Option<bool>` serialised as `kubeclaw/drop_rich` (skip when `None`); `Content` is a struct (`kind`, `text`): add `uri: Option<String>` and `title: Option<String>` (skip when `None`) and `Content::resource_link(uri, title)`; `KeyClient::load(self) -> Self` (runs the connect retry loop on an already configured instance; `connect` becomes `Self::new(http, url).load().await`); fix the `with_fetch_timeout` doc ("a per-request timeout overrides the reqwest client's"; drop "on top of any timeout of the `Client`"); fix the `verify_any_purpose_with_refresh` doc ("the reference capabilities do" becomes: only a handler that must read `claims.purpose` to fence by something it cannot know at verify time, such as a body-fencing proxy) | The minimum the vehicles and the example need; no other SDK change |
| S3 | Verifier selection is FAIL-CLOSED | In echo, summarise and external one small per-vehicle `fn verifier_for(body: &Value, ..) -> Choice` with `Choice = AnyPurpose / Strict / Purpose(Lifecycle) / Purpose(TaskEvent)`. `AnyPurpose` only when the body is a JSON OBJECT whose `method` is exactly `initialize`, exactly `tools/list`, or starts with `notifications/`, and for HTTP DELETE (echo only: summarise and external have no DELETE route). Everything else is `Strict`: a batch (array) body, an absent, non-string or unknown `method` (`ping`, `resources/list` included), and `tools/call` with an absent or non-string `params.name`. For `tools/call` the tool name is canonicalised ONCE (`kubeclaw.x` is `kubeclaw/x`) into `canonical_name`, used for the choice (the three lifecycle hooks: `Purpose(Lifecycle)`; `on_task_complete`: `Purpose(TaskEvent)`; every other hook and tool: `Strict`) and passed to dispatch, which never re-derives it from raw params. The order everywhere is bearer, parse body, choose, verify, dispatch. A batch body is still never dispatched (today's "unknown method" outcome). Refusal text is the SDK `VerifyError` `Display` (no hand mapping) after each vehicle's existing prefix | One verify per request through the SDK's own fences; C11/C15/C16/C18 preserved; fail-closed on anything unrecognised |
| S4 | Echo's typed consumers | The three lifecycle hooks (`LifecycleArgs`) and `on_tool_call` (`OnToolCallArgs`), each parsed ONCE into `(typed, raw: &Value)` at the top of its handler; the raw-only triggers (guard haystack, sleep) read from that same raw value there. A typed enum that deserialises as `Unknown` is refused with `error_result`, as an unknown event is refused today. Stays RAW: `on_task_complete` (logs `payload_keys`, optional fields e2e reads through `task_complete_events`), `on_attachment` (sleep trigger and by-handle path, no typed gain), `on_turn_pre`, `on_turn_post`, `on_tool_result`, `on_turn_reply` (echo reflects exactly what the coordinator sent; a typed re-serialise would drop unknown fields) - said in a code comment and the guide. Results of the hook handlers use `HookResult`/`HookMeta`/`Content` wherever the contract expresses them, the raw hooks' results included (`on_turn_pre`, `on_turn_reply`, `on_tool_result`, `on_tool_call`, `on_attachment` result builders); ordinary tool results (`echo`, `rich`, `slow_task`, `echo_meta` with `kubeclaw/task` and `kubeclaw/truncated`) stay `json!` | Real consumers of the typed argument and result API without touching the oracle's reflected output |
| S5 | Typed strictness | A typed parse is stricter than today (`OnToolCallArgs` needs `source` and `turn_kind`; `LifecycleArgs` needs all four members). Real coordinator payloads and the C17 sample payloads (verified complete) pass; echo's unit tests that pass partial objects move to complete payloads | Honest consumers of the schema |
| S6 | `capability-external` | `KeyClient` (feature `fetch`): `KeyClient::connect` at startup (replaces the 1 s loop), the S3 order (bearer, parse, choose, verify, dispatch; external currently verifies before parsing, so malformed JSON now yields its existing error only after a strict verify; with no token it is 401), HTTP 401 on rejection kept. External serves no hooks, so every `tools/call` is `Strict` and `initialize`, `tools/list`, `notifications/*` are `AnyPurpose`. Tests rebuilt around `KeyClient::from_ring` and wiremock fetch counts | Removes a verifier with no rate limit, no cap and an accepted empty set; adds the missing fence |
| S7 | `capability-auth-proxy` | A spawned task runs `KeyClient::new(http, url).with_fetch_timeout(5 s).load().await` (its own capped backoff) and stores the result in a `tokio::sync::OnceCell<Arc<KeyClient>>` in `ProxyState`; "loaded" = the cell is set (`/healthz` 503 "keys not loaded" and the 401 "identity keys not loaded yet" unchanged). The proxy KEEPS `verify_any_purpose_with_refresh` and its body fence `fenced_purpose_call` unchanged (batch: any element refused; unparseable fails closed; exact names): it needs `claims.purpose` to fence by JSON-RPC body, which is the one legitimate any-purpose consumer. `fetch_keys`, `last_refresh`, `MIN_REFRESH_INTERVAL` and the hand-rolled verify are removed; env names and defaults in `proxy.rs` are unchanged (a docs test reads them) | Same machinery as every other vehicle; the body fence is why any-purpose is correct here |
| S8 | Compiled example | `crates/capability-sdk/examples/minimal_capability.rs` (axum 0.7 and tokio, existing dev-dependencies only): `bearer_token`, the S3 choice, one ordinary tool, one hook parsed with `OnTurnPreArgs` and answered with `HookResult`. `[[example]] name = "minimal_capability"` with `required-features = ["fetch"]` in the SDK `Cargo.toml`. It exposes its router through a `pub fn router(keys: Arc<KeyClient>, audience: &str) -> Router` so the integration test boots it in process: `crates/capability-sdk/tests/minimal_capability_example.rs`, gated `#![cfg(all(feature = "fetch", feature = "mint"))]`, includes the example through `#[path = "../examples/minimal_capability.rs"] #[allow(dead_code)] mod example;` (not `include!`), serves on `127.0.0.1:0` with `KeyClient::from_ring`, and checks: a probe token accepted at `initialize`, refused at `tools/call`; a no-purpose token accepted at `tools/call`; the typed hook answers. `scripts/check-packaging.sh` and `cargo package --list` stay green with the example included or excluded consistently | A worked, compiled, tested example is what "genuinely easier" needs |
| S9 | Docs | Author guide 5b: the per-request choice (fail-closed), the Rotation bullet (refresh on an unknown kid only, rate-limited, "always rotate under a new kid"), `verify_any_purpose_with_refresh` named as for body-fencing proxies only (the auth-proxy), the "what the reference capabilities use" wording replaced, a short "Worked example" section quoting the example's key lines and naming the file (a docs test pins that the quoted lines exist in the example); the hook-result table gains `kubeclaw/drop_rich` if absent (`:2062` already lists it: check); data/extension spec erratum superseding E5; `docs/PROJECT-STATE.md` risk 430 reworded, NEW risk 450 (below), status row and "Current numbers" bullet; `CHANGELOG.md` `[0.1.0]` entry; `docs_ecosystem` pins; the highest-risk pins move 449 to 450 | Accuracy |
| S10 | Risk 450 text | "external and auth-proxy refresh keys only on an unknown kid, rate-limited; a key re-issued under an EXISTING kid is not picked up until restart - mitigated only by operator convention (rotate under a new kid), not by code." `KeyRing::rotate` is unchanged (it only adds keys, so the kid-per-rotation rule already holds on the broker side) | Honest: the mitigation is a convention |
| S11 | Tests | Three levels (section 6); the full e2e gate runs unchanged at the end | Echo is the conformance oracle |

## 1. Verifier selection (S3), per vehicle

The choice reads only the parsed body, never the token. Pseudocode shared by echo, summarise and external (each carries its own copy: three
vehicles, one screen of code, no new SDK API; a shared helper is out of scope):

```rust
enum Choice { AnyPurpose, Strict, Purpose(Purpose) }
fn verifier_for(body: &Value) -> (Choice, Option<String> /* canonical tool name on tools/call */) {
    let Some(method) = body.as_object().and_then(|o| o.get("method")).and_then(Value::as_str) else { return (Strict, None) };
    match method {
        "initialize" | "tools/list" => (AnyPurpose, None),
        m if m.starts_with("notifications/") => (AnyPurpose, None),
        "tools/call" => match body["params"]["name"].as_str() {
            Some(n) => { let c = canonical_name(n); (choice_for_tool(&c), Some(c)) }
            None => (Strict, None),
        },
        _ => (Strict, None),
    }
}
```

`choice_for_tool`: the three lifecycle hooks give `Purpose(Lifecycle)`, `kubeclaw/on_task_complete` gives `Purpose(TaskEvent)`, anything else
`Strict`. Summarise and external have no hooks, so their `choice_for_tool` is `Strict` and they need no tool-name canonicalisation for the
choice; they still canonicalise once for dispatch (`kubeclaw.x`/`kubeclaw/x` spellings of an unknown tool both reach "unknown tool" only
after a Strict verify). Echo's DELETE handler (`mcp_delete :1497`) calls `verify_any_purpose_with_refresh` directly (no body).

Consequences, each a deliberate behaviour change: a probe, lifecycle or task_event token cannot call `summarise`, `summarise_via_echo` or
any external tool (security fix; C15 already forced echo); `ping`, `resources/list` and every other method not listed are now `Strict`
(a probe token that pinged would now be refused); external verifies after parsing and refuses a non-purposed-token mismatch with 401 as before.
Echo's `purpose_fence` and its refusal strings are deleted; the refusal is the `VerifyError` `Display` (for a wrong purpose: the SDK's text),
so echo's fence unit tests (`:2900-3044`) are rewritten as a verifier-choice matrix.

## 2. Contract and SDK (S1, S2)

Hook-result schema edit (first commit of the cycle): `_meta."kubeclaw/drop_rich": {"type": "boolean", "description": "..."}`; content item
`properties.uri` and `properties.title` (strings) and a second `allOf` entry `if type = resource_link then required [uri]`. New proto tests in
`crates/proto/tests/schemas.rs`: `drop_rich` (description needle in the schema text, boolean accepted, a string refused), `resource_link`
(a `uri`-less item refused, `uri`/`title` strings accepted, a non-string `uri` refused, a `text` item unchanged).

SDK: the fields and constructor of S2 with `#[serde(default, skip_serializing_if = "Option::is_none")]`; `crates/capability-sdk/tests/hooks.rs`
extends `hook_result` (a maximal sample with `kubeclaw/drop_rich` and a `resource_link` item round-trips and validates) and
`result_helpers_build_schema_valid_results_from_outside_the_crate` (builds both through the public API); `tests/key_client.rs` gains a `load`
test (a broker down for the first N fetches, `load` returns after the key set arrives; `connect` still works), and a doc test of `load` is
`no_run`. Unknown `Content` members are not retained (the type documents the members the contract names).

## 3. Echo

- **Handler order** (`mcp_handler :1319`): bearer, `verifier_for(&req)`, verify, then the existing flow with `canonical_name` computed once
  (today `canonical_name(tool)` runs at `:1366` and again inside `handle_tools_call_for :886`; the second derivation is removed by passing the
  canonical name). The initialize/tools/list/notification flow, the session table and the `session_initialized` check are unchanged.
- **Typed hooks.** `record_lifecycle (:135)` takes `LifecycleArgs` (event `Disabled`/`Enabled`/`Erased`, anything else refused as today);
  `on_tool_call_result (:320)` takes `(&OnToolCallArgs, &Value)`: the typed value is parsed once, the raw `arguments` value feeds the guard
  haystack (`guard_haystack :256`) and `rewrite_strings`/`tag_strings`/`ask_rewrite_strings` exactly as now; `guard_sleep (:344)` is called
  from the same parsed site. A parse failure returns `error_result` with the text echo returns for a missing field today (lifecycle: "lifecycle
  call needs string principal, event and event_id"; `on_tool_call`: a new fixed text naming the missing member).
- **Typed results.** A private `fn hook_json(r: HookResult) -> Value` is the only place echo serialises a `HookResult`. Builders replace the `json!`
  literals in `on_tool_call_result`, `on_tool_result_result`, `on_turn_reply_result`/`rich_verdict` (the `drop_rich` meta), the `on_turn_pre`
  `resource_link` block (`Content::resource_link`), `on_attachment_result` (the `consumed`, `retain` and `user_message` metas) and
  `with_notice`. Byte-for-byte the JSON the e2e tests parse today is the acceptance criterion: each converted site keeps (or gains) a unit
  test comparing `hook_json(..)` with the old literal.
- **Left raw, said so.** One comment block above `on_turn_pre_result` states why `on_turn_pre`, `on_turn_post`, `on_tool_result`,
  `on_turn_reply` and `on_task_complete`/`on_attachment` arguments stay `Value`: echo is the reflection oracle (`on_turn_pre args: <json>`,
  `last on_turn_post args`), and typed re-serialisation would drop fields a newer coordinator adds.
- **Key comment** at `AppState.keys` (`:563`) is corrected: the cache is refreshed on an unknown `kid` only, rate-limited.

## 4. Summarise, external, auth-proxy

Summarise: `mcp_handler (:213)` calls `verifier_for` after parsing (it already has `req`), dispatches by the canonical name from the choice;
`dispatch (:234)` takes the name instead of reading `params`. Tests add the matrix (section 6).

External: `App.keys` becomes `KeyClient`; `fetch_keys`, `verify_with_refresh`, the `RwLock` and the 1 s loop are removed; `mcp (:451)` becomes
bearer (401 "missing Authorization: Bearer identity token"), parse (axum's `Json` extractor rejects malformed JSON before the handler, so the
"no token and malformed JSON" case is decided by extractor order: the plan's T6 pins the observed order by a test, switching the extractor to
`Bytes` plus `serde_json::from_slice` if the extractor order would put the parse error ahead of the 401), choose, verify (401 "identity token
rejected" and the existing `tracing::warn!`), dispatch. The `Cargo.toml` gets `features = ["fetch"]` on the SDK dependency; `reqwest` stays.
Behaviour changes: refresh only on an unknown `kid` (rate-limited, body capped, an empty set refused); a probe/lifecycle/task_event token can
no longer call tools.

Auth-proxy: the OnceCell design of S7. `ProxyState::new` keeps its signature; `keys_loaded` becomes `self.keys.get().is_some()`;
`load_keys_until_ready` becomes a thin `tokio::spawn`-able wrapper around `KeyClient::load` that sets the cell (name kept so
`serve()` and the integration tests stay unchanged); `verify_with_refresh` calls `client.verify_any_purpose_with_refresh` and returns
`claims.purpose`. The `Cargo.toml` SDK dependency gains `features = ["fetch"]`. Behaviour change: refresh only on an unknown kid, rate-limited
by the SDK (5 s) instead of "any failure, at most every 10 s".

## 5. Docs and status

- `docs/capability-author-guide.md` 5b (`:415-432`): rewritten as in S9, including "always rotate under a new kid" in the Rotation text and a
  "Worked example" subsection naming `crates/capability-sdk/examples/minimal_capability.rs` and quoting its verifier-choice and hook lines;
  the sentence at `:427-428` ("`reference/capability-echo/src/main.rs` and `reference/capability-summarise/src/main.rs` use it; `capability-external`
  and `capability-auth-proxy` use the core without `fetch`") is replaced (all four use `fetch` now); the C15/C16 sketch (`:1763-1780`) is kept
  and prefaced by "the SDK does this for you: see the example". The server guide line 49 stays in substance.
- `crates/capability-sdk/README.md` (`:28-45`): the `verify_any_purpose_with_refresh` sentence follows the corrected doc comment; a pointer to the
  example and to `HookMeta::drop_rich` / `Content::resource_link`.
- `docs/specs/2026-12-01-v2-extension-sdk.md`: an erratum paragraph beside E5 ("superseded by `docs/specs/2026-12-02-v2-sdk-adoption.md`: echo and
  summarise choose a verifier per request; external and auth-proxy use `KeyClient`"). The original E5 text is not edited (history).
- `docs/PROJECT-STATE.md`: risk **430** reworded ("The hook types are validated against the proto schemas by round trip, and consumed by
  `capability-echo` (lifecycle hooks, `on_tool_call`, and every hook result) and the compiled example; the remaining hooks' arguments are not
  parsed by a vehicle on purpose, so a drift in them is caught by the schema tests only"); NEW risk **450** (S10) in sequence after 449; the
  extension-SDK status row, a status row for this cycle and the "Current numbers" bullet (no migration, no proto message change, one proto
  schema edit, highest accepted risk 450, next 451, no new environment variable).
- `CHANGELOG.md` `[0.1.0]`, "Consumers: contract, harnesses, SDKs" and "Operator changes": SECURITY FIX named: `capability-summarise` and
  `capability-external` now refuse probe, lifecycle and task_event tokens on `tools/call`; behaviour changes: unknown methods (`ping`,
  `resources/list`) are refused without a strict token, external and auth-proxy refresh keys only on an unknown kid (rate limited, capped,
  empty set refused); additive SDK items (`KeyClient::load`, `HookMeta::drop_rich`, `Content::resource_link`, the example) and the schema edit.
- Pins: `e2e/tests/docs_ecosystem.rs` (guide sentences replaced, the example quote pin, risk 430 and 450 structure); the highest-risk pins in
  `e2e/tests/docs_governance.rs:18`, `docs_runtime_safety.rs:98` and the `install_render.rs:1511-1514` guard (it forbids risk 450 today: it moves
  to forbid 451, its message text updated); `docs_support_selftest.rs:329` is a self-contained fixture and is NOT touched.
All line numbers are as verified now and must be re-grepped. `scripts/ci.sh docs` must stay green.

## 6. Tests

**Unit** (per crate, `--lib`): echo and summarise and external: the verifier-choice matrix - probe, lifecycle, task_event, none, and an unknown
purpose token x `initialize`, `tools/list`, `notifications/initialized`, an ordinary `tools/call`, each lifecycle hook (BOTH spellings and all
three names), the task hook (both spellings), `ping`, a batch (array) body, a body with no `method`, `tools/call` with no `params.name`: expected
accept or refuse, asserted by the status/JSON-RPC classification conformance uses (not by text); a batch is never dispatched (a probe token is
refused; a strict token gets today's "unknown method"); echo: one test per typed hook (three lifecycle hooks, `on_tool_call`) feeding the C17
sample payload, a malformed and an `Unknown`-enum payload giving `error_result`, each converted result site equal to its old literal;
external: both spellings on the Strict path, "no token and malformed JSON is 401", refresh counts with wiremock (one fetch for an unknown kid,
none for a bad signature, one per 5 s window under a flood, an empty set refused); proxy: the existing tests pass unchanged, plus the OnceCell
loading test (unloaded: 503 and 401 text; loaded after `load`), a refresh-count test rebuilt around wiremock, the 5 s fetch timeout (a slow
broker). SDK: round-trip and schema tests for `drop_rich`, `resource_link`, `KeyClient::load`.
**Integration:** `crates/proto/tests/schemas.rs` (the new schema tests); `crates/capability-sdk/tests/minimal_capability_example.rs` (S8);
`conformance/capability` `reference_capability` tests unchanged and green (echo passes every check, the hook check with either spelling);
`scripts/check-packaging.sh`.
**e2e:** no new test. The full gate runs at the end of the cycle (echo, summarise, external and auth-proxy files: `capability_auth_proxy`, the
rich, hook, lifecycle, task and activity files); no expected change except the new fences, so the same files must pass with the same counts.

## 7. Residual risks

- Typed parse strictness: a coordinator that omits a member the schema requires would now be refused by echo (`error_result`, fail-open at
  runtime for a hook); the C17 samples and real payloads pass.
- Risk 450: a key re-issued under an existing kid is not picked up by external and auth-proxy until restart; mitigated by convention only.
- Fail-closed means a client that sends `ping` with a probe token is refused; no known client does.
- The three `verifier_for` copies can drift; the matrix tests are per vehicle and identical in shape.
- The example is the only compiled author-facing sample; it is not a conformance target.
- SDK 0.1.0 is unreleased, so the additive fields cost nothing now; after the release a field is a patch bump under the versioning policy.
