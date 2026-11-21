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
# Per-uid; must equal support::run_dir_for() in e2e/tests/support/mod.rs (same derivation, empty variables count as unset).
RUN_DIR="${KUBECLAW_E2E_RUN_DIR:-${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/kubeclaw-e2e-$(id -u)-${PROFILE}}"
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

# The `minikube start` flags of a fresh profile (cluster-up.sh) and of restarting a stopped one (ownership check below).
# --container-runtime=docker: cluster-up.sh pushes to the registry addon through `minikube docker-env`, which needs dockerd on
# the node; newer minikube (v1.39) defaults to containerd, where that push fails.
# --keep-context: `minikube start` otherwise switches the shared kubeconfig's current-context to this profile, silently
# redirecting every unpinned kubectl the user runs afterwards (e.g. at their live install). The harness pins --context on
# every call, so it never needs the switch. `minikube delete` only clears current-context when it named the deleted profile.
HARNESS_MINIKUBE_START_ARGS=(--driver=docker --container-runtime=docker --cni=cilium --keep-context --subnet=192.168.58.0/24 --memory=8192 --cpus=4)

# Non-system namespaces in a `kubectl get namespaces -o name` listing that are not part of the harness, one per line.
harness_foreign_namespaces() {
  local ns
  while IFS= read -r ns; do
    ns="${ns#namespace/}"
    case "${ns}" in
      "" | default | kube-* | cilium-secrets) ;;
      kubeclaw-e2e | kubeclaw-secrets | kubeclaw-secrets-external | "${NAMESPACE}") ;;
      *) echo "${ns}" ;;
    esac
  done <<<"$1"
}

harness_refuse_profile() {
  echo "REFUSING to delete minikube profile '${PROFILE}': $1" >&2
  echo "  If it really is disposable, re-run with KUBECLAW_E2E_FORCE_RECREATE=1." >&2
  return 1
}

# Refuses (non-zero) unless it can positively establish that the profile is absent or holds only harness namespaces.
# A failed probe is never read as "absent" and a failed listing is never read as "empty".
harness_check_profile_ownership() {
  [ "${KUBECLAW_E2E_FORCE_RECREATE:-}" = 1 ] && return 0
  local profiles status listing foreign
  if ! profiles="$(minikube profile list -o json 2>&1)"; then
    harness_refuse_profile "'minikube profile list' failed, so it cannot be told whether the profile exists (${profiles})."
    return 1
  fi
  grep -Eq "\"Name\": *\"${PROFILE}\"" <<<"${profiles}" || return 0 # positively absent

  if ! listing="$(kubectl get namespaces -o name 2>&1)"; then
    status="$(minikube status -p "${PROFILE}" --format='{{.Host}}' 2>/dev/null || true)"
    if [[ "${status}" == *Stopped* ]]; then
      if dry_run; then
        harness_refuse_profile "it is stopped, so its namespaces cannot be checked (a dry run does not start it)."
        return 1
      fi
      echo "== profile ${PROFILE} is stopped: starting it (non-destructive) to check what it holds ==" >&2
      if ! minikube start -p "${PROFILE}" "${HARNESS_MINIKUBE_START_ARGS[@]}" >&2; then
        harness_refuse_profile "it is stopped and 'minikube start' failed."
        return 1
      fi
      listing="$(kubectl get namespaces -o name 2>&1)" || {
        harness_refuse_profile "its namespaces cannot be listed after starting it (${listing})."
        return 1
      }
    else
      harness_refuse_profile "its namespaces cannot be listed (${listing})."
      return 1
    fi
  fi
  foreign="$(harness_foreign_namespaces "${listing}")"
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
  harness_check_run_dir || exit 1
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

# The PID directory must be ours alone: not a symlink, owned by this uid.
harness_check_run_dir() {
  [ -e "${RUN_DIR}" ] || [ -L "${RUN_DIR}" ] || return 0
  if [ -L "${RUN_DIR}" ] || [ ! -d "${RUN_DIR}" ] || [ "$(stat -c %u "${RUN_DIR}")" != "$(id -u)" ] || [ -L "${PID_FILE}" ]; then
    echo "REFUSING to use ${RUN_DIR}: it is a symlink or not a directory owned by uid $(id -u) (port-forward PID file)." >&2
    return 1
  fi
}

# Stops exactly the port-forwards the harness recorded in PID_FILE: a PID is killed only while it is alive, owned by this
# uid, and its command line is still `kubectl --context <PROFILE> ... port-forward ...` (guards against PID reuse).
harness_stop_port_forwards() {
  harness_check_run_dir || exit 1
  [ -f "${PID_FILE}" ] || return 0
  local pid cmdline
  while IFS= read -r pid; do
    case "${pid}" in "" | *[!0-9]*) continue ;; esac
    [ -r "/proc/${pid}/cmdline" ] || continue # gone
    [ "$(stat -c %u "/proc/${pid}" 2>/dev/null)" = "$(id -u)" ] || continue
    cmdline="$(tr '\0' ' ' <"/proc/${pid}/cmdline" 2>/dev/null)" || continue
    case "${cmdline}" in
      *"--context ${PROFILE} "*port-forward* | *port-forward*"--context ${PROFILE} "*)
        do_destructive "kill ${pid} (recorded port-forward)" kill "${pid}" 2>/dev/null || true ;;
    esac
  done <"${PID_FILE}"
  dry_run || rm -f "${PID_FILE}"
}

harness_delete_profile() {
  do_destructive "minikube delete -p ${PROFILE}" minikube delete -p "${PROFILE}"
}

# The profile node's own dockerd (not the host's): captured first so a failing docker-env is an error, and applied in a
# subshell so the caller's DOCKER_HOST is never left pointing at the node.
node_docker() {
  local env_out
  env_out="$(minikube -p "${PROFILE}" docker-env)" || { echo "minikube -p ${PROFILE} docker-env failed" >&2; return 1; }
  ( eval "${env_out}"; [ -n "${DOCKER_HOST:-}" ] || { echo "docker-env did not set DOCKER_HOST" >&2; exit 1; }; docker "$@" )
}

# ---------- background steps (cluster-up.sh, cluster-refresh.sh, shards-up.sh) ----------
# `set -e` does not reach a background job, so every one is started with harness_bg and MUST be collected with harness_wait,
# which waits on that PID, replays its log (prefixed with its name) and exits the script when it failed. harness_kill_bg (an
# EXIT trap) stops any still running when the script dies early, so a failed bring-up never leaves a pull or build behind.
declare -gA HARNESS_BG_PID=() HARNESS_BG_T0=()
HARNESS_BG_DIR="${RUN_DIR}/bringup"

harness_bg() {
  local name="$1"
  shift
  mkdir -p "${HARNESS_BG_DIR}"
  "$@" >"${HARNESS_BG_DIR}/${name}.log" 2>&1 &
  HARNESS_BG_PID[${name}]=$!
  HARNESS_BG_T0[${name}]=${SECONDS}
  echo "== background: ${name} started (pid $!, log ${HARNESS_BG_DIR}/${name}.log) =="
}

harness_wait() {
  local name="$1" pid rc=0
  pid="${HARNESS_BG_PID[${name}]:-}"
  [ -n "${pid}" ] || { echo "harness_wait: no background step named ${name}" >&2; exit 1; }
  wait "${pid}" || rc=$?
  unset "HARNESS_BG_PID[${name}]"
  sed "s/^/[${name}] /" "${HARNESS_BG_DIR}/${name}.log" || true
  if [ "${rc}" -ne 0 ]; then
    echo "FATAL: background step ${name} failed (exit ${rc}); its log is above and in ${HARNESS_BG_DIR}/${name}.log" >&2
    exit 1
  fi
  echo "== background: ${name} done ($((SECONDS - HARNESS_BG_T0[${name}])) s) =="
}

# A background step's PID and all its descendants, found by parent PID (no pattern matching, no pkill).
harness_pid_tree() {
  local child
  echo "$1"
  for child in $(ps -o pid= --ppid "$1" 2>/dev/null); do harness_pid_tree "${child}"; done
}

# The whole tree is listed BEFORE anything is signalled: a killed parent's children are re-parented and could not be found.
harness_kill_tree() {
  local pids
  pids="$(harness_pid_tree "$1")"
  # shellcheck disable=SC2086
  kill ${pids} 2>/dev/null || true
}

harness_kill_bg() {
  local name
  for name in "${!HARNESS_BG_PID[@]}"; do
    echo "== background: stopping ${name} (the script is exiting before it was collected) ==" >&2
    harness_kill_tree "${HARNESS_BG_PID[${name}]}"
  done
}

# ---------- overlay ----------
# The e2e overlay and the secret-namespaces kustomization, applied by cluster-up.sh and re-applied by cluster-refresh.sh.
# The apply output is printed and also left in HARNESS_APPLY_OUT so a caller can see what changed.
HARNESS_APPLY_OUT=""
harness_apply_overlay() {
  local dir="${BASH_SOURCE[0]%/*}" out
  echo "== applying the e2e overlay (deploy/base + fixtures) =="
  out="$(kubectl apply -k "${dir}/manifests")"
  echo "== applying the secret namespaces + broker RBAC (secret backends) =="
  out+=$'\n'"$(kubectl apply -k "${dir}/secret-namespaces")"
  printf '%s\n' "${out}"
  HARNESS_APPLY_OUT="${out}"
}
