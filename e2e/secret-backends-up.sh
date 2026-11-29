#!/usr/bin/env bash
# e2e/secret-backends-up.sh pre|post
#
#   pre   (before `kubectl apply -k e2e/manifests`): throwaway CA + server cert for the acme.test fixture names, the host-side HTTPS fixture
#         `acme-https-ext` at 192.168.58.13:8443 on the profile's docker bridge, the `dynamic-ca` Secret, the Vault image in
#         minikube's docker daemon, and tool-http-request pushed to the registry addon (the e2e registers the tool by digest).
#         With KUBECLAW_E2E_HOST_FIXTURES=0 (a fixture-less shard, harness-lib.sh) `pre` neither generates nor touches
#         anything under HARNESS_ACME_TLS_DIR and starts no host container: dynamic-ca is made, read-only, from the fixture
#         profile's existing HARNESS_ACME_TLS_DIR/ca.pem (the broker needs the Secret to start; no test on a shard dials the
#         fixture), and a missing ca.pem is an error naming the fix.
#   post  (after the apply): waits for the dev Vault, configures Kubernetes auth + the broker policy/role, seeds one external value.
#         Vault dev mode is in-memory: re-run `post` whenever the vault pod restarts.
#
# Why a container on the bridge and not a pod: the same reason as range-target-ext in cluster-up.sh. The fixture's address is
# private space (192.168.0.0/16) that is NOT inside the cluster's pod/service CIDRs; the boundary policy admits exactly this /32
# through allow_private_cidrs, and a NetworkPolicy ipBlock matches it (a node address would not, under Cilium).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=harness-lib.sh
source "${SCRIPT_DIR}/harness-lib.sh" # PROFILE, NAMESPACE, pinned kubectl(), label-guarded container removal (forgejo #56)

ACME_IP="192.168.58.13"
TLS_DIR="${HARNESS_ACME_TLS_DIR}"
VAULT_IMAGE="hashicorp/vault:1.17.6"
HTTPBIN_IMAGE="mccutchen/go-httpbin:v2.15.0"

# The node's dockerd: node_docker in harness-lib.sh.

# The fixture leaf covers every name the e2e tests dial: api/other (dynamic services), pub/x.pub (public egress),
# x.tcp.acme.test (tcp entries).
# bad.pub.acme.test is deliberately NOT here: it resolves to the fixture but must fail certificate validation.
LEAF_SANS="DNS:api.acme.test,DNS:other.acme.test,DNS:pub.acme.test,DNS:x.pub.acme.test,DNS:x.tcp.acme.test"

# Issues the fixture leaf (new key) from the EXISTING CA in ${TLS_DIR}. ca.pem is untouched, so the dynamic-ca Secret and the
# broker's KUBECLAW_DYNAMIC_CA_BUNDLE stay valid and no broker restart is needed.
issue_leaf() {
  # openssl's stderr is left visible on purpose: a failure here must say why.
  openssl genrsa -out "${TLS_DIR}/server-key.pem" 2048 >/dev/null
  openssl req -new -key "${TLS_DIR}/server-key.pem" -subj "/CN=api.acme.test" -out "${TLS_DIR}/server.csr"
  openssl x509 -req -in "${TLS_DIR}/server.csr" -CA "${TLS_DIR}/ca.pem" -CAkey "${TLS_DIR}/ca-key.pem" -CAcreateserial \
    -out "${TLS_DIR}/server.pem" -days 3650 -sha256 \
    -extfile <(printf "subjectAltName=%s" "${LEAF_SANS}") >/dev/null
  rm -f "${TLS_DIR}/server.csr"
  # Throwaway fixture key, read by the (non-root) httpbin process through a read-only bind mount.
  chmod 644 "${TLS_DIR}/server.pem" "${TLS_DIR}/server-key.pem"
}

# True when the existing leaf already names the public-egress fixture hosts.
leaf_covers_public_names() {
  local sans san
  sans="$(openssl x509 -in "${TLS_DIR}/server.pem" -noout -ext subjectAltName 2>/dev/null)" || return 1
  sans=",$(printf '%s\n' "${sans}" | tail -n +2 | tr -d ' \n'),"  # drop the header line: ",DNS:a,DNS:b,"
  # Every name in LEAF_SANS (api, other, pub, x.pub, x.tcp), each as an exact "DNS:<name>" entry.
  for san in ${LEAF_SANS//,/ }; do
    [[ "${sans}" == *",${san},"* ]] || return 1
  done
}

gen_certs() {
  harness_check_tls_dir "${TLS_DIR}" HARNESS_ACME_TLS_DIR
  rm -rf "${TLS_DIR}"
  mkdir -p "${TLS_DIR}"
  openssl genrsa -out "${TLS_DIR}/ca-key.pem" 2048 >/dev/null 2>&1
  openssl req -x509 -new -nodes -key "${TLS_DIR}/ca-key.pem" -sha256 -days 3650 \
    -subj "/CN=KubeClaw E2E acme.test CA" -out "${TLS_DIR}/ca.pem" >/dev/null 2>&1
  issue_leaf
  chmod 644 "${TLS_DIR}/ca.pem"
  chmod 600 "${TLS_DIR}/ca-key.pem"
}

pre_fixtureless() {
  if [ ! -r "${TLS_DIR}/ca.pem" ] || [ ! -s "${TLS_DIR}/ca.pem" ]; then
    echo "FATAL: ${TLS_DIR}/ca.pem is missing or empty. A fixture-less profile (KUBECLAW_E2E_HOST_FIXTURES=0) reads the acme.test CA" >&2
    echo "  of the fixture profile and never generates one: bring that profile up first (KUBECLAW_E2E_HOST_FIXTURES=1 e2e/cluster-up.sh" >&2
    echo "  on 192.168.58.0/24), which writes ${TLS_DIR}." >&2
    exit 1
  fi
  echo "== fixture-less profile: no acme.test HTTPS fixture; dynamic-ca from the fixture profile's ${TLS_DIR}/ca.pem (read-only) =="
}

pre() {
  if [ "${HARNESS_HOST_FIXTURES}" = 0 ]; then
    pre_fixtureless
  else
    pre_fixture
  fi
  pre_common
}

pre_fixture() {
  if [ ! -s "${TLS_DIR}/ca.pem" ] || [ ! -s "${TLS_DIR}/server.pem" ] || [ ! -s "${TLS_DIR}/server-key.pem" ]; then
    echo "== generating the acme.test throwaway CA + server cert (SANs: ${LEAF_SANS}) =="
    gen_certs
  fi
  if ! leaf_covers_public_names; then
    [ -s "${TLS_DIR}/ca-key.pem" ] || {
      echo "FATAL: ${TLS_DIR}/ca-key.pem is missing, so the server leaf cannot be reissued; delete ${TLS_DIR} to regenerate the whole fixture CA (then re-apply dynamic-ca and restart the broker)" >&2
      exit 1
    }
    echo "== reissuing ONLY the server leaf (new SANs, existing CA kept: dynamic-ca and the broker stay valid) =="
    issue_leaf
  fi

  echo "== starting the acme.test HTTPS fixture at ${ACME_IP}:8443 =="
  harness_rm_container acme-https-ext
  host_docker run -d --name acme-https-ext --label kubeclaw.e2e=1 \
    --network "${PROFILE}" --ip "${ACME_IP}" \
    -v "${TLS_DIR}:/tls:ro" \
    -e PORT=8443 -e HTTPS_CERT_FILE=/tls/server.pem -e HTTPS_KEY_FILE=/tls/server-key.pem \
    "${HTTPBIN_IMAGE}" >/dev/null
  local i
  for i in $(seq 1 30); do
    if curl -fsS --max-time 2 --cacert "${TLS_DIR}/ca.pem" --resolve "api.acme.test:8443:${ACME_IP}" \
         https://api.acme.test:8443/get >/dev/null 2>&1; then
      break
    fi
    if [ "${i}" = 30 ]; then
      echo "FATAL: the acme.test HTTPS fixture never answered a TLS request (docker logs acme-https-ext)" >&2
      host_docker logs acme-https-ext >&2 || true
      exit 1
    fi
    sleep 1
  done
}

pre_common() {
  echo "== creating the dynamic-ca Secret =="
  kubectl create namespace "${NAMESPACE}" --dry-run=client -o yaml | kubectl apply -f -
  kubectl create secret generic dynamic-ca -n "${NAMESPACE}" \
    --from-file=ca.pem="${TLS_DIR}/ca.pem" --dry-run=client -o yaml | kubectl apply -f -

  # cluster-up.sh streams it in from the host daemon (build-images.sh THIRD_PARTY_IMAGES); pulled here only when this
  # script runs against a node that lacks it.
  if node_docker image inspect "${VAULT_IMAGE}" >/dev/null 2>&1; then
    echo "== ${VAULT_IMAGE} is already in minikube's docker daemon =="
  else
    echo "== pulling ${VAULT_IMAGE} into minikube's docker daemon =="
    node_docker pull "${VAULT_IMAGE}" >/dev/null
  fi

  echo "== pushing tool-http-request:e2e to the registry addon (the e2e registers it by digest) =="
  local registry_ip
  registry_ip="$(kubectl -n kube-system get svc registry -o jsonpath='{.spec.clusterIP}')"
  [ -n "${registry_ip}" ] || { echo "registry addon Service has no clusterIP" >&2; exit 1; }
  node_docker tag tool-http-request:e2e "${registry_ip}:80/tool-http-request:e2e"
  node_docker push "${registry_ip}:80/tool-http-request:e2e" >/dev/null
}

post() {
  kubectl -n "${NAMESPACE}" rollout status deployment/vault --timeout=180s
  vexec() { kubectl -n "${NAMESPACE}" exec "$@"; }
  vault_cmd() { vexec deploy/vault -- env VAULT_ADDR=http://127.0.0.1:8200 VAULT_TOKEN=e2e-root vault "$@"; }

  local auths
  auths="$(vault_cmd auth list -format=json)"
  case "${auths}" in
    *'"kubernetes/"'*) ;;
    *) vault_cmd auth enable kubernetes ;;
  esac
  local jwt ca
  jwt="$(kubectl -n "${NAMESPACE}" create token vault --duration=8760h)"
  ca="$(vexec deploy/vault -- cat /var/run/secrets/kubernetes.io/serviceaccount/ca.crt)"
  vault_cmd write auth/kubernetes/config \
    kubernetes_host="https://kubernetes.default.svc:443" \
    token_reviewer_jwt="${jwt}" \
    kubernetes_ca_cert="${ca}" \
    disable_iss_validation=true >/dev/null

  # The broker may manage everything under secret/<prefix>/ and may only READ the external area secret/ext/.
  vexec -i deploy/vault -- env VAULT_ADDR=http://127.0.0.1:8200 VAULT_TOKEN=e2e-root vault policy write kubeclaw-broker - <<'HCL'
path "secret/data/kubeclaw/*"     { capabilities = ["create", "read", "update", "delete"] }
path "secret/metadata/kubeclaw/*" { capabilities = ["read", "list", "delete"] }
path "secret/data/ext/*"          { capabilities = ["read"] }
HCL
  vault_cmd write auth/kubernetes/role/kubeclaw-broker \
    bound_service_account_names=broker \
    bound_service_account_namespaces="${NAMESPACE}" \
    policies=kubeclaw-broker ttl=15m >/dev/null
  vault_cmd kv put -mount=secret ext/acme-shared token=ext-seed >/dev/null
  local bound
  bound="$(vault_cmd read -field=bound_service_account_names auth/kubernetes/role/kubeclaw-broker)"
  [[ "${bound}" == *broker* ]] || { echo "FATAL: the kubeclaw-broker Vault role was not written (${bound})" >&2; exit 1; }
  echo "== vault: kubernetes auth, policy kubeclaw-broker, role kubeclaw-broker, external seed secret/ext/acme-shared =="
}

if [ "${BASH_SOURCE[0]}" = "${0}" ]; then
  case "${1:-}" in
    pre) pre ;;
    post) post ;;
    *) echo "usage: $0 pre|post" >&2; exit 2 ;;
  esac
fi
