#!/usr/bin/env bash
# scripts/verify-consumer.sh (--rev SHA | --tag vX.Y.Z)
#
# Can a stranger's clean build container fetch the kubeclaw-proto git dependency?
# Runs `cargo fetch` in a throwaway rust:1.98.1 container with NO credentials (empty HOME, nothing
# mounted), once with cargo's built-in git client and once with CARGO_NET_GIT_FETCH_WITH_CLI=true.
# Exit: 0 at least one mode fetched, 1 both failed, 2 harness error (docker/image problem, not a result),
#       3 forge unreachable from the container (gate blocked), 64 usage error.
# NOTE: a PASS proves only reachability from THIS host's network. If the forge resolves to a private
# address (printed below) it says nothing about the public internet; rerun from an external network.
# (It fetches kubeclaw-proto, kubeclaw-capability-sdk and kubeclaw-channel-sdk, the three crates a consumer depends on by git; the
# harness crates are binaries from the same tag, one tag versions them all.)
set -euo pipefail

usage() { echo "usage: verify-consumer.sh (--rev SHA | --tag vX.Y.Z)" >&2; exit 64; }
[ $# -eq 2 ] || usage
case "$1" in --rev) SEL=rev ;; --tag) SEL=tag ;; *) usage ;; esac
VAL="$2"
case "$SEL" in
  rev) [[ "$VAL" =~ ^[0-9a-fA-F]{7,40}$ ]] || { echo "verify-consumer.sh: --rev must be 7-40 hex chars" >&2; exit 64; } ;;
  tag) [[ "$VAL" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-.][0-9A-Za-z.-]+)?$ ]] || { echo "verify-consumer.sh: --tag must look like vX.Y.Z" >&2; exit 64; } ;;
esac
URL="${CONSUMER_GIT_URL:-https://github.com/mrmagooey/kubeclaw.git}"
IMAGE="${CONSUMER_RUST_IMAGE:-rust:1.98.1}"   # full image: has git; -slim does not
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD
command -v docker >/dev/null || { echo "verify-consumer.sh: docker not found" >&2; exit 1; }

# Harness check: a missing image / dead daemon is a harness error, not a result.
if ! docker image inspect "$IMAGE" >/dev/null 2>&1 && ! docker pull -q "$IMAGE" >/dev/null 2>&1; then
  echo "HARNESS ERROR: cannot obtain image $IMAGE (docker daemon down or image missing)" >&2
  exit 2
fi

# Where does the forge resolve to from inside the container? Private addresses prove only LAN reachability.
HOST="$(printf '%s' "$URL" | sed -E 's#^[a-z+]+://([^/:]+).*#\1#')"
ADDR="$(docker run --rm "$IMAGE" getent hosts "$HOST" 2>/dev/null | awk '{print $1; exit}' || true)"
echo "forge $HOST resolves to: ${ADDR:-<unresolved>}"
if [[ "$ADDR" =~ ^(10\.|127\.|192\.168\.|169\.254\.|172\.(1[6-9]|2[0-9]|3[01])\.|::1$|f[cd][0-9a-f]{2}:) ]]; then
  echo "WARNING: $ADDR is a private/loopback address; a PASS below does NOT prove external reachability." >&2
fi

# Control: plain anonymous git can reach the forge from inside the container.
if ! docker run --rm -e HOME=/tmp/h -e GIT_TERMINAL_PROMPT=0 "$IMAGE" git ls-remote "$URL" HEAD >/dev/null 2>&1; then
  echo "BLOCKED: anonymous 'git ls-remote $URL' fails inside $IMAGE (no network, or the repo is not public)" >&2
  exit 3
fi

INNER='set -e
mkdir -p /tmp/h /tmp/c/src && cd /tmp/c
printf "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[dependencies]\nkubeclaw-proto = { git = \"%s\", %s = \"%s\", default-features = false }\nkubeclaw-capability-sdk = { git = \"%s\", %s = \"%s\" }\nkubeclaw-channel-sdk = { git = \"%s\", %s = \"%s\" }\n" "$URL" "$SEL" "$VAL" "$URL" "$SEL" "$VAL" "$URL" "$SEL" "$VAL" > Cargo.toml
echo "fn main() {}" > src/main.rs
cargo fetch'

try() { # $1 label, $2 CARGO_NET_GIT_FETCH_WITH_CLI value or "" for unset
  local label="$1" cli="$2" out; local -a extra=()
  [ -z "$cli" ] || extra=(-e "CARGO_NET_GIT_FETCH_WITH_CLI=$cli")
  local rc=0
  out="$(docker run --rm -e HOME=/tmp/h -e GIT_TERMINAL_PROMPT=0 -e URL="$URL" -e SEL="$SEL" -e VAL="$VAL" \
        ${extra[@]+"${extra[@]}"} "$IMAGE" bash -c "$INNER" 2>&1)" || rc=$?
  if [ "$rc" -ge 125 ] && [ "$rc" -le 127 ]; then
    echo "HARNESS ERROR: docker run exited $rc ($label)" >&2; printf '%s\n' "$out" | tail -n 8 >&2; exit 2
  elif [ "$rc" -eq 0 ]; then
    echo "$label: PASS"; RC_ANY=1
  else
    echo "$label: FAIL"; printf '%s\n' "$out" | tail -n 8 | sed 's/^/    /'
  fi
}
RC_ANY=0
try builtin-git ""
try git-cli true
[ "$RC_ANY" = 1 ] || exit 1
