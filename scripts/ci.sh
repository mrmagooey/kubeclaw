#!/usr/bin/env bash
# scripts/ci.sh - the one entry point of the CI jobs (docs/specs/2026-11-29-v2-ci-and-doc-tests.md C2-C4).
# Every job of .github/workflows/ci.yml is exactly one line of this script, so every job can be run locally:
#
#   scripts/ci.sh --list                      the accepted job names, one per line (what the workflow passes)
#   scripts/ci.sh lint [--update]             formatting + clippy ratchets against scripts/fmt-baseline.txt and
#                                             scripts/clippy-baseline.txt; --update rewrites both
#   scripts/ci.sh test-core                   cargo test, every workspace member except kubeclaw-coordinator
#   scripts/ci.sh test-coordinator-lib        the coordinator's unit tests (--lib --bins)
#   scripts/ci.sh test-coordinator-it <k>/<n> shard k of n of crates/coordinator/tests/*.rs except docs_*.rs, which the docs
#                                             job runs (one cargo invocation);
#                                             `test-coordinator-it --plan <n>` prints "<shard><TAB><stem>" for every shard
#                                             (the shard builds once, then runs each test binary under a 600 s limit, set by
#                                             CI_IT_BINARY_TIMEOUT, 0 = none; a binary over it is killed with its process group, named
#                                             in an `::error::` annotation under GITHUB_ACTIONS=true, and fails the step; each binary's
#                                             elapsed time is printed; after CI_IT_MAX_TIMEOUTS, default 2, timeouts the shard
#                                             stops, annotates which binaries did not run, and fails)
#   scripts/ci.sh docs                        the doc tests: coordinator docs_*, the e2e cluster-free set (needs kubectl on
#                                             PATH for `kubectl kustomize`; no cluster, no Docker), release_test.sh, ci_test.sh, ci_images_test.sh,
#                                             quickstart_test.sh and chart_test.sh (needs helm and PyYAML: scripts/install-helm.sh)
#   scripts/ci.sh backup-scripts              scripts/tests/postgres_backup_test.sh with REQUIRE_DOCKER=1 (needs Docker)
#   scripts/ci.sh packaging                   scripts/check-packaging.sh: `cargo package` of every publishable crate (needs network and jq)
#   scripts/ci.sh conformance-envoy           the Envoy acceptance and config-lint tests plus the egress conformance suite against
#                                             Envoy (docker, image envoyproxy/envoy:distroless-v1.40.2, pre-pulled here); a
#                                             missing docker or daemon is a failure, never a skip
#
# With GITHUB_ACTIONS=true a failing job also prints a few `::error::` annotations (cause, failed tests, panics, memory, disk).
# The build-trimming environment below is exported HERE ONLY, so it reaches the children of this script and nothing else:
# scripts/test.sh and the e2e image builds never source this file. The profile variables drop debug info (the dominant part
# of target/ size); incremental compilation is pointless on a cold CI checkout and costs disk.
set -euo pipefail

# The physical path (`pwd -P`): cargo prints canonical paths, so a logical ROOT reached through a symlink would match none of them.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$ROOT"

export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_PROFILE_TEST_DEBUG=0
export CARGO_INCREMENTAL=0
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-never}"
# No global LC_ALL: cargo and its children keep the caller's locale. Only the commands whose output order matters (sort,
# comm) run with LC_ALL=C, so the baselines and the shard plan are bytewise sorted on every host.

# Temp files of this script (ci_mktemp registers them); removed on exit, also after Ctrl-C or TERM.
CI_TMPFILES=()
ci_mktemp() { # ci_mktemp [mktemp args]: sets REPLY to a new temp file (no subshell, so the registration sticks)
  REPLY="$(mktemp "$@")"
  CI_TMPFILES+=("$REPLY")
}
ci_cleanup() { [ "${#CI_TMPFILES[@]}" = 0 ] || rm -f "${CI_TMPFILES[@]}"; }
trap ci_cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

JOBS=(lint test-core test-coordinator-lib test-coordinator-it docs backup-scripts packaging conformance-envoy)
FMT_BASELINE="scripts/fmt-baseline.txt"
CLIPPY_BASELINE="scripts/clippy-baseline.txt"
IT_DIR="crates/coordinator/tests"

usage() {
  sed -n '2,/^set -euo/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'
}

unknown() {
  echo "ci.sh: unknown job '$1'. Accepted jobs:" >&2
  printf '  %s\n' "${JOBS[@]}" >&2
  exit 2
}

# Prints the command line it is about to run (the exact command), then runs it.
run() {
  echo "+ $*" >&2
  "$@"
}

# ---------------------------------------------------------------- shards
all_it_stems() { # sorted (bytewise) stems of every top-level integration test file
  local f
  for f in "$IT_DIR"/*.rs; do
    [ -f "$f" ] || continue
    basename "$f" .rs
  done | LC_ALL=C sort
}

docs_it_stems() { # the coordinator doc tests (docs_*.rs): the docs job runs them, the shards do not
  all_it_stems | grep '^docs_' || true
}

it_stems() { # the stems the shards partition: every integration test file except docs_*
  all_it_stems | grep -v '^docs_' || true
}

valid_int() { [[ "$1" =~ ^[0-9]+$ ]] && [ "${#1}" -le 3 ]; }

# shard_stems <k> <n>: stems whose 0-based index i satisfies i % n == k-1
shard_stems() {
  it_stems | awk -v k="$1" -v n="$2" '(NR - 1) % n == k - 1'
}

it_plan() { # it_plan <n>
  local n="$1" k s
  for ((k = 1; k <= n; k++)); do
    while IFS= read -r s; do printf '%s\t%s\n' "$k" "$s"; done < <(shard_stems "$k" "$n")
  done
}

job_test_coordinator_it() {
  if [ "${1:-}" = "--plan" ]; then
    valid_int "${2:-x}" && [ "$2" -ge 1 ] && [ "$2" -le 16 ] || { echo "ci.sh: --plan needs an integer n, 1..16" >&2; exit 2; }
    it_plan "$2"
    return
  fi
  local spec="${1:-}"
  if ! [[ "$spec" =~ ^([0-9]+)/([0-9]+)$ ]]; then
    echo "ci.sh: test-coordinator-it needs <k>/<n> (e.g. 1/4), got '$spec'" >&2; exit 2
  fi
  local k="${BASH_REMATCH[1]}" n="${BASH_REMATCH[2]}"
  if ! valid_int "$k" || ! valid_int "$n" || [ "$n" -lt 1 ] || [ "$n" -gt 16 ] || [ "$k" -lt 1 ] || [ "$k" -gt "$n" ]; then
    echo "ci.sh: test-coordinator-it needs integers 1 <= k <= n <= 16, got '$spec'" >&2; exit 2
  fi
  local flags=() s
  while IFS= read -r s; do flags+=(--test "$s"); done < <(shard_stems "$k" "$n")
  [ "${#flags[@]}" -gt 0 ] || { echo "ci.sh: shard $spec is empty" >&2; exit 1; }
  echo "ci.sh: shard $k/$n runs $((${#flags[@]} / 2)) integration test targets" >&2
  # The build is not time-limited (a cold build is slow and is not the hang this guards against). Only the test runs are.
  # The per-process Postgres docker container a test starts is not part of the killed process tree: a killed binary leaves it
  # behind, and the next binary's reaper removes it.
  run cargo test --no-run -p kubeclaw-coordinator "${flags[@]}"
  local limit="${CI_IT_BINARY_TIMEOUT:-600}" max_to="${CI_IT_MAX_TIMEOUTS:-2}"
  valid_int "$limit" || { echo "ci.sh: CI_IT_BINARY_TIMEOUT must be a non-negative integer (seconds, 0 = no limit), got '$limit'" >&2; exit 2; }
  { valid_int "$max_to" && [ "$max_to" -ge 1 ]; } || { echo "ci.sh: CI_IT_MAX_TIMEOUTS must be an integer >= 1, got '$max_to'" >&2; exit 2; }
  local failed=() timeouts=0 skipped=() t0 elapsed rc
  local stems=()
  while IFS= read -r s; do stems+=("$s"); done < <(shard_stems "$k" "$n")
  local i
  for ((i = 0; i < ${#stems[@]}; i++)); do
    s="${stems[$i]}"
    t0=$SECONDS
    rc=0
    run_limited "$limit" cargo test -p kubeclaw-coordinator --test "$s" || rc=$?
    elapsed=$((SECONDS - t0))
    echo "ci.sh: test binary $s finished in ${elapsed}s (exit $rc)" >&2
    # 124: timeout's own status; 137: the KILL that follows an ignored TERM. Only count 137 as a timeout when the limit was reached.
    if [ "$rc" = 124 ] || { [ "$rc" = 137 ] && [ "$limit" != 0 ] && [ "$elapsed" -ge "$limit" ]; }; then
      echo "ci.sh: test binary $s TIMED OUT after ${limit}s and was killed" >&2
      printf 'test binary %s timed out after %ss and was killed (hang)\n' "$s" "$limit" | ci_annotate_if_actions
      failed+=("$s")
      timeouts=$((timeouts + 1))
      if [ "$timeouts" -ge "$max_to" ] && [ $((i + 1)) -lt "${#stems[@]}" ]; then
        skipped=("${stems[@]:$((i + 1))}")
        echo "ci.sh: shard $k/$n cut short after $timeouts timeouts; not run: ${skipped[*]}" >&2
        printf 'shard %s/%s cut short after %s timed-out test binaries; %s binaries not run: %s\n' "$k" "$n" "$timeouts" "${#skipped[@]}" "${skipped[*]}" | ci_annotate_if_actions
        break
      fi
    elif [ "$rc" != 0 ]; then
      failed+=("$s")
    fi
  done
  if [ "${#failed[@]}" -gt 0 ]; then
    echo "ci.sh: failed test binaries: ${failed[*]}" >&2
    printf 'failed test binaries: %s\n' "${failed[*]}" | ci_annotate_if_actions
    return 1
  fi
}

# run_limited <seconds> <command...>: run under coreutils timeout, in its own process group; on expiry TERM goes to the whole
# group, then KILL 20 s later to whatever is left. Exit 124 (or 137) means the limit was hit. A limit of 0 disables it.
# timeout's setpgid means a signal sent to this script no longer reaches the tests, so timeout runs in the background and TERM and
# INT are forwarded to it (as TERM: a non-interactive shell starts background jobs with INT ignored); the script then exits.
run_limited() {
  local secs="$1"; shift
  echo "+ timeout $secs $*" >&2
  if [ "$secs" = 0 ]; then "$@"; return; fi
  local pid rc got=0
  timeout -k "${CI_IT_KILL_GRACE:-20}" "$secs" "$@" &
  pid=$!
  trap 'got=143; kill -TERM "$pid" 2>/dev/null' TERM
  trap 'got=130; kill -TERM "$pid" 2>/dev/null' INT
  wait "$pid"; rc=$?
  # wait returns early (status > 128) when a trapped signal arrives; keep waiting until the child is really gone
  while kill -0 "$pid" 2>/dev/null; do wait "$pid"; rc=$?; done
  trap 'exit 130' INT
  trap 'exit 143' TERM
  [ "$got" = 0 ] || exit "$got"
  return "$rc"
}

# ---------------------------------------------------------------- lint
# fmt_relative <root>: stdin is the path list `cargo fmt -- --check -l` printed (canonical, absolute paths); stdout the same
# paths relative to <root>. <root> is canonicalised first (it may be reached through a symlink). A path that is not under
# <root> is an error (reported on stderr, exit 1), never silently dropped: dropping it would make the file count as clean.
fmt_relative() {
  local root line rc=0
  root="$(cd "$1" && pwd -P)" || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    if [[ "$line" == "$root/"* ]]; then
      printf '%s\n' "${line#"$root/"}"
    else
      echo "fmt: ERROR: cargo fmt printed a path outside the repository root $root: $line" >&2
      rc=1
    fi
  done
  return $rc
}

# fmt_classify <exit status> <stdout file> <stderr file> <label>: whether one `cargo fmt --all -- --check -l` run is usable.
# Observed (rustfmt 1.98.1, a scratch crate): clean -> exit 0, nothing printed; files differ -> exit 1, the paths on stdout,
# stderr empty; a file that does not parse or a missing module -> exit 1, stdout EMPTY (the paths of the other unformatted
# files are not printed either) and `error: ..` / `Error writing files: ..` on stderr. So exit 1 means "differences" only
# with paths on stdout and no error on stderr; anything else fails, with stderr shown.
fmt_classify() {
  local rc="$1" out="$2" err="$3" label="$4"
  if grep -qi 'error' "$err"; then
    echo "fmt: ERROR: cargo fmt failed in $label (exit $rc):"; sed 's/^/  /' "$err"; return 1
  fi
  case "$rc" in
    0) return 0 ;;
    1) if [ -s "$out" ]; then return 0; fi
       echo "fmt: ERROR: cargo fmt exited 1 in $label but listed no file:"; sed 's/^/  /' "$err"; return 1 ;;
    *) echo "fmt: ERROR: cargo fmt exited $rc in $label:"; sed 's/^/  /' "$err"; return 1 ;;
  esac
}

# Repo-relative, sorted, unique list of rustfmt-unclean files in both workspaces. Fails (after printing why) when either
# cargo fmt run errored, so a parse error never counts as clean.
fmt_unclean() {
  local d out err all rc=0 frc
  ci_mktemp; out="$REPLY"; ci_mktemp; err="$REPLY"; ci_mktemp; all="$REPLY"
  for d in . e2e; do
    frc=0
    (cd "$d" && cargo fmt --all -- --check -l) > "$out" 2> "$err" || frc=$?
    fmt_classify "$frc" "$out" "$err" "$( [ "$d" = . ] && echo 'the root workspace' || echo "$d/")" >&2 || rc=1
    cat "$out" >> "$all"
  done
  if [ "$rc" = 0 ]; then
    fmt_relative "$ROOT" < "$all" | LC_ALL=C sort -u || rc=1
  fi
  rm -f "$out" "$err" "$all"
  return $rc
}

baseline_lines() { grep -v '^[[:space:]]*#' "$1" | grep -v '^[[:space:]]*$' || true; }

lint_fmt() { # the formatting ratchet (check only; lint_update writes the baseline)
  echo "+ cargo fmt --all -- --check -l   (root and e2e/ workspaces)" >&2
  local cur base new gone rc=0
  ci_mktemp; cur="$REPLY"
  if ! fmt_unclean > "$cur"; then
    echo "fmt: ERROR: the list of unformatted files could not be computed (see above); the ratchet was not checked"
    return 1
  fi
  ci_mktemp; base="$REPLY"; baseline_lines "$FMT_BASELINE" | LC_ALL=C sort -u > "$base"
  new="$(LC_ALL=C comm -13 "$base" "$cur")"
  gone="$(LC_ALL=C comm -23 "$base" "$cur")"
  if [ -n "$gone" ]; then
    echo "fmt: WARNING: $(echo "$gone" | wc -l) baseline file(s) are now clean or gone; run scripts/ci.sh lint --update to shrink the baseline:"
    echo "$gone" | sed 's/^/  /'
  fi
  if [ -n "$new" ]; then
    echo "fmt: ERROR: $(echo "$new" | wc -l) file(s) are not rustfmt-clean and not in $FMT_BASELINE:"
    echo "$new" | sed 's/^/  /'
    echo "format just those files with:"
    echo "  rustfmt --edition 2021 $(echo "$new" | tr '\n' ' ')"
    echo "(use the edition of the owning crate; or: cargo fmt --all and then revert the unrelated files)"
    rc=1
  else
    echo "fmt: ok ($(wc -l < "$cur") unformatted files, all in the baseline)"
  fi
  return $rc
}

# Clippy ratchet. Counting rule: every `compiler-message` with level "warning" and a lint code, from the root workspace
# (`cargo clippy --workspace --all-targets`) and from e2e/ (`cargo clippy --tests`, compile only), counted per lint name.
# The same diagnostic is reported once per target that compiles the file (a lib and its unit-test target, or every e2e test
# binary that does `mod support;`), so diagnostics are de-duplicated on (lint, repo-relative file, line, column, message)
# of the primary span (the call site for a macro defined outside the repo) before counting. Diagnostics without a lint code (rustc's "N warnings emitted" summaries) are ignored.
CLIPPY_PY='
import json, os, sys, collections
mode, baseline, root = sys.argv[1], sys.argv[2], sys.argv[3]
files = sys.argv[4:]          # "<dir-relative-to-root>=<json file>"
seen, counts, where, errors = set(), collections.Counter(), collections.defaultdict(list), []
for spec in files:
    d, path = spec.split("=", 1)
    for line in open(path, errors="replace"):
        try: m = json.loads(line)
        except ValueError: continue
        if m.get("reason") != "compiler-message": continue
        msg = m["message"]; lvl = msg.get("level")
        spans = [s for s in msg.get("spans", []) if s.get("is_primary")]
        loc = "?"
        if spans:
            s = spans[0]
            while s["file_name"].startswith("/") and s.get("expansion"):
                s = s["expansion"]["span"]      # a macro from outside the repo: report the call site
            rel = os.path.normpath(os.path.join(d, s["file_name"]))
            loc = "%s:%d:%d" % (rel, s["line_start"], s["column_start"])
        if lvl in ("error", "error: internal compiler error"):
            errors.append("%s: %s" % (loc, msg.get("rendered", msg["message"]).strip().splitlines()[0]))
            continue
        if lvl != "warning" or not msg.get("code"): continue
        code = msg["code"]["code"]
        key = (code, loc, msg["message"])
        if key in seen: continue
        seen.add(key); counts[code] += 1; where[code].append(loc)
cur = sorted(counts.items())
if mode == "update":
    if errors:
        for e in errors[:20]:
            print("clippy: ERROR (compile/deny-level): " + e)
        print("clippy: REFUSED: compile errors; the baseline is not rewritten")
        sys.exit(1)
    with open(baseline, "w") as f:
        f.write("# Clippy warning counts per lint: `<lint name> <count>`, sorted. Root workspace (--workspace --all-targets) plus e2e/ (--tests),\n")
        f.write("# de-duplicated per (lint, file, line, column, message). The clippy ratchet (scripts/ci.sh lint) fails for a higher count or a\n")
        f.write("# lint not listed here and warns for a lower count. This file should only ever shrink: fix warnings, then scripts/ci.sh lint --update.\n")
        for k, v in cur: f.write("%s %d\n" % (k, v))
    print("clippy: new baseline computed, %d lints, %d warnings in total" % (len(cur), sum(counts.values())))
    sys.exit(0)
base = {}
for line in open(baseline):
    line = line.strip()
    if not line or line.startswith("#"): continue
    k, v = line.rsplit(None, 1); base[k] = int(v)
rc = 0
for e in errors[:20]:
    print("clippy: ERROR (compile/deny-level): " + e); rc = 1
for k, v in cur:
    b = base.get(k, 0)
    if v > b:
        rc = 1
        print("clippy: ERROR: lint %s: baseline %d, now %d (e.g. %s)" % (k, b, v, "; ".join(where[k][:5])))
for k, b in sorted(base.items()):
    v = counts.get(k, 0)
    if v < b:
        print("clippy: WARNING: lint %s dropped from %d to %d; run scripts/ci.sh lint --update to shrink the baseline" % (k, b, v))
if rc == 0:
    print("clippy: ok (%d lints, %d warnings; none above the baseline)" % (len(cur), sum(counts.values())))
sys.exit(rc)
'

# clippy_collect <root json> <e2e json>: runs clippy in both workspaces; exit 1 (after saying so) when either cargo failed.
clippy_collect() {
  local rc_root=0 rc_e2e=0
  echo "+ cargo clippy --workspace --all-targets --message-format=json" >&2
  cargo clippy --workspace --all-targets --message-format=json > "$1" || rc_root=$?
  echo "+ (cd e2e && cargo clippy --tests --message-format=json)   # compile only, no cluster" >&2
  (cd e2e && cargo clippy --tests --message-format=json) > "$2" || rc_e2e=$?
  if [ "$rc_root" != 0 ] || [ "$rc_e2e" != 0 ]; then
    echo "clippy: ERROR: cargo clippy failed (root exit $rc_root, e2e exit $rc_e2e)"
    return 1
  fi
}

lint_clippy() { # the clippy ratchet (check only)
  local out_root out_e2e rc=0
  ci_mktemp; out_root="$REPLY"; ci_mktemp; out_e2e="$REPLY"
  clippy_collect "$out_root" "$out_e2e" || rc=1
  python3 -I -c "$CLIPPY_PY" check "$CLIPPY_BASELINE" "$ROOT" ".=$out_root" "e2e=$out_e2e" || rc=1
  return $rc
}

# lint --update: rewrites both baselines, or neither. Refused when cargo fmt or cargo clippy failed in either workspace
# (a failed run would write an empty or partial list). Each baseline is written to a temp file next to it and moved into
# place only when both are complete.
lint_update() {
  local cur out_root out_e2e new_fmt new_clippy ok=1
  echo "+ cargo fmt --all -- --check -l   (root and e2e/ workspaces)" >&2
  ci_mktemp; cur="$REPLY"
  fmt_unclean > "$cur" || ok=0
  ci_mktemp; out_root="$REPLY"; ci_mktemp; out_e2e="$REPLY"
  clippy_collect "$out_root" "$out_e2e" || ok=0
  if [ "$ok" != 1 ]; then
    echo "lint --update: REFUSED: cargo fmt or cargo clippy failed (see above); $FMT_BASELINE and $CLIPPY_BASELINE are unchanged"
    return 1
  fi
  ci_mktemp "$(dirname "$FMT_BASELINE")/.fmt-baseline.XXXXXX"; new_fmt="$REPLY"
  ci_mktemp "$(dirname "$CLIPPY_BASELINE")/.clippy-baseline.XXXXXX"; new_clippy="$REPLY"
  {
    echo "# Files that are not rustfmt-clean (cargo fmt --all -- --check -l, root and e2e/ workspaces), one repo-relative path per line."
    echo "# The formatting ratchet (scripts/ci.sh lint) fails for an unclean file NOT listed here and warns when a listed file is clean."
    echo "# This list should only ever shrink: format a file, then run scripts/ci.sh lint --update. Never add to it by hand."
    cat "$cur"
  } > "$new_fmt"
  if ! python3 -I -c "$CLIPPY_PY" update "$new_clippy" "$ROOT" ".=$out_root" "e2e=$out_e2e"; then
    echo "lint --update: REFUSED; $FMT_BASELINE and $CLIPPY_BASELINE are unchanged"
    return 1
  fi
  chmod 0644 "$new_fmt" "$new_clippy"
  mv -f "$new_fmt" "$FMT_BASELINE"
  mv -f "$new_clippy" "$CLIPPY_BASELINE"
  echo "fmt: baseline rewritten, $(wc -l < "$cur") unformatted files"
  echo "clippy: baseline rewritten ($CLIPPY_BASELINE)"
}

job_lint() {
  case "${1:-}" in
    "")
      local rc=0
      lint_fmt || rc=1
      lint_clippy || rc=1
      return $rc ;;
    --update) lint_update ;;
    *) echo "ci.sh: lint takes only --update" >&2; exit 2 ;;
  esac
}

# ---------------------------------------------------------------- tests
job_test_core() {
  # scripts/test.sh adds --no-fail-fast and serialises suites with flock; it does not source this file.
  run scripts/test.sh --workspace --exclude kubeclaw-coordinator
  # The capability SDK's feature-gated tests (fetch, mint) only compile with the features on; the workspace run above unifies
  # them through the broker, this run is the SDK in isolation (docs/specs/2026-12-01-v2-extension-sdk.md section 11).
  run scripts/test.sh -p kubeclaw-capability-sdk --all-features
}

job_test_coordinator_lib() {
  run scripts/test.sh -p kubeclaw-coordinator --lib --bins
}

job_docs() {
  command -v kubectl >/dev/null 2>&1 || {
    echo "ci.sh docs: kubectl is not on PATH. The e2e render tests run \`kubectl kustomize\` (no cluster needed, but the binary is)." >&2
    exit 1
  }
  command -v helm >/dev/null 2>&1 || {
    echo "ci.sh docs: helm is not on PATH. scripts/tests/chart_test.sh renders the chart (install the pinned version: scripts/install-helm.sh ~/.local/bin)." >&2
    exit 1
  }
  python3 -I -c 'import yaml' >/dev/null 2>&1 || {
    echo "ci.sh docs: python3 has no PyYAML. scripts/tests/chart_test.sh compares object sets with it (apt-get install python3-yaml)." >&2
    exit 1
  }
  local flags=() s
  while IFS= read -r s; do flags+=(--test "$s"); done < <(docs_it_stems)
  [ "${#flags[@]}" -gt 0 ] || { echo "ci.sh docs: no $IT_DIR/docs_*.rs found" >&2; exit 1; }
  run cargo test --no-fail-fast -p kubeclaw-coordinator "${flags[@]}"

  # The cluster-free set. A kube context that cannot exist and an empty kubeconfig make a stray cluster call fail loudly
  # instead of reaching a real cluster. Default test threads: every binary is its own process and the set was proven green that
  # way (gate.sh runs one file at a time with --test-threads=1 because its CLUSTER files share one namespace; these do not).
  flags=()
  while IFS= read -r s; do flags+=(--test "$s"); done < <(grep -v '^[[:space:]]*#' e2e/gate/no-cluster.txt | grep -v '^[[:space:]]*$')
  local kc; ci_mktemp; kc="$REPLY"
  echo "+ (cd e2e && KUBECONFIG=<empty> KUBECLAW_E2E_PROFILE=no-cluster cargo test --no-fail-fast <${#flags[@]} words: --test <stem> for every stem of e2e/gate/no-cluster.txt>)" >&2
  (cd e2e && KUBECONFIG="$kc" KUBECLAW_E2E_PROFILE=no-cluster cargo test --no-fail-fast "${flags[@]}") || return 1

  run scripts/tests/release_test.sh
  run scripts/tests/ci_test.sh
  run scripts/tests/ci_images_test.sh
  run scripts/tests/quickstart_test.sh
  run env KUBECLAW_REQUIRE_HELM=1 scripts/tests/chart_test.sh
}

job_backup_scripts() {
  echo "+ REQUIRE_DOCKER=1 scripts/tests/postgres_backup_test.sh" >&2
  REQUIRE_DOCKER=1 scripts/tests/postgres_backup_test.sh
}

job_packaging() {
  echo "+ scripts/check-packaging.sh" >&2
  scripts/check-packaging.sh
}

# The only job that needs docker for Envoy. Image pin: crates/broker/src/envoy/testkit.rs (KUBECLAW_ENVOY_IMAGE overrides it).
ENVOY_IMAGE="${KUBECLAW_ENVOY_IMAGE:-envoyproxy/envoy:distroless-v1.40.2}"

job_conformance_envoy() {
  command -v docker >/dev/null 2>&1 || { echo "ci.sh: conformance-envoy needs docker on PATH (the Envoy tests never skip)" >&2; exit 1; }
  docker info >/dev/null 2>&1 || { echo "ci.sh: conformance-envoy needs a running docker daemon (docker info failed)" >&2; exit 1; }
  docker image inspect "$ENVOY_IMAGE" >/dev/null 2>&1 || run docker pull "$ENVOY_IMAGE"
  run scripts/test.sh -p kubeclaw-broker --test envoy_acceptance --test envoy_config_lint -- --ignored --test-threads=1
  run scripts/test.sh -p kubeclaw-conformance-egress --test envoy_plane --test envoy_carries -- --ignored --test-threads=1
}

# ---------------------------------------------------------------- failure annotations
# GitHub shows `::error::` lines as annotations on the run page, readable without signing in (the logs are not). On a failing job
# (GITHUB_ACTIONS=true only) the script runs itself once more with its output teed to a file, then prints a handful of annotations
# carrying the cause: the exit status, `test result: FAILED` lines, the failed test names, the first panics, compile errors, an
# out-of-memory kill, and the memory and disk state. At most 8 annotations, each cut to 400 characters.
ci_esc() { # ci_esc: stdin to one workflow-command line (ANSI colour codes dropped, %, CR and LF escaped), cut to 400 characters
  awk '{ gsub(/\r/, ""); gsub(/\033\[[0-9;]*m/, ""); gsub(/%/, "%25"); printf "%s%s", (NR > 1 ? "%0A" : ""), $0 }' | cut -c1-400
}
ci_annotate() { # ci_annotate <message-on-stdin>: prints one ::error:: line unless stdin is empty
  local m; m="$(ci_esc)"
  [ -z "$m" ] || printf '::error::%s\n' "$m"
}
ci_annotate_if_actions() { # like ci_annotate, but only with GITHUB_ACTIONS=true (a timed-out binary is named at once)
  if [ "${GITHUB_ACTIONS:-}" = true ]; then ci_annotate; else cat >/dev/null; fi
}
ci_annotate_failure() { # ci_annotate_failure <log file> <exit status> <what was run>
  local log="$1" rc="$2" what="$3" names
  set +e +o pipefail # a grep without a match must not end the summary
  printf 'ci.sh %s failed with exit status %s\n' "$what" "$rc" | ci_annotate
  grep -a 'test result: FAILED' "$log" | head -n 2 | ci_annotate
  names="$(grep -a '^test .* \.\.\. FAILED$' "$log" | sed -e 's/^test //' -e 's/ \.\.\. FAILED$//' | head -n 10 | paste -sd ' ' -)"
  [ -z "$names" ] || printf 'failed tests: %s\n' "$names" | ci_annotate
  grep -a -A1 'panicked at' "$log" | grep -av '^--$' | head -n 4 | ci_annotate
  grep -aE '^error(\[E[0-9]+\])?:|signal: 9|SIGKILL|No space left' "$log" | head -n 3 | ci_annotate
  { free -m 2>/dev/null | head -n 2; } | ci_annotate
  df -h . 2>/dev/null | ci_annotate
  return 0
}

# ---------------------------------------------------------------- dispatch
# Sourced (scripts/tests/ci_test.sh does, in a subshell, to test the helper functions without cargo): define, do not run.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then return 0; fi
[ $# -ge 1 ] || { usage >&2; exit 2; }
if [ "${GITHUB_ACTIONS:-}" = true ] && [ -z "${CI_SH_TEEING:-}" ]; then
  case "$1" in --help|-h|--list) ;; *)
    ci_mktemp; log="$REPLY"
    rc=0
    CI_SH_TEEING=1 "$0" "$@" 2>&1 | tee "$log" || rc="${PIPESTATUS[0]}"
    [ "$rc" = 0 ] || ci_annotate_failure "$log" "$rc" "$*"
    exit "$rc" ;;
  esac
fi
job="$1"; shift
case "$job" in
  --help|-h) usage ;;
  --list) printf '%s\n' "${JOBS[@]}" ;;
  lint) job_lint "$@" ;;
  test-core) job_test_core ;;
  test-coordinator-lib) job_test_coordinator_lib ;;
  test-coordinator-it) job_test_coordinator_it "$@" ;;
  docs) job_docs ;;
  backup-scripts) job_backup_scripts ;;
  packaging) job_packaging ;;
  conformance-envoy) job_conformance_envoy ;;
  *) unknown "$job" ;;
esac
