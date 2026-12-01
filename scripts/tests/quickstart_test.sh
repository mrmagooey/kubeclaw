#!/usr/bin/env bash
# scripts/tests/quickstart_test.sh - unit tests of scripts/quickstart/{lib,up,chat,status,down}.sh
# (docs/specs/2026-12-01-v2-selfhost-first-run.md Q12, T2). No cluster, no docker daemon, no minikube: STUB minikube, kubectl, docker
# and curl on PATH log their argv (one line per call) and answer from canned files. The ONE real tool is `kubectl kustomize`
# (offline rendering, no cluster): the stub delegates that subcommand, and `apply -k` renders the generated kustomization with it.
# Runs in a few seconds: `scripts/tests/quickstart_test.sh` (also part of `scripts/ci.sh docs`).
set -uo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../.." && pwd)"
QS="$REPO/scripts/quickstart"
FAILS=0
ok()  { echo "ok   - $1"; }
bad() { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
check() { if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi; } # check DESC EXIT-CODE

REAL_KUBECTL="$(command -v kubectl || true)"
if [ -z "$REAL_KUBECTL" ] || ! "$REAL_KUBECTL" kustomize --help >/dev/null 2>&1; then
  echo "FAIL - the real kubectl is needed for the offline 'kubectl kustomize' render (no cluster is contacted)"; exit 1
fi
T="${QS_TEST_KEEP:-$(mktemp -d)}"; mkdir -p "$T"; [ -n "${QS_TEST_KEEP:-}" ] || trap 'rm -rf "$T"' EXIT
STUBS="$T/bin"; mkdir -p "$STUBS"

# ---------------------------------------------------------------- stubs
# Every stub logs `$*` to $STUB/<tool>.log and reads/writes canned state in $STUB (set per scenario).
cat >"$STUBS/minikube" <<'EOF'
#!/usr/bin/env bash
echo "${*//$'\n'/ }" >>"$STUB/minikube.log"
[ "${1:-}" = -p ] || { echo "stub minikube: no -p first: $*" >&2; exit 97; }
shift 2
case "${1:-}" in
  profile) cat "$STUB/profiles" 2>/dev/null || echo '{"invalid":[],"valid":[]}' ;;
  start) echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles" ;;
  status) [ -f "$STUB/profiles" ] ;;
  image)
    case "${2:-}" in
      ls) cat "$STUB/node_images" 2>/dev/null || true ;;
      load) echo "docker.io/${3:-}" >>"$STUB/node_images" ;;
      rm) : ;;
    esac ;;
  delete) rm -f "$STUB/profiles" ;;
  ssh) exit 0 ;;
esac
EOF
cat >"$STUBS/kubectl" <<'EOF'
#!/usr/bin/env bash
echo "${*//$'\n'/ }" >>"$STUB/kubectl.log"
if [ "${1:-}" = kustomize ]; then exec "$REAL_KUBECTL" "$@"; fi
[ "${1:-}" = --context ] || { echo "stub kubectl: no --context first: $*" >&2; exit 97; }
ctx="$2"; shift 2
[ "${1:-}" = -n ] && shift 2
case "${1:-} ${2:-}" in
  "apply -f") n=$(ls "$STUB"/stdin.* 2>/dev/null | wc -l); cat >"$STUB/stdin.$n" ;;
  "apply -k") "$REAL_KUBECTL" kustomize "$3" >"$STUB/applied.yaml" ;;
  "get secret") grep -qx "$3" "$STUB/secrets" 2>/dev/null ;;
  "get configmap")
    case "$*" in
      *jsonpath*) cat "$STUB/mode_cm" 2>/dev/null ;;
      *) [ -f "$STUB/marker_cm" ] && echo configmap/kubeclaw-quickstart ;;
    esac ;;
  "get deployment") cat "$STUB/deployments" 2>/dev/null ;;
  "create secret")
    name="$4"; echo "$name" >>"$STUB/secrets"
    echo "apiVersion: v1"; echo "kind: Secret"; echo "metadata: {name: $name}"
    for a in "$@"; do case "$a" in --from-file=*) kp="${a#--from-file=}"; k="${kp%%=*}"; cat "${kp#*=}" >"$STUB/secret-$name-$k";; esac; done ;;
  "run qs-bootstrap") cat >"$STUB/bootstrap.stdin"; [ -f "$STUB/no_cred" ] || { echo "Waiting for pod"; echo "CHANNEL_CREDENTIAL=$(cat "$STUB/cred")"; } ;;
  "port-forward --address") echo $$ >>"$STUB/pf.pids"; echo "Forwarding from 127.0.0.1:41234 -> ${5#:}"; exec sleep 600 ;;
esac
EOF
cat >"$STUBS/docker" <<'EOF'
#!/usr/bin/env bash
echo "${*//$'\n'/ }" >>"$STUB/docker.log"
case "${1:-}" in
  info|buildx|start|rm) exit 0 ;;
  image) grep -qx "$3" "$STUB/docker_images" 2>/dev/null ;;
  build) while [ $# -gt 0 ]; do [ "$1" = -t ] && echo "$2" >>"$STUB/docker_images"; shift; done ;;
  create) echo cid ;;
  cp) printf 'KEYRING-SECRET-CONTENT' >"$3" ;;
esac
EOF
cat >"$STUBS/curl" <<'EOF'
#!/usr/bin/env bash
echo "$*" >>"$STUB/curl.log"
case "$*" in
  *readyz*) printf '200' ;;
  *) cat >"$STUB/curl.stdin"
     if [ -f "$STUB/curl.turn-error" ]; then
       printf 'data: {"done":true,"text":"Error { code: \\"turn_error\\", message: \\"boom\\" }"}\n\n'
     else
       printf 'event: typing\ndata: {"typing":true}\n\ndata: {"delta":"hel"}\n\ndata: {"done":true,"text":"reply: hello back"}\n\n'
     fi ;;
esac
EOF
chmod +x "$STUBS"/*

# scenario NAME: a fresh $STUB dir, state dir and logs; sets the env the scripts see.
scenario() {
  export STUB="$T/$1"; mkdir -p "$STUB"
  export REAL_KUBECTL
  export KUBECLAW_QUICKSTART_HOME="$T/$1/state"
  export HOME="$T/$1/home"; mkdir -p "$HOME"
  export PATH="$STUBS:$PATH_ORIG"
  echo cafe0123456789abcdef >"$STUB/cred"
  unset ANTHROPIC_API_KEY
}
PATH_ORIG="$PATH"

# every logged argv of a tool is checked against a rule
all_lines_match() { # all_lines_match FILE REGEX
  [ -s "$1" ] && ! grep -Ev -- "$2" "$1" | grep -q .
}

# ---------------------------------------------------------------- argument parsing
scenario args
ANTHROPIC_API_KEY=sk-ant-ARGS bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 2 ] && grep -q -- '--model' "$STUB/err"; check "up.sh refuses ANTHROPIC_API_KEY without --model (exit 2)" $?
[ ! -e "$STUB/minikube.log" ] && [ ! -e "$STUB/docker.log" ]; check "  ...before any minikube or docker call" $?
bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 2 ] && grep -q 'only applies to real mode' "$STUB/err"; check "up.sh refuses --model without ANTHROPIC_API_KEY (exit 2)" $?
ANTHROPIC_API_KEY=k bash "$QS/up.sh" --model 'a b;c' >/dev/null 2>&1; [ $? = 2 ]; check "up.sh refuses a model id with odd characters" $?
bash "$QS/up.sh" --bogus >/dev/null 2>&1; [ $? = 2 ]; check "up.sh refuses an unknown flag" $?
bash "$QS/up.sh" --help 2>&1 | grep -q -- '--model'; check "up.sh --help documents --model" $?
for s in chat status down; do bash "$QS/$s.sh" --help >/dev/null 2>&1; check "$s.sh --help exits 0" $?; done

# ---------------------------------------------------------------- the content tag (real git, a scratch repository)
R="$T/repo"; mkdir -p "$R"
git -C "$R" init -q . && git -C "$R" -c user.email=t@t -c user.name=t commit -q --allow-empty -m init
echo one >"$R/a.txt"; git -C "$R" add a.txt; git -C "$R" -c user.email=t@t -c user.name=t commit -q -m a
echo '*.log' >"$R/.gitignore"; git -C "$R" add .gitignore; git -C "$R" -c user.email=t@t -c user.name=t commit -q -m ig
tag() { ( export KUBECLAW_QUICKSTART_REPO="$R" KUBECLAW_QUICKSTART_HOME="$T/tagstate" HOME="$T/taghome"; source "$QS/lib.sh"; qs_content_tag "${1:-release}" ); }
T1="$(tag)"; T2="$(tag)"
[[ "$T1" =~ ^qs-[0-9a-f]{12}$ ]]; check "the content tag has the shape qs-<12 hex> ($T1)" $?
[ "$T1" = "$T2" ]; check "the content tag is stable for an unchanged tree" $?
echo two >>"$R/a.txt"; T3="$(tag)"
[ "$T3" != "$T1" ]; check "the content tag changes when a tracked file changes" $?
git -C "$R" checkout -q a.txt; [ "$(tag)" = "$T1" ]; check "  ...and returns when the change is reverted" $?
echo new >"$R/new.txt"; T4="$(tag)"
[ "$T4" != "$T1" ]; check "the content tag changes when an untracked file is added" $?
echo newer >"$R/new.txt"; [ "$(tag)" != "$T4" ]; check "  ...and when its contents change" $?
rm "$R/new.txt"; echo junk >"$R/x.log"; [ "$(tag)" = "$T1" ]; check "an ignored file does not change the tag" $?
rm "$R/x.log"; git -C "$R" -c user.email=t@t -c user.name=t commit -q --allow-empty -m more; [ "$(tag)" != "$T1" ]; check "a new commit changes the tag" $?
[ "$(tag e2e)" != "$(tag release)" ]; check "the cargo profile is part of the tag" $?

# ---------------------------------------------------------------- up.sh, demo mode, first run
scenario demo
bash "$QS/up.sh" >"$STUB/out" 2>"$STUB/err"; rc=$?
check "up.sh (demo) succeeds on a fresh host" "$rc"; [ "$rc" = 0 ] || sed 's/^/    /' "$STUB/err" | tail -15
grep -q -- 'start --driver=docker --container-runtime=docker --cni=cilium --keep-context --cpus=4 --memory=8192' "$STUB/minikube.log"; check "the profile is created with docker driver, Cilium and the default 4 CPU / 8192 MiB" $?
[ "$(stat -c %a "$KUBECLAW_QUICKSTART_HOME")" = 700 ]; check "the state dir is 0700" $?
[ "$(stat -c %a "$KUBECLAW_QUICKSTART_HOME/admin-password")" = 600 ] && [ "$(stat -c %a "$KUBECLAW_QUICKSTART_HOME/channel-credential")" = 600 ]; check "the admin password and channel credential files are 0600" $?
grep -qx 'profile=kubeclaw-quickstart' "$KUBECLAW_QUICKSTART_HOME/profile.marker"; check "up.sh writes the ownership marker for the profile it created" $?
all_lines_match "$STUB/minikube.log" '^-p kubeclaw-quickstart '; check "every minikube call carries -p kubeclaw-quickstart" $?
all_lines_match "$STUB/kubectl.log" '^(--context kubeclaw-quickstart |kustomize )'; check "every kubectl call carries --context kubeclaw-quickstart (kustomize renders offline)" $?
! grep -q -- '--context' <(grep '^kustomize ' "$STUB/kubectl.log"); check "  ...and the offline renders never name a cluster" $?
grep -c 'build ' "$STUB/docker.log" | grep -qx 5; check "five images are built in demo mode" $?
for t in broker coordinator fake-llm operator; do grep -Eq -- "--target $t( |\$)" "$STUB/docker.log"; check "  docker build --target $t" $?; done
grep -q -- '-f '"$REPO"'/reference/channel-http/Dockerfile' "$STUB/docker.log"; check "  channel-http is built from reference/channel-http/Dockerfile" $?
grep -q 'KUBECLAW_E2E_CARGO_PROFILE=release' "$STUB/docker.log"; check "the cargo profile defaults to release" $?
[ "$(grep -c 'image load' "$STUB/minikube.log")" = 5 ]; check "five images are loaded into the node" $?
grep -q 'create --name qs-keyring-' "$STUB/docker.log" && grep -q 'init-keyring /tmp/keyring.json' "$STUB/docker.log"; check "the keyring is generated from the broker image (docker create)" $?
TAG="$(grep -o 'kubeclaw-qs/broker:qs-[0-9a-f]*' "$STUB/docker.log" | head -1 | sed 's/.*://')"
K="$KUBECLAW_QUICKSTART_HOME/kustomize/kustomization.yaml"
[[ "$TAG" =~ ^qs-[0-9a-f]{12}$ ]] && grep -q "newTag: $TAG" "$K"; check "the generated kustomization uses the content tag ($TAG)" $?
grep -Eq '^  - \.\./' "$K" && ! grep -Eq '^  - /' "$K"; check "the generated kustomization references the overlay and component by RELATIVE paths" $?
[ "$(grep -c 'newName: kubeclaw-qs/' "$K")" = 4 ] && grep -q 'quickstart-demo' "$K" && ! grep -q 'quickstart-real\|KUBECLAW_MODEL' "$K"; check "the generated kustomization: four images, the demo component, no model patch" $?
[ -s "$STUB/applied.yaml" ] && ! grep -q 'REGISTRY/' "$STUB/applied.yaml" && grep -q "image: kubeclaw-qs/coordinator:$TAG" "$STUB/applied.yaml"; check "kubectl kustomize renders it: no REGISTRY/ placeholder, the coordinator image is ours" $?
grep -q "KUBECLAW_WORKSPACE_INIT_IMAGE" -A1 "$STUB/applied.yaml" && grep -A1 'KUBECLAW_WORKSPACE_INIT_IMAGE' "$STUB/applied.yaml" | grep -q "value: kubeclaw-qs/coordinator:$TAG"; check "the workspace-init image is replaced with the coordinator image" $?
grep -q 'name: fake-llm' "$STUB/applied.yaml" && ! grep -q 'KUBECLAW_OIDC_ISSUER' "$STUB/applied.yaml"; check "the render has fake-llm and no OIDC wiring" $?
python3 -I - "$STUB/applied.yaml" <<'PY'; check "every namespaced object renders into namespace kubeclaw (the mode component's too)" $?
import sys, re
cluster_scoped = {"Namespace", "ClusterRole", "ClusterRoleBinding", "CustomResourceDefinition"}
bad = []
for doc in open(sys.argv[1]).read().split("\n---\n"):
    kind = re.search(r"^kind: (\S+)", doc, re.M)
    name = re.search(r"^  name: (\S+)", doc, re.M)
    if not kind or kind.group(1) in cluster_scoped:
        continue
    if not re.search(r"^  namespace: kubeclaw$", doc, re.M):
        bad.append(f"{kind.group(1)}/{name.group(1) if name else '?'}")
if bad:
    print("    not in kubeclaw:", ", ".join(bad)); sys.exit(1)
PY
grep -q 'delete pod qs-bootstrap' "$STUB/kubectl.log" && grep -q -- 'run qs-bootstrap --rm -i --restart=Never' "$STUB/kubectl.log"; check "the bootstrap pod is run with kubectl run --rm -i --restart=Never" $?
grep -q 'kubeclaw.io/postgres-client=true,kubeclaw.io/admin-client=true' "$STUB/kubectl.log"; check "  with the postgres-client and admin-client labels" $?
OV="$(grep -o -- '--overrides=.*' "$STUB/kubectl.log" | head -1 | sed 's/^--overrides=//')"
printf '%s' "$OV" | python3 -I -c 'import json,sys; j=json.load(sys.stdin); c=j["spec"]["containers"][0]; assert c["securityContext"]["readOnlyRootFilesystem"]; assert c["resources"]["limits"]; assert c["env"][0]["valueFrom"]["secretKeyRef"]["key"]=="database-url"; assert c["imagePullPolicy"]=="IfNotPresent"'
check "  the overrides JSON is valid, with a secretKeyRef, a security context and resources" $?
[ "$(cat "$STUB/bootstrap.stdin")" = "$(cat "$KUBECLAW_QUICKSTART_HOME/admin-password")" ]; check "  the admin password reaches the pod on STDIN" $?
[ "$(cat "$STUB/secret-quickstart-channel-credential-credential")" = cafe0123456789abcdef ]; check "the CHANNEL_CREDENTIAL line is parsed into the quickstart-channel-credential Secret (key credential)" $?
grep -q 'delete pod -l app=channel-http' "$STUB/kubectl.log"; check "the channel-http pod is deleted to skip the mount back-off" $?
for d in postgres broker coordinator channel-http; do grep -q "rollout status deployment/$d" "$STUB/kubectl.log"; check "  waits for deployment/$d" $?; done
grep -q 'daemonset/cilium' "$STUB/kubectl.log" && grep -q ' ssh ' "$STUB/minikube.log"; check "Cilium is awaited and the kernel-compat probe runs through minikube ssh" $?
for k in password database-url; do [ -f "$STUB/secret-postgres-credentials-$k" ]; check "  postgres-credentials has the key $k" $?; done
PGPW="$(cat "$STUB/secret-postgres-credentials-password")"
[ "$(cat "$STUB/secret-postgres-credentials-database-url")" = "postgres://kubeclaw:$PGPW@postgres.kubeclaw.svc.cluster.local:5432/kubeclaw" ]; check "  database-url is built from the same password and the fully qualified Service name (the pinned DNS has no search domains)" $?
[ -f "$STUB/secret-broker-signing-key-keyring.json" ] && [ -s "$STUB/secret-broker-signing-key-keyring.json" ]; check "  broker-signing-key has the key keyring.json" $?
grep -qx broker-credentials "$STUB/secrets" && [ ! -e "$STUB/secret-broker-credentials-anthropic-api-key" ]; check "  demo mode makes an empty broker-credentials Secret" $?
grep -q 'demo' "$STUB/out" && grep -q 'chat.sh' "$STUB/out" && grep -q 'status.sh' "$STUB/out"; check "up.sh prints the mode, how to chat and the status command" $?

# no secret value in any argv, stdin of apply aside
ADMINPW="$(cat "$KUBECLAW_QUICKSTART_HOME/admin-password")"
leaks=0
for v in "$ADMINPW" "$PGPW" KEYRING-SECRET-CONTENT cafe0123456789abcdef; do
  for f in "$STUB/kubectl.log" "$STUB/docker.log" "$STUB/minikube.log"; do grep -qF -- "$v" "$f" && { echo "    leaked into $f: $v" | cut -c1-80; leaks=1; }; done
done
[ "$leaks" = 0 ]; check "no admin password, postgres password, keyring or channel credential appears in any stubbed argv (incl. --overrides)" $?
grep -rqF "$ADMINPW" "$STUB/stdin."* 2>/dev/null; [ $? -ne 0 ]; check "  nor in a Secret manifest piped to kubectl apply (values come from files)" $?

# ---------------------------------------------------------------- up.sh, second run: idempotent
: >"$STUB/kubectl.log"; : >"$STUB/docker.log"; : >"$STUB/minikube.log"; echo 1 >"$STUB/no_cred"
bash "$QS/up.sh" >"$STUB/out2" 2>"$STUB/err2"; rc=$?
check "a second up.sh run succeeds" "$rc"
! grep -q 'build \|create ' "$STUB/docker.log"; check "  it builds nothing and generates no keyring (tags and Secret exist)" $?
! grep -qE '^-p kubeclaw-quickstart (start|image load)' "$STUB/minikube.log"; check "  it loads nothing and does not recreate the profile" $?
grep -q 'apply -k' "$STUB/kubectl.log"; check "  it re-applies the manifests" $?
! grep -q 'create secret generic postgres-credentials\|create secret generic broker-signing-key' "$STUB/kubectl.log"; check "  it neither rotates the Postgres password nor the keyring" $?
grep -q 'create secret generic quickstart-channel-credential' "$STUB/kubectl.log"; [ $? -ne 0 ]; check "  with no new credential it leaves the channel credential Secret alone" $?

# ---------------------------------------------------------------- keyring skipped when the Secret exists (fresh cluster state, Secret present)
scenario keyring
echo broker-signing-key >"$STUB/secrets"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
check "up.sh succeeds with an existing broker-signing-key Secret" "$rc"
! grep -q 'create --name' "$STUB/docker.log"; check "keyring generation is skipped when the broker-signing-key Secret exists" $?
[ ! -e "$STUB/secret-broker-signing-key-keyring.json" ]; check "  and the Secret is not re-applied" $?

# ---------------------------------------------------------------- real mode
scenario real
APIKEY="sk-ant-REALKEY-0123456789"
ANTHROPIC_API_KEY="$APIKEY" bash "$QS/up.sh" --model claude-test-model >"$STUB/out" 2>"$STUB/err"; rc=$?
check "up.sh (real) succeeds" "$rc"; [ "$rc" = 0 ] || sed 's/^/    /' "$STUB/err" | tail -15
K="$KUBECLAW_QUICKSTART_HOME/kustomize/kustomization.yaml"
grep -q 'quickstart-real' "$K" && grep -q 'KUBECLAW_MODEL, value: claude-test-model' "$K" && ! grep -q 'quickstart-demo' "$K"; check "real mode: the real component and the KUBECLAW_MODEL patch" $?
grep -A1 'name: KUBECLAW_MODEL' "$STUB/applied.yaml" | grep -q 'value: claude-test-model' && grep -q 'quickstart-broker-egress-https' "$STUB/applied.yaml" && ! grep -q 'REGISTRY/' "$STUB/applied.yaml"; check "  it renders with the model id and the HTTPS egress policy" $?
[ "$(grep -c 'build ' "$STUB/docker.log")" = 4 ] && ! grep -q -- '--target fake-llm' "$STUB/docker.log"; check "  fake-llm is not built in real mode" $?
[ "$(cat "$STUB/secret-broker-credentials-anthropic-api-key")" = "$APIKEY" ]; check "  the API key is written into broker-credentials key anthropic-api-key" $?
leaks=0; for f in "$STUB/kubectl.log" "$STUB/docker.log" "$STUB/minikube.log" "$STUB/out" "$STUB/err"; do grep -qF -- "$APIKEY" "$f" && leaks=1; done
[ "$leaks" = 0 ]; check "  the API key appears in no argv and not in the output" $?
grep -qF "$APIKEY" "$STUB"/stdin.* 2>/dev/null; [ $? -ne 0 ]; check "  nor in a manifest piped to kubectl apply" $?
KUBECLAW_QUICKSTART_CARGO_PROFILE=e2e ANTHROPIC_API_KEY=k bash "$QS/up.sh" --model m >/dev/null 2>&1
grep -q 'KUBECLAW_E2E_CARGO_PROFILE=e2e' "$STUB/docker.log"; check "KUBECLAW_QUICKSTART_CARGO_PROFILE overrides the cargo profile" $?

# ---------------------------------------------------------------- foreign profile
scenario foreign
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && grep -q 'REFUSING' "$STUB/err"; check "up.sh refuses a pre-existing profile without the marker" $?
! grep -qE '^-p kubeclaw-quickstart (start|delete|image load)' "$STUB/minikube.log" && ! grep -qE 'apply|create' "$STUB/kubectl.log" && ! grep -qs 'build ' "$STUB/docker.log"; check "  and changes nothing (no start, delete, load, apply or build)" $?
bash "$QS/down.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && grep -q 'REFUSING' "$STUB/err"; check "down.sh refuses the foreign profile" $?
! grep -q 'delete' "$STUB/minikube.log"; check "  and never runs minikube delete" $?
bash "$QS/down.sh" --purge >/dev/null 2>&1; [ $? = 1 ]; check "down.sh --purge refuses it too" $?
bash "$QS/status.sh" >/dev/null 2>&1; [ $? = 1 ]; check "status.sh refuses it too" $?

# an owned profile: by the state-dir marker, and by the cluster ConfigMap when the state dir is lost
scenario owned
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"; touch "$STUB/marker_cm"
bash "$QS/down.sh" >/dev/null 2>"$STUB/err"; rc=$?
check "down.sh deletes a profile that carries the cluster marker ConfigMap (state dir lost)" "$rc"
grep -q '^-p kubeclaw-quickstart delete$' "$STUB/minikube.log"; check "  with minikube -p kubeclaw-quickstart delete only" $?
[ "$(grep -c '^-p kubeclaw-quickstart delete' "$STUB/minikube.log")" = 1 ] && ! grep -v '^-p kubeclaw-quickstart ' "$STUB/minikube.log" | grep -q .; check "  and no other profile is named" $?
scenario owned2
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"; mkdir -p "$KUBECLAW_QUICKSTART_HOME"; printf 'profile=kubeclaw-quickstart\n' >"$KUBECLAW_QUICKSTART_HOME/profile.marker"
echo secret >"$KUBECLAW_QUICKSTART_HOME/admin-password"
bash "$QS/down.sh" >/dev/null 2>&1; rc=$?
check "down.sh deletes a profile that carries the state-dir marker" "$rc"
[ -e "$KUBECLAW_QUICKSTART_HOME/admin-password" ] && [ ! -e "$KUBECLAW_QUICKSTART_HOME/profile.marker" ]; check "  keeps the state dir (without the marker)" $?
bash "$QS/down.sh" --purge >/dev/null 2>&1; rc=$?
[ "$rc" = 0 ] && [ ! -e "$KUBECLAW_QUICKSTART_HOME" ]; check "down.sh --purge removes the state dir" $?
scenario purge-guard
mkdir -p "$T/purge-guard/other"; echo x >"$T/purge-guard/other/file"
KUBECLAW_QUICKSTART_HOME="$T/purge-guard/other" bash "$QS/down.sh" --purge >/dev/null 2>&1; rc=$?
[ "$rc" != 0 ] && [ -e "$T/purge-guard/other/file" ]; check "down.sh --purge refuses a directory that does not look like a state dir" $?

# ---------------------------------------------------------------- status.sh
scenario status
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"; mkdir -p "$KUBECLAW_QUICKSTART_HOME"; printf 'profile=kubeclaw-quickstart\n' >"$KUBECLAW_QUICKSTART_HOME/profile.marker"
echo demo >"$STUB/mode_cm"; echo 'adminpw-VISIBLE' >"$KUBECLAW_QUICKSTART_HOME/admin-password"
printf 'postgres 1 1\ncoordinator 1 1\nbroker 1 1\n' >"$STUB/deployments"
bash "$QS/status.sh" >"$STUB/out" 2>"$STUB/err"; rc=$?
check "status.sh is healthy when every Deployment is ready and /readyz is 200" "$rc"
grep -q 'mode:.*demo' "$STUB/out" && grep -q 'readyz: 200' "$STUB/out" && grep -q 'chat.sh' "$STUB/out"; check "  it prints the mode, /readyz and how to chat" $?
! grep -q 'adminpw-VISIBLE' "$STUB/out"; check "  it does not print the admin password by default" $?
bash "$QS/status.sh" --show-admin-password 2>/dev/null | grep -q 'adminpw-VISIBLE'; check "  --show-admin-password prints it" $?
all_lines_match "$STUB/kubectl.log" '^--context kubeclaw-quickstart '; check "  status.sh's kubectl calls are all pinned to the context" $?
printf 'postgres 1 1\ncoordinator 1\n' >"$STUB/deployments"
bash "$QS/status.sh" >"$STUB/out" 2>/dev/null; rc=$?
[ "$rc" = 1 ] && grep -q 'DOWN  coordinator' "$STUB/out"; check "status.sh exits 1 and names a Deployment that is not ready" $?
sleep 0.3; for p in $(cat "$STUB/pf.pids"); do ! kill -0 "$p" 2>/dev/null; done; check "  and its port-forward is stopped" $?

# ---------------------------------------------------------------- chat.sh
scenario chat
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"
bash "$QS/chat.sh" 'hello "quoted" there' >"$STUB/out" 2>"$STUB/err"; rc=$?
check "chat.sh with an argument succeeds" "$rc"
[ "$(cat "$STUB/out")" = "reply: hello back" ]; check "  it prints the final reply text" $?
grep -q -- '--address 127.0.0.1 svc/channel-http :8081' "$STUB/kubectl.log"; check "  the port-forward targets svc/channel-http bound to 127.0.0.1" $?
grep -q 'http://127.0.0.1:41234/message' "$STUB/curl.log"; check "  it posts to /message on the forwarded 127.0.0.1 port" $?
python3 -I -c 'import json,sys; j=json.load(open(sys.argv[1])); assert j["user"]=="me" and j["conversation"]=="me" and j["text"]=="hello \"quoted\" there" and j["idempotency_key"]' "$STUB/curl.stdin"; check "  the body carries user/conversation me, the text and an idempotency key (on stdin)" $?
! grep -q 'quoted' "$STUB/curl.log"; check "  the message text is in no curl argv" $?
sleep 0.3; for p in $(cat "$STUB/pf.pids"); do ! kill -0 "$p" 2>/dev/null; done; check "chat.sh kills its port-forward on exit" $?
all_lines_match "$STUB/kubectl.log" '^--context kubeclaw-quickstart '; check "  chat.sh's kubectl calls are pinned to the context" $?
: >"$STUB/pf.pids"
touch "$STUB/curl.turn-error"
bash "$QS/chat.sh" 'hi' >"$STUB/out" 2>"$STUB/err"; rc=$?
rm -f "$STUB/curl.turn-error"
[ "$rc" = 1 ] && [ ! -s "$STUB/out" ] && grep -q 'the turn failed' "$STUB/err"; check "chat.sh exits 1 and prints to stderr when the turn failed" $?
printf 'first\n\nsecond\nexit\n' | bash "$QS/chat.sh" >"$STUB/out" 2>/dev/null; rc=$?
[ "$rc" = 0 ] && [ "$(grep -c '^reply: hello back$' "$STUB/out")" = 2 ]; check "chat.sh with no argument loops over lines (two messages, empty line skipped, exit ends)" $?
sleep 0.3; for p in $(cat "$STUB/pf.pids"); do ! kill -0 "$p" 2>/dev/null; done; check "  the interactive loop also kills its port-forward" $?
: >"$STUB/pf.pids"
bash "$QS/chat.sh" a b >/dev/null 2>&1; [ $? = 2 ]; check "chat.sh refuses more than one argument" $?
# killed mid-run: the trap still stops the port-forward
cat >"$STUBS/curl" <<'EOF'
#!/usr/bin/env bash
sleep 30
EOF
bash "$QS/chat.sh" slow >/dev/null 2>&1 & cpid=$!
for _ in $(seq 1 50); do [ -s "$STUB/pf.pids" ] && break; sleep 0.1; done
kill -TERM "$cpid" 2>/dev/null; wait "$cpid" 2>/dev/null; sleep 0.5
for p in $(cat "$STUB/pf.pids"); do ! kill -0 "$p" 2>/dev/null; done; check "chat.sh killed by SIGTERM still stops its port-forward" $?
pkill -f 'sleep 30' 2>/dev/null || true

# ---------------------------------------------------------------- syntax
for f in "$QS"/*.sh "$SCRIPT_DIR/quickstart_test.sh"; do bash -n "$f"; check "bash -n $(basename "$f")" $?; done

echo
if [ "$FAILS" = 0 ]; then echo "quickstart_test.sh: all ok"; else echo "quickstart_test.sh: $FAILS FAILED"; exit 1; fi
