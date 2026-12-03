#!/usr/bin/env bash
# End-to-end check of "one install per tenant" (docs/specs/2026-12-03-v2-multi-install.md): TWO releases of the Helm chart
# (charts/kubeclaw) in tenant-a and tenant-b of ONE cluster, on its OWN minikube profile `kubeclaw-tenants` (docker driver, Cilium,
# locally built images, never pushed). Checks both installs Ready, no cluster-scoped object named kubeclaw-*, an admin login in
# each, tenant-a's admin token refused by tenant-b (401), and the cross-namespace network isolation (with positive controls).
# Prints `== tenants ready`, `== admins ok`, `== cross-tenant token refused`, `== network isolation ok` and finally `MULTI_E2E_OK`.
# Driven by e2e/tests/multi_install.rs (manual); run it by hand the same way.
#
#   scripts/chart/e2e-multi-install.sh [--cleanup]
#
# Environment: KUBECLAW_MULTI_KEEP=1 keeps the profile afterwards; KUBECLAW_MULTI_CARGO_PROFILE (default release) is the cargo
# profile of the image builds; KUBECLAW_MULTI_CPUS (4) and KUBECLAW_MULTI_MEMORY (8192, MiB) size the profile.
# Every kubectl and helm call is pinned to --context kubeclaw-tenants; the current kube-context is never switched. Secret values
# only ever travel through files in a 0700 temporary directory, never argv or the environment.
set -euo pipefail

PROFILE=kubeclaw-tenants
CTX=$PROFILE
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CPUS="${KUBECLAW_MULTI_CPUS:-4}"
MEMORY="${KUBECLAW_MULTI_MEMORY:-8192}"
CARGO_PROFILE="${KUBECLAW_MULTI_CARGO_PROFILE:-release}"
REG=kubeclaw-local
TAG="multi-$$"
export PATH="$HOME/.local/bin:$PATH"
# tenant -> restricted-dns and broker-dns ClusterIPs (inside the default Service CIDR 10.96.0.0/12, cluster-unique)
A=tenant-a; A_RDNS=10.96.0.153; A_BDNS=10.96.0.154
B=tenant-b; B_RDNS=10.96.0.163; B_BDNS=10.96.0.164

# shellcheck source=scripts/chart/e2e-lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/e2e-lib.sh"

if [ "${1:-}" = "--cleanup" ]; then
  delete_profile
  # images of earlier runs: $REG/kubeclaw-<n>:multi-<pid>
  for n in broker coordinator operator; do
    imgs="$(docker images --format '{{.Repository}}:{{.Tag}}' --filter "reference=$REG/kubeclaw-$n:multi-*" 2>/dev/null || true)"
    for i in $imgs; do docker rmi "$i" >/dev/null 2>&1 || true; done
  done
  exit 0
fi

if profile_exists; then
  echo "profile $PROFILE already exists; delete it (minikube delete -p $PROFILE) and rerun" >&2
  exit 3
fi

TMP="$(mktemp -d)"
chmod 700 "$TMP"
CREATED=0
cleanup() {
  rc=$?
  if [ "$rc" -ne 0 ] && [ "$CREATED" = 1 ]; then dump "$A"; dump "$B"; fi
  cleanup_keyrings
  rm -rf "$TMP"
  if [ "$CREATED" = 1 ] && [ "${KUBECLAW_MULTI_KEEP:-0}" != 1 ]; then delete_profile; else
    for n in broker coordinator operator; do docker rmi "$REG/kubeclaw-$n:$TAG" >/dev/null 2>&1 || true; done
  fi
  return $rc
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

command -v helm >/dev/null || { echo "helm not found (scripts/install-helm.sh ~/.local/bin)" >&2; exit 1; }
cd "$ROOT"

build_images
CREATED=1
start_profile

# ---- two installs ----
install_tenant() {
  local ns="$1" rdns="$2" bdns="$3"
  make_secrets "$ns"
  log "installing the chart as $ns"
  hm install "$ns" charts/kubeclaw -n "$ns" --wait --timeout 15m --set "image.registry=$REG" --set "image.tag=$TAG" \
    --set oidc.enabled=false --set bootstrap.adminPasswordSecret=bootstrap-admin \
    --set "network.restrictedDnsIP=$rdns" --set "network.brokerDnsIP=$bdns"
  wait_ready "$ns"
}
install_tenant "$A" "$A_RDNS" "$A_BDNS"
install_tenant "$B" "$B_RDNS" "$B_BDNS"
cluster_scoped="$(kc get clusterrole,clusterrolebinding -o name)"
if grep -q '/kubeclaw-' <<<"$cluster_scoped"; then
  echo "cluster-scoped objects named kubeclaw-* exist:" >&2; grep '/kubeclaw-' <<<"$cluster_scoped" >&2; exit 1
fi
for t in "$A" "$B"; do
  grep -q "/$t-" <<<"$cluster_scoped" || { echo "no cluster-scoped object named $t-* found" >&2; exit 1; }
done
echo "== tenants ready"

# ---- admins seeded: a login works in each (tokens stay in files) ----
login "$A" "$TMP/token-a" || { echo "admin login failed in $A" >&2; exit 1; }
login "$B" "$TMP/token-b" || { echo "admin login failed in $B" >&2; exit 1; }
[ -s "$TMP/token-a" ] && [ -s "$TMP/token-b" ] && ! cmp -s "$TMP/token-a" "$TMP/token-b" || { echo "tokens empty or identical" >&2; exit 1; }
echo "== admins ok"

# ---- a one-shot pod: run_pod NS LABELS STDIN_FILE SCRIPT ARG... ; prints the pod's stdout (SCRIPT must end with an rc marker) ----
run_pod() {
  local ns="$1" labels="$2" stdin="$3" script="$4"; shift 4
  local args="" a overrides name out i
  script="${script//\"/\\\"}"
  for a in "$@"; do args+=",\"$a\""; done
  name="probe-$$-$(rand | cut -c1-8)"
  overrides="$(cat <<JSON
{"apiVersion":"v1","spec":{
 "restartPolicy":"Never","automountServiceAccountToken":false,
 "securityContext":{"runAsNonRoot":true,"runAsUser":65532,"runAsGroup":65532,"seccompProfile":{"type":"RuntimeDefault"}},
 "containers":[{"name":"$name","image":"$REG/kubeclaw-operator:$TAG","imagePullPolicy":"IfNotPresent",
  "command":["sh","-c","$script"$args],"stdin":true,"stdinOnce":true,
  "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}},
  "resources":{"requests":{"cpu":"50m","memory":"64Mi"},"limits":{"cpu":"500m","memory":"256Mi"}}}]}}
JSON
)"
  for i in 1 2 3 4 5 6; do
    kc -n "$ns" delete pod "$name" --ignore-not-found >/dev/null
    if out="$(kc -n "$ns" run "$name" -i --restart=Never --rm --quiet --pod-running-timeout=5m ${labels:+--labels="$labels"} \
        --image="$REG/kubeclaw-operator:$TAG" --image-pull-policy=IfNotPresent --overrides="$overrides" <"$stdin" 2>"$TMP/pod.err")" \
        && grep -q 'rc=[0-9]' <<<"$out"; then
      printf '%s\n' "$out"
      return 0
    fi
    sleep 5
  done
  cat "$TMP/pod.err" >&2
  return 1
}

# ---- cross-tenant token: tenant-a's token must be refused by tenant-b's admin API; tenant-b's own token is the control ----
# One authenticated GET on the admin API; prints the exact HTTP status (busybox wget -S echoes the status line, also for non-2xx).
ADMIN_CMD='t=$(cat); s=$(wget -S -q -O /dev/null --header "Authorization: Bearer $t" http://coordinator:9002/admin/users 2>&1 | grep -o "HTTP/[0-9.]* [0-9][0-9][0-9]" | tail -n 1 | grep -o "[0-9][0-9][0-9]$"); echo status=$s; echo rc=0'
own="$(run_pod "$B" kubeclaw.io/admin-client=true "$TMP/token-b" "$ADMIN_CMD")" || { echo "own-token control pod failed" >&2; exit 1; }
grep -q '^status=200$' <<<"$own" || { echo "tenant-b's own token did not get HTTP 200 (control):" >&2; echo "$own" >&2; exit 1; }
cross="$(run_pod "$B" kubeclaw.io/admin-client=true "$TMP/token-a" "$ADMIN_CMD")" || { echo "cross-token pod failed" >&2; exit 1; }
grep -q '^status=401$' <<<"$cross" || { echo "tenant-a's token did not get exactly HTTP 401 from tenant-b:" >&2; echo "$cross" >&2; exit 1; }
echo "$cross" | sed 's/^/[cross-tenant] /' >&2
echo "== cross-tenant token refused"

# ---- network isolation: unlabelled probes; reachable = nc exits 0 ----
probe() { # NS HOST PORT -> prints "up" or "down"
  local o
  o="$(run_pod "$1" "" /dev/null 'nc -w 3 "$0" "$1" </dev/null >/dev/null 2>&1; echo rc=$?' "$2" "$3")" || { echo "probe pod failed ($1 $2 $3)" >&2; return 1; }
  if grep -q '^rc=0$' <<<"$o"; then echo up; else echo down; fi
}
expect() { # EXPECTED NS HOST PORT
  local got; got="$(probe "$2" "$3" "$4")" || exit 1
  log "probe from $2 to $3:$4 -> $got (expected $1)"
  [ "$got" = "$1" ] || { echo "probe from $2 to $3:$4 was $got, expected $1" >&2; exit 1; }
}
# positive controls: the same probe reaches its own namespace's services (no policy selects the probe; podSelector {} admits it)
expect up "$A" "broker.$A.svc.cluster.local" 8443
expect up "$B" "broker.$B.svc.cluster.local" 8443
expect up "$B" "$B_RDNS" 53
expect down "$B" "postgres.$B.svc.cluster.local" 5432
# cross-tenant: tenant-a's pod to tenant-b's broker, postgres and restricted-dns
expect down "$A" "broker.$B.svc.cluster.local" 8443
expect down "$A" "postgres.$B.svc.cluster.local" 5432
expect down "$A" "$B_RDNS" 53
echo "== network isolation ok"

hm uninstall "$A" -n "$A"
hm uninstall "$B" -n "$B"
echo "MULTI_E2E_OK"
