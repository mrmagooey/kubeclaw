#!/usr/bin/env bash
# scripts/verify-consumer.sh (--rev SHA | --tag vX.Y.Z)
#
# Can a stranger's clean build container fetch the kubeclaw-proto git dependency?
# Runs `cargo fetch` in a throwaway rust:1.98.1 container with NO credentials (empty HOME, nothing
# mounted), once with cargo's built-in git client and once with CARGO_NET_GIT_FETCH_WITH_CLI=true.
# Exit: 0 at least one mode fetched, 1 both failed, 3 forge unreachable (gate blocked).
set -euo pipefail

usage() { echo "usage: verify-consumer.sh (--rev SHA | --tag vX.Y.Z)" >&2; exit 64; }
[ $# -eq 2 ] || usage
case "$1" in --rev) SEL=rev ;; --tag) SEL=tag ;; *) usage ;; esac
VAL="$2"
URL="${CONSUMER_GIT_URL:-https://github.com/mrmagooey/kubeclaw.git}"
IMAGE="${CONSUMER_RUST_IMAGE:-rust:1.98.1}"   # full image: has git; -slim does not
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD
command -v docker >/dev/null || { echo "verify-consumer.sh: docker not found" >&2; exit 1; }

# Control: plain anonymous git can reach the forge from inside the container.
if ! docker run --rm -e HOME=/tmp/h -e GIT_TERMINAL_PROMPT=0 "$IMAGE" git ls-remote "$URL" HEAD >/dev/null 2>&1; then
  echo "BLOCKED: anonymous 'git ls-remote $URL' fails inside $IMAGE (no network, or the repo is not public)" >&2
  exit 3
fi

INNER='set -e
mkdir -p /tmp/h /tmp/c/src && cd /tmp/c
printf "[package]\nname = \"consumer\"\nversion = \"0.0.0\"\nedition = \"2021\"\n[dependencies]\nkubeclaw-proto = { git = \"%s\", %s = \"%s\", default-features = false }\n" "$URL" "$SEL" "$VAL" > Cargo.toml
echo "fn main() {}" > src/main.rs
cargo fetch'

try() { # $1 label, $2 CARGO_NET_GIT_FETCH_WITH_CLI value or "" for unset
  local label="$1" cli="$2" out; local -a extra=()
  [ -z "$cli" ] || extra=(-e "CARGO_NET_GIT_FETCH_WITH_CLI=$cli")
  if out="$(docker run --rm -e HOME=/tmp/h -e GIT_TERMINAL_PROMPT=0 -e URL="$URL" -e SEL="$SEL" -e VAL="$VAL" \
        ${extra[@]+"${extra[@]}"} "$IMAGE" bash -c "$INNER" 2>&1)"; then
    echo "$label: PASS"; RC_ANY=1
  else
    echo "$label: FAIL"; printf '%s\n' "$out" | tail -n 8 | sed 's/^/    /'
  fi
}
RC_ANY=0
try builtin-git ""
try git-cli true
[ "$RC_ANY" = 1 ] || exit 1
