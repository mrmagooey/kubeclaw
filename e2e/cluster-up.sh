#!/usr/bin/env bash
# e2e/cluster-up.sh
# Images come from e2e/build-images.sh (host-daemon cached build, then loaded into the profile).
#
# Harness safety (forgejo #56). This script DELETES and recreates the minikube profile and four fixed-name host docker
# containers, so it checks what it is about to remove before it removes anything (e2e/harness-lib.sh):
#   KUBECLAW_E2E_PROFILE         minikube profile / kubectl context (default kubeclaw-v2)
#   KUBECLAW_E2E_NAMESPACE       harness namespace (default kubeclaw-e2e; the manifests under e2e/manifests are fixed to
#                                kubeclaw-e2e, so another value also needs them retargeted)
#   KUBECLAW_E2E_FORCE_RECREATE=1  delete the profile even though it holds namespaces outside the harness set
#                                (kubeclaw-e2e, kubeclaw-secrets, kubeclaw-secrets-external, the configured namespace)
#   KUBECLAW_E2E_ADOPT=1         remove range-target-ext / tcp-echo-ext / ergo-ext / acme-https-ext although they lack the
#                                label kubeclaw.e2e=1. Needed ONCE on a host whose containers were made before the label
#                                existed (the existing dev cluster): KUBECLAW_E2E_ADOPT=1 e2e/cluster-up.sh. They are
#                                recreated with the label, so later runs need no flag.
#   KUBECLAW_E2E_DRY_RUN=1       run the safety checks, print each destructive action instead of running it, and exit.
# Port-forwards are stopped from the PID file the e2e support code writes (KUBECLAW_E2E_RUN_DIR, default
# ${TMPDIR:-/tmp}/kubeclaw-e2e-<profile>), never by command-line pattern. No `kubectl config use-context` is run.
# Sharding (harness-lib.sh header): KUBECLAW_E2E_SUBNET (default 192.168.58.0/24, refused when it overlaps another docker
# network), KUBECLAW_E2E_HOST_FIXTURES=0 (a fixture-less shard: no host containers, no .ergo-tls/.acme-tls writes, dynamic-ca
# from the fixture profile's e2e/.acme-tls/ca.pem), KUBECLAW_E2E_SKIP_BUILD=1 (images already built by the caller, e.g.
# e2e/shards-up.sh), KUBECLAW_E2E_MEMORY / KUBECLAW_E2E_CPUS.
# RESERVED for the fixture profile (KUBECLAW_E2E_HOST_FIXTURES=1, only on 192.168.58.0/24): the fixed container addresses
# .10-.13 baked into the manifests, tests and tunnel hosts, and the four container names above. Only one fixture profile
# can therefore exist per host docker daemon; any number of fixture-less ones can run beside it on other subnets.
#
# Overlap (docs/specs/2026-10-27-v2-test-speed.md): steps that do not depend on each other run as background jobs
# (harness-lib.sh harness_bg / harness_wait: each is waited on by PID, its log replayed, and a failure ends this script;
# an EXIT trap kills any still running). Dependency order:
#   image build + third-party prefetch (host)  ||  profile delete + minikube start
#   image load into the node, conduit pull, host fixtures  ||  Cilium readiness + cilium-kernel-compat.sh
#   registry push (needs the load and a ready CNI), secret backends `pre`, Secrets, overlay apply, rollouts
# Third-party images (dex, vault, coredns, go-httpbin, busybox) come from the host daemon in the same docker save | docker
# load stream as the e2e images (build-images.sh THIRD_PARTY_IMAGES), so a fresh node pulls none of them.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh"

harness_check_shard_config || exit 1
harness_check_fixture_ca || exit 1
harness_preflight
harness_check_subnet_free || exit 1
if dry_run; then
  harness_stop_port_forwards
  harness_delete_profile
  for c in $(harness_owned_containers); do harness_rm_container "$c"; done
  [ "${HARNESS_HOST_FIXTURES}" = 1 ] || echo "== fixture-less profile on ${HARNESS_SUBNET}: no host container would be touched =="
  echo "== dry run: safety checks passed, exiting before any change =="
  exit 0
fi
trap harness_kill_bg EXIT

# The host-side fixtures on the profile's docker bridge (range-target-ext, tcp-echo-ext, ergo-ext), run as one background
# job once the image build is done (tcp-echo-ext runs kubeclaw-tcp-echo:e2e) and the profile network exists. The body is
# the original top-level code, unindented on purpose.
host_fixtures_up() {
# M2d part 3 (CIDR-scoped egress): the one target an *approved* Range entry
# can legitimately reach. It is a plain container on the profile's own docker
# bridge, NOT a Kubernetes pod, and that is deliberate:
#   * A Range can never approve an address inside the cluster's own pod or
#     service CIDR -- that is exactly what the mandatory deny-list is for
#     (spec E6) -- so the target has to live outside them.
#   * A hostNetwork pod on the node's own IP looks like it fits, but Cilium
#     classifies the node address as `reserved:host` in its ipcache, and that
#     identity takes precedence over any CIDR identity, so a NetworkPolicy
#     `ipBlock` never matches it. Verified live on this cluster: from the
#     broker pod, 192.168.58.10 (a bridge address) is reachable under the
#     broker-egress ipBlock while 192.168.58.2 (the node itself) is not.
#     Cilium's documented workaround, policy-cidr-match-mode=nodes, would
#     fix it but changes what every CIDR policy in the cluster means and
#     needs a CNI restart on every bring-up -- too much blast radius for a
#     test fixture.
#   * An external address is also the honest scenario: the feature exists to
#     approve a network range the cluster does not own.
#
# The HOST docker daemon: the `--network "${PROFILE}"` bridge below exists only
# there, not in the node's nested dockerd. This script never exports the node's
# docker-env (node_docker is a subshell), and the unset makes that explicit for
# this background job. Images Kubernetes schedules are loaded by
# build-images.sh --load-only; a pod image that only exists on the host fails
# with ErrImageNeverPull.
unset DOCKER_HOST DOCKER_TLS_VERIFY DOCKER_CERT_PATH MINIKUBE_ACTIVE_DOCKERD
echo "== starting the external range-egress target on the profile's docker bridge =="
harness_rm_container range-target-ext
docker run -d --name range-target-ext --label kubeclaw.e2e=1 \
  --network "${PROFILE}" --ip 192.168.58.10 \
  -e PORT=18080 \
  mccutchen/go-httpbin:v2.15.0

# M2e piece A (Task 9): tunnel-echo's target, on the SAME docker bridge and
# for the identical reason as range-target-ext above -- not a Range entry
# this time, but a Destination::Tunnel one. connect.rs::resolve_and_check
# runs the same mandatory deny-list (KUBECLAW_INTERNAL_RANGES: the
# cluster's pod+service CIDRs) against a tunnel's resolved address at
# every connect (spec T5), so an in-cluster Pod or Service address would
# be unconditionally denied -- there is no way to make tcp-echo a
# Kubernetes Service and still have a *positive* tunnel-echo e2e result.
# 192.168.58.11 keeps this disjoint from range-target-ext's own .10 and
# from the node's own .2 (reserved:host in Cilium's ipcache, so an ipBlock
# never matches it -- see range-target-ext's own comment above).
echo "== kubeclaw-tcp-echo:e2e was built on the HOST docker daemon by build-images.sh =="
echo "== starting the tunnel-echo target on the profile's docker bridge =="
harness_rm_container tcp-echo-ext
docker run -d --name tcp-echo-ext --label kubeclaw.e2e=1 \
  --network "${PROFILE}" --ip 192.168.58.11 \
  kubeclaw-tcp-echo:e2e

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
# Git-ignored (e2e/.gitignore) and regenerated fresh every run -- never
# committed. Task 7's e2e test setup reads ERGO_TLS_DIR/ca.pem to create
# the channel-irc-ca Secret the adapter mounts (KUBECLAW_IRC_CA_FILE);
# cluster-up.sh itself does NOT create that Secret (controller ruling).
ERGO_TLS_DIR="${SCRIPT_DIR}/.ergo-tls"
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
docker run --rm --entrypoint cat "${ERGO_IMAGE}" /ircd-bin/default.yaml > "${ERGO_TLS_DIR}/ircd.yaml"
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
docker run -d --name ergo-ext --label kubeclaw.e2e=1 \
  --network "${PROFILE}" --ip 192.168.58.12 \
  -v "${ERGO_TLS_DIR}:/ircd" \
  "${ERGO_IMAGE}"
}

echo "== building all e2e images on the host docker daemon (cached; see e2e/build-images.sh), in the background =="
# Overlaps the profile delete + `minikube start` below (neither touches the host image store). A no-change build is
# seconds; a source change is a cargo compile, which then runs while the node boots instead of before it.
if [ "${KUBECLAW_E2E_SKIP_BUILD:-}" = 1 ]; then
  echo "== KUBECLAW_E2E_SKIP_BUILD=1: using the images already in the host daemon =="
  harness_bg build true
else
  harness_bg build "${SCRIPT_DIR}/build-images.sh"
fi
harness_bg prefetch "${SCRIPT_DIR}/build-images.sh" --prefetch

echo "== hygiene: stopping the port-forwards a previous e2e run recorded in ${PID_FILE} =="
harness_stop_port_forwards

echo "== hygiene: deleting any pre-existing ${PROFILE} profile (every run starts from zero; ownership checked above) =="
harness_delete_profile 2>/dev/null || true

echo "== bringing up a fresh minikube profile with Cilium =="
minikube start -p "${PROFILE}" "${HARNESS_MINIKUBE_START_ARGS[@]}"

harness_wait build
harness_wait prefetch

# Neither needs the CNI: the node's dockerd is up once `minikube start` returns, so the image stream, the one node-side
# pull left (conduit is digest-pinned; see build-images.sh) and the host-side fixtures run while Cilium initialises.
# They compete with Cilium's I/O-bound init for disk, so the Cilium wait below can be somewhat longer than when it ran
# alone; the steps it overlaps used to run strictly after it.
echo "== loading the e2e + third-party images (HOST docker daemon, cached) into minikube's docker daemon, in the background =="
harness_bg load "${SCRIPT_DIR}/build-images.sh" --load-only "${PROFILE}"
CONDUIT_IMAGE="matrixconduit/matrix-conduit:v0.10.13@sha256:b0d24248e94f944ca49f90f10c429e3d65f4472bdde25661ecea9840134fb133"
echo "== pulling the real Conduit Matrix homeserver image into minikube's docker daemon (M2d Task 1), in the background =="
harness_bg conduit-pull node_docker pull "${CONDUIT_IMAGE}"
if [ "${HARNESS_HOST_FIXTURES}" = 1 ]; then
  harness_bg host-fixtures host_fixtures_up
else
  echo "== fixture-less profile (KUBECLAW_E2E_HOST_FIXTURES=0): no host containers, no Ergo TLS generation =="
fi

echo "== waiting for Cilium to be ready =="
# 600s, not 180s: Cilium's agent init runs six init containers and is
# I/O-bound, so on a shared host with a concurrent cargo build in flight it
# routinely needs well over three minutes. A run that timed out here at load
# 14.6 was still at Init:5/6 and progressing normally -- the old budget
# turned a slow-but-healthy bring-up into a bring-up failure, which is the
# single most misleading way for this harness to fail. Waiting longer costs
# nothing on an idle host: the wait ends when Cilium is ready, not when the
# budget expires.
# Polled: a background step (load, pull, fixtures) that fails meanwhile ends the script now, not after this wait.
harness_while_bg kubectl -n kube-system rollout status daemonset/cilium --timeout=600s

# A no-op on a kernel with the iptables CT target; on one without it, Cilium never installs its host-traffic mark rule and
# kubelet probes to every NetworkPolicy-selected pod are dropped as WORLD (see the script's header).
"${SCRIPT_DIR}/cilium-kernel-compat.sh"

echo "== enabling the minikube registry addon and pushing tool-http-get by digest (A20) =="
minikube addons enable registry -p "${PROFILE}"
kubectl -n kube-system rollout status deployment/registry --timeout=120s
# The push below needs tool-http-get:e2e in the node's daemon; the registry rollout ran while the load finished.
harness_wait load
REGISTRY_IP="$(kubectl -n kube-system get svc registry -o jsonpath='{.spec.clusterIP}')"
if [ -z "${REGISTRY_IP}" ]; then
  echo "registry addon Service has no clusterIP after rollout" >&2
  exit 1
fi
# localhost:5000 does NOT work under this Cilium/docker-driver setup (spike
# finding, .superpowers/sdd/2026-09-25-v2-registry-authz/
# spike-registry-addon.md) -- the node's dockerd never listens there. The
# Service ClusterIP on port 80 does: the node trusts 10.96.0.0/12 (the
# service CIDR) as an insecure registry, so push and kubelet pull-by-digest
# both work against it with no TLS setup. The IP is assigned fresh per
# cluster and is read again at test time (never hardcoded) by
# e2e/tests/support/mod.rs's `resolve_registry_digest_ref`.
# node_docker (harness-lib.sh): the node's dockerd, never left exported in this shell.
node_docker tag tool-http-get:e2e "${REGISTRY_IP}:80/tool-http-get:e2e"
node_docker push "${REGISTRY_IP}:80/tool-http-get:e2e"

echo "== secret backends: acme.test HTTPS fixture, dynamic-ca Secret, Vault image, tool-http-request in the registry =="
bash "${SCRIPT_DIR}/secret-backends-up.sh" pre

echo "== creating namespace =="
# namespace.yaml now lives in deploy/base (Task 2, I1-I4/I7) and is only
# namespace-transformed to "${NAMESPACE}" when the full overlay below is
# applied via `kubectl apply -k` -- but secrets are seeded into this
# namespace before that point, so it must exist first. Idempotent create;
# the later `kubectl apply -k` reapplies the same Namespace object (with
# its kubeclaw.io/e2e label) and converges to the same end state.
kubectl create namespace "${NAMESPACE}" --dry-run=client -o yaml | kubectl apply -f -

# dexidp/dex and busybox:1.36 are no longer pulled here: they are in the image stream above (build-images.sh
# THIRD_PARTY_IMAGES). busybox matters even though nothing at bring-up runs it: install_e2e.rs's DNS-probe tests (Task 5)
# schedule a fresh `busybox:1.36` Pod per assertion, mid-run, and a cold registry pull could trip `kubectl run`'s own
# default `--pod-running-timeout=1m0s` (quality-review round 2 finding #5); a probe Pod that never got scheduled at all
# is a hard harness failure, not a silently-accepted "negative" (round 2 findings #1/#2).

echo "== seeding the upstream credentials the broker will stamp (test fixtures, not committed to git) =="
kubectl create secret generic broker-credentials \
  -n "${NAMESPACE}" \
  --from-literal=demo-secret-token=upstream-secret-abc123 \
  --from-literal=anthropic-fake-key=fake-anthropic-key-e2e \
  --from-literal=oidc-client-secret=kubeclaw-web-secret-e2e \
  --dry-run=client -o yaml | kubectl apply -f -

echo "== seeding the e2e Postgres password (test fixture, not committed to git) =="
kubectl create secret generic postgres-credentials \
  -n "${NAMESPACE}" \
  --from-literal=password=kubeclaw-e2e-password \
  --from-literal=database-url="postgres://kubeclaw:kubeclaw-e2e-password@postgres.${NAMESPACE}.svc.cluster.local:5432/kubeclaw" \
  --dry-run=client -o yaml | kubectl apply -f -

echo "== seeding the Conduit registration token (M2d Task 1, random each run, not committed to git) =="
kubectl create secret generic conduit-registration \
  -n "${NAMESPACE}" \
  --from-literal=token="$(openssl rand -hex 16)" \
  --dry-run=client -o yaml | kubectl apply -f -

[ "${HARNESS_HOST_FIXTURES}" = 0 ] || harness_wait host-fixtures

harness_apply_overlay

harness_wait conduit-pull

echo "== waiting for workloads to come up =="
kubectl -n "${NAMESPACE}" rollout status deployment/restricted-dns --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/broker-dns --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/fake-public-dns --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/echo-upstream --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/postgres --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/fake-llm --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/dex --timeout=120s
kubectl -n "${NAMESPACE}" rollout status deployment/conduit --timeout=120s
# NOT waiting on deployment/broker, deployment/coordinator or
# deployment/capability-echo or deployment/capability-summarise here: broker and coordinator both mount the
# broker-signing-key Secret, which doesn't exist yet - e2e/tests/support/
# mod.rs's bring_up_broker_and_coordinator() (turn.rs, capability.rs) or
# egress.rs's own copy creates that Secret (from a KeyRing generated
# in-process) and only then waits for their rollouts. Each of them does
# not bind its listener (so never reports Ready) until it can fetch a key
# set from the broker itself, which transitively depends on that same
# Secret existing - so it is caught by the identical ordering constraint
# one hop downstream. See that module for why the key is seeded this way
# instead of either process minting its own independently.

echo "== secret backends: configuring Vault Kubernetes auth =="
bash "${SCRIPT_DIR}/secret-backends-up.sh" post

echo "== cluster is up (broker and coordinator Pods pending on the signing-key Secret)."
echo "== Run 'cd e2e && cargo test -- --test-threads=1' next - the first test to touch the broker finishes bringing it up. =="
