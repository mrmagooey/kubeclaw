#!/usr/bin/env bash
# scripts/quickstart/down.sh - remove the quick start (docs/specs/2026-12-01-v2-selfhost-first-run.md Q9).
#
#   down.sh           delete the minikube profile kubeclaw-quickstart (the cluster, its database and every Secret in it);
#                     keeps the state dir (admin password, channel credential) so a later up.sh finds them
#   down.sh --purge   also remove the state dir
#                     WARNING: this deletes the WHOLE state dir (rm -rf), so KUBECLAW_QUICKSTART_HOME must be a dedicated directory,
#                     never an existing project directory. If the state dir is a symlink, the directory it points to is removed
#                     and the link is left behind.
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

# --purge is validated BEFORE anything is deleted, so a refused purge leaves the profile alone too. The directory is canonicalised
# (symlinks, `.`, `..` resolved) and must hold the sentinel file qs_state_init writes; `/`, $HOME and any ancestor of $HOME are
# refused even if a sentinel were planted there.
PURGE_DIR=""
if [ "$PURGE" = 1 ]; then
  PURGE_DIR="$(cd "$QS_STATE" 2>/dev/null && pwd -P)" || PURGE_DIR=""
  HOME_REAL="$(cd "${HOME:-/nonexistent}" 2>/dev/null && pwd -P)" || HOME_REAL=""
  case "$PURGE_DIR" in
    '') if [ -e "$QS_STATE" ]; then qs_die "refusing to purge '$QS_STATE': it is not a directory"; fi ;;
    /) qs_die "refusing to purge '/'" ;;
    *)
      if [ "$PURGE_DIR" = "$HOME_REAL" ] || { [ -n "$HOME_REAL" ] && case "$HOME_REAL/" in "$PURGE_DIR"/*) true ;; *) false ;; esac; }; then
        qs_die "refusing to purge '$QS_STATE' (resolves to $PURGE_DIR, your home directory or one of its parents)"
      fi
      [ -f "$PURGE_DIR/$QS_SENTINEL_NAME" ] || qs_die "refusing to purge '$QS_STATE': it has no $QS_SENTINEL_NAME file, so the quick start did not create it (a state dir from before that file existed: delete it yourself)" ;;
  esac
fi

if qs_profile_exists; then
  qs_profile_owned || qs_refuse_foreign_profile
  qs_log "deleting the minikube profile $QS_PROFILE"
  mk delete
  rm -f "$QS_MARKER_FILE" "$QS_MODE_FILE" "$QS_STATE/broker-restart-pending"
else
  qs_log "no minikube profile $QS_PROFILE; nothing to delete"
fi

if [ "$PURGE" = 1 ] && [ -n "$PURGE_DIR" ]; then
  qs_log "removing the state dir $PURGE_DIR"
  rm -rf -- "$PURGE_DIR"
fi
