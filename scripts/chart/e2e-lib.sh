#!/usr/bin/env bash
# Shared functions of the chart e2e scripts (e2e-install.sh, e2e-multi-install.sh). Sourced; defines functions only, no top-level
# action. The caller sets PROFILE, CTX, REG, TAG, TMP, ROOT, CPUS, MEMORY and CARGO_PROFILE before calling them.

kc() { command kubectl --context "$CTX" "$@"; }
mk() { command minikube -p "$PROFILE" "$@"; }
hm() { command helm --kube-context "$CTX" "$@"; }
log() { printf '[chart-e2e] %s\n' "$*" >&2; }

profile_list() { command minikube profile list -o json 2>/dev/null || true; }
profile_exists() { local l; l="$(profile_list)"; grep -q "\"Name\": *\"$PROFILE\"" <<<"$l"; }
# Removes keyring containers this run created (a failure between docker create and docker rm would leak one).
cleanup_keyrings() { local c; for c in $(docker ps -aq --filter "name=chart-keyring-$$-" 2>/dev/null || true); do docker rm -f "$c" >/dev/null 2>&1 || true; done; }

delete_profile() {
  if profile_exists; then
    command minikube delete -p "$PROFILE" || true
  fi
  for n in broker coordinator operator; do docker rmi "$REG/kubeclaw-$n:$TAG" >/dev/null 2>&1 || true; done
}

# dump NS: pods, their logs and the events of one namespace, on stderr.
dump() {
  local ns="$1"
  { echo "---- namespace $ns pods"; kc -n "$ns" get pods -o wide
    for w in $(kc -n "$ns" get pods -o name 2>/dev/null); do echo "---- logs $w"; kc -n "$ns" logs "$w" --all-containers --tail=60 2>&1 || true; done
    kc -n "$ns" get events --sort-by=.lastTimestamp 2>&1 | tail -30; } >&2 2>/dev/null || true
}

# ---- images: host docker daemon with the BuildKit cache; never pushed ----
build_images() {
  unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH DOCKER_CONTEXT MINIKUBE_ACTIVE_DOCKERD
  local t0 n
  t0=$(date +%s)
  for n in broker coordinator operator; do
    log "building $REG/kubeclaw-$n:$TAG"
    DOCKER_BUILDKIT=1 docker build --provenance=false --sbom=false --target "$n" \
      --build-arg "KUBECLAW_E2E_CARGO_PROFILE=$CARGO_PROFILE" \
      -t "$REG/kubeclaw-$n:$TAG" -f e2e/images.Dockerfile "$ROOT"
  done
  log "images built in $(( $(date +%s) - t0 )) s"
}

# ---- profile (same flags and Cilium wait as scripts/quickstart/up.sh); the caller sets CREATED=1 before calling ----
start_profile() {
  local n
  log "creating the minikube profile $PROFILE (${CPUS} CPUs, ${MEMORY} MiB)"
  mk start --driver=docker --container-runtime=docker --cni=cilium --keep-context --cpus="$CPUS" --memory="$MEMORY"
  for _ in $(seq 1 120); do
    kc -n kube-system get daemonset cilium >/dev/null 2>&1 && break
    sleep 2
  done
  kc -n kube-system rollout status daemonset/cilium --timeout=600s
  KUBECLAW_E2E_PROFILE="$PROFILE" KUBECLAW_E2E_COORDINATOR_REPLICAS=1 "$ROOT/e2e/cilium-kernel-compat.sh"
  for n in broker coordinator operator; do
    log "loading $n into the node"
    mk image load "$REG/kubeclaw-$n:$TAG"
  done
}

# ---- prerequisite Secrets (INSTALL steps 5-6) ----
rand() { head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'; }
apply_secret() { local ns="$1" name="$2"; shift 2; kc -n "$ns" create secret generic "$name" "$@" --dry-run=client -o yaml | kc apply -f -; }

# make_secrets NS: namespace plus the five prerequisite Secrets; values only travel through files in $TMP. The admin password
# is kept in $TMP/admin-password-NS.
make_secrets() {
  local ns="$1" kr
  kc create namespace "$ns" --dry-run=client -o yaml | kc apply -f -
  printf '%s' "$(rand)" >"$TMP/pg-password-$ns"
  printf 'postgres://kubeclaw:%s@postgres.%s.svc.cluster.local:5432/kubeclaw' "$(cat "$TMP/pg-password-$ns")" "$ns" >"$TMP/pg-url-$ns"
  apply_secret "$ns" postgres-credentials --from-file=password="$TMP/pg-password-$ns" --from-file=database-url="$TMP/pg-url-$ns"
  printf 'dummy-%s' "$(rand)" >"$TMP/anthropic-$ns"
  apply_secret "$ns" broker-credentials --from-file=anthropic-api-key="$TMP/anthropic-$ns"
  kr="chart-keyring-$$-$ns"
  docker create --name "$kr" "$REG/kubeclaw-broker:$TAG" init-keyring /tmp/keyring.json >/dev/null
  docker start -a "$kr" >/dev/null
  docker cp "$kr:/tmp/keyring.json" "$TMP/keyring-$ns.json"
  docker rm -f "$kr" >/dev/null
  apply_secret "$ns" broker-signing-key --from-file=keyring.json="$TMP/keyring-$ns.json"
  printf '%s' "$(rand)" >"$TMP/admin-password-$ns"
  apply_secret "$ns" bootstrap-admin --from-file=password="$TMP/admin-password-$ns"
}

# wait_ready NS: five Deployments, all Available, and no leftover bootstrap hook Job.
wait_ready() {
  local ns="$1" deploys jobs
  deploys="$(kc -n "$ns" get deployments -o name)"
  [ "$(wc -l <<<"$deploys")" -eq 5 ] || { echo "expected 5 Deployments in $ns, got: $deploys" >&2; return 1; }
  kc -n "$ns" wait --for=condition=Available deployment --all --timeout=300s
  jobs="$(kc -n "$ns" get job -o name 2>/dev/null || true)"
  if grep -q bootstrap <<<"$jobs"; then echo "bootstrap Job still exists in $ns (hook-succeeded should delete it)" >&2; return 1; fi
}

# login NS [TOKEN_OUT]: admin login from a one-shot pod (labelled so the admin listener's policy admits it). With TOKEN_OUT the
# token is written there with mode 0600 and never printed.
login() {
  local ns="$1" token_out="${2:-}" out overrides
  overrides="$(cat <<JSON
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
  kc -n "$ns" delete pod chart-login --ignore-not-found >/dev/null
  for _ in 1 2 3 4 5 6; do
    if out="$(kc -n "$ns" run chart-login -i --restart=Never --rm --quiet --pod-running-timeout=5m \
        --labels=kubeclaw.io/admin-client=true --image="$REG/kubeclaw-operator:$TAG" --image-pull-policy=IfNotPresent \
        --overrides="$overrides" <"$TMP/admin-password-$ns" 2>"$TMP/login.err")" && [ -n "${out//[[:space:]]/}" ]; then
      if [ -n "$token_out" ]; then
        ( umask 077; printf '%s' "$out" >"$token_out" )
        chmod 600 "$token_out"
      fi
      return 0
    fi
    sleep 10
  done
  cat "$TMP/login.err" >&2
  return 1
}
