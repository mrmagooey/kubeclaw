#!/bin/sh
# scripts/quickstart/quickstart-bootstrap.sh - the quick start's one-shot bootstrap, baked into the `operator` image
# (e2e/images.Dockerfile). docs/specs/2026-12-01-v2-selfhost-first-run.md Q5 and section 5.
#
# up.sh runs this as `kubectl run qs-bootstrap -i` (no --rm: it reads the pod's logs if the attach stream loses a line) with the admin password on STDIN (one line) and DATABASE_URL in the
# environment (a secretKeyRef). It is idempotent: every object is created only when absent, so a re-run changes nothing and
# prints nothing on stdout.
#
#   1. read the admin password from stdin, once, into a shell variable (never argv, never a file)
#   2. kubeclaw-store seed --if-missing --admin-password-stdin     (retried until Postgres accepts connections)
#   3. kubeclaw-admin login --password-stdin                       (retried until the coordinator serves the admin API)
#   4. register: channel type `http` (verification none), role `qs-chat`, channel instance `quickstart`, user `me`
#      (channel-only, no password), the identity link channel:quickstart / me -> me, and the binding me -> qs-chat
#
# Output contract: ALL progress and every command's stdout go to stderr. The ONLY stdout line is
#   CHANNEL_CREDENTIAL=<hex>
# and only when this run created the channel instance (the admin API mints a credential on create only). It is printed the moment
# the credential is minted and validated, BEFORE the user, identity and binding steps: those can fail, and the credential is shown
# once, so a later failure must not lose it (up.sh stores it before it looks at the exit status). Exit status is 0 on success and
# non-zero with a message on stderr otherwise.
#
# Environment:
#   DATABASE_URL            required (kubeclaw-store reads it)
#   KUBECLAW_ADMIN_URL      default http://coordinator:9002
#   QS_ADMIN_USERNAME       default admin (the account `seed` creates)
#   QS_WAIT_SECS            default 120: the bound on the Postgres wait and on the coordinator wait, each
#
# qs-chat holds NO permissions: a plain chat turn needs a registered channel type, an instance and a linked identity, and no
# role at all (docs/INSTALL.md, "Running outside Kubernetes"). The role exists so that granting `me` something later (a tool)
# is one `role put` and the binding is already in place; it is never overwritten once it exists.
set -eu

ADMIN_URL="${KUBECLAW_ADMIN_URL:-http://coordinator:9002}"
ADMIN_USER="${QS_ADMIN_USERNAME:-admin}"
WAIT_SECS="${QS_WAIT_SECS:-120}"
INSTANCE=quickstart
QS_USER=me
ROLE=qs-chat

say() { printf 'quickstart-bootstrap: %s\n' "$*" >&2; }
die() { say "ERROR: $*"; exit 1; }

case "$WAIT_SECS" in ''|*[!0-9]*) die "QS_WAIT_SECS must be a whole number of seconds" ;; esac
[ -n "${DATABASE_URL:-}" ] || die "DATABASE_URL is not set"
command -v kubeclaw-store >/dev/null 2>&1 || die "kubeclaw-store is not on PATH"
command -v kubeclaw-admin >/dev/null 2>&1 || die "kubeclaw-admin is not on PATH"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/qs-bootstrap.XXXXXX")" || die "cannot create a temporary directory under ${TMPDIR:-/tmp}"
trap 'rm -rf "$WORK"' EXIT
trap 'exit 1' HUP INT TERM

# 1. The password: the first line of stdin, once. `printf` is a shell builtin, so feeding it to a child through a pipe puts
# the value in no process's argv.
ADMIN_PASSWORD=
IFS= read -r ADMIN_PASSWORD || [ -n "$ADMIN_PASSWORD" ] || die "no admin password on stdin"
[ -n "$ADMIN_PASSWORD" ] || die "the admin password on stdin is empty"
feed() { printf '%s\n' "$ADMIN_PASSWORD"; }

# 2. Seed. `seed` applies the migrations first; the coordinator also migrates at start, and sqlx's migrator serialises the two
# with a Postgres advisory lock. A failure before Postgres is up is retried; --if-missing makes an existing admin a success.
say "seeding the admin account '$ADMIN_USER' (waiting for Postgres, at most ${WAIT_SECS}s)"
deadline=$(( $(date +%s) + WAIT_SECS ))
# What sqlx and the OS say while Postgres (or its DNS name) is not there yet.
TRANSIENT_RE='connection refused|could not connect|connection reset|timed out|timeout|starting up|shutting down|failed to lookup|name or service not known|temporary failure in name resolution|no route to host|network is unreachable|broken pipe|unexpected eof|error communicating with database|not yet accepting|server closed the connection|terminating connection due to administrator command|connection closed|server closed the connection unexpectedly'
while :; do
  if feed | kubeclaw-store seed --admin-username "$ADMIN_USER" --if-missing --admin-password-stdin >&2 2>"$WORK/seed.err"; then
    cat "$WORK/seed.err" >&2
    break
  fi
  # Only a connection problem is worth another try; anything else (a wrong database password, a missing database, a bad URL) is
  # final, and waiting out the deadline would only hide it.
  if [ -s "$WORK/seed.err" ] && ! grep -qiE "$TRANSIENT_RE" "$WORK/seed.err"; then
    cat "$WORK/seed.err" >&2
    die "kubeclaw-store seed failed with an error that is not a connection error (above); not retrying"
  fi
  if [ "$(date +%s)" -ge "$deadline" ]; then
    cat "$WORK/seed.err" >&2
    die "kubeclaw-store seed did not succeed within ${WAIT_SECS}s"
  fi
  sleep 2
done

# 3. Login, retried until the coordinator serves the admin API. A wrong password is final (retrying only feeds the throttle).
say "logging in to $ADMIN_URL (waiting for the coordinator, at most ${WAIT_SECS}s)"
deadline=$(( $(date +%s) + WAIT_SECS ))
TOKEN=""
while :; do
  if TOKEN="$(feed | kubeclaw-admin --url "$ADMIN_URL" login --username "$ADMIN_USER" --password-stdin 2>"$WORK/login.err")" && [ -n "$TOKEN" ]; then
    break
  fi
  if grep -q 'authentication failed' "$WORK/login.err"; then
    cat "$WORK/login.err" >&2
    die "the admin API refused the admin password (an existing admin has a different password; this script never changes it)"
  fi
  if [ "$(date +%s)" -ge "$deadline" ]; then
    cat "$WORK/login.err" >&2
    die "kubeclaw-admin login did not succeed within ${WAIT_SECS}s"
  fi
  sleep 2
done
unset ADMIN_PASSWORD
# The token reaches kubeclaw-admin through the environment (its --token flag would put it in argv).
KUBECLAW_ADMIN_TOKEN="$TOKEN"
KUBECLAW_ADMIN_URL="$ADMIN_URL"
export KUBECLAW_ADMIN_TOKEN KUBECLAW_ADMIN_URL
unset TOKEN

# admin ARGS...: kubeclaw-admin with its stdout on stderr.
admin() { kubeclaw-admin "$@" >&2; }
# present ARGS...: does the object that `kubeclaw-admin ARGS` (a get) names exist? 0 yes, 1 only when the admin API answered "not
# found". kubeclaw-admin exits 1 for every failure, so the answer is read from its stderr: a 404 reads `not found: ...` (the server's
# JSON error body) or the bare status text `404 Not Found`. Any other failure (a 401, a 500, a refused connection) is NOT "absent":
# treating it so would re-create, and for the role overwrite, an object that exists.
present() {
  if kubeclaw-admin "$@" >/dev/null 2>"$WORK/present.err"; then return 0; fi
  if grep -qiE 'not found|404' "$WORK/present.err"; then return 1; fi
  cat "$WORK/present.err" >&2
  die "kubeclaw-admin $* failed, and not with a plain not-found (above); not guessing that the object is absent"
}

# 4. Registration, each step only when absent.
if present registry get channel --name http; then
  say "channel type 'http' is registered"
else
  say "registering channel type 'http' (verification none)"
  cat >"$WORK/channel-type.json" <<'JSON'
{"type": "http",
 "image": "registry.invalid/channel-http@sha256:0000000000000000000000000000000000000000000000000000000000000000",
 "credential_mode": "brokered", "verification": "none", "allowed_entries": [],
 "features": {"streaming": true, "attachments": true, "threads": false, "reactions": false, "max_message_bytes": 65536}}
JSON
  admin registry put channel --file "$WORK/channel-type.json" || die "registering the channel type failed"
fi

if present role get "$ROLE"; then
  say "role '$ROLE' exists (left unchanged)"
else
  say "creating role '$ROLE' (no permissions: a plain chat turn needs none)"
  printf '{"permissions": []}\n' >"$WORK/role.json"
  admin role put "$ROLE" --file "$WORK/role.json" || die "creating the role failed"
fi

if present channel-instance get "$INSTANCE"; then
  say "channel instance '$INSTANCE' exists"
else
  say "creating channel instance '$INSTANCE'"
  printf '{"id": "%s", "type": "http", "config": {}}\n' "$INSTANCE" >"$WORK/instance.json"
  # The one command whose stdout is captured: on create (201) it prints the credential, once.
  CREDENTIAL="$(kubeclaw-admin channel-instance put --file "$WORK/instance.json")" || die "creating the channel instance failed"
  case "$CREDENTIAL" in
    '' ) die "the channel instance was created but no credential was printed" ;;
    *[!0-9a-f]*) die "the channel-instance credential has an unexpected shape" ;;
  esac
  # The contract's only stdout line, NOW: the credential is shown once, and the steps below can still fail.
  printf 'CHANNEL_CREDENTIAL=%s\n' "$CREDENTIAL"
fi

if present user get "$QS_USER"; then
  say "user '$QS_USER' exists"
else
  say "creating channel-only user '$QS_USER' (no password)"
  admin user create --username "$QS_USER" || die "creating the user failed"
fi

if present identity get --provider "channel:$INSTANCE" --subject "$QS_USER"; then
  say "identity channel:$INSTANCE / $QS_USER is linked"
else
  say "linking identity channel:$INSTANCE / $QS_USER to user '$QS_USER'"
  admin link-identity --provider "channel:$INSTANCE" --subject "$QS_USER" --username "$QS_USER" || die "linking the identity failed"
fi

if present binding get --role "$ROLE" --subject-kind user --subject "$QS_USER"; then
  say "binding $QS_USER -> $ROLE exists"
else
  say "binding user '$QS_USER' to role '$ROLE'"
  admin binding create --role "$ROLE" --subject-kind user --subject "$QS_USER" || die "creating the binding failed"
fi

say "done"
