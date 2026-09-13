#!/usr/bin/env bash
# e2e/cluster-up.sh
set -euo pipefail

PROFILE="kubeclaw-v2"
NAMESPACE="kubeclaw-e2e"
BROKER_CRATE_DIR="crates/broker"
TOOL_CRATE_DIR="reference/tool-http-get"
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
kubectl -n kube-system rollout status daemonset/cilium --timeout=180s

echo "== building broker and reference-tool images directly into minikube's docker daemon =="
eval "$(minikube -p "${PROFILE}" docker-env)"
# kubeclaw-broker path-depends on kubeclaw-proto (a workspace sibling), so it
# must build with the repo root as context. reference/tool-http-get is a
# standalone crate (Task 11) whose Dockerfile COPYs paths relative to its own
# directory, so it keeps the scoped context it was built and verified with.
docker build -t kubeclaw-broker:e2e -f "${REPO_ROOT}/${BROKER_CRATE_DIR}/Dockerfile" "${REPO_ROOT}"
docker build -t tool-http-get:e2e -f "${REPO_ROOT}/${TOOL_CRATE_DIR}/Dockerfile" "${REPO_ROOT}/${TOOL_CRATE_DIR}"

echo "== creating namespace =="
kubectl apply -f "${SCRIPT_DIR}/manifests/namespace.yaml"

echo "== seeding the upstream credential the broker will stamp (test fixture, not committed to git) =="
kubectl create secret generic broker-credentials \
  -n "${NAMESPACE}" \
  --from-literal=demo-secret-token=upstream-secret-abc123 \
  --dry-run=client -o yaml | kubectl apply -f -

echo "== applying restricted DNS, echo upstream, broker, network policy =="
kubectl apply -f "${SCRIPT_DIR}/manifests/restricted-dns.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/echo-upstream.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/broker.yaml"
kubectl apply -f "${SCRIPT_DIR}/manifests/networkpolicy.yaml"

echo "== waiting for workloads to come up =="
kubectl -n "${NAMESPACE}" rollout status deployment/restricted-dns --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/echo-upstream --timeout=120s
# NOT waiting on deployment/broker here: its Pod mounts the
# broker-signing-key Secret, which doesn't exist yet. Task 16's test setup
# creates that Secret (from a KeyRing it generates in-process) and only then
# waits for the broker's rollout - see Task 16 for why the key is seeded
# this way instead of the broker minting tokens for the test over HTTP.

echo "== cluster is up (broker Pod pending on its signing-key Secret)."
echo "== Run 'cd e2e && cargo test -- --test-threads=1' next - the first test to touch the broker finishes bringing it up. =="
