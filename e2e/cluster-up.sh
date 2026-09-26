#!/usr/bin/env bash
# e2e/cluster-up.sh
set -euo pipefail

PROFILE="kubeclaw-v2"
NAMESPACE="kubeclaw-e2e"
BROKER_CRATE_DIR="crates/broker"
COORDINATOR_CRATE_DIR="crates/coordinator"
TOOL_CRATE_DIR="reference/tool-http-get"
FAKE_LLM_CRATE_DIR="reference/fake-llm"
CAPABILITY_CRATE_DIR="reference/capability-echo"
CHANNEL_WEB_CRATE_DIR="reference/channel-web"
CHANNEL_MATRIX_CRATE_DIR="reference/channel-matrix"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

echo "== hygiene: killing stray port-forwards from a previous e2e run =="
pkill -f "kubectl port-forward.*${NAMESPACE}" 2>/dev/null || true

echo "== hygiene: deleting any pre-existing ${PROFILE} profile (every run starts from zero) =="
minikube delete -p "${PROFILE}" 2>/dev/null || true

echo "== bringing up a fresh minikube profile with Cilium =="
minikube start -p "${PROFILE}" \
  --driver=docker \
  --cni=cilium \
  --memory=8192 \
  --cpus=4

kubectl config use-context "${PROFILE}"

echo "== waiting for Cilium to be ready =="
# 600s, not 180s: Cilium's agent init runs six init containers and is
# I/O-bound, so on a shared host with a concurrent cargo build in flight it
# routinely needs well over three minutes. A run that timed out here at load
# 14.6 was still at Init:5/6 and progressing normally -- the old budget
# turned a slow-but-healthy bring-up into a bring-up failure, which is the
# single most misleading way for this harness to fail. Waiting longer costs
# nothing on an idle host: the wait ends when Cilium is ready, not when the
# budget expires.
kubectl -n kube-system rollout status daemonset/cilium --timeout=600s

echo "== building broker, coordinator and reference images directly into minikube's docker daemon =="
eval "$(minikube -p "${PROFILE}" docker-env)"
# kubeclaw-broker and kubeclaw-coordinator both path-depend on kubeclaw-proto
# (a workspace sibling), so both must build with the repo root as context.
# reference/tool-http-get and reference/fake-llm are standalone crates
# (no workspace path deps) whose Dockerfiles COPY paths relative to their
# own directory, so they keep the scoped context they were built and
# verified with. reference/capability-echo path-depends on kubeclaw-broker
# (VerifyingKeyRing::verify_identity, spec S5), so it builds with the repo
# root as context too, like broker/coordinator.
docker build -t kubeclaw-broker:e2e -f "${REPO_ROOT}/${BROKER_CRATE_DIR}/Dockerfile" "${REPO_ROOT}"
docker build -t kubeclaw-coordinator:e2e -f "${REPO_ROOT}/${COORDINATOR_CRATE_DIR}/Dockerfile" "${REPO_ROOT}"
docker build -t tool-http-get:e2e -f "${REPO_ROOT}/${TOOL_CRATE_DIR}/Dockerfile" "${REPO_ROOT}/${TOOL_CRATE_DIR}"

echo "== enabling the minikube registry addon and pushing tool-http-get by digest (A20) =="
minikube addons enable registry -p "${PROFILE}"
kubectl -n kube-system rollout status deployment/registry --timeout=120s
REGISTRY_IP="$(kubectl -n kube-system get svc registry -o jsonpath='{.spec.clusterIP}')"
if [ -z "${REGISTRY_IP}" ]; then
  echo "registry addon Service has no clusterIP after rollout" >&2
  exit 1
fi
# localhost:5000 does NOT work under this Cilium/docker-driver setup (spike
# finding, .superpowers/sdd/2026-09-25-v2-registry-authz/
# spike-registry-addon.md) -- the node's dockerd never listens there. The
# Service ClusterIP on port 80 does: the node trusts 10.96.0.0/12 (the
# service CIDR) as an insecure registry, so push and kubelet pull-by-digest
# both work against it with no TLS setup. The IP is assigned fresh per
# cluster and is read again at test time (never hardcoded) by
# e2e/tests/support/mod.rs's `resolve_registry_digest_ref`.
docker tag tool-http-get:e2e "${REGISTRY_IP}:80/tool-http-get:e2e"
docker push "${REGISTRY_IP}:80/tool-http-get:e2e"

docker build -t fake-llm:e2e -f "${REPO_ROOT}/${FAKE_LLM_CRATE_DIR}/Dockerfile" "${REPO_ROOT}/${FAKE_LLM_CRATE_DIR}"
docker build -t capability-echo:e2e -f "${REPO_ROOT}/${CAPABILITY_CRATE_DIR}/Dockerfile" "${REPO_ROOT}"
# M2e piece A (Task 9): reference/channel-local is a standalone crate living
# in the same Cargo workspace as kubeclaw-broker (it links nothing from it
# beyond a shared Cargo.lock, per tool-http-get's own precedent of never
# importing this workspace's internal crates) -- repo-root build context,
# same reasoning as capability-echo above. (reference/tcp-echo's own image
# is built later, directly into the HOST docker daemon -- see the
# tcp-echo-ext block below for why.)
docker build -t kubeclaw-channel-local:e2e -f "${REPO_ROOT}/reference/channel-local/Dockerfile" "${REPO_ROOT}"
# reference/channel-web path-depends on kubeclaw-proto (TOKEN_HEADER, the
# channel gRPC protocol), same as reference/channel-http -- repo root context.
docker build -t kubeclaw-channel-web:e2e -f "${REPO_ROOT}/${CHANNEL_WEB_CRATE_DIR}/Dockerfile" "${REPO_ROOT}"
# reference/channel-matrix path-depends on kubeclaw-proto too -- repo root context.
docker build -t kubeclaw-channel-matrix:e2e -f "${REPO_ROOT}/${CHANNEL_MATRIX_CRATE_DIR}/Dockerfile" "${REPO_ROOT}"

echo "== creating namespace =="
kubectl apply -f "${SCRIPT_DIR}/manifests/namespace.yaml"

echo "== pulling the real Dex OIDC provider image into minikube's docker daemon (M2c Task 8) =="
docker pull dexidp/dex:v2.41.1

echo "== pulling the real Conduit Matrix homeserver image into minikube's docker daemon (M2d Task 1) =="
docker pull matrixconduit/matrix-conduit:v0.10.13@sha256:b0d24248e94f944ca49f90f10c429e3d65f4472bdde25661ecea9840134fb133

echo "== seeding the upstream credentials the broker will stamp (test fixtures, not committed to git) =="
kubectl create secret generic broker-credentials \
  -n "${NAMESPACE}" \
  --from-literal=demo-secret-token=upstream-secret-abc123 \
  --from-literal=anthropic-fake-key=fake-anthropic-key-e2e \
  --from-literal=oidc-client-secret=kubeclaw-web-secret-e2e \
  --dry-run=client -o yaml | kubectl apply -f -

echo "== seeding the e2e Postgres password (test fixture, not committed to git) =="
kubectl create secret generic postgres-credentials \
  -n "${NAMESPACE}" \
  --from-literal=password=kubeclaw-e2e-password \
  --from-literal=database-url="postgres://kubeclaw:kubeclaw-e2e-password@postgres.${NAMESPACE}.svc.cluster.local:5432/kubeclaw" \
  --dry-run=client -o yaml | kubectl apply -f -

echo "== seeding the Conduit registration token (M2d Task 1, random each run, not committed to git) =="
kubectl create secret generic conduit-registration \
  -n "${NAMESPACE}" \
  --from-literal=token="$(openssl rand -hex 16)" \
  --dry-run=client -o yaml | kubectl apply -f -

# M2d part 3 (CIDR-scoped egress): the one target an *approved* Range entry
# can legitimately reach. It is a plain container on the profile's own docker
# bridge, NOT a Kubernetes pod, and that is deliberate:
#   * A Range can never approve an address inside the cluster's own pod or
#     service CIDR -- that is exactly what the mandatory deny-list is for
#     (spec E6) -- so the target has to live outside them.
#   * A hostNetwork pod on the node's own IP looks like it fits, but Cilium
#     classifies the node address as `reserved:host` in its ipcache, and that
#     identity takes precedence over any CIDR identity, so a NetworkPolicy
#     `ipBlock` never matches it. Verified live on this cluster: from the
#     broker pod, 192.168.58.10 (a bridge address) is reachable under the
#     broker-egress ipBlock while 192.168.58.2 (the node itself) is not.
#     Cilium's documented workaround, policy-cidr-match-mode=nodes, would
#     fix it but changes what every CIDR policy in the cluster means and
#     needs a CNI restart on every bring-up -- too much blast radius for a
#     test fixture.
#   * An external address is also the honest scenario: the feature exists to
#     approve a network range the cluster does not own.
#
# Pre-existing bug fixed here (Task 9): both `docker run` blocks below name
# `--network "${PROFILE}"`, i.e. `kubeclaw-v2` -- but that network only
# exists on the HOST's docker daemon (where minikube's own node container
# lives, sharing this bridge with it -- verified live: `docker network
# inspect kubeclaw-v2` on the host shows subnet 192.168.58.0/24, the same
# subnet the node's own 192.168.58.2 sits on). `eval "$(minikube docker-env)"`
# above never gets reverted, so by this point in the script DOCKER_HOST
# still points at the *nested* dockerd inside the node container, which has
# no such network at all (confirmed live: `docker network ls` there lists
# only the default bridge/host/none). Confirmed root cause, not just the
# symptom: `docker run -d` prints the new container's ID *before* it
# attempts to attach networking, so a single failing invocation's output is
# "<container-id>\ndocker: Error response from daemon: ... network ...
# not found" -- one command, not two -- reproduced directly against a
# throwaway container/network name. Concretely: this is what made the very
# first `docker run` below (range-target-ext) fail outright with "network
# kubeclaw-v2 not found" before this fix, aborting the script under
# set -euo pipefail before the tcp-echo-ext block further down ever ran.
# Nothing after the two conduit/dex `docker pull`s above needs the nested
# daemon, so reverting to the host docker context here is safe for the rest
# of the script -- except that the image these `docker run`s use must now
# also exist on the HOST daemon: range-target-ext's `mccutchen/go-httpbin`
# is pulled fresh from Docker Hub either way, but `kubeclaw-tcp-echo:e2e`
# was `docker build`-ed above while DOCKER_HOST still pointed at the nested
# daemon, so the tcp-echo-ext block below rebuilds it here instead of
# reusing that nested-daemon image (no k8s Pod ever pulls this image by
# name, unlike capability-echo/channel-web/channel-matrix above, so it
# never needed to exist in the nested daemon in the first place). Any
# future build of an image that Kubernetes schedules must go ABOVE this
# unset; below it, docker targets the host daemon and the pod fails later
# with ErrImageNeverPull.
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH MINIKUBE_ACTIVE_DOCKERD
echo "== starting the external range-egress target on the profile's docker bridge =="
docker rm -f range-target-ext >/dev/null 2>&1 || true
docker run -d --name range-target-ext \
  --network "${PROFILE}" --ip 192.168.58.10 \
  -e PORT=18080 \
  mccutchen/go-httpbin:v2.15.0

# M2e piece A (Task 9): tunnel-echo's target, on the SAME docker bridge and
# for the identical reason as range-target-ext above -- not a Range entry
# this time, but a Destination::Tunnel one. connect.rs::resolve_and_check
# runs the same mandatory deny-list (KUBECLAW_INTERNAL_RANGES: the
# cluster's pod+service CIDRs) against a tunnel's resolved address at
# every connect (spec T5), so an in-cluster Pod or Service address would
# be unconditionally denied -- there is no way to make tcp-echo a
# Kubernetes Service and still have a *positive* tunnel-echo e2e result.
# 192.168.58.11 keeps this disjoint from range-target-ext's own .10 and
# from the node's own .2 (reserved:host in Cilium's ipcache, so an ipBlock
# never matches it -- see range-target-ext's own comment above).
echo "== building kubeclaw-tcp-echo:e2e into the HOST docker daemon (DOCKER_HOST unset above) =="
docker build -t kubeclaw-tcp-echo:e2e -f "${REPO_ROOT}/reference/tcp-echo/Dockerfile" "${REPO_ROOT}"
echo "== starting the tunnel-echo target on the profile's docker bridge =="
docker rm -f tcp-echo-ext >/dev/null 2>&1 || true
docker run -d --name tcp-echo-ext \
  --network "${PROFILE}" --ip 192.168.58.11 \
  kubeclaw-tcp-echo:e2e

echo "== applying restricted DNS, echo upstream, broker, postgres, fake-llm, coordinator, capability-echo, network policy =="
kubectl apply -f "${SCRIPT_DIR}/manifests/restricted-dns.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/echo-upstream.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/broker.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/postgres.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/fake-llm.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/coordinator-rbac.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/coordinator.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/capability-echo.yaml"
# M2c Task 8: the real Dex OIDC provider the coordinator's OIDC verifier
# and channel-web's token exchange both front through the broker catalog
# (broker.yaml's oidc-jwks/oidc-token entries).
kubectl apply -f "${SCRIPT_DIR}/manifests/dex.yaml"
# M2d Task 1: the real Conduit Matrix homeserver, same "prove it against
# something that didn't come from this repo's own design" reasoning as
# Dex above. Depends on the conduit-registration Secret seeded above.
kubectl apply -f "${SCRIPT_DIR}/manifests/conduit.yaml"
# Pends on the channel-web-credentials Secret (gRPC session credential +
# broker capability token), which -- like broker.yaml's broker-signing-key
# -- is not created here; Task 8's live-cluster e2e test setup creates it,
# together with the oidc-token/oidc-jwks catalog entries and the
# channel_manifest DB row this adapter needs to do anything useful. This
# Pod is expected to sit in ContainerCreating until then.
kubectl apply -f "${SCRIPT_DIR}/manifests/channel-web.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/networkpolicy.yaml"

echo "== waiting for workloads to come up =="
kubectl -n "${NAMESPACE}" rollout status deployment/restricted-dns --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/echo-upstream --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/postgres --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/fake-llm --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/dex --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/conduit --timeout=120s
# NOT waiting on deployment/broker, deployment/coordinator or
# deployment/capability-echo here: broker and coordinator both mount the
# broker-signing-key Secret, which doesn't exist yet - e2e/tests/support/
# mod.rs's bring_up_broker_and_coordinator() (turn.rs, capability.rs) or
# egress.rs's own copy creates that Secret (from a KeyRing generated
# in-process) and only then waits for their rollouts. capability-echo does
# not bind its listener (so never reports Ready) until it can fetch a key
# set from the broker itself, which transitively depends on that same
# Secret existing - so it is caught by the identical ordering constraint
# one hop downstream. See that module for why the key is seeded this way
# instead of either process minting its own independently.

echo "== cluster is up (broker and coordinator Pods pending on the signing-key Secret)."
echo "== Run 'cd e2e && cargo test -- --test-threads=1' next - the first test to touch the broker finishes bringing it up. =="
