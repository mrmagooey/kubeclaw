#!/usr/bin/env bash
# e2e/cilium-kernel-compat.sh -- run by cluster-up.sh once Cilium is up. A no-op unless the minikube node's kernel (with the
# docker driver, the HOST kernel) cannot load the iptables CT target, i.e. was built without CONFIG_NETFILTER_XT_TARGET_CT.
#
# On such a kernel Cilium's iptables pass aborts at its first `-j CT --notrack` rule, before the rule that marks host traffic,
# so kubelet probes reach pods as identity WORLD and every pod with an ingress NetworkPolicy (dex, conduit, the capability
# Deployments) fails its probes forever. Seen with minikube v1.39 (Cilium 1.20.1) on a 6.12 kernel without xt_CT/xt_socket/
# xt_TPROXY/ip_set. The fix, applied only when the probe below fails:
#   * e2e/cilium-iptables-shim.sh, mounted from a ConfigMap and put first on the cilium-agent's PATH: it skips the CT/NOTRACK
#     rules (conntrack optimisations only) and reports `-m socket` unavailable, so the rest of Cilium's rules install;
#   * enable-l7-proxy=false: the L7/DNS proxy needs TPROXY, which such a kernel lacks too. The harness uses only standard
#     NetworkPolicy, never CiliumNetworkPolicy L7 or toFQDNs rules, so nothing the e2e suite exercises depends on it.
# Idempotent. Every kubectl call is pinned to the harness context (harness-lib.sh).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh"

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
