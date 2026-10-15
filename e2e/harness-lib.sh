#!/usr/bin/env bash
# e2e/harness-lib.sh -- sourced by cluster-up.sh, cluster-down.sh and secret-backends-up.sh (forgejo #56).
#
# Everything destructive the harness does goes through this file so that one place decides what the harness owns:
#   * profile/namespace names come from KUBECLAW_E2E_PROFILE / KUBECLAW_E2E_NAMESPACE (defaults kubeclaw-v2 / kubeclaw-e2e);
#   * `minikube delete` of an existing profile is refused when it holds a namespace outside the harness set
#     (override: KUBECLAW_E2E_FORCE_RECREATE=1);
#   * the fixed-name host containers are removed only when they carry the label kubeclaw.e2e=1
#     (override for containers made before the label existed: KUBECLAW_E2E_ADOPT=1);
#   * port-forwards are stopped by PID file (e2e/tests/support/mod.rs records each one it starts), never by pattern;
#   * KUBECLAW_E2E_DRY_RUN=1 prints each destructive action instead of running it.

PROFILE="${KUBECLAW_E2E_PROFILE:-kubeclaw-v2}"
NAMESPACE="${KUBECLAW_E2E_NAMESPACE:-kubeclaw-e2e}"
# Must equal std::env::temp_dir().join("kubeclaw-e2e-<profile>") in e2e/tests/support/mod.rs unless KUBECLAW_E2E_RUN_DIR is set.
RUN_DIR="${KUBECLAW_E2E_RUN_DIR:-${TMPDIR:-/tmp}/kubeclaw-e2e-${PROFILE}}"
PID_FILE="${RUN_DIR}/port-forward.pids"
HARNESS_LABEL="kubeclaw.e2e"
HARNESS_CONTAINERS=(range-target-ext tcp-echo-ext ergo-ext acme-https-ext)

# Pin every kubectl to this profile's context: neither a changed shared current-context nor this script may redirect it
# (docs/specs/2026-10-07-v2-workload-identity.md §18). The harness never runs `kubectl config use-context`.
kubectl() { command kubectl --context "${PROFILE}" "$@"; }

# The host docker daemon, even when the caller eval'd `minikube docker-env` (cluster-up.sh exports its DOCKER_HOST to children).
host_docker() { ( unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH MINIKUBE_ACTIVE_DOCKERD; docker "$@" ); }

dry_run() { [ "${KUBECLAW_E2E_DRY_RUN:-}" = 1 ]; }

# do_destructive DESCRIPTION CMD...: runs CMD, or only prints the description in dry-run mode.
do_destructive() {
  local desc="$1"
  shift
  if dry_run; then echo "DRY-RUN would: ${desc}"; else "$@"; fi
}

harness_profile_exists() {
  local listing
  listing="$(minikube profile list -o json 2>/dev/null)" || return 1
  grep -Eq "\"Name\": *\"${PROFILE}\"" <<<"${listing}"
}

# Non-system namespaces of the profile that are not part of the harness. Prints one per line.
harness_foreign_namespaces() {
  local ns
  kubectl get namespaces -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' | while IFS= read -r ns; do
    case "${ns}" in
      "" | default | kube-* | cilium-secrets) ;;
      kubeclaw-e2e | kubeclaw-secrets | kubeclaw-secrets-external | "${NAMESPACE}") ;;
      *) echo "${ns}" ;;
    esac
  done
}

harness_check_profile_ownership() {
  harness_profile_exists || return 0
  [ "${KUBECLAW_E2E_FORCE_RECREATE:-}" = 1 ] && return 0
  local listing foreign
  if ! listing="$(kubectl get namespaces -o name 2>&1)"; then
    echo "REFUSING to delete minikube profile '${PROFILE}': its namespaces cannot be listed (${listing})." >&2
    echo "  If it really is disposable, re-run with KUBECLAW_E2E_FORCE_RECREATE=1." >&2
    return 1
  fi
  foreign="$(harness_foreign_namespaces)"
  if [ -n "${foreign}" ]; then
    echo "REFUSING to delete minikube profile '${PROFILE}': it holds namespaces that are not part of the e2e harness:" >&2
    echo "${foreign}" | sed 's/^/    /' >&2
    echo "  Another install lives in this profile. Use a different profile (KUBECLAW_E2E_PROFILE=...), or if it is disposable," >&2
    echo "  re-run with KUBECLAW_E2E_FORCE_RECREATE=1." >&2
    return 1
  fi
}

# Host docker containers this harness may remove: those labelled kubeclaw.e2e=1, or any with KUBECLAW_E2E_ADOPT=1.
harness_container_removable() {
  local name="$1" label
  label="$(host_docker inspect -f "{{index .Config.Labels \"${HARNESS_LABEL}\"}}" "${name}" 2>/dev/null)" || return 0 # absent: nothing to remove
  [ "${label}" = 1 ] && return 0
  [ "${KUBECLAW_E2E_ADOPT:-}" = 1 ] && return 0
  return 1
}

harness_check_containers() {
  local name bad=0
  for name in "${HARNESS_CONTAINERS[@]}"; do
    if ! harness_container_removable "${name}"; then
      echo "REFUSING to remove docker container '${name}': it does not carry the label ${HARNESS_LABEL}=1, so this harness did not create it." >&2
      bad=1
    fi
  done
  if [ "${bad}" = 1 ]; then
    echo "  Containers made by an older harness have no label. If they are yours to remove (the first run on a host that predates" >&2
    echo "  the label), re-run once with KUBECLAW_E2E_ADOPT=1; later runs label them and need no flag." >&2
    return 1
  fi
}

# All safety checks, run BEFORE anything is changed. Exits the calling script when one fails.
harness_preflight() {
  harness_check_profile_ownership || exit 1
  harness_check_containers || exit 1
}

harness_docker_rm() { host_docker rm -f "$1" >/dev/null 2>&1; }

# Removes one harness container (re-checks removability, so a direct caller is guarded too).
harness_rm_container() {
  local name="$1"
  if ! harness_container_removable "${name}"; then
    echo "REFUSING to remove docker container '${name}' (no ${HARNESS_LABEL}=1 label; see KUBECLAW_E2E_ADOPT=1)" >&2
    exit 1
  fi
  do_destructive "docker rm -f ${name}" harness_docker_rm "${name}" || true
}

# Stops exactly the port-forwards the harness recorded in PID_FILE (and only while the PID still names a port-forward).
harness_stop_port_forwards() {
  [ -f "${PID_FILE}" ] || return 0
  local pid
  while IFS= read -r pid; do
    case "${pid}" in "" | *[!0-9]*) continue ;; esac
    if tr '\0' ' ' <"/proc/${pid}/cmdline" 2>/dev/null | grep -q 'port-forward'; then
      do_destructive "kill ${pid} (recorded port-forward)" kill "${pid}" 2>/dev/null || true
    fi
  done <"${PID_FILE}"
  dry_run || rm -f "${PID_FILE}"
}

harness_delete_profile() {
  do_destructive "minikube delete -p ${PROFILE}" minikube delete -p "${PROFILE}"
}
