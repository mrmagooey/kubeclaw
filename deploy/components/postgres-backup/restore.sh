#!/bin/sh
# Restore a dump written by backup.sh over a live database (docs/specs/2026-11-29-v2-postgres-safety-net.md, P3).
# POSIX sh, run by busybox ash in the postgres:16-alpine image.
#
# Environment: BACKUP_FILE (required: a bare file name matching kubeclaw-*.dump inside BACKUP_DIR), BACKUP_DIR (default
#   /backup), PGHOST (default $POSTGRES_SERVICE_HOST), PGPORT, PGUSER, PGDATABASE (the TARGET, which must already exist),
#   PGPASSWORD (never printed), FORCE=1 to proceed although other sessions are connected to the target database.
# The guard is a safety net, not a lock: scale the coordinator to 0 first. The restore is one transaction, so a failure
# leaves the database as it was.
set -eu

log() { echo "restore: $*"; }
die() { echo "restore: ERROR: $*" >&2; exit 1; }

BACKUP_DIR="${BACKUP_DIR:-/backup}"
file="${BACKUP_FILE:-}"
[ -n "$file" ] || die "BACKUP_FILE is required (a file name such as kubeclaw-20250101T021700Z.dump)"
case "$file" in
  */*) die "BACKUP_FILE must be a bare file name, not a path: '$file'" ;;
  kubeclaw-*.dump) ;;
  *) die "BACKUP_FILE must match kubeclaw-*.dump, got '$file'" ;;
esac
path="$BACKUP_DIR/$file"
[ -f "$path" ] || die "no such backup file: $path"

PGHOST="${PGHOST:-${POSTGRES_SERVICE_HOST:-}}"
[ -n "$PGHOST" ] || die "PGHOST is empty and POSTGRES_SERVICE_HOST is not set; cannot tell where Postgres is"
export PGHOST
PGDATABASE="${PGDATABASE:-kubeclaw}"
export PGDATABASE

log "verifying $file with pg_restore --list"
pg_restore --list "$path" > /dev/null || die "pg_restore --list could not read $file"

# Counts other client sessions on the target database (this connection is excluded by pid).
others="$(psql --no-psqlrc --no-password --tuples-only --no-align -v ON_ERROR_STOP=1 -c \
  "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() AND backend_type = 'client backend'")" ||
  die "could not query the target database '$PGDATABASE' (does it exist, and are the credentials right?)"
case "$others" in
  '' | *[!0-9]*) die "unexpected session count '$others'" ;;
esac
if [ "$others" -ne 0 ]; then
  if [ "${FORCE:-}" = 1 ]; then
    log "WARNING: $others other session(s) are connected to '$PGDATABASE'; continuing because FORCE=1"
  else
    die "$others other session(s) are connected to '$PGDATABASE'; stop the coordinator (scale it to 0) and retry, or set FORCE=1"
  fi
fi

log "restoring $file into '$PGDATABASE' on $PGHOST:${PGPORT:-5432}"
pg_restore --no-password --clean --if-exists --no-owner --exit-on-error --single-transaction --dbname "$PGDATABASE" "$path"
log "restore complete"

applied="$(psql --no-psqlrc --no-password --tuples-only --no-align -F ' ' -v ON_ERROR_STOP=1 -c \
  "SELECT count(*) || ' migrations applied, latest version ' || coalesce(max(version)::text, 'none') FROM _sqlx_migrations")" ||
  die "restored, but could not read _sqlx_migrations"
log "$applied"
