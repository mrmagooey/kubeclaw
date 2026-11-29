#!/bin/sh
# Logical backup of the bundled Postgres to $BACKUP_DIR (docs/specs/2026-11-29-v2-postgres-safety-net.md, P2).
# POSIX sh, run by busybox ash in the postgres:16-alpine image; it does not rely on `set -o pipefail` (no pipelines of
# consequence are used: every stage writes a file and is checked on its own).
#
# Environment: PGHOST (default $POSTGRES_SERVICE_HOST), PGPORT, PGUSER, PGDATABASE, PGPASSWORD (never printed),
#   BACKUP_DIR (default /backup), BACKUP_KEEP (default 7, a decimal integer 1..365 WITHOUT a leading zero: busybox ash reads
#   `08` as a bad octal number and `010` as 8 in the prune arithmetic, so such values are refused before anything is dumped).
#   An empty BACKUP_KEEP is treated as unset (default 7). BACKUP_TIMESTAMP is TEST ONLY: it replaces the UTC clock reading
#   so tests can make distinct names within one second, and is honoured only when BACKUP_TEST_MODE=1 is also set (the
#   manifests never set either); in production it is ignored and the real clock is used.
# Nothing is deleted unless the new dump was verified and renamed. Pruning considers ONLY files named exactly
#   kubeclaw-YYYYmmddTHHMMSSZ.dump (what this script writes) and never deletes the file written by this run. Any other file
#   on the claim is never touched or counted: e.g. a dump an operator renamed to keep it (kubeclaw-before-upgrade.dump) is
#   never pruned. Rename a dump to keep it from the rotation.
# Signals: this script is PID 1 of the pod. busybox ash runs a trap only after the foreground command returns, and pg_dump
#   never receives the TERM, so every long step runs in the BACKGROUND and the script `wait`s for it: the trap then runs at
#   once, kills the child, the EXIT trap removes this run's partial file and the script exits non-zero. This is what happens when
#   activeDeadlineSeconds expires or the pod is deleted (kubelet: TERM, then KILL after the grace period).
# One run at a time: concurrencyPolicy Forbid stops two scheduled runs, but a manual Job is not covered, so do not start a
#   manual run while another may still be going (a run is over after activeDeadlineSeconds, 3600 s, at the latest).
set -eu

log() { echo "backup: $*"; }
die() { echo "backup: ERROR: $*" >&2; exit 1; }

PGHOST="${PGHOST:-${POSTGRES_SERVICE_HOST:-}}"
[ -n "$PGHOST" ] || die "PGHOST is empty and POSTGRES_SERVICE_HOST is not set; cannot tell where Postgres is"
export PGHOST
BACKUP_DIR="${BACKUP_DIR:-/backup}"
BACKUP_KEEP="${BACKUP_KEEP:-7}"
# 1..365, no sign, no whitespace, no leading zero (see the header): checked before anything is dumped.
case "$BACKUP_KEEP" in
  [1-9] | [1-9][0-9] | [1-9][0-9][0-9]) ;;
  *) die "BACKUP_KEEP must be a whole number from 1 to 365 without a leading zero, got '$BACKUP_KEEP'" ;;
esac
[ "$BACKUP_KEEP" -le 365 ] || die "BACKUP_KEEP must be a whole number from 1 to 365 without a leading zero, got '$BACKUP_KEEP'"
# Minutes after which an unmodified partial file counts as abandoned (see remove_stale_partials). 1..10080, no leading zero.
BACKUP_STALE_PARTIAL_MINUTES="${BACKUP_STALE_PARTIAL_MINUTES:-120}"
case "$BACKUP_STALE_PARTIAL_MINUTES" in
  [1-9] | [1-9][0-9] | [1-9][0-9][0-9] | [1-9][0-9][0-9][0-9] | [1-9][0-9][0-9][0-9][0-9]) ;;
  *) die "BACKUP_STALE_PARTIAL_MINUTES must be a whole number from 1 to 10080 without a leading zero, got '$BACKUP_STALE_PARTIAL_MINUTES'" ;;
esac
[ "$BACKUP_STALE_PARTIAL_MINUTES" -le 10080 ] || die "BACKUP_STALE_PARTIAL_MINUTES must be a whole number from 1 to 10080 without a leading zero, got '$BACKUP_STALE_PARTIAL_MINUTES'"
[ -d "$BACKUP_DIR" ] && [ -w "$BACKUP_DIR" ] || die "BACKUP_DIR '$BACKUP_DIR' is not a writable directory"

# Stale partial files: a run that was KILLED (node loss, SIGKILL after the grace period) cannot clean up after itself. A partial
# belongs to a live run only for as long as that run may last, and no run lasts past activeDeadlineSeconds (3600 s), so a partial
# not modified for over BACKUP_STALE_PARTIAL_MINUTES (default 120, comfortably more than the deadline) is dead and is removed, at
# the start of every run (so the space is free before the new dump) and again at its end. The age is the time since the file was
# last WRITTEN, so a dump that is still growing is never stale; set BACKUP_STALE_PARTIAL_MINUTES to at least twice the deadline in
# minutes when you raise activeDeadlineSeconds. A younger partial could be a manual Job's: never start a manual run while another
# may be going.
# The removal is best effort: failing to remove one is a warning, never a failure.
remove_stale_partials() {
  if find "$BACKUP_DIR" -maxdepth 1 -type f -name 'kubeclaw-*.dump.partial' -mmin "+$BACKUP_STALE_PARTIAL_MINUTES" -exec rm -f {} \; ; then
    log "removed partial files not written for over $BACKUP_STALE_PARTIAL_MINUTES minutes, if any"
  else
    log "WARNING: could not remove stale partial files"
  fi
}
remove_stale_partials

ts="$(date -u +%Y%m%dT%H%M%SZ)"
if [ "${BACKUP_TEST_MODE:-}" = 1 ] && [ -n "${BACKUP_TIMESTAMP:-}" ]; then ts="$BACKUP_TIMESTAMP"; fi
case "$ts" in
  [0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]T[0-9][0-9][0-9][0-9][0-9][0-9]Z) ;;
  *) die "bad timestamp '$ts'" ;;
esac
name="kubeclaw-$ts.dump"
final="$BACKUP_DIR/$name"
partial="$final.partial"
[ ! -e "$final" ] && [ ! -e "$partial" ] || die "$name or its partial file already exists; refusing to overwrite"

list="$(mktemp "${TMPDIR:-/tmp}/backup-list.XXXXXX")"
renamed=0
child=
cleanup() {
  rc=$?
  rm -f "$list"
  # Until the rename, this run's partial file is the only thing a failure may leave behind: remove it.
  if [ "$renamed" != 1 ]; then rm -f "$partial"; fi
  exit "$rc"
}
trap cleanup EXIT
# TERM/INT: stop the running child (pg_dump or pg_restore), then exit non-zero; the EXIT trap removes the partial file.
on_signal() {
  trap '' INT TERM
  if [ -n "$child" ]; then kill "$child" 2>/dev/null || true; wait "$child" 2>/dev/null || true; fi
  echo "backup: ERROR: interrupted by a signal; removing the partial file" >&2
  exit 143
}
trap on_signal INT TERM
# run_bg CMD...: run CMD in the background and wait for it, so that a trap can run while it is going. Returns its status.
run_bg() {
  "$@" &
  child=$!
  rc_bg=0
  wait "$child" || rc_bg=$?
  child=
  return "$rc_bg"
}

log "dumping database '${PGDATABASE:-}' on $PGHOST:${PGPORT:-5432} to $name.partial"
run_bg pg_dump --no-password --format=custom --file "$partial" || die "pg_dump failed"
log "dump written"

log "verifying the archive with pg_restore --list"
run_bg pg_restore --list --file "$list" "$partial" || die "pg_restore --list could not read the archive"
# The same pattern is in restore.sh (it refuses an archive that does not match before it empties the database): keep them equal.
grep -Eq '^[0-9]+; [0-9]+ [0-9]+ TABLE public _sqlx_migrations( |$)' "$list" ||
  die "the archive does not list the public._sqlx_migrations table; this is not a KubeClaw database dump"
log "archive readable and lists _sqlx_migrations"

mv "$partial" "$final"
renamed=1
log "renamed to $name"

# Prune: of the files named exactly kubeclaw-YYYYmmddTHHMMSSZ.dump (the UTC timestamp sorts lexically, and the shell expands
# globs in sorted order) keep the newest BACKUP_KEEP and remove the rest, but never this run's file whatever the ordering.
# Any other name is neither counted nor removed.
is_generated() {
  case "$1" in
    kubeclaw-[0-9][0-9][0-9][0-9][0-9][0-9][0-9][0-9]T[0-9][0-9][0-9][0-9][0-9][0-9]Z.dump) return 0 ;;
    *) return 1 ;;
  esac
}
total=0
for f in "$BACKUP_DIR"/kubeclaw-*.dump; do
  [ -f "$f" ] && is_generated "${f##*/}" && total=$((total + 1))
done
excess=$((total - BACKUP_KEEP))
removed=0
if [ "$excess" -gt 0 ]; then
  for f in "$BACKUP_DIR"/kubeclaw-*.dump; do
    [ "$removed" -lt "$excess" ] || break
    [ -f "$f" ] && is_generated "${f##*/}" || continue
    [ "${f##*/}" != "$name" ] || continue
    rm -f -- "$f"
    removed=$((removed + 1))
  done
fi
log "kept at most $BACKUP_KEEP generated dump(s) (never this run's), removed $removed older"

remove_stale_partials

size="$(wc -c < "$final")"
log "done $name $size bytes"
