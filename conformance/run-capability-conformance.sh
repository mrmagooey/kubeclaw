#!/usr/bin/env bash
# Conformance check for a kubeclaw.capability.v1 CapabilityService image.
# Calls Health, Preprocess (with one real attachment), and PostTurn over
# Connect and asserts response shapes.
# Usage: run-capability-conformance.sh <image> [port] [effect]
# effect: "transform" | "augment" — if "augment", assert persistedContent is
# unset (spec section 5: an augmenter only prefixes the prompt). Omit for a
# capability whose kind mixes both, or to skip that one assertion.
set -euo pipefail
IMAGE="${1:?usage: run-capability-conformance.sh <image> [port] [effect]}"
PORT="${2:-8090}"
EFFECT="${3:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
docker run -d --name conf-capability -p "$PORT:$PORT" -e PORT="$PORT" "$IMAGE" >/dev/null
trap 'docker rm -f conf-capability >/dev/null 2>&1 || true' EXIT
sleep 2
# tsx, not plain node: capability-client.mjs imports core's generated proto
# TypeScript source directly (src/gen/.../capability_pb.ts) so the release
# tarball (.github/workflows/release-conformance.yml) doesn't have to ship a
# separate compiled dist/ tree alongside conformance/ — tsx is already a
# core devDependency.
npx tsx "$HERE/capability-client.mjs" "http://localhost:$PORT" "$EFFECT"
