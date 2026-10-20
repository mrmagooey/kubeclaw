#!/usr/bin/env bash
# scripts/verify-release-artifacts.sh BINARY IMAGE [CAP_BINARY CAP_IMAGE] - end-to-end check of the BUILT artifacts (spec §8.3).
# Runs conformance/channel/tests/cli.rs (the real reference/channel-http adapter driven through the
# harness CLI) with the harness process replaced by (1) the static binary, (2) the container image.
# With the optional capability-kit pair, also checks that its static binary and image run (--help).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
{ [ $# -eq 2 ] || [ $# -eq 4 ]; } || { echo "usage: verify-release-artifacts.sh BINARY IMAGE [CAP_BINARY CAP_IMAGE]" >&2; exit 64; }
[ -f "$1" ] || { echo "verify-release-artifacts.sh: no such binary: $1" >&2; exit 1; }
BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
IMAGE="$2"
export PATH="$HOME/.cargo/bin:$PATH"
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD

[ "$(head -c4 "$BIN" | od -An -tx1 | tr -d ' \n')" = 7f454c46 ] \
  || { echo "verify-release-artifacts.sh: $BIN is not an ELF executable" >&2; exit 1; }
# glibc ldd says 'statically linked' for static-pie, 'not a dynamic executable' for non-PIE.
ldd "$BIN" 2>&1 | grep -Eq 'not a dynamic executable|statically linked' \
  || { echo "verify-release-artifacts.sh: $BIN is not statically linked" >&2; exit 1; }

NAME="kubeclaw-verify-$$"
OUTF="$(mktemp)"
trap 'docker rm -f "$NAME" >/dev/null 2>&1 || true; rm -f "$OUTF"' EXIT

# run_cli LABEL OVERRIDE EXPECTED-SUBSTRING: the test must report having spawned the override.
run_cli() {
  KUBECLAW_CONFORMANCE_CMD="$2" cargo test -p kubeclaw-conformance-channel --test cli -- --nocapture 2>&1 | tee "$OUTF"
  [ "${PIPESTATUS[0]}" = 0 ] || exit 1
  grep -Fx "harness command: $2" "$OUTF" >/dev/null \
    || { echo "verify-release-artifacts.sh: $1: the test did not run the override '$2'" >&2; exit 1; }
}

echo "== static binary against reference/channel-http =="
run_cli binary "$BIN"

echo "== container image against reference/channel-http =="
run_cli image "docker run --rm --name $NAME --network host $IMAGE"

if [ $# -eq 4 ]; then
  CAP_BIN="$(cd "$(dirname "$3")" && pwd)/$(basename "$3")"
  echo "== capability kit: static binary and image run =="
  [ "$(head -c4 "$CAP_BIN" | od -An -tx1 | tr -d ' \n')" = 7f454c46 ] \
    || { echo "verify-release-artifacts.sh: $CAP_BIN is not an ELF executable" >&2; exit 1; }
  ldd "$CAP_BIN" 2>&1 | grep -Eq 'not a dynamic executable|statically linked' \
    || { echo "verify-release-artifacts.sh: $CAP_BIN is not statically linked" >&2; exit 1; }
  "$CAP_BIN" --help >/dev/null || { echo "verify-release-artifacts.sh: $CAP_BIN --help failed" >&2; exit 1; }
  docker run --rm "$4" --help >/dev/null || { echo "verify-release-artifacts.sh: image $4 --help failed" >&2; exit 1; }
fi
echo "release artifacts ok"
