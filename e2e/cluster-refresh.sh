#!/usr/bin/env bash
# e2e/cluster-refresh.sh [--restart-all] [--reset-db]
#
# Reuse a running e2e profile instead of recreating it: rebuild the e2e images on the host (cached), load them into the
# EXISTING node, re-push the two registry tools, re-apply the overlay, roll the Deployments that run a changed :e2e image,
# and wait for them. About 3.5 min cheaper per cycle than cluster-up.sh (no profile delete/create, no Cilium init).
#
# When to use which (docs/specs/2026-10-27-v2-test-speed.md):
#   refresh   between code changes while iterating on the affected or smoke tier (gate.sh --tier affected|smoke|files).
#   recreate  (cluster-up.sh) for the full gate, after a change to Cilium/minikube/the host fixtures/the Ergo or acme TLS
#             material, whenever a refresh fails, and periodically: a reused cluster ACCUMULATES state. Postgres keeps every
#             row the earlier runs wrote (one full gate left ~1.18M authz_audit rows, enough to time out admin_login's audit
#             read; docs/PROJECT-STATE.md, gate 2026-11-10), Conduit keeps its users and rooms, and the cluster keeps any
#             objects a killed test did not clean up. --reset-db drops the Postgres data (see below) when only the DB is the
#             problem.
#
#   --restart-all  roll every Deployment in the namespace that runs an :e2e image, changed or not.
#   --reset-db     also wipe Postgres (its data is an emptyDir: the pod is deleted) and delete the broker-signing-key Secret,
#                  so broker + coordinator start against an empty, freshly migrated DB exactly as on a new cluster; the next
#                  gate run seeds the key again (gate.sh seed_if_unseeded / support::adopt_or_bring_up).
#
# What a refresh redoes, and what it deliberately leaves alone (cluster-up.sh does both):
#   redoes   image build + load; the registry push of tool-http-get:e2e and tool-http-request:e2e (the e2e registers
#            them BY DIGEST, which changes with the image; tests read the digest from the node at test time); the overlay
#            and secret-namespaces apply (resets the catalog ConfigMap etc. to the manifests); the restart of :e2e
#            Deployments (same tag, new image ID); Vault's `post` configuration (dev mode is in-memory and idempotent);
#            tcp-echo-ext when kubeclaw-tcp-echo:e2e changed (host fixtures only).
#   keeps    the profile, Cilium, the registry addon, every Secret (conduit-registration is random per cluster and Conduit
#            only reads it at start, so regenerating it would break the matrix tests; broker-signing-key and the marker
#            annotations are the tests' adoption state; dynamic-ca and .acme-tls/.ergo-tls match the running fixtures), the
#            host fixture containers, and the DB unless --reset-db.
#
# Safety: the profile must exist and pass the same ownership check cluster-up.sh runs before it deletes one (harness-lib.sh);
# nothing is deleted except recorded port-forwards and, with --reset-db, the harness's own Postgres pod and signing-key Secret.
# KUBECLAW_E2E_DRY_RUN=1 runs the checks and prints the plan. Every kubectl call is pinned to the profile's context.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh"

RESTART_ALL=0
RESET_DB=0
for a in "$@"; do
  case "$a" in
    --restart-all) RESTART_ALL=1 ;;
    --reset-db) RESET_DB=1 ;;
    -h | --help) sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d'; exit 0 ;;
    *) echo "usage: cluster-refresh.sh [--restart-all] [--reset-db]" >&2; exit 2 ;;
  esac
done

# Broker and coordinator need the broker-signing-key Secret; these two capability Deployments fetch a key set from the
# broker before they report Ready. On a cluster whose Secret was never seeded (or was just deleted) none of them can become
# Available, so the refresh does not wait for them (the gate seeds the key; cluster-up.sh makes the same exception).
KEY_DEPENDENT="broker coordinator capability-echo capability-summarise"

harness_check_shard_config || exit 1
harness_check_fixture_ca || exit 1
harness_check_run_dir || exit 1
profiles="$(minikube profile list -o json 2>&1)" || { echo "cluster-refresh: 'minikube profile list' failed: ${profiles}" >&2; exit 1; }
if ! grep -Eq "\"Name\": *\"${PROFILE}\"" <<<"${profiles}"; then
  echo "cluster-refresh: minikube profile '${PROFILE}' does not exist; bring it up with e2e/cluster-up.sh first" >&2
  exit 1
fi
harness_check_profile_ownership || exit 1
kubectl get --raw=/readyz >/dev/null || { echo "cluster-refresh: the apiserver of '${PROFILE}' is not ready" >&2; exit 1; }
kubectl get namespace "${NAMESPACE}" >/dev/null || { echo "cluster-refresh: namespace ${NAMESPACE} is missing; run e2e/cluster-up.sh" >&2; exit 1; }

# The settings must describe THIS profile: refreshing a shard with the fixture profile's defaults would apply an
# un-rewritten overlay and could recreate tcp-echo-ext (the fixture profile's container) on the wrong network.
actual_subnet="$(host_docker network inspect -f '{{range .IPAM.Config}}{{.Subnet}} {{end}}' "${PROFILE}" 2>/dev/null || true)"
if [ -n "${actual_subnet}" ] && [[ " ${actual_subnet} " != *" ${HARNESS_SUBNET} "* ]]; then
  echo "cluster-refresh: profile ${PROFILE} is on docker subnet ${actual_subnet% }, not ${HARNESS_SUBNET}: set KUBECLAW_E2E_SUBNET (and" >&2
  echo "  KUBECLAW_E2E_HOST_FIXTURES=0 for a shard), or refresh shards with e2e/shards-up.sh --refresh" >&2
  exit 1
fi
if [ "${HARNESS_HOST_FIXTURES}" = 1 ]; then
  for c in "${HARNESS_CONTAINERS[@]}"; do
    running="$(host_docker inspect -f '{{.State.Running}}' "${c}" 2>/dev/null || true)"
    if [ "${running}" != true ] || ! harness_container_on_profile_network "${c}"; then
      echo "cluster-refresh: host fixture ${c} is not running on ${PROFILE}'s network; a refresh does not recreate fixtures, run e2e/cluster-up.sh" >&2
      exit 1
    fi
  done
fi

if dry_run; then
  echo "DRY-RUN would: build the e2e images and load them into ${PROFILE}"
  echo "DRY-RUN would: push tool-http-get:e2e and tool-http-request:e2e to the registry addon"
  echo "DRY-RUN would: kubectl apply -k e2e/manifests and e2e/secret-namespaces"
  echo "DRY-RUN would: roll the :e2e Deployments in ${NAMESPACE} ($([ "${RESTART_ALL}" = 1 ] && echo all || echo 'those with a changed image'))"
  [ "${RESET_DB}" = 0 ] || echo "DRY-RUN would: delete the postgres pod and secret/broker-signing-key in ${NAMESPACE}"
  echo "== dry run: checks passed, exiting before any change =="
  exit 0
fi
trap harness_kill_bg EXIT

echo "== hygiene: stopping the port-forwards a previous e2e run recorded in ${PID_FILE} (their pods are about to roll) =="
harness_stop_port_forwards

# Image IDs of every :e2e tag in the node, "tag id" per line (an absent tag reads as "-").
node_image_ids() {
  local tag
  while IFS= read -r tag; do
    case "${tag}" in *:e2e) ;; *) continue ;; esac
    printf '%s %s\n' "${tag}" "$(node_docker image inspect -f '{{.Id}}' "${tag}" 2>/dev/null || echo -)"
  done < <("${SCRIPT_DIR}/build-images.sh" --list-images)
}

T0=${SECONDS}
before="$(node_image_ids)"
echo "== building the e2e images on the host docker daemon (cached) =="
"${SCRIPT_DIR}/build-images.sh"
echo "== loading them into the existing node of ${PROFILE} =="
"${SCRIPT_DIR}/build-images.sh" --load-only "${PROFILE}"
after="$(node_image_ids)"
changed="$(comm -13 <(sort <<<"${before}") <(sort <<<"${after}") | awk '{print $1}')"
echo "== images whose ID changed: ${changed:-none} =="

echo "== re-pushing the registry tools (registered by digest) =="
REGISTRY_IP="$(kubectl -n kube-system get svc registry -o jsonpath='{.spec.clusterIP}')"
[ -n "${REGISTRY_IP}" ] || { echo "cluster-refresh: the registry addon Service has no clusterIP" >&2; exit 1; }
for t in tool-http-get tool-http-request; do
  node_docker tag "${t}:e2e" "${REGISTRY_IP}:80/${t}:e2e"
  node_docker push "${REGISTRY_IP}:80/${t}:e2e" >/dev/null
done

if [ "${HARNESS_HOST_FIXTURES}" = 1 ] && grep -qx 'kubeclaw-tcp-echo:e2e' <<<"${changed}"; then
  echo "== kubeclaw-tcp-echo:e2e changed: recreating the tcp-echo-ext host fixture =="
  harness_rm_container tcp-echo-ext
  host_docker run -d --name tcp-echo-ext --label kubeclaw.e2e=1 --network "${PROFILE}" --ip 192.168.58.11 kubeclaw-tcp-echo:e2e >/dev/null
fi

harness_apply_overlay
# A ConfigMap or Secret the pods read at start (the catalog is a subPath mount, which never updates in place) changed.
if grep -Eq '^(configmap|secret)/[^ ]+ configured$' <<<"${HARNESS_APPLY_OUT}"; then
  echo "== the apply changed a ConfigMap or Secret: rolling every :e2e Deployment =="
  RESTART_ALL=1
fi

if [ "${RESET_DB}" = 1 ]; then
  echo "== --reset-db: deleting the postgres pod (emptyDir data) and secret/broker-signing-key =="
  kubectl -n "${NAMESPACE}" delete pod -l app=postgres --wait=true --timeout=120s
  kubectl -n "${NAMESPACE}" rollout status deployment/postgres --timeout=180s
  kubectl -n "${NAMESPACE}" delete secret broker-signing-key --ignore-not-found
  RESTART_ALL=1
fi

# "name image image ..." for each Deployment in the namespace.
deploys="$(kubectl -n "${NAMESPACE}" get deployments -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.spec.template.spec.containers[*].image}{"\n"}{end}')"
to_roll=()
while read -r name images; do
  [ -n "${name}" ] || continue
  roll=0
  for img in ${images}; do
    case "${img}" in *:e2e) ;; *) continue ;; esac
    if [ "${RESTART_ALL}" = 1 ] || grep -qxF -- "${img}" <<<"${changed}"; then roll=1; fi
  done
  [ "${roll}" = 0 ] || to_roll+=("${name}")
done <<<"${deploys}"

if [ "${#to_roll[@]}" -eq 0 ]; then
  echo "== no Deployment runs a changed :e2e image; nothing to roll =="
else
  echo "== rolling: ${to_roll[*]} =="
  kubectl -n "${NAMESPACE}" rollout restart "${to_roll[@]/#/deployment/}"
  seeded=1
  kubectl -n "${NAMESPACE}" get secret broker-signing-key -o name >/dev/null 2>&1 || seeded=0
  for d in "${to_roll[@]}"; do
    if [ "${seeded}" = 0 ] && [[ " ${KEY_DEPENDENT} " == *" ${d} "* ]]; then
      echo "== not waiting for ${d}: broker-signing-key is not seeded (the gate seeds it) =="
      continue
    fi
    kubectl -n "${NAMESPACE}" rollout status "deployment/${d}" --timeout=300s
  done
fi

echo "== secret backends: re-running Vault's post configuration (idempotent; dev-mode Vault is in-memory) =="
bash "${SCRIPT_DIR}/secret-backends-up.sh" post

echo "== refreshed ${PROFILE} in $((SECONDS - T0)) s =="
