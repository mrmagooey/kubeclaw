# v2 gateway `/v1/messages` follows the `anthropic` provider's entry and path

Status: approved design, not built. Date 2026-12-30. Base: `main`. Paths are relative to the repository root. It changes where the workload gateway's `POST /v1/messages` sends a call: to the catalog entry and path of the provider named `anthropic` in `KUBECLAW_LLM_PROVIDERS` instead of the fixed entry `anthropic` and path `/v1/messages`. It adds no migration, no environment variable, no metric, no log line, no RBAC rule, no network rule, no chart value, no wire message, no route and no accepted risk; it amends risk 457 and the INSTALL texts. There are no current deployments, so no stop release and no rollout handling are designed.

## 1. Context and request

An Anthropic-compatible server can serve the Messages API under a path prefix (for example `/anthropic/v1/messages`). `KUBECLAW_LLM_PROVIDERS` already lets the coordinator's own model calls reach such a server (`anthropic=anthropic:<entry>:/anthropic/v1/messages`), but `Messages::route` in `crates/coordinator/src/gateway/messages.rs` is fixed to the entry `anthropic` and the path `/v1/messages`, so a capability's `/v1/messages` call through the gateway cannot. Option A was accepted: the gateway's messages route uses the entry and the path of the provider named `anthropic`.

Acceptance: (1) with a prefixed path configured, a capability's `/v1/messages` call reaches it, streaming and buffered; (2) with nothing configured, the upstream request path and credential entry are byte-for-byte unchanged; (3) INSTALL's note on pointing `anthropic` at another compatible server says whether a path prefix is supported.

## 2. Facts the design rests on (verified in the tree)

- **The provider list.** `crates/coordinator/src/llm/routing_config.rs`: `LlmRouting.providers` always holds a provider named `anthropic`. Unset or empty `KUBECLAW_LLM_PROVIDERS` gives the built-in `ProviderSpec { name: "anthropic", kind: Anthropic, entry: "anthropic", path: "/v1/messages" }`; an explicit entry named `anthropic` replaces it, with any kind (`the_builtin_can_be_redefined` pins `anthropic=openai_chat:other`). The provider list is parsed once at startup into `CoordinatorConfig.llm`.
- **The path is the full path, not a prefix.** `parse_one` stores the path token verbatim (default `/v1/messages` for kind `anthropic`). It must start with `/`; it may carry a query; it may not contain whitespace, `;`, `#`, `%`, `\`, `//` or a `.` or `..` segment; a trailing `/` is accepted. Nothing is appended. The coordinator's own calls post to `<broker>/<entry><path>` (`AnthropicProvider::for_entry`, `llm/anthropic.rs`).
- **The startup check.** `LlmRouting::check_catalog` (called from `server/catalog.rs`) refuses a provider whose entry the broker catalog does not define or which is a `Tcp` entry, except an untouched built-in. Text: `KUBECLAW_LLM_PROVIDERS: provider "<name>" names catalog entry "<entry>", which the broker catalog does not define`.
- **The gateway's upstream.** `UpstreamClient::forward` (`llm/upstream.rs`) posts to `<broker>/<route.entry_id><route.path>` with a coordinator token naming exactly `route.entry_id`. The broker's static `Host` entries add no prefix; the path after the entry id is passed on as is. `Operation::route(&GatewayState)` is called per request; embeddings and chat read `GatewayConfig.{embeddings,chat}` (`KUBECLAW_GATEWAY_*_UPSTREAM`, `*_PATH`), messages returns the constant.
- **Accounting.** `CoordinatorConfig::llm_credential_ids` already lists every provider's entry (the "bypasses accounting" registration warning), so an `anthropic` provider on another entry is covered.
- **Construction.** `server/wiring.rs::build_gateway_state` builds `GatewayState::try_new(...)` with `config` (the whole `CoordinatorConfig`) in hand. `GatewayConfig` is built from struct literals in about 18 test sites; `GatewayState` is built with `try_new` and `with_*` setters.
- **Fake LLM.** `reference/fake-llm` serves the same handler on `/v1/messages` and `/anthropic/v1/messages`, and records every Messages call in `/debug/calls` with `"path": "/v1/messages"` whatever the request path was.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| MP1 | Source | The gateway's `POST /v1/messages` posts to `<broker>/<entry><path>` where `entry` and `path` are those of the provider named `anthropic` in the parsed `KUBECLAW_LLM_PROVIDERS`, when that provider's kind is `anthropic`. No new variable. |
| MP2 | Default | Unset or empty `KUBECLAW_LLM_PROVIDERS`, or an explicit `anthropic=anthropic:anthropic`: the route is entry `anthropic`, path `/v1/messages`, exactly as today; the coordinator token names `anthropic`. |
| MP3 | Path verbatim | The path is used exactly as the provider list stores it: no prefix handling, no `/v1/messages` appended, no trailing `/` removed, a query kept. `anthropic=anthropic:anthropic:/anthropic/v1/messages` sends `<broker>/anthropic/anthropic/v1/messages`; a path `/anthropic` sends `<broker>/anthropic/anthropic`, the same URL the coordinator's own calls use. One setting has one meaning for both callers. |
| MP4 | Other entry | A provider `anthropic=anthropic:<other>[:<path>]` moves the gateway to entry `<other>`: the token names `<other>` only, and the broker stamps `<other>`'s credential. The gateway's `llm:messages` authorisation, model allow-list, `max_tokens` cap, quota, usage ledger and price are unchanged (they never depended on the entry). |
| MP5 | Other kind | A provider named `anthropic` whose kind is `openai_chat` does not move the gateway: `/v1/messages` keeps entry `anthropic` and path `/v1/messages`, as today. A Messages-shaped body is never sent to a Chat Completions path. No warning is logged. |
| MP6 | Absent | The provider list cannot lack `anthropic` (the built-in is always present). The route function nevertheless falls back to the MP2 route if the name is missing, so no code path panics. |
| MP7 | When computed | Once, at startup: `build_gateway_state` sets the route on `GatewayState` from `config.llm`. `Messages::route` returns the stored route; nothing is parsed per request. A `GatewayState` built without the setter (tests, any other builder) has the MP2 route. |
| MP8 | Validation | No new validation and no new error text. The path grammar and the catalog check are the existing ones of `KUBECLAW_LLM_PROVIDERS` (section 2): a bad path or an entry the catalog lacks stops startup with the existing texts. The gateway's own `check_upstream_catalog` (Host-only, for embeddings and chat) is not applied to the messages route: the coordinator's own calls already go to this entry, and both callers stay under one rule. |
| MP9 | Unchanged | The metric route label (`messages`, from the caller's path), the error shape, the forwarded `anthropic-version` header, the 8 MiB buffered cap, the oversize reason, the stream handling, the gateway's log lines and the caller-facing path `/v1/messages` are unchanged. Routing (`KUBECLAW_MODEL_ROUTES`) and fallback (`KUBECLAW_MODEL_FALLBACKS`) still do not apply to the gateway: one upstream per operation (risk 457). |
| MP10 | Docs | Section 6. |
| MP11 | Tests | Section 7. |
| MP12 | Hygiene | The ids `MP1` to `MP12` appear only in this spec. No local path, branch name, commit id or banned word in committed text. |

## 4. Design

- `crates/coordinator/src/llm/routing_config.rs`: `impl LlmRouting { pub fn gateway_messages_route(&self) -> crate::llm::upstream::UpstreamRoute }`. It returns `UpstreamRoute::new(&spec.entry, &spec.path)` for `providers["anthropic"]` when its kind is `ProviderKind::Anthropic`, otherwise the built-in route (`builtin()`'s entry and path). `LlmRouting::default().gateway_messages_route()` is the one definition of the MP2 route.
- `crates/coordinator/src/gateway/mod.rs`: `GatewayState` gains `messages_route: UpstreamRoute`, set by `try_new` to `LlmRouting::default().gateway_messages_route()`, and `pub fn with_messages_route(mut self, route: UpstreamRoute) -> Self`.
- `crates/coordinator/src/gateway/messages.rs`: `Messages::route(state)` returns `Ok(state.messages_route.clone())`; the unused `ANTHROPIC_CREDENTIAL` import goes.
- `crates/coordinator/src/server/wiring.rs::build_gateway_state`: `.with_messages_route(config.llm.gateway_messages_route())`.

The route lives on `GatewayState`, not on `GatewayConfig`, so `GatewayConfig::from_lookup` does not parse `KUBECLAW_LLM_PROVIDERS` a second time and no `GatewayConfig` struct literal changes.

## 5. Not changed

The provider grammar and its error texts; `AnthropicProvider`; `/v1/chat/completions` and `/v1/embeddings` and their variables; the broker; the catalog; `check_upstream_catalog`; `llm_credential_ids`; metrics; the chart; scenario-gaps (its row already says the gateway keeps one upstream per operation); the multi-LLM spec of 2026-12-02 (its L14 stays true: one upstream per operation).

## 6. Docs to change

- `docs/INSTALL.md`, "The `anthropic` catalog entry": the sentence "If you point `anthropic` at another Anthropic-compatible server, the entry shape is the same." gains: "A server that serves the Messages API under a path prefix is supported: declare the full path in `KUBECLAW_LLM_PROVIDERS`, for example `anthropic=anthropic:anthropic:/anthropic/v1/messages`; the coordinator's own calls and the workload gateway's `/v1/messages` both use that entry and path."
- `docs/INSTALL.md`, "What routing affects", the bullet ending "(risk 457).": add "`/v1/messages` posts to the catalog entry and path of the provider named `anthropic` (when its kind is `anthropic`; otherwise entry `anthropic`, path `/v1/messages`)."
- `docs/INSTALL.md`, the gateway settings table of "Upgrading to capability composition": one sentence after the table: "`/v1/messages` has no variable of its own: it uses the catalog entry and path of the provider named `anthropic` in `KUBECLAW_LLM_PROVIDERS` (default entry `anthropic`, path `/v1/messages`)."
- `docs/INSTALL.md`, the `KUBECLAW_LLM_PROVIDERS` reference row: add "The provider named `anthropic`, when its kind is `anthropic`, also sets the entry and path of the workload gateway's `/v1/messages`."
- `docs/PROJECT-STATE.md`: risk 457 keeps its heading and gains "`/v1/messages` uses the catalog entry and path of the provider named `anthropic` (kind `anthropic`), so a prefixed Anthropic-compatible server works for both; it is still one upstream with no routing or fallback."; a status row "Gateway messages path" and a "Current numbers" bullet (no migration, no variable, no new risk; highest accepted risk unchanged, verify at rebase).
- `CHANGELOG.md` `[Unreleased]` `### Changed`: "Operator change (gateway): `POST /v1/messages` now posts to the catalog entry and path of the provider named `anthropic` in `KUBECLAW_LLM_PROVIDERS` (kind `anthropic`), so an Anthropic-compatible server under a path prefix works for capabilities too. Unset, the upstream is unchanged (entry `anthropic`, path `/v1/messages`)."
- `docs/DOC-TESTS.md`: the `docs_multi_llm.rs` description mentions the gateway messages route sentences.

Pins that move: `e2e/tests/docs_multi_llm.rs` `the_e2e_overlay_sets_both_variables` (the e2e overlay value, section 7.3). The risk 457 heading pin is unchanged.

## 7. Tests

### 7.1 Unit

- `llm/routing_config.rs`: `gateway_messages_route` for unset, empty, `anthropic=anthropic:anthropic` (all `("anthropic", "/v1/messages")`); `anthropic=anthropic:anthropic:/anthropic/v1/messages`; `anthropic=anthropic:compat:/x/v1/messages/` (trailing `/` kept, entry `compat`); a path with a query kept verbatim; `anthropic=openai_chat:other` (built-in route); a second provider does not affect it.
- `gateway/messages.rs`: the existing pin (`Messages::route` of a default state is `("anthropic", "/v1/messages")`) stays; a state with `with_messages_route(("compat", "/anthropic/v1/messages"))` returns that route.

### 7.2 Integration (real Postgres, wiremock broker)

`crates/coordinator/tests/gateway_pipeline.rs`: a gateway whose route comes from `LlmRouting::parse(Some("anthropic=anthropic:compat:/anthropic/v1/messages"), None)`: a buffered call reaches the mock at `/compat/anthropic/v1/messages`, the body is byte-identical, the token's creds are exactly `["compat"]`, nothing reaches `/anthropic/v1/messages`; a streamed call reaches the same path and the SSE passes through unchanged. The existing tests, which mock `/anthropic/v1/messages` with a default state, keep passing unchanged (MP2).

### 7.3 Cluster e2e (compile-checked by the builder, run by the controller)

- `reference/fake-llm`: each Messages call record gains `"request_path"`, the path the request actually arrived on (`"path"` stays `/v1/messages`, so every existing filter is unchanged).
- `e2e/manifests/kustomization.yaml`: `KUBECLAW_LLM_PROVIDERS` becomes `anthropic=anthropic:anthropic:/anthropic/v1/messages;openai=openai_chat:chat`. Every turn and every gateway Messages call of the suite then uses the prefixed path; fake-llm answers both paths with the same handler, so no other test changes. The default route stays pinned by sections 7.1 and 7.2.
- `e2e/tests/capability_composition.rs`: with a minted `svc:summarise` service token, one buffered and one streamed `/v1/messages` call through the broker's `kubeclaw-gateway` route both answer 200 (the stream as `text/event-stream`), and fake-llm records exactly two new calls with `request_path` `/anthropic/v1/messages`, each carrying the broker-stamped key.

### 7.4 Docs tests

`e2e/tests/docs_multi_llm.rs`: one new test pins the four INSTALL sentences, the risk 457 sentence, the changelog line and the status row; the overlay pin is updated to the new value.

## 8. Risks

No new accepted risk. Risk 457 is amended (section 6). An operator who redefines `anthropic` on another entry moves the gateway with it: capabilities then spend that entry's credential, which is the point of the change and is already covered by the registration warning of risk 441.

## 9. Rollout

One release, no migration. No current deployments: no stop release and no operator notice beyond the CHANGELOG line.
