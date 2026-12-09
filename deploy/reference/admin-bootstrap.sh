#!/usr/bin/env bash
# Cluster-admin half of a least-privilege install (deploy/reference/deployer/). Applies, from the RENDERED
# overlay, every object the deployer is not allowed to write: Namespaces and all RBAC (Role, RoleBinding, ClusterRole,
# ClusterRoleBinding). Then labels each Namespace for Pod Security. Run it as a cluster admin
#   * before the deployer's first `kubectl apply -k`, and
#   * again before every upgrade that changes a Namespace or RBAC object (the deployer's apply is refused until you do).
#
#   deploy/reference/admin-bootstrap.sh [OVERLAY_DIR] [PSA_LEVEL]     # defaults: deploy/overlays/production baseline
#   deploy/reference/admin-bootstrap.sh --secret-namespaces [DIR]     # apply deploy/secret-namespaces (or your copy DIR)
#
# A second install in the cluster runs this with its own overlay copy as OVERLAY_DIR and its own copy of
# deploy/secret-namespaces; the deployer's RBAC is deploy/reference/deployer (edit its install-namespace.yaml per tenant).
#
# It must be `kubectl apply` of the same render the deployer applies: the deployer's own apply then finds the
# last-applied annotation unchanged and sends nothing for these objects. An object made with `kubectl create`, or from a
# different render, has a different annotation; the deployer's apply then tries to patch it and is refused.
#
# Pod Security labels are set with `kubectl label`, outside the last-applied annotation, so the deployer's apply leaves
# them alone. An overlay whose Namespace already declares `pod-security.kubernetes.io/*` labels is refused: those labels
# would then be owned by two writers. The script fails if the render has no Namespace, so it never exits 0 with Pod
# Security unset.
#
# Every kind in the render must be known to the cluster (kubectl parses the whole render before filtering): on a cluster
# without Cilium, remove the CiliumNetworkPolicy objects from your overlay first. Needs kubectl and python3 (stdlib only).
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
if [ "${1:-}" = --secret-namespaces ]; then
  # Namespaces + the broker's Roles only; the deployer needs nothing in these namespaces.
  exec kubectl apply -k "$(cd "${2:-$root/deploy/secret-namespaces}" && pwd)"   # DIR relative to the caller's directory
fi
overlay="$(cd "${1:-$root/deploy/overlays/production}" && pwd)"   # relative to the caller's directory
psa=${2:-baseline}

filtered=$(mktemp); trap 'rm -f "$filtered"' EXIT
# Writes the filtered List to $filtered and prints the Namespace names; exits non-zero on a refused overlay.
namespaces=$(kubectl kustomize "$overlay" | kubectl create --dry-run=client -o json -f - | python3 -c '
import json, sys
keep = {"Namespace", "Role", "RoleBinding", "ClusterRole", "ClusterRoleBinding"}
text, dec, pos, items = sys.stdin.read(), json.JSONDecoder(), 0, []
while True:  # a stream of objects (or one List)
    while pos < len(text) and text[pos].isspace():
        pos += 1
    if pos == len(text):
        break
    doc, pos = dec.raw_decode(text, pos)
    items += doc["items"] if doc.get("kind") == "List" else [doc]
items = [i for i in items if i["kind"] in keep]
ns = [i for i in items if i["kind"] == "Namespace"]
for n in ns:
    if n["metadata"]["name"] == "kubeclaw-flow-reader":
        sys.exit("admin-bootstrap: the render includes deploy/components/hubble-egress (Namespace kubeclaw-flow-reader), which "
                 "the least-privilege install refuses: it is a privileged namespace with a root hostPath pod. A cluster admin "
                 "applies that component with a plain `kubectl apply -k` of an overlay without this deployer split")
if not ns:
    sys.exit("admin-bootstrap: the render has no Namespace object; Pod Security would not be set")
for n in ns:
    own = [k for k in n["metadata"].get("labels", {}) if k.startswith("pod-security.kubernetes.io/")]
    if own:
        sys.exit("admin-bootstrap: Namespace %s declares %s in the overlay; remove them (this script sets them)"
                 % (n["metadata"]["name"], ", ".join(own)))
json.dump({"apiVersion": "v1", "kind": "List", "items": items}, open(sys.argv[1], "w"))
print("\n".join(n["metadata"]["name"] for n in ns))
' "$filtered")

kubectl apply -f "$filtered"
for n in $namespaces; do
  kubectl label namespace "$n" --overwrite \
    "pod-security.kubernetes.io/enforce=$psa" "pod-security.kubernetes.io/warn=$psa"
done
