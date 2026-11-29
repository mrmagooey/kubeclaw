#!/usr/bin/env bash
# scripts/tests/postgres_backup_test.sh - runs the REAL backup.sh and restore.sh of the postgres-backup component
# (deploy/components/postgres-backup, docs/specs/2026-11-29-v2-postgres-safety-net.md P2/P3/P10) against a throwaway Postgres.
#
# The server and the script runs use the very image string in deploy/base/postgres.yaml. The scripts run in a second container
# that mirrors the pod: uid 70, read-only root filesystem, --cap-drop ALL, tmpfs /tmp, /backup a bind mount owned by uid 70,
# /scripts read-only, the env the manifests set. Needs docker; when docker is unavailable the script says so and exits 0.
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
  echo "SKIP - docker is not available; postgres_backup_test.sh needs it for a throwaway Postgres"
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
docker run -d --name "$SRV" --network "$NET" -e POSTGRES_USER=kubeclaw -e POSTGRES_DB=kubeclaw -e POSTGRES_PASSWORD="$PW" \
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
sql kubeclaw "
  CREATE TABLE _sqlx_migrations (version bigint PRIMARY KEY, description text NOT NULL);
  INSERT INTO _sqlx_migrations VALUES (1,'init'),(2,'more'),(3,'latest');
  CREATE TABLE items AS SELECT g AS id, md5(g::text) AS name FROM generate_series(1,20000) g;
  CREATE TABLE tags (tag text PRIMARY KEY);
  INSERT INTO tags VALUES ('a'),('b');" >/dev/null
sql nomig "CREATE TABLE only_data (x int); INSERT INTO only_data VALUES (1);" >/dev/null

fingerprint() { # fingerprint DB -> the dumped tables' content, one line
  sql "$1" "SELECT (SELECT count(*)||':'||coalesce(sum(id),0)||':'||coalesce(md5(string_agg(name, ',' ORDER BY id)),'') FROM items),
                   (SELECT coalesce(string_agg(tag, ',' ORDER BY tag),'') FROM tags),
                   (SELECT coalesce(string_agg(version::text, ',' ORDER BY version),'') FROM _sqlx_migrations)" 2>&1
}
extra_exists() { [ "$(sql kubeclaw "SELECT to_regclass('public.extra') IS NOT NULL")" = t ]; }

# job SCRIPT [-e VAR=val ...] -> OUT, RC. The env is what the manifests set; PGHOST is left unset so the scripts default it
# from POSTGRES_SERVICE_HOST, exactly as in the pod. Later -e flags win.
job() {
  local script="$1"; shift
  OUT="$(docker run --rm --name "$RUN-job" --network "$NET" --user 70:70 --read-only --cap-drop ALL \
    --security-opt no-new-privileges --tmpfs /tmp:rw,mode=1777 -v "$BK:/backup" -v "$SC:/scripts:ro" \
    -e PGPASSWORD="$PW" -e PGUSER=kubeclaw -e PGDATABASE=kubeclaw -e PGPORT=5432 -e HOME=/tmp -e BACKUP_DIR=/backup \
    -e BACKUP_KEEP=7 -e POSTGRES_SERVICE_HOST="$IP" "$@" \
    "$IMAGE" /bin/sh "/scripts/$script" 2>&1)"
  RC=$?
}
listing() { ls -A "$BK" | sort; }
dumps() { ls "$BK" | grep -E '^kubeclaw-.*\.dump$' | sort; }
has() { printf '%s\n' "$OUT" | grep -Fq -- "$1"; }
clear_dir() { root 'rm -rf /backup/* /backup/.[!.]*'; }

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
for k in 0 -1 abc 1.5; do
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

echo "== restore: refusals before the database is touched"
clear_dir
job backup.sh -e BACKUP_TIMESTAMP=20300101T000000Z
GOOD=kubeclaw-20300101T000000Z.dump
S0="$(fingerprint kubeclaw)"
echo "     state at the dump: $S0"
# Diverge from the dump: rows added and removed, a dumped table dropped, an extra table created, a newer migration.
sql kubeclaw "
  INSERT INTO items VALUES (20001,'new'); DELETE FROM items WHERE id <= 100; DROP TABLE tags;
  CREATE TABLE extra (x int); INSERT INTO extra VALUES (7); INSERT INTO _sqlx_migrations VALUES (4,'newer');" >/dev/null
S1="$(fingerprint kubeclaw 2>&1)"
[ "$S1" != "$S0" ]; check "fixture: the live database now differs from the dump" "$?"
for bf in "" CHANGEME "../$GOOD" "sub/$GOOD" "/backup/$GOOD" kubeclaw-nonexistent.dump "$GOOD.partial" other.txt; do
  job restore.sh -e "BACKUP_FILE=$bf"
  [ "$RC" != 0 ] && ! has "restoring"; check "BACKUP_FILE='$bf' is rejected before any restore" "$?"
done
[ "$(sql kubeclaw 'SELECT count(*) FROM _sqlx_migrations')" = 4 ] && extra_exists; check "...and the database is unchanged" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e POSTGRES_SERVICE_HOST=
[ "$RC" != 0 ] && has "PGHOST is empty"; check "restore with no host fails clearly" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e PGDATABASE=nosuchdb
[ "$RC" != 0 ] && has "could not query the target database"; check "restore into a database that does not exist fails clearly" "$?"

echo "== restore: guard on other sessions"
docker exec -d -e PGPASSWORD="$PW" "$SRV" psql -X -U kubeclaw -h 127.0.0.1 -d kubeclaw -c 'select pg_sleep(120)' >/dev/null
for _ in $(seq 1 20); do
  [ "$(sql kubeclaw "select count(*) from pg_stat_activity where datname='kubeclaw' and pid<>pg_backend_pid() and backend_type='client backend'")" -ge 1 ] && break
  sleep 0.5
done
job restore.sh -e "BACKUP_FILE=$GOOD"
[ "$RC" != 0 ] && has "1 other session"; check "restore refuses while another client session is connected, naming the count" "$?"
[ "$(fingerprint kubeclaw)" = "$S1" ] && [ "$(sql kubeclaw 'SELECT count(*) FROM _sqlx_migrations')" = 4 ]; check "...and the database is unchanged" "$?"
job restore.sh -e "BACKUP_FILE=$GOOD" -e FORCE=1
[ "$RC" = 0 ]; check "FORCE=1 proceeds" "$?"
echo "$OUT" | sed 's/^/     | /'
sql postgres "select pg_terminate_backend(pid) from pg_stat_activity where datname='kubeclaw' and pid<>pg_backend_pid()" >/dev/null
[ "$(fingerprint kubeclaw)" = "$S0" ]; check "FORCE=1 restore returns exactly the dump's content for every dumped table" "$?"
has "3 migrations applied, latest version 3"; check "the applied-migration count and latest version are printed" "$?"

echo "== restore: over a modified database (no other sessions)"
sql kubeclaw "INSERT INTO items VALUES (20002,'again'); DROP TABLE tags; INSERT INTO _sqlx_migrations VALUES (5,'x');" >/dev/null
sleep 1
job restore.sh -e "BACKUP_FILE=$GOOD"
[ "$RC" = 0 ]; check "a normal restore exits 0" "$?"
[ "$(fingerprint kubeclaw)" = "$S0" ]; check "added rows removed, dropped table back, extra migration gone: the dump's content exactly" "$?"
# Observed, and what the docs state: --clean --if-exists drops only objects that are in the archive, so a table that exists in
# the target but not in the dump survives, with its rows.
[ "$(sql kubeclaw 'SELECT x FROM extra' 2>&1)" = 7 ]; check "a table present in the target but absent from the dump survives the restore, rows intact" "$?"

echo "== restore: scratch database via PGDATABASE"
job restore.sh -e "BACKUP_FILE=$GOOD" -e PGDATABASE=scratch
[ "$RC" = 0 ]; check "restore into the pre-created scratch database exits 0" "$?"
[ "$(fingerprint scratch)" = "$S0" ]; check "the scratch database holds the dump's content" "$?"
[ "$(fingerprint kubeclaw)" = "$S0" ]; check "the real database is untouched by the scratch restore" "$?"

echo "== restore: all-or-nothing"
size="$(wc -c < "$BK/$GOOD")"
root "head -c $((size - 300)) /backup/$GOOD > /backup/kubeclaw-20300102T000000Z.dump"
sql kubeclaw "INSERT INTO items VALUES (30000,'marker'); DROP TABLE tags;" >/dev/null
S2="$(fingerprint kubeclaw 2>&1)"
job restore.sh -e BACKUP_FILE=kubeclaw-20300102T000000Z.dump
[ "$RC" != 0 ] && has "restoring"; check "a truncated archive that lists fine fails during the restore" "$?"
[ "$(fingerprint kubeclaw 2>&1)" = "$S2" ] && extra_exists; check "...and the database is exactly as it was (single transaction rolled back)" "$?"
echo "$OUT" | tail -3 | sed 's/^/     | /'

echo
[ "$FAILS" = 0 ] && echo "ALL PASSED" || { echo "$FAILS FAILED"; exit 1; }
