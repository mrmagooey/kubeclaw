#!/usr/bin/env bash
# e2e/cluster-down.sh
set -euo pipefail

PROFILE="kubeclaw-v2"
NAMESPACE="kubeclaw-e2e"

echo "== killing any port-forwards this test run left behind =="
pkill -f "kubectl port-forward.*${NAMESPACE}" 2>/dev/null || true

echo "== deleting namespace (drains Jobs, Secrets, everything in it) =="
kubectl delete namespace "${NAMESPACE}" --ignore-not-found --wait=true --timeout=120s 2>/dev/null || true

# M2d part 3 / M2e piece A (Task 9): both range-target-ext (range-probe's
# target) and tcp-echo-ext (tunnel-echo's target) live on the profile's
# docker bridge, so both have to go before the profile does -- an attached
# container stops docker from removing the network, which would leave a
# half-deleted profile behind. This script never `eval`s minikube's
# docker-env, so `docker` here always targets the HOST daemon already --
# the same daemon that owns the "kubeclaw-v2" network both containers are
# attached to (see cluster-up.sh's own DOCKER_HOST-revert comment for why
# that distinction matters at all).
echo "== removing the external range-egress and tunnel-echo targets =="
docker rm -f range-target-ext >/dev/null 2>&1 || true
docker rm -f tcp-echo-ext >/dev/null 2>&1 || true

echo "== deleting the whole minikube profile =="
# The profile is single-purpose and disposable, so this also removes any
# leaked PersistentVolumes or stray namespaces in one step rather than
# hunting them down individually - fresh-profile-per-run is what makes that
# whole class of leak structurally impossible here.
minikube delete -p "${PROFILE}"

echo "== done =="
