#!/bin/sh
# Logical backup of the bundled Postgres to $BACKUP_DIR (docs/specs/2026-11-29-v2-postgres-safety-net.md, P2).
# POSIX sh, run by busybox ash in the postgres:16-alpine image; it does not rely on `set -o pipefail` (no pipelines of
# consequence are used: every stage writes a file and is checked on its own).
#
# Environment: PGHOST (default $POSTGRES_SERVICE_HOST), PGPORT, PGUSER, PGDATABASE, PGPASSWORD (never printed),
#   BACKUP_DIR (default /backup), BACKUP_KEEP (default 7, a positive integer).
#   An empty BACKUP_KEEP is treated as unset (default 7). BACKUP_TIMESTAMP is TEST ONLY: it replaces the UTC clock reading
#   so tests can make distinct names within one second, and is honoured only when BACKUP_TEST_MODE=1 is also set (the
#   manifests never set either); in production it is ignored and the real clock is used.
# Nothing is deleted unless the new dump was verified and renamed. Pruning considers ONLY files named exactly
#   kubeclaw-YYYYmmddTHHMMSSZ.dump (what this script writes) and never deletes the file written by this run. Any other file
#   on the claim is never touched or counted: e.g. a dump an operator renamed to keep it (kubeclaw-before-upgrade.dump) is
#   never pruned. Rename a dump to keep it from the rotation.
set -eu

log() { echo "backup: $*"; }
die() { echo "backup: ERROR: $*" >&2; exit 1; }

PGHOST="${PGHOST:-${POSTGRES_SERVICE_HOST:-}}"
[ -n "$PGHOST" ] || die "PGHOST is empty and POSTGRES_SERVICE_HOST is not set; cannot tell where Postgres is"
export PGHOST
BACKUP_DIR="${BACKUP_DIR:-/backup}"
BACKUP_KEEP="${BACKUP_KEEP:-7}"
case "$BACKUP_KEEP" in
  '' | *[!0-9]*) die "BACKUP_KEEP must be a positive integer, got '$BACKUP_KEEP'" ;;
esac
[ "$BACKUP_KEEP" -ge 1 ] || die "BACKUP_KEEP must be a positive integer, got '$BACKUP_KEEP'"
[ -d "$BACKUP_DIR" ] && [ -w "$BACKUP_DIR" ] || die "BACKUP_DIR '$BACKUP_DIR' is not a writable directory"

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
cleanup() {
  rc=$?
  rm -f "$list"
  # Until the rename, this run's partial file is the only thing a failure may leave behind: remove it.
  if [ "$renamed" != 1 ]; then rm -f "$partial"; fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

log "dumping database '${PGDATABASE:-}' on $PGHOST:${PGPORT:-5432} to $name.partial"
pg_dump --no-password --format=custom --file "$partial"
log "dump written"

log "verifying the archive with pg_restore --list"
pg_restore --list "$partial" > "$list" || die "pg_restore --list could not read the archive"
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

# Stale partial files: concurrencyPolicy Forbid means no scheduled run is in progress, but a manual Job could be, so only
# partial files untouched for over 24 hours are removed. The dump is already safe, so a failure here is only a warning.
find "$BACKUP_DIR" -maxdepth 1 -type f -name 'kubeclaw-*.dump.partial' -mmin +1440 -exec rm -f {} \; ||
  log "WARNING: could not remove stale partial files (the new dump is unaffected)"
log "removed partial files older than 24 hours, if any"

size="$(wc -c < "$final")"
log "done $name $size bytes"
