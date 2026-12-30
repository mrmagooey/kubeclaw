# v2 test speed: a tiered gate runner, no per-binary reseed, fewer flips, cheaper seeds and probes

Date 2026-10-27. Branch `feat/test-speed` off v2. This is a harness and test-time cycle, not a feature. The only product
change is one config knob (`KUBECLAW_OIDC_CLOCK_SKEW_SECS`) whose default leaves behaviour unchanged.

## 1. Request

The user, first:

> Running the tests repeatedly through the development cycle is slowing down development. Identify if there's a better way to do the testing, eg smaller test set for each new feature, only testing at the end of a cycle. Also look at what can be done to improve the speed of tests, if anything

Then, after the recommendation:

> Add the line to the Claude markdown to tier the tests and implement the items to make the tests faster

The CLAUDE.md tier line is already done. This cycle implements the five speed items offered:

1. an e2e gate runner fix: readiness once per cluster file instead of a host-quiet wait per file, and no-cluster files run without waiting;
2. stop the per-test-binary signing-key reseed and broker/coordinator restart (about 25 min);
3. `secret_backends` and `capability_user_credentials` restore the cluster once per file, not per test (about 22 min);
4. seed e2e fixtures without a pod per call, and run probes through a standing pod instead of a Job per probe (about 15 to 25 min);
5. small waits: identity token expiry through a test knob, `capability_health` ordering, scheduled turns +40 s to +8 s, and others (about 10 min).

Because this cycle changes shared e2e support code and timing, it is itself gated by the FULL e2e gate (the tier policy's own
exception), run through the new `gate.sh`.

## 2. Evidence and baseline

Baseline: the last full gate, v2's tree, 101 e2e files, 484 tests passed / 0 failed / 3 ignored, 8750 s of test time
(145.8 min), plus at least 100 min of per-file host-quiet waits in a scratchpad runner that is not in the repo. Per-file seconds are
committed as `e2e/gate/baseline-durations.txt` (D17). The five biggest files are `secret_backends` 1412 s, `background_jobs` 530 s,
`capability_composition` 471 s, `capability_user_credentials` 460 s and `identity` 407 s.

Where the time goes (verified against the tree, see section 11 for the line corrections):

- `shared_ring()` (`e2e/tests/support/mod.rs:2550`) calls `bring_up_broker_and_coordinator()` (`:332`) once per test binary: generate a
  keyring, overwrite the Secret `broker-signing-key`, `rollout restart` broker and coordinator, wait stable, then widen
  `tool_manifest`'s image CHECK. 49 files, about 30 s each (one-test files such as `audit_admin` take 33 s).
- `secret_backends` (`prep` at `:427`, `RestoreCluster::drop` at `:340`) and `capability_user_credentials` (`env` at `:357`,
  `Restore::drop` at `:441`) flip `KUBECLAW_SECRET_BACKEND` file <-> kubernetes (and the boundary policy) on broker and coordinator for
  every test, about 100 s of rollouts per test. The helpers `ensure_backend`, `ensure_policy` and `await_vehicle` are copy-pasted in both
  files. `ensure_backend` already returns early when the state matches.
- `run_seed_pod` (`support/mod.rs:861`) starts a fresh pod per `seed-e2e-fixture` call, 6 to 10 s, about 80 call sites in 44 files.
- 11 files create a `kind: Job` (curl) per network probe, 15 to 20 s each: `public_egress`, `capability_composition`, `egress`,
  `range_egress`, `https_proxy`, `tcp_entries`, `cred_positions`, `tunnel`, `admin_port_policy`, `attachments`, `secret_backends`.
- Fixed waits: `identity.rs:586-591` sleeps up to 270 s (Dex `idTokens: "3m"`, `e2e/manifests/dex.yaml:41`, plus the verifier's
  `CLOCK_SKEW_LEEWAY_SECS = 60`, `crates/coordinator/src/auth/oidc.rs:73`, used at `:554`); `capability_health` pays its roughly 100 s
  "unreachable" wait twice because alphabetical order runs `scaled_back_becomes_healthy` before `scaled_to_zero_...`; scheduled turns
  at +40 s in `secret_backends.rs:1221` and `capability_user_credentials.rs:549,:776`.
- 32 of the 102 files in `e2e/tests` need no cluster (section 4.1).

## 3. Decisions

Final choices only; where round 1 or round 2 of the review changed a row, the row is the merged result.

| # | Decision | Why |
|---|---|---|
| D1 | **The gate runner is a repo bash script, `e2e/gate.sh`**, with data files `e2e/gate/{no-cluster.txt,smoke.txt,affected.map}`. | Tiers must be reproducible by any session. Bash matches `cluster-up.sh` and `build-images.sh`; `python3` and `jq` are not assumed. |
| D2 | **Per-cluster-file pre-check = readiness probe plus one load sample.** Readiness: apiserver `/readyz` and the broker and coordinator Deployments Available, polled up to 10 min, else `NOT_READY` and continue. Load: if the 1-min loadavg exceeds `GATE_MAX_LOAD` (default 16, `0` disables), poll every 30 s up to 20 min, then proceed anyway. No multi-minute quiet window. Each summary line records loadavg at file start and end. | The old runner spent at least 2 min per file waiting for a quiet host (at least 52 min for the 26 docs files alone). Readiness is what matters and costs about 1 s; one load sample keeps cheap protection against neighbour starvation. |
| D3 | **A cluster file that fails is classified, not guessed.** Apiserver-refused text or not-ready-after the run: `OUTAGE`, retried (max 3 attempts). Otherwise `REAL_FAIL`, except when the END-of-file load sample exceeded `GATE_MAX_LOAD`: retried once after the load check, and if that passes it is recorded `FLAKY_LOAD`. `FLAKY_LOAD` files are counted and listed by name in the totals and must be named in any completion report. | Retry-on-outage already absorbs neighbour kills; a load-attributed pass stays visible instead of silently counting as ok. |
| D4 | **No-cluster files stay in `e2e/` and are listed in `e2e/gate/no-cluster.txt`.** The runner runs them first with no probe and no load check. | Zero churn for 32 files; moving them to a workspace crate buys about 3 s of runtime. Drift tests (D6) keep the list honest. |
| D5 | **Tier selection is data**: `e2e/gate/smoke.txt` (10 cluster files; the no-cluster set is added by rule) and `e2e/gate/affected.map` (`<path-glob> <file\|@full\|@docs\|@none ...>`). `gate.sh --tier full \| smoke \| affected <base-ref> \| files <file...>`. `affected` = union over `git diff --name-only <base-ref>` of mapped files, plus smoke, plus no-cluster. Fail-safe: any path mapped `@full`, or any changed path under `crates/`, `reference/`, `conformance/`, `deploy/` or `e2e/` that no rule matches, selects `@full`. | Encodes the CLAUDE.md tiers. Unmapped means unknown, and unknown runs everything. |
| D6 | **The runner is tested by no-cluster Rust tests in the e2e crate** (harness_safety-style): classification drift, existence of every named file, every cluster file reachable (in `smoke.txt` or named by at least one map rule), `--dry-run` selection against a synthetic changed-path list, and the fail-safe to full. | Drift guards are the integration level for a harness; the e2e level is the full gate itself run through `gate.sh`. |
| D7 | **Keyring adoption (K1).** `shared_ring()` becomes adopt-or-bring-up. Bring-up writes the annotation `kubeclaw.io/e2e-keyring-generation=<uuid>` on the Secret `broker-signing-key` and the same value into both Deployments' pod-template annotations (a `kubectl patch` of the template instead of `rollout restart`, which then rolls the pods). Adopt only when ALL hold: the Secret parses with `KeyRing::from_json`; the Secret annotation equals both templates' annotation; both rollouts are complete (each Deployment's `status.observedGeneration == metadata.generation`, and updated == ready == replicas). Otherwise the full bring-up runs (today's path). | The cluster is the authority. The marker proves the running pods were started with that key, so there is no stale-pod risk, and an interrupted bring-up self-heals. Key material is never printed. |
| D8 | **The forcing call stays.** `bring_up_broker_and_coordinator()` remains the explicit forcing call; any file that relies on a fresh key (the planner greps for rotation tests) calls it directly. | Minimal semantic change; rotation tests stay exact. |
| D9 | **`ALTER TABLE tool_manifest` (image CHECK widening) runs idempotently on both paths.** | The adopt path must leave the database identical to the bring-up path. |
| D10 | **Secret-backend restore (B1).** Each test in `secret_backends` and `capability_user_credentials` self-sets the state it needs through idempotent `ensure_backend` and `ensure_policy` (no-ops when state matches) and never assumes prior state. No per-test Drop restore (a Drop only sweeps rows). A final `zz_restore_default_cluster` test restores backend `file`, the policy present, and everything else the old `Restore::drop` restored (the #118 ceiling grants, the echo credentials). `ensure_control_plane()`'s once-per-process init heals drift (`heal_default_backend()`: broker and coordinator back to backend `file` and the default policy if they differ) EXCEPT in a backend-owner binary: `BACKEND_OWNER_BINARIES = ["secret_backends", "capability_user_credentials"]` matched against the exe file stem. Init order: probe-pod label sweep first, then the heal. | Rollouts are paid only on a real state change. A killed owner file is healed by the next non-owner binary; owner files avoid the double flip. |
| D11 | **Shared helpers.** `ensure_backend`, `ensure_policy` and `await_vehicle` move into `e2e/tests/support` (one copy). | The heal needs them anyway. |
| D12 | **Test order in the two owner files** is grouped by backend through name prefixes (`k8s_*` then `file_*`, with `zz_` last) so there are about 2 flips per file. libtest at `--test-threads=1` runs in name order. Every test must still pass alone with `--exact`; the plan runs one kubernetes-backend and one file-backend test alone against the cluster as evidence. | Cuts flips; isolation holds because each test sets its own state. |
| D13 | **Seeding without a pod per call (S1).** Support builds `kubeclaw-coordinator` once per test process (`coordinator_binary()` at `support/mod.rs:1594` cached in a `OnceLock`; it runs `cargo build` on every call today) and runs `kubeclaw-coordinator seed-e2e-fixture --database-url <host url> ...` on the HOST, with `KUBECLAW_ALLOW_SEED_FIXTURE=1` set only in that child process, against ONE postgres port-forward per process (a `OnceLock<PortForward>`, same mechanism as `admin_session`; its Drop kills it at exit and a leak is tolerated). The transient-pg-connect retry (3 x 2 s) is kept; if the port-forward died it is recreated once. The coordinator Deployment is unchanged: the production seed gate stays closed. `run_seed_pod` stays and is used by exactly one canary call (in a harness-level test in a cheap file) that seeds the same fixture shape as the common calls, so the in-image seed path stays exercised. The implementer first greps the seed subcommand body for `env::var` dependencies. | `kubectl exec` into the coordinator is infeasible (the env gate, a distroless image, the DB URL in env). The host binary is built from the same tree as the images. About 1 s instead of 6 to 10 s per seed. |
| D14 | **Probes through a standing pod (S2).** One standing probe pod per distinct label set and spec (created on first use in a file through a `OnceLock`, same labels, `dnsPolicy`, `serviceAccount` as the Job used; a guard deletes it at process exit), probes run by `kubectl exec`. Each file keeps at least one Job-based probe as the pod-creation and NetworkPolicy-admission canary. A sweep of leftover standing probe pods by label runs in `ensure_control_plane`'s init for all binaries (first, before the heal). A standing pod not Ready in 60 s is an error naming the pod, not a silent fallback. | A standing pod with identical labels gets the identical NetworkPolicy and curl opens a fresh connection per probe. The canary keeps the "a new pod is selected correctly" coverage. |
| D15 | **Token-expiry wait (W1).** New coordinator env `KUBECLAW_OIDC_CLOCK_SKEW_SECS`: default 60 (unchanged), strict digits, range `0..=300`, set to 5 in the e2e overlay. Dex `idTokens` goes to `"2m"` ONLY IF a grep of e2e shows no test holds a single Dex token for more than 90 s; otherwise it stays `"3m"` and only the leeway saving is taken. `identity.rs` waits exp + the configured leeway. | About 145 s saved (about 85 s if Dex stays at 3m). Production default and the unit pin of 60 s are unchanged; a config knob only. |
| D16 | **Small waits.** (a) `capability_health`: rename so `scaled_to_zero_...` runs before `scaled_back_...` (the unreachable wait is paid once; `healthy_within_two_ticks` and `zz_teardown_...` keep their positions); no prober-interval knob. (b) Scheduled turns +40 s to +8 s in `secret_backends` and `capability_user_credentials` (precedent `turn.rs:204`, scheduler polls every 5 s). (c) `background_jobs` restart test Job 120 s to 75 s (the test asserts the Job is still running after the rollout, which guards the margin). (d) `workload_identity` audit poll interval 10 s to 2 s, budget unchanged. | Safe wins with no product change. |
| D17 | **Baseline committed in the first task** as `e2e/gate/baseline-durations.txt` (lines `<seconds> <file> <tests>`), copied from the pre-change run. After the change the gate prints per-file durations; before/after are recorded in `docs/PROJECT-STATE.md`. | A measured baseline in the repo, not a scratchpad file. |
| D18 | **Target.** Total test time down at least 40 min (8750 s to at most 6350 s) with the same 484 / 0 / 3 plus new tests, and zero per-file wait overhead when the host is quiet. | The sum of the five items' conservative estimates is 60 to 75 min; 40 min is the floor to hold. |

Deferred (decided, not built): section 9.

## 4. Design: the gate

### 4.1 Files

```
e2e/gate.sh
e2e/gate/no-cluster.txt           one file stem per line (comments with #)
e2e/gate/smoke.txt                one file stem per line
e2e/gate/affected.map             <path-glob> <stem|@full|@docs|@none> ...
e2e/gate/baseline-durations.txt   <seconds> <stem> <tests>
```

Concrete `no-cluster.txt` (32 files, each verified by grep to contain none of `ensure_control_plane`, `shared_ring`, `PortForward`,
`admin_session`, `bring_up_broker_and_coordinator`, `seed_e2e_fixture`):

- all 26 `docs_*` files: `docs_attachment_hook_contract`, `docs_capability_auth_proxy`, `docs_capability_conformance`,
  `docs_capability_user_credentials`, `docs_channel_delivery_ack`, `docs_cred_positions`, `docs_deferred_adapter_issues`,
  `docs_document_followups`, `docs_egress_profiles`, `docs_guard_hooks`, `docs_hook_extensions`, `docs_https_proxy`,
  `docs_inbound_documents`, `docs_issues_51_90`, `docs_issues_91_117`, `docs_principal_lifecycle`, `docs_public_egress`,
  `docs_system_prompt_turn_pre_args`, `docs_tcp_entries`, `docs_tool_approval`, `docs_tool_call_meta`,
  `docs_tool_grants_task_progress`, `docs_tool_pod_small`, `docs_tool_scratch`, `docs_triage_batch_a`, `docs_turn_post_text`;
- `deploy_ops_render`, `install_render`, `secret_manifests_internal`, `secret_manifests_k8s` (run `kubectl kustomize`, a local render,
  no apiserver);
- `harness_safety` (PATH shims named `kubectl`, `minikube` and so on; it never contacts a cluster);
- `kube_context_pin` (a source scan of `support/` and `e2e/*.sh`).

This cycle adds three more no-cluster files (`gate_selection`, `keyring_marker`, `standing_probe_pods`; names are the plan's to settle)
and one cluster file (`keyring_adoption`); they are added to the lists in the same task that creates them. `kubectl` is allowed in a
no-cluster file only in the six files above and only as `kustomize` or a PATH shim; the drift test pins that allowlist.

Concrete `smoke.txt` (10 cluster files, all present in `e2e/tests`): `turn`, `capability`, `turn_control`, `channel_delivery_ack`,
`registry`, `user_disable`, `cred_positions`, `egress`, `tool_pod_small`, `guard_hooks`. They cover the model loop with a tool through the
broker and channel-http, capability registration and hooks, the queue and cancel path, durable delivery across a coordinator restart,
the admin and registry path, identity and teardown, broker credential injection, broker egress and NetworkPolicy, the Job pod spec
and the guard-hook fail-closed path. Not in smoke because costly or niche: `capability_composition`, `secret_backends`, `irc`,
`matrix`, `attachments`, `background_jobs`, `identity`, `tunnel`. The no-cluster set (which includes all docs pins and
`install_render`) is always added, so a `--tier smoke` run is the 10 files plus 32 in seconds.

`affected.map` rules (first column a glob against repo-relative paths; all matching rules are unioned; the table is the starting content
and the plan encodes it as lines):

| Glob | Files |
|---|---|
| `docs/**`, `CHANGELOG.md`, `README*` | `@docs` (the no-cluster set only; a docs-only diff selects nothing else, not even smoke) |
| `e2e/tests/support/**` | `@full` (shared helper code) |
| `e2e/tests/<x>.rs` | `<x>` (+ `docs_<x>` when it exists) |
| `e2e/gate.sh`, `e2e/gate/**` | `@none` (the drift tests in the no-cluster set cover it) |
| `e2e/*.sh`, `e2e/images.Dockerfile`, `e2e/manifests/**` | `install_e2e harness_safety` plus the files that use the changed manifest (`fake-llm.yaml`: `turn context findings websocket`; `capability-*.yaml`: `capability capability_conformance capability_credentials hook_extensions guard_hooks`; vault and service-policy: `secret_backends`; egress profiles and broker egress patch: `egress egress_profiles`; `dex.yaml`: `tool_approval identity conversation_ownership admin_login`; `channel-*.yaml`: `irc matrix device_identity channel_delivery_ack channel_limits`) |
| `deploy/**` | `install_render deploy_ops_render secret_manifests_internal secret_manifests_k8s install_e2e admin_port_policy egress netpol_probe graceful_shutdown`; `deploy/base/**` is also `@full` |
| `crates/proto/**`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `crates/store/migrations/**` | `@full` |
| `crates/coordinator/src/{config.rs,lib.rs,bin/**}` | `@full` |
| `crates/store/src/**`, `crates/policy/**` | `registry registry_authz_dod identity principal_lifecycle audit_admin quota_admin user_disable conversation_ownership background_tasks schedule_lifecycle group_admin unverified_ceiling tool_approval` |
| `crates/broker/src/{proxy,tcp,public,egress}*` | `egress egress_profiles public_egress https_proxy tcp_entries range_egress tunnel websocket` |
| other `crates/broker/**` | `cred_positions secret_backends capability_credentials capability_user_credentials capability_auth_proxy turn workload_identity` |
| `crates/coordinator/src/{turn,llm}/**` | `turn turn_control oidc_cancel context findings session_pin tool_argument_validation tool_call_meta rich_results websocket` |
| `crates/coordinator/src/{capability,gateway}/**` | `capability capability_conformance capability_credentials capability_health capability_composition capability_auth_proxy workload_identity hook_extensions guard_hooks system_prompt_turn_pre_args turn_post_text background_tasks` |
| `crates/coordinator/src/{jobs,task}/**` | `background_jobs background_tasks tool_scratch tool_pod_small graceful_shutdown oidc_cancel egress_profiles tool_approval` |
| `crates/coordinator/src/{admin,auth,identity,principal,quota,secrets}*/**` | `admin_api_keys admin_errors admin_item_routes admin_login admin_pagination admin_read_only registry registry_addon identity conversation_ownership principal_lifecycle quota_admin audit_admin user_disable secret_backends signed_webhook unverified_ceiling` |
| `crates/coordinator/src/{channel/**,blob.rs}` | `channel_delivery_ack channel_limits presence attachments attachment_names attachment_hook_contract irc matrix signed_webhook device_identity tunnel` |
| `crates/coordinator/src/schedule/**` | `schedule_lifecycle turn_control` |
| `reference/channel-http/**` | `@full` (almost every file uses it) |
| `reference/channel-{irc,matrix,device,webhook,web}/**` | `irc` / `matrix` / `device_identity` / `signed_webhook` / `identity websocket` |
| `reference/{capability-echo,capability-external,capability-auth-proxy,tool-*,tcp-echo,fake-llm}/**`, `conformance/**` | the files that list that image in the investigation's component table (for example `tool-slow`: `tool_scratch tool_pod_small background_jobs oidc_cancel`) |

Everything under `crates/`, `reference/`, `conformance/`, `deploy/` or `e2e/` that no rule matches selects `@full`. Paths elsewhere
(`scripts/`, dotfiles) select the no-cluster set only. A change that is not docs-only also adds `smoke.txt`.

### 4.2 CLI

```
e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier full
e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier smoke
e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier affected <base-ref>
e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier files <stem>...
```

- `full` = every `e2e/tests/*.rs` stem (minus `support`). `files` accepts stems, not paths; an unknown stem is a usage error (exit 2).
- Order: no-cluster files first (no readiness probe, no load check), then cluster files one at a time in name order.
- Per cluster file: D2 pre-check; run `cargo test --test <stem> -- --test-threads=1` from `e2e/` with the output to
  `<out>/<stem>.<attempt>.log`; classify (D3).
- `--out DIR` defaults to `${TMPDIR:-/tmp}/kubeclaw-gate-<UTC timestamp>`; the path is printed first.
- `--resume DIR` re-runs the same selection into `DIR` and skips every file whose last line in `DIR/summary.txt` is `ok` or
  `FLAKY_LOAD`. It exists to survive the 2 h Bash cap.
- `--dry-run` prints the resolved selection (one stem per line, no-cluster section then cluster section, then a `selected N files` line)
  and exits 0 without running cargo or kubectl. Under dry-run, the changed-path list is read from `GATE_CHANGED_PATHS` (newline
  separated) when set, else from `git diff --name-only <base-ref>`.
- The runner never changes the kubectl current-context: every kubectl call uses `--context "${KUBECLAW_E2E_PROFILE:-kubeclaw-v2}"`.
- Env knobs: `GATE_MAX_LOAD` (default 16, `0` disables the load check), `GATE_CHANGED_PATHS` (dry-run and test input),
  `KUBECLAW_E2E_PROFILE` (context). The 10 min readiness and 20 min load waits and the 3 attempts are constants.
- Kernel filter (added later): the `replica_*` files switch the profile to two active coordinators and the HA run's `ha_*` files
  use three, so they need the node kernel's iptables `statistic` match (kube-proxy balances a Service's ready endpoints with it).
  When any of them is in the profile's set, the gate asks once with `e2e/cilium-kernel-compat.sh --check-statistic-host` (a
  throwaway `--network none` kicbase container on the host kernel; no cluster is touched, so `--dry-run` asks too). On a kernel
  without the match they are dropped, not failed, and named in the selection output and the totals: `dropped (node kernel lacks
  the iptables statistic match; set KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 to run them): ...`. A probe that cannot answer drops
  them with its own reason, and `--tier files` refuses such a stem. On the HA profile (`KUBECLAW_E2E_COORDINATOR_REPLICAS=3`) the
  gate instead exits 2 with the same reason, because that profile cannot be brought up there. `KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1` skips the probe and
  runs them as before. `GATE_STATISTIC_MATCH=present|missing|unknown` replaces the probe's answer (test input). `gate-shards.sh`
  plans from the same selection and prints the line with its plan and totals.

### 4.3 Summary and exit status

`<out>/summary.txt` has one line per attempt:

```
<status> <stem> attempt=<n> secs=<s> passed=<p> failed=<f> ignored=<i> load_start=<x.xx> load_end=<y.yy>
```

`status` is one of:

| Status | Meaning |
|---|---|
| `ok` | exit 0 |
| `REAL_FAIL` | failed, no outage text, end-of-file load at or below `GATE_MAX_LOAD` (or the load retry also failed) |
| `OUTAGE` | apiserver-refused text in the log or the control plane not ready after the run; retried up to 3 attempts, the last line stands |
| `NOT_READY` | the 10 min readiness wait expired before the file ran; the file is skipped and counted not ok |
| `FLAKY_LOAD` | failed once with end-of-file load above `GATE_MAX_LOAD`, then passed on the one retry; counted as passed and listed by name |

The runner prints totals (tests passed / failed / ignored, files ok / not ok, the `FLAKY_LOAD` stems by name, the `REAL_FAIL`,
`OUTAGE` and `NOT_READY` stems, and total seconds against `baseline-durations.txt` when the tier is `full`). Exit 0 only when no
file is `REAL_FAIL`, `OUTAGE` or `NOT_READY`; exit 2 for usage errors.

## 5. Design: the support changes

### 5.1 Keyring adoption (D7 to D9)

A pure decision function in support, `keyring_adoption(secret_annotation: Option<&str>, templates: [Option<&str>; 2], rollouts: [RolloutStatus; 2]) -> Adopt | BringUp(reason)`,
holds the whole rule and is unit-tested without a cluster. `shared_ring()`:

1. reads the Secret `broker-signing-key` (key material is parsed in memory and never logged, printed or put in an error string);
2. reads the two Deployments' template annotations and rollout status;
3. on `Adopt`, returns the parsed ring and runs the idempotent CHECK widening;
4. on `BringUp`, runs the existing bring-up with the changes: the Secret gets the new generation annotation, the Deployments' template
   annotation is patched to the same value (which rolls both pods), and the wait-stable step is unchanged.

Because the template annotation changes only when the key does, a normal `ensure_control_plane` run never rolls the pods.

### 5.2 Secret-backend restructure (D10 to D12)

- `support` gains `ensure_backend`, `ensure_policy`, `await_vehicle`, `BACKEND_OWNER_BINARIES` and `heal_default_backend()`.
- `ensure_control_plane()` init order: standing-probe-pod label sweep, then (unless the binary is an owner) `heal_default_backend()`, then
  the existing steps.
- Each owner test begins with its own `ensure_backend(..)` and `ensure_policy(..)`. A guard that remains in each test only sweeps rows.
- `zz_restore_default_cluster` restores backend `file`, the boundary policy present (what `Restore::drop` restores today via
  `ensure_policy(true)`), the #118 ceiling grants (`set_ceiling(&[], CEILING)`) and the echo-credential manifests, and is the last test
  in each of the two files.

### 5.3 Host seeding (D13)

`seed_e2e_fixture*` keep their signatures. They route to a host runner: `coordinator_binary_cached()` (a `OnceLock<PathBuf>` around
`coordinator_binary()`), `seed_pg_url()` (a `OnceLock<PortForward>` to service `postgres:5432`, URL
`postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:<port>/kubeclaw`), and a child `Command` with `KUBECLAW_ALLOW_SEED_FIXTURE=1` in
its env only. The argv is the same `--database-url <url> --channel-instance-id ...` shape built today with the host URL. Output parsing
(`CHANNEL_CREDENTIAL=`) and the transient-error retry are reused.

### 5.4 Standing probe pods (D14)

`probe_pod(spec) -> &'static ProbePod` keyed by a stable hash of (labels, dnsPolicy, serviceAccount, image): created on first use with a
`sleep` command and the label `kubeclaw.io/e2e-probe-pod=<process id>`, waited Ready (60 s), deleted by a process-exit guard. The init
sweep deletes every pod carrying `kubeclaw.io/e2e-probe-pod` regardless of process id. Probes call `kubectl exec <pod> -- sh -c
'<curl script>'` and parse the same output the Job logs produced. The Job path is kept as `run_probe_job` for the per-file canary.

## 6. Design: the waits (D15, D16)

- `crates/coordinator/src/config.rs` parses `KUBECLAW_OIDC_CLOCK_SKEW_SECS` (strict digits, `0..=300`, default 60; junk or out of range
  aborts startup naming the variable, like `KUBECLAW_TOOL_SCRATCH_MAX_MIB`). The value reaches the OIDC verifier factory
  (`auth/oidc.rs:164`) and replaces the const at `:554`; the const becomes `DEFAULT_CLOCK_SKEW_LEEWAY_SECS`.
- `docs/INSTALL.md` gets the env-table row in the same task that adds the variable (`docs_env_reference` derives the list from the
  source and fails otherwise).
- `e2e/manifests/kustomization.yaml`'s coordinator patch sets `KUBECLAW_OIDC_CLOCK_SKEW_SECS=5`. `identity.rs` computes its wait from
  the Dex lifetime and the configured leeway, not from literals.
- Dex `idTokens`: the implementer greps e2e for tests holding one token for more than 90 s before changing `3m` to `2m` (D15).
- `capability_health`: rename `scaled_to_zero_becomes_unreachable_and_turns_stay_fast` and `scaled_back_becomes_healthy_and_tools_return`
  so the first sorts before the second (for example prefix `b1_` / `b2_`); the order of the other two tests is unchanged.
- The +8 s schedules, the 75 s Job and the 2 s poll are literal edits at the sites listed in section 2.

## 7. Errors

| Case | Result |
|---|---|
| Secret missing, unparsable, marker mismatch, rollout incomplete | full bring-up (today's behaviour) |
| Marker annotation removed from the Secret | full bring-up, marker re-established |
| `KUBECLAW_OIDC_CLOCK_SKEW_SECS` not digits or outside `0..=300` | coordinator fails to start naming the variable |
| host seed: postgres unreachable | retry 3 x 2 s; port-forward recreated once; then error with the child's output |
| host seed: `KUBECLAW_ALLOW_SEED_FIXTURE` missing in the child | the binary refuses (the production gate); the support code always sets it for its child only |
| standing probe pod not Ready in 60 s | error naming the pod, no fallback |
| gate: apiserver down before a cluster file | wait up to 10 min, then `NOT_READY`, continue |
| gate: file fails with refused/outage text | `OUTAGE`, retry up to 3 |
| gate: file fails with end-of-file load above `GATE_MAX_LOAD` | one retry; pass is `FLAKY_LOAD`, fail is `REAL_FAIL` |
| gate: `--tier files` names an unknown stem | usage error, exit 2 |
| owner backend binary killed mid-run | the next non-owner binary's init heals the default backend and policy |

## 8. Testing

- **Unit.**
  - Coordinator: `KUBECLAW_OIDC_CLOCK_SKEW_SECS` parse (default 60, 0 and 300 accepted, 301 and junk refused); the verifier uses the
    configured leeway (a token `exp + leeway - 1` accepted, `exp + leeway + 1` rejected as expired); the existing 60 s default pin
    passes unedited.
  - Support (no cluster): the keyring adoption decision table (each failing condition, and the all-true case); the standing-probe key
    hash; `BACKEND_OWNER_BINARIES` matching on an exe stem; the seed argv builder.
  - Gate: affected-map resolution, glob matching and the `@full` fail-safe (inside `gate_selection`).
- **Integration (no cluster, e2e crate; also run by `gate.sh`).**
  - `gate_selection`: every `e2e/tests/*.rs` is in exactly one class; no-cluster files contain none of the cluster entry points of
    section 4.1 and `kubectl` only inside the six allowed files; every name in `smoke.txt`, `no-cluster.txt`, `affected.map` and
    `BACKEND_OWNER_BINARIES` is an existing file; every cluster file is in `smoke.txt` or named by a map rule; `gate.sh --dry-run`
    against synthetic `GATE_CHANGED_PATHS` prints the expected selection (a docs-only diff, a single `e2e/tests/<x>.rs`, a
    `crates/broker/src/proxy.rs` edit, a `Cargo.lock` edit, and an unmapped `crates/foo/src/lib.rs` that selects full).
  - `gate.sh` against PATH shims (harness_safety style): a file failing with refused text is `OUTAGE`; a file whose end load is high and
    which then passes is `FLAKY_LOAD`; `--resume` skips ok files; the kubectl current-context is never invoked.
  - Docs pins (`docs_test_speed`, file-only): the strings in section 10.
- **E2E (the full gate through `gate.sh`).**
  - `e2e/gate.sh --tier full` must pass with the baseline's 484 passed / 0 failed / 3 ignored plus the new tests, `FLAKY_LOAD` files named,
    per-file before/after timings recorded in PROJECT-STATE, and total test time down at least 40 min (D18). The 2 h Bash cap means two
    chunks through `--resume`.
  - `keyring_adoption` (cluster): (a) a second `shared_ring()` in a process whose marker matches leaves the broker and coordinator pod
    UIDs unchanged; (b) after the Secret's marker annotation is removed, the path does a full bring-up (pod UIDs change) and
    re-establishes the marker. The test never prints Secret data.
  - One kubernetes-backend test and one file-backend test of the owner files run alone with `--exact` as evidence of self-setting state.
  - The host-seed canary (`run_seed_pod`) and each probing file's Job canary run in the full gate.
- Mutation evidence is required for the load-bearing guards: the adoption decision (drop the rollout-complete condition and a test
  fails), the owner exclusion in the heal, and the FLAKY_LOAD classification. Mutations are atomic mutate/test/restore with a `touch`.

## 9. Non-goals

- Per-file env hoisting (`background_jobs`, `background_tasks`, `capability_composition` build Admin and adapter per test) (X1).
- Merging workspace test binaries, nextest, a `KUBECLAW_TEST_PG_URL` override (X2).
- The `device_identity` 61 s limiter sleep (shared in-memory window; flaky to shorten) and the 1-per-minute audit limiter itself.
- The `signed_webhook` 10 s settles.
- A second cluster lane or per-lane namespaces.
- A prober-interval knob for `capability_health`. (Reversed by `docs/specs/2026-11-21-e2e-speed.md` D5 at the user's explicit request: `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS`, test-only, 10 s in the e2e overlay.)
- Moving the `docs_*` files into a workspace crate.

## 10. Docs

- `docs/PROJECT-STATE.md`: gate usage, the tiers, how to add a file to a data file, the before/after per-file timings, and the
  FLAKY_LOAD files of the final run.
- `CHANGELOG.md` `[0.1.0]`: a line for `KUBECLAW_OIDC_CLOCK_SKEW_SECS`.
- `docs/INSTALL.md`: the env-table row for `KUBECLAW_OIDC_CLOCK_SKEW_SECS` (default 60, range, what it widens).
- Docs pins in `e2e/tests/docs_test_speed.rs`: the variable name, the `gate.sh` tiers and the status words, the marker annotation name.

## 11. Corrections to the investigation

Checked against the tree at the base:

- `docs_public_egress` needs no cluster. The harness report counted it as calling `ensure_control_plane`; its only hits are two comments.
  The no-cluster set is 32 files (26 `docs_*` plus 6), not 31, and the "25 docs files" count is 26.
- `bring_up_broker_and_coordinator` starts at `support/mod.rs:332`, not `:338`.
- `run_seed_pod` itself is `support/mod.rs:861-890`; the pod attempt, logs and wait helpers follow it and the public `seed_e2e_fixture*`
  wrappers start at `:1055`. The "861-1040" range covers the helpers too.
- `coordinator_binary()` (`:1594`) runs `cargo build` on every call; it is not cached, so D13 adds the `OnceLock`.
- `capability_user_credentials::env` is at `:357` (the report said `:365`, which is the restore setup inside it); `ensure_backend` is at
  `:224`, `ensure_policy` at `:268`, `await_vehicle` at `:286`.
- The seed flag is `--database-url`, and the in-cluster URL the wrappers pass today is the cluster DNS name; the host runner must pass the
  port-forward URL instead.
- `Restore::drop` in `capability_user_credentials` also restores the #118 ceiling grants and the echo-credential manifests, and both owner
  files restore the policy as PRESENT (`ensure_policy(.., true)`); "default policy" in the heal means present.
- A grep for `ensure_control_plane|shared_ring|kubectl|PortForward` is not a sufficient no-cluster test: `admin_errors`,
  `admin_item_routes`, `admin_pagination` and `admin_read_only` have no hits yet need the cluster through `admin_session()`
  (`support/mod.rs:2875`, which calls `ensure_control_plane`). Four no-cluster files do use `kubectl`, only as `kubectl kustomize` or a
  PATH shim. The drift test therefore also bans the indirect entry points.
- "11 files create a Job per probe" counts `deploy_ops_render` out (a render test) and `attachments` and `secret_backends` in.

## 12. Risks

- A heal that restores the wrong state could mask a backend-owner failure: it only runs in non-owner binaries and only when the observed
  state differs from the default.
- Adopting a keyring depends on the marker; a Deployment edited by hand (template annotation removed) causes a bring-up, which is safe
  and slower.
- Host seeding depends on a local `cargo build` of the coordinator binary and on `kubectl port-forward`; both already exist in the
  harness (`admin_session`).
- A standing probe pod shares network state across probes in a file; each probe opens a fresh connection and the per-file Job canary
  covers admission.
- `FLAKY_LOAD` can hide a real intermittent failure; it is counted, named, and must be reported.
- Shortening Dex tokens to `2m` could break a test that holds one token for longer; the grep in D15 gates it.
