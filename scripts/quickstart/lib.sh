#!/usr/bin/env bash
# scripts/quickstart/lib.sh - shared helpers of the self-host quick start (docs/specs/2026-12-01-v2-selfhost-first-run.md).
# Sourced by up.sh, chat.sh, status.sh and down.sh; never run on its own.
#
# What it fixes:
#   * the minikube profile `kubeclaw-quickstart` and the kube context of the same name: kc() ALWAYS passes
#     `--context kubeclaw-quickstart` and mk() ALWAYS passes `-p kubeclaw-quickstart`, so neither the shared current-context nor a
#     caller's KUBECONFIG choice can redirect a call at another cluster; no function here uses an unpinned kubectl or minikube;
#   * the state dir (default ~/.kubeclaw-quickstart, KUBECLAW_QUICKSTART_HOME overrides): mode 0700, every file 0600 (umask 077);
#   * the ownership marker. A profile of this name is touched (reused or deleted) only when it is ours: the state dir holds
#     `profile.marker`, written by up.sh when IT created the profile, or (state dir lost) the cluster carries the ConfigMap
#     `kubeclaw-quickstart` with the label `kubeclaw.io/quickstart: "true"` (deploy/overlays/quickstart/marker.yaml). A profile
#     with neither is refused. The file is the primary check because it works while the cluster is stopped; the ConfigMap lets a
#     lost state dir be adopted again.
# No value generated for or read by the quick start (passwords, keyring, API key) is ever put in an argv: see up.sh.
set -euo pipefail

QS_LIB_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# KUBECLAW_QUICKSTART_REPO exists for the unit tests (a scratch repository); a normal run uses this checkout.
QS_REPO_ROOT="${KUBECLAW_QUICKSTART_REPO:-$(cd "$QS_LIB_DIR/../.." && pwd -P)}"
QS_PROFILE=kubeclaw-quickstart
QS_CONTEXT=kubeclaw-quickstart
QS_NS=kubeclaw
QS_STATE="${KUBECLAW_QUICKSTART_HOME:-${HOME:?HOME is not set}/.kubeclaw-quickstart}"
QS_IMAGE_PREFIX=kubeclaw-qs        # local and node image names: kubeclaw-qs/<name>:qs-<12 hex>; never an e2e image name
QS_MARKER_FILE="$QS_STATE/profile.marker"
QS_MODE_FILE="$QS_STATE/mode"
# Written by qs_state_init: down.sh --purge only ever removes a directory that holds it.
QS_SENTINEL_NAME=.kubeclaw-quickstart-state

umask 077

qs_log() { printf '== %s\n' "$*" >&2; }
qs_warn() { printf 'quickstart: WARNING: %s\n' "$*" >&2; }
qs_die() { printf 'quickstart: ERROR: %s\n' "$*" >&2; exit 1; }

# kubectl against the quick start cluster only. The context is a flag of every call, never `config use-context`.
kc() { command kubectl --context "$QS_CONTEXT" "$@"; }
# kc in the quick start namespace.
kcn() { kc -n "$QS_NS" "$@"; }
# minikube against the quick start profile only.
mk() { command minikube -p "$QS_PROFILE" "$@"; }

qs_state_init() {
  mkdir -p "$QS_STATE"
  chmod 700 "$QS_STATE"
  [ -f "$QS_STATE/$QS_SENTINEL_NAME" ] || : >"$QS_STATE/$QS_SENTINEL_NAME"
}

# qs_rand_hex BYTES: a random hex string (URL- and shell-safe), from /dev/urandom through od (no pipe closes early).
qs_rand_hex() { od -An -N"${1:-24}" -tx1 /dev/urandom | tr -d ' \n'; }

qs_sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum; else shasum -a 256; fi
}

# qs_require TOOL...: every tool on PATH, or die naming the first missing one.
qs_require() {
  local t
  for t in "$@"; do
    command -v "$t" >/dev/null 2>&1 || qs_die "'$t' is not on PATH (this script needs it; the prerequisites are listed in docs/INSTALL.md, Quick start on minikube)"
  done
}

# qs_check_kustomize_replacements: the overlay's `replacements:` need kubectl's built-in kustomize to support them. Rendered, not
# version-compared: a tiny kustomization is built OFFLINE (`kubectl kustomize` needs no cluster and no context) and the result checked.
qs_check_kustomize_replacements() {
  # A subshell with its own EXIT trap: the scratch dir is removed on every way out, signals and qs_die included.
  (
    d="$(mktemp -d "$QS_STATE/kzcheck.XXXXXX")" || exit 1
    trap 'rm -rf "$d"' EXIT
    trap 'exit 130' INT TERM HUP
    cat >"$d/cm.yaml" <<'YAML'
apiVersion: v1
kind: ConfigMap
metadata: {name: a}
data: {src: hello, dst: placeholder}
YAML
    cat >"$d/kustomization.yaml" <<'YAML'
resources: [cm.yaml]
replacements:
  - source: {kind: ConfigMap, name: a, fieldPath: data.src}
    targets:
      - select: {kind: ConfigMap, name: a}
        fieldPaths: [data.dst]
YAML
    out="$(command kubectl kustomize "$d" 2>&1)" || qs_die "this kubectl's kustomize cannot render a kustomization with 'replacements:' (output: $out). Install a newer kubectl (1.27 or later)."
    grep -q 'dst: hello' <<<"$out" || qs_die "this kubectl's kustomize ignored 'replacements:'; install a newer kubectl (1.27 or later)"
  ) || exit 1
}

# qs_docker_ok: the docker daemon answers and buildx (BuildKit cache mounts, as e2e/build-images.sh needs) exists.
qs_docker_ok() {
  docker info >/dev/null 2>&1 || qs_die "the docker daemon is not reachable (docker info failed)"
  docker buildx version >/dev/null 2>&1 || qs_die "'docker buildx' is required (the image Dockerfiles use BuildKit cache mounts)"
}

# qs_content_tag: qs-<12 hex>, the SHA-256 over `git rev-parse HEAD`, the tracked working-tree diff (`git diff --no-ext-diff --no-color HEAD`) and the name
# and contents of every untracked non-ignored file, plus the cargo profile (a different profile builds different binaries). Same
# tree, same tag; any edit, new file or commit gives a new one, so a rebuilt image is a new tag and the pods roll.
qs_content_tag() {
  local profile="${1:-release}" head
  head="$(git -C "$QS_REPO_ROOT" rev-parse HEAD)" || qs_die "git rev-parse HEAD failed in $QS_REPO_ROOT (the quick start needs a git checkout)"
  (
    cd "$QS_REPO_ROOT" || exit 1
    printf 'cargo-profile %s\n' "$profile"
    printf 'head %s\n' "$head"
    printf 'tracked-diff\n'
    git diff --no-ext-diff --no-color HEAD || exit 1
    printf 'untracked\n'
    git ls-files --others --exclude-standard -z | LC_ALL=C sort -z | while IFS= read -r -d '' f; do
      printf 'file %s\n' "$f"
      if [ -f "$f" ] && [ ! -L "$f" ]; then cat -- "$f"; elif [ -L "$f" ]; then printf 'symlink %s\n' "$(readlink -- "$f")"; fi
      printf '\n'
    done
  ) | qs_sha256 | cut -c1-12 | sed 's/^/qs-/'
}

# ---- the profile and its ownership ----

# qs_profile_exists: does minikube know a profile of this name (valid or not)? A FAILED `profile list` is not "no profile": it dies,
# because every caller treats "no profile" as permission to create one (or to skip the ownership check).
qs_profile_exists() {
  local out
  out="$(mk profile list -o json 2>&1)" || qs_die "minikube profile list failed, so the profile's ownership cannot be checked: $out"
  grep -Eq "\"Name\": *\"$QS_PROFILE\"" <<<"$out"
}

# qs_profile_owned: 0 when the profile is ours (see the file header). A profile that is not ours is never touched.
qs_profile_owned() {
  if [ -f "$QS_MARKER_FILE" ] && grep -qx "profile=$QS_PROFILE" "$QS_MARKER_FILE"; then return 0; fi
  # State dir lost or never written: look at the cluster, read-only. A stopped or foreign cluster simply fails the get.
  local cms
  cms="$(kcn get configmap -l kubeclaw.io/quickstart=true -o name 2>/dev/null || true)"
  if grep -qx 'configmap/kubeclaw-quickstart' <<<"$cms"; then
    qs_state_init
    printf 'profile=%s\nadopted=cluster-configmap\n' "$QS_PROFILE" >"$QS_MARKER_FILE"
    return 0
  fi
  return 1
}

qs_refuse_foreign_profile() {
  printf 'quickstart: REFUSING: a minikube profile named %s exists but is not a quick start profile (no %s, and no ConfigMap %s/kubeclaw-quickstart labelled kubeclaw.io/quickstart=true). Nothing was changed. If you are sure it is disposable, delete it yourself (minikube delete -p %s) and run this again.\n' \
    "$QS_PROFILE" "$QS_MARKER_FILE" "$QS_NS" "$QS_PROFILE" >&2
  exit 1
}

# qs_port_forward[_try] SERVICE PORT: a background `kubectl port-forward` bound to 127.0.0.1 on a free local port the kernel picks.
# Sets QS_PF_PID and QS_PF_PORT; the log lives in a private temp file. The caller installs the trap that calls qs_pf_stop.
QS_PF_PID=""
QS_PF_PORT=""
QS_PF_LOG=""
qs_port_forward_try() {
  local svc="$1" port="$2" i line
  qs_state_init
  QS_PF_LOG="$(mktemp "$QS_STATE/pf.XXXXXX")"
  # kubectl itself is the background job, so its pid is the one to kill.
  command kubectl --context "$QS_CONTEXT" -n "$QS_NS" port-forward --address 127.0.0.1 "svc/$svc" ":$port" >"$QS_PF_LOG" 2>&1 &
  QS_PF_PID=$!
  for i in $(seq 1 100); do
    kill -0 "$QS_PF_PID" 2>/dev/null || break
    line="$(grep -m1 '^Forwarding from 127.0.0.1:' "$QS_PF_LOG" || true)"
    if [ -n "$line" ]; then
      QS_PF_PORT="$(printf '%s\n' "$line" | sed -n 's/^Forwarding from 127\.0\.0\.1:\([0-9][0-9]*\) -> .*/\1/p')"
      [ -n "$QS_PF_PORT" ] && return 0
    fi
    sleep 0.1
  done
  cat "$QS_PF_LOG" >&2 || true
  qs_pf_stop
  return 1
}
# qs_port_forward: the fatal variant. qs_port_forward_try returns 1 (stderr keeps kubectl's own message) for a caller that goes on.
qs_port_forward() {
  qs_port_forward_try "$@" || qs_die "port-forward to svc/$1:$2 did not come up (is the quick start running? try status.sh)"
}

qs_pf_stop() {
  if [ -n "$QS_PF_PID" ]; then
    kill "$QS_PF_PID" 2>/dev/null || true
    wait "$QS_PF_PID" 2>/dev/null || true
    QS_PF_PID=""
  fi
  if [ -n "$QS_PF_LOG" ]; then rm -f "$QS_PF_LOG"; QS_PF_LOG=""; fi
}

# qs_mode: demo or real, from the cluster's marker ConfigMap, else the state file, else unknown.
qs_mode() {
  local m
  m="$(kcn get configmap kubeclaw-quickstart -o jsonpath='{.data.mode}' 2>/dev/null || true)"
  if [ -z "$m" ] && [ -f "$QS_MODE_FILE" ]; then m="$(cat "$QS_MODE_FILE")"; fi
  printf '%s\n' "${m:-unknown}"
}
