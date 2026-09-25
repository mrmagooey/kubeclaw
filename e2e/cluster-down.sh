#!/usr/bin/env bash
# e2e/cluster-down.sh
set -euo pipefail

PROFILE="kubeclaw-v2"
NAMESPACE="kubeclaw-e2e"

echo "== killing any port-forwards this test run left behind =="
pkill -f "kubectl port-forward.*${NAMESPACE}" 2>/dev/null || true

echo "== deleting namespace (drains Jobs, Secrets, everything in it) =="
kubectl delete namespace "${NAMESPACE}" --ignore-not-found --wait=true --timeout=120s 2>/dev/null || true

# M2d part 3: the external range-egress target lives on the profile's docker
# bridge, so it has to go before the profile does -- an attached container
# stops docker from removing the network, which would leave a half-deleted
# profile behind.
echo "== removing the external range-egress target =="
docker rm -f range-target-ext >/dev/null 2>&1 || true

echo "== deleting the whole minikube profile =="
# The profile is single-purpose and disposable, so this also removes any
# leaked PersistentVolumes or stray namespaces in one step rather than
# hunting them down individually - fresh-profile-per-run is what makes that
# whole class of leak structurally impossible here.
minikube delete -p "${PROFILE}"

echo "== done =="
