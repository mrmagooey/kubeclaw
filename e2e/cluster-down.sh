#!/usr/bin/env bash
# e2e/cluster-down.sh
set -euo pipefail

# Safety variables (KUBECLAW_E2E_PROFILE/NAMESPACE/FORCE_RECREATE/ADOPT/DRY_RUN): see the header of cluster-up.sh.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh"

harness_preflight

echo "== stopping the port-forwards this test run recorded =="
harness_stop_port_forwards

echo "== deleting namespace (drains Jobs, Secrets, everything in it) =="
do_destructive "kubectl delete namespace ${NAMESPACE}" \
  kubectl delete namespace "${NAMESPACE}" --ignore-not-found --wait=true --timeout=120s 2>/dev/null || true

# M2d part 3 / M2e piece A (Task 9) / IRC channel (Task 6): range-target-ext
# (range-probe's target), tcp-echo-ext (tunnel-echo's target) and ergo-ext
# (irc-ergo's target) all live on the profile's docker bridge, so all three
# have to go before the profile does -- an attached container stops docker
# from removing the network, which would leave a half-deleted profile
# behind. This script never `eval`s minikube's docker-env, so `docker` here
# always targets the HOST daemon already -- the same daemon that owns the
# "${PROFILE}" network all three containers are attached to (see
# cluster-up.sh's own DOCKER_HOST-revert comment for why that distinction
# matters at all).
echo "== removing the external range-egress, tunnel-echo and irc-ergo targets =="
harness_rm_container range-target-ext
harness_rm_container tcp-echo-ext
harness_rm_container ergo-ext
# acme-https-ext (the secret-backends HTTPS fixture) lives on the same bridge.
harness_rm_container acme-https-ext

echo "== deleting the whole minikube profile =="
# The profile is single-purpose and disposable, so this also removes any
# leaked PersistentVolumes or stray namespaces in one step rather than
# hunting them down individually - fresh-profile-per-run is what makes that
# whole class of leak structurally impossible here.
harness_delete_profile

echo "== done =="
