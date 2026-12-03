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

# shellcheck source=scripts/chart/e2e-lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/e2e-lib.sh"

if [ "${1:-}" = "--cleanup" ]; then delete_profile; exit 0; fi

if profile_exists; then
  echo "profile $PROFILE already exists; delete it (minikube delete -p $PROFILE) and rerun" >&2
  exit 3
fi

TMP="$(mktemp -d)"
chmod 700 "$TMP"
CREATED=0
cleanup() {
  rc=$?
  if [ "$rc" -ne 0 ] && [ "$CREATED" = 1 ]; then dump "$NS"; fi
  cleanup_keyrings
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
build_images

# ---- profile (same flags and Cilium wait as scripts/quickstart/up.sh) ----
CREATED=1
start_profile

# ---- prerequisite Secrets (INSTALL steps 5-6) ----
make_secrets "$NS"

# ---- install ----
HELM_ARGS=(-n "$NS" --wait --timeout 15m --set "image.registry=$REG" --set "image.tag=$TAG" --set oidc.enabled=false --set bootstrap.adminPasswordSecret=bootstrap-admin)
log "helm install"
hm install kubeclaw charts/kubeclaw "${HELM_ARGS[@]}"
wait_ready "$NS"
echo "== hook ok"

# ---- login from a one-shot pod (labelled so the admin listener's policy admits it) ----
login "$NS" || { echo "admin login failed" >&2; exit 1; }
echo "== login ok"

# ---- upgrade: the hook re-runs with --if-missing and must not rotate the admin ----
log "helm upgrade"
hm upgrade kubeclaw charts/kubeclaw "${HELM_ARGS[@]}"
jobs="$(kc -n "$NS" get job -o name 2>/dev/null || true)"
if grep -q bootstrap <<<"$jobs"; then echo "bootstrap Job still exists after upgrade" >&2; exit 1; fi
login "$NS" || { echo "admin login failed after upgrade" >&2; exit 1; }
echo "== upgrade ok"

hm uninstall kubeclaw -n "$NS"
echo "CHART_E2E_OK"
