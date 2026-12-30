#!/usr/bin/env bash
# e2e/cilium-kernel-compat.sh -- run by cluster-up.sh once Cilium is up. It probes the minikube node's kernel (with the docker
# driver, the HOST kernel) twice. The CT probe changes nothing unless the kernel cannot load the iptables CT target, i.e. was
# built without CONFIG_NETFILTER_XT_TARGET_CT.
#
# On such a kernel Cilium's iptables pass aborts at its first `-j CT --notrack` rule, before the rule that marks host traffic,
# so kubelet probes reach pods as identity WORLD and every pod with an ingress NetworkPolicy (dex, conduit, the capability
# Deployments) fails its probes forever. Seen with minikube v1.39 (Cilium 1.20.1) on a 6.12 kernel without xt_CT/xt_socket/
# xt_TPROXY/ip_set. The fix, applied only when the probe below fails:
#   * e2e/cilium-iptables-shim.sh, mounted from a ConfigMap and put first on the cilium-agent's PATH: it skips the CT/NOTRACK
#     rules (conntrack optimisations only) and reports `-m socket` unavailable, so the rest of Cilium's rules install;
#   * enable-l7-proxy=false: the L7/DNS proxy needs TPROXY, which such a kernel lacks too. The harness uses only standard
#     NetworkPolicy, never CiliumNetworkPolicy L7 or toFQDNs rules, so nothing the e2e suite exercises depends on it.
#
# It also probes for the iptables `statistic` match (CONFIG_NETFILTER_XT_MATCH_STATISTIC, module xt_statistic). kube-proxy's
# iptables mode uses it to spread a Service's connections over two or more ready endpoints; without it every sync that writes
# such a Service fails ("Extension statistic revision 0 not supported" in the kube-proxy log), so Service changes can stay
# unapplied until a later sync works, which shows up as random connection failures. kube-proxy's nftables mode needs
# CONFIG_NFT_NUMGEN for the same job, so switching modes does not help on such a kernel. The single-replica profiles run one
# pod behind each Service, so there the probe only warns. The multi-replica profiles
# (KUBECLAW_E2E_COORDINATOR_REPLICAS=2 or 3) keep several coordinator endpoints ready and are refused (exit 1) unless
#   KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1   run them anyway (expect flaky Service routing).
#
# Usage: cilium-kernel-compat.sh                     both probes; the shim when the CT target is missing.
#        cilium-kernel-compat.sh --check-statistic   the statistic probe and the replica refusal only (cluster-refresh.sh and the
#                                                    e2e support code run it before switching a profile to several replicas).
# Idempotent. Every kubectl call is pinned to the harness context (harness-lib.sh).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh"

CHECK_STATISTIC_ONLY=0
case "${1:-}" in
  "") ;;
  --check-statistic) CHECK_STATISTIC_ONLY=1 ;;
  *) echo "usage: cilium-kernel-compat.sh [--check-statistic]" >&2; exit 2 ;;
esac

SHIM_CM="kubeclaw-iptables-shim"
SHIM_DIR="/opt/kubeclaw-iptables-shim"

# 0 when the node kernel accepts `-j CT --notrack`; the probe chain lives in the node's own network namespace.
node_has_ct_target() {
  minikube -p "${PROFILE}" ssh -- 'sudo sh -c "
    iptables -w -t raw -N KUBECLAW_CT_PROBE 2>/dev/null
    iptables -w -t raw -A KUBECLAW_CT_PROBE -p udp --dport 9 -j CT --notrack >/dev/null 2>&1; rc=\$?
    iptables -w -t raw -F KUBECLAW_CT_PROBE; iptables -w -t raw -X KUBECLAW_CT_PROBE
    exit \$rc"' >/dev/null 2>&1
}

# 0 when the node kernel accepts `-m statistic`, the match kube-proxy's iptables mode balances Service endpoints with.
node_has_statistic_match() {
  minikube -p "${PROFILE}" ssh -- 'sudo sh -c "
    iptables -w -t nat -N KUBECLAW_STATISTIC_PROBE 2>/dev/null
    iptables -w -t nat -A KUBECLAW_STATISTIC_PROBE -m statistic --mode random --probability 0.5 -j RETURN >/dev/null 2>&1; rc=\$?
    iptables -w -t nat -F KUBECLAW_STATISTIC_PROBE; iptables -w -t nat -X KUBECLAW_STATISTIC_PROBE
    exit \$rc"' >/dev/null 2>&1
}

check_statistic_match() {
  if node_has_statistic_match; then
    echo "== cilium kernel compat: the node kernel has the iptables statistic match =="
    return 0
  fi
  cat >&2 <<EOF
WARNING: the node kernel has no iptables statistic match (CONFIG_NETFILTER_XT_MATCH_STATISTIC, module xt_statistic).
  kube-proxy's iptables mode needs it to load-balance a Service with two or more ready endpoints: each such sync fails
  ("Extension statistic revision 0 not supported" in the kube-proxy log) and Service changes may stay unapplied, which
  looks like random connection failures. kube-proxy's nftables mode needs CONFIG_NFT_NUMGEN instead. A single-replica
  profile works; several coordinator replicas do not route reliably on this kernel.
EOF
  if [ "${HARNESS_COORDINATOR_REPLICAS}" != 1 ]; then
    if [ "${KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC:-0}" = 1 ]; then
      echo "WARNING: KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1: continuing with ${HARNESS_COORDINATOR_REPLICAS} coordinator replicas." >&2
    else
      echo "REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS=${HARNESS_COORDINATOR_REPLICAS} needs the statistic match. Use a kernel" >&2
      echo "  with CONFIG_NETFILTER_XT_MATCH_STATISTIC, run the single-replica profile, or set" >&2
      echo "  KUBECLAW_E2E_ALLOW_NO_XT_STATISTIC=1." >&2
      return 1
    fi
  fi
}

check_statistic_match
[ "${CHECK_STATISTIC_ONLY}" = 0 ] || exit 0

if node_has_ct_target; then
  echo "== cilium kernel compat: the node kernel has the iptables CT target; nothing to do =="
  exit 0
fi

echo "== cilium kernel compat: the node kernel lacks the iptables CT target (xt_CT); installing the iptables shim =="
kubectl -n kube-system create configmap "${SHIM_CM}" \
  --from-file=iptables="${SCRIPT_DIR}/cilium-iptables-shim.sh" \
  --from-file=ip6tables="${SCRIPT_DIR}/cilium-iptables-shim.sh" \
  --dry-run=client -o yaml | kubectl -n kube-system apply -f -

kubectl -n kube-system patch configmap cilium-config --type merge -p '{"data":{"enable-l7-proxy":"false"}}'

if kubectl -n kube-system get daemonset cilium -o jsonpath='{.spec.template.spec.volumes[*].name}' | tr ' ' '\n' | grep -qx "${SHIM_CM}"; then
  echo "== cilium kernel compat: the cilium DaemonSet already mounts the shim =="
else
  agent_idx="$(kubectl -n kube-system get daemonset cilium -o jsonpath='{range .spec.template.spec.containers[*]}{.name}{"\n"}{end}' \
    | grep -nx cilium-agent | cut -d: -f1)"
  if [ -z "${agent_idx}" ]; then
    echo "cilium kernel compat: no cilium-agent container in daemonset/cilium" >&2
    exit 1
  fi
  agent_idx=$((agent_idx - 1))
  agent_path="${SHIM_DIR}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
  # `env/-` needs an existing env list; minikube's Cilium manifest always sets one on cilium-agent.
  kubectl -n kube-system patch daemonset cilium --type json -p "[
    {\"op\":\"add\",\"path\":\"/spec/template/spec/volumes/-\",
     \"value\":{\"name\":\"${SHIM_CM}\",\"configMap\":{\"name\":\"${SHIM_CM}\",\"defaultMode\":493}}},
    {\"op\":\"add\",\"path\":\"/spec/template/spec/containers/${agent_idx}/volumeMounts/-\",
     \"value\":{\"name\":\"${SHIM_CM}\",\"mountPath\":\"${SHIM_DIR}\",\"readOnly\":true}},
    {\"op\":\"add\",\"path\":\"/spec/template/spec/containers/${agent_idx}/env/-\",
     \"value\":{\"name\":\"PATH\",\"value\":\"${agent_path}\"}}]"
fi

# A restart either way: the cilium-config change only takes effect on agent start.
kubectl -n kube-system rollout restart daemonset/cilium
kubectl -n kube-system rollout status daemonset/cilium --timeout=600s
echo "== cilium kernel compat: Cilium restarted with the iptables shim and enable-l7-proxy=false =="
