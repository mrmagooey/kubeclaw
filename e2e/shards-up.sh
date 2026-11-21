#!/usr/bin/env bash
# e2e/shards-up.sh [--shards N] [--serial] [--refresh | --down]
#
# Brings up (or refreshes, or tears down) the fixture-less secondary shards 2..N that e2e/gate-shards.sh runs beside the
# fixture profile (shard 1, KUBECLAW_E2E_PROFILE, brought up by e2e/cluster-up.sh on 192.168.58.0/24). Shard 1 itself is
# never touched here, and must be up first: each shard's dynamic-ca Secret is made from its e2e/.acme-tls/ca.pem
# (KUBECLAW_E2E_ACME_TLS_DIR when shard 1 was brought up from another checkout).
#
#   shard i   profile <shard-1 profile>-i (or the i-th word of GATE_SHARD_PROFILES, the same names gate-shards.sh uses),
#             subnet 192.168.(58+i).0/24 (2 -> .60, 3 -> .61; .59 is left alone), KUBECLAW_E2E_HOST_FIXTURES=0.
#
#   (default)  build the images ONCE on the host and prefetch the third-party ones, then run cluster-up.sh for every shard
#              with KUBECLAW_E2E_SKIP_BUILD=1 (each loads the same host images into its own node), in parallel unless --serial.
#   --refresh  cluster-refresh.sh for every shard instead (it rebuilds, which is a cached no-op after the first).
#   --down     cluster-down.sh for every shard (removes only what is attached to that shard's own network).
#
# Every child keeps the harness safety checks (ownership, subnet overlap, KUBECLAW_E2E_DRY_RUN=1). Logs: one per shard,
# replayed when it ends. Memory: each node is capped at KUBECLAW_E2E_MEMORY (default 8192 MiB); three nodes on a 29 GiB
# host leave little headroom, so consider KUBECLAW_E2E_MEMORY=6144 for the shards.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh" # PROFILE = shard 1, harness_bg / harness_wait

N=3; SERIAL=0; MODE=up
while [ $# -gt 0 ]; do
  case "$1" in
    --shards) [ $# -ge 2 ] || { echo "usage: shards-up.sh [--shards N] [--serial] [--refresh | --down]" >&2; exit 2; }; N="$2"; shift 2 ;;
    --serial) SERIAL=1; shift ;;
    --refresh) MODE=refresh; shift ;;
    --down) MODE=down; shift ;;
    -h | --help) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d'; exit 0 ;;
    *) echo "usage: shards-up.sh [--shards N] [--serial] [--refresh | --down]" >&2; exit 2 ;;
  esac
done
[[ "$N" =~ ^[1-9][0-9]*$ ]] && [ "$N" -le 197 ] || { echo "shards-up: --shards takes 1..197, not '$N'" >&2; exit 2; }

if [ -n "${KUBECLAW_E2E_PROFILE:-}" ] && [ -n "${GATE_SHARD_PROFILES:-}" ] && [ "${GATE_SHARD_PROFILES%% *}" != "${KUBECLAW_E2E_PROFILE}" ]; then
  echo "shards-up: KUBECLAW_E2E_PROFILE=${KUBECLAW_E2E_PROFILE} but GATE_SHARD_PROFILES starts with ${GATE_SHARD_PROFILES%% *}: its first word must be the fixture profile" >&2
  exit 2
fi

shard_profile() {
  if [ -n "${GATE_SHARD_PROFILES:-}" ]; then
    local words
    read -r -a words <<<"${GATE_SHARD_PROFILES}"
    [ "${#words[@]}" -ge "$1" ] || { echo "shards-up: GATE_SHARD_PROFILES names fewer than $1 profiles" >&2; return 1; }
    echo "${words[$(($1 - 1))]}"
  else
    echo "${PROFILE}-$1"
  fi
}
shard_subnet() { echo "192.168.$((58 + $1)).0/24"; }

if [ "$N" -lt 2 ]; then
  echo "== --shards ${N}: there is no secondary shard to ${MODE} =="
  exit 0
fi

case "${MODE}" in
  up) script="${SCRIPT_DIR}/cluster-up.sh" ;;
  refresh) script="${SCRIPT_DIR}/cluster-refresh.sh" ;;
  down) script="${SCRIPT_DIR}/cluster-down.sh" ;;
esac

if [ "${MODE}" = up ] && ! dry_run; then
  # the shards' cluster-up.sh would each refuse without it; say so once, before building anything
  HARNESS_HOST_FIXTURES=0 harness_check_fixture_ca || exit 1
  echo "== building the e2e images once on the host daemon, and prefetching the third-party images =="
  "${SCRIPT_DIR}/build-images.sh"
  "${SCRIPT_DIR}/build-images.sh" --prefetch
fi
trap harness_kill_bg EXIT

run_shard() {
  local i="$1" p s
  p="$(shard_profile "$i")"
  s="$(shard_subnet "$i")"
  [ "$p" != "${PROFILE}" ] || { echo "shards-up: shard ${i} would reuse the fixture profile ${PROFILE}" >&2; return 1; }
  echo "== shard ${i}: ${MODE} profile ${p} on ${s} (fixture-less) =="
  env -u KUBECLAW_E2E_RUN_DIR KUBECLAW_E2E_PROFILE="$p" KUBECLAW_E2E_SUBNET="$s" KUBECLAW_E2E_HOST_FIXTURES=0 \
    KUBECLAW_E2E_SKIP_BUILD=1 bash "${script}"
}

for ((i = 2; i <= N; i++)); do
  if [ "${SERIAL}" = 1 ]; then
    run_shard "$i"
  else
    harness_bg "shard-${i}" run_shard "$i"
  fi
done
if [ "${SERIAL}" = 0 ]; then
  failed=0
  for ((i = 2; i <= N; i++)); do
    # collect every shard, so one failure does not leave the others unreported, then fail
    harness_collect "shard-${i}" || failed=1
  done
  [ "${failed}" = 0 ] || { echo "FATAL: at least one shard failed to ${MODE}; see its log above" >&2; exit 1; }
fi
echo "== shards 2..${N}: ${MODE} done =="
