#!/usr/bin/env bash
# e2e/gate-shards.sh -- run one gate selection across N e2e clusters at once ("fixture-less secondary shards").
#
#   e2e/gate-shards.sh [--shards N] [--dry-run] [--out DIR] --tier full|smoke|affected <base-ref>|files <stem>...
#   e2e/gate-shards.sh --resume DIR
#
# Shard 1 is the fixture profile (KUBECLAW_E2E_PROFILE, on 192.168.58.0/24 with the host fixtures); shards 2..N are
# fixture-less profiles brought up by e2e/shards-up.sh (default names <profile>-2 .. <profile>-N; GATE_SHARD_PROFILES="p1 p2
# ..." overrides all N names, the first being the fixture profile).
#
# Plan: the selection is gate.sh's own (`gate.sh --dry-run --tier ...`). No-cluster files and every file in
# e2e/gate/shard1-only.txt (those that reach a host fixture) go to shard 1. The other cluster files are split by LPT
# (longest processing time first: sorted by e2e/gate/baseline-durations.txt seconds, descending, ties by name, each to the
# least-loaded shard, ties to the lowest shard), starting from shard 1's pinned load. A file with no baseline counts as the
# median baseline duration. No-cluster files add nothing to shard 1's load: gate.sh runs them in a background section
# concurrently with its cluster files. The plan is written to DIR/plan.txt ("<shard> <profile> <kind> <secs> <stem>").
# A missing shard1-only.txt or baseline is an error (it would silently disable pinning or balancing). An empty selection
# exits 0 without running anything.
# HA RUN (HA-D28): the HA profile (KUBECLAW_E2E_COORDINATOR_REPLICAS=3, fixture-less, e2e/manifests-ha) runs `ha_*` and replaces
# shard 2 while it runs; see the THE HA GATE RUN comment in gate.sh for what it selects and drops (shard-1-only stems and the
# gate/single-coordinator.txt stems, `replica_*` among them, are dropped and named). The plan's own selection (gate.sh --dry-run)
# always runs with KUBECLAW_E2E_HOST_FIXTURES=1, so a value of 0 exported for an HA run cannot drop the shard-1 files from the plan.
# KERNEL FILTER: on a host whose kernel lacks the iptables statistic match, gate.sh's selection drops the `replica_*` files (and the
# `ha_*` files of the HA run) instead of failing them (see the KERNEL FILTER comment in gate.sh). The plan never has them; the
# "dropped (... iptables statistic match ...)" line is printed with the plan and again with the totals, and kept in DIR/dropped.txt
# for --resume. KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1 runs them as before. With KUBECLAW_E2E_COORDINATOR_REPLICAS=3 (the HA profile)
# gate.sh's planning dry run exits 2 on such a kernel, so this script stops with its message before planning anything.
# BASELINE: refresh e2e/gate/baseline-durations.txt (gate/refresh-baseline.sh) only from a SERIAL full run (gate.sh alone):
# per-file seconds from a sharded run are inflated by the other shards' load and would skew every later plan.
#
# Run: `cargo test --no-run` once (so the shards never contend on cargo's build lock), then one
#   KUBECLAW_E2E_PROFILE=<p> GATE_MAX_LOAD=<L> e2e/gate.sh --out DIR/<p> --tier files <its stems>
# per shard, in parallel, each logging to DIR/<p>.log. GATE_MAX_LOAD defaults to 2 x nproc here (gate.sh's 16 assumes one
# cluster; three clusters on this host keep the load above that all the time); an exported GATE_MAX_LOAD wins.
# KUBECLAW_E2E_RUN_DIR is cleared for the shards so each gets its own per-profile port-forward PID directory. DIR must be
# new or empty (--resume reuses one). Needs bash 5.1+ (wait -n -p).
# When all have ended, DIR/summary.txt is the shards' summary.txt lines, each with " shard=<profile>" appended, and the
# combined totals and each shard's wall time are printed. Exit 0 only when every shard's gate.sh exited 0 and every planned
# file's last record is ok or FLAKY_LOAD.
# --resume DIR re-reads DIR/plan.txt (no re-planning) and passes each shard `--resume DIR/<p>`, which skips its finished files.
# --dry-run prints the plan and the predicted makespan (the largest shard load, from the baseline; the shards share one host,
# so real wall times run longer) and runs nothing.
# Ctrl-C / TERM stops every shard: each gate.sh runs in its own process group, which gets TERM. gate.sh itself runs each
# cargo job and its no-cluster section in further process groups of their own, so the TERM reaches gate.sh's trap, whose
# EXIT cleanup TERMs (then, after a 2 s grace, KILLs) those groups, merges its no-cluster part and reaps its recorded
# port-forwards. A gate.sh that is SIGKILLed instead leaves its jobs running; this script never sends KILL.
set -uo pipefail
set -f
if [ "${BASH_VERSINFO[0]}" -lt 5 ] || { [ "${BASH_VERSINFO[0]}" -eq 5 ] && [ "${BASH_VERSINFO[1]}" -lt 1 ]; }; then
  echo "gate-shards: needs bash 5.1 or newer (wait -n -p), this is ${BASH_VERSION}" >&2
  exit 2
fi
umask 077
export LC_ALL=C

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh" # PROFILE (shard 1's default name)
GATE_DIR="${SCRIPT_DIR}/gate"
BASELINE="${GATE_SHARDS_BASELINE:-${GATE_DIR}/baseline-durations.txt}"
PIN_FILE="${GATE_DIR}/shard1-only.txt"
GATE_SH="${GATE_SHARDS_GATE:-${SCRIPT_DIR}/gate.sh}"   # the per-shard runner (tests substitute a stub)

usage() {
  echo "usage: gate-shards.sh [--shards N] [--dry-run] [--out DIR] --tier full|smoke|affected <base-ref>|files <stem>..." >&2
  echo "       gate-shards.sh --resume DIR" >&2
  exit 2
}

N=3; DRY=0; OUT=""; RESUME=""; TIER_ARGS=(); OTHER=0
while [ $# -gt 0 ]; do
  case "$1" in
    --shards) [ $# -ge 2 ] || usage; N="$2"; OTHER=1; shift 2 ;;
    --dry-run) DRY=1; OTHER=1; shift ;;
    --out) [ $# -ge 2 ] || usage; OUT="$2"; OTHER=1; shift 2 ;;
    --resume) [ $# -ge 2 ] || usage; RESUME="$2"; shift 2 ;;
    --tier) TIER_ARGS=("$@"); break ;;
    *) usage ;;
  esac
done
[[ "$N" =~ ^[1-9][0-9]*$ ]] || { echo "gate-shards: --shards takes a positive number, not '$N'" >&2; exit 2; }
if [ -n "$RESUME" ]; then
  [ "$OTHER" = 0 ] && [ ${#TIER_ARGS[@]} -eq 0 ] || { echo "gate-shards: --resume DIR takes no other option (the plan is in DIR/plan.txt)" >&2; exit 2; }
  [ -f "${RESUME}/plan.txt" ] || { echo "gate-shards: ${RESUME}/plan.txt does not exist" >&2; exit 2; }
  OUT="$RESUME"
else
  [ ${#TIER_ARGS[@]} -gt 0 ] || usage
  if [ -n "$OUT" ] && [ -d "$OUT" ] && [ -n "$(ls -A "$OUT" 2>/dev/null)" ]; then
    echo "gate-shards: --out ${OUT} is not empty; use a new directory, or --resume ${OUT} to continue that run" >&2
    exit 2
  fi
fi
for f in "$PIN_FILE" "$BASELINE"; do
  [ -r "$f" ] || { echo "gate-shards: ${f} is missing or unreadable (pinning and balancing need it)" >&2; exit 2; }
done
if [ -n "${KUBECLAW_E2E_PROFILE:-}" ] && [ -n "${GATE_SHARD_PROFILES:-}" ] && [ "${GATE_SHARD_PROFILES%% *}" != "${KUBECLAW_E2E_PROFILE}" ]; then
  echo "gate-shards: KUBECLAW_E2E_PROFILE=${KUBECLAW_E2E_PROFILE} but GATE_SHARD_PROFILES starts with ${GATE_SHARD_PROFILES%% *}: shard 1 must be the fixture profile" >&2
  exit 2
fi

list_file() { grep -vE '^[[:space:]]*(#|$)' "$1" | awk '{print $1}' | sort -u; }

# ---------- plan ----------
# Prints the plan on stdout: "<shard> <profile> <kind> <secs> <stem>" (kind nocluster|cluster), shard 1 first.
make_plan() {
  local sel profiles
  # Shard 1 owns the host fixtures: the plan selects with them, whatever the caller's shell exported.
  sel="$(KUBECLAW_E2E_HOST_FIXTURES=1 bash "${GATE_SH}" --dry-run "${TIER_ARGS[@]}")" || { echo "gate-shards: gate.sh --dry-run failed" >&2; return 2; }
  # gate.sh's kernel-filter line (replica_*/ha_* dropped for a kernel without the iptables statistic match), kept for the output
  grep '^dropped (.*iptables statistic match' <<<"$sel" >"${STAT_DROP_TMP}" || true
  if [ -n "${GATE_SHARD_PROFILES:-}" ]; then
    profiles="${GATE_SHARD_PROFILES}"
    [ "$(wc -w <<<"$profiles")" -eq "$N" ] || { echo "gate-shards: GATE_SHARD_PROFILES names $(wc -w <<<"$profiles") profiles for --shards $N" >&2; return 2; }
  else
    profiles="${PROFILE}"
    for ((i = 2; i <= N; i++)); do profiles+=" ${PROFILE}-${i}"; done
  fi
  [ "$(tr ' ' '\n' <<<"$profiles" | sort -u | grep -c .)" -eq "$N" ] || { echo "gate-shards: the shard profiles are not distinct: $profiles" >&2; return 2; }
  # "kind stem" from gate.sh's two sections
  awk '$0 == "== no-cluster" { k = "nocluster"; next } $0 == "== cluster" { k = "cluster"; next } /^selected / { next } /^dropped / { next } k != "" && NF { print k, $1 }' <<<"$sel" \
    | awk -v n="$N" -v profiles="$profiles" -v pinfile="$PIN_FILE" -v basefile="$BASELINE" '
      BEGIN {
        split(profiles, prof, " ")
        while ((getline l < pinfile) > 0) { if (l ~ /^[[:space:]]*(#|$)/) continue; split(l, f, " "); pin[f[1]] = 1 }
        nb = 0
        while ((getline l < basefile) > 0) { split(l, f, " "); if (f[2] == "") continue; dur[f[2]] = f[1] + 0; vals[++nb] = f[1] + 0 }
        # median of the baseline (insertion sort: ~140 values)
        for (i = 2; i <= nb; i++) { v = vals[i]; for (j = i - 1; j >= 1 && vals[j] > v; j--) vals[j + 1] = vals[j]; vals[j + 1] = v }
        med = nb == 0 ? 60 : (nb % 2 ? vals[(nb + 1) / 2] : (vals[nb / 2] + vals[nb / 2 + 1]) / 2)
      }
      { s = ($2 in dur) ? dur[$2] : med; if ($1 == "nocluster" || pin[$2]) fixed[++nf] = $1 " " s " " $2; else free[++nr] = s " " $2 }
      END {
        for (i = 1; i <= n; i++) load[i] = 0
        for (i = 1; i <= nf; i++) { split(fixed[i], f, " "); if (f[1] == "cluster") load[1] += f[2]; print 1, prof[1], f[1], f[2], f[3] }
        # LPT: longest first, ties by name (insertion sort on "secs desc, stem asc")
        for (i = 2; i <= nr; i++) {
          x = free[i]; split(x, a, " ")
          for (j = i - 1; j >= 1; j--) { split(free[j], b, " "); if (b[1] + 0 > a[1] + 0 || (b[1] + 0 == a[1] + 0 && b[2] < a[2])) break; free[j + 1] = free[j] }
          free[j + 1] = x
        }
        for (i = 1; i <= nr; i++) {
          split(free[i], a, " "); best = 1
          for (k = 2; k <= n; k++) if (load[k] < load[best]) best = k
          load[best] += a[1]; print best, prof[best], "cluster", a[1], a[2]
        }
      }' | sort -s -k1,1n
}

print_plan() {
  awk -v n="$N" '
    NF < 5 { next }
    { shard[$1] = $2; files[$1]++; line[$1] = line[$1] $3 " " $5 "\n"; if ($3 == "cluster") { load[$1] += $4; total += $4 } }
    END {
      for (i = 1; i <= n; i++) {
        printf "== shard %d %s predicted=%ds files=%d\n", i, (i in shard ? shard[i] : "-"), load[i], files[i]
        printf "%s", line[i]
        if (load[i] > ms) ms = load[i]
      }
      printf "predicted makespan %ds (serial %ds)\n", ms, total
    }' "$1"
}

STAT_DROP_TMP="$(mktemp)"
trap 'rm -f "${STAT_DROP_TMP}"' EXIT
if [ -n "$RESUME" ]; then
  PLAN="${OUT}/plan.txt"
  N="$(awk 'END { print n + 0 } { if ($1 > n) n = $1 }' "$PLAN")"
  cat "${OUT}/dropped.txt" >"${STAT_DROP_TMP}" 2>/dev/null || true
else
  plan_text="$(make_plan | awk 'NF')" || exit 2
  if [ -z "$plan_text" ]; then
    echo "gate-shards: the selection is empty; nothing to run"
    exit 0
  fi
  if [ "$DRY" = 1 ]; then
    tmp="$(mktemp)"; printf '%s\n' "$plan_text" >"$tmp"; print_plan "$tmp"; rm -f "$tmp"
    cat "${STAT_DROP_TMP}"
    exit 0
  fi
  OUT="${OUT:-${TMPDIR:-/tmp}/kubeclaw-gate-shards-$(date -u +%Y%m%dT%H%M%SZ)}"
  mkdir -p "$OUT"
  PLAN="${OUT}/plan.txt"
  printf '%s\n' "$plan_text" >"$PLAN"
  cp "${STAT_DROP_TMP}" "${OUT}/dropped.txt"
fi
echo "gate-shards output: ${OUT}"
print_plan "$PLAN"
cat "${STAT_DROP_TMP}"

# ---------- run ----------
command -v cargo >/dev/null 2>&1 || { echo "gate-shards: cargo is not on PATH (export PATH=\$HOME/.cargo/bin:\$PATH)" >&2; exit 2; }
echo "== pre-building every e2e test binary once (log ${OUT}/prebuild.log) =="
if ! (cd "${SCRIPT_DIR}" && cargo test --no-run) >"${OUT}/prebuild.log" 2>&1; then
  tail -n 30 "${OUT}/prebuild.log" >&2
  echo "gate-shards: cargo test --no-run failed; no shard was started" >&2
  exit 2
fi

LOAD="${GATE_MAX_LOAD:-$((2 * $(nproc 2>/dev/null || echo 8)))}"
declare -A PID_OF=() PROFILE_OF=() RC=() T0=() WALL=()
SHARDS=()
INTERRUPTED=0
stop_all() {
  local i
  INTERRUPTED="$1"
  echo "gate-shards: stopping every shard" >&2
  for i in "${SHARDS[@]}"; do
    [ -n "${RC[$i]:-}" ] || kill -TERM -- "-${PID_OF[$i]}" 2>/dev/null || true
  done
}
trap 'stop_all 130' INT
trap 'stop_all 143' TERM
set -m # each shard in its own process group
for ((i = 1; i <= N; i++)); do
  p="$(awk -v s="$i" '$1 == s { print $2; exit }' "$PLAN")"
  [ -n "$p" ] || continue # nothing planned on this shard
  mapfile -t stems < <(awk -v s="$i" '$1 == s { print $5 }' "$PLAN")
  if [ -n "$RESUME" ] && [ -d "${OUT}/${p}" ]; then dirarg=(--resume "${OUT}/${p}"); else dirarg=(--out "${OUT}/${p}"); fi
  echo "== shard ${i} (${p}): ${#stems[@]} files, GATE_MAX_LOAD=${LOAD}, log ${OUT}/${p}.log =="
  env -u KUBECLAW_E2E_RUN_DIR KUBECLAW_E2E_PROFILE="$p" GATE_MAX_LOAD="$LOAD" \
    bash "${GATE_SH}" "${dirarg[@]}" --tier files "${stems[@]}" >"${OUT}/${p}.log" 2>&1 &
  PID_OF[$i]=$!; PROFILE_OF[$i]="$p"; T0[$i]=$SECONDS; SHARDS+=("$i")
done
set +m


pending() { local i; for i in "${SHARDS[@]}"; do [ -n "${RC[$i]:-}" ] || echo "${PID_OF[$i]}"; done; }
while :; do
  mapfile -t waiting < <(pending)
  [ ${#waiting[@]} -gt 0 ] || break
  rc=0; done_pid=""
  wait -n -p done_pid "${waiting[@]}" || rc=$?
  if [ -z "${done_pid:-}" ]; then
    # wait was interrupted by a trapped signal (stop_all ran): keep collecting the shards as they exit. Without a signal an
    # empty result means the pending PIDs are no longer this shell's children (cannot happen unless something else reaped
    # them): record them as lost instead of spinning.
    [ "$INTERRUPTED" != 0 ] && continue
    sleep 1
    if ! kill -0 "${waiting[@]}" 2>/dev/null; then
      for i in "${SHARDS[@]}"; do [ -n "${RC[$i]:-}" ] || { RC[$i]=127; WALL[$i]=$((SECONDS - T0[$i])); echo "gate-shards: lost track of shard ${i}" >&2; }; done
    fi
    continue
  fi
  for i in "${SHARDS[@]}"; do
    if [ "${PID_OF[$i]}" = "$done_pid" ] && [ -z "${RC[$i]:-}" ]; then
      RC[$i]=$rc; WALL[$i]=$((SECONDS - T0[$i]))
      echo "== shard ${i} (${PROFILE_OF[$i]}) finished: exit ${rc}, wall ${WALL[$i]} s =="
    fi
  done
done

# ---------- merge ----------
: >"${OUT}/summary.txt"
for i in "${SHARDS[@]}"; do
  p="${PROFILE_OF[$i]}"
  [ -f "${OUT}/${p}/summary.txt" ] || continue
  awk -v p="$p" 'NF { print $0 " shard=" p }' "${OUT}/${p}/summary.txt" >>"${OUT}/summary.txt"
done
# The last complete record per planned stem decides it (gate.sh's own rule); a planned stem with no record is not ok.
awk 'NR == FNR { planned[$5] = $2; next }
     NF >= 9 && $3 ~ /^attempt=/ { last[$2] = $0; st[$2] = $1 }
     END {
       for (s in planned) {
         n++
         if (!(s in st)) { bad++; missing = missing s " "; continue }
         if (st[s] == "ok" || st[s] == "FLAKY_LOAD") ok++; else { bad++; notok = notok s "(" st[s] ") " }
         if (st[s] == "FLAKY_LOAD") flaky = flaky s " "
         nfields = split(last[s], f, " ")
         for (i = 1; i <= nfields; i++) {
           if (index(f[i], "passed=") == 1) P += substr(f[i], 8)
           if (index(f[i], "failed=") == 1) F += substr(f[i], 8)
           if (index(f[i], "ignored=") == 1) G += substr(f[i], 9)
         }
       }
       printf "== combined totals\ntests: passed=%d failed=%d ignored=%d\nfiles: ok=%d not_ok=%d planned=%d\n", P, F, G, ok, bad, n
       printf "FLAKY_LOAD: %s\nNOT_OK: %s\nNO_RECORD: %s\n", flaky == "" ? "none" : flaky, notok == "" ? "none" : notok, missing == "" ? "none" : missing
       exit (bad > 0 ? 1 : 0)
     }' "$PLAN" "${OUT}/summary.txt"
files_ok=$?
all_rc=0
echo "== per shard"
for i in "${SHARDS[@]}"; do
  printf 'shard %d %s: exit=%s wall=%ss log=%s\n' "$i" "${PROFILE_OF[$i]}" "${RC[$i]:-?}" "${WALL[$i]:-?}" "${OUT}/${PROFILE_OF[$i]}.log"
  [ "${RC[$i]:-1}" = 0 ] || all_rc=1
done
cat "${STAT_DROP_TMP}"
echo "merged summary: ${OUT}/summary.txt (resume with: e2e/gate-shards.sh --resume ${OUT})"
[ "$INTERRUPTED" = 0 ] || exit "$INTERRUPTED"
[ "$files_ok" = 0 ] && [ "$all_rc" = 0 ]
