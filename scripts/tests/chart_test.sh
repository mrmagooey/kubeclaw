#!/usr/bin/env bash
# scripts/tests/chart_test.sh - tests of the Helm chart tooling (docs/specs/2026-12-02-v2-release-chart.md section 6).
# Unit and drift tests need python3 and kubectl (`kubectl kustomize`, no cluster). The helm cases need helm and PyYAML and are
# SKIPPED with a message when either is absent, unless KUBECLAW_REQUIRE_HELM=1, which makes the absence a failure (scripts/ci.sh docs sets it).
# Install helm with: scripts/install-helm.sh ~/.local/bin
set -uo pipefail
cd "$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
FAILS=0
GEN=(python3 -I scripts/chart/generate.py)
FIX=scripts/chart/fixtures

ok()    { echo "ok   - $1"; }
bad()   { echo "FAIL - $1"; FAILS=$((FAILS+1)); }
skip()  { echo "SKIP - $1"; }
check() { if [ "$2" = 0 ]; then ok "$1"; else bad "$1"; fi; }

command -v python3 >/dev/null 2>&1 || { echo "chart_test.sh: python3 is required" >&2; exit 1; }
command -v kubectl >/dev/null 2>&1 || { echo "chart_test.sh: kubectl is required (kubectl kustomize)" >&2; exit 1; }

# ---- the generator ----
bash -n "$0"; check "chart_test.sh parses" $?
python3 -I -m py_compile scripts/chart/generate.py; check "generate.py compiles under python3 -I" $?
find scripts/chart -name __pycache__ -prune -exec rm -rf {} + 2>/dev/null || true

for in in "$FIX"/*.in.yaml; do
  n="$(basename "$in" .in.yaml)"
  [ -f "$FIX/$n.out.yaml" ] || continue
  "${GEN[@]}" --lenient --stdout --input "$in" >"$T/$n.out" 2>"$T/$n.err"
  cmp -s "$T/$n.out" "$FIX/$n.out.yaml"; check "fixture $n: output is byte-equal" $?
done

"${GEN[@]}" --lenient --check >/dev/null 2>"$T/ln.err"; rc=$?
{ [ "$rc" != 0 ] && grep -q -- '--lenient is for fixtures' "$T/ln.err"; }; check "--lenient without --stdout or --input is refused" $?
"${GEN[@]}" --stdout --input "$FIX/bad-count.in.yaml" >/dev/null 2>"$T/bc.err"; rc=$?
{ [ "$rc" = 1 ] && grep -q 'row 2 namespace-lines: expected 39 match(es), found 1' "$T/bc.err"; }; check "a count mismatch exits 1 and names the row, expected and found" $?
"${GEN[@]}" --stdout --input "$FIX/residue.in.yaml" >/dev/null 2>"$T/rs.err"; rc=$?
{ [ "$rc" = 1 ] && grep -q "residue 'REGISTRY/'" "$T/rs.err"; }; check "a surviving residue exits 1 and names it" $?
"${GEN[@]}" --stdout --input "$FIX/model-existing.in.yaml" >/dev/null 2>"$T/me.err"; rc=$?
{ [ "$rc" = 1 ] && grep -q 'KUBECLAW_MODEL is already set' "$T/me.err"; }; check "an existing KUBECLAW_MODEL under deploy/ is refused" $?
"${GEN[@]}" --lenient --stdout --input "$FIX/oidc-reordered.in.yaml" 2>/dev/null | grep -q 'oidc.enabled'
[ "$?" = 1 ]; check "the OIDC wrap does not match entries in another order" $?

python3 -I - >"$T/rows" <<'PY'
import sys
sys.path.insert(0, "scripts/chart")
import generate
print("\n".join(r["name"] for r in generate.TABLE))
PY
cat >"$T/rows.want" <<'ROWS'
11 escape-braces
2 namespace-lines
14 oidc-env
3 svc-namespace
4 namespace-env
15 cluster-scoped-names
12 model-env
13 catalog-json
5a image-broker
5b image-coordinator
6 internal-ranges
7 kube-api
8 restricted-dns
9 broker-dns
10a pvc-size
10b pvc-storageclass
16 ha-replicas-strategy
17 ha-env
18 ha-pod-spec
19 ha-peer-ingress
20 ha-peer-egress
21 envoy-broker-pod
22 envoy-broker-env
23 envoy-broker-probes-ports
24 envoy-broker-containers
25 envoy-broker-volumes
26 broker-binding-env
27 broker-resources
28 exports-env
29 exports-egress
30 admin-client-peers
31 coordinator-mounts
32 coordinator-volumes
33 egress-profiles-env
ROWS
find scripts/chart -name __pycache__ -prune -exec rm -rf {} + 2>/dev/null || true
diff -u "$T/rows.want" "$T/rows" >/dev/null; check "the substitution table is in the pinned execution order" $?

"${GEN[@]}" --check >"$T/check.out" 2>"$T/check.err"; check "generate.py --check: the committed templates equal a fresh generation" $?
cp -r charts/kubeclaw "$T/mut"; echo '# drift' >>"$T/mut/templates/services.yaml"
"${GEN[@]}" --check --chart-dir "$T/mut" >/dev/null 2>"$T/mut.err"; rc=$?
{ [ "$rc" = 1 ] && grep -q '^+++ generated/services.yaml\|^--- committed/services.yaml' "$T/mut.err"; }; check "mutation: a hand edit of a generated file makes --check fail with a diff" $?
rm "$T/mut/templates/rbac.yaml"
"${GEN[@]}" --check --chart-dir "$T/mut" >/dev/null 2>&1; [ "$?" = 1 ]; check "mutation: a missing generated file is a difference" $?
cp -r charts/kubeclaw "$T/mut2"; echo 'kind: X' >"$T/mut2/templates/extra.yaml"
"${GEN[@]}" --check --chart-dir "$T/mut2" >/dev/null 2>&1; [ "$?" = 1 ]; check "mutation: a stray yaml file in templates is a difference" $?
cp -r charts/kubeclaw "$T/mut3"; echo '# hand' >>"$T/mut3/templates/bootstrap-job.yaml"
"${GEN[@]}" --check --chart-dir "$T/mut3" >/dev/null 2>&1; check "bootstrap-job.yaml is hand-written and ignored by --check" $?
"${GEN[@]}" --out "$T/regen" >/dev/null 2>&1
diff -r -x bootstrap-job.yaml -x broker-egress-extra.yaml -x broker-envoy.yaml -x coordinator-egress-profiles.yaml -x coordinator-pdb.yaml -x _helpers.tpl -x NOTES.txt "$T/regen" charts/kubeclaw/templates >/dev/null; check "--out writes exactly the committed generated files" $?

# ---- the committed templates ----
grep -rn '10\.96\.\|10\.244\.\|REGISTRY/\|CHANGEME' charts/kubeclaw/templates >/dev/null; [ "$?" = 1 ]; check "no Service-CIDR, Pod-CIDR, REGISTRY or CHANGEME literal in the templates" $?
python3 -I - >"$T/actions" <<'PY'
import glob, re, sys
allowed = re.compile(
    r"^\{\{-? (?:end|else"
    r"|(?:if|with) \.Values\.(?:oidc\.enabled|broker\.catalogJson|coordinator\.model|postgres\.storage\.storageClassName)"
    r"|with \.Values\.coordinator\.(?:extraEnv|adminClients|extraVolumes|extraVolumeMounts)|range \."
    r"|if not \(kindIs \"slice\" \.\)"
    r"|fail \"coordinator\.(?:adminClients must be a list of NetworkPolicy peers|extraVolumes must be a list of volume objects"
    r"|extraVolumeMounts must be a list of volumeMount objects)\"|\.(?:name|value) \| quote"
    r"|if has \.name \(list (?:\"[A-Z0-9_]+\" ?)+\)"
    r"|if and \$\.Values\.coordinator\.egressProfiles \(eq \.name \"KUBECLAW_EGRESS_PROFILES_PATH\"\)"
    r"|fail \"coordinator\.extraEnv: KUBECLAW_EGRESS_PROFILES_PATH is already set by the chart: use coordinator\.egressProfiles\"|fail \(printf \"coordinator\.extraEnv: %s is already set by the chart(?:: use coordinator\.ha)?\" \.name\)"
    r"|\. \| quote"
    r"|if eq \.Values\.broker\.dataPlane \"envoy\"|toYaml \.Values\.broker\.(?:envoy\.)?resources \| nindent 10"
    r"|\.Values\.broker\.envoy\.image\.(?:repository|tag)"
    r"|if \.Values\.coordinator\.(?:ha|exports)\.enabled|if \.Values\.coordinator\.egressProfiles|include \"kubeclaw\.coordinator\.(?:drain|replicas)\" \.(?: \| quote)?"
    r"|add \(include \"kubeclaw\.coordinator\.drain\" \. \| int\) 45"
    r"|include \"kubeclaw\.broker\.(?:podBinding|jobRegistryGrace)\" \. \| quote"
    r"|required \"coordinator\.exports\.[A-Za-z0-9.]+ is required when coordinator\.exports\.enabled\" \.Values\.coordinator\.exports\.[A-Za-z0-9.]+ \| quote"
    r"|\.Values\.coordinator\.exports\.(?:credentialsSecret \| quote|egress\.port \| int|[A-Za-z]+ \| int64 \| quote)"
    r"|with \.Values\.coordinator\.exports\.(?:s3\.prefix|egress\.cidr|egress\.to)|if not \(or \.Values\.coordinator\.exports\.egress\.cidr \.Values\.coordinator\.exports\.egress\.to\)"
    r"|fail \"coordinator\.exports\.egress\.cidr or coordinator\.exports\.egress\.to is required when coordinator\.exports\.enabled\"|toYaml \. \| nindent (?:4|6|8)"
    r"|if ne \(toString \.Values\.coordinator\.exports\.[A-Za-z]+\) \"\""
    r"|\.Release\.Namespace(?: \| quote)?"
    r"|\.Values\.(?:image|network|postgres\.storage|oidc|broker\.catalogJson)\b.*"
    r") -?\}\}$"
)
bad = []
for f in sorted(glob.glob("charts/kubeclaw/templates/*.yaml")):
    if f.endswith(("bootstrap-job.yaml", "broker-egress-extra.yaml", "broker-envoy.yaml", "coordinator-egress-profiles.yaml", "coordinator-pdb.yaml")):
        continue
    for m in re.finditer(r"\{\{.*?\}\}", open(f).read()):
        if not allowed.match(m.group(0)):
            bad.append(f"{f}: {m.group(0)}")
print("\n".join(bad))
PY
! grep -q . "$T/actions"; check "the generated templates hold only the table's actions" $?
grep -q . "$T/actions" && sed 's/^/       /' "$T/actions"
n="$(grep -h '^kind: ' $(ls charts/kubeclaw/templates/*.yaml | grep -v 'bootstrap-job\|broker-egress-extra\|broker-envoy\|coordinator-egress-profiles\|coordinator-pdb') | wc -l)"
[ "$n" = 40 ]; check "40 generated objects (the render's 41 minus the Namespace): $n" $?
grep -q '^kind: Namespace' charts/kubeclaw/templates/*.yaml; [ "$?" = 1 ]; check "no Namespace object in the chart" $?
head -1 charts/kubeclaw/templates/deployments.yaml | grep -q 'DO NOT EDIT'; check "generated files carry the DO NOT EDIT header" $?
grep -q 'anthropic' charts/kubeclaw/README.md && grep -q 'minimal-values:start' charts/kubeclaw/README.md; check "the README shows the minimal values file" $?
grep -q '^version: "0.1.0"$' charts/kubeclaw/Chart.yaml && grep -q '^appVersion: "0.1.0"$' charts/kubeclaw/Chart.yaml; check "Chart.yaml version and appVersion are the workspace version" $?

# ---- e2e scripts (static) ----
for f in e2e-lib e2e-install e2e-multi-install; do bash -n "scripts/chart/$f.sh"; check "scripts/chart/$f.sh parses" $?; done
grep -q 'PROFILE=kubeclaw-tenants' scripts/chart/e2e-multi-install.sh; check "e2e-multi-install.sh names the profile kubeclaw-tenants" $?
{ [ "$(grep -hoE '10\.96\.0\.[1-9][0-9]*' scripts/chart/e2e-multi-install.sh | sort -u | wc -l)" = 4 ]; }; check "e2e-multi-install.sh uses four distinct DNS IPs (two pairs)" $?
! grep -nE '^[^#]*\b(kubectl|helm) ' scripts/chart/e2e-multi-install.sh | grep -v 'command -v helm' | grep -q .; check "e2e-multi-install.sh calls kubectl and helm only through kc/hm" $?

# ---- scripts/install-helm.sh ----
bash -n scripts/install-helm.sh; check "install-helm.sh parses" $?
mkdir -p "$T/dl/linux-amd64" "$T/inst"
printf '#!/bin/sh\necho v3.16.3+gfixture\n' >"$T/dl/linux-amd64/helm"; chmod 0755 "$T/dl/linux-amd64/helm"
(cd "$T/dl" && tar -czf helm-v3.16.3-linux-amd64.tar.gz linux-amd64)
SHA="$(sha256sum "$T/dl/helm-v3.16.3-linux-amd64.tar.gz" | cut -d' ' -f1)"
if [ "$(uname -s)-$(uname -m)" = Linux-x86_64 ]; then
  HELM_DOWNLOAD_BASE="file://$T/dl" scripts/install-helm.sh "$T/inst/bad" >"$T/ih.out" 2>"$T/ih.err"; rc=$?
  { [ "$rc" != 0 ] && [ ! -e "$T/inst/bad/helm" ] && grep -q 'does not match' "$T/ih.err"; }; check "install-helm.sh rejects a wrong checksum and installs nothing" $?
  HELM_DOWNLOAD_BASE="file://$T/dl" HELM_SHA256_OVERRIDE="$SHA" scripts/install-helm.sh "$T/inst/good" >"$T/ih.out" 2>"$T/ih.err"; rc=$?
  { [ "$rc" = 0 ] && [ -x "$T/inst/good/helm" ]; }; check "install-helm.sh installs a tarball whose checksum matches" $?
  HELM_DOWNLOAD_BASE="file://$T/dl" scripts/install-helm.sh "$T/inst/good" 2>&1 | grep -q 'already in'; check "install-helm.sh skips the download when that version is present" $?
else
  skip "install-helm.sh fixtures need linux-x86_64"
fi
HELM_DOWNLOAD_BASE="http://example.invalid" scripts/install-helm.sh "$T/inst/x" >/dev/null 2>"$T/ih2.err"; rc=$?
{ [ "$rc" != 0 ] && grep -q 'https' "$T/ih2.err"; }; check "install-helm.sh refuses a plain http download base" $?

# ---- the helm cases ----
have_helm=1
if ! command -v helm >/dev/null 2>&1; then
  have_helm=0; why="helm not on PATH (install: scripts/install-helm.sh ~/.local/bin)"
elif ! python3 -I -c 'import yaml' >/dev/null 2>&1; then
  have_helm=0; why="PyYAML is missing for python3 (apt-get install python3-yaml)"
fi
if [ "$have_helm" = 0 ]; then
  if [ "${KUBECLAW_REQUIRE_HELM:-}" = 1 ]; then bad "helm cases: $why, and KUBECLAW_REQUIRE_HELM=1"; else skip "$why"; fi
else
  C=charts/kubeclaw
  R="$T/r"; mkdir -p "$R"
  render() { local name="$1"; shift; helm template kubeclaw "$C" -n "${CHART_TEST_NS:-kubeclaw}" "$@" >"$R/$name.yaml" 2>"$R/$name.err"; }
  helm lint "$C" >"$T/lint1" 2>&1; check "helm lint (default values)" $?
  helm lint "$C" --set bootstrap.adminPasswordSecret=s >"$T/lint2" 2>&1; check "helm lint (with the hook)" $?
  kubectl kustomize deploy/overlays/production >"$R/kustomize.yaml"
  render default; check "helm template (default values)" $?
  grep -q '{{' "$R/default.yaml"; [ "$?" = 1 ]; check "no {{ left in the default render" $?
  render hook --set bootstrap.adminPasswordSecret=pwsecret-xyz --set bootstrap.adminUsername=boss; check "helm template (hook)" $?
  render img --set image.tag=9.9.9 --set image.registry=r.example/x --set bootstrap.adminPasswordSecret=s; check "helm template (image overrides)" $?
  render cidr --set network.serviceCIDR=172.20.0.0/16 --set network.podCIDR=172.30.0.0/16 --set network.kubeAPIServerIP=172.20.0.1 \
    --set network.restrictedDnsIP=172.20.0.53 --set network.brokerDnsIP=172.20.0.54; check "helm template (CIDR values)" $?
  printf '{"entries": [{"id": "only", "host": "example.test", "port": 443, "scheme": "https"}]}\n' >"$T/catalog.json"
  render catalog --set-file broker.catalogJson="$T/catalog.json"; check "helm template (catalogJson)" $?
  render nooidc --set oidc.enabled=false; check "helm template (oidc.enabled=false)" $?
  render model --set coordinator.model=claude-test; check "helm template (model)" $?
  render oidcvals --set oidc.issuer=https://idp.example --set oidc.brokerJwksUrl=https://b.example/keys --set oidc.audience=a --set oidc.adminAudience=b
  check "helm template (oidc values)" $?
  render storage --set postgres.storage.size=20Gi --set postgres.storage.storageClassName=fast; check "helm template (storage)" $?
  CHART_TEST_NS=other render other; check "helm template (-n other)" $?
  CHART_TEST_NS=123 render numns --set coordinator.model=m; check "helm template (-n 123: a numeric namespace)" $?
  render extras --set coordinator.extraEnv[0].name=KUBECLAW_AGENT_RUN_API --set-string coordinator.extraEnv[0].value=true \
    --set broker.publicHttpsEgress=true --set coordinator.model=m; check "helm template (extraEnv, publicHttpsEgress)" $?
  printf 'broker:\n  extraEgress:\n    - to:\n        - ipBlock: {cidr: 203.0.113.10/32}\n      ports:\n        - {protocol: TCP, port: 8443}\n' >"$T/egress.yaml"
  render egress -f "$T/egress.yaml"; check "helm template (extraEgress only)" $?
  render adminpeers --set 'coordinator.adminClients[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name=ops' \
    --set-string 'coordinator.adminClients[0].podSelector.matchLabels.kubeclaw\.io/admin-client=true'; check "helm template (coordinator.adminClients)" $?
  printf 'coordinator:\n  extraVolumes: [{name: cap-ca, secret: {secretName: capability-ca, defaultMode: 288}}]\n  extraVolumeMounts: [{name: cap-ca, mountPath: /etc/kubeclaw/capability-ca, readOnly: true}]\n  extraEnv: [{name: KUBECLAW_CAPABILITY_CA_BUNDLE, value: /etc/kubeclaw/capability-ca/ca.pem}]\n' >"$T/extravols.yaml"
  render extravols -f "$T/extravols.yaml"; check "helm template (coordinator.extraVolumes, extraVolumeMounts)" $?
  printf '{"profiles": [{"name": "scan", "tools": [{"name": "nmap_scan", "image": "registry.example/nmap@sha256:%s"}], "dns": "cluster"}]}\n' \
    "$(printf 'a%.0s' $(seq 64))" >"$T/profiles.json"
  render egressprof --set-file coordinator.egressProfiles="$T/profiles.json"; check "helm template (coordinator.egressProfiles)" $?
  render egressvols --set-file coordinator.egressProfiles="$T/profiles.json" -f "$T/extravols.yaml"; check "helm template (egressProfiles with extraVolumes)" $?
  # the guards: each of these must FAIL the render with its message
  fails() { local name="$1" want="$2"; shift 2; if helm template kubeclaw "$C" -n kubeclaw "$@" >/dev/null 2>"$T/f-$name.err"; then bad "helm template must fail: $name"; else grep -q -- "$want" "$T/f-$name.err"; check "helm template fails: $name" $?; fi; }
  fails extraenv-reserved 'KUBECLAW_NAMESPACE is already set by the chart' --set coordinator.extraEnv[0].name=KUBECLAW_NAMESPACE --set coordinator.extraEnv[0].value=x
  fails extraenv-model 'KUBECLAW_MODEL is already set by the chart' --set coordinator.extraEnv[0].name=KUBECLAW_MODEL --set coordinator.extraEnv[0].value=x
  fails extraenv-generated 'KUBECLAW_GRPC_BIND is already set by the chart' --set coordinator.extraEnv[0].name=KUBECLAW_GRPC_BIND --set coordinator.extraEnv[0].value=x
  render rustexplicit --set broker.dataPlane=rust; check "helm template (broker.dataPlane=rust)" $?
  render envoy --set broker.dataPlane=envoy; check "helm template (broker.dataPlane=envoy)" $?
  render envoystats --set broker.dataPlane=envoy --set broker.envoy.statsIngress=true; check "helm template (envoy, statsIngress)" $?
  render envoyimg --set broker.dataPlane=envoy --set broker.envoy.image.tag=x --set broker.envoy.image.repository=r.example/envoy; check "helm template (envoy image overrides)" $?
  render envoyres --set broker.dataPlane=envoy --set broker.envoy.resources.limits.memory=2Gi --set broker.envoy.resources.requests.memory=2Gi; check "helm template (envoy resources)" $?
  render brokerres --set broker.resources.limits.memory=2Gi; check "helm template (broker resources)" $?
  render envoybrokerres --set broker.dataPlane=envoy --set broker.resources.limits.memory=2Gi; check "helm template (envoy, broker resources)" $?
  render envoyoff --set broker.dataPlane=rust --set broker.envoy.statsIngress=true --set broker.envoy.image.tag=x; check "helm template (rust, envoy values ignored)" $?
  fails dataplane-bogus 'broker.dataPlane must be rust or envoy' --set broker.dataPlane=bogus
  fails dataplane-empty 'broker.dataPlane must be rust or envoy' --set broker.dataPlane=
  # the reference for the parity check: kustomize production + the envoy-egress component, rendered from a scratch overlay (the
  # recipe of e2e/tests/install_render.rs envoy_overlay_render: the overlay's own files, `../../` rewritten, one `components:` entry)
  EOV="target/envoy-chart-parity-$$"; mkdir -p "$EOV"
  for f in deploy/overlays/production/*; do [ "$(basename "$f")" = kustomization.yaml ] || cp "$f" "$EOV/"; done
  { sed 's#- \.\./\.\./#- ../../deploy/#' deploy/overlays/production/kustomization.yaml; printf 'components:\n  - ../../deploy/components/envoy-egress\n'; } >"$EOV/kustomization.yaml"
  kubectl kustomize "$EOV" >"$R/kustomize-envoy.yaml"; check "kubectl kustomize production + the envoy-egress component" $?
  rm -rf "$EOV"
  cmp -s charts/kubeclaw/files/envoy.yaml crates/broker/envoy/envoy.yaml; check "the chart file files/envoy.yaml is byte-equal to crates/broker/envoy/envoy.yaml" $?
  render ha --set coordinator.ha.enabled=true; check "helm template (coordinator.ha.enabled)" $?
  render ha30 --set coordinator.ha.enabled=true --set coordinator.ha.drainSeconds=30; check "helm template (ha, drainSeconds 30)" $?
  render haoff --set coordinator.ha.enabled=false --set coordinator.ha.replicas=1 --set coordinator.ha.drainSeconds=999; check "helm template (ha off, ha values ignored)" $?
  fails ha-drain-high 'coordinator.ha.drainSeconds: 601 is outside' --set coordinator.ha.enabled=true --set coordinator.ha.drainSeconds=601
  fails ha-drain-negative 'coordinator.ha.drainSeconds: -1 is outside' --set coordinator.ha.enabled=true --set coordinator.ha.drainSeconds=-1
  fails ha-replicas-one 'coordinator.ha.replicas: 1 is below 2' --set coordinator.ha.enabled=true --set coordinator.ha.replicas=1
  fails extraenv-ha-mode 'KUBECLAW_COORDINATOR_MODE is already set by the chart: use coordinator.ha' --set coordinator.extraEnv[0].name=KUBECLAW_COORDINATOR_MODE --set coordinator.extraEnv[0].value=x
  fails extraenv-ha-drain 'KUBECLAW_COORDINATOR_DRAIN_SECONDS is already set by the chart: use coordinator.ha' --set coordinator.extraEnv[0].name=KUBECLAW_COORDINATOR_DRAIN_SECONDS --set coordinator.extraEnv[0].value=x
  fails extraenv-ha-podip 'KUBECLAW_POD_IP is already set by the chart: use coordinator.ha' --set coordinator.extraEnv[0].name=KUBECLAW_POD_IP --set coordinator.extraEnv[0].value=x
  EXP=(--set coordinator.exports.enabled=true --set coordinator.exports.s3.endpoint=http://garage.storage.svc:3900 --set coordinator.exports.s3.region=garage --set coordinator.exports.s3.bucket=exports --set coordinator.exports.egress.cidr=10.20.30.40/32)
  EXPS=(--set coordinator.exports.enabled=true --set coordinator.exports.s3.endpoint=http://garage.storage.svc:3900 --set coordinator.exports.s3.region=garage --set coordinator.exports.s3.bucket=exports --set 'coordinator.exports.egress.to[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name=storage' --set coordinator.exports.egress.to[0].podSelector.matchLabels.app=garage)
  render exports "${EXP[@]}"; check "helm template (coordinator.exports.enabled)" $?
  render exportscaps "${EXP[@]}" --set coordinator.exports.s3.prefix=inst1 --set coordinator.exports.credentialsSecret=my-keys --set coordinator.exports.fileMaxBytes=2147483648 --set coordinator.exports.principalMaxBytes=0 --set coordinator.exports.retainSeconds=86400 --set coordinator.exports.egress.port=9000; check "helm template (exports, caps, secret, port)" $?
  render exportssel "${EXPS[@]}"; check "helm template (exports, in-cluster selector peer)" $?
  render exportsboth "${EXPS[@]}" --set coordinator.exports.egress.cidr=10.20.30.40/32; check "helm template (exports, selector peer and cidr)" $?
  render exportsoff --set coordinator.exports.enabled=false --set coordinator.exports.s3.endpoint=http://x:1 --set coordinator.exports.egress.cidr=10.0.0.1/32; check "helm template (exports off, exports values ignored)" $?
  fails exports-endpoint 'coordinator.exports.s3.endpoint is required' --set coordinator.exports.enabled=true --set coordinator.exports.s3.region=r --set coordinator.exports.s3.bucket=b --set coordinator.exports.egress.cidr=10.0.0.1/32
  fails exports-region 'coordinator.exports.s3.region is required' --set coordinator.exports.enabled=true --set coordinator.exports.s3.endpoint=http://x:1 --set coordinator.exports.s3.bucket=b --set coordinator.exports.egress.cidr=10.0.0.1/32
  fails exports-bucket 'coordinator.exports.s3.bucket is required' --set coordinator.exports.enabled=true --set coordinator.exports.s3.endpoint=http://x:1 --set coordinator.exports.s3.region=r --set coordinator.exports.egress.cidr=10.0.0.1/32
  fails exports-cidr 'coordinator.exports.egress.cidr or coordinator.exports.egress.to is required' --set coordinator.exports.enabled=true --set coordinator.exports.s3.endpoint=http://x:1 --set coordinator.exports.s3.region=r --set coordinator.exports.s3.bucket=b
  fails extraenv-egress-profiles 'KUBECLAW_EGRESS_PROFILES_PATH is already set by the chart: use coordinator.egressProfiles' --set-file coordinator.egressProfiles="$T/profiles.json" --set coordinator.extraEnv[0].name=KUBECLAW_EGRESS_PROFILES_PATH --set coordinator.extraEnv[0].value=x
  render egressenv --set coordinator.extraEnv[0].name=KUBECLAW_EGRESS_PROFILES_PATH --set coordinator.extraEnv[0].value=/mnt/p.json; check "helm template (KUBECLAW_EGRESS_PROFILES_PATH in extraEnv without egressProfiles)" $?
  fails extraenv-exports 'KUBECLAW_EXPORT_S3_BUCKET is already set by the chart' --set coordinator.extraEnv[0].name=KUBECLAW_EXPORT_S3_BUCKET --set coordinator.extraEnv[0].value=x
  fails extraegress-not-a-list 'broker.extraEgress must be a list' --set-string broker.extraEgress=oops
  fails adminclients-not-a-list 'coordinator.adminClients must be a list' --set-string coordinator.adminClients=oops
  fails extravolumes-not-a-list 'coordinator.extraVolumes must be a list' --set coordinator.extraVolumes.name=x
  fails extravolumemounts-not-a-list 'coordinator.extraVolumeMounts must be a list' --set-string coordinator.extraVolumeMounts=oops
  fails podcidr-empty 'network.podCIDR must be set' --set broker.publicHttpsEgress=true --set network.podCIDR=
  fails servicecidr-empty 'network.serviceCIDR must be set' --set broker.publicHttpsEgress=true --set network.serviceCIDR=
  # a second release in one cluster: its own namespace and its own two DNS Service addresses (the chart's network.* values)
  render_tenant() { local ns="$1" a="$2" b="$3"; helm template kubeclaw "$C" -n "$ns" --set network.restrictedDnsIP="$a" --set network.brokerDnsIP="$b" \
    >"$R/$ns.yaml" 2>"$R/$ns.err"; }
  render_tenant tenant-a 10.96.1.53 10.96.1.54; check "helm template -n tenant-a (its own DNS addresses)" $?
  render_tenant tenant-b 10.96.2.53 10.96.2.54; check "helm template -n tenant-b (its own DNS addresses)" $?
  python3 -I - "$C/README.md" >"$T/minimal.yaml" <<'PY'
import re, sys
t = open(sys.argv[1]).read()
m = re.search(r"<!-- minimal-values:start -->\n```yaml\n(.*?)```\n<!-- minimal-values:end -->", t, re.S)
sys.stdout.write(m.group(1))
PY
  [ -s "$T/minimal.yaml" ]; check "the README's minimal values file is extractable" $?
  helm lint "$C" -f "$T/minimal.yaml" >"$T/lint3" 2>&1; check "helm lint -f (the README's minimal values file)" $?
  render minimal -f "$T/minimal.yaml"; check "helm template -f (the README's minimal values file)" $?

  python3 -I - "$R" "$T/catalog.json" "$T/profiles.json" <<'PY'
import copy, json, sys, yaml

R, catalog_file, profiles_file = sys.argv[1], sys.argv[2], sys.argv[3]
fails = 0
def ok(d): print(f"ok   - {d}")
def bad(d, extra=""):
    global fails; fails += 1; print(f"FAIL - {d}"); print(extra)
def check(d, cond, extra=""):
    ok(d) if cond else bad(d, extra)

def load(name):
    out = {}
    for o in yaml.safe_load_all(open(f"{R}/{name}.yaml")):
        if not o or o.get("kind") == "Namespace" and name.startswith("kustomize"):
            continue
        md = o["metadata"]
        out[f'{o["kind"]}/{md.get("namespace", "")}/{md["name"]}'] = o
    if not name.startswith("kustomize"):
        # The chart always renders the broker's two binding variables (their defaults equal the broker's built-in ones); the kustomize
        # base sets neither, so they are dropped from every chart-side render before any comparison with it.
        bd = [o for o in out.values() if o["kind"] == "Deployment" and o["metadata"]["name"] == "broker"][0]
        for c in bd["spec"]["template"]["spec"]["containers"]:
            if c["name"] == "broker":
                c["env"] = [e for e in c["env"] if not e["name"].startswith(("KUBECLAW_BROKER_POD_BINDING", "KUBECLAW_BROKER_JOB_REGISTRY_GRACE"))]
    return out

def flat(o, p=""):
    if isinstance(o, dict):
        for k, v in o.items():
            yield from flat(v, f"{p}/{k}")
    elif isinstance(o, list):
        for i, v in enumerate(o):
            yield from flat(v, f"{p}/{i}")
    else:
        yield p, o

def leafdiff(a, b):
    """Leaf differences of two object sets (same key sets): [(key, path, old, new)]."""
    out = []
    for k in sorted(set(a) | set(b)):
        fa, fb = dict(flat(a.get(k, {}))), dict(flat(b.get(k, {})))
        for p in sorted(set(fa) | set(fb)):
            if fa.get(p) != fb.get(p):
                out.append((k, p, fa.get(p), fb.get(p)))
    return out

kz, d = load("kustomize"), load("default")
# The one expected difference: the overlay's image placeholders become the chart's default registry and the appVersion tag.
kz = json.loads(json.dumps(kz).replace("REGISTRY/", "ghcr.io/mrmagooey/").replace(":CHANGEME", ":0.1.0"))
check("default render has the same object keys as the kustomize render", set(kz) == set(d),
      f"only kustomize: {sorted(set(kz) - set(d))}; only chart: {sorted(set(d) - set(kz))}")
mism = [k for k in kz if k in d and kz[k] != d[k]]
check("every default-render object equals the kustomize object", not mism, "\n".join(f"{k}: {leafdiff({k: kz[k]}, {k: d[k]})[:3]}" for k in mism))
check("40 objects in the default render", len(d) == 40, str(len(d)))
check("no hook in the default render", not any(k.startswith("Job/") for k in d))
check("the default render has no storageClassName", "storageClassName" not in d["PersistentVolumeClaim/kubeclaw/postgres-data"]["spec"])
check("the default render has no KUBECLAW_MODEL", "KUBECLAW_MODEL" not in json.dumps(d))

# broker.dataPlane
check("default render with broker.dataPlane=rust set explicitly equals the default render", load("rustexplicit") == d)
check("rust render ignores the broker.envoy values", load("envoyoff") == d)
_rb = [c for c in d["Deployment/kubeclaw/broker"]["spec"]["template"]["spec"]["containers"] if c["name"] == "broker"][0]
check("rust render: the broker probes use the health port 9008, not the proxy port",
      _rb["readinessProbe"]["httpGet"]["port"] == 9008 and _rb["livenessProbe"]["httpGet"]["port"] == 9008, str(_rb.get("readinessProbe")))
check("rust render: the broker container has the broker-health port 9008 beside http 8443 and internal 8444",
      {(p["name"], p["containerPort"]) for p in _rb["ports"]} == {("http", 8443), ("internal", 8444), ("broker-health", 9008)}, str(_rb["ports"]))
ke = json.loads(json.dumps(load("kustomize-envoy")).replace("REGISTRY/", "ghcr.io/mrmagooey/").replace(":CHANGEME", ":0.1.0"))
ke_nostats = {k: v for k, v in ke.items() if not k.endswith("/envoy-stats-ingress")}
ev, evs = load("envoy"), load("envoystats")
check("envoy render: 41 objects (40 + the ConfigMap envoy-config)", len(ev) == 41 and "ConfigMap/kubeclaw/envoy-config" in ev, str(len(ev)))
check("envoystats render: 42 objects (+ NetworkPolicy envoy-stats-ingress)", len(evs) == 42 and "NetworkPolicy/kubeclaw/envoy-stats-ingress" in evs, str(len(evs)))
check("envoy render has no envoy-stats-ingress policy", "NetworkPolicy/kubeclaw/envoy-stats-ingress" not in ev)
check("envoy render has the same object keys as kustomize production + the component (without the stats policy)", set(ev) == set(ke_nostats),
      f"only kustomize: {sorted(set(ke_nostats) - set(ev))}; only chart: {sorted(set(ev) - set(ke_nostats))}")
mism = [k for k in ke_nostats if k in ev and ke_nostats[k] != ev[k]]
check("envoy render: every object equals kustomize production + the envoy-egress component", not mism,
      "\n".join(f"{k}: {leafdiff({k: ke_nostats[k]}, {k: ev[k]})[:4]}" for k in mism))
check("envoystats render equals kustomize production + the envoy-egress component, policy included", evs == ke,
      str([k for k in ke if evs.get(k) != ke[k]]))
check("envoy render differs from the default in the broker Deployment and the ConfigMap only",
      {k for k in ev if ev.get(k) != d.get(k)} == {"Deployment/kubeclaw/broker", "ConfigMap/kubeclaw/envoy-config"})
for label, r in (("envoy", ev), ("envoystats", evs)):
    ps = r["Deployment/kubeclaw/broker"]["spec"]["template"]["spec"]
    ports = [(c["name"], p["name"], p["containerPort"]) for c in ps["containers"] + ps.get("initContainers", []) for p in c.get("ports", [])]
    names = [n for _, n, _ in ports]
    check(f"{label} render: container port names are unique across containers and initContainers", len(names) == len(set(names)) and "http" in names, str(ports))
    bp = [p for c, n, p in ports if c == "broker"]
    check(f"{label} render: the broker container has no 8443 port", 8443 not in bp and 9008 in bp, str(ports))
    broker = [c for c in ps["containers"] if c["name"] == "broker"][0]
    check(f"{label} render: the broker probes use 9008", broker["readinessProbe"]["httpGet"]["port"] == 9008 and broker["livenessProbe"]["httpGet"]["port"] == 9008)
    roots = [c for c in ps["initContainers"] if c["name"] == "envoy-roots"][0]
    check(f"{label} render: the envoy-roots initContainer image equals the broker container image", roots["image"] == broker["image"], f"{roots['image']} {broker['image']}")
    check(f"{label} render: the container order is broker, envoy (default-container keeps logs on the broker)",
          [c["name"] for c in ps["containers"]] == ["broker", "envoy"]
          and r["Deployment/kubeclaw/broker"]["spec"]["template"]["metadata"]["annotations"] == {"kubectl.kubernetes.io/default-container": "broker"})
ep = [c for c in evs["Deployment/kubeclaw/broker"]["spec"]["template"]["spec"]["containers"] if c["name"] == "envoy"][0]
check("the default envoy image is envoyproxy/envoy:distroless-v1.40.2 and memory is 1536Mi", ep["image"] == "envoyproxy/envoy:distroless-v1.40.2"
      and ep["resources"] == {"requests": {"memory": "1536Mi"}, "limits": {"memory": "1536Mi"}}, str(ep))
eo = [c for c in load("envoyimg")["Deployment/kubeclaw/broker"]["spec"]["template"]["spec"]["containers"] if c["name"] == "envoy"][0]
check("broker.envoy.image overrides land on the envoy container", eo["image"] == "r.example/envoy:x", eo["image"])
er = [c for c in load("envoyres")["Deployment/kubeclaw/broker"]["spec"]["template"]["spec"]["containers"] if c["name"] == "envoy"][0]
check("broker.envoy.resources overrides land on the envoy container", er["resources"]["limits"] == {"memory": "2Gi"} and er["resources"]["requests"] == {"memory": "2Gi"}, str(er["resources"]))
def broker_c(name, rname="broker"):
    return [c for c in load(name)["Deployment/kubeclaw/broker"]["spec"]["template"]["spec"]["containers"] if c["name"] == rname][0]
want_res = {"requests": {"memory": "256Mi", "cpu": "100m"}, "limits": {"memory": "1Gi"}}
check("rust render: the broker container carries the default resources (no cpu limit)", broker_c("default")["resources"] == want_res, str(broker_c("default")["resources"]))
check("envoy render: the broker container carries the same default resources", broker_c("envoy")["resources"] == want_res, str(broker_c("envoy")["resources"]))
check("broker.resources overrides land on the broker container (rust)", broker_c("brokerres")["resources"]["limits"] == {"memory": "2Gi"})
check("broker.resources overrides land on the broker container (envoy)", broker_c("envoybrokerres")["resources"]["limits"] == {"memory": "2Gi"})
check("broker.resources leaves the envoy container's resources unchanged",
      broker_c("envoybrokerres", "envoy")["resources"] == ep["resources"] == {"requests": {"memory": "1536Mi"}, "limits": {"memory": "1536Mi"}})
check("the chart's envoy-config data equals crates/broker/envoy/envoy.yaml byte for byte",
      ev["ConfigMap/kubeclaw/envoy-config"]["data"] == {"envoy.yaml": open("crates/broker/envoy/envoy.yaml").read()})

# coordinator.ha
def cdep(o): return o["Deployment/kubeclaw/coordinator"]
dep0, ha, ha30, haoff = cdep(d), load("ha"), load("ha30"), load("haoff")
check("ha disabled: a single replica, Recreate and no rollingUpdate key at all",
      dep0["spec"]["replicas"] == 1 and dep0["spec"]["strategy"] == {"type": "Recreate"}, str(dep0["spec"]["strategy"]))
check("ha disabled: no PDB, no topology spread, no grace period, no HA env",
      "PodDisruptionBudget/kubeclaw/coordinator" not in d and "topologySpreadConstraints" not in dep0["spec"]["template"]["spec"]
      and "terminationGracePeriodSeconds" not in dep0["spec"]["template"]["spec"]
      and not {"KUBECLAW_COORDINATOR_MODE", "KUBECLAW_COORDINATOR_DRAIN_SECONDS", "KUBECLAW_POD_IP"} & {e["name"] for e in dep0["spec"]["template"]["spec"]["containers"][0]["env"]})
check("ha disabled: byte-equal to the default whatever the other coordinator.ha values are", haoff == d)
peer_ports = [{"protocol": "TCP", "port": 9002}, {"protocol": "TCP", "port": 9003}]
def peer_rules(o, pol, key, side):
    return [r for r in o[f"NetworkPolicy/kubeclaw/{pol}"]["spec"][key]
            if r.get(side) == [{"podSelector": {"matchLabels": {"app": "coordinator"}}}]]
check("ha disabled: the peer rules are absent",
      not peer_rules(d, "coordinator-gateway-ingress", "ingress", "from") and not peer_rules(d, "coordinator-egress", "egress", "to"))
hd = cdep(ha)
hp = hd["spec"]["template"]["spec"]
henv = {e["name"]: e for e in hp["containers"][0]["env"]}
check("ha enabled: three replicas and RollingUpdate maxSurge 1, maxUnavailable 0",
      hd["spec"]["replicas"] == 3 and hd["spec"]["strategy"] == {"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 1, "maxUnavailable": 0}}, str(hd["spec"]["strategy"]))
check("ha enabled: grace 165 (drain 120 + 45), mode active, drain 120, pod IP from status.podIP",
      hp["terminationGracePeriodSeconds"] == 165 and henv["KUBECLAW_COORDINATOR_MODE"]["value"] == "active"
      and henv["KUBECLAW_COORDINATOR_DRAIN_SECONDS"]["value"] == "120"
      and henv["KUBECLAW_POD_IP"]["valueFrom"] == {"fieldRef": {"fieldPath": "status.podIP"}}, str(hp.get("terminationGracePeriodSeconds")))
check("ha enabled: topology spread across nodes, ScheduleAnyway",
      hp["topologySpreadConstraints"] == [{"maxSkew": 1, "topologyKey": "kubernetes.io/hostname", "whenUnsatisfiable": "ScheduleAnyway",
                                           "labelSelector": {"matchLabels": {"app": "coordinator"}}}], str(hp.get("topologySpreadConstraints")))
ing, egr = peer_rules(ha, "coordinator-gateway-ingress", "ingress", "from"), peer_rules(ha, "coordinator-egress", "egress", "to")
check("ha enabled: one ingress and one egress peer rule, app=coordinator on 9002 and 9003",
      len(ing) == 1 and len(egr) == 1 and sorted(ing[0]["ports"], key=lambda p: p["port"]) == peer_ports
      and sorted(egr[0]["ports"], key=lambda p: p["port"]) == peer_ports, f"{ing} {egr}")
pdb = ha.get("PodDisruptionBudget/kubeclaw/coordinator")
check("ha enabled: a PodDisruptionBudget, maxUnavailable 1, selecting the coordinator",
      pdb is not None and pdb["spec"] == {"maxUnavailable": 1, "selector": {"matchLabels": {"app": "coordinator"}}}, str(pdb))
check("ha enabled: only the coordinator Deployment, the two policies and the PDB differ from the default",
      set(ha) - set(d) == {"PodDisruptionBudget/kubeclaw/coordinator"}
      and {k for k in d if ha[k] != d[k]} == {"Deployment/kubeclaw/coordinator", "NetworkPolicy/kubeclaw/coordinator-gateway-ingress", "NetworkPolicy/kubeclaw/coordinator-egress"})
tp = cdep(ha30)["spec"]["template"]["spec"]
check("drainSeconds 30: grace 75 and the drain variable 30 (grace is computed from the drain)",
      tp["terminationGracePeriodSeconds"] == 75
      and {e["name"]: e.get("value") for e in tp["containers"][0]["env"]}["KUBECLAW_COORDINATOR_DRAIN_SECONDS"] == "30")

# coordinator.exports
ex, exc, exo = load("exports"), load("exportscaps"), load("exportsoff")
def cenv(o): return {e["name"]: e for e in cdep(o)["spec"]["template"]["spec"]["containers"][0]["env"]}
def egress_rules(o): return o["NetworkPolicy/kubeclaw/coordinator-egress"]["spec"]["egress"]
check("exports off: byte-equal to the default whatever the other exports values are", exo == d)
check("exports off: no export variable and no bucket egress rule",
      not [n for n in cenv(d) if n.startswith("KUBECLAW_EXPORT")] and len(egress_rules(d)) == len(egress_rules(exo)))
ee = cenv(ex)
check("exports on: the switch and the three required settings",
      ee["KUBECLAW_EXPORTS"]["value"] == "true" and ee["KUBECLAW_EXPORT_S3_ENDPOINT"]["value"] == "http://garage.storage.svc:3900"
      and ee["KUBECLAW_EXPORT_S3_REGION"]["value"] == "garage" and ee["KUBECLAW_EXPORT_S3_BUCKET"]["value"] == "exports", str(ee))
check("exports on: the keys come from the Secret export-bucket-credentials and are never literal",
      ee["KUBECLAW_EXPORT_S3_ACCESS_KEY_ID"] == {"name": "KUBECLAW_EXPORT_S3_ACCESS_KEY_ID", "valueFrom": {"secretKeyRef": {"name": "export-bucket-credentials", "key": "access-key-id"}}}
      and ee["KUBECLAW_EXPORT_S3_SECRET_ACCESS_KEY"] == {"name": "KUBECLAW_EXPORT_S3_SECRET_ACCESS_KEY", "valueFrom": {"secretKeyRef": {"name": "export-bucket-credentials", "key": "secret-access-key"}}}, str(ee))
check("exports on, no caps given: no cap, retention or prefix variable (the coordinator's defaults apply)",
      not {"KUBECLAW_EXPORT_S3_PREFIX", "KUBECLAW_EXPORT_FILE_MAX_BYTES", "KUBECLAW_EXPORT_TASK_MAX_BYTES", "KUBECLAW_EXPORT_PRINCIPAL_MAX_BYTES",
           "KUBECLAW_EXPORT_TOTAL_MAX_BYTES", "KUBECLAW_EXPORT_RETAIN_SECONDS"} & set(ee))
bucket_rule = {"ports": [{"port": 3900, "protocol": "TCP"}], "to": [{"ipBlock": {"cidr": "10.20.30.40/32"}}]}
check("exports on: coordinator-egress gains exactly one rule, the endpoint's address and port",
      len(egress_rules(ex)) == len(egress_rules(d)) + 1 and bucket_rule in egress_rules(ex), str(egress_rules(ex)))
check("exports on: only the coordinator Deployment and coordinator-egress differ from the default",
      set(ex) == set(d) and {k for k in d if ex[k] != d[k]} == {"Deployment/kubeclaw/coordinator", "NetworkPolicy/kubeclaw/coordinator-egress"})
ec = cenv(exc)
check("exports caps: strings of whole numbers (no exponent), 0 kept, prefix and secret name applied",
      ec["KUBECLAW_EXPORT_FILE_MAX_BYTES"]["value"] == "2147483648" and ec["KUBECLAW_EXPORT_PRINCIPAL_MAX_BYTES"]["value"] == "0"
      and ec["KUBECLAW_EXPORT_RETAIN_SECONDS"]["value"] == "86400" and ec["KUBECLAW_EXPORT_S3_PREFIX"]["value"] == "inst1"
      and ec["KUBECLAW_EXPORT_S3_ACCESS_KEY_ID"]["valueFrom"]["secretKeyRef"]["name"] == "my-keys" and "KUBECLAW_EXPORT_TASK_MAX_BYTES" not in ec, str(ec))
check("exports port: the egress rule follows egress.port",
      {"ports": [{"port": 9000, "protocol": "TCP"}], "to": [{"ipBlock": {"cidr": "10.20.30.40/32"}}]} in egress_rules(exc))
sel_peer = {"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "storage"}}, "podSelector": {"matchLabels": {"app": "garage"}}}
exs, exb = load("exportssel"), load("exportsboth")
check("exports selector form: one rule, TCP 3900, the single peer carrying both selectors, no ipBlock",
      {"ports": [{"port": 3900, "protocol": "TCP"}], "to": [sel_peer]} in egress_rules(exs)
      and len(egress_rules(exs)) == len(egress_rules(d)) + 1, str(egress_rules(exs)))
check("exports selector and cidr: both peers in the one rule",
      {"ports": [{"port": 3900, "protocol": "TCP"}], "to": [{"ipBlock": {"cidr": "10.20.30.40/32"}}, sel_peer]} in egress_rules(exb), str(egress_rules(exb)))
check("exports: no rendered object carries an access key value",
      "secret-access-key" not in json.dumps([v for k, v in ex.items() if not k.startswith("Deployment/")]))

# the hook
h = load("hook")
jobs = [k for k in h if k.startswith("Job/")]
check("the hook renders exactly one Job when the Secret is named", len(jobs) == 1, str(jobs))
check("only the hook is added", set(h) - set(d) == set(jobs) and all(h[k] == d[k] for k in d))
if len(jobs) == 1:
    j = h[jobs[0]]
    pod = j["spec"]["template"]
    c = pod["spec"]["containers"][0]
    an = j["metadata"]["annotations"]
    check("hook annotations: post-install,post-upgrade and the delete policy",
          an.get("helm.sh/hook") == "post-install,post-upgrade" and an.get("helm.sh/hook-delete-policy") == "before-hook-creation,hook-succeeded", str(an))
    check("hook: activeDeadlineSeconds 600", j["spec"].get("activeDeadlineSeconds") == 600)
    check("hook: the single kubeclaw label kubeclaw.io/postgres-client",
          pod["metadata"]["labels"] == {"kubeclaw.io/postgres-client": "true"} and not j["metadata"].get("labels"), str(pod["metadata"]))
    ps = pod["spec"]
    check("hook pod: runAsUser/Group/fsGroup 65532, runAsNonRoot, seccomp RuntimeDefault, no token",
          ps["securityContext"] == {"runAsNonRoot": True, "runAsUser": 65532, "runAsGroup": 65532, "fsGroup": 65532, "seccompProfile": {"type": "RuntimeDefault"}}
          and ps.get("automountServiceAccountToken") is False and "serviceAccountName" not in ps, str(ps["securityContext"]))
    cs = c["securityContext"]
    check("hook container: readOnlyRootFilesystem, drop ALL, no privilege escalation",
          cs.get("readOnlyRootFilesystem") is True and cs["capabilities"]["drop"] == ["ALL"] and cs.get("allowPrivilegeEscalation") is False, str(cs))
    vol = [v for v in ps["volumes"] if "secret" in v]
    check("hook: the password Secret volume is 0400 and names the Secret",
          len(vol) == 1 and vol[0]["secret"]["defaultMode"] == 256 and vol[0]["secret"]["secretName"] == "pwsecret-xyz", str(vol))
    check("hook: the Secret volume is mounted read-only", any(m.get("readOnly") and m["name"] == vol[0]["name"] for m in c["volumeMounts"]))
    check("hook: an emptyDir /tmp", any(v.get("emptyDir") is not None for v in ps["volumes"]) and any(m["mountPath"] == "/tmp" for m in c["volumeMounts"]))
    envd = {e["name"]: e for e in c["env"]}
    check("hook: DATABASE_URL from postgres-credentials/database-url",
          envd["DATABASE_URL"]["valueFrom"]["secretKeyRef"] == {"name": "postgres-credentials", "key": "database-url"})
    check("hook: the admin username is the value", envd["ADMIN_USERNAME"]["value"] == "boss")
    leak = json.dumps({"env": c["env"], "command": c.get("command"), "args": c.get("args")})
    check("hook: the Secret name appears neither in env nor in command", "pwsecret-xyz" not in leak)
    check("hook: the password is read from the mounted file on stdin",
          "--admin-password-stdin" in leak and "/run/kubeclaw-bootstrap/password" in leak and "--admin-password " not in leak)
    check("hook: the image is the operator image of the app version", c["image"].endswith("/kubeclaw-operator:0.1.0"), c["image"])

# image overrides
im = load("img")
ld = [x for x in leafdiff(d, {k: v for k, v in im.items() if not k.startswith("Job/")})]
check("image overrides change exactly the three core image refs",
      len(ld) == 3 and all(isinstance(n, str) and n.startswith("r.example/x/kubeclaw-") and n.endswith(":9.9.9") for _, _, _, n in ld), str(ld))
jb = [v for k, v in im.items() if k.startswith("Job/")]
check("image overrides reach the hook image", jb and jb[0]["spec"]["template"]["spec"]["containers"][0]["image"] == "r.example/x/kubeclaw-operator:9.9.9")

# CIDR values
ci = load("cidr")
ld = leafdiff(d, ci)
want = {"10.244.0.0/16,10.96.0.0/12": "172.30.0.0/16,172.20.0.0/16", "10.96.0.1/32": "172.20.0.1/32", "10.96.0.53": "172.20.0.53", "10.96.0.54": "172.20.0.54"}
ok_map = all(want.get(o) == n for _, _, o, n in ld)
from collections import Counter
cnt = Counter(o for _, _, o, _ in ld)
check("CIDR values change exactly the addresses of rows 6 to 9 (1, 3, 3, 2 leaves)",
      ok_map and dict(cnt) == {"10.244.0.0/16,10.96.0.0/12": 1, "10.96.0.1/32": 3, "10.96.0.53": 3, "10.96.0.54": 2}, str(ld))

# catalog
ca = load("catalog")
ld = leafdiff(d, ca)
txt = open(catalog_file).read().strip()
check("catalogJson changes only the broker-catalog catalog.json, to that text",
      len(ld) == 1 and ld[0][0] == "ConfigMap/kubeclaw/broker-catalog" and ld[0][1] == "/data/catalog.json" and ld[0][3].strip() == txt, str(ld))

# oidc off
no = load("nooidc")
names = {"KUBECLAW_OIDC_ISSUER", "KUBECLAW_OIDC_AUDIENCE", "KUBECLAW_BROKER_OIDC_JWKS_URL", "KUBECLAW_ADMIN_OIDC_AUDIENCE"}
exp = copy.deepcopy(d)
cc = exp["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]["containers"][0]
before = len(cc["env"])
cc["env"] = [e for e in cc["env"] if e["name"] not in names]
check("oidc.enabled=false removes exactly the four OIDC env entries", before - len(cc["env"]) == 4 and no == exp)

# model
mo = load("model")
exp = copy.deepcopy(d)
cc = exp["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]["containers"][0]
i = [e["name"] for e in cc["env"]].index("KUBECLAW_NAMESPACE")
cc["env"].insert(i + 1, {"name": "KUBECLAW_MODEL", "value": "claude-test"})
check("coordinator.model adds exactly one KUBECLAW_MODEL entry", mo == exp)

# oidc values
ov = load("oidcvals")
ld = leafdiff(d, ov)
check("oidc values change exactly the four values",
      sorted(n for _, _, _, n in ld) == ["a", "b", "https://b.example/keys", "https://idp.example"] and len(ld) == 4, str(ld))

# storage
st = load("storage")["PersistentVolumeClaim/kubeclaw/postgres-data"]["spec"]
check("storage size and class", st["resources"]["requests"]["storage"] == "20Gi" and st.get("storageClassName") == "fast", str(st))
ld = leafdiff(d, load("storage"))
check("storage values change nothing else", {p for _, p, _, _ in ld} == {"/spec/storageClassName", "/spec/resources/requests/storage"}, str(ld))

# namespace
ot = load("other")
dd = {k.replace("/kubeclaw/", "/other/"): v for k, v in d.items()}
# the cluster-scoped objects carry the release namespace as the first segment of their names (ClusterRole//kubeclaw-x becomes ClusterRole//other-x)
dd = {(k.replace("//kubeclaw-", "//other-") if k.startswith("Cluster") else k): v for k, v in dd.items()}
ld = leafdiff(dd, ot)
def ns_ok(o, n):
    if isinstance(o, str) and o.startswith("kubeclaw-") and o[9:] in ("broker-dns", "restricted-dns", "coordinator-auth-delegator"):
        return n == "other-" + o[9:]
    return n == o.replace(".kubeclaw.svc.", ".other.svc.") and o != n or (o == "kubeclaw" and n == "other")
bad_ld = [x for x in ld if not ns_ok(x[2], x[3]) and x[2] != x[3]]
n_leaf = len([x for x in ld if x[2] != x[3]])
check("-n other changes only namespace occurrences (39 namespace lines, 6 service URLs, 2 OIDC defaults, 1 env, 7 cluster-scoped names: 55 leaves)",
      not bad_ld and n_leaf == 55, f"{n_leaf} leaves; unexpected: {bad_ld[:5]}")
check("-n other keeps the Postgres user and database values",
      all(e["value"] == "kubeclaw" for e in ot["Deployment/other/postgres"]["spec"]["template"]["spec"]["containers"][0]["env"] if e["name"] in ("POSTGRES_USER", "POSTGRES_DB")))

# two releases in one cluster: no shared cluster-scoped name, no shared ClusterIP, each carries its own DNS addresses
ta, tb = load("tenant-a"), load("tenant-b")
def cluster_names(r):
    return {k for k in r if k.split("/")[0] in ("ClusterRole", "ClusterRoleBinding")}
want = lambda ns: {f"ClusterRole//{ns}-broker-dns", f"ClusterRole//{ns}-restricted-dns", f"ClusterRoleBinding//{ns}-broker-dns",
                   f"ClusterRoleBinding//{ns}-restricted-dns", f"ClusterRoleBinding//{ns}-coordinator-auth-delegator"}
check("-n tenant-a: the ClusterRole and ClusterRoleBinding names are tenant-a-{broker-dns,restricted-dns,coordinator-auth-delegator}",
      cluster_names(ta) == want("tenant-a"), str(sorted(cluster_names(ta))))
ref = ta["ClusterRoleBinding//tenant-a-coordinator-auth-delegator"]["roleRef"]["name"]
check("-n tenant-a: the auth-delegator binding still names system:auth-delegator", ref == "system:auth-delegator", ref)
check("-n tenant-a: the DNS bindings name the tenant-a ClusterRoles",
      all(ta[f"ClusterRoleBinding//tenant-a-{x}"]["roleRef"]["name"] == f"tenant-a-{x}" for x in ("broker-dns", "restricted-dns")))
def cip(r):
    return {k: o["spec"]["clusterIP"] for k, o in r.items() if o["kind"] == "Service" and o["spec"].get("clusterIP")}
def dns_sites(r, ns):
    c = r[f"Deployment/{ns}/coordinator"]["spec"]["template"]["spec"]
    env = {e["name"]: e.get("value") for e in c["containers"][0]["env"]}
    return (r[f"Service/{ns}/restricted-dns"]["spec"]["clusterIP"], r[f"Service/{ns}/broker-dns"]["spec"]["clusterIP"],
            c["dnsConfig"]["nameservers"][0], r[f"Deployment/{ns}/broker"]["spec"]["template"]["spec"]["dnsConfig"]["nameservers"][0],
            env["KUBECLAW_RESTRICTED_DNS_IP"])
check("-n tenant-a: the Service ClusterIPs, the nameservers and KUBECLAW_RESTRICTED_DNS_IP equal the values",
      dns_sites(ta, "tenant-a") == ("10.96.1.53", "10.96.1.54", "10.96.1.53", "10.96.1.54", "10.96.1.53"), str(dns_sites(ta, "tenant-a")))
check("-n tenant-b: the same sites carry tenant-b's values",
      dns_sites(tb, "tenant-b") == ("10.96.2.53", "10.96.2.54", "10.96.2.53", "10.96.2.54", "10.96.2.53"), str(dns_sites(tb, "tenant-b")))
check("tenant-a and tenant-b share no cluster-scoped name", not (cluster_names(ta) & cluster_names(tb)))
check("tenant-a and tenant-b share no ClusterIP", not (set(cip(ta).values()) & set(cip(tb).values())), f"{cip(ta)} {cip(tb)}")
check("the default render's cluster-scoped names keep the kubeclaw prefix",
      cluster_names(d) == {k.replace("tenant-a-", "kubeclaw-") for k in want("tenant-a")}, str(sorted(cluster_names(d))))

# a numeric namespace stays a string everywhere it is written (the generator emits `| quote`)
nn = load("numns")
nsl = [o["metadata"]["namespace"] for o in nn.values() if o["kind"] != "ClusterRole" and o["kind"] != "ClusterRoleBinding"]
cenv = {e["name"]: e.get("value") for e in nn["Deployment/123/coordinator"]["spec"]["template"]["spec"]["containers"][0]["env"]}
check("-n 123: every namespaced object and KUBECLAW_NAMESPACE carry the string 123",
      all(n == "123" for n in nsl) and cenv["KUBECLAW_NAMESPACE"] == "123", f"{set(nsl)} {cenv.get('KUBECLAW_NAMESPACE')}")

# coordinator.extraEnv and the additive broker egress policy
ex = load("extras")
cenv = [(e["name"], e.get("value")) for e in ex["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]["containers"][0]["env"]]
check("coordinator.extraEnv lands in the coordinator env as a string value", ("KUBECLAW_AGENT_RUN_API", "true") in cenv, str(cenv))
check("no extraEnv entry leaks into the broker", "KUBECLAW_AGENT_RUN_API" not in json.dumps(ex["Deployment/kubeclaw/broker"]))
check("the default render has no broker-egress-extra", "NetworkPolicy/kubeclaw/broker-egress-extra" not in d)
check("only broker-egress-extra and the model/extraEnv entries are added by those values",
      set(ex) - set(d) == {"NetworkPolicy/kubeclaw/broker-egress-extra"} and all(ex[k] == d[k] for k in d if k != "Deployment/kubeclaw/coordinator"))
def https_rule(r):
    pol = r["NetworkPolicy/kubeclaw/broker-egress-extra"]["spec"]
    return pol, [x for x in pol["egress"] if any("ipBlock" in t and t["ipBlock"]["cidr"] == "0.0.0.0/0" for t in x["to"])]
pol, rules = https_rule(ex)
check("broker-egress-extra selects the broker pods and is Egress-only",
      pol["podSelector"] == {"matchLabels": {"app": "broker"}} and pol["policyTypes"] == ["Egress"], str(pol))
want_except = ["169.254.0.0/16", "100.64.0.0/10", "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "10.244.0.0/16", "10.96.0.0/12"]
check("publicHttpsEgress admits TCP 443 to 0.0.0.0/0 except the private ranges and network.* CIDRs",
      len(rules) == 1 and rules[0]["ports"] == [{"protocol": "TCP", "port": 443}] and rules[0]["to"][0]["ipBlock"]["except"] == want_except, str(rules))
eg = load("egress")
check("extraEgress alone renders the policy with exactly the given rule and no 443 rule",
      eg["NetworkPolicy/kubeclaw/broker-egress-extra"]["spec"]["egress"] == [{"to": [{"ipBlock": {"cidr": "203.0.113.10/32"}}], "ports": [{"protocol": "TCP", "port": 8443}]}],
      str(eg.get("NetworkPolicy/kubeclaw/broker-egress-extra")))
check("the generated broker-egress policy is untouched by those values", ex["NetworkPolicy/kubeclaw/broker-egress"] == d["NetworkPolicy/kubeclaw/broker-egress"])

# coordinator.adminClients
def admin_rule(o):
    rules = [r for r in o["NetworkPolicy/kubeclaw/coordinator-gateway-ingress"]["spec"]["ingress"] if r.get("ports") == [{"port": 9002, "protocol": "TCP"}]]
    return rules[0] if len(rules) == 1 else None
same_ns = {"podSelector": {"matchLabels": {"kubeclaw.io/admin-client": "true"}}}
check("default: the 9002 rule admits one peer, the labelled pods of this namespace", admin_rule(d) == {"from": [same_ns], "ports": [{"port": 9002, "protocol": "TCP"}]}, str(admin_rule(d)))
ap = load("adminpeers")
check("adminClients: the 9002 rule gains the listed peer, both selectors in ONE peer, after the same-namespace one",
      (admin_rule(ap) or {}).get("from") == [same_ns, {"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "ops"}},
                                                      "podSelector": {"matchLabels": {"kubeclaw.io/admin-client": "true"}}}], str(admin_rule(ap)))
check("adminClients: only coordinator-gateway-ingress differs from the default",
      set(ap) == set(d) and {k for k in d if ap[k] != d[k]} == {"NetworkPolicy/kubeclaw/coordinator-gateway-ingress"})

# coordinator.extraVolumes / extraVolumeMounts
xv = load("extravols")
xspec = xv["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]
xc = [c for c in xspec["containers"] if c["name"] == "coordinator"][0]
check("extraVolumeMounts: the coordinator container's mounts end with the operator's mount",
      xc["volumeMounts"][-1] == {"name": "cap-ca", "mountPath": "/etc/kubeclaw/capability-ca", "readOnly": True}, str(xc["volumeMounts"]))
check("extraVolumes: the coordinator pod's volumes end with the operator's volume",
      xspec["volumes"][-1] == {"name": "cap-ca", "secret": {"secretName": "capability-ca", "defaultMode": 288}}, str(xspec["volumes"]))
check("extraVolumes: the CA bundle variable is in the coordinator env",
      {"name": "KUBECLAW_CAPABILITY_CA_BUNDLE", "value": "/etc/kubeclaw/capability-ca/ca.pem"} in xc["env"], str(xc["env"]))
check("extraVolumes: only the coordinator Deployment differs from the default (the broker is unchanged)",
      set(xv) == set(d) and {k for k in d if xv[k] != d[k]} == {"Deployment/kubeclaw/coordinator"})

# coordinator.egressProfiles
ee = load("egressenv")
eec = [c for c in ee["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]["containers"] if c["name"] == "coordinator"][0]
check("without egressProfiles, KUBECLAW_EGRESS_PROFILES_PATH may come from extraEnv (once, no chart ConfigMap)",
      [e for e in eec["env"] if e["name"] == "KUBECLAW_EGRESS_PROFILES_PATH"] == [{"name": "KUBECLAW_EGRESS_PROFILES_PATH", "value": "/mnt/p.json"}]
      and "ConfigMap/kubeclaw/kubeclaw-egress-profiles" not in ee, str(eec["env"]))
ep, epv = load("egressprof"), load("egressvols")
epcm = ep.get("ConfigMap/kubeclaw/kubeclaw-egress-profiles")
check("egressProfiles: the ConfigMap kubeclaw-egress-profiles holds profiles.json, equal to the input as JSON",
      epcm is not None and json.loads(epcm["data"]["profiles.json"]) == json.load(open(profiles_file)), str(epcm))
eps = ep["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]
epc = [c for c in eps["containers"] if c["name"] == "coordinator"][0]
check("egressProfiles: the coordinator env names the file",
      {"name": "KUBECLAW_EGRESS_PROFILES_PATH", "value": "/etc/kubeclaw/egress-profiles/profiles.json"} in epc["env"], str(epc["env"]))
epm = [m for m in epc["volumeMounts"] if m["name"] == "egress-profiles"]
check("egressProfiles: the directory is mounted read-only, never with subPath (so file updates reach the pod)",
      epm == [{"name": "egress-profiles", "mountPath": "/etc/kubeclaw/egress-profiles", "readOnly": True}], str(epm))
check("egressProfiles: the volume references the ConfigMap",
      {"name": "egress-profiles", "configMap": {"name": "kubeclaw-egress-profiles"}} in eps["volumes"], str(eps["volumes"]))
check("egressProfiles: only the ConfigMap is added and only the coordinator Deployment differs from the default",
      set(ep) - set(d) == {"ConfigMap/kubeclaw/kubeclaw-egress-profiles"} and {k for k in d if ep[k] != d[k]} == {"Deployment/kubeclaw/coordinator"})
check("the default render has no egress profiles ConfigMap, mount or variable",
      "ConfigMap/kubeclaw/kubeclaw-egress-profiles" not in d and "egress-profiles" not in json.dumps(d["Deployment/kubeclaw/coordinator"]))
evc = [c for c in epv["Deployment/kubeclaw/coordinator"]["spec"]["template"]["spec"]["containers"] if c["name"] == "coordinator"][0]
check("egressProfiles with extraVolumeMounts: both mounts, the egress profiles one first",
      [m["name"] for m in evc["volumeMounts"]][-2:] == ["egress-profiles", "cap-ca"], str(evc["volumeMounts"]))

# the README's minimal values
mi = load("minimal")
cm = mi["ConfigMap/kubeclaw/broker-catalog"]["data"]["catalog.json"]
ent = [e["id"] for e in json.loads(cm)["entries"]]
check("the minimal values file renders the catalog with the anthropic entry, the model, no OIDC and the hook",
      ent == ["kubeclaw-gateway", "anthropic"] and any(k.startswith("Job/") for k in mi)
      and "KUBECLAW_OIDC_ISSUER" not in json.dumps(mi) and "<your model name>" in json.dumps(mi["Deployment/kubeclaw/coordinator"]), str(ent))
_, mrules = https_rule(mi)
check("the minimal values file admits broker egress on TCP 443 with the private ranges excepted",
      len(mrules) == 1 and mrules[0]["ports"] == [{"protocol": "TCP", "port": 443}] and mrules[0]["to"][0]["ipBlock"]["except"] == want_except, str(mrules))
sys.exit(1 if fails else 0)
PY
  check "helm render comparisons (see lines above)" $?
fi

echo
if [ "$FAILS" = 0 ]; then echo "ALL PASSED"; else echo "$FAILS FAILED"; exit 1; fi
