# Doc tests: what they pin and how to change them

The doc tests keep the shipped documents true. They need no cluster and no database. A failing doc test after you edit a
document means the document and a pinned fact have parted: fix the document, or, when the change is deliberate, the pin.

## Where they live

- `e2e/tests/docs_*.rs`: prose and structure pins, one file per feature, each a no-cluster file listed in
  `e2e/gate/no-cluster.txt`. They share `e2e/tests/support_docs/mod.rs` (`read_norm`, `assert_mentions`, `assert_absent`,
  `assert_heading`, `assert_table_row`, and the structural `assert_risk_exists`, `assert_scenario_status`, `assert_changelog_mentions`), which is itself tested by `e2e/tests/docs_support_selftest.rs`. Example: `docs_usage_budgets.rs`
  pins the usage budgets docs (PROJECT-STATE risks 405-410, the scenario-gaps row, the changelog entry); `docs_data_governance.rs` pins the data governance docs (risks 421-428, the INSTALL texts of retention, self-erasure, audit export and the restore hold, the scenario-gaps row now `present`, the changelog entry); `docs_ecosystem.rs` pins the extension ecosystem docs (the README ecosystem table parses with a remote, pin and status per row, the versioning policy and the `rev =` to `tag =` section, the verbatim JOSE recipe of capability guide 5b against the JWKS fields the broker and SDK tests serve, the scenario-gaps row staying `partial`, the changelog headings, risks 429-433 and 450, the guide 5b verifier-choice and rotation sentences, the example quotes against `crates/capability-sdk/examples/minimal_capability.rs`, the R3b-1 changelog security-fix entry); `docs_agent_run_api.rs` pins the agent runs API docs (the INSTALL section "The agent runs API" with the two operator steps and their commands, the `kubeclaw-admin run` paths, the ADMIN-API group, the capability guide 5q note on the two routes, the scenario-gaps row now `present`, risks 434-440, the changelog entry, the e2e overlay variable); `docs_subagents.rs` (`capability_run_approvals_are_documented` pins the capability run approval docs: the `approvals: true` opt-in and the porting-checklist sentences in the author guide, the three INSTALL variables, migration `0121` and the rollout rule, the ADMIN-API `status=refused` text, the CHANGELOG entries, risks 520-530 and the scenario-gaps row; `capability_background_runs_are_documented`) pins the capability-started background run docs (the author guide 5q strings and the `## Porting an agent framework` checklist, the INSTALL `KUBECLAW_AGENT_MAX_PER_TASK`, migration `0120` and rollout sentences, the metric label, the CHANGELOG entries, risks 513-519 and the scenario-gaps row; the highest risk pins in `docs_governance.rs` and `docs_runtime_safety.rs` are 562 since task target scopes). `docs_long_running_tools.rs` pins the long-running tools docs (the author guide 5i `tool_timeouts`, ceiling, 60 s upstream gap and cancel-on-timeout text, 5f progress and idempotency text, the 5a gateway text, the 5p in-line background tool paragraph, the 5q run view `progress` member, the tool guide sentence, INSTALL "Long-running tools" and "Upgrading to per-tool call timeouts (migration 0124)", both variable rows and the two metric rows, the ADMIN-API `tool_timeouts` row and `effective_max_iterations`, risks 543-549 naming the feature, the status row, the CHANGELOG entries, the cross-reference lines of the two amended specs, and the constants the docs state: the cancel reason, the 10 s window, the 200 characters, the in-line floor and refusal, the extended timeout text). `docs_task_target_scope.rs` pins the task target scope docs (the author guide 5q start body, limits, four error codes, `scoped: true`, the guard payload members and the limits an engine must know, the server guide payload table, INSTALL "Task target scopes" and "Upgrading to task target scopes (migration 0125)" with the upgrade order, the request hygiene list, the three metric families and the `scope_root` audit field, the ADMIN-API reason list and `scoped`, the CHANGELOG entries, risks 550-562 naming the feature, the status row, the amended specs, and the constants the docs state against the source: the 16 target, 32 rule, 96 byte, 2048 byte and 16 KiB limits and the migration file; its per-task network policies test pins INSTALL "Per-task network policies" (the gate table, deny ranges, failure directions and accepted limits, the RBAC component and its accepted risk, the CNI canary), the two metric rows, the CHANGELOG entries and the author guide limit, and a second test compares the model-visible texts, the metric names, the labels and the Role name with the source); `docs_security_fixes.rs` pins the security fix docs (the INSTALL sections on the validated schema subset, the hook context frame, signed webhook signatures, sender labels and `kubeclaw/link_device`, the override rules and "Upgrading to message sender labels (migration 0126)", the seven metric rows, the ADMIN-API override member, codes and refusals, the author and server guide statements, risk 238 reworded, risks 563-569 naming the feature, the status row, the CHANGELOG entries, and the limits, reasons, marker length, label and refusal texts compared with the source). `docs_token_binding.rs` pins the token binding docs (the INSTALL section "Job tokens: revocation and pod binding" and "Upgrading to token binding (migration 0127)", the two broker variables and the three broker metric families and the gateway counter, the ARCHITECTURE token class table, the tool and capability guide statements, risks 92, 199, 212, 221 and 250 reworded, risks 570-575 naming the feature, the status row and "Current numbers", the CHANGELOG entries, the amended target scope spec, the as-built amendments of the design, and the cache, grace, re-check, sweep and retention numbers and the refusal texts and log lines compared with the broker and coordinator source). `docs_task_budgets.rs` pins the task budget docs (the INSTALL variable row, "Task budgets" and "Upgrading to task budgets (migration 0128)", the two metric rows, the ADMIN-API `budget` and `spent` members, the author guide manifest and metadata rows, the 5q "Task budgets" subsection and its distinct error codes, the corrected running-task limit sentences, `## Orchestration recipes` with its nine headings before `## Porting an agent framework` and the absence of mechanisms the platform does not have, risks 576-581 naming the feature and the highest risk 581, the status row and "Current numbers" bullet, the CHANGELOG entries, and the codes and texts compared with the source). `docs_guard_coverage.rs` pins the guard coverage docs (the author guide section `## Guarding an agent engine` in its place between the orchestration recipes and the porting section, the coverage matrix with every one of its 13 rows and 5 columns pinned cell by cell, so a nested result never reads as covered by `on_tool_result`, the nine known gaps and their levers, the recipes, the progress and activity paragraph, the corrected "Cancellation and timeouts" and "Scope today" texts, INSTALL's keyring, lever and metric text and "Upgrading to durable cancel notices (migration 0129)", risks 582-586 and the highest risk 586, the status row and "Current numbers" bullet, the CHANGELOG entries, the words the public docs avoid in the new section, the evidence tests the nested rows rest on, and the end reason and actor vocabularies compared with `crates/coordinator/src/task/cap_notice.rs`). `docs_turn_resume.rs` pins the turn resume docs (risks 411-420, the scenario-gaps row now `present`, the INSTALL texts and variables, the guide's second-Start rule, the changelog entry). `docs_runtime_safety.rs` pins the runtime-safety remediation docs (the INSTALL singleton lock, queued-message, drain-window End, loop liveness, credential bypass and blob sweep texts, the ADMIN-API `/healthz` answer, risks 441-444 and the narrowed 417, the status row, the scenario-gaps and changelog entries); `docs_multi_llm.rs` pins the multi-LLM 7a and 7b docs (the INSTALL section "Multiple providers, routing and fallback" with the Bearer versus named-header text, the grammar and the mapping limits, both variable rows, the `KUBECLAW_MODEL_FALLBACKS` rules and metrics rows, the scenario-gaps row `present`, risks 453-461, the changelog entries, the M2a erratum, the e2e overlay); `docs_governance.rs` pins the remediation R2 docs (risks 445-449 and the highest risk (461 since multi-LLM 7b), the R2 status row, the scenario statuses and a CHANGELOG keyword structurally, plus four exact trust statements: never expose 9002 wholesale, the rationale limit of ordinary policy rows, the `/forget-me` "This keeps" sentence, the audit-retention advice); the INSTALL loop lists are derived from `supervise::LOOP_NAMES` and `CONDITIONAL_LOOP_NAMES` in `crates/coordinator/tests/docs_derived.rs`.
  `docs_task_state_visibility.rs` pins the task state and visibility docs (risks 587-591, the author guide's `### Read your task` and `### Extend the deadline`, the read's `end_reason` table compared with the source and the notice's table left unchanged, the `kubeclaw/tasks_allowed` row, the `uses.nested_calls_per_task` row, the corrected progress text, ADMIN-API's new keys and `### GET /admin/tasks/:id/tree`, INSTALL's paragraphs and upgrade note, the status row, the changelog, and the words and identifiers the shipped docs avoid).
  `docs_broker_resilience.rs` pins the broker resilience docs (risks 594-597, risks 126 and 496 corrected, INSTALL's `Rust data plane limits` subsection with its figures, the `broker_jobs` pool and its two variables, the health bind row, the broker resources paragraph, the Envoy differences, the metric row, the status row and "Current numbers" bullet, the changelog entry), the manifests (probes on 9008, `resources`, the three `envoy.yaml` copies carrying `request_headers_timeout: 10s`, the chart `broker.resources`), the figures compared with `Limits::default()` in `crates/broker/src/lib.rs`, and the words and identifiers the public docs avoid.
  `docs_guard_rewrite_rejudge.rs` pins the guard rewrites docs (risk 598, the author guide's `Several guards`, `Audit`, note, `/mcp` and known gaps text, INSTALL's argument guard sentence, the digest reason prefix compared with `crates/store/src/audit.rs`, the changelog entries and PROJECT-STATE's row and bullet).
  `docs_schedule_controls.rs` pins the schedule controls docs (PROJECT-STATE risks 600-602 and risks 2, 3, 303 and 305 amended, INSTALL's four "Operating schedules" bullets, the corrected `schedule_create` bullet and the chain paragraph, the author guide's sentences, the changelog entries, the frame, the two refusals and the cap text compared with `crates/coordinator/src/schedule/mod.rs`, and the note's shape).
  `docs_capability_notices.rs` pins the capability notices docs (PROJECT-STATE risks 605-608 by their exact headings, the status row and the "Current numbers" bullet, the narrowed no-routing statements, the author guide's `Notices from your own clock` section and its `notices` entry, INSTALL's `Capability notices` and migration `0130` subsections with the `stop` rule and the metric row, the channel adapter guide's `/notices` paragraph, the changelog entries, the fixed command texts and the `400` texts compared with the source constants, the SDK `NotGranted` text, `docs/openapi.json` not mentioning `/v1/notices`, and the words, identifiers and requirement ids the shipped docs avoid).
  `docs_task_listing.rs` pins the task listing docs (PROJECT-STATE risks 603-604, the status row and the "Current numbers" bullet, the author guide's `### List your tasks` with the four `400` texts and the two `invalid_deadline` messages compared with the source, ADMIN-API's overdue sentence, INSTALL's bullet, the changelog entries, and the words and identifiers the shipped docs avoid).
  `docs_speaker_labels_summaries.rs` pins the speaker labels and summaries docs (PROJECT-STATE risks 20, 237, 565 and 593; the INSTALL labels section, `### What the summariser is told`, "Per-coordinator limits" and the metrics row, the prompt phrases and the cache sizes compared with the source, the channel guide row, the author guide sentence, the changelog, and the words, paths and identifiers the public docs avoid).
  `docs_secret_channel_gate.rs` pins the secret channel gate docs (risk 592 and the reworded risk 249, INSTALL's sentence in sections 11, 11a and "Letting users add their own services", the bullet `Keeping /secret on this channel` with its commands, the upgrade note, the adapter guide's section 14 paragraph, the refusal text and audit reason compared with the source, the status row, the changelog, and the words and identifiers the shipped docs avoid).
  `docs_scoped_egress_bound.rs` pins the scoped egress bound docs (risk 599 and the reworded risks 550 and 561, INSTALL's variable row, the allow-list paragraph with its recipe, the scopes-section row, bullet and table, the subagents sentence and the upgrade note, the capability author guide, the admin API sentence, the kustomization comment, the task target scope spec's cross-reference, the changelog entries, the status row and the numbers bullet, the refusal texts and the startup warnings compared with the source, and the words and identifiers the shipped docs avoid).
- `crates/coordinator/tests/docs_*.rs`: derived checks (`docs_env_reference.rs`, `docs_admin_api.rs`, `docs_derived.rs`,
  `docs_install_b2.rs`, `docs_error_codes.rs`, `docs_openapi.rs`, and the per-feature files `docs_capability_credentials.rs`, `docs_capability_health.rs`,
  `docs_device_identity.rs`, `docs_registration_policy.rs`, `docs_workload_identity.rs`).

## The three kinds

1. **Derived**: the fact comes from code, so the test reads the code. Example: `docs_env_reference.rs` scans the source for
   `KUBECLAW_*` variables and requires a row for each in INSTALL; `docs_derived.rs` walks `kubeclaw-admin --help` and requires
   every subcommand path in INSTALL, and every property of each manifest schema in its author guide; `docs_admin_api.rs` checks
   ADMIN-API.md against the admin route table in both directions and, since the docs phase, the field sets of the approval,
   agent-run, schedule, audit and channel-instance objects, the run statuses and the `409` code table against the handlers;
   `docs_install_b2.rs` checks that INSTALL's contents and quick start links resolve, that the documented `anthropic` catalog
   entry parses with the broker's own parser, that every Service-CIDR literal in `deploy/` is a row of step 3 (right file and
   line), and that the PostgreSQL minimum is stated as 15 everywhere.
2. **Structural**: a heading or table row exists. Example: `docs_thinking.rs` pins `## Operating thinking` and the row
   ``| `KUBECLAW_THINKING_BUDGET_TOKENS` | unset (off) |``.
3. **Prose pin**: an exact sentence. Example: `docs_thinking.rs` pins `**Thinking text is untrusted.**`.

## Rules for a new one

- Derive when the fact comes from code. A typed copy of a code fact is a second place to forget.
- Pin a heading or table row for structure (the rest of the text may then be reworded freely).
- Pin an exact sentence only for a statement a reader could be harmed by if it went missing (a safety or trust statement) or
  that was once wrong; put a comment above the needle saying which. Keep needles short (a phrase, not a paragraph) and
  normalised: `read_norm` collapses whitespace, so a re-wrap never breaks one.
- **Structural, not prose.** A risk, a scenario status or a CHANGELOG entry is pinned with `assert_risk_exists`, `assert_scenario_status` and
  `assert_changelog_mentions` (existence, status word, a keyword), never with the exact title, cell text or sentence; exact pins stay for
  safety and trust statements. Prose pins that remain guard trust statements, so editing such a sentence still needs a test edit (accepted
  risk 447 in `docs/PROJECT-STATE.md`).
- Use `assert_absent` for wording that must not come back. Do not remove a needle to make a test pass; change it to the new
  wording, and say in the commit why.

## Reading a failure

All failing needles of one call are listed, each with the closest passage of the document and where the needle first parts
from it. The first line is stable (`<doc> does not mention <k> of <n> needle(s)`), so it can be searched for:

```
INSTALL.md does not mention 1 of 9 needle(s)
  [1/1] missing needle: "The configured model needs to support thinking"
      closest passage (at byte 217336 of 453860): "stops the coordinator at startup. The configured model must support thinking (an upstream rejection fails the turn l"
      the first 21 character(s) of the needle are in the document (at byte 217370); then the needle has "needs to support thinking" and the document has "must support thinking (an upstream rejec"
```

To update a pin: edit the needle in the `docs_*.rs` file to the new wording (copy it from the closest passage), rerun that
test. If you refactor test files themselves, `scripts/doc-test-needles.py` prints every needle with its polarity and
document; for a pure refactor of the test files the output before and after must be identical (`docs/specs/2026-11-29-v2-ci-and-doc-tests.md` section 4). A deliberate conversion to the structural helpers removes needles by design: the commit says which. There is no needle-count ratchet.

## No exemptions

`docs_derived.rs` asserts that every `kubeclaw-admin` subcommand path is written in INSTALL and every manifest schema property
is mentioned in the author guide of its manifest. It has no exemption list: the former `KNOWN_UNDOCUMENTED_CLI` and
`KNOWN_UNDOCUMENTED_MANIFEST_FIELDS` were emptied and removed by the docs phase, so a new subcommand or schema property that is
not documented fails the test. Never add an exemption to make a new gap pass; document it. (`CLI_PATH_FLOOR` only guards the
help walker: it fails if the walk finds fewer paths than expected.)

## Running them

```
# everything: the coordinator doc tests, the e2e cluster-free set (needs `kubectl` on PATH for `kubectl kustomize`, no cluster),
# release_test.sh, the CI self-test, quickstart_test.sh and chart_test.sh (needs `helm` and PyYAML)
scripts/ci.sh docs
```

The pieces, for a quicker loop while editing one file:

```
# one e2e doc test file
cd e2e && CARGO_BUILD_JOBS=6 cargo test --test docs_thinking
# the derived checks
CARGO_BUILD_JOBS=6 scripts/test.sh -p kubeclaw-coordinator --test docs_derived --test docs_env_reference --test docs_admin_api
```

The same command is the `docs` job of `.github/workflows/ci.yml`.

The quick start (INSTALL "Quick start on minikube (one command)") has three tests: `scripts/tests/quickstart_test.sh` (stubbed
minikube, kubectl and docker; runs in `scripts/ci.sh docs`), `scripts/tests/quickstart_bootstrap_test.sh` (docker; builds the musl
images, so manual) and `e2e/tests/quickstart.rs` (manual: `#[ignore]` and skipped unless `KUBECLAW_E2E_QUICKSTART=1`; it drives the scripts on
its own `kubeclaw-quickstart` profile; listed in `e2e/gate/no-cluster.txt` only so the gate bookkeeping holds, and the gate never runs it).
Run it by hand after a change under `scripts/quickstart/**` or `deploy/**/quickstart*`:
`cd e2e && KUBECLAW_E2E_QUICKSTART=1 cargo test --test quickstart -- --ignored --nocapture`.

The Helm chart (INSTALL "Install with Helm") has two tests. `scripts/tests/chart_test.sh` runs in `scripts/ci.sh docs`: it regenerates the chart with `python3 -I scripts/chart/generate.py --check`, renders it with `helm template` and compares object sets; it needs `helm` (install the pinned, sha256-checked version with `scripts/install-helm.sh ~/.local/bin`) and PyYAML. Without helm it skips unless `KUBECLAW_REQUIRE_HELM=1` (which `ci.sh docs` sets). After a change under `deploy/` regenerate the chart with `python3 -I scripts/chart/generate.py`. `e2e/tests/chart_install.rs` is manual, in the style of the quick start's: `#[ignore]` and skipped unless `KUBECLAW_E2E_CHART=1`; it builds the three core images and installs the chart on its own `kubeclaw-chart` minikube profile through `scripts/chart/e2e-install.sh`; listed in `e2e/gate/no-cluster.txt` only so the gate bookkeeping holds, and the gate never runs it. Run it by hand after a change under `charts/**` or `scripts/chart/**`: `cd e2e && KUBECLAW_E2E_CHART=1 cargo test --test chart_install -- --ignored --nocapture`.

`scripts/tests/chart_test.sh` also checks the tenant renders (the cluster-scoped names per release namespace) and the e2e scripts statically, and `install_render` builds temporary tenant copies of the production overlay under `e2e/target`. `e2e/tests/docs_multi_install.rs` pins the INSTALL section "Several installs in one cluster", the scenario row, risks 462 to 468, the changelog entry and the I3 erratum. `e2e/tests/docs_voice.rs` pins the INSTALL section "Voice and audio" (place, Contents entry, the five variables, `kubeclaw/speak` and its grant, the fixed error texts, the metrics, the `audio/aac` and OpenAI-compatible server notes, the `whisper-asr-webservice` sentence), the scenario row `present`, the OAuth row staying `absent` as skipped by the user, risks 469 to 475, the status row, the changelog entry and the spec and plan files. The e2e `voice` test (`e2e/tests/voice.rs`, spec `docs/specs/2026-12-03-v2-voice.md`) runs the uncovered voice note, `kubeclaw/speak` and the no-attachments refusal against fake-llm's audio routes.

The multi-tenant install (`e2e/tests/multi_install.rs`, spec `docs/specs/2026-12-03-v2-multi-install.md`) is manual in the style of the chart's: `#[ignore]` and skipped unless `KUBECLAW_E2E_MULTI_INSTALL=1`; it builds the three core images and installs the chart twice (tenant-a, tenant-b) on its own `kubeclaw-tenants` minikube profile (4 CPUs and 8 GiB; stop two shard profiles first on a small host) through `scripts/chart/e2e-multi-install.sh`, prints `MULTI_E2E_OK` on success, and is never run by the gate (listed in `e2e/gate/no-cluster.txt` only for the bookkeeping). Run it by hand after a change under `deploy/overlays/production/**`, `charts/**` or the network policies: `cd e2e && KUBECLAW_E2E_MULTI_INSTALL=1 cargo test --test multi_install -- --ignored --nocapture`.

The live restore (`restoring_a_dump_over_the_live_database_brings_the_coordinator_back` in `e2e/tests/postgres_backup.rs`) is also
manual: `#[ignore]`, skipped unless `KUBECLAW_E2E_RESTORE_LIVE=1`, never run by the gate, and destructive for the shard it runs on
(it restores a dump over the live database). Run it by hand on a quiet shard after a change to `deploy/components/postgres-backup/**`
or `deploy/reference/postgres-restore-job.yaml`, then refresh the shard with `e2e/cluster-refresh.sh --reset-db`:
`cd e2e && KUBECLAW_E2E_RESTORE_LIVE=1 cargo test --test postgres_backup -- --ignored --nocapture --test-threads=1`.

`install_render` is cluster-free: its one test that needs an API server (`production_overlay_passes_a_server_side_dry_run`) lives in
`install_e2e.rs`. `scripts/ci.sh docs` runs the cluster-free set with an empty kubeconfig and a context that does not exist, so a
test that reaches for a cluster fails loudly.
