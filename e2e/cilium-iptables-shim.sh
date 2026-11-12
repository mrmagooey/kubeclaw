#!/bin/bash
# e2e/cilium-iptables-shim.sh -- installed by e2e/cilium-kernel-compat.sh as `iptables` and `ip6tables` ahead of the real
# binaries on the cilium-agent's PATH, and ONLY on a node whose kernel cannot load the CT target (see that script).
#
# Why: Cilium's iptables manager installs its rules in one ordered pass and aborts on the first error. Its tunnel and static
# proxy rules use `-j CT --notrack`, which needs xt_CT; on a kernel built without CONFIG_NETFILTER_XT_TARGET_CT that rule fails
# and the pass never reaches the "host->any mark as from host" MARK rule. bpf_host then sees host-originated packets
# (kubelet probes) without MARK_MAGIC_HOST, labels them WORLD (bpf/lib/identity.h inherit_identity_from_host), and every pod
# with an ingress NetworkPolicy drops its own probes.
#
#   -j CT / -j NOTRACK  conntrack-skip optimisations only: report success without installing them.
#   -m socket           report it unavailable (exit 2) so Cilium takes its own no-xt_socket path (it probes with
#                       `iptables -t mangle -L -m socket -n`, which a kernel without xt_socket otherwise passes).
# Every other invocation goes to the real binary unchanged.
prev=""
for a in "$@"; do
  if [ "$prev" = "-j" ] && { [ "$a" = "CT" ] || [ "$a" = "NOTRACK" ]; }; then exit 0; fi
  if [ "$prev" = "-m" ] && [ "$a" = "socket" ]; then
    echo "kubeclaw iptables shim: match socket is not available on this kernel" >&2
    exit 2
  fi
  prev="$a"
done
exec "/usr/sbin/${0##*/}" "$@"
