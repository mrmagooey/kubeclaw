#!/usr/bin/env bash
# Builds kubeclaw-e2e-openclaw:e2e on the host daemon and loads it into a minikube profile.
#   e2e/openclaw/build-image.sh [profile]      profile defaults to $KUBECLAW_E2E_PROFILE, then kubeclaw-e2e
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROFILE="${1:-${KUBECLAW_E2E_PROFILE:-kubeclaw-e2e}}"
IMAGE=kubeclaw-e2e-openclaw:e2e
if [ "$PROFILE" = kubeclaw-local ]; then echo "refusing: kubeclaw-local is not an e2e profile" >&2; exit 1; fi
# Always the host daemon, even if the caller's shell has minikube's docker-env.
env -u DOCKER_HOST -u DOCKER_TLS_VERIFY -u DOCKER_CERT_PATH -u MINIKUBE_ACTIVE_DOCKERD docker build -t "$IMAGE" "$HERE"
minikube -p "$PROFILE" image load "$IMAGE"
echo "loaded $IMAGE into $PROFILE"
