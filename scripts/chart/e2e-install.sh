#!/usr/bin/env bash
# End-to-end install of the Helm chart (charts/kubeclaw) on its OWN minikube profile `kubeclaw-chart`: docker driver, Cilium,
# locally built images (never pushed), the prerequisite Secrets, `helm install --wait`, the bootstrap hook, an admin login, a
# `helm upgrade` that must leave the admin alone, then `helm uninstall`. Prints the markers `== hook ok`, `== login ok`,
# `== upgrade ok` and finally `CHART_E2E_OK`. Driven by e2e/tests/chart_install.rs (manual); run it by hand the same way.
#
#   scripts/chart/e2e-install.sh [--cleanup]
#
# Environment: KUBECLAW_CHART_KEEP=1 keeps the profile afterwards; KUBECLAW_CHART_CARGO_PROFILE (default release) is the cargo
# profile of the image builds; KUBECLAW_CHART_CPUS (4) and KUBECLAW_CHART_MEMORY (6144, MiB) size the profile.
# Every kubectl and helm call is pinned to --context kubeclaw-chart; the current kube-context is never switched. Secret values
# only ever travel through files in a 0700 temporary directory, never argv or the environment.
set -euo pipefail

PROFILE=kubeclaw-chart
NS=kubeclaw
CTX=$PROFILE
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
CPUS="${KUBECLAW_CHART_CPUS:-4}"
MEMORY="${KUBECLAW_CHART_MEMORY:-6144}"
CARGO_PROFILE="${KUBECLAW_CHART_CARGO_PROFILE:-release}"
REG=kubeclaw-local
TAG="chart-$$"
export PATH="$HOME/.local/bin:$PATH"

kc() { command kubectl --context "$CTX" "$@"; }
mk() { command minikube -p "$PROFILE" "$@"; }
hm() { command helm --kube-context "$CTX" "$@"; }
log() { printf '[chart-e2e] %s\n' "$*" >&2; }

delete_profile() {
  if command minikube profile list -o json 2>/dev/null | grep -q "\"Name\": *\"$PROFILE\""; then
    command minikube delete -p "$PROFILE" || true
  fi
  for n in broker coordinator operator; do docker rmi "$REG/kubeclaw-$n:$TAG" >/dev/null 2>&1 || true; done
}

if [ "${1:-}" = "--cleanup" ]; then delete_profile; exit 0; fi

profile_exists() { command minikube profile list -o json 2>/dev/null | grep -q "\"Name\": *\"$PROFILE\""; }
if profile_exists; then
  echo "profile $PROFILE already exists; delete it (minikube delete -p $PROFILE) and rerun" >&2
  exit 3
fi

TMP="$(mktemp -d)"
chmod 700 "$TMP"
CREATED=0
dump() {
  { echo "---- namespace $NS pods"; kc -n "$NS" get pods -o wide
    for w in $(kc -n "$NS" get pods -o name 2>/dev/null); do echo "---- logs $w"; kc -n "$NS" logs "$w" --all-containers --tail=60 2>&1 || true; done
    kc -n "$NS" get events --sort-by=.lastTimestamp 2>&1 | tail -30; } >&2 2>/dev/null || true
}
cleanup() {
  rc=$?
  if [ "$rc" -ne 0 ] && [ "$CREATED" = 1 ]; then dump; fi
  rm -rf "$TMP"
  if [ "$CREATED" = 1 ] && [ "${KUBECLAW_CHART_KEEP:-0}" != 1 ]; then delete_profile; else
    for n in broker coordinator operator; do docker rmi "$REG/kubeclaw-$n:$TAG" >/dev/null 2>&1 || true; done
  fi
  return $rc
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

command -v helm >/dev/null || { echo "helm not found (scripts/install-helm.sh ~/.local/bin)" >&2; exit 1; }
cd "$ROOT"

# ---- images: host docker daemon with the BuildKit cache; never pushed ----
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD
t0=$(date +%s)
for n in broker coordinator operator; do
  log "building $REG/kubeclaw-$n:$TAG"
  DOCKER_BUILDKIT=1 docker build --provenance=false --sbom=false --target "$n" \
    --build-arg "KUBECLAW_E2E_CARGO_PROFILE=$CARGO_PROFILE" \
    -t "$REG/kubeclaw-$n:$TAG" -f e2e/images.Dockerfile "$ROOT"
done
log "images built in $(( $(date +%s) - t0 )) s"

# ---- profile (same flags and Cilium wait as scripts/quickstart/up.sh) ----
log "creating the minikube profile $PROFILE (${CPUS} CPUs, ${MEMORY} MiB)"
CREATED=1
mk start --driver=docker --container-runtime=docker --cni=cilium --keep-context --cpus="$CPUS" --memory="$MEMORY"
for _ in $(seq 1 120); do
  kc -n kube-system get daemonset cilium >/dev/null 2>&1 && break
  sleep 2
done
kc -n kube-system rollout status daemonset/cilium --timeout=600s
KUBECLAW_E2E_PROFILE="$PROFILE" "$ROOT/e2e/cilium-kernel-compat.sh"
for n in broker coordinator operator; do
  log "loading $n into the node"
  mk image load "$REG/kubeclaw-$n:$TAG"
done

# ---- prerequisite Secrets (INSTALL steps 5-6) ----
rand() { head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
apply_secret() { local name="$1"; shift; kc -n "$NS" create secret generic "$name" "$@" --dry-run=client -o yaml | kc apply -f -; }
kc create namespace "$NS" --dry-run=client -o yaml | kc apply -f -
printf '%s' "$(rand)" >"$TMP/pg-password"
printf 'postgres://kubeclaw:%s@postgres.%s.svc.cluster.local:5432/kubeclaw' "$(cat "$TMP/pg-password")" "$NS" >"$TMP/pg-url"
apply_secret postgres-credentials --from-file=password="$TMP/pg-password" --from-file=database-url="$TMP/pg-url"
printf 'dummy-%s' "$(rand)" >"$TMP/anthropic"
apply_secret broker-credentials --from-file=anthropic-api-key="$TMP/anthropic"
KR="chart-keyring-$$"
docker create --name "$KR" "$REG/kubeclaw-broker:$TAG" init-keyring /tmp/keyring.json >/dev/null
docker start -a "$KR" >/dev/null
docker cp "$KR:/tmp/keyring.json" "$TMP/keyring.json"
docker rm -f "$KR" >/dev/null
apply_secret broker-signing-key --from-file=keyring.json="$TMP/keyring.json"
printf '%s' "$(rand)" >"$TMP/admin-password"
apply_secret bootstrap-admin --from-file=password="$TMP/admin-password"

# ---- install ----
HELM_ARGS=(-n "$NS" --wait --timeout 15m --set "image.registry=$REG" --set "image.tag=$TAG" --set oidc.enabled=false --set bootstrap.adminPasswordSecret=bootstrap-admin)
log "helm install"
hm install kubeclaw charts/kubeclaw "${HELM_ARGS[@]}"
DEPLOYS="$(kc -n "$NS" get deployments -o name)"
[ "$(wc -l <<<"$DEPLOYS")" -eq 5 ] || { echo "expected 5 Deployments, got: $DEPLOYS" >&2; exit 1; }
kc -n "$NS" wait --for=condition=Available deployment --all --timeout=300s
if kc -n "$NS" get job kubeclaw-bootstrap >/dev/null 2>&1; then echo "Job kubeclaw-bootstrap still exists (hook-succeeded should delete it)" >&2; exit 1; fi
echo "== hook ok"

# ---- login from a one-shot pod (labelled so the admin listener's policy admits it) ----
login() {
  local out
  OVERRIDES="$(cat <<JSON
{"apiVersion":"v1","spec":{
 "restartPolicy":"Never","automountServiceAccountToken":false,
 "securityContext":{"runAsNonRoot":true,"runAsUser":65532,"runAsGroup":65532,"seccompProfile":{"type":"RuntimeDefault"}},
 "containers":[{"name":"chart-login","image":"$REG/kubeclaw-operator:$TAG","imagePullPolicy":"IfNotPresent","command":["kubeclaw-admin"],
  "args":["--url","http://coordinator:9002","login","--username","admin","--password-stdin"],"stdin":true,"stdinOnce":true,
  "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}},
  "resources":{"requests":{"cpu":"50m","memory":"64Mi"},"limits":{"cpu":"500m","memory":"256Mi"}},
  "volumeMounts":[{"name":"tmp","mountPath":"/tmp"}]}],
 "volumes":[{"name":"tmp","emptyDir":{}}]}}
JSON
)"
  kc -n "$NS" delete pod chart-login --ignore-not-found >/dev/null
  for _ in 1 2 3 4 5 6; do
    if out="$(kc -n "$NS" run chart-login -i --restart=Never --rm --quiet --pod-running-timeout=5m \
        --labels=kubeclaw.io/admin-client=true --image="$REG/kubeclaw-operator:$TAG" --image-pull-policy=IfNotPresent \
        --overrides="$OVERRIDES" <"$TMP/admin-password" 2>"$TMP/login.err")" && [ -n "${out//[[:space:]]/}" ]; then
      return 0
    fi
    sleep 10
  done
  cat "$TMP/login.err" >&2
  return 1
}
login || { echo "admin login failed" >&2; exit 1; }
echo "== login ok"

# ---- upgrade: the hook re-runs with --if-missing and must not rotate the admin ----
log "helm upgrade"
hm upgrade kubeclaw charts/kubeclaw "${HELM_ARGS[@]}"
if kc -n "$NS" get job kubeclaw-bootstrap >/dev/null 2>&1; then echo "Job kubeclaw-bootstrap still exists after upgrade" >&2; exit 1; fi
login || { echo "admin login failed after upgrade" >&2; exit 1; }
echo "== upgrade ok"

hm uninstall kubeclaw -n "$NS"
echo "CHART_E2E_OK"
