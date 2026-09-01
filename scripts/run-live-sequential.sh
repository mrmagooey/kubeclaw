#!/usr/bin/env bash
# Runs the minikube-live e2e files ONE AT A TIME, appending each result to
# e2e/LIVE_TEST_PROGRESS.md. Running them together wedges etcd (see that file).
#
# Between files it aborts if the control plane is unhealthy, so a cluster
# outage stops the sweep instead of manufacturing dozens of bogus failures.
set -uo pipefail
cd "$(dirname "$0")/.."

PROGRESS=e2e/LIVE_TEST_PROGRESS.md
LOGDIR=e2e/results/live-single
mkdir -p "$LOGDIR"

mapfile -t FILES < <(ls e2e/minikube-live*.test.ts | sort)
n=0
for f in "${FILES[@]}"; do
  n=$((n+1))
  base=$(basename "$f" .test.ts)
  # Skip anything already recorded, so the sweep is resumable.
  if grep -q "| \`$base\` |" "$PROGRESS" 2>/dev/null; then
    echo "[$n/${#FILES[@]}] SKIP (already recorded) $base"
    continue
  fi

  # A dead control plane must stop the sweep, not be recorded as test failures.
  if ! timeout 30 kubectl get --raw='/readyz' >/dev/null 2>&1; then
    echo "ABORT: control plane unhealthy before $base" | tee -a "$PROGRESS"
    exit 2
  fi

  echo "[$n/${#FILES[@]}] RUN $base  $(date +%T)"
  log="$LOGDIR/$base.log"
  start=$(date +%s)
  timeout 1500 npx vitest run --config vitest.minikube-live.config.ts "$f" > "$log" 2>&1
  rc=$?
  dur=$(( $(date +%s) - start ))

  clean=$(sed -e 's/\x1b\[[0-9;]*m//g' "$log")
  line=$(echo "$clean" | grep -oE 'Executed [0-9]+/[0-9]+ tests \([0-9]+ passed, [0-9]+ failed, [0-9]+ skipped\)' | tail -1)
  pass=$(echo "$line" | grep -oE '[0-9]+ passed' | grep -oE '[0-9]+')
  fail=$(echo "$line" | grep -oE '[0-9]+ failed' | grep -oE '[0-9]+')
  skip=$(echo "$line" | grep -oE '[0-9]+ skipped' | grep -oE '[0-9]+')

  note=""
  if [ $rc -eq 124 ]; then
    status="TIMEOUT"; note="exceeded 1500s wall budget"
  elif [ -n "$line" ] && [ "${fail:-0}" -eq 0 ] && [ "${pass:-0}" -gt 0 ]; then
    # Tests ran and all passed. Do NOT let a stray 'Unhandled Error' downgrade
    # this: kubectl's own port-forward logger emits 'Unhandled Error ... broken
    # pipe' on teardown, which mislabelled minikube-live-failures (a clean 7/7)
    # as SETUP-FAIL.
    status="PASS"
  elif echo "$clean" | grep -q 'Unhandled Error'; then
    status="SETUP-FAIL"
    note=$(echo "$clean" | grep -A1 'Unhandled Error' | grep -oE 'Error: .*' | head -1 | cut -c1-90)
  elif [ -z "$line" ]; then
    status="NO-RESULT"; note="no Executed line; rc=$rc"
  elif [ "${fail:-0}" -gt 0 ]; then
    status="FAIL"
  else
    status="PASS"
  fi

  printf '| %d | `%s` | %s | %s/%s/%s | %ss | %s |\n' \
    "$n" "$base" "$status" "${pass:-0}" "${fail:-0}" "${skip:-0}" "$dur" "$note" >> "$PROGRESS"
  echo "    -> $status  p=${pass:-0} f=${fail:-0} s=${skip:-0}  ${dur}s"
done
echo "SWEEP COMPLETE"
