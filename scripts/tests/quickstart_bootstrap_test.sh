#!/usr/bin/env bash
# scripts/tests/quickstart_bootstrap_test.sh - runs the REAL `operator` image (e2e/images.Dockerfile) and its
# scripts/quickstart/quickstart-bootstrap.sh against a throwaway Postgres and the REAL coordinator image, on a private docker
# network (docs/specs/2026-12-01-v2-selfhost-first-run.md Q5, Q12 and section 5; plan task T1).
#
# What it proves:
#   - first run: exit 0 and exactly one stdout line, CHANNEL_CREDENTIAL=<64 hex>; second run: exit 0, EMPTY stdout
#   - a step AFTER the channel instance (injected: user create) fails: non-zero exit, yet the credential line is already on stdout
#   - the admin can then see the channel type, role, instance, user, identity link and binding the script registered
#   - failure paths exit non-zero with a message on stderr and nothing on stdout (wrong password, no password, no DATABASE_URL)
#   - `kubeclaw-store seed` and the coordinator started at the SAME moment on a fresh database both succeed (the sqlx migrator's
#     Postgres advisory lock), three rounds
#   - the admin password is never in any argv: not in `docker inspect` of the container, not in /proc/*/cmdline sampled while
#     the script runs (with a positive control proving the sampler can see a leak), not in the script text
# The coordinator runs with KUBECLAW_JOB_RUNNER=none (the startup_modes.rs minimum): no Kubernetes, no tools, no model.
#
# Needs docker; when it is unavailable the script prints a loud "SKIPPED: docker not available" line and exits 0, unless
# REQUIRE_DOCKER=1 is set. Not part of `cargo test`; deliberately NOT a ci.sh job: it compiles the musl workspace binaries.
#   QS_TEST_CARGO_PROFILE   cargo profile build arg (default e2e: shares the build cache of e2e/build-images.sh; `release`
#                           builds what the images.Dockerfile default builds)
#   QS_TEST_SKIP_BUILD=1    reuse existing qs-test-operator / qs-test-coordinator / qs-test-broker images
#   QS_TEST_KEEP_IMAGES=1   do not remove those three images at exit
# Everything it creates is named qs-test-* and removed on exit (images only the three above).
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../.." && pwd)"
BOOT="$REPO/scripts/quickstart/quickstart-bootstrap.sh"
FAILS=0
ok()   { echo "ok   - $1"; }
bad()  { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
check() { if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi; }  # check DESC EXIT-CODE
T0=$SECONDS

if ! command -v docker >/dev/null 2>&1 || ! docker info >/dev/null 2>&1; then
  echo "SKIPPED: docker not available (quickstart_bootstrap_test.sh needs it for Postgres, the coordinator and the operator image)"
  if [ "${REQUIRE_DOCKER:-}" = 1 ]; then echo "FAIL - REQUIRE_DOCKER=1 and docker is not available"; exit 1; fi
  exit 0
fi
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD

PGIMAGE="$(grep -o 'postgres:16-alpine@sha256:[0-9a-f]\{64\}' "$REPO/deploy/base/postgres.yaml" | head -1)"
[ -n "$PGIMAGE" ] || { echo "FAIL - no digest-pinned postgres image in deploy/base/postgres.yaml"; exit 1; }
RUN="qs-test-$$"
NET="$RUN-net"
PW_DB="pg-$RANDOM-$RANDOM"
ADMIN_PW="qs-admin-pw-$RANDOM$RANDOM-canary"   # shown to nothing: only ever fed on stdin
T="$(mktemp -d)"; chmod 755 "$T"
mkdir -p "$T/keys"; chmod 777 "$T/keys"        # the broker image runs as 65532 and writes the keyring here
OP=qs-test-operator; COORD=qs-test-coordinator; BROKER=qs-test-broker
PROFILE="${QS_TEST_CARGO_PROFILE:-e2e}"

cleanup() {
  docker ps -aq --filter "name=^/$RUN(-|\$)" | xargs -r docker rm -f >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
  [ "${QS_TEST_KEEP_IMAGES:-}" = 1 ] || docker rmi -f "$OP" "$COORD" "$BROKER" >/dev/null 2>&1
  rm -rf "$T"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if [ "${QS_TEST_SKIP_BUILD:-}" != 1 ]; then
  for pair in "operator:$OP" "coordinator:$COORD" "broker:$BROKER"; do
    echo "== docker build --target ${pair%%:*} (cargo profile $PROFILE) =="
    DOCKER_BUILDKIT=1 docker build -q --provenance=false --sbom=false --target "${pair%%:*}" \
      --build-arg "KUBECLAW_E2E_CARGO_PROFILE=$PROFILE" -t "${pair##*:}" -f "$REPO/e2e/images.Dockerfile" "$REPO" >/dev/null \
      || { echo "FAIL - building the ${pair%%:*} image"; exit 1; }
  done
fi
for i in "$OP" "$COORD" "$BROKER"; do
  docker image inspect "$i" >/dev/null 2>&1 || { echo "FAIL - image $i is missing"; exit 1; }
done
echo "image sizes: $(docker images --format '{{.Repository}} {{.Size}}' | grep '^qs-test-' | sort | tr '\n' ';')"

docker network create "$NET" >/dev/null || { echo "FAIL - cannot create network"; exit 1; }
PGC="$RUN-pg"
docker run -d --name "$PGC" --network "$NET" --network-alias postgres -e POSTGRES_USER=kubeclaw -e POSTGRES_DB=kubeclaw \
  -e POSTGRES_PASSWORD="$PW_DB" "$PGIMAGE" >/dev/null || { echo "FAIL - cannot start postgres"; exit 1; }
sql() { docker exec -e PGPASSWORD="$PW_DB" "$PGC" psql -X -At -U kubeclaw -h 127.0.0.1 -d "$1" -v ON_ERROR_STOP=1 -c "$2"; }
for _ in $(seq 1 60); do [ "$(sql postgres 'select 1' 2>/dev/null)" = 1 ] && break; sleep 1; done
[ "$(sql postgres 'select 1' 2>/dev/null)" = 1 ] || { echo "FAIL - postgres did not become ready"; docker logs "$PGC" | tail -20; exit 1; }
dburl() { echo "postgres://kubeclaw:$PW_DB@postgres:5432/$1"; }

# The coordinator's two files: an empty catalog and a keyring from the broker image (the coordinator never generates one).
echo '{"entries":[]}' > "$T/keys/catalog.json"; chmod 644 "$T/keys/catalog.json"
docker run --rm --name "$RUN-keyring" --user 65532:65532 -v "$T/keys:/keys" "$BROKER" init-keyring /keys/keyring.json >/dev/null 2>&1 \
  || { echo "FAIL - kubeclaw-broker init-keyring"; exit 1; }

start_coordinator() { # start_coordinator NAME DB [ALIAS]
  docker run -d --name "$1" --network "$NET" ${3:+--network-alias "$3"} -v "$T/keys:/keys:ro" --read-only --tmpfs /tmp \
    -e KUBECLAW_JOB_RUNNER=none -e "KUBECLAW_DATABASE_URL=$(dburl "$2")" \
    -e KUBECLAW_CATALOG_PATH=/keys/catalog.json -e KUBECLAW_KEYRING_PATH=/keys/keyring.json \
    -e KUBECLAW_BROKER_ANTHROPIC_BASE_URL=http://qs-test-no-model:8080/anthropic \
    -e KUBECLAW_GRPC_BIND=0.0.0.0:9000 -e KUBECLAW_BLOB_BIND=0.0.0.0:9001 -e KUBECLAW_ADMIN_BIND=0.0.0.0:9002 \
    -e KUBECLAW_GATEWAY_BIND=0.0.0.0:9003 "$COORD" >/dev/null
}
coordinator_ready() { # coordinator_ready NAME SECS: the blob listener's /readyz answers 200 (503 while the DB is unreachable)
  local n s=0
  for n in $(seq 1 "$2"); do
    docker run --rm --network "$NET" --entrypoint wget "$OP" -q -O /dev/null "http://$1:9001/readyz" >/dev/null 2>&1 && return 0
    [ "$(docker inspect -f '{{.State.Running}}' "$1" 2>/dev/null)" = true ] || return 1
    sleep 1; s=$n
  done
  return 1
}
# boot NAME DB [ENV...]: the bootstrap script in the operator image, the admin password on stdin; stdout -> $T/NAME.out, stderr
# -> $T/NAME.err, exit status in $BOOT_RC. The container is created (not --rm) so the test can inspect it before it is removed.
boot() {
  local name="$1" db="$2"; shift 2
  local c="$RUN-$name"
  docker create -i --name "$c" --network "$NET" -e "DATABASE_URL=$(dburl "$db")" "$@" --entrypoint /usr/local/bin/quickstart-bootstrap.sh "$OP" >/dev/null || { BOOT_RC=99; return; }
  printf '%s\n' "$ADMIN_PW" | docker start -a -i "$c" >"$T/$name.out" 2>"$T/$name.err"
  BOOT_RC=$?
  docker inspect "$c" > "$T/$name.inspect" 2>/dev/null
  docker rm -f "$c" >/dev/null 2>&1
}
lines() { if [ -s "$1" ]; then wc -l < "$1" | tr -d ' '; else echo 0; fi; }

echo "== 1. seed and coordinator started at the same moment on a fresh database (migration advisory lock) =="
NMIG="$(ls "$REPO"/crates/store/migrations/*.sql | wc -l | tr -d ' ')"
for r in 1 2 3; do
  sql postgres "CREATE DATABASE race$r" >/dev/null
  start_coordinator "$RUN-race$r" "race$r" &
  ( printf '%s\n' "$ADMIN_PW" | docker run --rm -i --name "$RUN-seed$r" --network "$NET" -e "DATABASE_URL=$(dburl "race$r")" \
      --entrypoint kubeclaw-store "$OP" seed --admin-username admin --if-missing --admin-password-stdin >"$T/seed$r.out" 2>"$T/seed$r.err"; echo $? > "$T/seed$r.rc" ) &
  wait
  check "round $r: seed exited 0 ($(cat "$T/seed$r.rc" 2>/dev/null))" "$([ "$(cat "$T/seed$r.rc" 2>/dev/null)" = 0 ]; echo $?)"
  coordinator_ready "$RUN-race$r" 90; check "round $r: the coordinator is ready" $?
  check "round $r: all $NMIG migrations recorded exactly once" "$([ "$(sql "race$r" 'select count(*) from _sqlx_migrations')" = "$NMIG" ] && [ "$(sql "race$r" 'select count(distinct version) from _sqlx_migrations')" = "$NMIG" ]; echo $?)"
  check "round $r: the admin exists once" "$([ "$(sql "race$r" "select count(*) from \"user\" where username='admin'" 2>/dev/null)" = 1 ]; echo $?)"
  docker rm -f "$RUN-race$r" >/dev/null 2>&1
done

echo "== 2. bootstrap, first run (fresh database) =="
sql postgres "CREATE DATABASE main" >/dev/null
start_coordinator "$RUN-coordinator" main coordinator
boot first main
check "first run exits 0 (got $BOOT_RC)" "$([ "$BOOT_RC" = 0 ]; echo $?)"
check "first run prints exactly one stdout line" "$([ "$(lines "$T/first.out")" = 1 ]; echo $?)"
grep -Eq '^CHANNEL_CREDENTIAL=[0-9a-f]{64}$' "$T/first.out"; check "that line is CHANNEL_CREDENTIAL=<64 hex>" $?
[ "$BOOT_RC" = 0 ] || { echo "--- first run stderr ---"; cat "$T/first.err"; }
CRED="$(sed -n 's/^CHANNEL_CREDENTIAL=//p' "$T/first.out")"
grep -q "$ADMIN_PW" "$T/first.out" "$T/first.err"; check "the password is in neither stdout nor stderr" "$([ $? = 1 ]; echo $?)"
grep -qF "$CRED" "$T/first.err" 2>/dev/null; check "the credential is not on stderr" "$([ $? = 1 ]; echo $?)"

echo "== 3. bootstrap, second run (everything exists) =="
boot second main
check "second run exits 0 (got $BOOT_RC)" "$([ "$BOOT_RC" = 0 ]; echo $?)"
check "second run prints nothing on stdout" "$([ ! -s "$T/second.out" ]; echo $?)"
[ "$BOOT_RC" = 0 ] || { echo "--- second run stderr ---"; cat "$T/second.err"; }
check "second run created nothing (every step reports an existing object)" "$([ "$(grep -c 'creating\|registering\|linking\|binding user' "$T/second.err")" = 0 ]; echo $?)"

echo "== 4. what the admin sees afterwards =="
admin() { # admin 'sh snippet using kubeclaw-admin': logs in (password on stdin) and runs it
  printf '%s\n' "$ADMIN_PW" | docker run --rm -i --network "$NET" -e KUBECLAW_ADMIN_URL=http://coordinator:9002 --entrypoint sh "$OP" -c \
    'IFS= read -r p; KUBECLAW_ADMIN_TOKEN=$(printf "%s\n" "$p" | kubeclaw-admin login --username admin --password-stdin) || exit 1; export KUBECLAW_ADMIN_TOKEN; '"$1" 2>&1
}
OUT="$(admin 'kubeclaw-admin channel-instance list')"; echo "$OUT" | grep -q '"quickstart"'; check "channel-instance list shows quickstart" $?
OUT="$(admin 'kubeclaw-admin channel-instance get quickstart')"; echo "$OUT" | grep -q '"type": "http"'; check "the instance is of type http" $?
echo "$OUT" | grep -qF "$CRED"; check "the instance record does not hold the credential" "$([ $? = 1 ]; echo $?)"
OUT="$(admin 'kubeclaw-admin identity list')"; echo "$OUT" | grep -q 'channel:quickstart' && echo "$OUT" | grep -q '"me"'; check "identity list shows channel:quickstart / me" $?
OUT="$(admin 'kubeclaw-admin identity get --provider channel:quickstart --subject me')"; echo "$OUT" | grep -q 'me'; check "identity get works" $?
OUT="$(admin 'kubeclaw-admin registry get channel --name http')"; echo "$OUT" | grep -q '"verification": "none"'; check "channel type http is registered with verification none" $?
OUT="$(admin 'kubeclaw-admin role get qs-chat')"; echo "$OUT" | grep -q 'qs-chat'; check "role qs-chat exists" $?
echo "$OUT" | grep -q '"verb"'; check "role qs-chat holds no permission" "$([ $? = 1 ]; echo $?)"
OUT="$(admin 'kubeclaw-admin binding list --role qs-chat')"; echo "$OUT" | grep -q '"me"'; check "binding list shows me -> qs-chat" $?
OUT="$(admin 'kubeclaw-admin user get me')"; echo "$OUT" | grep -q 'me'; check "user me exists" $?
check "me has no local password (channel-only)" "$([ "$(sql main "select count(*) from \"user\" where username='me' and password_hash is not null" 2>/dev/null)" = 0 ]; echo $?)"

echo "== 5. failure paths: non-zero, a message on stderr, nothing on stdout =="
ADMIN_PW_SAVE="$ADMIN_PW"; ADMIN_PW="not-the-admin-password"
boot wrongpw main -e QS_WAIT_SECS=10
check "a wrong admin password exits non-zero (got $BOOT_RC)" "$([ "$BOOT_RC" != 0 ] && [ "$BOOT_RC" != 99 ]; echo $?)"
check "...with nothing on stdout" "$([ ! -s "$T/wrongpw.out" ]; echo $?)"
grep -q 'ERROR' "$T/wrongpw.err"; check "...and an ERROR message on stderr" $?
ADMIN_PW=""
boot nopw main -e QS_WAIT_SECS=10
check "an empty stdin exits non-zero (got $BOOT_RC)" "$([ "$BOOT_RC" != 0 ] && [ "$BOOT_RC" != 99 ]; echo $?)"
check "...with nothing on stdout" "$([ ! -s "$T/nopw.out" ]; echo $?)"
ADMIN_PW="$ADMIN_PW_SAVE"
c="$RUN-nodb"
docker create -i --name "$c" --network "$NET" --entrypoint /usr/local/bin/quickstart-bootstrap.sh "$OP" >/dev/null
printf '%s\n' "$ADMIN_PW" | docker start -a -i "$c" >"$T/nodb.out" 2>"$T/nodb.err"; rc=$?
docker rm -f "$c" >/dev/null 2>&1
check "no DATABASE_URL exits non-zero (got $rc)" "$([ "$rc" != 0 ]; echo $?)"
check "...with nothing on stdout and a message on stderr" "$([ ! -s "$T/nodb.out" ] && grep -q DATABASE_URL "$T/nodb.err"; echo $?)"
boot nocoord main -e QS_WAIT_SECS=6 -e KUBECLAW_ADMIN_URL=http://qs-test-nobody:9002
check "an unreachable coordinator exits non-zero within the bound (got $BOOT_RC)" "$([ "$BOOT_RC" != 0 ] && [ "$BOOT_RC" != 99 ]; echo $?)"
check "...with nothing on stdout" "$([ ! -s "$T/nocoord.out" ]; echo $?)"

echo "== 5b. a LATER step fails after the credential was minted: the credential is already on stdout =="
sql postgres "CREATE DATABASE inj" >/dev/null
start_coordinator "$RUN-coordinator-inj" inj
coordinator_ready "$RUN-coordinator-inj" 90; check "the injection coordinator is ready" $?
mkdir -p "$T/shim"
cat >"$T/shim/kubeclaw-admin" <<'SHIM'
#!/bin/sh
# Test shim ahead of the real binary on PATH: `user create` (a step AFTER the channel instance) fails.
case " $* " in *" user create "*) echo "injected failure: user create" >&2; exit 1 ;; esac
exec /usr/local/bin/kubeclaw-admin "$@"
SHIM
chmod 755 "$T/shim" "$T/shim/kubeclaw-admin"
boot inj inj -e "KUBECLAW_ADMIN_URL=http://$RUN-coordinator-inj:9002" -v "$T/shim:/qs-shim:ro" -e PATH=/qs-shim:/usr/local/bin:/usr/bin:/bin:/sbin:/usr/sbin
check "the injected failure makes the script exit non-zero (got $BOOT_RC)" "$([ "$BOOT_RC" != 0 ] && [ "$BOOT_RC" != 99 ]; echo $?)"
grep -q 'injected failure' "$T/inj.err"; check "...with the failing step's message on stderr" $?
grep -Eq '^CHANNEL_CREDENTIAL=[0-9a-f]{64}$' "$T/inj.out" && [ "$(lines "$T/inj.out")" = 1 ]; check "...and the credential was already printed on stdout (exactly one line)" $?
grep -qF "$(sed -n 's/^CHANNEL_CREDENTIAL=//p' "$T/inj.out")" "$T/inj.err" 2>/dev/null; check "...and is not on stderr" "$([ $? = 1 ]; echo $?)"
boot injre inj -e "KUBECLAW_ADMIN_URL=http://$RUN-coordinator-inj:9002"
check "a re-run without the failure finishes the remaining steps (got $BOOT_RC)" "$([ "$BOOT_RC" = 0 ]; echo $?)"
check "...and prints no second credential" "$([ ! -s "$T/injre.out" ]; echo $?)"
docker rm -f "$RUN-coordinator-inj" >/dev/null 2>&1

echo "== 6. the admin password is in no argv =="
for n in first second wrongpw nocoord; do
  [ -s "$T/$n.inspect" ] || { bad "no inspect output for $n"; continue; }
  grep -qF "$ADMIN_PW" "$T/$n.inspect"; check "docker inspect of the $n container (command, args, env) lacks the password" "$([ $? = 1 ]; echo $?)"
done
# Sample every /proc/*/cmdline while the script runs. The needle goes to a file (grep -f) so the sampler's own argv never holds it.
sampler() { # sampler 'COMMAND READING ONE LINE ON STDIN': the shell text the container runs
  cat <<SH
IFS= read -r p; printf "%s\n" "\$p" > /tmp/needle
( printf "%s\n" "\$p" | $1 ) >/dev/null 2>/tmp/err &
pid=\$!; hits=0; n=0
while kill -0 "\$pid" 2>/dev/null; do
  for f in /proc/[0-9]*/cmdline; do
    if tr "\000" " " < "\$f" 2>/dev/null | grep -qF -f /tmp/needle; then hits=\$((hits+1)); fi
  done
  n=\$((n+1))
done
wait "\$pid"; echo "sampled=\$n hits=\$hits"
SH
}
OUT="$(printf '%s\n' "$ADMIN_PW" | docker run --rm -i --network "$NET" -e "DATABASE_URL=$(dburl main)" -e KUBECLAW_ADMIN_URL=http://coordinator:9002 --entrypoint sh "$OP" -c "$(sampler '/usr/local/bin/quickstart-bootstrap.sh')" 2>&1)"
echo "$OUT" | grep -q 'hits=0'; check "no /proc/*/cmdline held the password during a bootstrap run ($(echo "$OUT" | grep -o 'sampled=[0-9]* hits=[0-9]*'))" $?
# Positive control: the same sampler flags a process that does put the password in argv.
OUT="$(printf '%s\n' "$ADMIN_PW" | docker run --rm -i --entrypoint sh "$OP" -c "$(sampler "sh -c 'IFS= read -r q; sh -c \"sleep 3; :\" \"\$q\"'")" 2>&1)"
echo "$OUT" | grep -Eq 'hits=[1-9]'; check "the sampler flags a deliberate argv leak (positive control)" $?
# The script text: the secrets flags that take a value are never used, and the password variable is only fed through printf.
code="$(grep -v '^[[:space:]]*#' "$BOOT")"
echo "$code" | grep -Eq -- '--(admin-)?password[ =]|--token|--api-key'; check "the script never passes --password/--admin-password/--token/--api-key" "$([ $? = 1 ]; echo $?)"
echo "$code" | grep -q 'password-stdin' ; check "the script uses the stdin flags" $?
echo "$code" | grep -v 'printf' | grep -v '^IFS= read -r ADMIN_PASSWORD' | grep -v '^ADMIN_PASSWORD=$' | grep -v 'unset ADMIN_PASSWORD' | grep -v '\[ -n "\$ADMIN_PASSWORD" \]' | grep -q 'ADMIN_PASSWORD'; check "ADMIN_PASSWORD appears only in its initialisation, read, a non-empty test, printf and unset" "$([ $? = 1 ]; echo $?)"
echo "$code" | grep -Eq '^[[:space:]]*(set -x|set -.*x)'; check "the script never enables xtrace" "$([ $? = 1 ]; echo $?)"
sh -n "$BOOT"; check "sh -n on the script" $?
if command -v shellcheck >/dev/null 2>&1; then shellcheck -s sh "$BOOT"; check "shellcheck on the script" $?; else echo "note - shellcheck not installed"; fi

echo "== done in $((SECONDS - T0)) s =="
if [ "$FAILS" = 0 ]; then echo "ALL OK"; exit 0; else echo "$FAILS FAILED"; exit 1; fi
