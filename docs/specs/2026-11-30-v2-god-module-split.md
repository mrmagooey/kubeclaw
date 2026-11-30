# v2 god-module split

Status: approved r3 (auto-develop; coherent at round 3; r1 and r2 concerns applied in G3, G4, G5, G10, sections 5 and 5a). Cycle 7 of the 2026-11-29 architectural-review programme (integration branch
`programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "god-modules (turn/mod.rs run_turn_body ~800 lines, jobs/k8s.rs,
run_server_inner)". Programme requirement recorded at planning time: this cycle "must replace the `include_str!`
self-tests in bin/kubeclaw-coordinator.rs and in channel/mod.rs with behavioural tests".

Constraints: no behaviour change (a refactor cycle), existing patterns, YAGNI, tests at three levels, host build limits.

## 2. Facts (from the structural map, base `e3f132bc`)

- `crates/coordinator/src/jobs/k8s.rs`: 10,941 lines; production 1-3483, then 12 nested `#[cfg(test)] mod *_tests`
  (7,458 lines, 68%). Concerns in order: egress helpers, pod-exit classification, env and name resolution, Job/Pod spec
  building (`build_job_json` ~410 lines), result interpretation, cleanup guard, runner struct and probes, foreground
  `impl` (~785), background `impl` (~240), `impl JobRunner` (warm, managed volumes, sandbox network, run, background).
  Outside users: `K8sJobRunner` plus `egress_gate_of`, `warm_exec_line`, `tool_job_failed`, `tool_job_name`,
  `warm_forbidden`, `TIMEOUT_SLACK`.
- `crates/coordinator/src/turn/mod.rs`: 7,433 lines; `run_turn_body` is 798 lines (4025-4822) in 13 phases; four other
  functions exceed 200 lines (`approval_gate`, `admit_tool_call_steps`, `dispatch_external_tool_call`, `run_turn_inner`).
- `crates/coordinator/src/bin/kubeclaw-coordinator.rs`: `run_server_inner` is 866 lines (422-1287) in 11 phases (env
  parameters; pool, migrations, readiness; catalog and keyring; job runner, token reviewer, LLM; registry, policy,
  builtins, capabilities, OIDC and verifiers; live turns, output rules, turn control, health, secrets, services, notice
  workers; `TurnDeps`, agent launcher, gateway state; gateway and metrics listeners; background loops; admin and blob
  listeners; gRPC serve and drain).
- Source self-tests that read production text with `include_str!`: 9 in the bin (`main_wires_*`, order and presence
  needles), 1 in `channel/mod.rs` (`prepare(` count), and bin-text scanners elsewhere that break once the bin body moves:
  `tests/agent_background.rs` (`validate_model_windows` before listeners), `tests/capability_credentials.rs`
  (`.with_catalog(`), `tests/device_identity.rs` (`LinkDeviceBuiltin::new(`, `run_link_code_pruner`),
  `tests/turn_tool_concurrency_wiring.rs` (`TurnControl::from_config(&config)`), `tests/oidc.rs` (`CoordinatorConfig::load()`
  before `OidcVerifier::new(`), `e2e/tests/docs_small_interface_items.rs` (`MAX_LARGE_READS`, `.with_large_reads(`).
  Path-keyed pins on `turn/mod.rs`: `tests/tool_output_rules_source_scan.rs` (`set_preview_prefiltered(` twice),
  `e2e/tests/docs_parallel_tool_calls.rs`, `e2e/tests/docs_issues_91_117.rs`.
- Architecture guards that scan source on purpose (`source_scan.rs`, `admin/access.rs`, `sql_boundary_tests.rs`,
  `builtin_user_facing.rs`, `tests/agent_chain.rs` on `task/agent.rs`) are not self-tests of wiring and stay. The SQL guard
  allow-lists the bin as the only user of `kubeclaw_store::fixture` and requires production code to precede test modules.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| G1 | Scope | (a) the three named units plus the self-tests; (b) also every file over 4000 lines; (c) also the other four 200+ line functions in `turn/mod.rs` | (a) | The finding names three units; the other large files are mostly tests (hooks.rs 80%, token.rs 69%, validation.rs 65%); the other long functions are follow-ups noted in PROJECT-STATE | high |
| G2 | `jobs/k8s.rs` shape | (a) directory module `jobs/k8s/` by concern; (b) split only tests out; (c) leave | (a): `k8s/mod.rs` (runner struct, `new`/`with_*`, `impl JobRunner` dispatch, re-exports), `egress.rs`, `exit.rs` (pod-exit classification and result interpretation), `env.rs` (env and names), `spec.rs` (Job/Pod/Secret JSON), `probe.rs` (`AccessProbe`, `ReadyCache`), `foreground.rs`, `background.rs`, `warm.rs`, `volumes.rs`; each test module moves with the code it tests | Concerns are already contiguous; tests live next to their code; external paths kept via re-exports, so no caller outside `jobs/` changes | high |
| G3 | Move discipline and visibility | (a) pure move; (b) tidy while moving | (a), for G2 only: item bodies byte-identical. Allowed edits: `use` lines (including `use super::*` plus sibling imports in moved test modules) and visibility. Visibility rule: an item used only inside `k8s/` gets `pub(super)` at most; the six items used outside (`egress_gate_of`, `warm_exec_line`, `tool_job_failed`, `tool_job_name`, `warm_forbidden`, `TIMEOUT_SLACK`) keep their current visibility and are re-exported from `k8s/mod.rs` at their old paths; `K8sJobRunner` unchanged. Acceptance: counting declarations only (`fn`, `struct`, `enum`, `const`, `static`, `type`, `trait`, `mod`; `pub use` re-export lines excluded), the numbers of `pub` and of `pub(crate)` items in `jobs/` are unchanged. For G4 and G5 (extractions, not pure moves) the allowed body edits are: path prefixes (`kubeclaw_coordinator::` to `crate::`), parameter and return plumbing of the new functions, local variables becoming struct fields or bindings of returned values, and `?` replacing an early `return Err` of the same error; logic edits (conditions, order of statements with effects, error values, log text) are forbidden. Review shows these as non-moved lines and checks each | Reviewable with `git diff --color-moved=zebra`; no crate-wide leak of helpers | high |
| G4 | `run_turn_body` | (a) extract self-contained phases into functions in `turn/body.rs`, loop stays; (b) a whole-turn `TurnState` struct; (c) state machine | (a). `run_turn_body` and its new helpers move to `turn/body.rs`; `turn/mod.rs` gets `use body::run_turn_body;` so callers and the inline test modules in `mod.rs` need no edits. `body.rs` is a child of `turn`, so it already sees `turn/mod.rs`'s private items: no visibility in `mod.rs` changes. Only `run_turn_body` and the new extracted functions live in `body.rs`; nothing else moves, so no existing test loses access. Extracted, decided now: `admit_input` (phases 2-5: disabled principal, quota, attachment ownership, blob inlining; returns `AdmittedInput` holding `owned_blobs`, `names`, `resolved` and the pending-registration guard), `inject_task_followups` (phase 7), `run_attachment_hooks` (phase 9; returns `HookSeed`), `consume_model_stream` (the stream block of the loop; returns `ModelCall` with text, tool calls, usage, stop reason, thinking blocks) and `persist_assistant_row` (assembling and storing the assistant row, ~4646-4728). Phase 11 (turn-state setup) stays inline and is not extracted (no `prepare_turn_state`): its ~20 values are borrowed by the loop and a struct would change borrow structure. The guard is moved out of `AdmittedInput` into a named local (`let _pending = ...`, never `let _ =`) at the same statement position as today relative to the other guards of the function (live-turn and presence guards), so reverse-declaration drop order and the drop on every exit path are unchanged. Acceptance (measured and recorded in section 6): `run_turn_body` at most 400 lines; no extracted function over 250 lines. If either is missed the numbers are recorded and no further extraction is forced in this cycle | Lowest-risk readability win; drop order and exits preserved by construction | medium |
| G5 | `run_server_inner` | (a) library stages with an injected external-client seam; (b) private fns in the bin; (c) leave | (a), stages in `crates/coordinator/src/server/`, called in this fixed order by a ~50-line `run_server_inner` in the bin: (1) `params.rs` `StartupParams::from_env()` — today's phase 1 (env parameters, `CoordinatorConfig::load`, `validate_model_windows`, `ListenerTls::load`, capability roots); (2) `db.rs` `open_database(&config)` — pool, migrations, readiness checker spawn; (3) `catalog.rs` `load_catalog_and_keyring(&config)` — catalog load, collision and drift checks, egress profile logging, keyring; (4) STAYS IN THE BIN: `build_externals(&config, &pool, &catalog, &keyring, &egress)` builds the `match config.job_runner` arm (Kubernetes client, `K8sJobRunner`, `probe_warm_exec`, `probe_volumes`, token reviewer) and the LLM client, returning `Externals { jobs: Arc<dyn JobRunner>, token_reviewer, llm }`; (5) `wiring.rs` `build_wiring(Base { params, pool, catalog, keyring, egress }, Externals) -> Wiring` — today's phases 5-7 (registry, outbox, sink, policy, builtins, capabilities, OIDC and admin OIDC verifiers, Matrix and signed-webhook verifiers, live turns, pending attachments, large reads, output rules, turn control, capability health, secrets, services, notice workers' inputs, `TurnDeps`, agent launcher, gateway, admin and blob states); (6) `serve.rs` `serve(wiring, shutdown, serving, bound)` — phases 8-11 (gateway and metrics binds, `serving` set true after the gateway binds, background loops via `loops.rs` `spawn_background_loops`, admin and blob listeners, gRPC serve, drain, `shutdown_agents`). `bound` is an optional `tokio::sync::watch::Sender<BoundAddrs>` into which `serve` publishes each listener's local address right after its bind (production passes `None`); the binds still happen at the same points and still read the addresses from config, so tests configure port 0 and read the real ports from the watch. `Wiring` is a plain struct with `pub` fields, documented as the startup seam of the coordinator library (the crate already exposes `TurnDeps`, `GatewayState` and the states as `pub`); where a W row needs a value with no accessor today (the admin state's namespace, the gateway's member source), a read-only `pub fn` accessor is added under `#[cfg(any(test, feature = "test-fakes"))]` and listed in section 6. OIDC and Matrix verifiers are built from config and do no network work at construction (JWKS fetch is lazy), so tests use a config with them unset, or set to a local fake URL. `build_wiring` runs with no cluster: tests pass `Externals` with the existing `FakeJobRunner`, `FakeTokenReviewer` and the fake LLM, over a testcontainers Postgres; the W and S test files are `crates/coordinator/tests/*.rs`, which link the library with `test-fakes` (the existing dev-dependency arrangement). The bin's `run_server` (signal handler, `watch_shutdown`, `MarkShuttingDownOnDrop`, the during-startup select) stays in the bin unchanged, so the guard still covers every return including stage-1 errors. The bin keeps `main`, the CLI subcommands, `seed-e2e-fixture` (still the only user of `kubeclaw_store::fixture`) and `unpack_workspace`. New `server/*.rs` files keep production code before any test module (SQL guard rule) | The library seam makes wiring testable; keeping Kubernetes construction and process signals in the bin keeps the seam to three trait objects | medium |
| G6 | Startup order | (a) preserve and test; (b) free | (a). The order is now structural (stage functions called in sequence; listeners exist only in stage 6). Invariants and tests in section 5 | These are what the needles guarded | high |
| G7 | Replacing the self-tests | (a) behavioural tests on the library stages, a real Postgres and fakes; (b) spawn the binary; (c) keep needles | (a), with (b) for process-level facts, reusing `tests/startup_modes.rs`'s binary harness. Every removed needle test has a named replacement in section 5; none is dropped silently. `channel/mod.rs`: `prepare` and its wrapper `prepare_admit` move together to `channel/inbound_prep.rs` (`prepare` private, `prepare_admit` `pub(super)`; `prepare` has no other caller); the `prepare(`-count test is replaced by a behavioural test through `handle_inbound` (a `/secret acme sk-live-9` inbound: the stored message row, the fake LLM's received prompt and the outbound frames never contain `sk-live-9`), which fails if `handle_inbound_body` skips the wrapper | Tests the behaviour the needles stood for | medium |
| G8 | Path-keyed pins | (a) update the pins to the new paths; (b) keep code where pins expect it | (a): `tests/tool_output_rules_source_scan.rs` and the e2e doc tests `docs_parallel_tool_calls.rs`, `docs_issues_91_117.rs` read the file that now holds their text; architecture guards (section 2) untouched; `FIXTURE_USERS` stays the bin | Pins follow the code | high |
| G9 | Behaviour | (a) none; (b) small fixes | (a); bugs found are recorded in section 6 and left | Refactor cycle | high |
| G10 | Tasks | (a) sequential; (b) parallel worktrees | (a): T1 k8s split; T2 turn body; T3a all server code moves (stages 1-6, `Wiring`, `Externals`, `build_externals` in the bin, the thin `run_server_inner`); in the same task the 15 source-text tests that read the bin's text (section 5 rows 1-15) are deleted, because their needles now span several files; the interim check is the coordinator integration suites (including `startup_modes`, which runs the real binary) plus the affected e2e tier, which starts the real coordinator on clusters; T3b adds every section 5 replacement test; T4 channel; T5 docs; then reviews and the full gate. Nothing is merged between T3a and T3b | Each task compiles and is green; the move and the new tests are reviewed separately; no window is merged without the replacements | high |
| G11 | Testing | | Unit: moved tests keep passing; new unit tests for `StartupParams::from_env`. Integration: section 5 tests on a real database. e2e: affected tier after T3a, full gate at the end (startup is a shared foundation); no new e2e file (behaviour unchanged) | Three levels | high |

## 4. Design summary

Three splits (`jobs/k8s/`, `turn/body.rs`, `server/` stages) done as moves, plus a thin bin whose `run_server_inner` calls the stages in order. The wiring builder
becomes the seam for behavioural tests that replace every source-text wiring test. No behaviour, API, env var, metric,
migration or proto change; `K8sJobRunner` and every re-exported path stay valid.

## 5. Self-test replacements

Each row is one removed source-text test and the behavioural test that replaces it (W = integration test calling
`build_wiring` with fakes on a testcontainers Postgres; S = in-process `serve` with free local ports; B = the binary
spawned with the `startup_modes` harness).

| Removed test (file) | What it stood for | Replacement |
|---|---|---|
| `main_wires_the_token_reviewer_and_the_kubeclaw_namespace` (bin) | gateway authenticates workload tokens with the configured reviewer; admin knows the namespace | W: a gateway request with a token the fake reviewer accepts is authenticated and one it rejects is 401; the admin state reports the configured namespace |
| `main_registers_the_task_tools_and_spawns_the_scheduler_loop` (bin) | task builtins registered; scheduler, heartbeat loops run; agents shut down | W: `Wiring` builtins include `kubeclaw/list_tasks`, `cancel_task`, `join_tasks`; S: after `serve` starts, the loop registry shows `scheduler` and `heartbeat` running; after shutdown a running agent row is marked by `shutdown_agents` |
| `main_wires_the_roster_member_source` (bin) | gateway member source is the roster with `roster_max_age` | W: gateway member lookup for a conversation with a roster older than the configured max age is treated as stale |
| `main_wires_output_rules` (bin) | output rules loaded before any listener and shared by turn control, background jobs and gateway; refresher spawned | W: a rule row inserted before `build_wiring` is applied by all three consumers (turn-control result, background-job result, gateway tool result); S: a rule inserted after `serve` starts is applied after one refresh interval |
| `main_wires_the_tick_knobs_into_their_workers` (bin) | hook-notice, task-event and capability-probe ticks come from config | S: with each tick set to 1 s, each worker's loop records a pass within 3 s (loop registry) |
| `main_builds_the_agent_launcher_after_deps_and_sets_it_before_the_gateway_serves` (bin) | one `LiveTurns`; gateway agent calls available | W: `Arc::ptr_eq` of the live-turn set in `TurnDeps` and gateway state; a gateway `POST /v1/agent-runs` is not answered "unavailable" |
| `run_server_marks_the_process_ending_on_every_return` (bin) | loops dropped by a failed start do not log as crashed | B: start with the admin bind port already taken (a startup error after loops spawned): exit non-zero, stderr has the bind error and no "a background loop ended outside shutdown" line (the real log text in `supervise.rs`); the `startup_modes` harness already passes a database URL |
| `main_binds_the_metrics_listener_inline_only_when_configured_and_serves_it_with_shutdown` (bin) | metrics listener only when configured; stops on shutdown | unit: the metrics bind helper returns no listener when the bind is unset; S (metrics set): `GET /metrics` 200 on the bound port, and after shutdown the port refuses connections |
| `main_loads_capability_health_wires_it_and_spawns_the_prober` (bin) | one health handle shared by gateway and admin; prober runs | W: tripping a capability's breaker through the admin state is visible through the gateway state; S: the `capability_prober` loop records a pass |
| `the_binary_validates_model_windows_before_listener_setup` (`tests/agent_background.rs`) | bad model window fails before binding | B: a too-small `KUBECLAW_MODEL_CONTEXT_WINDOWS` exits non-zero and the gateway port never accepts a connection |
| `main_wires_the_startup_catalog_into_the_gateway` (`tests/capability_credentials.rs`) | gateway uses the startup catalog | W: a capability credential declared in the catalog is not withheld `not_in_catalog` by the gateway |
| `the_tool_is_registered_in_the_coordinator_binary` (`tests/device_identity.rs`) | link-device tool registered; link-code pruner runs | W: builtins include `kubeclaw/link_device`; S: the link-code pruner loop records a pass |
| the `TurnControl::from_config(&config)` needle (`tests/turn_tool_concurrency_wiring.rs`) | turn control built from config | W: with `KUBECLAW_TURN_TOOL_CONCURRENCY` set, `Wiring`'s turn control reports that limit |
| the config-before-OIDC needle (`tests/oidc.rs`) | OIDC verifier built from the loaded config, never `from_env` | W: with OIDC issuer, audience and JWKS URL in the config, the wiring has a channel verifier with those values and an admin verifier only from the admin OIDC values |
| `MAX_LARGE_READS` / `.with_large_reads(` needles (`e2e/tests/docs_small_interface_items.rs`) | one large-read limiter shared by turn deps and gateway | W: `Arc::ptr_eq` of the large-read limiter in `TurnDeps` and gateway state; the documented constant stays asserted against the code constant, not the bin text |
| `handle_inbound_body_prepares_only_through_the_scrubbing_wrapper` (`channel/mod.rs`) | inbound secrets are scrubbed before storage or forwarding | integration test through `handle_inbound` (G7) |

### 5a. How the tests observe

- W tests build a `Wiring` per test (one testcontainers database per test, as the other integration tests do) and read its
  `pub` fields and the accessors of G5.
- S checks run in ONE test file `crates/coordinator/tests/server_serve.rs` with ONE `#[tokio::test]`: it builds a
  `Wiring` with port 0 for every listener, starts `serve`, reads the bound addresses from the watch, performs every S check
  in sequence, then signals shutdown LAST and asserts `serve` returns `Ok` within the drain bound. Loop facts are read
  from `kubeclaw_coordinator::supervise::render` output (`kubeclaw_loop_passes_total{loop="..."}`,
  `kubeclaw_loop_running{loop="..."}`), which is process-global; a single `serve` per test process keeps that state and the
  global shutting-down flag unambiguous.
- B tests spawn the binary (separate processes, no shared state).

Names of env vars, routes and loops in this table are descriptive; the implementer uses the real ones. Where a stated observable does not exist, the closest observable of the same behaviour is used and the substitution is recorded in section 6 (never a source-text check).

Also tested: S: `serve` binds the gateway, sets `serving` only after the bind, answers `/healthz` on the blob listener and
gRPC health, and returns `Ok` within the drain bound after shutdown.

Reviewers check moves with `git diff --color-moved=zebra --color-moved-ws=allow-indentation-change`.

## 6. Implementation notes

Reviewer notes carried into implementation: B tests that need a live database reuse `startup_modes.rs`'s real-Postgres
harness; the "port taken" B row must fail after `spawn_background_loops` (if the admin bind precedes the loops, pick a later
failing step and record it); `serve` must not depend on `supervise::watch_shutdown` having been called; timing checks poll
with generous deadlines; the broker `Shutdown` constructor used by the S test stays reachable.

(Filled during implementation: measured function sizes, accessors added, substituted observables, bugs found and left,
deviations.)

- T2 (G4, `run_turn_body` split), measured: `run_turn_body` is 419 lines (fn line to closing brace; was 798), over the 400 target by 19, so per G4 no further extraction is forced. Extracted in `turn/body.rs`: `admit_input` 127 lines, `inject_task_followups` 82, `run_attachment_hooks` 76, `consume_model_stream` 89, `persist_assistant_row` 44, plus the small `assistant_content` helper (19, the block assembling the row content, which has to stay before the covered-turn early return that consumes it, so it cannot sit inside `persist_assistant_row`). All under 250. `turn/mod.rs` 7433 -> 6633 lines, `turn/body.rs` 923 lines.
- T2 deviations: the model-call struct is `StreamedReply`, not `ModelCall` (that name is the existing tool-call type); `run_turn_body` got `pub(super)` (the function moved into a child module, `mod.rs` visibility is untouched); `let mut cut_off = false;` moved from before the stream loop to right after `consume_model_stream` returns (a plain local, no effect); the first pure-move commit is separate (`git diff --color-moved` shows it). The guard is held as `let _pending = pending;` right after `admit_input` returns, before the presence guard is created (the presence guard lives in `trail`), as before. `body.rs` was added to `scripts/fmt-baseline.txt` (moved code keeps its formatting).
- T2 pin: `tests/tool_output_rules_source_scan.rs` now expects `set_preview_prefiltered(` once in `turn/body.rs` (delivered-run preview, in `inject_task_followups`) and once in `turn/mod.rs` (same total of 2). The e2e doc pins (`docs_parallel_tool_calls.rs`, `docs_issues_91_117.rs`) still find their text in `turn/mod.rs`; no change.
- T2 flake seen, not caused by this change: `admin_channel_tokens::renewal_with_a_valid_credential_mints_a_token_for_that_instance_only` failed once on a one-second timestamp boundary (left 1796023473, right 1796023472) and passed on rerun.
