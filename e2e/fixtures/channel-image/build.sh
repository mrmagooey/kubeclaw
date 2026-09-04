#!/bin/bash
# Build the TEST FIXTURE ONLY channel image (see Dockerfile in this directory).
# Requires kubeclaw-orchestrator:${TAG:-latest} to already exist as the base image.
set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
cd "$REPO_ROOT"

docker build \
  --build-arg BASE=kubeclaw-orchestrator:${TAG:-latest} \
  -t kubeclaw-channel-http-fixture:${TAG:-latest} \
  e2e/fixtures/channel-image
