#!/usr/bin/env bash
# e2e/cluster-down.sh
set -euo pipefail

PROFILE="kubeclaw-v2"
# Pin every kubectl below to this profile's context: a changed shared current-context (another agent's
# `kubectl config use-context`) must not redirect the cluster-up/down steps (docs/specs/2026-10-07-v2-workload-identity.md §18).
kubectl() { command kubectl --context "${PROFILE}" "$@"; }
NAMESPACE="kubeclaw-e2e"

echo "== killing any port-forwards this test run left behind =="
pkill -f "kubectl.*port-forward.*${NAMESPACE}" 2>/dev/null || true

echo "== deleting namespace (drains Jobs, Secrets, everything in it) =="
kubectl delete namespace "${NAMESPACE}" --ignore-not-found --wait=true --timeout=120s 2>/dev/null || true

# M2d part 3 / M2e piece A (Task 9) / IRC channel (Task 6): range-target-ext
# (range-probe's target), tcp-echo-ext (tunnel-echo's target) and ergo-ext
# (irc-ergo's target) all live on the profile's docker bridge, so all three
# have to go before the profile does -- an attached container stops docker
# from removing the network, which would leave a half-deleted profile
# behind. This script never `eval`s minikube's docker-env, so `docker` here
# always targets the HOST daemon already -- the same daemon that owns the
# "kubeclaw-v2" network all three containers are attached to (see
# cluster-up.sh's own DOCKER_HOST-revert comment for why that distinction
# matters at all).
echo "== removing the external range-egress, tunnel-echo and irc-ergo targets =="
docker rm -f range-target-ext >/dev/null 2>&1 || true
docker rm -f tcp-echo-ext >/dev/null 2>&1 || true
docker rm -f ergo-ext >/dev/null 2>&1 || true
# acme-https-ext (the secret-backends HTTPS fixture) lives on the same bridge.
docker rm -f acme-https-ext >/dev/null 2>&1 || true

echo "== deleting the whole minikube profile =="
# The profile is single-purpose and disposable, so this also removes any
# leaked PersistentVolumes or stray namespaces in one step rather than
# hunting them down individually - fresh-profile-per-run is what makes that
# whole class of leak structurally impossible here.
minikube delete -p "${PROFILE}"

echo "== done =="
