#!/usr/bin/env bash
# e2e/gate.sh -- the tiered e2e gate runner (docs/specs/2026-10-27-v2-test-speed.md section 4).
#
#   e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier full
#   e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier smoke
#   e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier affected <base-ref>
#   e2e/gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier files <stem>...
#
# On a host kernel without the iptables statistic match the replica_* and ha_* files are dropped and named, not failed
# (KERNEL FILTER below; KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 runs them).
# No-cluster files (e2e/gate/no-cluster.txt) run in a BACKGROUND section concurrently with the cluster section (no probe, no load
# check, no port-forward reaping: they never use a cluster, so they have nothing to reap and must not reap the cluster file's forwards).
# The two sections never share a record file: the no-cluster one appends to ${OUT}/summary.nocluster.part and gate.sh merges it into
# summary.txt after waiting for it (a leftover part from a SIGKILLed run is merged at the next start), so lines never interleave.
# The background section is stopped (its process group TERMed, then KILLed after a 2 s grace) and its part merged on every exit path (incl. Ctrl-C/TERM). Cluster files run one at a time in name order
# after a readiness probe (apiserver /readyz + broker and coordinator Available, up to 10 min; before the first one, a cluster
# with no broker-signing-key Secret is seeded by examples/seed_signing_key.rs, see seed_if_unseeded) and ONE load sample (loadavg above
# GATE_MAX_LOAD, default 16, polls every 30 s up to 20 min, then proceeds). A failed cluster file is classified NO_RESULT (no libtest
# `test result:` line: build failure or missing tool; not retried), OUTAGE (cluster not ready right after the failure; retried, 3
# attempts), FLAKY_LOAD (failed with end-of-file load above GATE_MAX_LOAD, passed on its one retry) or REAL_FAIL. When a cluster file is
# NOT_READY the remaining cluster files are marked NOT_READY at once and the run ends (re-run with --resume). --resume DIR re-runs the
# same selection and skips every file whose last summary line is ok or FLAKY_LOAD (survives a 2 h shell cap). --dry-run prints the
# selection; its changed paths come from GATE_CHANGED_PATHS (newline separated) when set, else the diff of the working tree against
# `git merge-base <base-ref> HEAD` (no rename detection) plus untracked files. The exit status is 0 only when every selected file is ok.
# RETRIES RERUN ONLY WHAT FAILED. A retry (OUTAGE, or the FLAKY_LOAD retry) of a cluster file runs
# `cargo test --test <stem> -- --test-threads=1 --exact <failed test>...` with the names from the `test <name> ... FAILED` lines of the
# attempt's log. The whole file is rerun instead when (1) the stem is in e2e/gate/whole-file-retry.txt (files with a `zz_` teardown or
# ordered tests: the owner files secret_backends and capability_user_credentials, every capability_* namespace teardown, ...; a drift
# test pins that every file with a `fn zz_` is listed), (2) no names parse, or the number of parsed names differs from the `failed`
# count of the `test result:` line (a panic or abort outside a test, a name that did not print), or (3) the partial rerun did not run
# exactly the named tests (a renamed test: it would pass vacuously). COUNTS: a file's totals come from its final attempt, and a partial
# attempt's record is MERGED: passed = (passed so far by earlier attempts that stay passed) + passed of the rerun, failed = the rerun's
# failures, ignored = the whole-file attempt's ignored (a --exact filter hides ignored tests). The record carries `retry=partial`, so
# gate/refresh-baseline.sh can add the earlier attempts' seconds back. Each attempt is still its own log: <stem>.<n>.log.
# A test that depends on an earlier non-zz_ test of its file can fail when retried alone; that errs on the safe side (a false failure,
# never a false pass), and the file's owner can list it in gate/whole-file-retry.txt.
# Every kubectl call is pinned to the harness context (harness-lib.sh); this script never switches the current-context.
# Port-forwards: the harness records every `kubectl port-forward` a test starts in port-forward.pids. One cluster file runs at a time, so after each
# cluster file (and once before the first, and on every exit path incl. Ctrl-C/TERM) harness_stop_port_forwards reaps what is still recorded.
# Concurrent ad-hoc e2e runs on the same uid and kube context are therefore UNSUPPORTED: the gate kills their recorded port-forwards.
# SEVERAL GATES AT ONCE (sharding) are supported when each has its own KUBECLAW_E2E_PROFILE (cluster) and its own --out: the PID file
# dir (harness-lib RUN_DIR), the kubectl context, the namespace and the default --out dir (named by profile and pid) are per profile,
# and the reap kills only forwards whose command line carries its own --context. Two gates on ONE --out/--resume dir are refused
# (flock on ${OUT}/.gate.lock). The load check is HOST-wide: N parallel gates see each other's load, so a shard wrapper must raise
# GATE_MAX_LOAD (about N times the single-gate 16, or 0 to disable it and the FLAKY_LOAD classification); otherwise every gate waits up to
# 20 min per cluster file (it never deadlocks: the wait is bounded) and failures are misread as load flakes.
# --dry-run exits before anything runs and never reaps (harness-lib's dry_run/do_destructive would only print, too).
# No `set -e` (unlike the sibling scripts) on purpose: a failing test file must not stop the run; every status is checked explicitly.
set -uo pipefail
set -f   # token lists from the map are expanded unquoted; they must never glob against the cwd
umask 077   # the output directory holds full test logs
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "${SCRIPT_DIR}/harness-lib.sh"   # PROFILE, NAMESPACE and the context-pinned kubectl()

TESTS_DIR="${SCRIPT_DIR}/tests"
GATE_DIR="${SCRIPT_DIR}/gate"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
GATE_MAX_LOAD="${GATE_MAX_LOAD:-16}"
LOADAVG_FILE="${GATE_LOADAVG_FILE:-/proc/loadavg}"
if [ "${GATE_TEST_FAST:-}" = 1 ]; then
  READY_TIMEOUT=3; READY_POLL=1; LOAD_TIMEOUT=3; LOAD_POLL=1
else
  READY_TIMEOUT=600; READY_POLL=5; LOAD_TIMEOUT=1200; LOAD_POLL=30
fi
MAX_ATTEMPTS=3

usage() {
  echo "usage: gate.sh [--dry-run] [--out DIR] [--resume DIR] --tier full|smoke|affected <base-ref>|files <stem>..." >&2
  exit 2
}

DRY=0; OUT=""; RESUME=""; TIER=""; TIER_ARGS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --dry-run) DRY=1; shift ;;
    --out) [ $# -ge 2 ] || usage; OUT="$2"; shift 2 ;;
    --resume) [ $# -ge 2 ] || usage; RESUME="$2"; shift 2 ;;
    --tier) [ $# -ge 2 ] || usage; TIER="$2"; shift 2; TIER_ARGS=("$@"); break ;;
    *) usage ;;
  esac
done
[ -z "$OUT" ] || [ -z "$RESUME" ] || { echo "gate: --out and --resume are mutually exclusive (--resume reuses its own directory)" >&2; exit 2; }
case "$TIER" in
  full|smoke) [ ${#TIER_ARGS[@]} -eq 0 ] || usage ;;
  affected) [ ${#TIER_ARGS[@]} -eq 1 ] || usage ;;
  files) [ ${#TIER_ARGS[@]} -ge 1 ] || usage ;;
  *) usage ;;
esac

# ---------- selection ----------
list_file() { grep -vE '^[[:space:]]*(#|$)' "$1" | awk '{print $1}' | sort -u; }
all_stems() { ( set +f; cd "${TESTS_DIR}" && for f in *.rs; do echo "${f%.rs}"; done ) | sort -u; }
NOCLUSTER="$(list_file "${GATE_DIR}/no-cluster.txt")"
SMOKE="$(list_file "${GATE_DIR}/smoke.txt")"
ALL="$(all_stems)"
CLUSTER_ALL="$(comm -23 <(echo "$ALL") <(echo "$NOCLUSTER"))"
# PROFILE FILTER on the cluster files (the plan's HA decision 16): `ha_*` run only on the HA profile (KUBECLAW_E2E_COORDINATOR_REPLICAS=3),
# and the shard-1-only stems (gate/shard1-only.txt: files that reach a host fixture) are dropped on a fixture-less profile
# (KUBECLAW_E2E_HOST_FIXTURES=0). Both lists are built from the stems of existing files, so a drop can never name an unknown stem. The
# dropped stems are named in the selection output ("dropped ...") and a `--tier files` request for one is refused, never silently emptied.
# THE HA GATE RUN (HA-D28): the HA profile is KUBECLAW_E2E_COORDINATOR_REPLICAS=3 on the fixture-less profile `kubeclaw-e2e-2` (it
# applies e2e/manifests-ha; INSTALL "Running several coordinators (active mode)" describes the setting it exercises). It REPLACES shard 2
# of the sharded gate while it runs: a fourth cluster does not fit the host, so the cluster of shard 2 serves as the HA profile for the
# run and is not available as an ordinary shard meanwhile. Being fixture-less (KUBECLAW_E2E_HOST_FIXTURES=0) it drops the shard-1-only
# stems and names them in the "dropped (fixture-less profile ...)" line of the selection output. On that profile `ha_*` are selected,
# and the stems of gate/single-coordinator.txt are dropped and named in the "dropped (HA profile ...)" line: the files that need one
# single-mode coordinator (singleton_lock, restart_recovery, graceful_shutdown) and the `replica_*` stems (the two-replica smoke tests
# of R3 to R10, written for e2e/manifests-replicas, which switch the profile themselves).
# `ha_strategy_switch` no longer depends on the HA profile (it works in a scratch namespace since its rewrite); it stays HA-only on
# purpose, so the HA suite runs as one set on the one profile meant for it.
DROPPED_HA=""; DROPPED_FIX=""; DROPPED_SINGLE=""
if [ "${HARNESS_COORDINATOR_REPLICAS}" != 3 ]; then
  DROPPED_HA="$(grep '^ha_' <<<"$CLUSTER_ALL" || true)"
else
  DROPPED_SINGLE="$(comm -12 <(list_file "${GATE_DIR}/single-coordinator.txt") <(echo "$CLUSTER_ALL"))"
fi
if [ "${HARNESS_HOST_FIXTURES}" = 0 ]; then
  DROPPED_FIX="$(comm -12 <(list_file "${GATE_DIR}/shard1-only.txt") <(echo "$CLUSTER_ALL"))"
fi
DROPPED="$(printf '%s\n%s\n%s\n' "$DROPPED_HA" "$DROPPED_FIX" "$DROPPED_SINGLE" | grep -v '^$' | sort -u || true)"
if [ -n "$DROPPED" ]; then CLUSTER_ALL="$(comm -23 <(echo "$CLUSTER_ALL") <(echo "$DROPPED"))"; fi
# KERNEL FILTER: the `replica_*` files switch the profile to two active coordinators (support::replicas::ensure_active_replicas) and
# the `ha_*` files run on three; both need the node kernel's iptables statistic match (kube-proxy balances a Service's ready
# endpoints with it; e2e/cilium-kernel-compat.sh). When any of them is still in the profile's set, the gate asks ONCE, before
# selecting, with `cilium-kernel-compat.sh --check-statistic-host` (a throwaway `--network none` kicbase container on the host
# kernel, which the docker driver's nodes share; no cluster is touched, so --dry-run asks too). On a kernel without the match they
# are DROPPED, not failed, and named in the selection output and the totals ("dropped (node kernel lacks the iptables statistic
# match; ...)"); a probe that cannot answer drops them the same way with its own reason, and a `--tier files` request for one is
# refused. On the HA profile (KUBECLAW_E2E_COORDINATOR_REPLICAS=3) the gate always asks and, on such a kernel, exits 2 with the
# same reason instead: cluster-up.sh refuses that profile there, so none of its files could run against it. KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 skips the probe and runs them as before (on such a kernel their Service routing
# is unreliable). GATE_STATISTIC_MATCH=present|missing|unknown replaces the probe's answer (the selection tests use it).
DROPPED_STAT=""; STAT_REASON=""
STAT_CANDIDATES="$(grep -E '^(replica|ha)_' <<<"$CLUSTER_ALL" || true)"
if [ "$TIER" = files ] && [ -n "$STAT_CANDIDATES" ]; then
  STAT_CANDIDATES="$(comm -12 <(echo "$STAT_CANDIDATES") <(printf '%s\n' "${TIER_ARGS[@]}" | sort -u))"
fi
if { [ -n "$STAT_CANDIDATES" ] || [ "${HARNESS_COORDINATOR_REPLICAS}" = 3 ]; } && [ "${KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC:-0}" != 1 ]; then
  case "${GATE_STATISTIC_MATCH:-}" in
    "") stat_rc=0
        KUBECLAW_E2E_COORDINATOR_REPLICAS=2 KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=0 \
          "${SCRIPT_DIR}/cilium-kernel-compat.sh" --check-statistic-host >/dev/null 2>&1 || stat_rc=$? ;;
    present) stat_rc=0 ;;
    missing) stat_rc=1 ;;
    unknown) stat_rc=3 ;;
    *) echo "gate: GATE_STATISTIC_MATCH='${GATE_STATISTIC_MATCH}' must be present, missing or unknown" >&2; exit 2 ;;
  esac
  case "$stat_rc" in
    0) ;;
    1) STAT_REASON="node kernel lacks the iptables statistic match" ;;
    3) STAT_REASON="could not probe the node kernel for the iptables statistic match" ;;
    4) STAT_REASON="no kicbase image is cached, so the node kernel's iptables statistic match could not be probed" ;;
    *) echo "gate: the iptables statistic probe (e2e/cilium-kernel-compat.sh --check-statistic-host) failed with exit ${stat_rc}" >&2; exit 2 ;;
  esac
  if [ -n "$STAT_REASON" ] && [ "${HARNESS_COORDINATOR_REPLICAS}" = 3 ]; then
    echo "gate: ${STAT_REASON}; the HA profile (KUBECLAW_E2E_COORDINATOR_REPLICAS=3) cannot be brought up here, so no file of it runs; set KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 to run them" >&2
    exit 2
  fi
  if [ -n "$STAT_REASON" ]; then
    DROPPED_STAT="$STAT_CANDIDATES"
    DROPPED="$(printf '%s\n%s\n' "$DROPPED" "$DROPPED_STAT" | grep -v '^$' | sort -u)"
    CLUSTER_ALL="$(comm -23 <(echo "$CLUSTER_ALL") <(echo "$DROPPED_STAT"))"
  fi
fi
STAT_DROP_LINE=""
[ -z "$DROPPED_STAT" ] || STAT_DROP_LINE="dropped (${STAT_REASON}; set KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 to run them): $(echo $DROPPED_STAT)"
SEL_NO=""; SEL_CLUSTER=""

is_stem() { grep -qxF -- "$1" <<<"$ALL"; }

# Changed paths against the merge base, renames reported as delete + add, untracked files included. Returns 2 on any git failure.
changed_paths() {
  if [ "$DRY" = 1 ] && [ -n "${GATE_CHANGED_PATHS+x}" ]; then
    printf '%s\n' "$GATE_CHANGED_PATHS"
    return 0
  fi
  local mb d u
  git -C "${REPO_ROOT}" rev-parse --verify --quiet "$1^{commit}" >/dev/null || { echo "gate: unknown base ref '$1'" >&2; return 2; }
  mb="$(git -C "${REPO_ROOT}" merge-base "$1" HEAD)" || { echo "gate: no merge base for '$1'" >&2; return 2; }
  d="$(git -C "${REPO_ROOT}" diff --name-only --no-renames "$mb")" || { echo "gate: git diff failed" >&2; return 2; }
  u="$(git -C "${REPO_ROOT}" ls-files --others --exclude-standard)" || { echo "gate: git ls-files failed" >&2; return 2; }
  printf '%s\n%s\n' "$d" "$u"
}

# Tokens for one path: every non-fallback rule that matches; the `~` fallbacks only when none did.
map_tokens_for() {
  local p="$1" glob rest matched=0 out=""
  while read -r glob rest; do
    case "$glob" in ''|'#'*|'~'*) continue ;; esac
    # shellcheck disable=SC2053
    if [[ "$p" == $glob ]]; then matched=1; out+="${rest} "; fi
  done < "${GATE_DIR}/affected.map"
  if [ "$matched" -eq 0 ]; then
    while read -r glob rest; do
      case "$glob" in '~'*) glob="${glob#\~}" ;; *) continue ;; esac
      # shellcheck disable=SC2053
      if [[ "$p" == $glob ]]; then out+="${rest} "; fi
    done < "${GATE_DIR}/affected.map"
  fi
  echo "$out"
}

select_affected() {
  local p toks tok x full=0 smoke=0 sel="" changed
  changed="$(changed_paths "$1")" || exit 2
  while IFS= read -r p; do
    [ -n "$p" ] || continue
    toks="$(map_tokens_for "$p")"
    case "$p" in
      e2e/tests/support/*) ;;
      e2e/tests/*.rs)
        x="$(basename "$p" .rs)"
        if [ -f "${TESTS_DIR}/${x}.rs" ]; then toks+=" ${x}"; fi ;;
    esac
    if [ -z "${toks// /}" ]; then
      case "$p" in crates/*|reference/*|conformance/*|deploy/*|e2e/*) full=1; smoke=1 ;; esac
      continue
    fi
    for tok in $toks; do
      case "$tok" in
        @full) full=1; smoke=1 ;;
        @docs|@none) ;;
        @*) echo "gate: affected.map has the unknown token '$tok'" >&2; exit 2 ;;
        *) if ! is_stem "$tok"; then echo "gate: affected.map names '$tok', which is not a file in e2e/tests" >&2; exit 2; fi
           sel+="${tok}"$'\n'
           # editing a no-cluster file proves nothing about the cluster, so it does not pull in the smoke set
           grep -qxF -- "$tok" <<<"$NOCLUSTER" || smoke=1 ;;
      esac
    done
  done <<<"$changed"
  SEL_NO="$NOCLUSTER"
  if [ "$full" -eq 1 ]; then
    SEL_CLUSTER="$CLUSTER_ALL"
  else
    if [ "$smoke" -eq 1 ]; then sel+="${SMOKE}"$'\n'; fi
    SEL_CLUSTER="$(printf '%s' "$sel" | grep -v '^$' | sort -u | comm -12 - <(echo "$CLUSTER_ALL"))"
  fi
}

case "$TIER" in
  full) SEL_NO="$NOCLUSTER"; SEL_CLUSTER="$CLUSTER_ALL" ;;
  smoke) SEL_NO="$NOCLUSTER"; SEL_CLUSTER="$(printf '%s\n' "$SMOKE" | sort -u | comm -12 - <(echo "$CLUSTER_ALL"))" ;;
  affected) select_affected "${TIER_ARGS[0]}" ;;
  files)
    for s in "${TIER_ARGS[@]}"; do
      if ! is_stem "$s"; then echo "gate: unknown file '$s' (--tier files takes stems from e2e/tests, not paths)" >&2; exit 2; fi
      if grep -qxF -- "$s" <<<"$DROPPED_STAT"; then echo "gate: '$s' does not run here: ${STAT_REASON}; set KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 to run it" >&2; exit 2; fi
      if grep -qxF -- "$s" <<<"$DROPPED"; then echo "gate: '$s' does not run on this profile (ha_* need KUBECLAW_E2E_COORDINATOR_REPLICAS=3; gate/shard1-only.txt files need KUBECLAW_E2E_HOST_FIXTURES=1; gate/single-coordinator.txt files do not run with KUBECLAW_E2E_COORDINATOR_REPLICAS=3)" >&2; exit 2; fi
    done
    sorted="$(printf '%s\n' "${TIER_ARGS[@]}" | sort -u)"
    SEL_NO="$(comm -12 <(echo "$sorted") <(echo "$NOCLUSTER"))"
    SEL_CLUSTER="$(comm -12 <(echo "$sorted") <(echo "$CLUSTER_ALL"))" ;;
esac
SEL_NO="$(printf '%s\n' "$SEL_NO" | grep -v '^$' || true)"
SEL_CLUSTER="$(printf '%s\n' "$SEL_CLUSTER" | grep -v '^$' || true)"

print_selection() {
  echo "== no-cluster"
  [ -z "$SEL_NO" ] || echo "$SEL_NO"
  echo "== cluster"
  [ -z "$SEL_CLUSTER" ] || echo "$SEL_CLUSTER"
  [ -z "$DROPPED_HA" ] || echo "dropped (not the HA profile, KUBECLAW_E2E_COORDINATOR_REPLICAS=3): $(echo $DROPPED_HA)"
  [ -z "$DROPPED_FIX" ] || echo "dropped (fixture-less profile, KUBECLAW_E2E_HOST_FIXTURES=0; gate/shard1-only.txt): $(echo $DROPPED_FIX)"
  [ -z "$DROPPED_SINGLE" ] || echo "dropped (HA profile, KUBECLAW_E2E_COORDINATOR_REPLICAS=3; gate/single-coordinator.txt): $(echo $DROPPED_SINGLE)"
  [ -z "$STAT_DROP_LINE" ] || echo "$STAT_DROP_LINE"
  local n=0
  [ -z "$SEL_NO" ] || n=$((n + $(echo "$SEL_NO" | wc -l)))
  [ -z "$SEL_CLUSTER" ] || n=$((n + $(echo "$SEL_CLUSTER" | wc -l)))
  echo "selected ${n} files"
}
if [ "$DRY" = 1 ]; then print_selection; exit 0; fi

# ---------- run ----------
# Preflight: the real binaries (harness-lib wraps kubectl in a function, so `type -P`, not `command -v`).
command -v cargo >/dev/null 2>&1 || { echo "gate: cargo is not on PATH (export PATH=\$HOME/.cargo/bin:\$PATH)" >&2; exit 2; }
if [ -n "$SEL_CLUSTER" ] && [ -z "$(type -P kubectl)" ]; then echo "gate: kubectl is not on PATH but cluster files are selected" >&2; exit 2; fi
if [ -n "$RESUME" ]; then
  [ -d "$RESUME" ] || { echo "gate: --resume directory '$RESUME' does not exist" >&2; exit 2; }
  OUT="$RESUME"
else
  OUT="${OUT:-${TMPDIR:-/tmp}/kubeclaw-gate-${PROFILE}-$(date -u +%Y%m%dT%H%M%SZ)-$$}"
  mkdir -p "$OUT"
fi
touch "${OUT}/summary.txt"
# One gate per output directory (a second one would race on summary.txt and the logs).
if command -v flock >/dev/null 2>&1; then
  exec 9>"${OUT}/.gate.lock"
  flock -n 9 || { echo "gate: another gate is already using ${OUT}" >&2; exit 2; }
fi
# The no-cluster section appends to its own part file; summary.txt is written by the main shell only (see merge_nc_part).
NC_PART="${OUT}/summary.nocluster.part"
REC_FILE="${OUT}/summary.txt"
NC_PID=""
# A subshell: harness_stop_port_forwards `exit`s on an unsafe run dir, which must not end the gate from inside a file's bookkeeping.
reap_port_forwards() { ( harness_stop_port_forwards ) || true; }
merge_nc_part() {
  [ -s "$NC_PART" ] || { rm -f "$NC_PART"; return 0; }
  if [ -s "${OUT}/summary.txt" ] && [ -n "$(tail -c1 "${OUT}/summary.txt")" ]; then echo >> "${OUT}/summary.txt"; fi
  cat "$NC_PART" >> "${OUT}/summary.txt"
  if [ -n "$(tail -c1 "$NC_PART")" ]; then echo >> "${OUT}/summary.txt"; fi
  rm -f "$NC_PART"
}
# Every job (each cargo run, the no-cluster section) runs in its OWN process group (job control on around the spawn), so cleanup signals the
# whole group at once -- no process-tree walk, no race with forks, and it works even when the group leader already died (a terminal Ctrl-C
# reaches only the gate's own group, never the jobs). TERM, a short grace, then KILL for what ignores TERM. Idempotent.
kill_group() {
  [ -n "$1" ] || return 0
  local n=0
  kill -TERM -- "-$1" 2>/dev/null
  while kill -0 -- "-$1" 2>/dev/null && [ "$n" -lt 20 ]; do sleep 0.1 9>&-; n=$((n + 1)); done
  kill -KILL -- "-$1" 2>/dev/null
  wait "$1" 2>/dev/null
  return 0
}
CUR_PID=""; IN_NC=0
# run_job LOGFILE CMD...: CMD in the script dir, in its own process group, stdout+stderr to LOGFILE, no stdin and NOT the lock fd (a
# survivor must never hold the output-directory lock). The gate `wait`s on it, so INT/TERM act at once instead of after the file.
# Sets JOB_RC. Inside the no-cluster section (already a group of its own) the job stays in that group.
run_job() {
  local f="$1"; shift
  [ "$IN_NC" = 1 ] || set -m
  ( cd "${SCRIPT_DIR}" && exec "$@" ) >"$f" 2>&1 </dev/null 9>&- &
  CUR_PID=$!
  [ "$IN_NC" = 1 ] || set +m
  wait "$CUR_PID"; JOB_RC=$?
  CUR_PID=""
}
# an interruptible sleep that never holds the lock fd
nap() { sleep "$1" 9>&- & wait $!; }
cleanup() { kill_group "$CUR_PID"; kill_group "$NC_PID"; NC_PID=""; merge_nc_part; reap_port_forwards; }
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
merge_nc_part   # a part left by a SIGKILLed earlier run of this directory
reap_port_forwards
echo "gate output: ${OUT}"
print_selection

cluster_ready() {
  kubectl get --raw=/readyz >/dev/null 2>&1 || return 1
  kubectl -n "${NAMESPACE}" wait --for=condition=Available --timeout=5s deployment/broker deployment/coordinator >/dev/null 2>&1
}
wait_ready() {
  local deadline=$((SECONDS + READY_TIMEOUT))
  until cluster_ready; do
    [ "$SECONDS" -ge "$deadline" ] && return 1
    nap "$READY_POLL"
    seed_if_unseeded   # a no-op once settled; retries a seed check that an apiserver hiccup left undecided
  done
}
# On a cluster fresh from cluster-up.sh the broker-signing-key Secret does not exist yet (the first test binary seeds it), so the
# broker and coordinator can never become Available and wait_ready would mark every cluster file NOT_READY. Before the first
# cluster file only, and only when the apiserver answers and the Secret is reported NotFound (any other error is left to
# wait_ready), seed it with the tests' own bring-up (examples/seed_signing_key.rs -> support::adopt_or_bring_up). A failed seed
# is not a verdict: wait_ready still decides.
SEED_TRIED=0
seed_if_unseeded() {
  local err
  [ "$SEED_TRIED" = 0 ] || return 0
  # Only a definite answer settles it: a transient apiserver failure (readyz, or a timed-out GET under load) leaves
  # SEED_TRIED unset, so the next readiness poll (wait_ready) asks again instead of waiting out a broker that can never start.
  kubectl get --raw=/readyz >/dev/null 2>&1 || return 0
  if err="$(kubectl -n "${NAMESPACE}" get secret broker-signing-key -o name 2>&1 >/dev/null)"; then SEED_TRIED=1; return 0; fi
  case "$err" in *NotFound*) ;; *) return 0 ;; esac
  SEED_TRIED=1
  echo "gate: secret broker-signing-key not found (a fresh cluster): seeding it and bringing up broker + coordinator (log: ${OUT}/seed_signing_key.log)"
  run_job "${OUT}/seed_signing_key.log" cargo run --example seed_signing_key
  if [ "$JOB_RC" -eq 0 ]; then
    echo "gate: seeded broker-signing-key"
  else
    echo "gate: seeding broker-signing-key failed (see ${OUT}/seed_signing_key.log); the readiness probe decides" >&2
  fi
}
load1() { cut -d' ' -f1 "${LOADAVG_FILE}" 2>/dev/null || echo 0; }
load_over() { awk -v l="$1" -v m="${GATE_MAX_LOAD}" 'BEGIN { exit !(m + 0 > 0 && l + 0 > m + 0) }'; }
wait_quiet() {
  local deadline=$((SECONDS + LOAD_TIMEOUT))
  while load_over "$(load1)"; do
    [ "$SECONDS" -ge "$deadline" ] && return 0
    nap "$LOAD_POLL"
  done
}
sum_results() {
  awk '/^test result:/ { for (i = 1; i <= NF; i++) { if ($i == "passed;") p += $(i-1); if ($i == "failed;") f += $(i-1); if ($i == "ignored;") g += $(i-1) } }
       END { printf "%d %d %d", p, f, g }' "$1"
}
record() {
  # a torn tail (killed mid-write) must not glue onto the next record
  # (REC_FILE is summary.txt, or the part file inside the background no-cluster section; the optional 10th argument is " retry=partial")
  if [ -s "$REC_FILE" ] && [ -n "$(tail -c1 "$REC_FILE")" ]; then echo >> "$REC_FILE"; fi
  printf '%s %s attempt=%s secs=%s passed=%s failed=%s ignored=%s load_start=%s load_end=%s%s\n' "$@" >> "$REC_FILE"
  tail -n1 "$REC_FILE"
}
whole_file() { [ -f "${GATE_DIR}/whole-file-retry.txt" ] && list_file "${GATE_DIR}/whole-file-retry.txt" | grep -qxF -- "$1"; }
# Failed test names of one libtest log, one per line, in order, unique (`test a::b ... FAILED`, `test c - should panic ... FAILED`).
failed_names() { sed -n 's/^test \(.*\) \.\.\. FAILED$/\1/p' "$1" | sed 's/ - should panic$//' | awk '!seen[$0]++'; }
# Only complete records count (a torn last line makes its file re-run).
VALID_LINE='NF >= 9 && $3 ~ /^attempt=/'
last_status() { awk -v s="$1" "$VALID_LINE"' && $2 == s { st = $1 } END { print st }' "${OUT}/summary.txt"; }
NOT_READY_HIT=0

# Decide what the next attempt reruns; reads and sets run_stem's locals (bash dynamic scope): names, carry_p, carry_i. See the header.
plan_retry() {
  local parsed n
  names=(); carry_p=0; carry_i=0
  whole_file "$stem" && return 0
  parsed="$(failed_names "$log")"
  [ -n "$parsed" ] || return 0
  n="$(grep -c . <<<"$parsed")"
  [ "$n" -eq "$f" ] || return 0   # the log names fewer/more tests than the result line failed: an abort or an odd name
  mapfile -t names <<<"$parsed"
  carry_p=${counts%% *}; carry_i=${counts##* }
}

run_stem() {
  local stem="$1" kind="$2" attempt=0 flaky=0 n0 rc secs ls le counts log t0 status
  local names=() pre=() carry_p=0 carry_i=0 tag="" p f i
  n0="$(grep -c " ${stem} " "${OUT}/summary.txt" || true)"
  while [ "$attempt" -lt "$MAX_ATTEMPTS" ]; do
    attempt=$((attempt + 1))
    if [ "$kind" = cluster ]; then
      seed_if_unseeded
      if ! wait_ready; then
        record NOT_READY "$stem" "$((n0 + attempt))" 0 0 0 0 "$(load1)" "$(load1)"
        NOT_READY_HIT=1
        return
      fi
      wait_quiet
    fi
    ls="$(load1)"
    log="${OUT}/${stem}.$((n0 + attempt)).log"
    t0=$SECONDS
    # the background no-cluster files run niced with 2 build jobs: they must not add load that flakes the timing-sensitive cluster files
    pre=(); [ "$kind" = cluster ] || pre=(env CARGO_BUILD_JOBS=2 nice -n 19)
    if [ ${#names[@]} -gt 0 ]; then
      tag=" retry=partial"
      run_job "$log" "${pre[@]}" cargo test --test "$stem" -- --test-threads=1 --exact "${names[@]}"
    else
      tag=""
      run_job "$log" "${pre[@]}" cargo test --test "$stem" -- --test-threads=1
    fi
    rc=$JOB_RC
    # only a cluster file's forwards exist; the background no-cluster section must not reap the cluster file's
    [ "$kind" != cluster ] || reap_port_forwards
    secs=$((SECONDS - t0)); le="$(load1)"; counts="$(sum_results "$log")"
    read -r p f i <<<"$counts"
    if [ -n "$tag" ]; then
      if [ $((p + f)) -ne ${#names[@]} ]; then
        # the filter did not select exactly the named tests (renamed or duplicated): nothing proven, rerun the whole file
        echo "gate: ${stem}: partial rerun ran $((p + f)) tests for ${#names[@]} names; rerunning the whole file" >&2
        # an explicit record, so the cause is visible in summary.txt; the next attempt reruns the whole file
        record REAL_FAIL "$stem" "$((n0 + attempt))" "$secs" "$p" "$f" "$i" "$ls" "$le" " retry=partial-count-mismatch"
        names=(); carry_p=0; carry_i=0
        continue
      fi
      counts="$((p + carry_p)) ${f} ${carry_i}"   # earlier attempts' passes stay passed; --exact hides the ignored ones
    fi
    if [ "$rc" -eq 0 ]; then
      status=ok; [ "$flaky" -eq 1 ] && status=FLAKY_LOAD
      # shellcheck disable=SC2086
      record "$status" "$stem" "$((n0 + attempt))" "$secs" $counts "$ls" "$le" "$tag"
      return
    fi
    if ! grep -q '^test result:' "$log"; then
      # cargo never produced a libtest result: build failure or missing tool. Not retried, not a test verdict.
      record NO_RESULT "$stem" "$((n0 + attempt))" "$secs" 0 0 0 "$ls" "$le" "$tag"
      return
    fi
    if [ "$kind" = cluster ] && ! cluster_ready; then
      # shellcheck disable=SC2086
      record OUTAGE "$stem" "$((n0 + attempt))" "$secs" $counts "$ls" "$le" "$tag"
      plan_retry
      continue
    fi
    if [ "$kind" = cluster ] && load_over "$le" && [ "$flaky" -eq 0 ]; then
      flaky=1
      # shellcheck disable=SC2086
      record REAL_FAIL "$stem" "$((n0 + attempt))" "$secs" $counts "$ls" "$le" "$tag"
      plan_retry
      continue
    fi
    # shellcheck disable=SC2086
    record REAL_FAIL "$stem" "$((n0 + attempt))" "$secs" $counts "$ls" "$le" "$tag"
    return
  done
}

run_section() {
  local kind="$1" list="$2" stem st
  [ -n "$list" ] || return 0
  while IFS= read -r stem; do
    st="$(last_status "$stem")"
    if [ "$st" = ok ] || [ "$st" = FLAKY_LOAD ]; then echo "skip ${stem} (${st}, --resume)"; continue; fi
    if [ "$kind" = cluster ] && [ "$NOT_READY_HIT" = 1 ]; then
      # the cluster is down: do not spend a readiness timeout per remaining file
      record NOT_READY "$stem" "$(( $(grep -c " ${stem} " "${OUT}/summary.txt" || true) + 1 ))" 0 0 0 0 "$(load1)" "$(load1)"
      continue
    fi
    run_stem "$stem" "$kind"
  done <<<"$list"
}

START=$SECONDS
if [ -n "$SEL_NO" ]; then
  # Concurrent with the cluster section. Own record file; no reaping; killed or waited on by cleanup/below.
  set -m
  ( set +m; IN_NC=1; trap - EXIT TERM; REC_FILE="$NC_PART"; run_section nocluster "$SEL_NO" ) 9>&- </dev/null &
  NC_PID=$!
  set +m
fi
run_section cluster "$SEL_CLUSTER"
if [ -n "$NC_PID" ]; then wait "$NC_PID" 2>/dev/null; NC_PID=""; fi
merge_nc_part

# ---------- totals ----------
SELECTED="$(printf '%s\n%s\n' "$SEL_NO" "$SEL_CLUSTER" | grep -v '^$' | sort -u)"
LAST="$(awk "$VALID_LINE"' { last[$2] = $0 } END { for (s in last) print last[s] }' "${OUT}/summary.txt" | sort -k2)"
field() { local v; v="$(awk -v k="$1" '{ for (i = 1; i <= NF; i++) if (index($i, k "=") == 1) { print substr($i, length(k) + 2); exit } }')"; echo "${v:-0}"; }
P=0; F=0; I=0; OKN=0; BAD=0
FLAKY=""; REAL=""; OUTAGE=""; NOTREADY=""; NORESULT=""; OTHER=""
SELECTED_COUNT="$(grep -c . <<<"$SELECTED" || true)"
while IFS= read -r line; do
  [ -n "$line" ] || continue
  stem="$(awk '{print $2}' <<<"$line")"
  grep -qxF -- "$stem" <<<"$SELECTED" || continue
  P=$((P + $(field passed <<<"$line"))); F=$((F + $(field failed <<<"$line"))); I=$((I + $(field ignored <<<"$line")))
  case "$(awk '{print $1}' <<<"$line")" in
    ok) OKN=$((OKN + 1)) ;;
    FLAKY_LOAD) OKN=$((OKN + 1)); FLAKY+="${stem} " ;;
    REAL_FAIL) BAD=$((BAD + 1)); REAL+="${stem} " ;;
    OUTAGE) BAD=$((BAD + 1)); OUTAGE+="${stem} " ;;
    NOT_READY) BAD=$((BAD + 1)); NOTREADY+="${stem} " ;;
    NO_RESULT) BAD=$((BAD + 1)); NORESULT+="${stem} " ;;
    *) BAD=$((BAD + 1)); OTHER+="${stem} " ;;
  esac
done <<<"$LAST"
TOTAL_SECS="$(awk '{ for (i = 1; i <= NF; i++) if (index($i, "secs=") == 1) s += substr($i, 6) } END { print s + 0 }' "${OUT}/summary.txt")"
echo "== totals"
echo "tests: passed=${P} failed=${F} ignored=${I}"
echo "files: ok=${OKN} not_ok=${BAD} selected=${SELECTED_COUNT}"
echo "FLAKY_LOAD (passed on the load retry; name them in any report): ${FLAKY:-none}"
echo "REAL_FAIL: ${REAL:-none}"
echo "OUTAGE: ${OUTAGE:-none}"
echo "NOT_READY: ${NOTREADY:-none}"
echo "NO_RESULT (cargo produced no test result; build failure?): ${NORESULT:-none}"
echo "UNKNOWN: ${OTHER:-none}"
[ -z "$STAT_DROP_LINE" ] || echo "$STAT_DROP_LINE"
[ "$NOT_READY_HIT" = 0 ] || echo "cluster not ready: fix the cluster, then re-run with --resume ${OUT}"
echo "test seconds (all attempts): ${TOTAL_SECS}; wall seconds: $((SECONDS - START))"
if [ "$TIER" = full ]; then
  awk 'NR == FNR { b[$2] = $1; bt += $1; next }
       { stem = $2; for (i = 1; i <= NF; i++) if (index($i, "secs=") == 1) s = substr($i, 6); cur[stem] += s; ct += s }
       END { printf "total test seconds %d against baseline %d (%+d)\n", ct, bt, ct - bt;
             for (s in cur) if (s in b) printf "%8.0f -> %5d  %+6d  %s\n", b[s], cur[s], cur[s] - b[s], s }' \
    <(awk 'NR == FNR { s[$1] = 1; next } $2 in s' <(echo "$SELECTED") "${GATE_DIR}/baseline-durations.txt") "${OUT}/summary.txt" | sort -rn | head -200
fi
# success proves every selected file ended ok (a file with no record at all must fail the gate)
[ "$BAD" -eq 0 ] && [ "$OKN" -eq "$SELECTED_COUNT" ]
