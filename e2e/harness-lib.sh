#!/usr/bin/env bash
# e2e/harness-lib.sh -- sourced by cluster-up.sh, cluster-down.sh and secret-backends-up.sh (forgejo #56).
#
# Everything destructive the harness does goes through this file so that one place decides what the harness owns:
#   * profile/namespace names come from KUBECLAW_E2E_PROFILE / KUBECLAW_E2E_NAMESPACE (defaults kubeclaw-e2e / kubeclaw-e2e);
#   * `minikube delete` of an existing profile is refused when it holds a namespace outside the harness set
#     (override: KUBECLAW_E2E_FORCE_RECREATE=1);
#   * the fixed-name host containers are removed only when they carry the label kubeclaw.e2e=1
#     (override for containers made before the label existed: KUBECLAW_E2E_ADOPT=1);
#   * port-forwards are stopped by PID file (e2e/tests/support/mod.rs records each one it starts), never by pattern;
#   * KUBECLAW_E2E_DRY_RUN=1 prints each destructive action instead of running it.
#
# Data plane: KUBECLAW_E2E_DATA_PLANE (rust default or empty, envoy). envoy applies e2e/manifests-envoy (e2e/manifests + the envoy-egress
#   component) and runs on the single-replica profile only; anything else is refused.
#
# Coordinator replicas: KUBECLAW_E2E_COORDINATOR_REPLICAS (1 default, 2 or 3). 2 applies e2e/manifests-replicas (the e2e overlay with
#   replicas 2 and KUBECLAW_COORDINATOR_MODE=active) instead of e2e/manifests; only e2e/tests/replica_recovery.rs needs it, and
#   it can also switch a running profile itself (support::replicas::ensure_active_replicas). 3 is the HA profile: it applies
#   e2e/manifests-ha (three active replicas, RollingUpdate, drain 120, grace 165, PDB) and is for the ha_* suite on the fixture-less
#   kubeclaw-e2e-2 only (HA-D28: it replaces shard 2 while it runs); harness_check_shard_config refuses it with
#   KUBECLAW_E2E_HOST_FIXTURES=1.
#
# Sharding (e2e/gate-shards.sh, e2e/shards-up.sh): several profiles can run side by side on one host docker daemon.
#   KUBECLAW_E2E_SUBNET         the profile's docker subnet, a.b.c.0/24 (default 192.168.58.0/24). cluster-up.sh refuses one
#                               that overlaps any other docker network. On a subnet other than 192.168.58.0/24 the overlay is
#                               applied with every 192.168.58.x rewritten to the profile's own a.b.c.x (harness_apply_overlay).
#   KUBECLAW_E2E_HOST_FIXTURES  1 (default): this profile owns the four fixed-name host fixtures (HARNESS_CONTAINERS) at
#                               192.168.58.10-.13 and the TLS material in HARNESS_ERGO_TLS_DIR and HARNESS_ACME_TLS_DIR; only allowed on
#                               192.168.58.0/24, because the tests dial those addresses literally. 0: a fixture-less shard:
#                               no host container is created or removed, nothing under HARNESS_ERGO_TLS_DIR or HARNESS_ACME_TLS_DIR is written,
#                               and the dynamic-ca Secret is made from the fixture profile's existing HARNESS_ACME_TLS_DIR/ca.pem.
#   KUBECLAW_E2E_ERGO_TLS_DIR   where the fixture profile's ergo-ext keeps its CA, cert, config and datastore (default
#                               ${XDG_STATE_HOME:-~/.local/state}/kubeclaw-e2e/ergo-tls, outside every checkout); e2e/tests/irc.rs
#                               resolves the same default (support::ergo_tls_dir).
#   KUBECLAW_E2E_ACME_TLS_DIR   the acme.test fixture CA, leaf and key (default ${XDG_STATE_HOME:-~/.local/state}/kubeclaw-e2e/
#                               acme-tls, outside every checkout); shards read the fixture profile's ca.pem from here.
#   KUBECLAW_E2E_HUBBLE         1 (default): the Cilium flow reader is part of every profile's overlay (e2e/with-hubble/*), so
#                               policy drops are recorded as `source: cni` egress events. 0: the bare overlay; an existing reader
#                               is removed by the next refresh (egress_cni then applies the component itself).
#   KUBECLAW_E2E_MEMORY / KUBECLAW_E2E_CPUS  minikube --memory (MiB, default 8192) / --cpus (default 4).
#   Host containers are only ever removed by the profile whose docker network they are attached to (cluster-down.sh), so
#   tearing down a shard can never take the fixture profile's containers with it.

PROFILE="${KUBECLAW_E2E_PROFILE:-kubeclaw-e2e}"
NAMESPACE="${KUBECLAW_E2E_NAMESPACE:-kubeclaw-e2e}"
# Per-uid; must equal support::run_dir_for() in e2e/tests/support/mod.rs (same derivation, empty variables count as unset).
RUN_DIR="${KUBECLAW_E2E_RUN_DIR:-${XDG_RUNTIME_DIR:-${TMPDIR:-/tmp}}/kubeclaw-e2e-$(id -u)-${PROFILE}}"
PID_FILE="${RUN_DIR}/port-forward.pids"
HARNESS_LABEL="kubeclaw.e2e"
HARNESS_CONTAINERS=(range-target-ext tcp-echo-ext ergo-ext acme-https-ext)
HARNESS_FIXTURE_SUBNET="192.168.58.0/24"
HARNESS_SUBNET="${KUBECLAW_E2E_SUBNET:-${HARNESS_FIXTURE_SUBNET}}"
HARNESS_SUBNET_PREFIX="${HARNESS_SUBNET%.0/24}"
HARNESS_HOST_FIXTURES="${KUBECLAW_E2E_HOST_FIXTURES:-1}"
HARNESS_COORDINATOR_REPLICAS="${KUBECLAW_E2E_COORDINATOR_REPLICAS:-1}"
# The broker data plane the profile runs: rust (default or empty) or envoy (e2e/manifests-envoy; single-replica profile only).
HARNESS_DATA_PLANE="${KUBECLAW_E2E_DATA_PLANE:-rust}"
# Whether the Cilium flow reader (deploy/components/hubble-egress) is part of the applied overlay: 1 (default) applies
# e2e/with-hubble/<overlay>, 0 the bare overlay and removes the reader's namespace (harness_flow_reader_up).
HARNESS_HUBBLE="${KUBECLAW_E2E_HUBBLE:-1}"
# The acme.test fixture CA, leaf and key (secret-backends-up.sh), mounted by acme-https-ext. Like HARNESS_ERGO_TLS_DIR it
# lives outside every checkout, so deleting the worktree that brought the fixture profile up cannot pull it out from under
# the running container, and a fixture-less shard reads the fixture profile's ca.pem whichever checkout it runs from.
HARNESS_ACME_TLS_DIR="${KUBECLAW_E2E_ACME_TLS_DIR:-${XDG_STATE_HOME:-${HOME:-}/.local/state}/kubeclaw-e2e/acme-tls}"
# The e2e Ergo server's TLS material and datastore (harness_ergo_up), shared by every checkout: it lives outside any
# worktree so deleting the checkout that ran cluster-up.sh cannot pull the directory out from under the running ergo-ext,
# and e2e/tests/irc.rs (which resolves the same default) reads the CA the server really uses whichever checkout it is
# built from. Only the fixture profile (192.168.58.0/24) has ergo-ext, so one directory per host is enough.
HARNESS_ERGO_TLS_DIR="${KUBECLAW_E2E_ERGO_TLS_DIR:-${XDG_STATE_HOME:-${HOME:-}/.local/state}/kubeclaw-e2e/ergo-tls}"
# Which HARNESS_CONTAINERS a script may remove: all (cluster-up.sh with fixtures), none (a fixture-less shard), or
# profile-network (cluster-down.sh: only those attached to this profile's docker network).
HARNESS_CONTAINER_SCOPE=all
[ "${HARNESS_HOST_FIXTURES}" = 1 ] || HARNESS_CONTAINER_SCOPE=none

# Pin every kubectl to this profile's context: neither a changed shared current-context nor this script may redirect it
# (docs/specs/2026-10-07-v2-workload-identity.md §18). The harness never runs `kubectl config use-context`.
kubectl() { command kubectl --context "${PROFILE}" "$@"; }

# The host docker daemon, even when the caller eval'd `minikube docker-env` (cluster-up.sh exports its DOCKER_HOST to children).
host_docker() { ( unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH MINIKUBE_ACTIVE_DOCKERD; docker "$@" ); }

dry_run() { [ "${KUBECLAW_E2E_DRY_RUN:-}" = 1 ]; }

# do_destructive DESCRIPTION CMD...: runs CMD, or only prints the description in dry-run mode.
do_destructive() {
  local desc="$1"
  shift
  if dry_run; then echo "DRY-RUN would: ${desc}"; else "$@"; fi
}

# The `minikube start` flags of a fresh profile (cluster-up.sh) and of restarting a stopped one (ownership check below).
# --container-runtime=docker: cluster-up.sh pushes to the registry addon through `minikube docker-env`, which needs dockerd on
# the node; newer minikube (v1.39) defaults to containerd, where that push fails.
# --keep-context: `minikube start` otherwise switches the shared kubeconfig's current-context to this profile, silently
# redirecting every unpinned kubectl the user runs afterwards (e.g. at their live install). The harness pins --context on
# every call, so it never needs the switch. `minikube delete` only clears current-context when it named the deleted profile.
HARNESS_MINIKUBE_START_ARGS=(--driver=docker --container-runtime=docker --cni=cilium --keep-context "--subnet=${HARNESS_SUBNET}"
  "--memory=${KUBECLAW_E2E_MEMORY:-8192}" "--cpus=${KUBECLAW_E2E_CPUS:-4}")

# The user's live install on this host. Never a harness profile, whatever KUBECLAW_E2E_FORCE_RECREATE says.
HARNESS_PROTECTED_PROFILE="kubeclaw-local"
HARNESS_PROTECTED_SUBNET="192.168.59.0/24"
harness_refuse_live_install() {
  if [ "${PROFILE}" = "${HARNESS_PROTECTED_PROFILE}" ]; then
    echo "REFUSING: '${HARNESS_PROTECTED_PROFILE}' is the user's live install, never an e2e profile; no override (KUBECLAW_E2E_FORCE_RECREATE does not apply)." >&2
    return 1
  fi
}

# The subnet / fixture settings must be consistent (cluster-up.sh and cluster-refresh.sh call this before any change).
harness_check_shard_config() {
  harness_refuse_live_install || return 1
  # No leading zeros: bash arithmetic would read 058 as octal (harness_ip_to_int).
  local octet='(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9][0-9]|[0-9])'
  if ! [[ "${HARNESS_SUBNET}" =~ ^${octet}\.${octet}\.${octet}\.0/24$ ]]; then
    echo "REFUSING: KUBECLAW_E2E_SUBNET='${HARNESS_SUBNET}' is not an IPv4 a.b.c.0/24 without leading zeros (the overlay rewrite works on the first three octets)." >&2
    return 1
  fi
  if [ "${HARNESS_SUBNET}" = "${HARNESS_PROTECTED_SUBNET}" ]; then
    echo "REFUSING: ${HARNESS_PROTECTED_SUBNET} is the docker subnet of the user's live install (${HARNESS_PROTECTED_PROFILE}); no override." >&2
    return 1
  fi
  case "${HARNESS_HOST_FIXTURES}" in 0 | 1) ;; *)
    echo "REFUSING: KUBECLAW_E2E_HOST_FIXTURES='${HARNESS_HOST_FIXTURES}' must be 0 or 1." >&2
    return 1 ;;
  esac
  case "${HARNESS_COORDINATOR_REPLICAS}" in 1 | 2 | 3) ;; *)
    echo "REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS='${HARNESS_COORDINATOR_REPLICAS}' must be 1, 2 or 3." >&2
    return 1 ;;
  esac
  case "${HARNESS_DATA_PLANE}" in rust | envoy) ;; *)
    echo "REFUSING: KUBECLAW_E2E_DATA_PLANE='${HARNESS_DATA_PLANE}' must be rust or envoy." >&2
    return 1 ;;
  esac
  case "${HARNESS_HUBBLE}" in 0 | 1) ;; *)
    echo "REFUSING: KUBECLAW_E2E_HUBBLE='${HARNESS_HUBBLE}' must be 0 or 1." >&2
    return 1 ;;
  esac
  if [ "${HARNESS_DATA_PLANE}" = envoy ] && [ "${HARNESS_COORDINATOR_REPLICAS}" != 1 ]; then
    echo "REFUSING: KUBECLAW_E2E_DATA_PLANE=envoy runs on the single-replica profile only" >&2
    return 1
  fi
  if [ "${HARNESS_COORDINATOR_REPLICAS}" = 3 ] && [ "${HARNESS_HOST_FIXTURES}" = 1 ]; then
    echo "REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS=3 is the HA profile, which is fixture-less (HA-D28: it replaces shard 2):" >&2
    echo "  set KUBECLAW_E2E_HOST_FIXTURES=0 (and KUBECLAW_E2E_PROFILE=kubeclaw-e2e-2 with its own KUBECLAW_E2E_SUBNET)." >&2
    return 1
  fi
  if [ "${HARNESS_HOST_FIXTURES}" = 1 ] && [ "${HARNESS_SUBNET}" != "${HARNESS_FIXTURE_SUBNET}" ]; then
    echo "REFUSING: the host fixtures live at fixed ${HARNESS_FIXTURE_SUBNET%.0/24}.10-.13 addresses that the tests dial literally, so a" >&2
    echo "  profile on ${HARNESS_SUBNET} must be fixture-less: set KUBECLAW_E2E_HOST_FIXTURES=0 (see e2e/shards-up.sh)." >&2
    return 1
  fi
}

harness_ip_to_int() {
  local IFS=. a b c d
  read -r a b c d <<<"$1"
  echo $(((a << 24) | (b << 16) | (c << 8) | d))
}

# A fixture-less profile needs the fixture profile's acme.test CA for its dynamic-ca Secret: checked before any change.
harness_check_fixture_ca() {
  [ "${HARNESS_HOST_FIXTURES}" = 0 ] || return 0
  if [ ! -s "${HARNESS_ACME_TLS_DIR}/ca.pem" ] || [ ! -r "${HARNESS_ACME_TLS_DIR}/ca.pem" ]; then
    echo "REFUSING: a fixture-less profile makes its dynamic-ca Secret from the fixture profile's ${HARNESS_ACME_TLS_DIR}/ca.pem," >&2
    echo "  which is missing. Bring the fixture profile up first (e2e/cluster-up.sh on 192.168.58.0/24), or point" >&2
    echo "  KUBECLAW_E2E_ACME_TLS_DIR at the directory it was brought up with." >&2
    return 1
  fi
}

# The e2e Ergo IRC server (ergo-ext, 192.168.58.12) and its TLS material in HARNESS_ERGO_TLS_DIR: a fresh CA + server
# cert, a derived ircd.yaml, and the container bind-mounting the directory at /ircd. Called by cluster-up.sh's
# host_fixtures_up, and by cluster-refresh.sh when the running ergo-ext does not mount HARNESS_ERGO_TLS_DIR or its CA is
# gone (harness_ergo_current). The body is cluster-up.sh's original top-level code, unindented on purpose.
harness_ergo_up() {
# IRC channel (I3/I12/I17): `irc-ergo`'s target, on the SAME docker bridge
# and for the identical "off-cluster, so a Tunnel connect is ever allowed
# to succeed" reason as tcp-echo-ext above -- see that block's comment.
# 192.168.58.12 is the next free address after .10 (range-target-ext) and
# .11 (tcp-echo-ext). This is a REAL ghcr.io/ergochat/ergo server, not a
# stub, pinned by its multi-arch INDEX digest (verified with `docker buildx
# imagetools inspect ghcr.io/ergochat/ergo:v2.14.0` against the platform
# this host's docker actually runs) so the same reference resolves on any
# architecture, unlike a single-platform manifest digest.
ERGO_IMAGE="ghcr.io/ergochat/ergo:v2.14.0@sha256:ef4040d18044a53c8c995defb3159018cf2e83030e5db068c3976d9343c826a5"
echo "== generating a self-signed CA + server cert for the e2e Ergo server (SAN IP:192.168.58.12) =="
# Kept OUTSIDE every checkout (HARNESS_ERGO_TLS_DIR) and regenerated fresh
# every bring-up -- never committed. Task 7's e2e test setup reads ERGO_TLS_DIR/ca.pem to create
# the channel-irc-ca Secret the adapter mounts (KUBECLAW_IRC_CA_FILE);
# cluster-up.sh itself does NOT create that Secret (controller ruling).
ERGO_TLS_DIR="${HARNESS_ERGO_TLS_DIR}"
harness_check_tls_dir "${ERGO_TLS_DIR}" HARNESS_ERGO_TLS_DIR
rm -rf "${ERGO_TLS_DIR}"
mkdir -p "${ERGO_TLS_DIR}"
openssl genrsa -out "${ERGO_TLS_DIR}/ca-key.pem" 2048 >/dev/null 2>&1
openssl req -x509 -new -nodes -key "${ERGO_TLS_DIR}/ca-key.pem" -sha256 -days 3650 \
  -subj "/CN=KubeClaw E2E IRC CA" -out "${ERGO_TLS_DIR}/ca.pem" >/dev/null 2>&1
openssl genrsa -out "${ERGO_TLS_DIR}/privkey.pem" 2048 >/dev/null 2>&1
openssl req -new -key "${ERGO_TLS_DIR}/privkey.pem" -subj "/CN=192.168.58.12" \
  -out "${ERGO_TLS_DIR}/server.csr" >/dev/null 2>&1
openssl x509 -req -in "${ERGO_TLS_DIR}/server.csr" \
  -CA "${ERGO_TLS_DIR}/ca.pem" -CAkey "${ERGO_TLS_DIR}/ca-key.pem" -CAcreateserial \
  -out "${ERGO_TLS_DIR}/fullchain.pem" -days 3650 -sha256 \
  -extfile <(printf "subjectAltName=IP:192.168.58.12") >/dev/null 2>&1
rm -f "${ERGO_TLS_DIR}/server.csr"
# Private keys, not just the certs -- 0600 (owner read/write only), same
# posture as any other key material this repo generates.
chmod 600 "${ERGO_TLS_DIR}/ca-key.pem" "${ERGO_TLS_DIR}/privkey.pem"

echo "== writing the e2e Ergo config (I12: registration enabled, no email verification) =="
# Start from Ergo's OWN default.yaml (extracted from the image, not
# hand-copied into this script) and change the minimum:
#   - network.name / server.name: cosmetic, but server.name defaults to
#     "ergo.test", which is confusing sitting next to a real IP-addressed
#     e2e fixture.
#   - server.casemapping: "ascii" (default) -> "rfc1459". Verified live
#     (RPL_ISUPPORT CASEMAPPING=rfc1459, e2e run 2026-09-26) that Ergo
#     v2.14.0 ships "rfc1459" as a first-class option (its own
#     default.yaml documents it as one of five: ascii/precis/permissive/
#     rfc1459/rfc1459-strict) -- an EXACT match for this adapter's own
#     rfc1459_fold nick comparison (reference/channel-irc/src/lib.rs), not
#     just an ASCII approximation of it.
#   - accounts.registration.enabled / .allow-before-connect / .email-
#     verification.enabled are ALREADY true/true/false in Ergo's own
#     default.yaml (I12) -- nothing to change there. Likewise the :6697
#     TLS listener (cert/key: fullchain.pem/privkey.pem, relative to the
#     image's WORKDIR /ircd) and datastore.path (ircd.db, same directory)
#     are already exactly what this bind mount provides, so no listeners/
#     datastore edit is needed either.
#   - languages.path ("languages", relative) resolves against WORKDIR
#     /ircd, where our own config/cert/db live, not the image's
#     /ircd-bin/languages -- the SAME fix the image's own /ircd-bin/run.sh
#     applies via awk when it generates a config, applied here by hand
#     since we supply ircd.yaml directly and its own auto-generation path
#     never runs.
# account-tag/message-tags (I14) are core IRCv3 capabilities Ergo always
# advertises -- not configurable, so nothing to set. Verified live via a
# raw CAP LS 302 against the running server (account-tag and message-tags
# both present).
host_docker run --rm --entrypoint cat "${ERGO_IMAGE}" /ircd-bin/default.yaml > "${ERGO_TLS_DIR}/ircd.yaml"
sed -i \
  -e 's/^    name: ErgoTest$/    name: KubeClawE2E/' \
  -e 's/^    name: ergo\.test$/    name: 192.168.58.12/' \
  -e 's/casemapping: "ascii"/casemapping: "rfc1459"/' \
  -e 's/^    path: languages$/    path: \/ircd-bin\/languages/' \
  "${ERGO_TLS_DIR}/ircd.yaml"

echo "== verifying the derived Ergo config kept every setting this e2e depends on =="
# Fix round 1 (quality review): none of the 4 sed edits above was ever
# checked -- a future Ergo image bump could rename or reformat any of the
# strings they target and every sed would silently become a no-op (`set
# -euo pipefail` does not catch a sed that matched zero lines). Flatten
# the derived YAML into fully-qualified "dotted.path=value" lines, keyed
# by indentation depth (not a plain grep), so that e.g.
# accounts.registration.enabled and accounts.registration.email-
# verification.enabled -- two different keys both literally named
# "enabled", one nested inside the other -- can never be confused with
# each other, with a comment, or with an unrelated section. No new tool
# added: mawk (checked live on this host) is enough.
ERGO_YAML_FLAT="$(awk '
{
    line = $0
    if (line ~ /^[ \t]*$/) next
    match(line, /^ */)
    indent = RLENGTH
    rest = substr(line, indent + 1)
    if (rest ~ /^#/) next
    depth = int(indent / 4)
    if (rest ~ /^"[^"]*":/) {
        # a quoted key, e.g. ":6697": -- find the SECOND quote, not the
        # first ":", since the key content itself contains a colon.
        p2 = index(substr(rest, 2), "\"") + 1
        key = substr(rest, 1, p2)
        rem = substr(rest, p2 + 2)
        sub(/^[ \t]*/, "", rem)
        val = rem
    } else if (rest ~ /^[A-Za-z0-9_.-]+:/) {
        colonpos = index(rest, ":")
        key = substr(rest, 1, colonpos - 1)
        rem = substr(rest, colonpos + 1)
        sub(/^[ \t]*/, "", rem)
        val = rem
    } else {
        next
    }
    sub(/[ \t]+#.*$/, "", val)
    path_at[depth] = key
    for (d = depth + 1; d in path_at; d++) delete path_at[d]
    full = path_at[0]
    for (d = 1; d <= depth; d++) full = full "." path_at[d]
    print full "=" val
}
' "${ERGO_TLS_DIR}/ircd.yaml")"

ergo_config_requires() {
  # $1: the exact "dotted.path=value" line that must be present verbatim.
  if ! grep -qxF "$1" <<<"${ERGO_YAML_FLAT}"; then
    echo "FATAL: derived Ergo config ${ERGO_TLS_DIR}/ircd.yaml is missing '$1' -- either a sed edit above silently became a no-op, or an inherited Ergo default changed. Refusing to start ergo-ext against a config that no longer matches what this e2e setup verified live (I12/I14/I17)." >&2
    exit 1
  fi
}

# The four values this script itself sed'd in above:
ergo_config_requires 'network.name=KubeClawE2E'
ergo_config_requires 'server.name=192.168.58.12'
ergo_config_requires 'server.casemapping="rfc1459"'
ergo_config_requires 'languages.path=/ircd-bin/languages'
# The inherited Ergo defaults this e2e setup depends on and never edits --
# a TLS listener on :6697, SASL/account authentication, and registration
# enabled with email verification off (I12):
ergo_config_requires 'server.listeners.":6697".tls.cert=fullchain.pem'
ergo_config_requires 'server.listeners.":6697".tls.key=privkey.pem'
ergo_config_requires 'accounts.authentication-enabled=true'
ergo_config_requires 'accounts.registration.enabled=true'
ergo_config_requires 'accounts.registration.email-verification.enabled=false'

echo "== starting the e2e Ergo IRC server on the profile's docker bridge =="
# No entrypoint override: the image's own /ircd-bin/run.sh already does
# exactly what's needed here when /ircd/ircd.yaml pre-exists (skips its own
# config generation) and /ircd/fullchain.pem+privkey.pem pre-exist ("ergo
# mkcerts" logs "Preexisting TLS cert and/or key files", verified live, and
# leaves them alone) -- then `exec ergo run` picks up ./ircd.yaml (its
# documented default --conf) relative to WORKDIR /ircd. The mount is
# read-write (not :ro): Ergo writes its datastore (ircd.db) into the same
# directory on first run.
harness_rm_container ergo-ext
host_docker run -d --name ergo-ext --label kubeclaw.e2e=1 \
  --network "${PROFILE}" --ip 192.168.58.12 \
  -v "${ERGO_TLS_DIR}:/ircd" \
  "${ERGO_IMAGE}"
}

# Refuses to rm -rf a TLS directory that is not an absolute path at least two levels deep ($1: the directory, $2: its name).
harness_check_tls_dir() {
  case "$1" in
    /*/*) ;;
    *) echo "REFUSING: $2 '$1' must be an absolute path at least two levels deep" >&2; exit 1 ;;
  esac
}

# 0 when acme-https-ext bind-mounts HARNESS_ACME_TLS_DIR at /tls and that directory still holds the CA, leaf and key it
# serves. One started from a since-deleted worktree, or from a checkout's e2e/.acme-tls (the pre-2026-11-29 location), is
# not current.
harness_acme_current() {
  local src
  src="$(host_docker inspect -f '{{range .Mounts}}{{if eq .Destination "/tls"}}{{.Source}}{{end}}{{end}}' acme-https-ext 2>/dev/null || true)"
  [ "${src}" = "${HARNESS_ACME_TLS_DIR}" ] && [ -s "${HARNESS_ACME_TLS_DIR}/ca.pem" ] && [ -s "${HARNESS_ACME_TLS_DIR}/server.pem" ] \
    && [ -s "${HARNESS_ACME_TLS_DIR}/server-key.pem" ]
}

# 0 when ergo-ext bind-mounts HARNESS_ERGO_TLS_DIR at /ircd and that directory still holds the CA and server cert the
# tests read (e2e/tests/irc.rs). A container started from a since-deleted worktree, or from another checkout's
# e2e/.ergo-tls (the pre-2026-11-29 location), is not current.
harness_ergo_current() {
  local src
  src="$(host_docker inspect -f '{{range .Mounts}}{{if eq .Destination "/ircd"}}{{.Source}}{{end}}{{end}}' ergo-ext 2>/dev/null || true)"
  [ "${src}" = "${HARNESS_ERGO_TLS_DIR}" ] && [ -s "${HARNESS_ERGO_TLS_DIR}/ca.pem" ] && [ -s "${HARNESS_ERGO_TLS_DIR}/fullchain.pem" ]
}

# Refuses when another docker network (any name but this profile's own, which a recreate deletes first) overlaps the
# subnet: minikube would otherwise fail late, or the profile would share addresses with someone else's network.
harness_check_subnet_free() {
  local names name subnets cidr base bits lo hi olo ohi
  olo="$(harness_ip_to_int "${HARNESS_SUBNET%/*}")"
  ohi=$((olo + 255))
  names="$(host_docker network ls --format '{{.Name}}')" || {
    echo "REFUSING: 'docker network ls' failed, so it cannot be told whether ${HARNESS_SUBNET} is free." >&2
    return 1
  }
  for name in ${names}; do
    [ "${name}" != "${PROFILE}" ] || continue
    subnets="$(host_docker network inspect -f '{{range .IPAM.Config}}{{.Subnet}} {{end}}' "${name}")" || {
      echo "REFUSING: 'docker network inspect ${name}' failed." >&2
      return 1
    }
    for cidr in ${subnets}; do
      [[ "${cidr}" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+/[0-9]+$ ]] || continue # IPv6
      base="$(harness_ip_to_int "${cidr%/*}")"
      bits="${cidr#*/}"
      lo=$((base & ~((1 << (32 - bits)) - 1) & 0xffffffff))
      hi=$((lo + (1 << (32 - bits)) - 1))
      if [ "${lo}" -le "${ohi}" ] && [ "${olo}" -le "${hi}" ]; then
        echo "REFUSING: subnet ${HARNESS_SUBNET} for profile ${PROFILE} overlaps docker network '${name}' (${cidr})." >&2
        echo "  Pick a free one with KUBECLAW_E2E_SUBNET=a.b.c.0/24 (e2e/shards-up.sh uses 192.168.(58+i).0/24 for shard i)." >&2
        return 1
      fi
    done
  done
}

# Non-system namespaces in a `kubectl get namespaces -o name` listing that are not part of the harness, one per line.
harness_foreign_namespaces() {
  local ns
  while IFS= read -r ns; do
    ns="${ns#namespace/}"
    case "${ns}" in
      "" | default | kube-* | cilium-secrets) ;;
      # The capability tests' own namespaces (EXT_NS / NS constants in e2e/tests; harness_safety pins this list): a
      # teardown deletes them asynchronously, so one can still be Terminating when the next refresh or bring-up looks.
      kubeclaw-e2e-ext | kubeclaw-e2e-proxy | kubeclaw-e2e-health) ;;
      # The Cilium flow reader's namespace (e2e/with-hubble/*; egress_cni applies it itself when KUBECLAW_E2E_HUBBLE=0).
      kubeclaw-flow-reader) ;;
      kubeclaw-e2e | kubeclaw-secrets | kubeclaw-secrets-external | "${NAMESPACE}") ;;
      *) echo "${ns}" ;;
    esac
  done <<<"$1"
}

harness_refuse_profile() {
  echo "REFUSING to delete minikube profile '${PROFILE}': $1" >&2
  echo "  If it really is disposable, re-run with KUBECLAW_E2E_FORCE_RECREATE=1." >&2
  return 1
}

# Refuses (non-zero) unless it can positively establish that the profile is absent or holds only harness namespaces.
# A failed probe is never read as "absent" and a failed listing is never read as "empty".
harness_check_profile_ownership() {
  [ "${KUBECLAW_E2E_FORCE_RECREATE:-}" = 1 ] && return 0
  local profiles status listing foreign
  if ! profiles="$(minikube profile list -o json 2>&1)"; then
    harness_refuse_profile "'minikube profile list' failed, so it cannot be told whether the profile exists (${profiles})."
    return 1
  fi
  grep -Eq "\"Name\": *\"${PROFILE}\"" <<<"${profiles}" || return 0 # positively absent

  if ! listing="$(kubectl get namespaces -o name 2>&1)"; then
    status="$(minikube status -p "${PROFILE}" --format='{{.Host}}' 2>/dev/null || true)"
    if [[ "${status}" == *Stopped* ]]; then
      if dry_run; then
        harness_refuse_profile "it is stopped, so its namespaces cannot be checked (a dry run does not start it)."
        return 1
      fi
      echo "== profile ${PROFILE} is stopped: starting it (non-destructive) to check what it holds ==" >&2
      if ! minikube start -p "${PROFILE}" "${HARNESS_MINIKUBE_START_ARGS[@]}" >&2; then
        harness_refuse_profile "it is stopped and 'minikube start' failed."
        return 1
      fi
      listing="$(kubectl get namespaces -o name 2>&1)" || {
        harness_refuse_profile "its namespaces cannot be listed after starting it (${listing})."
        return 1
      }
    else
      harness_refuse_profile "its namespaces cannot be listed (${listing})."
      return 1
    fi
  fi
  foreign="$(harness_foreign_namespaces "${listing}")"
  if [ -n "${foreign}" ]; then
    echo "REFUSING to delete minikube profile '${PROFILE}': it holds namespaces that are not part of the e2e harness:" >&2
    echo "${foreign}" | sed 's/^/    /' >&2
    echo "  Another install lives in this profile. Use a different profile (KUBECLAW_E2E_PROFILE=...), or if it is disposable," >&2
    echo "  re-run with KUBECLAW_E2E_FORCE_RECREATE=1." >&2
    return 1
  fi
}

# Host docker containers this harness may remove: those labelled kubeclaw.e2e=1, or any with KUBECLAW_E2E_ADOPT=1.
harness_container_removable() {
  local name="$1" label
  label="$(host_docker inspect -f "{{index .Config.Labels \"${HARNESS_LABEL}\"}}" "${name}" 2>/dev/null)" || return 0 # absent: nothing to remove
  [ "${label}" = 1 ] && return 0
  [ "${KUBECLAW_E2E_ADOPT:-}" = 1 ] && return 0
  return 1
}

# True when the container exists and is attached to this profile's docker network.
harness_container_on_profile_network() {
  local nets
  nets="$(host_docker inspect -f '{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}' "$1" 2>/dev/null)" || return 1
  [[ " ${nets} " == *" ${PROFILE} "* ]]
}

# The HARNESS_CONTAINERS this script may remove, per HARNESS_CONTAINER_SCOPE (one per line).
harness_owned_containers() {
  local name
  for name in "${HARNESS_CONTAINERS[@]}"; do
    case "${HARNESS_CONTAINER_SCOPE}" in
      all) echo "${name}" ;;
      none) ;;
      profile-network) if harness_container_on_profile_network "${name}"; then echo "${name}"; fi ;;
      *) echo "harness: unknown HARNESS_CONTAINER_SCOPE ${HARNESS_CONTAINER_SCOPE}" >&2; return 1 ;;
    esac
  done
}

harness_check_containers() {
  local name bad=0 owned
  owned="$(harness_owned_containers)" || return 1
  for name in ${owned}; do
    if ! harness_container_removable "${name}"; then
      echo "REFUSING to remove docker container '${name}': it does not carry the label ${HARNESS_LABEL}=1, so this harness did not create it." >&2
      bad=1
    fi
  done
  if [ "${bad}" = 1 ]; then
    echo "  Containers made by an older harness have no label. If they are yours to remove (the first run on a host that predates" >&2
    echo "  the label), re-run once with KUBECLAW_E2E_ADOPT=1; later runs label them and need no flag." >&2
    return 1
  fi
}

# All safety checks, run BEFORE anything is changed. Exits the calling script when one fails.
harness_preflight() {
  harness_refuse_live_install || exit 1
  harness_check_run_dir || exit 1
  harness_check_profile_ownership || exit 1
  harness_check_containers || exit 1
}

harness_docker_rm() { host_docker rm -f "$1" >/dev/null 2>&1; }

# Removes one harness container (re-checks removability, so a direct caller is guarded too).
harness_rm_container() {
  local name="$1"
  if ! harness_container_removable "${name}"; then
    echo "REFUSING to remove docker container '${name}' (no ${HARNESS_LABEL}=1 label; see KUBECLAW_E2E_ADOPT=1)" >&2
    exit 1
  fi
  do_destructive "docker rm -f ${name}" harness_docker_rm "${name}" || true
}

# The PID directory must be ours alone: not a symlink, owned by this uid.
harness_check_run_dir() {
  [ -e "${RUN_DIR}" ] || [ -L "${RUN_DIR}" ] || return 0
  if [ -L "${RUN_DIR}" ] || [ ! -d "${RUN_DIR}" ] || [ "$(stat -c %u "${RUN_DIR}")" != "$(id -u)" ] || [ -L "${PID_FILE}" ]; then
    echo "REFUSING to use ${RUN_DIR}: it is a symlink or not a directory owned by uid $(id -u) (port-forward PID file)." >&2
    return 1
  fi
}

# Stops exactly the port-forwards the harness recorded in PID_FILE: a PID is killed only while it is alive, owned by this
# uid, and its command line is still `kubectl --context <PROFILE> ... port-forward ...` (guards against PID reuse).
harness_stop_port_forwards() {
  harness_check_run_dir || exit 1
  [ -f "${PID_FILE}" ] || return 0
  local pid cmdline
  while IFS= read -r pid; do
    case "${pid}" in "" | *[!0-9]*) continue ;; esac
    [ -r "/proc/${pid}/cmdline" ] || continue # gone
    [ "$(stat -c %u "/proc/${pid}" 2>/dev/null)" = "$(id -u)" ] || continue
    cmdline="$(tr '\0' ' ' <"/proc/${pid}/cmdline" 2>/dev/null)" || continue
    case "${cmdline}" in
      *"--context ${PROFILE} "*port-forward* | *port-forward*"--context ${PROFILE} "*)
        do_destructive "kill ${pid} (recorded port-forward)" kill "${pid}" 2>/dev/null || true ;;
    esac
  done <"${PID_FILE}"
  dry_run || rm -f "${PID_FILE}"
}

harness_delete_profile() {
  do_destructive "minikube delete -p ${PROFILE}" minikube delete -p "${PROFILE}"
}

# The profile node's own dockerd (not the host's): captured first so a failing docker-env is an error, and applied in a
# subshell so the caller's DOCKER_HOST is never left pointing at the node.
node_docker() {
  local env_out
  env_out="$(minikube -p "${PROFILE}" docker-env)" || { echo "minikube -p ${PROFILE} docker-env failed" >&2; return 1; }
  ( eval "${env_out}"; [ -n "${DOCKER_HOST:-}" ] || { echo "docker-env did not set DOCKER_HOST" >&2; exit 1; }; docker "$@" )
}

# ---------- background steps (cluster-up.sh, cluster-refresh.sh, shards-up.sh) ----------
# `set -e` does not reach a background job, so every one is started with harness_bg and MUST be collected with harness_wait,
# which waits on that PID, replays its log (prefixed with its name) and exits the script when it failed. harness_check_bg
# (called while the script waits on something else, e.g. Cilium) collects a step that already FAILED, so a broken pull is
# reported at once instead of after the wait. Each step runs in its own process group (job control on around the spawn, as
# gate.sh does), so harness_kill_bg (an EXIT trap) stops a step and everything it started with one group signal: TERM, a 2 s
# grace, then KILL. No process-tree walk, no pattern matching, no pkill.
declare -gA HARNESS_BG_PID=() HARNESS_BG_T0=() HARNESS_BG_RC=()
HARNESS_BG_DIR="${RUN_DIR}/bringup"

harness_bg() {
  local name="$1" had_m=0
  shift
  mkdir -p "${HARNESS_BG_DIR}"
  [[ $- == *m* ]] && had_m=1
  set -m
  "$@" >"${HARNESS_BG_DIR}/${name}.log" 2>&1 </dev/null &
  HARNESS_BG_PID[${name}]=$!
  [ "${had_m}" = 1 ] || set +m
  HARNESS_BG_T0[${name}]=${SECONDS}
  echo "== background: ${name} started (pid ${HARNESS_BG_PID[${name}]}, log ${HARNESS_BG_DIR}/${name}.log) =="
}

# Waits for one step and replays its log; returns its exit status (harness_wait is the exiting form).
harness_collect() {
  local name="$1" pid rc=0
  pid="${HARNESS_BG_PID[${name}]:-}"
  [ -n "${pid}" ] || { echo "harness_wait: no background step named ${name}" >&2; return 1; }
  if [ -n "${HARNESS_BG_RC[${name}]:-}" ]; then rc="${HARNESS_BG_RC[${name}]}"; else wait "${pid}" || rc=$?; fi
  unset "HARNESS_BG_PID[${name}]" "HARNESS_BG_RC[${name}]"
  sed "s/^/[${name}] /" "${HARNESS_BG_DIR}/${name}.log" || true
  if [ "${rc}" -ne 0 ]; then
    echo "FATAL: background step ${name} failed (exit ${rc}); its log is above and in ${HARNESS_BG_DIR}/${name}.log" >&2
    return "${rc}"
  fi
  echo "== background: ${name} done ($((SECONDS - HARNESS_BG_T0[${name}])) s) =="
}

harness_wait() {
  harness_collect "$1" || exit 1
}

# Non-zero (after replaying its log) when any step has already ended with a failure; a step that ended well is left for
# its harness_wait.
harness_check_bg() {
  local name pid rc
  for name in "${!HARNESS_BG_PID[@]}"; do
    [ -z "${HARNESS_BG_RC[${name}]:-}" ] || continue
    pid="${HARNESS_BG_PID[${name}]}"
    kill -0 "${pid}" 2>/dev/null && continue
    rc=0
    wait "${pid}" || rc=$?
    HARNESS_BG_RC[${name}]="${rc}"
    if [ "${rc}" != 0 ]; then harness_collect "${name}" || true; return 1; fi
  done
}

# Runs CMD in the foreground while polling the background steps every 5 s (harness_check_bg); returns CMD's status.
harness_while_bg() {
  local pid rc=0
  "$@" &
  pid=$!
  while kill -0 "${pid}" 2>/dev/null; do
    harness_check_bg || { kill "${pid}" 2>/dev/null; exit 1; }
    sleep 5 &
    wait $! || true
  done
  wait "${pid}" || rc=$?
  return "${rc}"
}

harness_kill_group() {
  local n=0
  kill -TERM -- "-$1" 2>/dev/null || return 0
  while kill -0 -- "-$1" 2>/dev/null && [ "${n}" -lt 20 ]; do sleep 0.1; n=$((n + 1)); done
  kill -KILL -- "-$1" 2>/dev/null || true
}

harness_kill_bg() {
  local name
  for name in "${!HARNESS_BG_PID[@]}"; do
    [ -z "${HARNESS_BG_RC[${name}]:-}" ] || continue
    echo "== background: stopping ${name} (the script is exiting before it was collected) ==" >&2
    harness_kill_group "${HARNESS_BG_PID[${name}]}"
  done
}

# ---------- overlay ----------
# The e2e overlay and the secret-namespaces kustomization, applied by cluster-up.sh and re-applied by cluster-refresh.sh.
# The apply output is printed and also left in HARNESS_APPLY_OUT so a caller can see what changed.
HARNESS_APPLY_OUT=""
#
# On a profile whose subnet is not 192.168.58.0/24 (a fixture-less shard) every "192.168.58." in the rendered objects
# becomes the profile's own prefix. What that touches: the fixture addresses .10-.14 (catalog Range/Tunnel/Public/Tcp
# entries, fake-public-dns A records, broker-egress and egress-profiles ipBlocks, service-policy allow_private_cidrs) and
# the node subnet itself (range-probe, the broker-egress /24). None of them is needed for the broker or coordinator to
# start (the broker only checks that a Range cidr is disjoint from KUBECLAW_INTERNAL_RANGES, which holds for any
# 192.168.x subnet), and every test that dials them is pinned to the fixture shard (e2e/gate/shard1-only.txt). The rewrite
# is isolation, not function: without it a shard's catalog and NetworkPolicies would name the fixture shard's live
# containers, and only docker's inter-bridge isolation would keep a shard's broker from reaching them.
harness_render_rewrite() {
  if [ "${HARNESS_SUBNET_PREFIX}" = "${HARNESS_FIXTURE_SUBNET%.0/24}" ]; then cat; else sed "s/192\.168\.58\./${HARNESS_SUBNET_PREFIX}./g"; fi
}

harness_apply_kustomization() {
  if [ "${HARNESS_SUBNET_PREFIX}" = "${HARNESS_FIXTURE_SUBNET%.0/24}" ]; then
    kubectl apply -k "$1"
  else
    kubectl kustomize "$1" | harness_render_rewrite | kubectl apply -f -
  fi
}

# The overlay directory (under e2e/) the coordinator replica count selects.
harness_overlay_dir() {
  case "${HARNESS_DATA_PLANE}" in rust | envoy) ;; *)
    echo "REFUSING: KUBECLAW_E2E_DATA_PLANE='${HARNESS_DATA_PLANE}' must be rust or envoy." >&2
    return 1 ;;
  esac
  if [ "${HARNESS_DATA_PLANE}" = envoy ] && [ "${HARNESS_COORDINATOR_REPLICAS}" != 1 ]; then
    echo "REFUSING: KUBECLAW_E2E_DATA_PLANE=envoy runs on the single-replica profile only" >&2
    return 1
  fi
  case "${HARNESS_COORDINATOR_REPLICAS}" in
    1) if [ "${HARNESS_DATA_PLANE}" = envoy ]; then echo manifests-envoy; else echo manifests; fi ;;
    2) echo manifests-replicas ;;
    3) echo manifests-ha ;;
    *)
      echo "REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS='${HARNESS_COORDINATOR_REPLICAS}' must be 1, 2 or 3." >&2
      return 1
      ;;
  esac
}

# The coordinator mode the selected overlay runs: the 2- and 3-replica overlays set KUBECLAW_COORDINATOR_MODE=active, the
# single-replica one leaves the default (single).
harness_overlay_mode() {
  case "${HARNESS_COORDINATOR_REPLICAS}" in
    1) echo single ;;
    2 | 3) echo active ;;
    *)
      echo "REFUSING: KUBECLAW_E2E_COORDINATOR_REPLICAS='${HARNESS_COORDINATOR_REPLICAS}' must be 1, 2 or 3." >&2
      return 1
      ;;
  esac
}

# A mode switch is a full stop (docs/INSTALL.md, "Running several coordinators (active mode)"), and the product enforces it: new
# active pods wait not Ready while a single-mode coordinator is alive, and the HA overlay's RollingUpdate (maxUnavailable 0) never
# removes that old pod, so applying the HA overlay over a single-mode profile would wedge the rollout. When the live Deployment's
# mode differs from the overlay's, scale the coordinator to 0 and wait (300 s deadline) until no coordinator pod is left; the
# apply then brings the overlay's replicas back. No Deployment yet (a fresh profile) or the same mode: nothing to do.
harness_full_stop_on_mode_switch() {
  local live want deadline
  live="$(kubectl get deployment coordinator -n "${NAMESPACE}" --ignore-not-found \
    -o 'jsonpath={.metadata.name}|{.spec.template.spec.containers[?(@.name=="coordinator")].env[?(@.name=="KUBECLAW_COORDINATOR_MODE")].value}')"
  [ -n "${live}" ] || return 0
  live="${live#*|}"
  [ -n "${live}" ] || live=single
  want="$(harness_overlay_mode)"
  [ "${live}" != "${want}" ] || return 0
  echo "== coordinator mode ${live} -> ${want}: a full stop first (scale to 0, wait until no coordinator pod is left) =="
  kubectl scale deployment/coordinator -n "${NAMESPACE}" --replicas=0 >/dev/null
  deadline=$((SECONDS + 300))
  while [ -n "$(kubectl get pods -l app=coordinator -n "${NAMESPACE}" -o name)" ]; do
    if [ "${SECONDS}" -ge "${deadline}" ]; then
      echo "REFUSING: coordinator pods still exist 300 s after scaling to 0 for the ${live} -> ${want} mode switch." >&2
      return 1
    fi
    sleep 2
  done
}

# The directory (under e2e/) harness_apply_overlay applies: the overlay, or its with-hubble layer (the overlay plus the flow reader)
# unless KUBECLAW_E2E_HUBBLE=0. harness_overlay_dir stays the overlay itself (mode and shape checks key on it).
harness_layer_dir() {
  local overlay
  overlay="$(harness_overlay_dir)" || return 1
  case "${HARNESS_HUBBLE}" in
    1) echo "with-hubble/${overlay}" ;;
    0) echo "${overlay}" ;;
    *)
      echo "REFUSING: KUBECLAW_E2E_HUBBLE='${HARNESS_HUBBLE}' must be 0 or 1." >&2
      return 1
      ;;
  esac
}

harness_apply_overlay() {
  local dir="${BASH_SOURCE[0]%/*}" out overlay
  overlay="$(harness_layer_dir)" || return 1
  harness_full_stop_on_mode_switch || return 1
  echo "== applying the e2e overlay e2e/${overlay} (deploy/base + fixtures, ${HARNESS_COORDINATOR_REPLICAS} coordinator replica(s))$([ "${HARNESS_SUBNET}" = "${HARNESS_FIXTURE_SUBNET}" ] || echo ", 192.168.58.x rewritten to ${HARNESS_SUBNET_PREFIX}.x") =="
  out="$(harness_apply_kustomization "${dir}/${overlay}")"
  echo "== applying the secret namespaces + broker RBAC (secret backends) =="
  out+=$'\n'"$(harness_apply_kustomization "${dir}/secret-namespaces")"
  printf '%s\n' "${out}"
  HARNESS_APPLY_OUT="${out}"
  # `kubectl apply -k` never removes env it did not own: a test killed before its restore guard ran leaves the variables it added
  # with `kubectl set env` on the Deployment. A trailing `-` unsets a variable; unsetting an absent one changes nothing (no rollout).
  # Every profile unsets the test-hook variables (KUBECLAW_UNSTABLE_TEST_HOOKS, KUBECLAW_UNSTABLE_BINARY_VERSION: the HA rolling
  # test); the single-replica profile also unsets KUBECLAW_COORDINATOR_MODE and KUBECLAW_COORDINATOR_DRAIN_SECONDS (the 2-replica
  # switch helper), which the 2- and 3-replica overlays set themselves. A raised liveness failureThreshold is not env: the HA
  # tests' ensure_ha_profile refuses it and names the command that restores it.
  local unset_env=(KUBECLAW_UNSTABLE_TEST_HOOKS- KUBECLAW_UNSTABLE_BINARY_VERSION-)
  if [ "${HARNESS_COORDINATOR_REPLICAS}" = 1 ]; then
    unset_env+=(KUBECLAW_COORDINATOR_MODE- KUBECLAW_COORDINATOR_DRAIN_SECONDS-)
  fi
  kubectl set env -n "${NAMESPACE}" deployment/coordinator "${unset_env[@]}" >/dev/null
}

# The Cilium flow reader DaemonSet (deploy/components/hubble-egress, part of the applied layer unless KUBECLAW_E2E_HUBBLE=0). On:
# waits for it to be ready on every node. Off: deletes a reader a previous run left (the bare overlay's apply removes the
# coordinator env and the ingress peer the component added, but not the reader's own namespace).
harness_flow_reader_up() {
  if [ "${HARNESS_HUBBLE}" = 1 ]; then
    echo "== waiting for the Cilium flow reader (ds/kubeclaw-flow-reader) =="
    if ! kubectl -n kubeclaw-flow-reader rollout status ds/kubeclaw-flow-reader --timeout=240s; then
      echo "harness_flow_reader_up: the flow reader is not ready; it mounts Cilium's hubble.sock (hostPath, type Socket), so check that Cilium runs with Hubble enabled: kubectl -n kube-system get pods -l k8s-app=cilium" >&2
      return 1
    fi
  else
    kubectl delete namespace kubeclaw-flow-reader --ignore-not-found --wait=true >/dev/null
    kubectl -n "${NAMESPACE}" delete role,rolebinding kubeclaw-flow-reader --ignore-not-found >/dev/null
  fi
}

# ---------- export bucket (Garage) ----------
# The run file export fixture (e2e/manifests/garage.yaml; docs/specs/2026-12-30-v2-run-file-export.md 5.1). Garage keeps its state in
# emptyDirs, so a new pod has no bucket and no key; this makes both, idempotently, through the garage CLI inside the pod:
#   * the bucket HARNESS_GARAGE_BUCKET (created when `bucket info` cannot find it);
#   * the key: when the Secret HARNESS_GARAGE_SECRET (keys access-key-id, secret-access-key: what the coordinator reads) names a key
#     Garage knows, it is kept; when it names one Garage lost (the pod restarted), the same pair is imported again, so the coordinator
#     keeps working without a restart; with no Secret yet a key is created and the Secret written from its "Key ID" / "Secret key"
#     lines. HARNESS_GARAGE_KEY_CHANGED=1 tells the caller the Secret changed under a coordinator that may have read the old one;
#   * the grant: read and write on the bucket, nothing more (no owner rights; the coordinator never manages buckets).
# The coordinator's own check (`kubeclaw-coordinator export-check`) runs in e2e/tests/run_file_export.rs: at bring-up the coordinator
# is not running yet (it waits for the signing key the first test seeds).
HARNESS_GARAGE_BUCKET=kubeclaw-exports
HARNESS_GARAGE_SECRET=export-bucket-credentials
HARNESS_GARAGE_KEY_NAME=kubeclaw-e2e
HARNESS_GARAGE_KEY_CHANGED=0

harness_garage() { kubectl -n "${NAMESPACE}" exec deploy/kubeclaw-garage -c garage -- /garage "$@"; }

# The value of one key of the export Secret, or empty when the Secret or the key is absent.
harness_garage_secret_value() {
  local b64
  b64="$(kubectl -n "${NAMESPACE}" get secret "${HARNESS_GARAGE_SECRET}" --ignore-not-found -o "go-template={{index .data \"$1\"}}" 2>/dev/null)" || return 0
  case "${b64}" in "" | "<no value>") return 0 ;; esac
  base64 -d <<<"${b64}"
}

harness_garage_up() {
  local deadline id secret out
  HARNESS_GARAGE_KEY_CHANGED=0
  echo "== export bucket: bootstrapping the Garage fixture (bucket ${HARNESS_GARAGE_BUCKET}, Secret ${HARNESS_GARAGE_SECRET}) =="
  kubectl -n "${NAMESPACE}" rollout status deployment/kubeclaw-garage --timeout=180s || return 1
  deadline=$((SECONDS + 90))
  until harness_garage status >/dev/null 2>&1; do
    if [ "${SECONDS}" -ge "${deadline}" ]; then
      echo "harness_garage_up: 'garage status' did not answer within 90 s" >&2
      harness_garage status >&2 || true
      return 1
    fi
    sleep 2
  done
  harness_garage bucket info "${HARNESS_GARAGE_BUCKET}" >/dev/null 2>&1 \
    || harness_garage bucket create "${HARNESS_GARAGE_BUCKET}" >/dev/null || return 1
  id="$(harness_garage_secret_value access-key-id)"
  secret="$(harness_garage_secret_value secret-access-key)"
  if [ -n "${id}" ] && [ -n "${secret}" ]; then
    if ! harness_garage key info "${id}" >/dev/null 2>&1; then
      echo "== export bucket: Garage lost key ${id} (a new pod): importing the pair the Secret holds =="
      if ! harness_garage key import --yes -n "${HARNESS_GARAGE_KEY_NAME}" "${id}" "${secret}" >/dev/null; then
        echo "== export bucket: the import was refused; creating a new key instead =="
        id=""
      fi
    fi
  else
    id=""
  fi
  if [ -z "${id}" ]; then
    out="$(harness_garage key create "${HARNESS_GARAGE_KEY_NAME}")" || return 1
    id="$(sed -nE 's/^[[:space:]]*Key ID:[[:space:]]*([^[:space:]]+).*/\1/p' <<<"${out}" | head -n1)"
    secret="$(sed -nE 's/^[[:space:]]*Secret key:[[:space:]]*([^[:space:]]+).*/\1/p' <<<"${out}" | head -n1)"
    if [ -z "${id}" ] || [ -z "${secret}" ]; then
      echo "harness_garage_up: no 'Key ID' / 'Secret key' line in the output of 'garage key create'" >&2
      return 1
    fi
    kubectl -n "${NAMESPACE}" create secret generic "${HARNESS_GARAGE_SECRET}" \
      --from-literal=access-key-id="${id}" --from-literal=secret-access-key="${secret}" \
      --dry-run=client -o yaml | kubectl apply -f - >/dev/null || return 1
    HARNESS_GARAGE_KEY_CHANGED=1
    echo "== export bucket: created key ${id} and wrote it to the Secret ${HARNESS_GARAGE_SECRET} =="
  fi
  harness_garage bucket allow --read --write "${HARNESS_GARAGE_BUCKET}" --key "${id}" >/dev/null || return 1
  echo "== export bucket: ready (key ${id} may read and write ${HARNESS_GARAGE_BUCKET}) =="
}
