#!/usr/bin/env bash
# e2e/cluster-down.sh
set -euo pipefail

PROFILE="kubeclaw-v2"
NAMESPACE="kubeclaw-e2e"

echo "== killing any port-forwards this test run left behind =="
pkill -f "kubectl port-forward.*${NAMESPACE}" 2>/dev/null || true

echo "== deleting namespace (drains Jobs, Secrets, everything in it) =="
kubectl delete namespace "${NAMESPACE}" --ignore-not-found --wait=true --timeout=120s 2>/dev/null || true

echo "== deleting the whole minikube profile =="
# The profile is single-purpose and disposable, so this also removes any
# leaked PersistentVolumes or stray namespaces in one step rather than
# hunting them down individually - fresh-profile-per-run is what makes that
# whole class of leak structurally impossible here.
minikube delete -p "${PROFILE}"

echo "== done =="
