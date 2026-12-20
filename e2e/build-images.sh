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
#   e2e/build-images.sh --load-changed PROFILE   load only the tags whose content differs in PROFILE's node (refresh); never builds, so build first
#   e2e/build-images.sh --prefetch       pull the third-party images into the HOST daemon if missing
#   e2e/build-images.sh --list-images    print every tag a load sends (e2e images, then third-party)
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
#
# Third-party images (THIRD_PARTY_IMAGES) ride in the same stream: pulled ONCE into the host daemon (--prefetch, or on
# demand by a load) and then always loaded from there, so a fresh node never pulls them from the internet and a
# Docker Hub rate limit or outage cannot fail a bring-up that has run once on this host. Only TAG references can go
# this way: a `docker save` of a digest reference carries no name, and a node-side pull by digest re-downloads the
# layers anyway (the loaded layers have no registry blob mapping), so digest-pinned images (conduit, postgres) stay
# node-side pulls (cluster-up.sh runs the conduit one in the background).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# "<tag>=<Dockerfile target>" -- tags are what e2e/manifests and tests use.
IMAGES=(
  "kubeclaw-broker:e2e=broker"
  "kubeclaw-coordinator:e2e=coordinator"
  "kubeclaw-flow-reader:e2e=kubeclaw-flow-reader"
  "tool-http-get:e2e=tool-http-get"
  "tool-http-request:e2e=tool-http-request"
  "tool-workspace-read:e2e=tool-workspace-read"
  "tool-slow:e2e=tool-slow"
  "tool-exec-fixture:e2e=tool-exec-fixture"
  "tool-sandbox-fixture:e2e=tool-sandbox-fixture"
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

# Tag-referenced third-party images the node runs. Each must match its manifest's `image:` exactly
# (harness_safety.rs pins this list against e2e/manifests and deploy/base).
#   dexidp/dex            e2e/manifests/dex.yaml
#   hashicorp/vault       e2e/manifests/vault.yaml
#   coredns/coredns       deploy/base/{broker-dns,restricted-dns}.yaml, e2e/manifests/fake-public-dns.yaml
#   mccutchen/go-httpbin  e2e/manifests/echo-upstream.yaml (the host fixtures run it on the host daemon too)
#   envoyproxy/envoy      deploy/components/envoy-egress (the e2e envoy overlay e2e/manifests-envoy; the host daemon already has it)
#   busybox               the DNS-probe Pods install_e2e.rs starts mid-run (kubectl run --image=busybox:1.36)
THIRD_PARTY_IMAGES=(
  "dexidp/dex:v2.41.1"
  "hashicorp/vault:1.17.6"
  "coredns/coredns:1.11.3"
  "mccutchen/go-httpbin:v2.15.0"
  "busybox:1.36"
  "envoyproxy/envoy:distroless-v1.40.2"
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
  # The cargo profile of the e2e binaries (root Cargo.toml [profile.e2e]); KUBECLAW_E2E_CARGO_PROFILE=release builds the
  # release binaries instead (slower to rebuild, the exact production codegen). images.Dockerfile itself defaults to release.
  local cargo_profile="${KUBECLAW_E2E_CARGO_PROFILE:-e2e}"
  case "${cargo_profile}" in
    *[!A-Za-z0-9_-]* | "") echo "build-images.sh: bad KUBECLAW_E2E_CARGO_PROFILE '${cargo_profile}'" >&2; exit 2 ;;
  esac
  echo "== cargo profile: ${cargo_profile} =="
  local entry tag target
  for entry in "${IMAGES[@]}"; do
    tag="${entry%%=*}"
    target="${entry##*=}"
    echo "== building ${tag} (target ${target}) =="
    # --load: always land the image in the local image store, even if the
    # default builder is a docker-container driver.
    docker build --load --provenance=false --sbom=false --target "${target}" -t "${tag}" \
      --build-arg "KUBECLAW_E2E_CARGO_PROFILE=${cargo_profile}" \
      -f "${SCRIPT_DIR}/images.Dockerfile" "${REPO_ROOT}"
  done
}

# Pulls each third-party image into the host daemon unless it is already there (a cache: no registry round trip when present).
prefetch() {
  need docker
  local ref
  for ref in "${THIRD_PARTY_IMAGES[@]}"; do
    if docker image inspect "${ref}" >/dev/null 2>&1; then continue; fi
    echo "== pulling ${ref} into the host daemon (once; later loads reuse it) =="
    docker pull "${ref}" >/dev/null
  done
}

all_tags() {
  local entry
  for entry in "${IMAGES[@]}"; do echo "${entry%%=*}"; done
  printf '%s\n' "${THIRD_PARTY_IMAGES[@]}"
}

# Content fingerprint of an image: its creation time and layer diff IDs. Unlike the image ID, it is the same in the host's
# containerd image store and in the node's daemon after a docker save | docker load.
fingerprint() { docker image inspect -f '{{.Created}} {{range .RootFS.Layers}}{{.}},{{end}}' "$1" 2>/dev/null || echo absent; }

load() {
  local profile="$1" changed_only="${2:-0}" tag tags=() env_out host node
  need docker; need minikube
  prefetch
  mapfile -t tags < <(all_tags)
  if [ "${changed_only}" = 1 ]; then
    env_out="$(minikube -p "${profile}" docker-env)" || { echo "build-images.sh: 'minikube -p ${profile} docker-env' failed" >&2; exit 1; }
    local differ=()
    for tag in "${tags[@]}"; do
      host="$(fingerprint "${tag}")"
      node="$( eval "${env_out}"; [ -n "${DOCKER_HOST:-}" ] || exit 1; fingerprint "${tag}" )" || { echo "build-images.sh: docker-env did not set DOCKER_HOST" >&2; exit 1; }
      [ "${host}" = "${node}" ] || differ+=("${tag}")
    done
    echo "== ${#differ[@]} of ${#tags[@]} images differ in ${profile}: ${differ[*]:-none} =="
    [ "${#differ[@]}" -gt 0 ] || return 0
    tags=("${differ[@]}")
  fi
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
  --load-changed) [ -n "${2:-}" ] || { usage; exit 2; }; load "$2" 1 ;;
  --prefetch) prefetch ;;
  --list-images) all_tags ;;
  *) usage; exit 2 ;;
esac
