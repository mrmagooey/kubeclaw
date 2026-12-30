#!/usr/bin/env bash
# scripts/quickstart/up.sh - one command from a source checkout to a chat with a running kubeclaw on a private minikube profile
# (docs/specs/2026-12-01-v2-selfhost-first-run.md Q1-Q10). Idempotent: run it again after a code change and it rebuilds what
# changed (content-tagged images, so the pods roll) and re-applies.
#
#   scripts/quickstart/up.sh                       demo mode: an in-cluster fake model answers (no API key, no network)
#   ANTHROPIC_API_KEY=... scripts/quickstart/up.sh --model <model id>
#                                                  real mode: the Anthropic API through the broker
#
# Options:
#   --model ID    the model id (real mode). REQUIRED when ANTHROPIC_API_KEY is set; there is no default id. Refused (exit 2) when
#                 ANTHROPIC_API_KEY is not set: demo mode has a fixed model id, and silently ignoring a flag would hide a mistake.
#   --cpus N      minikube CPUs of a NEW profile (default 4)
#   --memory MB   minikube memory in MiB of a NEW profile (default 8192)
#   --help
#
# Environment: KUBECLAW_QUICKSTART_HOME (state dir, default ~/.kubeclaw-quickstart), KUBECLAW_QUICKSTART_CARGO_PROFILE (default
# release; `e2e` shares the e2e harness's faster-compiling profile and build cache), KUBECLAW_QUICKSTART_BOOTSTRAP_TIMEOUT.
#
# Needs docker (with buildx), minikube, kubectl (kustomize with `replacements:`) and git. No sudo. Touches only the minikube
# profile kubeclaw-quickstart, the docker images kubeclaw-qs/*, and the state dir. Secrets reach kubectl only from 0600 files or
# stdin, never from an argv.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

usage() { sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d' | sed 's/^# \{0,1\}//'; }

MODEL=""
CPUS=4
MEMORY=8192
while [ $# -gt 0 ]; do
  case "$1" in
    --help|-h) usage; exit 0 ;;
    --model) [ $# -ge 2 ] || { echo "up.sh: --model needs a value" >&2; exit 2; }; MODEL="$2"; shift 2 ;;
    --model=*) MODEL="${1#--model=}"; shift ;;
    --cpus) [ $# -ge 2 ] || { echo "up.sh: --cpus needs a value" >&2; exit 2; }; CPUS="$2"; shift 2 ;;
    --cpus=*) CPUS="${1#--cpus=}"; shift ;;
    --memory) [ $# -ge 2 ] || { echo "up.sh: --memory needs a value" >&2; exit 2; }; MEMORY="$2"; shift 2 ;;
    --memory=*) MEMORY="${1#--memory=}"; shift ;;
    *) echo "up.sh: unknown argument '$1' (see --help)" >&2; exit 2 ;;
  esac
done
case "$CPUS" in ''|*[!0-9]*) echo "up.sh: --cpus must be a whole number" >&2; exit 2 ;; esac
case "$MEMORY" in ''|*[!0-9]*) echo "up.sh: --memory must be a whole number of MiB" >&2; exit 2 ;; esac

# Mode. An empty key counts as unset.
if [ -n "${ANTHROPIC_API_KEY:-}" ]; then
  MODE=real
  [ -n "$MODEL" ] || { echo "up.sh: ANTHROPIC_API_KEY is set, so --model <model id> is required (there is no default model id)" >&2; exit 2; }
  case "$MODEL" in
    *[!A-Za-z0-9._:/-]*) echo "up.sh: --model '$MODEL' has characters a model id does not" >&2; exit 2 ;;
  esac
else
  MODE=demo
  [ -z "$MODEL" ] || { echo "up.sh: --model only applies to real mode (set ANTHROPIC_API_KEY); demo mode uses the in-cluster fake model" >&2; exit 2; }
fi
CARGO_PROFILE="${KUBECLAW_QUICKSTART_CARGO_PROFILE:-release}"
case "$CARGO_PROFILE" in *[!A-Za-z0-9_-]*|'') echo "up.sh: KUBECLAW_QUICKSTART_CARGO_PROFILE has odd characters" >&2; exit 2 ;; esac

# ---- 1. prerequisites ----
qs_log "checking prerequisites"
qs_require docker minikube kubectl git
qs_state_init
qs_docker_ok
qs_check_kustomize_replacements

TMP=""
BOOT_POD=0 # 1 once the qs-bootstrap pod may exist
KR=""   # the throwaway keyring container, while it exists
cleanup() {
  qs_pf_stop
  # The bootstrap pod's logs hold the channel credential: never leave it behind. Guarded and silent; the exit code is untouched.
  # kcn is a shell function, which timeout cannot run: the pinned kubectl call is spelled out. Bounded, so a vanished cluster cannot hang the exit.
  if [ "$BOOT_POD" = 1 ]; then
    timeout 30 kubectl --context "$QS_CONTEXT" -n "$QS_NS" delete pod qs-bootstrap --ignore-not-found --request-timeout=15s >/dev/null 2>&1 || true
  fi
  if [ -n "$KR" ]; then docker rm -f "$KR" >/dev/null 2>&1 || true; fi
  if [ -n "$TMP" ]; then rm -rf "$TMP"; fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
TMP="$(mktemp -d "$QS_STATE/tmp.XXXXXX")"

# ---- 2. the profile ----
if qs_profile_exists; then
  qs_profile_owned || qs_refuse_foreign_profile
  qs_log "reusing the minikube profile $QS_PROFILE"
  mk status >/dev/null 2>&1 || { qs_log "starting the stopped profile"; mk start --keep-context; }
else
  qs_log "creating the minikube profile $QS_PROFILE (docker driver, Cilium, $CPUS CPUs, ${MEMORY} MiB)"
  printf 'profile=%s\ncreated-by=up.sh\n' "$QS_PROFILE" >"$QS_MARKER_FILE"
  # --keep-context: minikube would otherwise switch the shared current-context to this profile and redirect the user's own kubectl.
  # --container-runtime=docker: the same runtime the e2e harness uses; `image load` and the kernel shim are proven on it.
  if ! mk start --driver=docker --container-runtime=docker --cni=cilium --keep-context --cpus="$CPUS" --memory="$MEMORY"; then
    qs_profile_exists || rm -f "$QS_MARKER_FILE"
    qs_die "minikube start failed"
  fi
fi

# ---- 3. Cilium, and the kernel shim when the node kernel needs it ----
qs_log "waiting for Cilium"
for _ in $(seq 1 120); do
  kc -n kube-system get daemonset cilium >/dev/null 2>&1 && break
  sleep 2
done
kc -n kube-system rollout status daemonset/cilium --timeout=600s
# e2e/cilium-kernel-compat.sh probes the NODE (through `minikube ssh`, no host sudo) and is a no-op on a kernel that has the iptables
# CT target. Otherwise it mounts a shim into the cilium agent. harness-lib.sh names the profile from KUBECLAW_E2E_PROFILE and pins
# every kubectl call to that context, so the profile name is all it needs. The quick start runs one pod per Service, so the replica
# count is pinned to 1: a KUBECLAW_E2E_COORDINATOR_REPLICAS left over in the caller's shell must not make the statistic check refuse.
KUBECLAW_E2E_PROFILE="$QS_PROFILE" KUBECLAW_E2E_COORDINATOR_REPLICAS=1 "$QS_REPO_ROOT/e2e/cilium-kernel-compat.sh"

# ---- 4. images ----
TAG="$(qs_content_tag "$CARGO_PROFILE")"
qs_log "content tag $TAG (cargo profile $CARGO_PROFILE)"
IMG_BROKER="$QS_IMAGE_PREFIX/broker:$TAG"
IMG_COORD="$QS_IMAGE_PREFIX/coordinator:$TAG"
IMG_OPERATOR="$QS_IMAGE_PREFIX/operator:$TAG"
IMG_CHANNEL="$QS_IMAGE_PREFIX/channel-http:$TAG"
IMG_FAKE="$QS_IMAGE_PREFIX/fake-llm:$TAG"
IMAGES=("$IMG_BROKER" "$IMG_COORD" "$IMG_OPERATOR" "$IMG_CHANNEL")
[ "$MODE" = demo ] && IMAGES+=("$IMG_FAKE")

# build_image REF DOCKERFILE [TARGET]: skipped when the tag is already in the local daemon.
build_image() {
  local ref="$1" file="$2" target="${3:-}" t0
  if docker image inspect "$ref" >/dev/null 2>&1; then qs_log "image $ref already built"; return 0; fi
  qs_log "building $ref (the first build compiles the workspace and takes a long time)"
  t0=$(date +%s)
  local args=(build --provenance=false --sbom=false -f "$file" -t "$ref")
  [ -z "$target" ] || args+=(--target "$target" --build-arg "KUBECLAW_E2E_CARGO_PROFILE=$CARGO_PROFILE")
  DOCKER_BUILDKIT=1 docker "${args[@]}" "$QS_REPO_ROOT"
  qs_log "built $ref in $(( $(date +%s) - t0 )) s"
}
build_image "$IMG_BROKER" "$QS_REPO_ROOT/e2e/images.Dockerfile" broker
build_image "$IMG_COORD" "$QS_REPO_ROOT/e2e/images.Dockerfile" coordinator
build_image "$IMG_OPERATOR" "$QS_REPO_ROOT/e2e/images.Dockerfile" operator
[ "$MODE" != demo ] || build_image "$IMG_FAKE" "$QS_REPO_ROOT/e2e/images.Dockerfile" fake-llm
build_image "$IMG_CHANNEL" "$QS_REPO_ROOT/reference/channel-http/Dockerfile"

NODE_IMAGES="$(mk image ls 2>/dev/null || true)"
for ref in "${IMAGES[@]}"; do
  if grep -Eq "(^|/)${ref//./\\.}\$" <<<"$NODE_IMAGES"; then
    qs_log "image $ref already on the node"
  else
    qs_log "loading $ref into the node"
    mk image load "$ref"
  fi
done

# ---- 5. state and Secrets (values only from 0600 files or stdin) ----
# apply_secret NAME FROM-FILE-ARG...: `kubectl create secret ... --dry-run=client -o yaml | kubectl apply -f -`; every value is read by
# kubectl from a file.
apply_secret() {
  local name="$1"; shift
  kcn create secret generic "$name" "$@" --dry-run=client -o yaml | kc apply -f -
}
# secret_exists NAME: 0 present, 1 absent. Only a NotFound answer means absent; any other failure (RBAC, a stopped API server, a
# network error) dies, because "absent" makes the caller generate and apply a NEW value over a Secret that may well exist.
secret_exists() {
  local out
  if out="$(kcn get secret "$1" 2>&1)"; then return 0; fi
  case "$out" in *'(NotFound)'*) return 1 ;; esac
  qs_die "could not check whether the Secret $1 exists: $out"
}

qs_log "namespace $QS_NS"
kc create namespace "$QS_NS" --dry-run=client -o yaml | kc apply -f -

# Postgres: created once and never rotated (the password is baked into the database volume at its first start).
if secret_exists postgres-credentials; then
  qs_log "Secret postgres-credentials exists (kept)"
else
  qs_log "creating Secret postgres-credentials"
  pg_pw="$(qs_rand_hex 24)"
  printf '%s' "$pg_pw" >"$TMP/pg-password"
  printf 'postgres://kubeclaw:%s@postgres.%s.svc.cluster.local:5432/kubeclaw' "$pg_pw" "$QS_NS" >"$TMP/pg-url"
  unset pg_pw
  apply_secret postgres-credentials --from-file=password="$TMP/pg-password" --from-file=database-url="$TMP/pg-url"
  rm -f "$TMP/pg-password" "$TMP/pg-url"
fi

# The broker's keyring: generated ONCE (regenerating invalidates every issued token). `docker create` + `start -a` + `cp`: no bind
# mount, no sudo, and the key never passes through a command line.
if secret_exists broker-signing-key; then
  qs_log "Secret broker-signing-key exists (kept)"
else
  qs_log "generating the broker keyring from the broker image"
  KR="qs-keyring-$$"   # removed by cleanup on every exit path
  docker create --name "$KR" "$IMG_BROKER" init-keyring /tmp/keyring.json >/dev/null
  if ! docker start -a "$KR" >/dev/null || ! docker cp "$KR:/tmp/keyring.json" "$TMP/keyring.json"; then
    qs_die "generating the keyring failed"
  fi
  docker rm -f "$KR" >/dev/null 2>&1 || true
  KR=""
  chmod 600 "$TMP/keyring.json"
  apply_secret broker-signing-key --from-file=keyring.json="$TMP/keyring.json"
  rm -f "$TMP/keyring.json"
fi

# The base mounts broker-credentials unconditionally: an empty Secret in demo mode, the API key in real mode.
# When the content CHANGES on a re-run (a new key, or demo <-> real) the broker pod still holds the old value, so it is restarted
# once the manifests are applied (section 6). The comparison is on base64 text held in shell variables, never in an argv.
BROKER_RESTART=0
OLD_KEY_B64=""
if secret_exists broker-credentials; then
  OLD_KEY_B64="$(kcn get secret broker-credentials -o jsonpath='{.data.anthropic-api-key}')" \
    || qs_die "could not read the Secret broker-credentials"
  BROKER_SECRET_EXISTED=1
else
  BROKER_SECRET_EXISTED=0
fi
# The decision is persisted: a pending-flag file is written BEFORE the Secret changes and removed only after the broker restart and
# its rollout succeeded, so a run that dies in between still restarts the broker on the next run (which sees the Secret already
# matching and would otherwise keep the stale key). Limit: if broker-credentials is deleted BY HAND while the broker runs, the next
# up.sh recreates it and does not restart the broker; restart it with
#   kubectl --context kubeclaw-quickstart -n kubeclaw rollout restart deployment/broker
BROKER_FLAG="$QS_STATE/broker-restart-pending"
if [ "$MODE" = real ]; then
  qs_log "creating Secret broker-credentials (the API key from the environment)"
  printf '%s' "$ANTHROPIC_API_KEY" >"$TMP/anthropic-api-key"
  NEW_KEY_B64="$(base64 <"$TMP/anthropic-api-key" | tr -d '\n')"
else
  qs_log "creating an empty Secret broker-credentials (demo mode has no credential)"
  NEW_KEY_B64=""
fi
if [ "$BROKER_SECRET_EXISTED" = 1 ] && [ "$OLD_KEY_B64" != "$NEW_KEY_B64" ]; then
  ( umask 077; : >"$BROKER_FLAG" )
fi
if [ "$MODE" = real ]; then
  apply_secret broker-credentials --from-file=anthropic-api-key="$TMP/anthropic-api-key"
  rm -f "$TMP/anthropic-api-key"
else
  apply_secret broker-credentials
fi
[ ! -e "$BROKER_FLAG" ] || BROKER_RESTART=1
unset OLD_KEY_B64 NEW_KEY_B64

# The admin password: random, kept in the state dir (0600), printed only by status.sh --show-admin-password.
ADMIN_PW_FILE="$QS_STATE/admin-password"
if [ ! -s "$ADMIN_PW_FILE" ]; then
  qs_rand_hex 24 >"$ADMIN_PW_FILE"
  chmod 600 "$ADMIN_PW_FILE"
fi

# ---- 6. the generated kustomization ----
KDIR="$QS_STATE/kustomize"
mkdir -p "$KDIR"
chmod 700 "$KDIR"
relpath() { # relpath TARGET FROM: kustomize rejects an absolute directory in resources:, so the path is relative.
  if command -v realpath >/dev/null 2>&1 && realpath --relative-to=/ / >/dev/null 2>&1; then
    realpath --relative-to="$2" "$1"
  else
    qs_require python3
    python3 -I -c 'import os,sys; print(os.path.relpath(sys.argv[1], sys.argv[2]))' "$1" "$2"
  fi
}
OVERLAY_REL="$(relpath "$QS_REPO_ROOT/deploy/overlays/quickstart" "$KDIR")"
COMP_REL="$(relpath "$QS_REPO_ROOT/deploy/components/quickstart-$MODE" "$KDIR")"
{
  # namespace: the overlay's own `namespace:` does not reach what the mode COMPONENT adds at this level (found by the first
  # real run: fake-llm landed in `default`), so it is set here too.
  printf 'namespace: %s\n' "$QS_NS"
  printf 'resources:\n  - %s\ncomponents:\n  - %s\n' "$OVERLAY_REL" "$COMP_REL"
  printf 'images:\n'
  printf '  - {name: REGISTRY/kubeclaw-broker, newName: %s/broker, newTag: %s}\n' "$QS_IMAGE_PREFIX" "$TAG"
  printf '  - {name: REGISTRY/kubeclaw-coordinator, newName: %s/coordinator, newTag: %s}\n' "$QS_IMAGE_PREFIX" "$TAG"
  printf '  - {name: REGISTRY/fake-llm, newName: %s/fake-llm, newTag: %s}\n' "$QS_IMAGE_PREFIX" "$TAG"
  printf '  - {name: REGISTRY/channel-http, newName: %s/channel-http, newTag: %s}\n' "$QS_IMAGE_PREFIX" "$TAG"
  # images: never rewrites an env value, and the production overlay's own replacement already ran on the placeholder.
  printf 'replacements:\n'
  printf '  - source: {kind: Deployment, name: coordinator, fieldPath: "spec.template.spec.containers.[name=coordinator].image"}\n'
  printf '    targets:\n'
  printf '      - select: {kind: Deployment, name: coordinator}\n'
  printf '        fieldPaths: ["spec.template.spec.containers.[name=coordinator].env.[name=KUBECLAW_WORKSPACE_INIT_IMAGE].value"]\n'
  if [ "$MODE" = real ]; then
    printf 'patches:\n  - patch: |-\n      apiVersion: apps/v1\n      kind: Deployment\n      metadata: {name: coordinator}\n'
    printf '      spec:\n        template:\n          spec:\n            containers:\n              - name: coordinator\n'
    printf '                env:\n                  - {name: KUBECLAW_MODEL, value: "%s"}\n' "$MODEL"
  fi
} >"$KDIR/kustomization.yaml"
chmod 600 "$KDIR/kustomization.yaml"

# A MODE SWITCH leaves the other mode's objects behind (apply does not prune): demo -> real would keep fake-llm and its policies
# running, real -> demo the HTTPS egress policy. The previous mode's objects are deleted by name (pinned context) before the apply.
# `down.sh` removes everything; this only handles a switch on the running cluster.
# The non-current mode's objects are ALWAYS deleted (--ignore-not-found), whatever mode is detected in-cluster, so the leftovers of
# a half-applied earlier run are cleaned too.
case "$MODE" in
  real)
    qs_log "removing any demo model (fake-llm) and its policies"
    kcn delete deployment/fake-llm service/fake-llm networkpolicy/quickstart-fake-llm-egress networkpolicy/quickstart-fake-llm-ingress \
      networkpolicy/quickstart-broker-egress-fake-llm --ignore-not-found >/dev/null ;;
  demo)
    qs_log "removing any real-mode HTTPS egress policy"
    kcn delete networkpolicy/quickstart-broker-egress-https --ignore-not-found >/dev/null ;;
esac

qs_log "applying the manifests ($MODE mode)"
kc apply -k "$KDIR"
printf '%s\n' "$MODE" >"$QS_MODE_FILE"
if [ "$BROKER_RESTART" = 1 ]; then
  qs_log "broker-credentials changed: restarting deployment/broker"
  kcn rollout restart deployment/broker
  kcn rollout status deployment/broker --timeout=600s
  rm -f "$BROKER_FLAG"
fi

# ---- 7. wait for the platform ----
for d in postgres broker coordinator; do
  qs_log "waiting for deployment/$d"
  kcn rollout status "deployment/$d" --timeout=600s
done

# ---- 8. the bootstrap pod ----
# One-shot pod of the operator image: seeds the admin, registers the channel, user and binding. The overrides JSON replaces the pod
# spec that `kubectl run` generates, so it states the security context and resources itself. It holds NO secret: DATABASE_URL is
# a secretKeyRef, and the admin password arrives on STDIN from the 0600 file. The image has no entrypoint, so the override names the script.
OVERRIDES="$(cat <<JSON
{"apiVersion":"v1","spec":{
 "restartPolicy":"Never","automountServiceAccountToken":false,
 "securityContext":{"runAsNonRoot":true,"runAsUser":65532,"runAsGroup":65532,"seccompProfile":{"type":"RuntimeDefault"}},
 "containers":[{"name":"qs-bootstrap","image":"$IMG_OPERATOR","imagePullPolicy":"IfNotPresent","command":["/usr/local/bin/quickstart-bootstrap.sh"],"stdin":true,"stdinOnce":true,
  "env":[{"name":"DATABASE_URL","valueFrom":{"secretKeyRef":{"name":"postgres-credentials","key":"database-url"}}},
         {"name":"KUBECLAW_ADMIN_URL","value":"http://coordinator:9002"},{"name":"TMPDIR","value":"/tmp"}],
  "securityContext":{"allowPrivilegeEscalation":false,"readOnlyRootFilesystem":true,"capabilities":{"drop":["ALL"]}},
  "resources":{"requests":{"cpu":"50m","memory":"64Mi"},"limits":{"cpu":"500m","memory":"256Mi"}},
  "volumeMounts":[{"name":"tmp","mountPath":"/tmp"}]}],
 "volumes":[{"name":"tmp","emptyDir":{}}]}}
JSON
)"
qs_log "running the bootstrap pod (admin account, channel, user)"
BOOT_POD=1
kcn delete pod qs-bootstrap --ignore-not-found >/dev/null
BOOT_OUT="$TMP/bootstrap.out"
BOOT_ERR="$TMP/bootstrap.err"
BOOT_LOGS="$TMP/bootstrap.logs"
# No --rm: the pod outlives the attach, so its logs can still be read when the attach stream lost the credential line. The pod is
# deleted below, after the credential is safe.
BOOT_RC=0
kcn run qs-bootstrap -i --restart=Never --pod-running-timeout=5m \
  --labels=kubeclaw.io/postgres-client=true,kubeclaw.io/admin-client=true \
  --image="$IMG_OPERATOR" --image-pull-policy=IfNotPresent --overrides="$OVERRIDES" \
  <"$ADMIN_PW_FILE" >"$BOOT_OUT" 2>"$BOOT_ERR" || BOOT_RC=$?
# kubectl attach may interleave its own messages with the stream: the credential line is found by its prefix only.
parse_cred() { tr -d '\r' <"$1" | sed -n 's/^CHANNEL_CREDENTIAL=\([0-9a-f][0-9a-f]*\)$/\1/p' | head -n1; }
CRED="$(parse_cred "$BOOT_OUT")"
if [ -z "$CRED" ] && kcn get pod qs-bootstrap -o name >/dev/null 2>&1; then
  kcn logs qs-bootstrap >"$BOOT_LOGS" 2>/dev/null || : >"$BOOT_LOGS"
  CRED="$(parse_cred "$BOOT_LOGS")"
fi
CRED_FILE="$QS_STATE/channel-credential"
# The credential is shown ONCE, at creation: store it BEFORE anything is done about a failed exit status. The bootstrap prints it as
# soon as the instance is created, so a later failing step still leaves it here.
STORED_NEW=0
if [ -n "$CRED" ]; then
  printf '%s' "$CRED" >"$CRED_FILE"
  chmod 600 "$CRED_FILE"
  unset CRED
  qs_log "storing the channel credential"
  apply_secret quickstart-channel-credential --from-file=credential="$CRED_FILE"
  STORED_NEW=1
fi
if [ "$BOOT_RC" -ne 0 ]; then
  grep -v 'try pressing enter' "$BOOT_ERR" | grep -v '^CHANNEL_CREDENTIAL=' >&2 || true
  if [ -s "$BOOT_LOGS" ]; then grep -v '^CHANNEL_CREDENTIAL=' "$BOOT_LOGS" >&2 || true; fi
  kcn delete pod qs-bootstrap --ignore-not-found >/dev/null 2>&1 || true
  qs_die "the bootstrap pod failed (above; a minted channel credential was stored first, so run up.sh again). If the admin password in $ADMIN_PW_FILE does not match an existing admin, run down.sh --purge and up.sh again."
fi
grep -v 'try pressing enter' "$BOOT_ERR" >&2 || true
kcn delete pod qs-bootstrap --ignore-not-found >/dev/null
BOOT_POD=0
if [ "$STORED_NEW" = 1 ]; then
  # Skip the kubelet's mount back-off: the pod waited in ContainerCreating for this Secret.
  kcn delete pod -l app=channel-http --ignore-not-found >/dev/null
elif secret_exists quickstart-channel-credential; then
  qs_log "channel credential already stored"
elif [ -s "$CRED_FILE" ]; then
  qs_log "re-creating the channel credential Secret from the state dir"
  apply_secret quickstart-channel-credential --from-file=credential="$CRED_FILE"
  kcn delete pod -l app=channel-http --ignore-not-found >/dev/null
else
  qs_die "the channel instance exists but its credential is neither in the cluster nor in $CRED_FILE (it is shown once, at creation); the channel quick start cannot recover it: run down.sh --purge and up.sh again"
fi
qs_log "waiting for deployment/channel-http"
kcn rollout status deployment/channel-http --timeout=600s

# ---- 9. old images ----
NODE_IMAGES="$(mk image ls 2>/dev/null || true)"
{ grep -E "(^|/)${QS_IMAGE_PREFIX}/[A-Za-z0-9._-]+:qs-[0-9a-f]+\$" <<<"$NODE_IMAGES" || true; } | { grep -v ":$TAG\$" || true; } | while IFS= read -r old; do
  qs_log "removing old node image $old"
  mk image rm "$old" >/dev/null 2>&1 || qs_warn "could not remove $old from the node"
done

MODE_NOTE="demo: an in-cluster FAKE model answers (model id claude-3-5-sonnet-fake); set ANTHROPIC_API_KEY and --model for the real one"
[ "$MODE" = demo ] || MODE_NOTE="real: the Anthropic API through the broker, model $MODEL"
cat <<EOF

kubeclaw quick start is up (profile $QS_PROFILE, namespace $QS_NS, images $TAG).
  mode:   $MODE_NOTE
  chat:   $QS_LIB_DIR/chat.sh "hello"      (no argument: an interactive loop)
  status: $QS_LIB_DIR/status.sh            (--show-admin-password prints the admin password)
  remove: $QS_LIB_DIR/down.sh              (--purge also removes $QS_STATE)
EOF
if [ "$MODE" = demo ]; then
  qs_warn "DEMO MODE: replies come from an in-cluster FAKE model that echoes your message, not from an AI assistant. Set ANTHROPIC_API_KEY and --model for a real one."
fi
