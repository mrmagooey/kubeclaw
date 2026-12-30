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
  profile) if [ -f "$STUB/profile_fail" ]; then echo "minikube: exec: docker: boom" >&2; exit 1; fi
           cat "$STUB/profiles" 2>/dev/null || echo '{"invalid":[],"valid":[]}' ;;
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
  "apply -f") n=$(ls "$STUB"/stdin.* 2>/dev/null | wc -l); cat >"$STUB/stdin.$n"
              if [ -f "$STUB/apply_fail_cred" ] && grep -q 'quickstart-channel-credential' "$STUB/stdin.$n"; then echo "apply failed" >&2; exit 1; fi ;;
  "rollout restart") [ -f "$STUB/restart_fail" ] && { echo "restart failed" >&2; exit 1; }; exit 0 ;;
  "apply -k") "$REAL_KUBECTL" kustomize "$3" >"$STUB/applied.yaml" ;;
  "get secret")
    if [ -f "$STUB/secret_get_error" ]; then echo 'Error from server (Forbidden): secrets "x" is forbidden: User cannot get resource' >&2; exit 1; fi
    if ! grep -qx "$3" "$STUB/secrets" 2>/dev/null; then echo "Error from server (NotFound): secrets \"$3\" not found" >&2; exit 1; fi
    case "$*" in *jsonpath*) if [ -f "$STUB/secret-$3-anthropic-api-key" ]; then base64 <"$STUB/secret-$3-anthropic-api-key" | tr -d '\n'; fi ;; esac ;;
  "get pod") [ -f "$STUB/pod_exists" ] ;;
  "logs qs-bootstrap") cat "$STUB/pod_logs" 2>/dev/null ;;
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
  "run qs-bootstrap") cat >"$STUB/bootstrap.stdin"; [ -f "$STUB/no_cred" ] || { echo "Waiting for pod"; echo "CHANNEL_CREDENTIAL=$(cat "$STUB/cred")"; }
                      [ -f "$STUB/boot_fail" ] && { echo "boom in a later step" >&2; exit 1; }; exit 0 ;;
  "port-forward --address") [ -f "$STUB/pf_fail" ] && { echo "error: unable to forward port: pod not found" >&2; exit 1; }
                            echo $$ >>"$STUB/pf.pids"; echo "Forwarding from 127.0.0.1:41234 -> ${5#:}"; exec sleep 600 ;;
esac
EOF
cat >"$STUBS/docker" <<'EOF'
#!/usr/bin/env bash
echo "${*//$'\n'/ }" >>"$STUB/docker.log"
case "${1:-}" in
  start) [ -f "$STUB/docker_start_fail" ] && exit 1; exit 0 ;;
  info|buildx|rm) exit 0 ;;
  image) grep -qx "$3" "$STUB/docker_images" 2>/dev/null ;;
  build) while [ $# -gt 0 ]; do [ "$1" = -t ] && echo "$2" >>"$STUB/docker_images"; shift; done ;;
  create) echo cid ;;
  cp) [ -f "$STUB/docker_cp_fail" ] && exit 1; printf 'KEYRING-SECRET-CONTENT' >"$3" ;;
esac
EOF
cat >"$STUBS/curl" <<'EOF'
#!/usr/bin/env bash
echo "$*" >>"$STUB/curl.log"
case "$*" in
  *readyz*) printf '200' ;;
  *) cat >"$STUB/curl.stdin"
     if [ -f "$STUB/curl.http_code" ]; then
       # a non-2xx answer: the body, then (curl -w '\n%{http_code}') the status
       printf 'adapter said: no\n'; printf '\n%s' "$(cat "$STUB/curl.http_code")"; exit 0
     fi
     if [ -f "$STUB/curl.turn-error" ]; then
       printf 'data: {"done":true,"text":"Error { code: \\"turn_error\\", message: \\"boom\\" }"}\n\n'
     else
       printf 'event: typing\ndata: {"typing":true}\n\ndata: {"delta":"hel"}\n\ndata: {"done":true,"text":"reply: hello back"}\n\n'
     fi
     case "$*" in *http_code*) printf '\n200' ;; esac ;;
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

# perm PATH: the octal permission bits (portable: no GNU-only `stat -c`).
perm() { python3 -I -c 'import os,sys; print(oct(os.stat(sys.argv[1]).st_mode & 0o777)[2:])' "$1"; }
# wait_gone PIDFILE: every pid listed is gone within 10 s (bounded polling, no fixed sleeps).
wait_gone() {
  local i p alive
  for i in $(seq 1 100); do
    alive=0
    for p in $(cat "$1" 2>/dev/null); do kill -0 "$p" 2>/dev/null && alive=1; done
    [ "$alive" = 0 ] && return 0
    sleep 0.1
  done
  return 1
}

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
[ "$(perm "$KUBECLAW_QUICKSTART_HOME")" = 700 ]; check "the state dir is 0700" $?
[ "$(perm "$KUBECLAW_QUICKSTART_HOME/admin-password")" = 600 ] && [ "$(perm "$KUBECLAW_QUICKSTART_HOME/channel-credential")" = 600 ]; check "the admin password and channel credential files are 0600" $?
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
grep -q 'delete pod qs-bootstrap' "$STUB/kubectl.log" && grep -q -- 'run qs-bootstrap -i --restart=Never' "$STUB/kubectl.log" && ! grep -q -- 'run qs-bootstrap.* --rm' "$STUB/kubectl.log"; check "the bootstrap pod is run with kubectl run -i --restart=Never, without --rm (its logs stay readable)" $?
[ "$(grep -c 'delete pod qs-bootstrap' "$STUB/kubectl.log")" -ge 2 ]; check "  and it is deleted after the credential is stored" $?
[ -f "$KUBECLAW_QUICKSTART_HOME/.kubeclaw-quickstart-state" ]; check "qs_state_init writes the purge sentinel" $?
grep -q 'WARNING: DEMO MODE' "$STUB/err"; check "demo mode ends with a separate WARNING line on stderr" $?
[ "$(tail -n1 "$STUB/err" | grep -c 'WARNING: DEMO MODE')" = 1 ]; check "  as the last line" $?
! ls "$KUBECLAW_QUICKSTART_HOME"/tmp.* "$KUBECLAW_QUICKSTART_HOME"/kzcheck.* >/dev/null 2>&1; check "up.sh leaves no tmp or kzcheck directory in the state dir" $?
grep -q 'kubeclaw.io/postgres-client=true,kubeclaw.io/admin-client=true' "$STUB/kubectl.log"; check "  with the postgres-client and admin-client labels" $?
OV="$(grep -o -- '--overrides=.*' "$STUB/kubectl.log" | head -1 | sed 's/^--overrides=//')"
printf '%s' "$OV" | python3 -I -c 'import json,sys; j=json.load(sys.stdin); c=j["spec"]["containers"][0]; assert c["securityContext"]["readOnlyRootFilesystem"]; assert c["resources"]["limits"]; assert c["env"][0]["valueFrom"]["secretKeyRef"]["key"]=="database-url"; assert c["imagePullPolicy"]=="IfNotPresent"'
check "  the overrides JSON is valid, with a secretKeyRef, a security context and resources" $?
printf '%s' "$OV" | python3 -I -c 'import json,sys; j=json.load(sys.stdin); c=j["spec"]["containers"][0]; assert c["command"]==["/usr/local/bin/quickstart-bootstrap.sh"]'
check "  the overrides name the bootstrap script as the container command (the image has no entrypoint)" $?
[ "$(cat "$STUB/bootstrap.stdin")" = "$(cat "$KUBECLAW_QUICKSTART_HOME/admin-password")" ]; check "  the admin password reaches the pod on STDIN" $?
[ "$(cat "$STUB/secret-quickstart-channel-credential-credential")" = cafe0123456789abcdef ]; check "the CHANNEL_CREDENTIAL line is parsed into the quickstart-channel-credential Secret (key credential)" $?
grep -q 'delete pod -l app=channel-http' "$STUB/kubectl.log"; check "the channel-http pod is deleted to skip the mount back-off" $?
for d in postgres broker coordinator channel-http; do grep -q "rollout status deployment/$d" "$STUB/kubectl.log"; check "  waits for deployment/$d" $?; done
grep -q 'daemonset/cilium' "$STUB/kubectl.log" && grep -q ' ssh ' "$STUB/minikube.log"; check "Cilium is awaited and the kernel-compat probe runs through minikube ssh" $?
for f in "$QS/up.sh" "$REPO/scripts/chart/e2e-lib.sh"; do
  grep -q 'KUBECLAW_E2E_COORDINATOR_REPLICAS=1 "[^"]*/e2e/cilium-kernel-compat.sh"' "$f"
  check "  $(basename "$f") pins the replica count to 1, so a leftover KUBECLAW_E2E_COORDINATOR_REPLICAS cannot make the statistic check refuse" $?
done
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
grep -q 'quickstart-real' "$K" && grep -q 'KUBECLAW_MODEL, value: "claude-test-model"' "$K" && ! grep -q 'quickstart-demo' "$K"; check "real mode: the real component and the KUBECLAW_MODEL patch" $?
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
: >"$KUBECLAW_QUICKSTART_HOME/broker-restart-pending"
touch "$KUBECLAW_QUICKSTART_HOME/.kubeclaw-quickstart-state"
bash "$QS/down.sh" >/dev/null 2>&1; rc=$?
check "down.sh deletes a profile that carries the state-dir marker" "$rc"
[ -e "$KUBECLAW_QUICKSTART_HOME/admin-password" ] && [ ! -e "$KUBECLAW_QUICKSTART_HOME/profile.marker" ]; check "  keeps the state dir (without the marker)" $?
[ ! -e "$KUBECLAW_QUICKSTART_HOME/broker-restart-pending" ]; check "  and removes a pending broker-restart flag" $?
bash "$QS/down.sh" --purge >/dev/null 2>&1; rc=$?
[ "$rc" = 0 ] && [ ! -e "$KUBECLAW_QUICKSTART_HOME" ]; check "down.sh --purge removes the state dir" $?
scenario purge-guard
mkdir -p "$T/purge-guard/other"; echo x >"$T/purge-guard/other/file"
KUBECLAW_QUICKSTART_HOME="$T/purge-guard/other" bash "$QS/down.sh" --purge >/dev/null 2>&1; rc=$?
[ "$rc" != 0 ] && [ -e "$T/purge-guard/other/file" ]; check "down.sh --purge refuses a directory that does not look like a state dir" $?

# --purge guard: the sentinel, and the paths that are never removed
scenario purge-sentinel
mkdir -p "$KUBECLAW_QUICKSTART_HOME"; echo x >"$KUBECLAW_QUICKSTART_HOME/admin-password"
bash "$QS/down.sh" --purge >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" != 0 ] && [ -e "$KUBECLAW_QUICKSTART_HOME/admin-password" ] && grep -q 'no .kubeclaw-quickstart-state' "$STUB/err"; check "down.sh --purge refuses a directory without the sentinel even if it holds an admin-password file" $?
scenario purge-home
mkdir -p "$HOME/sub"; touch "$HOME/.kubeclaw-quickstart-state"; echo keep >"$HOME/precious"
for h in "$HOME" "$HOME/" "$HOME/." "$HOME/sub/.."; do
  KUBECLAW_QUICKSTART_HOME="$h" bash "$QS/down.sh" --purge >/dev/null 2>"$STUB/err"; rc=$?
  [ "$rc" != 0 ] && [ -e "$HOME/precious" ] && grep -q 'refusing' "$STUB/err"; check "down.sh --purge refuses \$HOME spelled '${h#"$HOME"}' even with a sentinel planted" $?
done
mkdir -p "$T/purge-home/parent/home"; touch "$T/purge-home/parent/.kubeclaw-quickstart-state"
HOME="$T/purge-home/parent/home" KUBECLAW_QUICKSTART_HOME="$T/purge-home/parent/home/.." bash "$QS/down.sh" --purge >/dev/null 2>&1; rc=$?
[ "$rc" != 0 ] && [ -d "$T/purge-home/parent/home" ]; check "down.sh --purge refuses a path with .. that resolves to a parent of \$HOME" $?
KUBECLAW_QUICKSTART_HOME=/ bash "$QS/down.sh" --purge >/dev/null 2>&1; [ $? != 0 ]; check "down.sh --purge refuses /" $?
scenario purge-order
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"
mkdir -p "$KUBECLAW_QUICKSTART_HOME"; printf 'profile=kubeclaw-quickstart\n' >"$KUBECLAW_QUICKSTART_HOME/profile.marker"
bash "$QS/down.sh" --purge >/dev/null 2>&1; rc=$?
[ "$rc" != 0 ] && ! grep -qs delete "$STUB/minikube.log" && [ -d "$KUBECLAW_QUICKSTART_HOME" ]; check "a refused --purge happens before the profile is deleted (nothing was changed)" $?

# A: a failed `minikube profile list` is not "no profile"
scenario profile-fail
touch "$STUB/profile_fail"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && grep -q 'profile list failed' "$STUB/err"; check "up.sh dies when minikube profile list fails (no fail-open ownership)" $?
! grep -qE '^-p kubeclaw-quickstart (start|delete|image load)' "$STUB/minikube.log" && ! grep -qs 'build ' "$STUB/docker.log"; check "  and creates, builds and deletes nothing" $?
for sc in down status; do
  bash "$QS/$sc.sh" >/dev/null 2>"$STUB/err"; rc=$?
  [ "$rc" = 1 ] && grep -q 'profile list failed' "$STUB/err" && ! grep -q '^-p kubeclaw-quickstart delete' "$STUB/minikube.log"; check "$sc.sh dies on it too" $?
done

# F: only NotFound means a Secret is absent
scenario secret-error
touch "$STUB/secret_get_error"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && grep -q 'Forbidden' "$STUB/err" && grep -q 'could not check whether the Secret' "$STUB/err"; check "up.sh dies when 'get secret' fails with something other than NotFound" $?
! grep -q 'create secret' "$STUB/kubectl.log"; check "  and generates no Secret over one that may exist" $?

# E: the channel credential survives a failed bootstrap exit, and a lost attach stream
scenario cred-fail
touch "$STUB/boot_fail"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && [ "$(cat "$STUB/secret-quickstart-channel-credential-credential" 2>/dev/null)" = cafe0123456789abcdef ] && [ "$(cat "$KUBECLAW_QUICKSTART_HOME/channel-credential")" = cafe0123456789abcdef ]; check "a bootstrap pod that exits non-zero after minting the credential: the credential is stored (file and Secret) before up.sh dies" $?
grep -q 'boom in a later step' "$STUB/err" && ! grep -q 'cafe0123456789abcdef' "$STUB/err"; check "  the failure is shown and the credential is not" $?
[ "$(grep -c 'delete pod qs-bootstrap' "$STUB/kubectl.log")" -ge 2 ]; check "  the pod is deleted" $?
scenario cred-logs
touch "$STUB/no_cred" "$STUB/pod_exists"; echo 'CHANNEL_CREDENTIAL=beef0123456789' >"$STUB/pod_logs"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 0 ] && grep -q 'logs qs-bootstrap' "$STUB/kubectl.log" && [ "$(cat "$STUB/secret-quickstart-channel-credential-credential")" = beef0123456789 ]; check "when the attach output lacks the credential line the pod's logs are read" $?
scenario cred-nopod
touch "$STUB/no_cred"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && ! grep -q 'logs qs-bootstrap' "$STUB/kubectl.log" && grep -q 'neither in the cluster nor' "$STUB/err"; check "no credential, no pod, no stored one: up.sh says so (logs are read only when the pod exists)" $?

# P: cleanup on every exit
scenario keyring-fail
touch "$STUB/docker_cp_fail"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && grep -q '^rm -f qs-keyring-' "$STUB/docker.log"; check "a failed keyring generation: the qs-keyring container is removed by the exit cleanup" $?
! ls "$KUBECLAW_QUICKSTART_HOME"/tmp.* >/dev/null 2>&1; check "  and the tmp directory (with the keyring) is gone" $?

# M: --model true is a string
scenario model-true
ANTHROPIC_API_KEY=k bash "$QS/up.sh" --model true >/dev/null 2>"$STUB/err"; rc=$?
check "up.sh --model true succeeds" "$rc"
grep -q 'KUBECLAW_MODEL, value: "true"' "$KUBECLAW_QUICKSTART_HOME/kustomize/kustomization.yaml" && grep -A1 'name: KUBECLAW_MODEL' "$STUB/applied.yaml" | grep -q 'value: "true"'; check "  the model id is quoted in the YAML and renders as the string \"true\"" $?

# B + T: mode switch and credential change on a re-run
scenario switch
ANTHROPIC_API_KEY=key-one bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
check "mode switch: real run one succeeds" "$rc"
! grep -q 'rollout restart' "$STUB/kubectl.log"; check "  a first run restarts no broker" $?
echo real >"$STUB/mode_cm"; : >"$STUB/kubectl.log"; touch "$STUB/no_cred"
ANTHROPIC_API_KEY=key-one bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"
! grep -q 'rollout restart' "$STUB/kubectl.log"; check "  a re-run with the same key does not restart the broker" $?
: >"$STUB/kubectl.log"
ANTHROPIC_API_KEY=key-two bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"
grep -q -- '^--context kubeclaw-quickstart -n kubeclaw rollout restart deployment/broker$' "$STUB/kubectl.log"; check "  a changed API key restarts deployment/broker (pinned context)" $?
all_lines_match "$STUB/kubectl.log" '^(--context kubeclaw-quickstart |kustomize )'; check "  every kubectl call is still pinned" $?
! grep -qE 'key-one|key-two' "$STUB/kubectl.log"; check "  the key is in no argv" $?
: >"$STUB/kubectl.log"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
check "  switching real -> demo succeeds" "$rc"
grep -q 'delete networkpolicy/quickstart-broker-egress-https --ignore-not-found' "$STUB/kubectl.log"; check "  real -> demo deletes the HTTPS egress policy before the apply" $?
grep -q 'rollout restart deployment/broker' "$STUB/kubectl.log"; check "  and restarts the broker (its credential went away)" $?
echo demo >"$STUB/mode_cm"; : >"$STUB/kubectl.log"
ANTHROPIC_API_KEY=key-two bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
check "  switching demo -> real succeeds" "$rc"
grep -q 'delete deployment/fake-llm service/fake-llm networkpolicy/quickstart-fake-llm-egress networkpolicy/quickstart-fake-llm-ingress networkpolicy/quickstart-broker-egress-fake-llm --ignore-not-found' "$STUB/kubectl.log"; check "  demo -> real deletes fake-llm, its Service and its three policies" $?
ln1=$(grep -n 'delete deployment/fake-llm' "$STUB/kubectl.log" | head -1 | cut -d: -f1); ln2=$(grep -n 'apply -k' "$STUB/kubectl.log" | head -1 | cut -d: -f1)
[ -n "$ln1" ] && [ -n "$ln2" ] && [ "$ln1" -lt "$ln2" ]; check "  and does it before the manifests are applied" $?
all_lines_match "$STUB/kubectl.log" '^(--context kubeclaw-quickstart |kustomize )'; check "  every deletion is pinned to the context" $?

# F: the broker-restart pending flag survives a run that dies between the Secret change and the restart
scenario bflag
ANTHROPIC_API_KEY=key-one bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
check "broker flag: first run succeeds" "$rc"
FLAG="$KUBECLAW_QUICKSTART_HOME/broker-restart-pending"
[ ! -e "$FLAG" ]; check "  no flag after a first run" $?
echo real >"$STUB/mode_cm"; touch "$STUB/no_cred"
: >"$FLAG"; : >"$STUB/kubectl.log"
ANTHROPIC_API_KEY=key-one bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
check "  flag present + Secret unchanged: the run succeeds" "$rc"
grep -q 'rollout restart deployment/broker' "$STUB/kubectl.log"; check "  the broker is restarted" $?
[ ! -e "$FLAG" ]; check "  and the flag is removed" $?
: >"$FLAG"; : >"$STUB/kubectl.log"; touch "$STUB/restart_fail"
ANTHROPIC_API_KEY=key-one bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" != 0 ] && [ -e "$FLAG" ]; check "  a failing restart fails the run and leaves the flag" $?
rm -f "$STUB/restart_fail"; : >"$STUB/kubectl.log"
ANTHROPIC_API_KEY=key-one bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" = 0 ] && [ ! -e "$FLAG" ] && grep -q 'rollout restart deployment/broker' "$STUB/kubectl.log"; check "  the next run retries the restart and clears the flag" $?
: >"$STUB/kubectl.log"
ANTHROPIC_API_KEY=key-three bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"
grep -q 'rollout status deployment/broker' "$STUB/kubectl.log" && [ ! -e "$FLAG" ]; check "  a changed key leaves no flag after a good run" $?

# P: the qs-bootstrap pod (its logs hold the credential) is deleted when the run dies after it was created
scenario bootpod
touch "$STUB/apply_fail_cred"
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
[ "$rc" != 0 ]; check "bootstrap pod cleanup: a failing credential-Secret apply fails the run" $?
[ "$(grep -c 'delete pod qs-bootstrap --ignore-not-found' "$STUB/kubectl.log")" -ge 2 ]; check "  the exit trap deletes the qs-bootstrap pod again (pinned context)" $?
all_lines_match "$STUB/kubectl.log" '^(--context kubeclaw-quickstart |kustomize )'; check "  every kubectl call is still pinned" $?

# S: a half-applied earlier run: the other mode's objects are deleted whatever the cluster says its mode is
scenario switch-always
bash "$QS/up.sh" >/dev/null 2>"$STUB/err"; rc=$?
check "switch cleanup: demo run succeeds" "$rc"
grep -q 'delete networkpolicy/quickstart-broker-egress-https --ignore-not-found' "$STUB/kubectl.log"; check "  a demo run deletes the real-mode policy even on a first run" $?
echo real >"$STUB/mode_cm"; : >"$STUB/kubectl.log"; touch "$STUB/no_cred"
ANTHROPIC_API_KEY=k bash "$QS/up.sh" --model m1 >/dev/null 2>"$STUB/err"
grep -q 'delete deployment/fake-llm' "$STUB/kubectl.log"; check "  a real run deletes fake-llm whatever mode the cluster reports" $?

# T: the bootstrap's transient-error regex knows the Postgres restart messages
TRE="$(sed -n "s/^TRANSIENT_RE='\(.*\)'\$/\1/p" "$QS/quickstart-bootstrap.sh")"
[ -n "$TRE" ]; check "TRANSIENT_RE was extracted from the bootstrap script" $?
for msg in 'terminating connection due to administrator command' 'connection closed'; do
  printf 'error: %s\n' "$msg" | grep -qiE "$TRE"; check "TRANSIENT_RE matches '$msg'" $?
done
printf 'password authentication failed\n' | grep -qiE "$TRE" && bad "TRANSIENT_RE must not match an auth failure" || ok "TRANSIENT_RE does not match an auth failure"

# H: status.sh goes on when the port-forward fails
scenario status-pf
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"; mkdir -p "$KUBECLAW_QUICKSTART_HOME"; printf 'profile=kubeclaw-quickstart\n' >"$KUBECLAW_QUICKSTART_HOME/profile.marker"
printf 'postgres 1 1\n' >"$STUB/deployments"; touch "$STUB/pf_fail"
bash "$QS/status.sh" >"$STUB/out" 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && grep -q 'readyz: 000 (not ready)' "$STUB/out" && grep -q 'admin:' "$STUB/out" && grep -q 'ok    postgres' "$STUB/out"; check "status.sh reports and carries on (exit 1, full report) when the port-forward fails" $?
grep -q 'unable to forward port' "$STUB/err"; check "  and keeps the port-forward's own error on stderr" $?

# I + Q: chat.sh on a non-2xx answer; the text only on stdin
scenario chat-http
echo '{"valid":[{"Name":"kubeclaw-quickstart"}]}' >"$STUB/profiles"
echo 503 >"$STUB/curl.http_code"
bash "$QS/chat.sh" 'secret message text' >"$STUB/out" 2>"$STUB/err"; rc=$?
[ "$rc" = 1 ] && [ ! -s "$STUB/out" ] && grep -q 'HTTP 503' "$STUB/err" && grep -q 'adapter said: no' "$STUB/err"; check "chat.sh shows the HTTP status and body of a non-2xx answer and exits 1" $?
! grep -q -- '--fail' "$STUB/curl.log" && grep -q 'http_code' "$STUB/curl.log"; check "  curl runs without --fail-with-body and with -w %{http_code}" $?
! grep -q 'secret message text' "$STUB/curl.log"; check "  the text is in no curl argv" $?
grep -q 'sys.stdin.read()' "$QS/chat.sh" && ! grep -q '"text":sys.argv' "$QS/chat.sh"; check "  and chat.sh passes it to python on stdin (not argv)" $?

# R: the content tag fails loudly outside a git checkout, and uses plain diff options
NG="$T/notgit"; mkdir -p "$NG"
( export KUBECLAW_QUICKSTART_REPO="$NG" KUBECLAW_QUICKSTART_HOME="$T/tagstate" HOME="$T/taghome"; source "$QS/lib.sh"; qs_content_tag release ) >/dev/null 2>"$T/tag.err"; rc=$?
[ "$rc" != 0 ] && grep -q 'git rev-parse HEAD failed' "$T/tag.err"; check "qs_content_tag fails loudly when git rev-parse fails" $?
grep -q 'git diff --no-ext-diff --no-color HEAD' "$QS/lib.sh"; check "qs_content_tag uses git diff --no-ext-diff --no-color HEAD" $?

# G + E + R: the bootstrap script against a stub kubeclaw-admin and kubeclaw-store (host sh, no docker)
BS="$T/bootstub"; mkdir -p "$BS/bin"
cat >"$BS/bin/kubeclaw-store" <<'STUBEOF'
#!/bin/sh
cat >/dev/null
echo "store $*" >>"$STUB/store.log"
n=$(cat "$STUB/store.count" 2>/dev/null || echo 0); echo $((n+1)) >"$STUB/store.count"
[ -f "$STUB/store_err" ] || exit 0
if [ "$n" -lt "$(cat "$STUB/store_fail_times" 2>/dev/null || echo 99999)" ]; then cat "$STUB/store_err" >&2; exit 1; fi
exit 0
STUBEOF
cat >"$BS/bin/kubeclaw-admin" <<'STUBEOF'
#!/bin/sh
echo "admin $*" >>"$STUB/admin.log"
[ "$1" = --url ] && shift 2
cmd="$1"
if [ "$cmd" = login ]; then cat >/dev/null; echo tok; exit 0; fi
case " $* " in
  *" get "*)
    if [ -f "$STUB/err_$cmd" ]; then cat "$STUB/err_$cmd" >&2; exit 1; fi
    [ -f "$STUB/exists_$cmd" ] && exit 0
    echo "not found: no such $cmd (not_found)" >&2; exit 1 ;;
esac
if [ "$cmd" = channel-instance ]; then cat "$STUB/cred"; exit 0; fi
if [ "$cmd $2" = "user create" ] && [ -f "$STUB/fail_user_create" ]; then echo "user create exploded" >&2; exit 1; fi
exit 0
STUBEOF
chmod +x "$BS/bin/kubeclaw-store" "$BS/bin/kubeclaw-admin"
boot_stub() { # run the real script with the stubs: stdout -> $STUB/b.out, stderr -> $STUB/b.err
  ( export PATH="$BS/bin:$PATH_ORIG" DATABASE_URL=postgres://x QS_WAIT_SECS="${QS_WAIT_SECS:-8}"; printf 'pw\n' | sh "$QS/quickstart-bootstrap.sh" >"$STUB/b.out" 2>"$STUB/b.err" )
}
scenario boot-present
echo cafe0123456789abcdef >"$STUB/cred"
for c in registry role; do touch "$STUB/exists_$c"; done
boot_stub; rc=$?
[ "$rc" = 0 ] && ! grep -q 'role put' "$STUB/admin.log" && ! grep -q 'registry put' "$STUB/admin.log"; check "bootstrap: an existing role and channel type are never re-put" $?
[ "$(cat "$STUB/b.out")" = "CHANNEL_CREDENTIAL=cafe0123456789abcdef" ]; check "  the credential line is the only stdout" $?
scenario boot-err
echo cafe0123456789abcdef >"$STUB/cred"
echo "401 Unauthorized: not authenticated: token missing, invalid or expired" >"$STUB/err_role"
boot_stub; rc=$?
[ "$rc" != 0 ] && ! grep -q 'role put' "$STUB/admin.log" && grep -q '401' "$STUB/b.err" && grep -q 'not guessing' "$STUB/b.err"; check "bootstrap: a non-404 failure of 'role get' stops the script instead of re-putting the role" $?
[ ! -s "$STUB/b.out" ]; check "  with nothing on stdout" $?
scenario boot-late
echo cafe0123456789abcdef >"$STUB/cred"; touch "$STUB/fail_user_create"
boot_stub; rc=$?
[ "$rc" != 0 ] && grep -qx 'CHANNEL_CREDENTIAL=cafe0123456789abcdef' "$STUB/b.out" && grep -q 'user create exploded' "$STUB/b.err"; check "bootstrap: the credential is on stdout even though a LATER step (user create) failed" $?
! grep -q 'cafe0123456789abcdef' "$STUB/b.err"; check "  and never on stderr" $?
scenario boot-seed-final
echo cafe0123456789abcdef >"$STUB/cred"; echo 'error: password authentication failed for user "kubeclaw"' >"$STUB/store_err"
SECONDS=0; QS_WAIT_SECS=60 boot_stub; rc=$?
[ "$rc" != 0 ] && [ "$(cat "$STUB/store.count")" = 1 ] && [ "$SECONDS" -lt 30 ] && grep -q 'password authentication failed' "$STUB/b.err" && grep -q 'not retrying' "$STUB/b.err"; check "bootstrap: a non-connection seed error stops at once with its message (one attempt)" $?
scenario boot-seed-transient
echo cafe0123456789abcdef >"$STUB/cred"; echo 'error communicating with database: Connection refused (os error 111)' >"$STUB/store_err"; echo 2 >"$STUB/store_fail_times"
QS_WAIT_SECS=60 boot_stub; rc=$?
[ "$rc" = 0 ] && [ "$(cat "$STUB/store.count")" = 3 ]; check "bootstrap: a connection error is retried until seed succeeds (3 attempts)" $?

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
wait_gone "$STUB/pf.pids"; check "  and its port-forward is stopped" $?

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
wait_gone "$STUB/pf.pids"; check "chat.sh kills its port-forward on exit" $?
all_lines_match "$STUB/kubectl.log" '^--context kubeclaw-quickstart '; check "  chat.sh's kubectl calls are pinned to the context" $?
: >"$STUB/pf.pids"
touch "$STUB/curl.turn-error"
bash "$QS/chat.sh" 'hi' >"$STUB/out" 2>"$STUB/err"; rc=$?
rm -f "$STUB/curl.turn-error"
[ "$rc" = 1 ] && [ ! -s "$STUB/out" ] && grep -q 'the turn failed' "$STUB/err"; check "chat.sh exits 1 and prints to stderr when the turn failed" $?
printf 'first\n\nsecond\nexit\n' | bash "$QS/chat.sh" >"$STUB/out" 2>/dev/null; rc=$?
[ "$rc" = 0 ] && [ "$(grep -c '^reply: hello back$' "$STUB/out")" = 2 ]; check "chat.sh with no argument loops over lines (two messages, empty line skipped, exit ends)" $?
wait_gone "$STUB/pf.pids"; check "  the interactive loop also kills its port-forward" $?
: >"$STUB/pf.pids"
bash "$QS/chat.sh" a b >/dev/null 2>&1; [ $? = 2 ]; check "chat.sh refuses more than one argument" $?
# killed mid-run: the trap still stops the port-forward
cat >"$STUBS/curl" <<'EOF'
#!/usr/bin/env bash
echo $$ >>"$STUB/curl.pids"
exec sleep 30
EOF
bash "$QS/chat.sh" slow >/dev/null 2>&1 & cpid=$!
for _ in $(seq 1 100); do [ -s "$STUB/curl.pids" ] && break; sleep 0.1; done
kill -TERM "$cpid" 2>/dev/null; wait "$cpid" 2>/dev/null
wait_gone "$STUB/pf.pids"; check "chat.sh killed by SIGTERM still stops its port-forward" $?
for p in $(cat "$STUB/curl.pids" 2>/dev/null); do kill "$p" 2>/dev/null || true; done

# ---------------------------------------------------------------- syntax
for f in "$QS"/*.sh "$SCRIPT_DIR/quickstart_test.sh"; do bash -n "$f"; check "bash -n $(basename "$f")" $?; done

echo
if [ "$FAILS" = 0 ]; then echo "quickstart_test.sh: all ok"; else echo "quickstart_test.sh: $FAILS FAILED"; exit 1; fi
