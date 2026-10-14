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

# glibc ldd says 'statically linked' for static-pie, 'not a dynamic executable' for non-PIE.
ldd "$BIN" 2>&1 | grep -Eq 'not a dynamic executable|statically linked' \
  || { echo "verify-release-artifacts.sh: $BIN is not statically linked" >&2; exit 1; }

echo "== static binary against reference/channel-http =="
KUBECLAW_CONFORMANCE_CMD="$BIN" cargo test -p kubeclaw-conformance-channel --test cli -- --nocapture

echo "== container image against reference/channel-http =="
KUBECLAW_CONFORMANCE_CMD="docker run --rm --network host $IMAGE" \
  cargo test -p kubeclaw-conformance-channel --test cli -- --nocapture
echo "release artifacts ok"
