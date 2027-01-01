#!/usr/bin/env bash
# e2e/cluster-refresh.sh [--restart-all] [--reset-db]
#
# Reuse a running e2e profile instead of recreating it: rebuild the e2e images on the host (cached), load them into the
# EXISTING node (only the images whose content differs), re-push the two registry tools, re-apply the overlay, roll every
# Deployment whose pods do not run the node's current :e2e image or whose overlay ConfigMaps/Secrets changed since it last
# started (recorded in the ConfigMap kubeclaw-e2e-refresh-state), and wait for them. Both decisions are made from cluster
# state, not from what this run changed, so re-running after a failed refresh still rolls what it left stale. About 3.5 min cheaper per cycle than cluster-up.sh (no profile delete/create, no Cilium init).
#
# On the HA profile (KUBECLAW_E2E_COORDINATOR_REPLICAS=3) the coordinator rolls one replica at a time (RollingUpdate, drain 120 s,
# grace 165 s) and its rollout wait is 900 s instead of 300 s. A refresh runs on an idle cluster, so each drain ends at once.
# Refreshing a profile into the other coordinator mode (single <-> active, e.g. kubeclaw-e2e-2 with REPLICAS=3) is a full stop:
# harness_apply_overlay scales the coordinator to 0 and waits until no coordinator pod is left before it applies the overlay.
# With 2 or 3 replicas the refresh first runs `cilium-kernel-compat.sh --check-statistic`, which refuses a node kernel without the
# iptables statistic match unless KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1.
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
#   External Deployments roll on a config change too (dex's subPath config.yaml, the CoreDNS Corefiles, conduit.toml).
#   conduit rolls with a warning (its homeserver state is an emptyDir and starts empty); postgres never rolls (its data is
#   an emptyDir): a postgres config change is reported and needs --reset-db or a recreate.
#   --reset-db     also wipe Postgres (its data is an emptyDir: the pod is deleted) and delete the broker-signing-key Secret,
#                  so broker + coordinator start against an empty, freshly migrated DB exactly as on a new cluster; the next
#                  gate run seeds the key again (gate.sh seed_if_unseeded / support::adopt_or_bring_up).
#
# What a refresh redoes, and what it deliberately leaves alone (cluster-up.sh does both):
#   redoes   image build + load; the registry push of tool-http-get:e2e and tool-http-request:e2e (the e2e registers
#            them BY DIGEST, which changes with the image; tests read the digest from the node at test time); the overlay
#            and secret-namespaces apply (resets the catalog ConfigMap etc. to the manifests); the rollout of stale
#            Deployments (same tag, new image ID; or a changed overlay ConfigMap/Secret); Vault's `post` configuration (dev mode is in-memory and idempotent);
#            tcp-echo-ext when kubeclaw-tcp-echo:e2e changed; ergo-ext / acme-https-ext with fresh TLS material when they
#            do not serve HARNESS_ERGO_TLS_DIR / HARNESS_ACME_TLS_DIR (acme also rewrites dynamic-ca and rolls the broker;
#            host fixtures only); the export bucket bootstrap (harness_garage_up: bucket, key, grant; idempotent, and the coordinator
#            rolls only when the key had to be created anew); the Cilium flow reader (part of the applied layer e2e/with-hubble/*
#            unless KUBECLAW_E2E_HUBBLE=0; restarted when its image changed, removed when the knob is 0).
#   keeps    the profile, Cilium, the registry addon, every Secret (conduit-registration is random per cluster and Conduit
#            only reads it at start, so regenerating it would break the matrix tests; broker-signing-key and the marker
#            annotations are the tests' adoption state; dynamic-ca and the acme-tls dir match the running fixtures), the
#            host fixture containers (a stopped one is started; a missing one is refused: run cluster-up.sh), and the DB
#            unless --reset-db.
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
    # A fixture that exists on this profile's network but is stopped (a host reboot) is started: it keeps its fixed address.
    # A missing one, or one on another network, is refused.
    why=
    running="$(host_docker inspect -f '{{.State.Running}}' "${c}" 2>/dev/null || true)"
    if [ "${running}" = false ] && harness_container_on_profile_network "${c}"; then
      if dry_run; then
        echo "DRY-RUN would: docker start ${c} (stopped host fixture)"
        running=true
      elif host_docker start "${c}" >/dev/null; then
        echo "== host fixture ${c} was stopped: started it =="
        running="$(host_docker inspect -f '{{.State.Running}}' "${c}" 2>/dev/null || true)"
      else
        why=" (docker start failed)"
      fi
    fi
    if [ "${running}" != true ] || ! harness_container_on_profile_network "${c}"; then
      echo "cluster-refresh: host fixture ${c} is not running on ${PROFILE}'s network${why}; a refresh does not recreate fixtures, run e2e/cluster-up.sh" >&2
      exit 1
    fi
  done
fi
# Several coordinator replicas need the node kernel's iptables statistic match (cilium-kernel-compat.sh header); refused without it
# unless KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1.
if [ "${HARNESS_COORDINATOR_REPLICAS}" != 1 ]; then
  "${SCRIPT_DIR}/cilium-kernel-compat.sh" --check-statistic || exit 1
fi

if dry_run; then
  echo "DRY-RUN would: build the e2e images and load them into ${PROFILE}"
  echo "DRY-RUN would: push tool-http-get:e2e and tool-http-request:e2e to the registry addon"
  echo "DRY-RUN would: kubectl apply -k e2e/$(harness_layer_dir) and e2e/secret-namespaces"
  echo "DRY-RUN would: $([ "${HARNESS_HUBBLE}" = 1 ] && echo 'wait for the Cilium flow reader, restarting it when kubeclaw-flow-reader:e2e changed' || echo 'remove the Cilium flow reader (KUBECLAW_E2E_HUBBLE=0)')"
  echo "DRY-RUN would: roll the :e2e Deployments in ${NAMESPACE} ($([ "${RESTART_ALL}" = 1 ] && echo all || echo 'those with a changed image'))"
  echo "DRY-RUN would: bootstrap the export bucket (harness_garage_up: Garage bucket, key, grant, Secret ${HARNESS_GARAGE_SECRET})"
  [ "${RESET_DB}" = 0 ] || echo "DRY-RUN would: delete the postgres pod and secret/broker-signing-key in ${NAMESPACE}"
  echo "== dry run: checks passed, exiting before any change =="
  exit 0
fi
trap harness_kill_bg EXIT

echo "== hygiene: stopping the port-forwards a previous e2e run recorded in ${PID_FILE} (their pods are about to roll) =="
harness_stop_port_forwards

STATE_CM="kubeclaw-e2e-refresh-state"

# One line per Deployment ("|"-separated: a tab would collapse an empty field under read): name | referenced ConfigMaps/Secrets ("configmap/x secret/y", volumes incl. projected,
# envFrom, env valueFrom) | containers ("name=image") | selector ("k=v,").
deployment_table() {
  kubectl -n "${NAMESPACE}" get deployments -o go-template='{{range .items}}{{.metadata.name}}{{"|"}}
{{- range .spec.template.spec.volumes}}{{with .configMap}}configmap/{{.name}} {{end}}{{with .secret}}secret/{{.secretName}} {{end}}
{{- with .projected}}{{range .sources}}{{with .configMap}}configmap/{{.name}} {{end}}{{with .secret}}secret/{{.name}} {{end}}{{end}}{{end}}{{end}}
{{- range .spec.template.spec.containers}}{{range .envFrom}}{{with .configMapRef}}configmap/{{.name}} {{end}}{{with .secretRef}}secret/{{.name}} {{end}}{{end}}
{{- range .env}}{{with .valueFrom}}{{with .configMapKeyRef}}configmap/{{.name}} {{end}}{{with .secretKeyRef}}secret/{{.name}} {{end}}{{end}}{{end}}{{end}}{{"|"}}
{{- range .spec.template.spec.containers}}{{.name}}={{.image}} {{end}}{{"|"}}
{{- range $k, $v := .spec.selector.matchLabels}}{{$k}}={{$v}},{{end}}{{"\n"}}{{end}}'
}

# "configmap/x=<resourceVersion>" for every ConfigMap and Secret in the namespace.
config_versions() {
  kubectl -n "${NAMESPACE}" get configmaps,secrets -o go-template='{{range .items}}{{if eq .kind "ConfigMap"}}configmap{{else}}secret{{end}}/{{.metadata.name}}={{.metadata.resourceVersion}}{{"\n"}}{{end}}'
}

# The refs of one table line resolved to "ref=rv" (sorted, comma separated), restricted to the refs in $3 when given.
versions_of() {
  local refs="$1" all="$2" only="${3:-}" r out=()
  for r in ${refs}; do
    if [ -n "${only}" ] && ! grep -qxF -- "${r}" <<<"${only}"; then continue; fi
    out+=("$(grep -m1 "^${r}=" <<<"${all}" || echo "${r}=absent")")
  done
  [ "${#out[@]}" -gt 0 ] || return 0
  printf '%s\n' "${out[@]}" | sort -u | paste -sd, -
}

# Only the entries of a "ref=rv,..." list whose ref is in $2 (newline list).
filter_versions() {
  local item out=()
  for item in ${1//,/ }; do
    if grep -qxF -- "${item%=*}" <<<"$2"; then out+=("${item}"); fi
  done
  [ "${#out[@]}" -gt 0 ] || return 0
  printf '%s\n' "${out[@]}" | sort -u | paste -sd, -
}

declare -A STATE=()
read_state() {
  local k v
  while IFS=$'\t' read -r k v; do [ -n "${k}" ] && STATE[${k}]="${v}"; done < <(
    kubectl -n "${NAMESPACE}" get configmap "${STATE_CM}" -o go-template='{{range $k, $v := .data}}{{$k}}{{"\t"}}{{$v}}{{"\n"}}{{end}}')
}
write_state() {
  local k args=()
  for k in "${!STATE[@]}"; do args+=("--from-literal=${k}=${STATE[${k}]}"); done
  kubectl -n "${NAMESPACE}" create configmap "${STATE_CM}" "${args[@]}" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
}

T0=${SECONDS}

# The config each Deployment last started with, as resourceVersions of the ConfigMaps/Secrets it references, is kept in the
# ConfigMap ${STATE_CM}. The first refresh of a cluster records the CURRENT versions (taken before this run's apply, so this
# run's own changes are still detected). Because the record is only advanced after a Deployment is rolled, a refresh that
# applies a change and then fails rolls it on the next run: the decision does not depend on what the failed run saw.
if [ -n "$(kubectl -n "${NAMESPACE}" get configmap "${STATE_CM}" --ignore-not-found -o name)" ]; then
  read_state
else
  echo "== first refresh of this cluster: recording the config versions the Deployments run with now =="
  pre_versions="$(config_versions)"
  while IFS='|' read -r name refs _ _; do
    [ -n "${name}" ] || continue
    STATE[${name}]="$(versions_of "${refs}" "${pre_versions}")"
  done < <(deployment_table)
  write_state
fi

echo "== building the e2e images on the host docker daemon (cached) =="
"${SCRIPT_DIR}/build-images.sh"
echo "== loading the images that differ into the existing node of ${PROFILE} =="
"${SCRIPT_DIR}/build-images.sh" --load-changed "${PROFILE}"

echo "== re-pushing the registry tools (registered by digest) =="
REGISTRY_IP="$(kubectl -n kube-system get svc registry -o jsonpath='{.spec.clusterIP}')"
[ -n "${REGISTRY_IP}" ] || { echo "cluster-refresh: the registry addon Service has no clusterIP" >&2; exit 1; }
for t in tool-http-get tool-http-request; do
  node_docker tag "${t}:e2e" "${REGISTRY_IP}:80/${t}:e2e"
  node_docker push "${REGISTRY_IP}:80/${t}:e2e" >/dev/null
done

# Compared with what the container RUNS, so a failed earlier refresh cannot hide the change.
if [ "${HARNESS_HOST_FIXTURES}" = 1 ] && [ "$(host_docker inspect -f '{{.Image}}' tcp-echo-ext)" != "$(host_docker image inspect -f '{{.Id}}' kubeclaw-tcp-echo:e2e)" ]; then
  echo "== tcp-echo-ext runs an older kubeclaw-tcp-echo:e2e: recreating the host fixture =="
  harness_rm_container tcp-echo-ext
  host_docker run -d --name tcp-echo-ext --label kubeclaw.e2e=1 --network "${PROFILE}" --ip 192.168.58.11 kubeclaw-tcp-echo:e2e >/dev/null
fi

# ergo-ext started from another checkout (the pre-2026-11-29 e2e/.ergo-tls location, or a since-deleted worktree) serves a
# CA the tests cannot read: regenerate HARNESS_ERGO_TLS_DIR and recreate it. Its datastore starts empty; the IRC test
# registers its accounts itself.
if [ "${HARNESS_HOST_FIXTURES}" = 1 ] && ! harness_ergo_current; then
  echo "== ergo-ext does not serve ${HARNESS_ERGO_TLS_DIR}: regenerating its TLS material and recreating the host fixture =="
  harness_ergo_up >/dev/null
fi

# Likewise acme-https-ext. Its old directory (and with it the CA key) is gone, so the CA is regenerated: secret-backends-up.sh
# pre issues it, recreates the fixture and rewrites dynamic-ca; the broker reads that bundle at start, so it rolls below.
ACME_HEALED=0
if [ "${HARNESS_HOST_FIXTURES}" = 1 ] && ! harness_acme_current; then
  echo "== acme-https-ext does not serve ${HARNESS_ACME_TLS_DIR}: regenerating the acme.test CA and recreating the host fixture =="
  bash "${SCRIPT_DIR}/secret-backends-up.sh" pre >/dev/null
  ACME_HEALED=1
fi

harness_apply_overlay
# The ConfigMaps and Secrets the overlay owns (created, configured or unchanged): only their versions decide a config roll,
# so a Secret a test rewrites (broker-signing-key, a stamped credential) never rolls anything.
owned="$(sed -nE 's#^((configmap|secret)/[^ ]+) (created|configured|unchanged)$#\1#p' <<<"${HARNESS_APPLY_OUT}" | sort -u)"

if [ "${RESET_DB}" = 1 ]; then
  echo "== --reset-db: deleting the postgres pod (emptyDir data) and secret/broker-signing-key =="
  kubectl -n "${NAMESPACE}" delete pod -l app=postgres --wait=true --timeout=120s
  kubectl -n "${NAMESPACE}" rollout status deployment/postgres --timeout=180s
  kubectl -n "${NAMESPACE}" delete secret broker-signing-key --ignore-not-found
  RESTART_ALL=1
fi

# Node image ID per :e2e tag.
declare -A NODE_ID=()
while IFS= read -r tag; do
  case "${tag}" in *:e2e) NODE_ID[${tag}]="$(node_docker image inspect -f '{{.Id}}' "${tag}" 2>/dev/null || echo absent)" ;; esac
done < <("${SCRIPT_DIR}/build-images.sh" --list-images)

# True when some live pod of the Deployment does not run the node's current image of each of its :e2e containers (a pod
# with no container status yet counts as stale). Read from the pods, so it holds whatever an earlier run did or did not do.
image_stale() {
  local sel="${1%,}" containers="$2" pods line c img id want
  pods="$(kubectl -n "${NAMESPACE}" get pods -l "${sel}" -o go-template='{{range .items}}{{if not .metadata.deletionTimestamp}}pod{{range .status.containerStatuses}} {{.name}}={{.imageID}}{{end}}{{"\n"}}{{end}}{{end}}')"
  while IFS= read -r line; do
    [ -n "${line}" ] || continue
    for c in ${containers}; do
      img="${c#*=}"
      case "${img}" in *:e2e) ;; *) continue ;; esac
      want="${NODE_ID[${img}]:-absent}"
      id="$(tr ' ' '\n' <<<"${line}" | sed -n "s#^${c%%=*}=##p")"
      # cri-dockerd reports a locally loaded image as docker://sha256:<id>
      [ -n "${id}" ] && [ "${want}" != absent ] && [[ "${id}" == *"${want#sha256:}"* ]] || return 0
    done
  done <<<"${pods}"
  return 1
}

post_versions="$(config_versions)"
to_roll=()
declare -A NEW_STATE=()
while IFS='|' read -r name refs containers sel; do
  [ -n "${name}" ] || continue
  why=""
  now="$(versions_of "${refs}" "${post_versions}")"
  NEW_STATE[${name}]="${now}"
  if [ "$(filter_versions "${STATE[${name}]:-}" "${owned}")" != "$(filter_versions "${now}" "${owned}")" ]; then why="config"; fi
  if [[ " ${containers}" == *":e2e "* ]]; then
    [ "${RESTART_ALL}" = 0 ] || why="${why:+${why},}restart-all"
    if image_stale "${sel}" "${containers}"; then why="${why:+${why},}image"; fi
  fi
  [ -n "${why}" ] || continue
  case "${name}" in
    postgres)
      echo "WARNING: postgres would roll (${why}), but that wipes its emptyDir data: not rolled; use --reset-db or e2e/cluster-up.sh" >&2
      continue ;;
    conduit)
      echo "WARNING: rolling conduit (${why}): its homeserver state (users, rooms; an emptyDir) starts empty. The matrix tests register per-run users, so that is harmless between runs." >&2 ;;
  esac
  echo "== ${name}: ${why} changed =="
  to_roll+=("${name}")
done < <(deployment_table)
if [ "${ACME_HEALED}" = 1 ] && [[ " ${to_roll[*]} " != *" broker "* ]]; then
  echo "== broker: dynamic-ca changed (acme.test CA regenerated) =="
  to_roll+=(broker)
fi

if [ "${#to_roll[@]}" -eq 0 ]; then
  echo "== every Deployment runs the current images and config; nothing to roll =="
else
  echo "== rolling: ${to_roll[*]} =="
  kubectl -n "${NAMESPACE}" rollout restart "${to_roll[@]/#/deployment/}"
  # The restart is what applies the change, so it is recorded now (a pod pending on the signing key starts with it later).
  for d in "${to_roll[@]}"; do STATE[${d}]="${NEW_STATE[${d}]}"; done
  write_state
  seeded=1
  kubectl -n "${NAMESPACE}" get secret broker-signing-key -o name >/dev/null 2>&1 || seeded=0
  for d in "${to_roll[@]}"; do
    if [ "${seeded}" = 0 ] && [[ " ${KEY_DEPENDENT} " == *" ${d} "* ]]; then
      echo "== not waiting for ${d}: broker-signing-key is not seeded (the gate seeds it) =="
      continue
    fi
    # A Secret the tests create (e.g. channel-device-credentials) is absent on a cluster no gate has run on yet: its pods
    # cannot mount it, so waiting would only time out. The first test that needs the Deployment creates the Secret.
    missing=""
    for item in ${NEW_STATE[${d}]//,/ }; do
      case "${item}" in secret/*=absent) missing+="${item%=absent} " ;; esac
    done
    if [ -n "${missing}" ]; then
      echo "== not waiting for ${d}: it references a Secret that does not exist yet (${missing% }) =="
      continue
    fi
    # Three coordinator replicas roll one at a time; the refresh runs on an idle cluster, so each drain ends at once.
    rollout_timeout=300
    if [ "${d}" = coordinator ] && [ "${HARNESS_COORDINATOR_REPLICAS}" = 3 ]; then rollout_timeout=900; fi
    kubectl -n "${NAMESPACE}" rollout status "deployment/${d}" --timeout="${rollout_timeout}s"
  done
fi

# The Cilium flow reader (part of the applied layer unless KUBECLAW_E2E_HUBBLE=0). It is a DaemonSet in its own namespace, so the
# Deployment roll above does not see it: a rebuilt kubeclaw-flow-reader:e2e keeps its tag, so restart its pods when they run an
# older image than the node's.
if [ "${HARNESS_HUBBLE}" = 1 ] && [ -n "$(kubectl -n kubeclaw-flow-reader get ds kubeclaw-flow-reader --ignore-not-found -o name)" ]; then
  reader_want="${NODE_ID[kubeclaw-flow-reader:e2e]:-absent}"
  reader_stale=0
  reader_ids="$(kubectl -n kubeclaw-flow-reader get pods -l app=kubeclaw-flow-reader -o go-template='{{range .items}}{{if not .metadata.deletionTimestamp}}{{range .status.containerStatuses}}{{.imageID}}{{"\n"}}{{end}}{{end}}{{end}}')"
  while IFS= read -r reader_id; do
    [ -n "${reader_id}" ] || continue
    [ "${reader_want}" != absent ] && [[ "${reader_id}" == *"${reader_want#sha256:}"* ]] || reader_stale=1
  done <<<"${reader_ids}"
  if [ "${reader_stale}" = 1 ]; then
    echo "== kubeclaw-flow-reader: image changed =="
    kubectl -n kubeclaw-flow-reader rollout restart ds/kubeclaw-flow-reader
  fi
fi
harness_flow_reader_up || exit 1

# The export bucket (harness-lib.sh harness_garage_up): after the rolls, since a rolled kubeclaw-garage pod starts with no bucket and no
# key. A key it had to create (not import) changes the Secret under a coordinator that read the old one: roll the coordinator then.
harness_garage_up || exit 1
if [ "${HARNESS_GARAGE_KEY_CHANGED}" = 1 ] && [ -n "$(kubectl -n "${NAMESPACE}" get deployment coordinator --ignore-not-found -o name)" ]; then
  echo "== coordinator: the export bucket key changed =="
  kubectl -n "${NAMESPACE}" rollout restart deployment/coordinator
  if kubectl -n "${NAMESPACE}" get secret broker-signing-key -o name >/dev/null 2>&1; then
    rollout_timeout=300
    if [ "${HARNESS_COORDINATOR_REPLICAS}" = 3 ]; then rollout_timeout=900; fi
    kubectl -n "${NAMESPACE}" rollout status deployment/coordinator --timeout="${rollout_timeout}s"
  else
    echo "== not waiting for coordinator: broker-signing-key is not seeded (the gate seeds it) =="
  fi
fi

echo "== secret backends: re-running Vault's post configuration (idempotent; dev-mode Vault is in-memory) =="
bash "${SCRIPT_DIR}/secret-backends-up.sh" post

echo "== refreshed ${PROFILE} in $((SECONDS - T0)) s =="
