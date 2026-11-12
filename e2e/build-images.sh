#!/usr/bin/env bash
# e2e/build-images.sh
#
# Build every e2e image on the HOST docker daemon (persistent BuildKit cache,
# so a re-run with no source change is seconds and a one-file change is an
# incremental compile), using the single shared-cargo-build Dockerfile
# e2e/images.Dockerfile. Optionally load the result into a minikube profile.
#
#   e2e/build-images.sh                  build only (host daemon)
#   e2e/build-images.sh --load PROFILE   build, then load all images into PROFILE
#   e2e/build-images.sh --load-only PROFILE   load already-built images (no build)
#   e2e/build-images.sh -h | --help
#
# Daemon: builds always target the DEFAULT LOCAL Docker socket. DOCKER_HOST,
# DOCKER_TLS_VERIFY, DOCKER_CERT_PATH, DOCKER_CONTEXT and MINIKUBE_ACTIVE_DOCKERD
# are cleared on purpose so a leaked `minikube docker-env` can't redirect the
# build into a profile's daemon (which would defeat the persistent cache).
#
# Cache growth: the host BuildKit cache (cargo registry + two target dirs)
# grows without bound. Bound it with e.g.
#   docker builder prune --keep-storage 20GB      (or --filter until=168h)
# Pruning cold-starts the next build (~25 min).
#
# Loading pipes `docker save` of ALL images into the profile's own dockerd in
# one stream. The profile's daemon is addressed via `minikube docker-env`,
# captured first (never `eval "$(...)"`, which hides failure) and applied in a
# subshell so this script never leaves DOCKER_HOST pointing at it. After the
# load every tag is verified to exist in the profile's daemon.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# "<tag>=<Dockerfile target>" -- tags are what e2e/manifests and tests use.
IMAGES=(
  "kubeclaw-broker:e2e=broker"
  "kubeclaw-coordinator:e2e=coordinator"
  "tool-http-get:e2e=tool-http-get"
  "tool-http-request:e2e=tool-http-request"
  "tool-workspace-read:e2e=tool-workspace-read"
  "tool-slow:e2e=tool-slow"
  "fake-llm:e2e=fake-llm"
  "capability-echo:e2e=capability-echo"
  "capability-summarise:e2e=capability-summarise"
  "capability-external:e2e=capability-external"
  "capability-auth-proxy:e2e=capability-auth-proxy"
  "kubeclaw-channel-local:e2e=channel-local"
  "kubeclaw-channel-web:e2e=channel-web"
  "kubeclaw-channel-matrix:e2e=channel-matrix"
  "kubeclaw-channel-irc:e2e=channel-irc"
  "kubeclaw-channel-device:e2e=channel-device"
  "kubeclaw-tcp-echo:e2e=tcp-echo"
)

# Always the host daemon, even if the caller's shell has minikube's docker-env.
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD

usage() {
  sed -n '3,/^set -euo/p' "${BASH_SOURCE[0]}" | sed -n '/^#   e2e/p;/^#   e2e/!d' >&2
}

need() { command -v "$1" >/dev/null 2>&1 || { echo "build-images.sh: '$1' not found on PATH" >&2; exit 1; }; }

build() {
  need docker
  docker buildx version >/dev/null 2>&1 \
    || { echo "build-images.sh: 'docker buildx' is required (BuildKit cache mounts)" >&2; exit 1; }
  export DOCKER_BUILDKIT=1
  local entry tag target
  for entry in "${IMAGES[@]}"; do
    tag="${entry%%=*}"
    target="${entry##*=}"
    echo "== building ${tag} (target ${target}) =="
    # --load: always land the image in the local image store, even if the
    # default builder is a docker-container driver.
    docker build --load --provenance=false --sbom=false --target "${target}" -t "${tag}" \
      -f "${SCRIPT_DIR}/images.Dockerfile" "${REPO_ROOT}"
  done
}

load() {
  local profile="$1" entry tag tags=() env_out
  need docker; need minikube
  for entry in "${IMAGES[@]}"; do tags+=("${entry%%=*}"); done
  echo "== loading ${#tags[@]} images into minikube profile ${profile} =="
  # Capture first so set -e aborts if docker-env fails.
  if ! env_out="$(minikube -p "${profile}" docker-env)"; then
    echo "build-images.sh: 'minikube -p ${profile} docker-env' failed; is the profile running?" >&2
    exit 1
  fi
  docker save "${tags[@]}" | (
    eval "${env_out}"
    [ -n "${DOCKER_HOST:-}" ] || { echo "build-images.sh: docker-env did not set DOCKER_HOST; refusing to load into the host daemon" >&2; exit 1; }
    docker load >/dev/null
  )
  for tag in "${tags[@]}"; do
    ( eval "${env_out}"; docker image inspect "${tag}" >/dev/null 2>&1 ) \
      || { echo "build-images.sh: image ${tag} missing from profile ${profile}'s daemon after load" >&2; exit 1; }
  done
  echo "== all ${#tags[@]} images present in ${profile} =="
}

case "${1:-}" in
  -h|--help) usage; exit 0 ;;
  "") build ;;
  --load) [ -n "${2:-}" ] || { usage; exit 2; }; build; load "$2" ;;
  --load-only) [ -n "${2:-}" ] || { usage; exit 2; }; load "$2" ;;
  *) usage; exit 2 ;;
esac
