#!/usr/bin/env bash
# Cluster-admin half of a least-privilege install (deploy/reference/deployer-rbac.yaml). Applies, from the RENDERED
# overlay, every object the deployer is not allowed to write: Namespaces and all RBAC (Role, RoleBinding, ClusterRole,
# ClusterRoleBinding). Then labels the namespace for Pod Security `baseline`. Run it as a cluster admin
#   * before the deployer's first `kubectl apply -k`, and
#   * again before every upgrade that changes a Namespace or RBAC object (the deployer's apply is refused until you do).
#
#   deploy/reference/admin-bootstrap.sh [OVERLAY_DIR] [PSA_LEVEL]     # defaults: deploy/overlays/production baseline
#   deploy/reference/admin-bootstrap.sh --secret-namespaces           # also apply deploy/secret-namespaces (whole)
#
# It must be `kubectl apply` of the same render the deployer applies: the deployer's own apply then finds the
# last-applied annotation unchanged and sends nothing for these objects. An object made with `kubectl create`, or from a
# different render, has a different annotation; the deployer's apply then tries to patch it and is refused.
# Needs kubectl and python3 (standard library only).
set -euo pipefail
cd "$(dirname "$0")/../.."
if [ "${1:-}" = --secret-namespaces ]; then
  # Namespaces + the broker's Roles only; the deployer needs nothing in these namespaces.
  exec kubectl apply -k deploy/secret-namespaces
fi
overlay=${1:-deploy/overlays/production}
psa=${2:-baseline}

kubectl kustomize "$overlay" | kubectl create --dry-run=client -o json -f - | python3 -c '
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
json.dump({"apiVersion": "v1", "kind": "List", "items": [i for i in items if i["kind"] in keep]}, sys.stdout)
' | kubectl apply -f - -o name | tee /dev/stderr | sed -n 's#^namespace/##p' | while read -r n; do
  kubectl label namespace "$n" --overwrite \
    "pod-security.kubernetes.io/enforce=$psa" "pod-security.kubernetes.io/warn=$psa" >&2
done
