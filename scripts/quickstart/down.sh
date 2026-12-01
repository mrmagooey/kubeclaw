#!/usr/bin/env bash
# scripts/quickstart/down.sh - remove the quick start (docs/specs/2026-12-01-v2-selfhost-first-run.md Q9).
#
#   down.sh           delete the minikube profile kubeclaw-quickstart (the cluster, its database and every Secret in it);
#                     keeps the state dir (admin password, channel credential) so a later up.sh finds them
#   down.sh --purge   also remove the state dir
#
# Only the profile kubeclaw-quickstart, and only after the ownership check (lib.sh): a profile of that name that is not a quick
# start profile is refused and left alone. The docker images kubeclaw-qs/* stay (remove them with docker if you want the disk).
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

PURGE=0
case "${1:-}" in
  --help|-h) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'; exit 0 ;;
  --purge) PURGE=1 ;;
  '') ;;
  *) echo "down.sh: unknown argument '$1'" >&2; exit 2 ;;
esac
[ $# -le 1 ] || { echo "down.sh: too many arguments" >&2; exit 2; }
qs_require minikube kubectl

if qs_profile_exists; then
  qs_profile_owned || qs_refuse_foreign_profile
  qs_log "deleting the minikube profile $QS_PROFILE"
  mk delete
  rm -f "$QS_MARKER_FILE" "$QS_MODE_FILE"
else
  qs_log "no minikube profile $QS_PROFILE; nothing to delete"
fi

if [ "$PURGE" = 1 ]; then
  # Never rm -rf an arbitrary directory: refuse the obvious mistakes, and require the dir to look like ours.
  case "$QS_STATE" in ''|/|"$HOME"|"$HOME"/) qs_die "refusing to purge '$QS_STATE'" ;; esac
  if [ -d "$QS_STATE" ]; then
    if [ -e "$QS_STATE/admin-password" ] || [ -e "$QS_STATE/kustomize" ] || [ -e "$QS_STATE/mode" ] || [ -e "$QS_STATE/channel-credential" ] || [ -z "$(ls -A "$QS_STATE")" ]; then
      qs_log "removing the state dir $QS_STATE"
      rm -rf "$QS_STATE"
    else
      qs_die "$QS_STATE does not look like a quick start state dir; not removing it"
    fi
  fi
fi
