#!/usr/bin/env bash
# scripts/quickstart/status.sh - is the quick start healthy? (docs/specs/2026-12-01-v2-selfhost-first-run.md Q9)
#
#   status.sh                        Deployments ready, mode, coordinator /readyz, how to chat
#   status.sh --show-admin-password  also print the admin password (the only command that does)
#
# The exit status is 0 when every Deployment is ready and /readyz answers 200, 1 otherwise. /readyz is asked of the coordinator's
# blob listener (9001) through a port-forward bound to 127.0.0.1 (the coordinator image is distroless: no exec).
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

SHOW_PW=0
case "${1:-}" in
  --help|-h) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'; exit 0 ;;
  --show-admin-password) SHOW_PW=1 ;;
  '') ;;
  *) echo "status.sh: unknown argument '$1'" >&2; exit 2 ;;
esac
qs_require kubectl minikube curl
trap 'qs_pf_stop' EXIT
trap 'exit 130' INT TERM HUP

qs_profile_exists || { echo "quickstart: no minikube profile $QS_PROFILE; run $QS_LIB_DIR/up.sh" >&2; exit 1; }
qs_profile_owned || qs_refuse_foreign_profile
mk status >/dev/null 2>&1 || { echo "quickstart: the profile $QS_PROFILE is stopped; run $QS_LIB_DIR/up.sh (or minikube start -p $QS_PROFILE)" >&2; exit 1; }

RC=0
echo "profile:  $QS_PROFILE (namespace $QS_NS)"
MODE="$(qs_mode)"
case "$MODE" in
  demo) echo "mode:     demo: an in-cluster FAKE model answers (model id claude-3-5-sonnet-fake); this is not a real assistant" ;;
  real) echo "mode:     real: the Anthropic API through the broker" ;;
  *) echo "mode:     $MODE" ;;
esac

echo "deployments:"
ROWS="$(kcn get deployment -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.spec.replicas}{" "}{.status.readyReplicas}{"\n"}{end}' 2>/dev/null || true)"
if [ -z "$ROWS" ]; then
  echo "  (none found: the quick start is not applied; run $QS_LIB_DIR/up.sh)"
  RC=1
else
  # readyReplicas is absent (an empty last field) while no pod is ready, hence the order: name, wanted, ready.
  while read -r name want ready; do
    [ -n "$name" ] || continue
    ready="${ready:-0}"
    if [ "$ready" = "$want" ] && [ "$want" != 0 ]; then echo "  ok    $name $ready/$want"; else echo "  DOWN  $name ${ready}/${want}"; RC=1; fi
  done <<<"$ROWS"
fi

CODE="000"
# The non-fatal variant: a failed port-forward is reported (its own message goes to stderr) and the rest of the report still prints.
if qs_port_forward_try coordinator 9001; then
  CODE="$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 "http://127.0.0.1:$QS_PF_PORT/readyz" || true)"
  qs_pf_stop
else
  echo "quickstart: the port-forward to the coordinator failed (above), so /readyz was not asked" >&2
fi
if [ "$CODE" = 200 ]; then echo "coordinator /readyz: 200"; else echo "coordinator /readyz: $CODE (not ready)"; RC=1; fi

echo "chat:     $QS_LIB_DIR/chat.sh \"hello\""
if [ "$SHOW_PW" = 1 ]; then
  [ -s "$QS_STATE/admin-password" ] || { echo "quickstart: no admin password in $QS_STATE" >&2; exit 1; }
  printf 'admin password (user admin): %s\n' "$(cat "$QS_STATE/admin-password")"
else
  echo "admin:    password in $QS_STATE/admin-password (status.sh --show-admin-password prints it)"
fi
exit "$RC"
