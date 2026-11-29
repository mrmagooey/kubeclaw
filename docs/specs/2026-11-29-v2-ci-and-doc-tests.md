# v2 CI configuration and doc-test rework

Status: approved r2 (auto-develop; coherent at round 2, r2 notes applied). Cycle 5 of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "There is no CI config in the repo, and 56 e2e files assert doc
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
| D3 | Cheaper doc edits without weakening the gate | (a) A shared helper `e2e/tests/support_docs/mod.rs` (`read_norm`, `assert_mentions`, `assert_absent`, `assert_heading`, `assert_table_row`) whose failures print the document, the needle and the closest passage (bounded output). All 56 files use it; no assertion is added, removed or weakened: the sorted needle lists per file are identical before and after. The helper has negative self-tests and contains no cluster entry point; `affected.map` maps it to the cluster-free set. (b) Additive derived checks in `crates/coordinator/tests/docs_derived.rs`: every `kubeclaw-admin` subcommand path (walking `--help` of the built binary; zero commands parsed is a failure) is mentioned in INSTALL; every top-level property of each manifest schema is mentioned in its guide. Today's gaps sit in `KNOWN_UNDOCUMENTED` lists that may only shrink. (c) No needle is removed in this cycle. (d) `docs/DOC-TESTS.md`. | Every guarantee kept; diagnosis is cheap; the docs phase gets shrinking gap lists | medium |
| D4 | Source-text self-tests | Unchanged; the god-module cycle replaces them with behavioural tests. | Converting now would be redone | medium |
| D5 | Evidence | Each `ci.sh` job green locally with timings; the cluster-free set green with no reachable cluster; the full four-cluster gate. | The gate must not weaken | high |

## 3. Round notes

Round 1 (not coherent, narrowly): no affected-map rule for the helper; ratchets that failed on improvement; removing needles
could weaken the gate; the test move needed a self-contained helper. Round 2 (coherent): all four changed; notes applied:
large jobs gated on a variable, needle lists compared rather than counted, bounded failure output, vacuity guard on the help walk.
