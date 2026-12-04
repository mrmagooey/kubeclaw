#!/bin/sh
# Restore a dump written by backup.sh over a live database (docs/specs/2026-11-29-v2-postgres-safety-net.md, P3).
# POSIX sh, run by busybox ash in the postgres:16-alpine image.
#
# Environment: BACKUP_FILE (required: a bare file name matching kubeclaw-*.dump inside BACKUP_DIR), BACKUP_DIR (default
#   /backup), PGHOST (default $POSTGRES_SERVICE_HOST), PGPORT, PGUSER, PGDATABASE (the TARGET, which must already exist),
#   PGPASSWORD (never printed), FORCE=1 to proceed although other sessions are connected to the target database.
# The guard is a safety net, not a lock: scale the coordinator to 0 first.
#
# EXACT, ALL-OR-NOTHING restore. After it the target database holds exactly what the dump holds: the script empties schema
# `public` (DROP SCHEMA public CASCADE, which also drops the pgcrypto extension that migration 0001 created) and loads the
# archive in the SAME transaction, then recreates `public` with the owner, grants and comment of a freshly initialised
# database. Objects the dump does not contain (a table, column or index a newer coordinator's migration added, extra
# _sqlx_migrations rows) are gone, so restoring an older dump rolls the schema back too and a newer coordinator can migrate
# forward again. Plain `pg_restore --clean` would leave those objects behind. Any failure leaves the database exactly as it was.
# How: pg_restore renders the archive as an SQL script that psql runs inside an explicit BEGIN ... COMMIT. COMMIT is written
# only after pg_restore exited 0, and the script also requires psql to print a marker after the COMMIT, so a truncated or
# failed stream can never be committed (no `pipefail` needed). The script is streamed, never written to disk.
# Only schema `public` is supported: a target database or archive with another user schema is refused.
# Only a KubeClaw dump is accepted: the archive must list TABLE public _sqlx_migrations (the pattern backup.sh verifies; keep the
# two equal), checked BEFORE the transaction; and the transaction itself checks, before COMMIT, that public._sqlx_migrations
# exists and has a row, so a dump that lacks it can never replace the live data even if the first check were bypassed.
# Signals: busybox ash defers a trap until the foreground command returns, so psql runs in the BACKGROUND and the script waits
# for it. On TERM/INT (activeDeadlineSeconds, pod deletion) the trap kills psql; the server rolls the open transaction back when
# the connection drops, so the database is unchanged; the script then exits non-zero.
# Restore marker: after pg_restore succeeded and before COMMIT, the same transaction creates `kubeclaw_restore` if the dump has no such
# table (a dump older than migration 0094) and inserts one row (restored_at = clock_timestamp(), dump = the file name). A dump that
# already holds marker rows keeps them; the new row has the greatest id, so the coordinator's orphan-PVC sweep stays held until an
# operator releases it (`kubeclaw-admin volume orphans release`). Never auto-released; old released_at values are never trusted.
# Test only (BACKUP_TEST_MODE=1 AND RESTORE_SKIP_PRECHECK=1; the manifests set neither): skip the pre-transaction archive check,
# so tests can prove the in-transaction check on its own.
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

list="$(mktemp "${TMPDIR:-/tmp}/restore-list.XXXXXX")"
out="$(mktemp "${TMPDIR:-/tmp}/restore-out.XXXXXX")"
child=
cleanup() { rc=$?; rm -f "$list" "$out"; exit "$rc"; }
trap cleanup EXIT
on_signal() {
  trap '' INT TERM
  if [ -n "$child" ]; then kill "$child" 2>/dev/null || true; wait 2>/dev/null || true; fi
  echo "restore: ERROR: interrupted by a signal; an open transaction is rolled back by the server, but if COMMIT had already been sent the restore may have completed: check the database before retrying" >&2
  exit 143
}
trap on_signal INT TERM

log "verifying $file with pg_restore --list"
pg_restore --list "$path" > "$list" & child=$!
rc=0; wait "$child" || rc=$?; child=
[ "$rc" = 0 ] || die "pg_restore --list could not read $file"
if [ "${BACKUP_TEST_MODE:-}" = 1 ] && [ "${RESTORE_SKIP_PRECHECK:-}" = 1 ]; then
  log "WARNING: test mode: the archive check is skipped"
else
  grep -Eq '^[0-9]+; [0-9]+ [0-9]+ TABLE public _sqlx_migrations( |$)' "$list" ||
    die "$file does not list the public._sqlx_migrations table; it is not a KubeClaw database dump, and nothing was changed"
fi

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

# Only `public` is emptied; refuse rather than leave another schema's objects behind.
other="$(psql --no-psqlrc --no-password --tuples-only --no-align -v ON_ERROR_STOP=1 -c \
  "SELECT coalesce(string_agg(nspname, ', '), '') FROM pg_namespace WHERE nspname NOT IN ('public', 'information_schema') AND nspname NOT LIKE 'pg\_%'")" ||
  die "could not list the schemas of '$PGDATABASE'"
[ -z "$other" ] || die "the target database has schema(s) other than public ($other); this restore only supports schema public"
if grep -Eq '^[0-9]+; [0-9]+ [0-9]+ SCHEMA ' "$list"; then
  die "$file contains a schema other than public; this restore only supports schema public"
fi
std="$(psql --no-psqlrc --no-password --tuples-only --no-align -v ON_ERROR_STOP=1 -c \
  "SELECT (nspowner = 'pg_database_owner'::regrole AND nspacl::text = '{pg_database_owner=UC/pg_database_owner,=U/pg_database_owner}') FROM pg_namespace WHERE nspname = 'public'")" ||
  die "could not read schema public of '$PGDATABASE'"
[ "$std" = t ] || log "WARNING: schema public of '$PGDATABASE' has a non-standard owner or privileges; it is recreated with the standard ones (owner pg_database_owner, USAGE for everyone)"

log "restoring $file into '$PGDATABASE' on $PGHOST:${PGPORT:-5432} (exact restore: schema public is replaced, in one transaction)"
rc=0
{
  # The preamble reproduces what initdb gives a new database: public owned by pg_database_owner, USAGE for everyone, comment.
  printf '%s\n' 'BEGIN;' 'SET client_min_messages = warning;' 'DROP SCHEMA IF EXISTS public CASCADE;' 'CREATE SCHEMA public;' \
    'ALTER SCHEMA public OWNER TO pg_database_owner;' 'GRANT USAGE ON SCHEMA public TO PUBLIC;' \
    "COMMENT ON SCHEMA public IS 'standard public schema';"
  if pg_restore --no-owner -f - "$path"; then
    # The restore marker (docs/specs/2026-12-01-v2-data-governance.md 9.1): the coordinator holds orphan-PVC deletion while the newest
    # kubeclaw_restore row is unreleased. The table exists in a dump of a coordinator at migration 0094 or later; for an older dump it
    # is created here. The statement between the BEGIN/END comments equals migration 0094's (crates/store/tests/restore_marker_ddl.rs).
    # The dump file name reaches SQL only as the psql variable `dump` (-v), quoted by psql.
    # pg_restore's output ends with an empty search_path, so the unqualified DDL below needs it set (it is the statement the migration runs).
    cat <<'SQL'
SET search_path = public;
-- BEGIN kubeclaw_restore
CREATE TABLE IF NOT EXISTS kubeclaw_restore (
  id          BIGSERIAL PRIMARY KEY,
  restored_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
  dump        TEXT,
  released_at TIMESTAMPTZ,
  released_by UUID
);
-- END kubeclaw_restore
INSERT INTO kubeclaw_restore (restored_at, dump) VALUES (clock_timestamp(), :'dump');
SQL
    # Checked inside the transaction, before COMMIT: the restored database must be a KubeClaw one.
    printf '%s\n' 'DO $$ BEGIN' \
      "  IF to_regclass('public._sqlx_migrations') IS NULL THEN RAISE EXCEPTION 'the archive did not create public._sqlx_migrations; not a KubeClaw dump'; END IF;" \
      "  IF NOT EXISTS (SELECT 1 FROM public._sqlx_migrations) THEN RAISE EXCEPTION 'public._sqlx_migrations is empty; not a KubeClaw dump'; END IF;" \
      'END $$;'
    printf '%s\n' 'COMMIT;' '\echo restore_committed'
  else
    echo "restore: ERROR: pg_restore could not render $file; the transaction is rolled back" >&2
    printf '%s\n' "DO \$\$ BEGIN RAISE EXCEPTION 'pg_restore failed'; END \$\$;"
  fi
} | psql --no-psqlrc --no-password --set ON_ERROR_STOP=1 --quiet -v dump="$file" --dbname "$PGDATABASE" > "$out" &
child=$!
wait "$child" || rc=$?
child=
if [ "$rc" -ne 0 ] || ! grep -q '^restore_committed$' "$out"; then
  die "the restore did not commit (psql exit $rc); the database is unchanged"
fi
log "restore complete"

applied="$(psql --no-psqlrc --no-password --tuples-only --no-align -F ' ' -v ON_ERROR_STOP=1 -c \
  "SELECT count(*) || ' migrations applied, latest version ' || coalesce(max(version)::text, 'none') FROM _sqlx_migrations")" ||
  die "restored, but could not read _sqlx_migrations"
log "$applied"
