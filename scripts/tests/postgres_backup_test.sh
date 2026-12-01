#!/usr/bin/env bash
# scripts/tests/postgres_backup_test.sh - runs the REAL backup.sh and restore.sh of the postgres-backup component
# (deploy/components/postgres-backup, docs/specs/2026-11-29-v2-postgres-safety-net.md P2/P3/P10) against a throwaway Postgres.
#
# The server and the script runs use the very image string in deploy/base/postgres.yaml. The scripts run in a second container
# that mirrors the pod: uid 70, read-only root filesystem, --cap-drop ALL, tmpfs /tmp, /backup a bind mount owned by uid 70,
# /scripts read-only, the env the manifests set. Needs docker; when docker is unavailable the script prints a loud
# "SKIPPED: docker not available" line and exits 0, unless REQUIRE_DOCKER=1 is set, which makes the absence a failure (for CI).
# The test database is built from the repository's REAL migrations (crates/store/migrations/*.sql) so dumps hold every object
# type the schema uses.
# Standalone (no cluster, not part of cargo test): `scripts/tests/postgres_backup_test.sh`.
# Everything it creates is named kc-pgtest-$$* and removed on exit.
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../.." && pwd)"
COMP="$REPO/deploy/components/postgres-backup"
FAILS=0
ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
check() { if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi; }  # check DESC EXIT-CODE

if ! command -v docker >/dev/null 2>&1 || ! docker info >/dev/null 2>&1; then
  echo "SKIPPED: docker not available (postgres_backup_test.sh needs it for a throwaway Postgres)"
  if [ "${REQUIRE_DOCKER:-}" = 1 ]; then echo "FAIL - REQUIRE_DOCKER=1 and docker is not available"; exit 1; fi
  exit 0
fi

IMAGE="$(grep -o 'postgres:16-alpine@sha256:[0-9a-f]\{64\}' "$REPO/deploy/base/postgres.yaml" | head -1)"
[ -n "$IMAGE" ] || { echo "FAIL - no digest-pinned postgres image in deploy/base/postgres.yaml"; exit 1; }
RUN="kc-pgtest-$$"
NET="$RUN-net"
SRV="$RUN"
PW="pw-$RANDOM-$RANDOM"
T="$(mktemp -d)"; chmod 755 "$T"
BK="$T/backup"; SC="$T/scripts"
mkdir -p "$BK" "$SC"; chmod 755 "$BK" "$SC"
cp "$COMP/backup.sh" "$COMP/restore.sh" "$SC/"; chmod 644 "$SC"/*.sh

root() { # root SH-SNIPPET: run as root in a helper container with /backup mounted (setup and cleanup only)
  docker run --rm --name "$RUN-root" --user 0 -v "$BK:/backup" --entrypoint sh "$IMAGE" -c "$1"
}
cleanup() {
  docker rm -f "$SRV" >/dev/null 2>&1
  docker ps -aq --filter "name=^/$RUN(-|\$)" | xargs -r docker rm -f >/dev/null 2>&1
  [ -d "$BK" ] && root 'rm -rf /backup/* /backup/.[!.]*' >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
  rm -rf "$T"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

echo "image: $IMAGE"
docker network create "$NET" >/dev/null || { echo "FAIL - cannot create network"; exit 1; }
docker run -d --name "$SRV" --network "$NET" -v "$REPO/crates/store/migrations:/mig:ro" -e POSTGRES_USER=kubeclaw -e POSTGRES_DB=kubeclaw -e POSTGRES_PASSWORD="$PW" \
  "$IMAGE" >/dev/null || { echo "FAIL - cannot start postgres"; exit 1; }
root 'chown 70:70 /backup' || { echo "FAIL - cannot chown the backup dir"; exit 1; }

sql() { # sql DB QUERY -> tuples only; the client runs inside the server container
  docker exec -e PGPASSWORD="$PW" "$SRV" psql -X -At -U kubeclaw -h 127.0.0.1 -d "$1" -v ON_ERROR_STOP=1 -c "$2"
}
for _ in $(seq 1 60); do
  [ "$(sql postgres 'select 1' 2>/dev/null)" = 1 ] && break
  sleep 1
done
[ "$(sql postgres 'select 1' 2>/dev/null)" = 1 ] || { echo "FAIL - postgres did not become ready"; docker logs "$SRV" | tail -20; exit 1; }
IP="$(docker inspect -f "{{(index .NetworkSettings.Networks \"$NET\").IPAddress}}" "$SRV")"

sql postgres "CREATE DATABASE nomig" >/dev/null; sql postgres "CREATE DATABASE scratch" >/dev/null
sql postgres "CREATE DATABASE schdb" >/dev/null; sql postgres "CREATE DATABASE othersch" >/dev/null
sql postgres "CREATE DATABASE dba" >/dev/null; sql postgres "CREATE DATABASE dbrole" >/dev/null

mk_sqlx() { # the table sqlx creates (version, description, installed_on, success, checksum, execution_time)
  sql "$1" "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, description TEXT NOT NULL, installed_on TIMESTAMPTZ NOT NULL DEFAULT now(),
    success BOOLEAN NOT NULL, checksum BYTEA NOT NULL, execution_time BIGINT NOT NULL)" >/dev/null
}
migrate() { # migrate DB FROM TO: apply the real migration files FROM..TO (numeric) in order, one transaction each, recording rows
  docker exec -e PGPASSWORD="$PW" -e PGOPTIONS='-c client_min_messages=warning' "$SRV" sh -c '
    db=$1; from=$2; to=$3; cd /mig
    for f in $(ls *.sql | sort); do
      n=$(echo "${f%%_*}" | sed "s/^0*//")
      [ "$n" -ge "$from" ] && [ "$n" -le "$to" ] || continue
      psql -X -q -o /dev/null -U kubeclaw -h 127.0.0.1 -d "$db" -v ON_ERROR_STOP=1 --single-transaction -f "$f" || { echo "migration $f failed" >&2; exit 1; }
      d="${f#*_}"; d="${d%.sql}"
      psql -X -q -o /dev/null -U kubeclaw -h 127.0.0.1 -d "$db" -v ON_ERROR_STOP=1 -c \
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES ($n, \$\$$d\$\$, true, \$\$\\x00\$\$, 1)" || exit 1
    done' sh "$@"
}
user_tables() { # a few user tables of the test's own (they are part of every dump)
  sql "$1" "CREATE TABLE items AS SELECT g AS id, md5(g::text) AS name FROM generate_series(1,20000) g;
            CREATE TABLE tags (tag text PRIMARY KEY); INSERT INTO tags VALUES ('a'),('b');" >/dev/null
}
mk_sqlx kubeclaw
migrate kubeclaw 1 9999 || { echo "FAIL - cannot apply the real migrations"; exit 1; }
LATEST="$(sql kubeclaw 'SELECT max(version) FROM _sqlx_migrations')"
NMIG="$(sql kubeclaw 'SELECT count(*) FROM _sqlx_migrations')"
user_tables kubeclaw
echo "real migrations applied: $NMIG, latest $LATEST"
sql nomig "CREATE TABLE only_data (x int); INSERT INTO only_data VALUES (1);" >/dev/null
sql othersch "CREATE SCHEMA s; CREATE TABLE s._sqlx_migrations (x int);" >/dev/null
sql schdb "CREATE TABLE _sqlx_migrations (version bigint); CREATE SCHEMA s; CREATE TABLE s.t (x int);" >/dev/null
mk_sqlx dbrole; sql dbrole "CREATE TABLE items (id int); CREATE ROLE kc_pgtest_r; GRANT SELECT ON items TO kc_pgtest_r;" >/dev/null

# kubeclaw_restore (the restore marker, migration 0094; restore.sh adds a row and, for a dump older than 0094, the table itself) is
# excluded from every exactness snapshot, with its sequence: a restored database legitimately differs from a plain pg_restore of the
# same dump by that table. Its DDL equality with the migration is crates/store/tests/restore_marker_ddl.rs; its rows are checked below.
snap() { # snap [pg_dump options] DB -> md5 of the dump text (without the random \restrict tokens)
  docker exec -e PGPASSWORD="$PW" "$SRV" sh -c 'pg_dump -U kubeclaw -h 127.0.0.1 --no-owner -T "kubeclaw_restore*" "$@" | grep -Ev "^.(un)?restrict " | md5sum' sh "$@"
}
snaptxt() { docker exec -e PGPASSWORD="$PW" "$SRV" sh -c 'pg_dump -U kubeclaw -h 127.0.0.1 --no-owner -T "kubeclaw_restore*" "$@" | grep -Ev "^.(un)?restrict "' sh "$@"; }
restore_rows() { sql "$1" "SELECT count(*) FROM kubeclaw_restore"; }  # restore_rows DB
pubmeta() { sql "$1" "SELECT nspowner::regrole || ' ' || coalesce(nspacl::text,'') || ' ' || coalesce(obj_description(oid,'pg_namespace'),'') FROM pg_namespace WHERE nspname='public'"; }
migs() { sql "$1" "SELECT string_agg(version||':'||description, ',' ORDER BY version) FROM _sqlx_migrations"; }
fingerprint() { snap "$1"; }
fresh_from() { # fresh_from DUMPFILE DB: a brand new database loaded from the dump with plain pg_restore (the reference result)
  sql postgres "DROP DATABASE IF EXISTS $2" >/dev/null 2>&1; sql postgres "CREATE DATABASE $2" >/dev/null
  docker run --rm --name "$RUN-fresh" --network "$NET" --user 70:70 -v "$BK:/backup:ro" -e PGPASSWORD="$PW" "$IMAGE" \
    pg_restore --no-owner -h "$IP" -U kubeclaw -d "$2" "/backup/$1" 2>&1
}
extra_exists() { [ "$(sql kubeclaw "SELECT to_regclass('public.extra') IS NOT NULL")" = t ]; }

# job SCRIPT [-e VAR=val ...] -> OUT, RC. The env is what the manifests set; PGHOST is left unset so the scripts default it
# from POSTGRES_SERVICE_HOST, exactly as in the pod. Later -e flags win.
job() {
  local script="$1"; shift
  # BACKUP_TIMESTAMP is a test-only override that backup.sh honours only with BACKUP_TEST_MODE=1: set it for the tests that
  # use the override, unless the test passes BACKUP_TEST_MODE itself.
  local tm=()
  case " $* " in *BACKUP_TEST_MODE*) ;; *BACKUP_TIMESTAMP*) tm=(-e BACKUP_TEST_MODE=1) ;; esac
  OUT="$(docker run --rm --name "$RUN-job" --network "$NET" --user 70:70 --read-only --cap-drop ALL \
    --security-opt no-new-privileges --tmpfs /tmp:rw,mode=1777 -v "$BK:/backup" -v "$SC:/scripts:ro" \
    -e PGPASSWORD="$PW" -e PGUSER=kubeclaw -e PGDATABASE=kubeclaw -e PGPORT=5432 -e HOME=/tmp -e BACKUP_DIR=/backup \
    -e BACKUP_KEEP=7 -e POSTGRES_SERVICE_HOST="$IP" "${tm[@]}" "$@" \
    "$IMAGE" /bin/sh "/scripts/$script" 2>&1)"
  RC=$?
}
listing() { ls -A "$BK" | sort; }
dumps() { ls "$BK" | grep -E '^kubeclaw-.*\.dump$' | sort; }
has() { printf '%s\n' "$OUT" | grep -Fq -- "$1"; }
clear_dir() { root 'rm -rf /backup/* /backup/.[!.]*'; }
# job_start NAME SCRIPT [docker-run options before the image, e.g. -v ... -e PATH=...] -> the same container as job(), detached and
# kept (no --rm) so that a test can signal it and read its exit code: `docker kill -s TERM $RUN-NAME`, `docker wait`, `docker logs`.
job_start() {
  local name="$1" script="$2"; shift 2
  docker run -d --name "$RUN-$name" --network "$NET" --user 70:70 --read-only --cap-drop ALL \
    --security-opt no-new-privileges --tmpfs /tmp:rw,mode=1777 -v "$BK:/backup" -v "$SC:/scripts:ro" \
    -e PGPASSWORD="$PW" -e PGUSER=kubeclaw -e PGDATABASE=kubeclaw -e PGPORT=5432 -e HOME=/tmp -e BACKUP_DIR=/backup \
    -e BACKUP_KEEP=7 -e POSTGRES_SERVICE_HOST="$IP" "$@" \
    "$IMAGE" /bin/sh "/scripts/$script" >/dev/null
}
# term_and_wait NAME -> SECS (whole seconds from the TERM to the exit) and CODE (the container's exit code); removes the container.
term_and_wait() {
  local t0 t1
  t0=$(date +%s.%N); docker kill -s TERM "$RUN-$1" >/dev/null
  CODE="$(timeout 60 docker wait "$RUN-$1")"
  t1=$(date +%s.%N); SECS="$(echo "$t1 - $t0" | bc 2>/dev/null || awk "BEGIN{print $t1 - $t0}")"
  OUT="$(docker logs "$RUN-$1" 2>&1)"
  docker rm -f "$RUN-$1" >/dev/null 2>&1
}
quick() { awk "BEGIN{exit !($SECS < 5)}"; }
wait_for() { # wait_for SECONDS CMD...: poll until CMD succeeds
  local n=$(($1 * 2)); shift
  while [ "$n" -gt 0 ]; do "$@" && return 0; n=$((n - 1)); sleep 0.5; done; return 1
}
have_partial() { ls "$BK" | grep -q '\.partial$'; }
foreign_dump() { # foreign_dump DB FILE: a plain pg_dump (custom format) of DB, placed in the claim under FILE
  docker run --rm --name "$RUN-fd" --network "$NET" --user 70:70 -v "$BK:/backup" -e PGPASSWORD="$PW" "$IMAGE" \
    pg_dump -Fc -h "$IP" -U kubeclaw -f "/backup/$2" "$1"
}

echo "== backup: a normal run"
job backup.sh
[ "$RC" = 0 ]; check "backup exits 0" "$?"
[ "$(dumps | wc -l)" = 1 ] && dumps | grep -Eq '^kubeclaw-[0-9]{8}T[0-9]{6}Z\.dump$'; check "one dump named kubeclaw-<UTC timestamp>.dump" "$?"
[ -z "$(ls "$BK" | grep partial)" ]; check "no .partial file is left" "$?"
has "done kubeclaw-"; check "the final line names the file and its size" "$?"
! has "$PW"; check "the password is never printed" "$?"
echo "$OUT" | sed 's/^/     | /'

echo "== backup: pruning (BACKUP_KEEP=2, three runs)"
clear_dir
root 'echo n > /backup/notes.txt; echo x > /backup/other.dump; echo x > /backup/kubeclaw-20990101T000000Z.dump.partial
      echo x > /backup/kubeclaw-20200101T000000Z.dump.partial; touch -d "2020-01-01 00:00:00" /backup/kubeclaw-20200101T000000Z.dump.partial'
for n in 1 2 3; do
  job backup.sh -e BACKUP_KEEP=2 -e "BACKUP_TIMESTAMP=2030010${n}T000000Z"
  [ "$RC" = 0 ]; check "run $n exits 0" "$?"
done
[ "$(dumps)" = "$(printf 'kubeclaw-20300102T000000Z.dump\nkubeclaw-20300103T000000Z.dump')" ]; check "only the newest two dumps remain" "$?"
[ -f "$BK/notes.txt" ] && [ -f "$BK/other.dump" ]; check "unrelated files (notes.txt, other.dump) are never deleted" "$?"
[ ! -e "$BK/kubeclaw-20200101T000000Z.dump.partial" ]; check "a stale (old) partial file is removed" "$?"
[ -e "$BK/kubeclaw-20990101T000000Z.dump.partial" ]; check "a fresh partial file (possibly in progress) is kept" "$?"
job backup.sh -e BACKUP_KEEP=2 -e BACKUP_TIMESTAMP=20300103T000000Z
[ "$RC" != 0 ] && has "already exists"; check "an existing dump name is never overwritten" "$?"

echo "== backup: failure safety"
clear_dir
job backup.sh -e BACKUP_TIMESTAMP=20300101T000000Z
before="$(listing)"
job backup.sh -e PGPASSWORD=wrong -e BACKUP_KEEP=1 -e BACKUP_TIMESTAMP=20300102T000000Z
[ "$RC" != 0 ]; check "a wrong password fails" "$?"
[ "$(listing)" = "$before" ]; check "...and leaves the existing dump intact with no partial file" "$?"
job backup.sh -e PGHOST=127.0.0.1 -e BACKUP_KEEP=1 -e BACKUP_TIMESTAMP=20300102T000000Z
[ "$RC" != 0 ] && [ "$(listing)" = "$before" ]; check "an unreachable server fails and changes nothing" "$?"
job backup.sh -e PGDATABASE=nomig -e BACKUP_KEEP=1 -e BACKUP_TIMESTAMP=20300102T000000Z
[ "$RC" != 0 ] && has "_sqlx_migrations"; check "an archive without _sqlx_migrations fails verification" "$?"
[ "$(listing)" = "$before" ]; check "...and is not renamed (no new dump, no partial), nothing pruned" "$?"
for k in 0 -1 abc 1.5 08 010 00 " 7" "7 " 366 1000 ""; do
  [ -n "$k" ] || continue
  job backup.sh -e "BACKUP_KEEP=$k"
  [ "$RC" != 0 ] && has "BACKUP_KEEP" && ! has "dumping" && [ "$(listing)" = "$before" ]; check "BACKUP_KEEP=$k fails before dumping" "$?"
done
job backup.sh -e BACKUP_DIR=/nonexistent
[ "$RC" != 0 ] && has "not a writable directory"; check "an unwritable BACKUP_DIR fails clearly" "$?"
job backup.sh -e POSTGRES_SERVICE_HOST=
[ "$RC" != 0 ] && has "PGHOST is empty"; check "empty PGHOST without POSTGRES_SERVICE_HOST fails with the clear message" "$?"
job backup.sh -e POSTGRES_SERVICE_HOST= -e "PGHOST=$IP" -e BACKUP_TIMESTAMP=20300105T000000Z
[ "$RC" = 0 ]; check "an explicit PGHOST works without POSTGRES_SERVICE_HOST" "$?"
job backup.sh -e BACKUP_TIMESTAMP=20300106T000000Z
[ "$RC" = 0 ]; check "PGHOST defaults from POSTGRES_SERVICE_HOST" "$?"

echo "== backup: hand-placed files are never pruned and never counted"
clear_dir
root 'echo x > /backup/kubeclaw-before-upgrade.dump; echo x > /backup/kubeclaw-foo.dump; echo x > /backup/kubeclaw-20991231T235959Z.dump.partial'
for n in 1 2 3; do job backup.sh -e BACKUP_KEEP=2 -e "BACKUP_TIMESTAMP=2030010${n}T000000Z"; done
[ -f "$BK/kubeclaw-before-upgrade.dump" ] && [ -f "$BK/kubeclaw-foo.dump" ]; check "kubeclaw-before-upgrade.dump and kubeclaw-foo.dump survive every prune" "$?"
[ "$(ls "$BK" | grep -Ec '^kubeclaw-[0-9]{8}T[0-9]{6}Z\.dump$')" = 2 ] && [ -f "$BK/kubeclaw-20300102T000000Z.dump" ] && [ -f "$BK/kubeclaw-20300103T000000Z.dump" ]; check "they do not count toward keep-N: the newest two generated dumps remain" "$?"
job backup.sh -e BACKUP_KEEP=1 -e BACKUP_TIMESTAMP=20300104T000000Z
[ "$RC" = 0 ] && [ -f "$BK/kubeclaw-20300104T000000Z.dump" ] && [ "$(ls "$BK" | grep -Ec '^kubeclaw-[0-9]{8}T[0-9]{6}Z\.dump$')" = 1 ] && [ -f "$BK/kubeclaw-before-upgrade.dump" ] && [ -f "$BK/kubeclaw-foo.dump" ]; check "BACKUP_KEEP=1 keeps the new dump and the hand-placed files" "$?"
job backup.sh -e BACKUP_KEEP=1 -e BACKUP_TIMESTAMP=20200101T000000Z
[ "$RC" = 0 ] && [ -f "$BK/kubeclaw-20200101T000000Z.dump" ] && [ ! -e "$BK/kubeclaw-20300104T000000Z.dump" ] && [ -f "$BK/kubeclaw-foo.dump" ]; check "BACKUP_KEEP=1 with an OLD BACKUP_TIMESTAMP (test mode): the new file survives, the newer generated dump is pruned" "$?"
job backup.sh -e BACKUP_KEEP=2 -e BACKUP_TIMESTAMP=20190101T000000Z
job backup.sh -e BACKUP_KEEP=2 -e BACKUP_TIMESTAMP=20180101T000000Z
[ -f "$BK/kubeclaw-20180101T000000Z.dump" ] && [ -f "$BK/kubeclaw-20200101T000000Z.dump" ] && [ ! -e "$BK/kubeclaw-20190101T000000Z.dump" ]; check "BACKUP_KEEP=2, oldest-named new file: it survives and the oldest OTHER dump is pruned" "$?"

echo "== backup: BACKUP_TIMESTAMP is test only"
clear_dir
job backup.sh -e BACKUP_TIMESTAMP=20200101T000000Z -e BACKUP_TEST_MODE=
[ "$RC" = 0 ] && [ ! -e "$BK/kubeclaw-20200101T000000Z.dump" ] && [ "$(dumps | wc -l)" = 1 ]; check "BACKUP_TIMESTAMP without BACKUP_TEST_MODE is ignored" "$?"
dumps | grep -Eq "^kubeclaw-($(date -u +%Y%m%d)|$(date -u -d yesterday +%Y%m%d))T[0-9]{6}Z\.dump$"; check "...the real clock was used" "$?"
clear_dir
job backup.sh -e BACKUP_TIMESTAMP=20200101T000000Z -e BACKUP_TEST_MODE=0
[ "$RC" = 0 ] && [ ! -e "$BK/kubeclaw-20200101T000000Z.dump" ]; check "BACKUP_TEST_MODE=0 does not enable it either" "$?"
before="$(listing)"
for bad in garbage 2030-01-01 20300101T00000Z 20300101T000000 ../x; do
  job backup.sh -e "BACKUP_TIMESTAMP=$bad" -e BACKUP_TEST_MODE=1
  [ "$RC" != 0 ] && has "bad timestamp" && [ "$(listing)" = "$before" ]; check "a malformed override '$bad' is rejected and nothing changes" "$?"
done

echo "== backup: verification needs public._sqlx_migrations"
clear_dir
job backup.sh -e PGDATABASE=othersch
[ "$RC" != 0 ] && has "_sqlx_migrations" && [ -z "$(listing)" ]; check "a _sqlx_migrations table in another schema does not pass verification (no file left)" "$?"

echo "== backup: signals (the script is PID 1; TERM must stop it promptly and leave no partial file)"
clear_dir
job backup.sh -e BACKUP_TIMESTAMP=20300401T000000Z
before="$(listing)"
docker exec -d -e PGPASSWORD="$PW" "$SRV" psql -X -U kubeclaw -h 127.0.0.1 -d kubeclaw -c 'BEGIN; LOCK TABLE items IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(600);' >/dev/null
holder_up() { [ "$(sql kubeclaw "select count(*) from pg_locks l join pg_class c on c.oid=l.relation where c.relname='items' and l.mode='AccessExclusiveLock' and l.granted")" = 1 ]; }
wait_for 20 holder_up; check "fixture: a session holds an exclusive lock on items, so pg_dump will block" "$?"
job_start sigbk backup.sh -e BACKUP_TIMESTAMP=20300402T000000Z -e BACKUP_TEST_MODE=1
dump_blocked() { [ "$(sql postgres "select count(*) from pg_stat_activity where application_name='pg_dump' and wait_event_type='Lock'")" -ge 1 ]; }
wait_for 20 dump_blocked && have_partial; check "pg_dump is running (blocked on the lock) and its .partial file exists" "$?"
term_and_wait sigbk
echo "     exit $CODE after $SECS s: $(echo "$OUT" | tail -2 | tr '\n' '|')"
[ "$CODE" = 143 ] && quick; check "TERM to PID 1 ends the run promptly (< 5 s) with exit code 143, not the 137 of a later SIGKILL" "$?"
[ "$(listing)" = "$before" ]; check "...the partial file is gone and the earlier dump is intact" "$?"
gone() { [ "$(sql postgres "select count(*) from pg_stat_activity where application_name='pg_dump'")" = 0 ]; }
wait_for 10 gone; check "...and the pg_dump connection is gone from the server" "$?"
sql postgres "select pg_terminate_backend(pid) from pg_stat_activity where datname='kubeclaw' and query like 'BEGIN; LOCK TABLE%'" >/dev/null

# The verification step has the same structure; slow pg_restore --list down with a shim ahead of the real one on PATH.
mkdir -p "$T/shim"; chmod 755 "$T/shim"
printf '#!/bin/sh\nexec sleep 600\n' > "$T/shim/pg_restore"; chmod 755 "$T/shim/pg_restore"
job_start sigls backup.sh -v "$T/shim:/shim:ro" -e "PATH=/shim:/usr/local/bin:/usr/bin:/bin" -e BACKUP_TIMESTAMP=20300403T000000Z -e BACKUP_TEST_MODE=1
shim_up() { docker logs "$RUN-sigls" 2>&1 | grep -q 'verifying the archive'; }
wait_for 30 shim_up; check "the verification step is running (pg_restore --list replaced by a sleeping shim)" "$?"
[ ! -e "$BK/kubeclaw-20300403T000000Z.dump" ] && [ -e "$BK/kubeclaw-20300403T000000Z.dump.partial" ]; check "...the finished dump is still a .partial file" "$?"
term_and_wait sigls
[ "$CODE" = 143 ] && quick && [ "$(listing)" = "$before" ]; check "TERM during verification: exit 143 in $SECS s, partial removed, earlier dump intact, nothing renamed" "$?"

echo "== backup: stale partial files are removed at the START of a run, and only when older than 2 hours"
clear_dir
root "echo x > /backup/kubeclaw-20200101T000000Z.dump.partial; echo x > /backup/kubeclaw-20200102T000000Z.dump.partial; echo x > /backup/kubeclaw-20200103T000000Z.dump.partial
      touch -d '$(date -u -d '3 hours ago' '+%Y-%m-%d %H:%M:%S')' /backup/kubeclaw-20200101T000000Z.dump.partial
      touch -d '$(date -u -d '90 minutes ago' '+%Y-%m-%d %H:%M:%S')' /backup/kubeclaw-20200102T000000Z.dump.partial"
job backup.sh -e PGPASSWORD=wrong -e BACKUP_TIMESTAMP=20300404T000000Z
[ "$RC" != 0 ] && [ ! -e "$BK/kubeclaw-20200101T000000Z.dump.partial" ] && [ -e "$BK/kubeclaw-20200102T000000Z.dump.partial" ] && [ -e "$BK/kubeclaw-20200103T000000Z.dump.partial" ]; check "a run that fails to dump still removed the 3-hour-old partial at its start; the 90-minute-old and the fresh ones stay" "$?"
has "removed partial files not written for over 120 minutes"; check "the log line appears when the cleanup succeeded" "$?"
# The threshold is a setting: at 60 minutes the 90-minute-old partial goes too and the fresh one stays.
job backup.sh -e PGPASSWORD=wrong -e BACKUP_TIMESTAMP=20300405T000000Z -e BACKUP_STALE_PARTIAL_MINUTES=60
[ ! -e "$BK/kubeclaw-20200102T000000Z.dump.partial" ] && [ -e "$BK/kubeclaw-20200103T000000Z.dump.partial" ]; check "BACKUP_STALE_PARTIAL_MINUTES=60 removes the 90-minute-old partial and keeps the fresh one" "$?"
for m in 0 -5 abc 060 " 60" 10081 100000; do
  job backup.sh -e "BACKUP_STALE_PARTIAL_MINUTES=$m"
  [ "$RC" != 0 ] && has "BACKUP_STALE_PARTIAL_MINUTES must be" && [ -e "$BK/kubeclaw-20200103T000000Z.dump.partial" ] && [ -z "$(ls "$BK" | grep -v partial || true)" ]; check "BACKUP_STALE_PARTIAL_MINUTES='$m' is refused before anything is dumped or removed" "$?"
done
job backup.sh -e BACKUP_DIR=/backup/nonexistent
! has "removed partial files"; check "no cleanup log line when the directory check failed first" "$?"

echo "== restore: fixture (the real schema plus 16 MB of random bytea)"
clear_dir
sql kubeclaw "CREATE TABLE blobs (id int PRIMARY KEY, data bytea NOT NULL);
  INSERT INTO blobs SELECT g, (SELECT decode(string_agg(md5(g::text||k::text||random()::text),''),'hex') FROM generate_series(1,65536) k) FROM generate_series(1,16) g;" >/dev/null
job backup.sh -e BACKUP_TIMESTAMP=20300101T000000Z
GOOD=kubeclaw-20300101T000000Z.dump
[ "$RC" = 0 ]; check "dump of the real schema written ($(sql kubeclaw "select pg_size_pretty(pg_database_size('kubeclaw'))") database)" "$?"
# The reference is a brand new database loaded from the dump with plain pg_restore: Postgres re-deparses some CHECK expressions
# when a dump is loaded, so the migrated original is not byte-identical to its own round trip.
fresh_from "$GOOD" ref_good
S0="$(snap ref_good)"; RS0="$(snap --schema-only ref_good)"
[ -n "$S0" ] && [ "$(snap --schema-only kubeclaw)" != "" ]; check "reference database loaded from the dump" "$?"
echo "     state of the dump: $S0"
FRESH_PUB="$(pubmeta kubeclaw)"
echo "     public schema of a fresh database: $FRESH_PUB"
# Diverge from the dump: rows added and removed, a dumped table dropped, extra objects that are NOT in the dump (a table with an
# FK to a dumped table, a column and an index on a dumped table, a newer migration row).
diverge() { sql kubeclaw "
  INSERT INTO items VALUES (20001,'new'); DELETE FROM items WHERE id <= 100; DROP TABLE tags;
  CREATE TABLE extra (x int REFERENCES blobs(id)); INSERT INTO extra VALUES (7);
  ALTER TABLE items ADD COLUMN junk int; CREATE INDEX items_junk_idx ON items (junk);
  INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (999999,'newer',true,'\x00',1);" >/dev/null; }
diverge
S1="$(snap kubeclaw)"
[ "$S1" != "$S0" ]; check "fixture: the live database now differs from the dump" "$?"
for bf in "" CHANGEME "../$GOOD" "sub/$GOOD" "/backup/$GOOD" kubeclaw-nonexistent.dump "$GOOD.partial" other.txt; do
  job restore.sh -e "BACKUP_FILE=$bf"
  [ "$RC" != 0 ] && ! has "restoring"; check "BACKUP_FILE='$bf' is rejected before any restore" "$?"
done
[ "$(snap kubeclaw)" = "$S1" ]; check "...and the database is unchanged" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e POSTGRES_SERVICE_HOST=
[ "$RC" != 0 ] && has "PGHOST is empty"; check "restore with no host fails clearly" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e PGDATABASE=nosuchdb
[ "$RC" != 0 ] && has "could not query the target database"; check "restore into a database that does not exist fails clearly" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e PGDATABASE=othersch
[ "$RC" != 0 ] && has "other than public"; check "a target database with a second schema is refused, not half-restored" "$?"
job backup.sh -e PGDATABASE=schdb -e BACKUP_TIMESTAMP=20300109T000000Z
SCHDUMP=kubeclaw-20300109T000000Z.dump
job restore.sh -e "BACKUP_FILE=$SCHDUMP" -e PGDATABASE=scratch
[ "$RC" != 0 ] && has "contains a schema other than public" && [ "$(sql scratch "select count(*) from pg_tables where schemaname='public'")" = 0 ]; check "an archive that contains a second schema is refused" "$?"

echo "== restore: guard on other sessions"
docker exec -d -e PGPASSWORD="$PW" "$SRV" psql -X -U kubeclaw -h 127.0.0.1 -d nomig -c 'select pg_sleep(300)' >/dev/null
for _ in $(seq 1 20); do
  [ "$(sql nomig "select count(*) from pg_stat_activity where datname='nomig' and pid<>pg_backend_pid() and backend_type='client backend'")" -ge 1 ] && break
  sleep 0.5
done
job restore.sh -e "BACKUP_FILE=$GOOD" -e PGDATABASE=scratch
[ "$RC" = 0 ]; check "(g) a session open on a DIFFERENT database (nomig) does not block a restore into scratch" "$?"
sql postgres "select pg_terminate_backend(pid) from pg_stat_activity where datname='nomig' and pid<>pg_backend_pid()" >/dev/null
docker exec -d -e PGPASSWORD="$PW" "$SRV" psql -X -U kubeclaw -h 127.0.0.1 -d kubeclaw -c 'select pg_sleep(300)' >/dev/null
for _ in $(seq 1 20); do
  [ "$(sql kubeclaw "select count(*) from pg_stat_activity where datname='kubeclaw' and pid<>pg_backend_pid() and backend_type='client backend'")" -ge 1 ] && break
  sleep 0.5
done
job restore.sh -e "BACKUP_FILE=$GOOD"
[ "$RC" != 0 ] && has "1 other session"; check "restore refuses while another client session is connected to the target, naming the count" "$?"
[ "$(snap kubeclaw)" = "$S1" ]; check "...and the database is unchanged" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e FORCE=1
[ "$RC" = 0 ] && has "WARNING: 1 other session"; check "FORCE=1 proceeds with a warning" "$?"
sql postgres "select pg_terminate_backend(pid) from pg_stat_activity where datname='kubeclaw' and pid<>pg_backend_pid()" >/dev/null
[ "$(snap kubeclaw)" = "$S0" ]; check "...and the restore is exact" "$?"
sleep 1
diverge

echo "== restore: (a)+(b) exact restore over a database with extra objects"
job restore.sh -e "BACKUP_FILE=$GOOD"
[ "$RC" = 0 ]; check "a normal restore exits 0" "$?"
echo "$OUT" | sed 's/^/     | /'
[ "$(snap kubeclaw)" = "$S0" ]; check "(a) the database equals the dump exactly (schema and data, byte for byte of pg_dump; kubeclaw_restore excluded)" "$?"
[ "$(restore_rows kubeclaw)" = 1 ] &&
  [ "$(sql kubeclaw "SELECT dump || ' ' || (released_at IS NULL) || ' ' || (released_by IS NULL) || ' ' || (restored_at > now() - interval '10 minutes' AND restored_at <= clock_timestamp()) FROM kubeclaw_restore")" = "$GOOD true true true" ]; check "the restore wrote exactly one marker row: dump = the file name, released_at NULL, restored_at = now" "$?"
has "$NMIG migrations applied, latest version $LATEST"; check "the applied-migration count and latest version are printed" "$?"
[ "$(sql kubeclaw "select count(*) from pg_class c join pg_namespace n on n.oid=c.relnamespace where n.nspname='public' and c.relname in ('extra','items_junk_idx')")" = 0 ] &&
  [ "$(sql kubeclaw "select count(*) from information_schema.columns where table_name='items' and column_name='junk'")" = 0 ] &&
  [ "$(sql kubeclaw "select count(*) from _sqlx_migrations where version=999999")" = 0 ]; check "(b) the extra table (with an FK to a dumped table), column, index and migration row are gone" "$?"
[ "$(snap --schema-only kubeclaw)" = "$RS0" ] && [ -n "$(snaptxt --schema-only ref_good)" ]; check "(b) schema-only dump of the restored database equals that of a fresh database loaded from the same dump" "$?"
[ "$(pubmeta kubeclaw)" = "$FRESH_PUB" ] && [ "$(pubmeta kubeclaw)" = "$(pubmeta ref_good)" ]; check "(iii) schema public has the owner, ACL and comment of a freshly initialised database: $(pubmeta kubeclaw)" "$?"
[ "$(sql kubeclaw "select length(encode(digest('x','sha256'),'hex')) || ' ' || length(gen_random_uuid()::text)")" = "64 36" ] &&
  [ "$(sql kubeclaw "select extname from pg_extension where extname='pgcrypto'")" = pgcrypto ]; check "(e) the pgcrypto extension is back and digest() / gen_random_uuid() work" "$?"
[ "$(sql kubeclaw "select count(*) from blobs where length(data) = 1048576")" = 16 ]; check "(v) the 16 bytea values of 1 MiB each came back intact through psql" "$?"

echo "== restore: (f) scratch database via PGDATABASE"
sql postgres "DROP DATABASE scratch" >/dev/null; sql postgres "CREATE DATABASE scratch" >/dev/null
job restore.sh -e "BACKUP_FILE=$GOOD" -e PGDATABASE=scratch
[ "$RC" = 0 ]; check "(f) restore into a pre-created empty scratch database exits 0" "$?"
[ "$(snap scratch)" = "$S0" ]; check "the scratch database holds the dump's content" "$?"
[ "$(restore_rows scratch)" = 1 ] && [ "$(restore_rows kubeclaw)" = 1 ]; check "the scratch restore wrote its own marker row; the real database got none" "$?"
[ "$(snap kubeclaw)" = "$S0" ]; check "the real database is untouched by the scratch restore" "$?"

echo "== restore: (c) rollback to an OLDER schema for real"
mk_sqlx dba; migrate dba 1 85; user_tables dba
sql dba "INSERT INTO items VALUES (-1, 'a-only')" >/dev/null
job backup.sh -e PGDATABASE=dba -e BACKUP_TIMESTAMP=20300201T000000Z
OLD=kubeclaw-20300201T000000Z.dump
[ "$RC" = 0 ]; check "dump of the schema at migration 85 written" "$?"
fresh_from "$OLD" ref_old
A_SCHEMA="$(snap --schema-only ref_old)"; A_MIGS="$(migs ref_old)"; A_ALL="$(snap ref_old)"
[ "$(sql ref_old "SELECT to_regclass('public.kubeclaw_restore') IS NULL")" = t ]; check "fixture: the migration-85 dump predates kubeclaw_restore (the table is not in it)" "$?"
migrate dba 86 9999; sql dba "INSERT INTO items VALUES (-2, 'later'); DELETE FROM tags;" >/dev/null
[ "$(sql dba 'select max(version) from _sqlx_migrations')" = "$LATEST" ] && [ "$(snap --schema-only dba)" != "$A_SCHEMA" ]; check "fixture: dba was migrated forward to $LATEST and now differs" "$?"
job restore.sh -e "BACKUP_FILE=$OLD" -e PGDATABASE=dba
[ "$RC" = 0 ]; check "restoring the older dump over the newer database exits 0" "$?"
has "85 migrations applied, latest version 85"; check "...and reports 85 migrations, latest 85" "$?"
[ "$(snap --schema-only dba)" = "$A_SCHEMA" ]; check "the schema-only dump equals the schema at 85 (tables, columns, indexes and constraints of 86..latest are gone)" "$?"
[ "$(migs dba)" = "$A_MIGS" ] && [ "$(snap dba)" = "$A_ALL" ]; check "migration rows and all data equal the 85 dump" "$?"
[ "$(sql dba "SELECT count(*) || ' ' || coalesce(max(dump), '') || ' ' || bool_and(released_at IS NULL) FROM kubeclaw_restore")" = "1 $OLD true" ]; check "restore.sh created kubeclaw_restore for the pre-0094 dump and wrote one unreleased marker row" "$?"
migrate dba 86 9999; check "re-applying migrations 86..latest by hand succeeds (a newer coordinator could migrate forward again; 0094 finds the marker table and keeps its row)" "$?"
[ "$(restore_rows dba)" = 1 ]; check "...the marker row survived the forward migration" "$?"
migrate ref_old 86 9999
[ "$(snap --schema-only dba)" = "$(snap --schema-only ref_old)" ] && [ "$(sql dba 'select max(version) from _sqlx_migrations')" = "$LATEST" ]; check "...and the result equals a fresh database loaded from the 85 dump and migrated forward the same way" "$?"

echo "== restore: (d) failure atomicity"
size="$(wc -c < "$BK/$GOOD")"
root "head -c $((size - 300)) /backup/$GOOD > /backup/kubeclaw-20300102T000000Z.dump"
sql kubeclaw "INSERT INTO items VALUES (30000,'marker'); DROP TABLE tags; CREATE TABLE extra (x int);" >/dev/null
S2="$(snap kubeclaw)"; M2="$(restore_rows kubeclaw)"
job restore.sh -e BACKUP_FILE=kubeclaw-20300102T000000Z.dump
[ "$RC" != 0 ] && has "restoring" && has "did not commit"; check "a truncated archive that lists fine fails during the restore" "$?"
[ "$(snap kubeclaw)" = "$S2" ] && extra_exists && [ "$(restore_rows kubeclaw)" = "$M2" ]; check "...and the database is byte-for-byte as it was (the DROP SCHEMA was rolled back, no marker row was written)" "$?"
echo "$OUT" | tail -3 | sed 's/^/     | /'
# A failure that happens late and for real: the dump grants on a role that does not exist here, so the GRANT fails after the
# schema was dropped and every table was loaded.
job backup.sh -e PGDATABASE=dbrole -e BACKUP_TIMESTAMP=20300301T000000Z
ROLEDUMP=kubeclaw-20300301T000000Z.dump
sql dbrole "DROP OWNED BY kc_pgtest_r" >/dev/null; sql postgres "DROP ROLE kc_pgtest_r" >/dev/null
[ "$(sql postgres "select count(*) from pg_roles where rolname='kc_pgtest_r'")" = 0 ]; check "fixture: the role the dump grants to is gone" "$?"
job restore.sh -e "BACKUP_FILE=$ROLEDUMP"
[ "$RC" != 0 ] && has "kc_pgtest_r" && has "did not commit"; check "a restore that fails midway (GRANT to a missing role) exits non-zero" "$?"
[ "$(snap kubeclaw)" = "$S2" ] && extra_exists && [ "$(pubmeta kubeclaw)" = "$FRESH_PUB" ]; check "...and the database is byte-for-byte as it was, the original tables and public schema included" "$?"
echo "$OUT" | tail -4 | sed 's/^/     | /'

echo "== restore: a dump that already holds marker rows keeps them and the new row is the newest, unreleased one"
sql postgres "CREATE DATABASE dbmark" >/dev/null; mk_sqlx dbmark; migrate dbmark 1 9999
sql dbmark "INSERT INTO kubeclaw_restore (restored_at, dump, released_at, released_by) VALUES
  ('2020-01-01 00:00:00+00', 'old-a.dump', NULL, NULL),
  ('2020-01-02 00:00:00+00', 'old-b.dump', '2020-01-03 00:00:00+00', gen_random_uuid())" >/dev/null
OLDROWS="$(sql dbmark "SELECT id, restored_at, dump, released_at IS NULL FROM kubeclaw_restore ORDER BY id")"
job backup.sh -e PGDATABASE=dbmark -e BACKUP_TIMESTAMP=20300501T000000Z
MARKDUMP=kubeclaw-20300501T000000Z.dump
[ "$RC" = 0 ]; check "fixture: a dump holding two old marker rows (the newest of them released)" "$?"
job restore.sh -e "BACKUP_FILE=$MARKDUMP" -e PGDATABASE=scratch
[ "$RC" = 0 ]; check "restoring it exits 0" "$?"
[ "$(sql scratch "SELECT id, restored_at, dump, released_at IS NULL FROM kubeclaw_restore WHERE id <= 2 ORDER BY id")" = "$OLDROWS" ]; check "the two old rows are kept unchanged (including the released one)" "$?"
[ "$(restore_rows scratch)" = 3 ] &&
  [ "$(sql scratch "SELECT dump || ' ' || (released_at IS NULL) || ' ' || (id > 2) || ' ' || (restored_at > now() - interval '10 minutes') FROM kubeclaw_restore ORDER BY id DESC LIMIT 1")" = "$MARKDUMP true true true" ]; check "a third row with the greatest id, unreleased and recent, is the newest: the hold is on" "$?"
job restore.sh -e "BACKUP_FILE=$MARKDUMP" -e PGDATABASE=scratch
[ "$RC" = 0 ] && [ "$(restore_rows scratch)" = 3 ] && [ "$(sql scratch "SELECT count(*) FROM kubeclaw_restore WHERE released_at IS NULL AND id = (SELECT max(id) FROM kubeclaw_restore)")" = 1 ]; check "restoring the same dump again replaces the rows with the dump's two plus one new unreleased newest (no accumulation across restores of one dump)" "$?"

echo "== restore: only a KubeClaw dump is accepted"
sql postgres "CREATE DATABASE emptydb" >/dev/null
S3="$(snap kubeclaw)"
foreign_dump nomig kubeclaw-20300410T000000Z.dump; foreign_dump emptydb kubeclaw-20300411T000000Z.dump
for f in kubeclaw-20300410T000000Z.dump kubeclaw-20300411T000000Z.dump; do
  job restore.sh -e "BACKUP_FILE=$f"
  [ "$RC" != 0 ] && has "not a KubeClaw database dump" && ! has "restoring"; check "$f (a dump of a database without _sqlx_migrations) is refused before the transaction" "$?"
  [ "$(snap kubeclaw)" = "$S3" ]; check "...and the target database is unchanged" "$?"
  # White box: with the pre-check bypassed (test mode only) the transaction itself must refuse to commit.
  job restore.sh -e "BACKUP_FILE=$f" -e BACKUP_TEST_MODE=1 -e RESTORE_SKIP_PRECHECK=1
  [ "$RC" != 0 ] && has "restoring" && has "not a KubeClaw dump" && has "did not commit"; check "$f with the pre-check bypassed: the in-transaction check aborts the restore" "$?"
  [ "$(snap kubeclaw)" = "$S3" ]; check "...and the DROP SCHEMA was rolled back (the target is byte for byte as it was)" "$?"
done
job restore.sh -e "BACKUP_FILE=kubeclaw-20300410T000000Z.dump" -e RESTORE_SKIP_PRECHECK=1
[ "$RC" != 0 ] && has "not a KubeClaw database dump"; check "RESTORE_SKIP_PRECHECK alone (without BACKUP_TEST_MODE=1) does not skip the check" "$?"
# An empty _sqlx_migrations table also must not commit.
sql postgres "CREATE DATABASE emptymig" >/dev/null; mk_sqlx emptymig
foreign_dump emptymig kubeclaw-20300412T000000Z.dump
job restore.sh -e "BACKUP_FILE=kubeclaw-20300412T000000Z.dump"
[ "$RC" != 0 ] && has "is empty; not a KubeClaw dump" && has "did not commit" && [ "$(snap kubeclaw)" = "$S3" ]; check "a dump whose _sqlx_migrations has no rows is rolled back too" "$?"

echo "== restore: signals (TERM mid-COPY leaves the database unchanged)"
# A dump whose COPY is slow to load: a stored generated column calls an IMMUTABLE-declared function that sleeps 10 ms per row.
sql postgres "CREATE DATABASE slowdb" >/dev/null; mk_sqlx slowdb
sql slowdb "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) VALUES (1,'x',true,'\x00',1);
  CREATE FUNCTION slow(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS \$\$ BEGIN PERFORM pg_sleep(0.01); RETURN i; END \$\$;
  CREATE TABLE slow_t (id int PRIMARY KEY, g int GENERATED ALWAYS AS (slow(id)) STORED);
  INSERT INTO slow_t (id) SELECT generate_series(1,1000);" >/dev/null
job backup.sh -e PGDATABASE=slowdb -e BACKUP_TIMESTAMP=20300420T000000Z
SLOWDUMP=kubeclaw-20300420T000000Z.dump
[ "$RC" = 0 ]; check "fixture: a dump with a slow-to-load table" "$?"
S4="$(snap kubeclaw)"
job_start sigrs restore.sh -e "BACKUP_FILE=$SLOWDUMP"
copying() { [ "$(sql postgres "select count(*) from pg_stat_activity where datname='kubeclaw' and state='active' and query like 'COPY public.slow_t%'")" -ge 1 ]; }
wait_for 30 copying; check "the restore transaction is in the middle of COPY (the schema is already dropped inside it)" "$?"
term_and_wait sigrs
echo "     exit $CODE after $SECS s: $(echo "$OUT" | tail -2 | tr '\n' '|')"
[ "$CODE" = 143 ] && quick; check "TERM to PID 1 ends the restore promptly (< 5 s) with exit code 143" "$?"
nosess() { [ "$(sql postgres "select count(*) from pg_stat_activity where datname='kubeclaw' and pid<>pg_backend_pid() and backend_type='client backend'")" = 0 ]; }
wait_for 10 nosess; check "...and the restore's connection is gone from the server" "$?"
[ "$(snap kubeclaw)" = "$S4" ]; check "...and the database is byte for byte as it was (the open transaction was rolled back)" "$?"

echo
[ "$FAILS" = 0 ] && echo "ALL PASSED" || { echo "$FAILS FAILED"; exit 1; }
