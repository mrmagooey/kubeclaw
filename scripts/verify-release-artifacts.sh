#!/usr/bin/env bash
# scripts/verify-release-artifacts.sh BINARY IMAGE - end-to-end check of the BUILT artifacts (spec §8.3).
# Runs conformance/channel/tests/cli.rs (the real reference/channel-http adapter driven through the
# harness CLI) with the harness process replaced by (1) the static binary, (2) the container image.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
[ $# -eq 2 ] || { echo "usage: verify-release-artifacts.sh BINARY IMAGE" >&2; exit 64; }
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
echo "release artifacts ok"
