# v2 CI configuration and doc-test rework

Status: approved r2 (auto-develop; coherent at round 2, r2 notes applied). Cycle 5 of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "There is no CI config in the repo, and 56 e2e files (plus a helper self-test) assert doc
wording rather than behaviour. That keeps docs accurate but makes edits costly."

Constraints: the owner's conventions; plain statements of what could not be verified here (no push, no hosted runner; it is
not known whether the Forgejo server has runners); nothing weakens the existing e2e gate.

## 2. Decision log

| # | Question | Chosen | Why | Conf. |
|---|---|---|---|---|
| C1 | CI system | `.github/workflows/ci.yml`, GitHub Actions syntax, as the owner's sibling repositories use (Forgejo Actions reads it). Push to main and pull requests; superseded runs cancelled; `permissions: contents: read`; toolchain from `rust-toolchain.toml`. | One convention | medium |
| C2 | Where the logic lives | `scripts/ci.sh <job>`; each workflow job is one line. Jobs: `lint`, `test-core` (every member except the coordinator), `test-coordinator-lib`, `test-coordinator-it <k>/<n>` (integration test files split by a stable sort of names; n is 4), `docs` (coordinator doc tests, the e2e cluster-free set, `release_test.sh`, the CI self-test), `backup-scripts`. `scripts/ci.sh --list` prints the job names. `scripts/tests/ci_test.sh` checks the shard split covers every file exactly once and that unknown jobs are refused. `scripts/ci.sh docs` is the one command to run after editing docs. | Every job is verifiable locally | high |
| C3 | Build size and memory | `ci.sh` alone exports `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_PROFILE_TEST_DEBUG=0`, `CARGO_INCREMENTAL=0` and `CARGO_BUILD_JOBS` (default 4). Target size, peak memory and wall time of each job are measured locally and recorded below. A job measured to fit a standard hosted runner (about 14 GB free disk, 7 GB memory) runs on every push and pull request; a job that does not fit runs only when the repository variable `CI_LARGE_RUNNER` names a runner for it. Dependency caching only for jobs whose target directory is under 5 GB. Nothing claims the workflow has passed on a hosted runner. | It cannot fit untrimmed, and a first run that is red by construction is worse than none | medium |
| C4 | Lint with a dirty baseline | Ratchets that fail only on regressions. `scripts/fmt-baseline.txt` lists the files that are not rustfmt-clean; an unformatted file not on the list fails; a listed file that became clean is a warning. `scripts/clippy-baseline.txt` holds warning counts per lint; a higher count or a new lint fails; a lower count is a warning. `scripts/ci.sh lint --update` rewrites both. No mass reformat. | New code is held to the standard without churn | medium |
| C5 | Cluster e2e in CI | A manual workflow `.github/workflows/e2e.yml`: one minikube cluster through `e2e/cluster-up.sh`, then the smoke tier. Marked unverified until it has run on a runner. The four-cluster gate stays local. | A starting point, labelled honestly | low |
| C6 | Verifying the workflows | Every `ci.sh` job run locally; a cluster-free test parses both workflow files (valid YAML, every run step calls `scripts/ci.sh` with a listed job, shard counts agree, actions carry a version tag, no text claims a hosted run); `actionlint` only if already installed. PROJECT-STATE risk 16 is reworded, not closed. | No runner here | high |
| D1 | The cluster test in the cluster-free set | `production_overlay_passes_a_server_side_dry_run` moves from `install_render.rs` to `install_e2e.rs`. The cluster-free set is then run with no reachable cluster. | The set becomes truly cluster-free | high |
| D2 | Merge the doc-test files | No; the gate is stem-per-file. | Cost exceeds benefit | high |
| D3 | Cheaper doc edits without weakening the gate | (a) A shared helper `e2e/tests/support_docs/mod.rs` (`read_norm`, `assert_mentions`, `assert_absent`, `assert_heading`, `assert_table_row`) whose failures print the document, the needle and the closest passage (bounded output). All 56 doc-test files use it (the helper self-test `docs_support_selftest.rs` is a 57th file); no assertion is added, removed or weakened: the sorted needle lists per file are identical before and after. The helper has negative self-tests and contains no cluster entry point; `affected.map` maps it to the cluster-free set. (b) Additive derived checks in `crates/coordinator/tests/docs_derived.rs`: every `kubeclaw-admin` subcommand path (walking `--help` of the built binary; zero commands parsed is a failure) is mentioned in INSTALL; every top-level property of each manifest schema is mentioned in its guide. Today's gaps sit in `KNOWN_UNDOCUMENTED` lists that may only shrink. (c) No needle is removed in this cycle. (d) `docs/DOC-TESTS.md`. | Every guarantee kept; diagnosis is cheap; the docs phase gets shrinking gap lists | medium |
| D4 | Source-text self-tests | Unchanged; the god-module cycle replaces them with behavioural tests. | Converting now would be redone | medium |
| D5 | Evidence | Each `ci.sh` job green locally with timings; the cluster-free set green with no reachable cluster; the full four-cluster gate. | The gate must not weaken | high |

## 3. Round notes

Round 1 (not coherent, narrowly): no affected-map rule for the helper; ratchets that failed on improvement; removing needles
could weaken the gate; the test move needed a self-contained helper. Round 2 (coherent): all four changed; notes applied:
large jobs gated on a variable, needle lists compared rather than counted, bounded failure output, vacuity guard on the help walk.

## 4. Implementation notes

### 4.1 D3a: the shared helper and the needle comparison

- `e2e/tests/support_docs/mod.rs` holds `repo_root`, `read_raw`, `normalise`, `read_norm`, `assert_mentions`, `assert_absent`,
  `assert_heading`, `assert_table_row` and `closest_passage`. The 56 files had one normalisation (`split_whitespace`, joined
  by one space) in six spellings, so there is one `read_norm`. A failing call collects every failing needle, prints each with
  the closest passage of the document (at most 400 characters, anchored at the needle's rarest word pairs, words and longest
  present prefix and suffix, so the work is a few linear scans of even a 500 KB document) and where the needle first parts from
  the text. The first line is `<name> does not mention <k> of <n> needle(s)` (`still contains .. forbidden needle(s)` for
  `assert_absent`).
- `docs_support_selftest.rs` (13 tests, listed in `no-cluster.txt`; no baseline entry is needed, a file with none counts as the
  median) shows each function failing on the input it refuses, the closest-passage finder on a small and a 1 MB document, and
  that the helper source contains none of the cluster entry points or spawners `gate_selection.rs` forbids.
- 56 files now use the helper (`assert_mentions`, `read_norm`, plus `read_raw` and `repo_root` where used); 20 of them also keep
  private helpers of other shapes (`section` in 14 variants, `slug`, `anchors_of`, `const_*`, ...), and 3 of those keep a
  private `assert_absent` that folds case and backticks (`docs_deferred_adapter_issues`, `docs_issues_51_90`,
  `docs_issues_91_117`). `docs_triage_batch_a` uses the shared plain `assert_absent`.
- `assert_heading` and `assert_table_row` are new shapes: the 56 files check headings and rows as needles inside normalised
  text, which stays as it is (changing it would change what is compared). They are for new tests.
- Comparison: `scripts/doc-test-needles.py` lexes the Rust sources and prints one line per string literal, tagged
  `must-appear[<doc>]`, `must-not-appear[<doc>]`, `name`, `doc`, `loop-*` or `other:<call>`; `for` ranges are recorded, `format!`
  templates are prefixed `fmt:`, constants and `let` bindings are followed. Only helper definitions whose whole body is one of
  the known bodies are skipped. Before and after (`docs/specs/attachments/2026-11-29-doc-test-needles.{before,after}.txt`):
  `diff` is empty, 5116 lines each; the extractor run on the base commit's tree gives the before file byte for byte. The
  count of `#[test]` in the 56 files is 278 before and after.
- Extractor limits: the polarity of a literal in a `for` loop whose body both asserts presence and absence is recorded as
  `loop-must-appear/must-not-appear`, and the loop's document is not named; needle arguments bound by a loop pattern are
  reported on stderr as `UNRESOLVED` (3, all covered by the loop rule); literals that a test derives from source files at
  run time are not literals and are not listed.

### 4.2 Cluster-free run

All 67 stems of `e2e/gate/no-cluster.txt` in one cargo invocation with no reachable cluster: 66 binaries ok, 1 failed
(`install_render`, only `production_overlay_passes_a_server_side_dry_run`, which needs a cluster; D1 moves it); 517 tests passed.

After D1 (the test now lives in `install_e2e.rs`, which is already in `gate/shard1-only.txt`; it needs only an API server, has no `zz_` teardown and its `kubeclaw` namespace is not the `kubeclaw-e2e` one every other test of that file uses): all 67 stems (now 68 with `ci_workflows`) run with `KUBECONFIG` an empty file and `KUBECLAW_E2E_PROFILE=does-not-exist`: 67 of 67 binaries ok, 517 tests passed, 16 s. `scripts/ci.sh docs` runs the set the same way (profile `no-cluster`). `install_e2e.rs` was compiled (`cargo check --tests`) but not run (it needs a cluster). The kustomize render helper moved to `tests/support` (`kustomize`), so `install_render.rs` and the moved test share it.

### 4.3 CI jobs: measurements (C3)

`scripts/ci.sh` exports `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_PROFILE_TEST_DEBUG=0`, `CARGO_INCREMENTAL=0`, `CARGO_BUILD_JOBS` (default 4) for its children only.
Each job was run through `scripts/ci.sh <job>` on a 20-core, 29 GiB host, `CARGO_BUILD_JOBS=6`, `CARGO_TARGET_DIR=<scratch dir>`, the target
directory deleted before every cargo job (a cold CI job), other work running on the host. "Max RSS" is the largest single process of the tree
(`getrusage(RUSAGE_CHILDREN)`); "extra host memory" is the peak of `free -m` used, sampled every 5 s, minus the value before the job (noisy: it includes
the throwaway Postgres containers and whatever else the host was doing).

| job | wall time | target size | max RSS (largest process) | peak extra host memory | result |
|---|---|---|---|---|---|
| `lint` (fmt + clippy, root and e2e) | 109 s | 1.0 GB | 2.6 GB | 2.6-4.1 GB | green |
| `test-core` | 372 s | 6.7 GB | 2.8 GB | 1.2 GB | green (first run failed, see below) |
| `test-coordinator-lib` | 98 s | 1.6 GB | 3.9 GB | 2.7 GB | green |
| `test-coordinator-it 1/4` | 197 s | 4.3 GB | 2.8 GB | 2.1 GB | green |
| `test-coordinator-it 2/4` | 311 s | 4.3 GB | 2.8 GB | 2.2 GB | green |
| `test-coordinator-it 3/4` | 311 s | 4.5 GB | 2.8 GB | 2.1 GB | green |
| `test-coordinator-it 4/4` | 219 s | 4.2 GB | 2.8 GB | 2.2 GB | green |
| `docs` | 93 s | 2.2 GB | 2.8 GB | 2.1 GB | green |
| `backup-scripts` | 72 s | no cargo build | 46 MB (script; the containers are Docker's) | not meaningful | green |
| comparison: `it 1/4` with the default debug profile (`CARGO_INCREMENTAL=0` only) | 290 s | 23 GB | 3.3 GB | 2.1 GB | green |

All four coordinator shards were measured cold and are green. The trimmed profile cuts one shard's target from 23 GB to 4.3 GB, and its build is faster.
Fits a standard hosted runner (about 14 GB free disk, 7 GB memory, 4 cores)? On these numbers every job fits: the largest target is 6.7 GB
(`test-core`), the largest single process 3.9 GB (`test-coordinator-lib`). Memory is the closer margin (a 4-core runner runs at most four rustc at once,
fewer than the six measured), so the answer is yes, with the caveat that this host has 20 cores and the hosted wall times will be several times longer
(timeouts in `ci.yml` are 20 to 60 minutes against 1 to 6 minutes measured). None needs `CI_LARGE_RUNNER`; the workflow keeps that mechanism documented in its
header but every job is `ubuntu-latest`. `Swatinem/rust-cache` is used on every job whose target is under 5 GB (not `test-core`, 6.7 GB). The jobs needing Docker
(`test-core`, `test-coordinator-it`, `backup-scripts`) assume the hosted image's Docker daemon.

What the first runs found:
- `test-core` failed 16 tests in three crates (`channel-irc`, `channel-matrix`, `conformance-channel`): their test helpers hard-coded `<repo>/target/debug/<binary>`
  after a nested `cargo build`, so any `CARGO_TARGET_DIR` broke them. Not a profile problem; the four helpers now honour `CARGO_TARGET_DIR`. Green afterwards.
- The first `docs` runs failed `gate_selection`'s Ctrl-C test because the measuring shell started the job in the background with SIGINT ignored (inherited);
  an artifact of the measurement, gone when SIGINT is not ignored. One `docs` run died with a linker error in `ring`'s build script (a truncated object
  file), not reproducible; the rerun is the figure above.
- Lint ratchets: the formatting ratchet flagged a helper I had edited and the clippy ratchet a new `needless_lifetimes` in a new test, both fixed (the ratchets work).
- Baselines: 542 files not rustfmt-clean (`scripts/fmt-baseline.txt`); 37 clippy lints, 374 warnings (`scripts/clippy-baseline.txt`; both workspaces, de-duplicated
  per lint, file, line, column and message, a macro from outside the repository counted at its call site).
- Not verified: no hosted runner, no Forgejo runner, `actionlint` not installed here.

### 4.4 Review fixes

Each is one commit on this branch; none weakens a doc-test assertion or a gate check.

1. Formatting ratchet from a symlinked checkout: `ROOT` is now `pwd -P` (cargo prints canonical paths, so the logical path
   stripped nothing and every file looked clean). The strip is `fmt_relative`, which canonicalises its root and fails for
   any path not under it; `ci_test.sh` tests it with a symlinked root (ci.sh can be sourced: it defines and returns before the
   dispatch).
2. rustfmt errors: `cargo fmt --all -- --check -l` exits 1 for differences (paths on stdout, stderr empty) and also for a
   file that does not parse or a missing module; then it prints NO path at all and `error: ..` / `Error writing files: ..` on
   stderr (observed on a scratch crate). `fmt_classify` accepts exit 0, or exit 1 with paths and no error line; anything else
   fails the job and shows stderr.
3. `lint --update` writes both baselines or neither: refused when cargo fmt or cargo clippy failed in either workspace or
   clippy reports compile errors; each baseline goes to a temp file in its directory and is moved into place at the end. An
   EXIT trap removes ci.sh's temp files (INT and TERM exit through it). `LC_ALL=C` is scoped to `sort`/`comm`, not exported.
4. The committed `scripts/__pycache__/*.pyc` is gone; `__pycache__/` and `*.pyc` are ignored; the extractor sets
   `sys.dont_write_bytecode` and its usage says `python3 -B`.
5. `e2e.yml` sets the minikube node to `KUBECLAW_E2E_MEMORY` 6144 MiB / `KUBECLAW_E2E_CPUS` 2 (harness defaults 8192 / 4),
   overridable by repository variables of the same names; the runner-size assumption is in its header. Still UNVERIFIED.
6. `CARGO_BUILD_JOBS: 2` on `test-coordinator-lib` and the `test-coordinator-it` matrix (largest process 2.8-3.9 GB); other
   jobs keep 4.
7. `Swatinem/rust-cache` only on `lint` and `docs`, with `save-if` on main (four ~4.3 GB shard caches plus the rest would
   exceed a 10 GB repository cache cap). This replaces the "every job under 5 GB" rule of 4.3.
8. The coordinator `docs_*` files run in the `docs` job only; the shards partition the other integration test files
   (`ci_test.sh`: shards + docs stems == all files, disjoint).
9. `docs_derived.rs` walks each manifest schema at every depth through `properties`, `items`, `oneOf`/`anyOf`/`allOf`,
   `additionalProperties` object schemas and local `$ref`s. Notation: `parent.child`; items and branches are transparent;
   a map's free key is `*` (`hook_config.*.budget_secs`).
10. A nested field counts as mentioned when its dotted path is in backticks anywhere (`*` matches one segment), or the child
    is in backticks in the same Markdown section (between headings of any level, fences excluded) as a backticked mention
    of the parent. Unit-tested.
11. The `kubeclaw-admin --help` children run with `NO_COLOR=1`, `CLICOLOR=0`, no `CLICOLOR_FORCE`, `COLUMNS=100`,
    `TERM=dumb`.
12. `ci_workflows.rs`: every `uses:` names `v<major>` or `v<major>.<minor>.<patch>`, except `dtolnay/rust-toolchain@stable`
    with `with.toolchain` equal to rust-toolchain.toml's channel; `azure/setup-kubectl` passes an explicit `version`
    (`v1.37.2`; kubectl older than 1.36 bundles a kustomize that fails `install_render`).
13. `support_docs` prints a forbidden needle longer than 120 characters as its first 120 characters and `…` inside its
    context when the window exceeds the cap; CHANGELOG names the four helper files in three crates; the channel-irc comment
    indent is restored.
14. The shared `assert_absent` fails on an empty needle again (the private copies did); `docs_support_selftest.rs` now has
    16 tests.

`KNOWN_UNDOCUMENTED_MANIFEST_FIELDS` grew (the docs phase's work list), from 19 to 32 entries:
- from the deeper walk (9): `manifest-channel.schema.json` `verification_config.guards.require_absent`,
  `verification_config.guards.require_equals`, `verification_config.guards.require_equals.pointer`,
  `verification_config.guards.require_equals.value`, `verification_config.guards.require_present`,
  `verification_config.identity.namespace_pointer`, `verification_config.identity.subject_pointer`;
  `manifest-tool.schema.json` `identity_claims.groups.prefixes`, `identity_claims.groups.sources`.
- from the section rule (10): `manifest-capability.schema.json` `upstream.credential`; `manifest-sandbox.schema.json`
  `commands.allow`, `run_as.uid`; `manifest-tool.schema.json` `run_as.uid`.
