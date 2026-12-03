# Multi-tenancy as one install per tenant, several per cluster (scenario 8)

Status: approved (auto-develop, phase-3 scenario 8; decision log r1 and approval amendments Q1-Q7 merged below; where an amendment and a
first-round decision conflict the amendment wins). Branch `feat/multi-tenancy` off the integration branch `programme/arch-review`. Follows
`docs/specs/2026-12-02-v2-release-chart.md` (R3b-2) and `docs/specs/2026-12-02-v2-multi-llm.md` (scenarios 7a and 7b). This is the last
phase-3 scenario. Plan: `docs/plans/2026-12-03-v2-multi-install.md`.

## Request and goal

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios", then "Continue", "Keep going". Phase-3 scenario: "multi-tenancy". Constraints: no outward action (no push, tag or publish);
merge only into the local `programme/arch-review`; follow existing patterns; YAGNI; an existing install in the namespace `kubeclaw` must render
unchanged except for the two NetworkPolicy edits of section 3, with a documented, minimal upgrade note.

**The scenario-gaps row (absent, `docs/scenario-gaps.md:75`).** "One organization per install: one Postgres, one namespace, one set of roles.
Users, roles and grants isolate principals, not tenants."

## User decision

Asked on 2026-12-03, the user chose the option **"Install per tenant (Recommended)"**: "Make 'one install per tenant' real and supported:
namespace-suffixed cluster-scoped names (the original I3 intent), DNS IPs as values in kustomize and the chart, per-install secret namespaces,
documented + tested multi-install procedure (e2e of two installs in one cluster). Strongest isolation (separate broker, keyring, DB, secrets per
tenant). One cycle." Not chosen: scoped delegated admin inside an install; shared-install tenancy (a tenant column). The scenario therefore ends
as `present` with limits named (section 10), not as tenancy inside an install.

## Facts verified in the tree on this branch

All of these were checked on this branch with `kubectl` v1.37.2 (Kustomize v5.8.1) in a scratch copy of `deploy/` (the experiments are in the
session scratch directory, never in the tree). Line numbers are of this commit and move; the plan says to re-grep them.

- **Cluster-scoped objects.** The production render has exactly five: ClusterRole `kubeclaw-broker-dns` (`deploy/base/broker-dns.yaml:43-56`) and
  `kubeclaw-restricted-dns` (`restricted-dns.yaml:27-40`), and ClusterRoleBinding `kubeclaw-broker-dns` (`broker-dns.yaml:58-68`),
  `kubeclaw-restricted-dns` (`restricted-dns.yaml:42-52`) and `kubeclaw-coordinator-auth-delegator` (`coordinator-rbac.yaml:89-99`, roleRef
  `system:auth-delegator`). Seven `name:` lines in the render carry those names (two ClusterRole names, three ClusterRoleBinding names and the two DNS bindings'
  roleRef names); `^\s*name: kubeclaw-(broker-dns|restricted-dns|coordinator-auth-delegator)$` matches exactly 7 times. The fixed names are why a second install collides: spec `2026-09-27-v2-install.md` I3 (line 40) promised "a namespace-specific
  nameSuffix ... so two installs never collide" and it was never built; chart risk 451 records "one release per cluster".
- **Pinned ClusterIPs** (INSTALL step 3, `docs/INSTALL.md:285-360`, "thirteen places"): `restricted-dns` Service `10.96.0.53`
  (`restricted-dns.yaml:98`), `broker-dns` `10.96.0.54` (`broker-dns.yaml:127`), the same two in the pods' `dnsConfig.nameservers`
  (`broker.yaml:54`, `coordinator.yaml:71`), `KUBECLAW_RESTRICTED_DNS_IP` (`coordinator.yaml:132-133`) and the optional
  `components/quickstart-channel/channel-http.yaml:28`. A ClusterIP is unique per cluster, so a second install collides. The CIDR literals
  (`10.96.0.1/32` API server in three policies, `10.96.0.0/12` and `10.244.0.0/16` in `broker.yaml:105`) are shared and harmless.
  `crates/coordinator/tests/docs_install_b2.rs:94-152` pins every `10.96.`/`10.244.` line under `deploy/base` and `deploy/components` to a step 3
  row, and `**thirteen places**` (`:149`). It does NOT scan `deploy/overlays` (see E5).
- **Per install already:** Postgres (bundled Deployment or an external database), broker, catalog, keyring Secret, coordinator, Jobs and PVCs in
  `KUBECLAW_NAMESPACE`, all NetworkPolicies (namespaced). No CustomResourceDefinitions, no webhooks. Admin sessions are held in the coordinator's
  memory (`docs/INSTALL.md:1432`), so a session token of one install is unknown to another.
- **Secret namespaces.** `deploy/secret-namespaces` (standalone, no root `namespace:`) creates `kubeclaw-secrets` and `kubeclaw-secrets-external`
  and the Roles `kubeclaw-broker-secrets` and `kubeclaw-broker-secrets-external`. The broker hard-codes the two names:
  `crates/broker/src/secrets/kubernetes.rs:41` and `:43` (used at `:77`, `:81`; startup log `crates/broker/src/bin/kubeclaw-broker.rs:123-124`).
  The module comment promises "no ref, token or environment variable can name another one" (`:10-14`, the secret-backends spec P5); an
  OPERATOR-set environment variable read once at startup does not break that, which section 2 states.
- **Single-namespace component** (`deploy/components/single-namespace/kustomization.yaml`) deletes the two ClusterRoles and all three
  ClusterRoleBindings (`:126-140`; the patch targets match by the objects' original names, so they still match after the rename of section 1) and
  is not compatible with the secret-backend component. It does not remove the pinned IPs. Its Corefile replacement reads the Namespace name, so it
  must be included from a kustomization ABOVE the one that sets `namespace:` (its own header says so, `:30-32`).
- **Least-privilege flow:** `deploy/reference/deployer-rbac.yaml` (ClusterRole `kubeclaw-deployer` with `resourceNames` at `:52`, `:56`, `:60`;
  Role and RoleBinding in `kubeclaw` at `:80`, `:129`) and `deploy/reference/admin-bootstrap.sh` (`:24-27` applies the fixed
  `deploy/secret-namespaces`; `:28` takes an overlay directory).
- **NetworkPolicy isolation today.** Every base policy selects a pod and names same-namespace peers (`podSelector` without a `namespaceSelector`),
  EXCEPT two gaps: `broker-ingress` rule 1 (`deploy/base/networkpolicy.yaml:178-195`: port 8443 with no `from`, "any source" on purpose) and
  `restricted-dns` (selected by no ingress policy at all: `restricted-dns-egress` and its Cilium twin select it for Egress only,
  `restricted-dns.yaml:108-160`). Verified by rendering production and walking every ingress rule: `broker-ingress` rule 0 is the only rule
  without `from`. `broker-dns-ingress` (`broker-dns.yaml:147-166`) and `postgres-ingress` (`networkpolicy.yaml:123`) are already same-namespace.
- **The catalog JSON names the namespace and no transformer can reach it.** `deploy/base/broker.yaml:13` (the `kubeclaw-gateway` entry) holds
  `coordinator.kubeclaw.svc.cluster.local` and `http://broker.kubeclaw.svc.cluster.local:8443/kubeclaw-gateway`. `docs/INSTALL.md:485-488` already
  says an install in another namespace must edit both (section 8). A tenant render with only the replacements of section 1 still contains them
  twice; a tenant overlay therefore carries a catalog patch (E2).
- **Components that hard-code `kubeclaw`:** `quickstart-demo`, `quickstart-real` (their catalog hosts) and `quickstart-channel/channel-http.yaml:51,53`
  (coordinator URLs). The quick start overlay is documented as fixed to `kubeclaw` (`deploy/overlays/quickstart/kustomization.yaml:7-8`); it is
  not a multi-install surface.
- **Chart.** `charts/kubeclaw` is generated from `kubectl kustomize deploy/overlays/production` by `scripts/chart/generate.py` (`TABLE` from
  `:108`, residue regex `:45`); the chart already has `network.restrictedDnsIP` and `network.brokerDnsIP`. It has no Kubernetes secret
  backend. `scripts/tests/chart_test.sh:107` and `:218` pin 39 objects; `:315-326` pin the `-n other` leaf diff (47 leaves).
- **e2e** is hard-wired to the namespace `kubeclaw-e2e` and a fixed set of ClusterIPs on one minikube profile per shard; the chart e2e
  (`e2e/tests/chart_install.rs`, `scripts/chart/e2e-install.sh`) creates its own profile `kubeclaw-chart` and is manual.

### What was rendered (the experiments behind the design)

- **Q1+Q2 in the SAME kustomization as `namespace:`** (a copy of `deploy/overlays/production` with three replacement blocks added and a
  local-config ConfigMap): the render with `namespace: kubeclaw` and the default IPs is **byte-identical** to the current production render
  (`diff` empty, `grep -c kubeclaw-install-network` 0, so the local-config object is dropped). With `namespace: tenant-a` and `10.96.1.53/.54`
  the diff against the default has exactly: 38 `namespace: tenant-a` lines, three `tenant-a-restricted-dns` and three `tenant-a-broker-dns` names,
  the one `tenant-a-coordinator-auth-delegator` name (its roleRef still `system:auth-delegator`), `KUBECLAW_NAMESPACE`, eight in-namespace URLs
  (the existing replacement), and the four IP sites for each address (Service clusterIP, pod nameserver, and for restricted-dns the
  `KUBECLAW_RESTRICTED_DNS_IP`).
- **The thin-overlay hazard.** The reviewer's fixtures put the replacements in a thin overlay above production; that renders the cluster-scoped
  names correctly, but the production overlay's own Namespace-sourced replacement (coordinator env, in-namespace URLs) has already run below
  with `kubeclaw`. Hence Q1: a tenant overlay is a copy, never a thin layer.
- **A replacement whose target does not exist is an error.** `unable to find field "...env.[name=KUBECLAW_SECRETS_NAMESPACE].value" in
  replacement target` when the secret-backend component is not included. So the secret-namespace replacement cannot live in the production
  overlay; it lives in the component (E1). A component's own replacement sees the Namespace name as it was BEFORE the including kustomization's
  `namespace:` runs (`kubeclaw`), so it works only when the component is included from a layer above the namespace-setting kustomization, which is
  also how `single-namespace` works. Verified: `overlays/tenant-a-sb` (resources `../tenant-a`, component `secret-backend-kubernetes`) renders
  `tenant-a-secrets` and `tenant-a-secrets-external`; the same layer over production renders the defaults; `e2e/manifests` (component inside the
  namespace-setting kustomization) renders the defaults, with only the two new env entries as a diff.
- **`deploy/secret-namespaces` with a local-config source** (`kubeclaw-install-namespace`, `data.namespace`): default render byte-identical;
  with `tenant-a` the Namespaces become `tenant-a-secrets` and `tenant-a-secrets-external`, the Roles and RoleBindings `tenant-a-broker-secrets[-external]`,
  the RoleBinding subject namespace `tenant-a`. The thin overlay `e2e/secret-namespaces` (a JSON patch of `/subjects/0/namespace`) still works.
- **Single-namespace above a tenant copy:** `overlays/tenant-a-sn` (resources the tenant copy, component `single-namespace`) renders no
  ClusterRole or ClusterRoleBinding and Corefile zones `tenant-a.svc.cluster.local:53`.
- **quickstart-channel fan-out:** a replacement inside the component sourced from the ConfigMap that production brings in (still visible one layer
  up) sets the channel pod's nameserver to the tenant's `restricted_dns_ip`; the ConfigMap stays out of the output.
- **Deployer reference as a kustomization:** a `kustomization.yaml` in `deploy/reference/deployer/` cannot name `../deployer-rbac.yaml` (kustomize's
  load restrictor: "file is not in or below"), and a symlink to it is refused the same way (E3). With the file moved into that directory and the
  local-config source, the render for `tenant-a` has ClusterRole and ClusterRoleBinding `tenant-a-deployer`, `resourceNames` `tenant-a`,
  `tenant-a-restricted-dns`, `tenant-a-broker-dns`, `tenant-a-coordinator-auth-delegator`, and the Role and RoleBinding namespace `tenant-a`.

## Decision table (effective set; the log's N1-N7 and the amendments Q1-Q7 collapse into M ids)

| # | Question | Chosen | Why |
|---|---|---|---|
| M1 (Q1) | Cluster-scoped names | The production overlay (`deploy/overlays/production/kustomization.yaml`, the same file that sets `namespace:`) gets one Namespace-sourced replacement: `metadata.name` of the two ClusterRoles and three ClusterRoleBindings and `roleRef.name` of the two DNS bindings (reject `kubeclaw-coordinator-auth-delegator`: its roleRef is `system:auth-delegator`), `options: {delimiter: "-", index: 0}`, so `kubeclaw-broker-dns` becomes `<namespace>-broker-dns`. The default namespace renders byte-identically. A tenant overlay is a COPY of `deploy/overlays/production` (change `namespace:` and the two IPs). Chart: generator row 15 emits `{{ .Release.Namespace }}-<suffix>`. | Implements the I3 intent (a namespace-specific cluster-scoped name) with zero change for the default namespace. First-segment replacement, not `nameSuffix`: a suffix would also rename every namespaced object and the Services whose names the catalog, the DNS names and the docs depend on (E4). |
| M2 (Q2) | Pinned DNS ClusterIPs | A ConfigMap `kubeclaw-install-network` (annotation `config.kubernetes.io/local-config: "true"`, so it is not rendered; keys `restricted_dns_ip`, `broker_dns_ip`) in `deploy/overlays/production/install-network.yaml`, fanned out by two replacement blocks to the `restricted-dns` and `broker-dns` Service `spec.clusterIP`, the broker and coordinator `dnsConfig.nameservers.0` and the coordinator `KUBECLAW_RESTRICTED_DNS_IP`. The `quickstart-channel` component carries its own replacement for its pod's nameserver. The base files keep their literals (and their step 3 line pins). `deploy/reference/netpol-probe.yaml` is documented as a hand edit. No NetworkPolicy carries a DNS IP. | One edit per install instead of six; the base stays installable and the existing thin-overlay patch recipe keeps working (a patch above runs after the replacement). |
| M3 (Q3) | Secret namespaces | Broker: env `KUBECLAW_SECRETS_NAMESPACE` (default `kubeclaw-secrets`) and `KUBECLAW_SECRETS_EXTERNAL_NAMESPACE` (default `kubeclaw-secrets-external`), read once at startup, validated (DNS-1123 label, distinct), replacing the constants. The `secret-backend-kubernetes` component adds both env entries (defaults) and carries the first-segment Namespace replacement for them, so including it from a layer above a tenant copy yields `<ns>-secrets[-external]`. `deploy/secret-namespaces` gets a local-config source `kubeclaw-install-namespace` (default `kubeclaw`) that renames its Namespaces, Roles, RoleBindings, roleRefs and the subject namespace. Kustomize only (the chart has no Kubernetes secret backend; stated). | Two installs must not share a secret namespace, and the P5 property (no secret reference chooses a namespace) is kept: only the operator's deployment env does. |
| M4 (Q4) | Least-privilege flow | `deploy/reference/deployer-rbac.yaml` moves to `deploy/reference/deployer/deployer-rbac.yaml` beside a `kustomization.yaml` and a local-config `install-namespace.yaml` (default `kubeclaw`); the same first-segment rule renames ClusterRole and ClusterRoleBinding to `<ns>-deployer`, rewrites the three `resourceNames` lists and the Role and RoleBinding namespace. `admin-bootstrap.sh --secret-namespaces [DIR]` takes the (copied) secret-namespaces directory; the overlay argument already exists. | One delegated deployer per tenant; the file must live inside the kustomization root (E3). |
| M5 (Q5) | Isolation between installs | `broker-ingress` rule 1 gets `from`: same-namespace pods plus pods labelled `kubeclaw.io/role: capability` in namespaces labelled `kubeclaw.io/capability-namespace: "true"` (one peer carrying both selectors, mirroring `coordinator-egress`). New `restricted-dns-ingress` (same-namespace pods, 53/udp and 53/tcp). A render test pins that no base policy has an ingress rule without `from` and no `namespaceSelector: {}`. | The isolation claim must be true, not assumed: today a pod of tenant A can open a connection to tenant B's broker 8443 and resolver. |
| M6 (Q6) | What the docs claim | INSTALL gets "Several installs in one cluster (one install per tenant)": only the five cluster-scoped objects (plus the secret namespaces if used) are shared names; CLI and OIDC are per install; single-namespace mode works per install; what is separate and what is shared; sizing; the procedure for kustomize and for Helm; the upgrade note; I3 erratum; chart README `network.*` row. | An honest definition of the delivered scenario. |
| M7 (Q7) | Tests | Section 9: unit (broker env parsing, generator rows), render (no cluster), chart (`helm template -n tenant-a`), and one manual e2e `e2e/tests/multi_install.rs` on its own minikube profile `kubeclaw-tenants`. The full e2e gate runs once at the end because shared base manifests change. | Three levels; the real claim is exercised on a real cluster. |
| M8 | Scope of "supported" | Supported: the kustomize path (copy production) and the chart, in any namespace, several per cluster, with the default install untouched. Not supported: the quick start overlay and its demo/real components (fixed to `kubeclaw`), the secret backend through the chart, any form of sharing a broker, keyring, database or admin between installs. | YAGNI; stated in INSTALL and the chart README. |

## 1. The production overlay (M1, M2)

`deploy/overlays/production/kustomization.yaml` (58 lines; `replacements:` starts at `:25`) keeps its two replacement blocks. Three are added
(appended; their exact form is the verified one):

```yaml
  - source: {kind: Namespace, fieldPath: metadata.name}
    targets:
      - select: {kind: ClusterRole}
        fieldPaths: [metadata.name]
        options: {delimiter: "-", index: 0}
      - select: {kind: ClusterRoleBinding}
        fieldPaths: [metadata.name]
        options: {delimiter: "-", index: 0}
      - select: {kind: ClusterRoleBinding}
        reject: [{name: kubeclaw-coordinator-auth-delegator}]
        fieldPaths: [roleRef.name]
        options: {delimiter: "-", index: 0}
  - source: {kind: ConfigMap, name: kubeclaw-install-network, fieldPath: data.restricted_dns_ip}
    targets:
      - select: {kind: Service, name: restricted-dns}
        fieldPaths: [spec.clusterIP]
      - select: {kind: Deployment, name: coordinator}
        fieldPaths:
          - spec.template.spec.dnsConfig.nameservers.0
          - spec.template.spec.containers.[name=coordinator].env.[name=KUBECLAW_RESTRICTED_DNS_IP].value
  - source: {kind: ConfigMap, name: kubeclaw-install-network, fieldPath: data.broker_dns_ip}
    targets:
      - select: {kind: Service, name: broker-dns}
        fieldPaths: [spec.clusterIP]
      - select: {kind: Deployment, name: broker}
        fieldPaths: [spec.template.spec.dnsConfig.nameservers.0]
```

`resources:` gains `install-network.yaml` (the local-config ConfigMap holding `restricted_dns_ip: 10.96.0.53` and `broker_dns_ip: 10.96.0.54`). The
rename only changes the first dash-segment of the base names, which are all `kubeclaw-...`; with the namespace `kubeclaw` the value is unchanged,
which is why the default render is byte-identical.

**The tenant procedure (kustomize).** `cp -r deploy/overlays/production deploy/overlays/tenant-a`, change `namespace:` and the `resources:` base
paths (`../../base` stays valid when the copy sits beside production), edit the two IPs in `install-network.yaml`, patch the catalog's
`kubeclaw-gateway` entry and the other namespace-bearing JSON (INSTALL step 8), then follow steps 5-13 with `-n tenant-a`. Optional components
(`single-namespace`, `secret-backend-kubernetes`, `metrics`, ...) are included from a thin layer above the copy, never inside it, when they read the
Namespace name. A tenant overlay that includes the components `metrics`, `warm-sandboxes`, `managed-volumes`, `service-policy`,
`dynamic-egress`, `tunnel-egress` or `postgres-backup` needs nothing else: none of them names a cluster-scoped object or a ClusterIP.

**Prefix collision hazard.** The renamed names are `<namespace>-broker-dns`, `<namespace>-restricted-dns`, `<namespace>-coordinator-auth-delegator`
(and `<namespace>-deployer`), and the secret namespaces `<namespace>-secrets` and `<namespace>-secrets-external`. Two distinct namespaces never
produce the same cluster-scoped name (each name is `<namespace>` plus one fixed suffix, and the four suffixes differ). The hazard is a namespace
whose name IS another install's derived name: an install in a namespace named `acme-secrets` collides with the secret namespace of an install in
`acme` (and a prefix such as `x` against `x-broker` reads as one family in listings, which is a naming-review hazard, not a name clash). The docs
state the rule: never name an install `<other>-secrets` or `<other>-secrets-external`, and keep installs' names free of each other's prefixes; the
render test enumerates the derived names of its two fixtures and asserts they are disjoint.

## 2. The broker (M3)

`crates/broker/src/secrets/kubernetes.rs`: the constants `MANAGED_NAMESPACE` and `EXTERNAL_NAMESPACE` (`:41`, `:43`) stay as the DEFAULTS (their
names are used by the fake-apiserver tests at `:597`, `:625`, `:786` and others). New `pub struct SecretNamespaces { managed, external }` with
`Default`, `from_lookup(&dyn Fn(&str) -> Option<String>)` and `from_env()` (the shape of `VaultConfig::from_lookup`,
`crates/broker/src/secrets/vault.rs:104`). Rules: a variable that is unset gives the default; a variable that is set must be a DNS-1123 label
(1-63 characters of `[a-z0-9-]`, starting and ending alphanumeric; an empty or whitespace value is an error, never the default, like
`SecretBackendKind::parse`, `secrets/mod.rs:281`); the two must differ. `KubernetesSecretStore` gains a `namespaces` field, `new(client)` keeps the
defaults, `with_namespaces(client, ns)` is new, and `connect()` reads the environment (`managed_api` `:77`, `external_api` `:81`). The startup line
(`kubeclaw-broker.rs:121-125`) prints the configured values through accessors, so the function does not grow. Environment: both variables are broker
variables only; the coordinator never names the namespaces (verified: no reference under `crates/coordinator`), and its refusal of external
references depends on `KUBECLAW_SECRET_BACKEND` only. The module comment (`:10-14`) is reworded: the namespaces are fixed per broker process
and operator-set; no reference, token or request value can name one (P5 holds). `docs_env_reference` requires both variables to appear as rows of
INSTALL's environment tables (broker table `docs/INSTALL.md:3317-3330` and the secret backends table `:5137-5145`).

## 3. NetworkPolicies (M5)

`deploy/base/networkpolicy.yaml:178-195`, `broker-ingress` rule 1 becomes

```yaml
    - from:
        - podSelector: {}
        - namespaceSelector:
            matchLabels:
              kubeclaw.io/capability-namespace: "true"
          podSelector:
            matchLabels:
              kubeclaw.io/role: capability
      ports:
        - protocol: TCP
          port: 8443
```

and its comment (`:172-177`, "rule 1 deliberately RESTATES today's behaviour (any source)") is rewritten. Rule 2 (8444 from `app: coordinator`)
is unchanged. A new policy `restricted-dns-ingress` is appended at the END of `deploy/base/restricted-dns.yaml` (so the step 3 line pin
`restricted-dns.yaml:135` does not move): selects `app: restricted-dns`, `policyTypes: [Ingress]`, one rule `from: [{podSelector: {}}]` on
`53/UDP` and `53/TCP`.

**Every cross-namespace caller of the broker, found by grep** (`kubeclaw.io/capability-namespace`, `namespaceSelector`, `8443` across
`e2e/manifests`, `e2e/tests`, `deploy/components`, `deploy/reference` and INSTALL):

| Caller | Where | How it stays allowed |
|---|---|---|
| A capability pod in another namespace calling the gateway route, `/keys` and the exchange (`broker.<ns>.svc.cluster.local:8443`) | INSTALL `:4816-4905`; reference `deploy/reference/capability-namespace-networkpolicy.yaml:29-37` (its egress half) | The namespace carries the opt-in label `kubeclaw.io/capability-namespace=true` and the pod `kubeclaw.io/role: capability`: the second peer of rule 1. |
| e2e capability namespaces `kubeclaw-e2e-ext` (`capability_credentials.rs:59-64`, `capability_user_credentials.rs:108-113`, `workload_identity.rs:82-87`), `kubeclaw-e2e-health` (`capability_health.rs:84-85`), `kubeclaw-e2e-proxy` (`capability_auth_proxy.rs:64-69`) | `e2e/manifests/capability-external.yaml:30`, `capability-auth-proxy.yaml:23`, `upstream-mcp.yaml:23` (all `kubeclaw.io/role: capability`) | Each test creates the namespace and labels it `kubeclaw.io/capability-namespace=true` before applying the pod, so the e2e overlay keeps working unchanged. `workload_identity.rs:633-690` removes and restores the label; with the label removed the capability is also cut from the broker, which that test does not assert on and which the restore repairs. |
| Same-namespace pods (coordinator, tool Jobs, channels, Dex, probes, `capability-echo`, `capability-summarise`) | `e2e/manifests/*.yaml`, `deploy/components/quickstart-*` | The first peer, `podSelector: {}`. |
| kubelet probes (`/healthz` on 8443) | `docs/INSTALL.md:2106-2109` | Host-originated traffic is not subject to the policy (the same reasoning the coordinator's ingress comment gives). |
| `kubectl port-forward` (the e2e harness and operators) | `e2e/tests/support/mod.rs:1546-1551` | Not gated by NetworkPolicy. |
| Metrics scraper on 9005 | `deploy/components/metrics/networkpolicy.yaml:28-47` | A separate additive policy with its own opt-in label, on another port; untouched. |
| Not callers: `deploy/reference/broker-egress-to-capability-namespace.yaml` (broker egress to an upstream), `interactive-channel-ingress.yaml` (ingress to a channel pod), `e2e/manifests/egress-profiles.yaml:57` (egress to kube-dns) | | Unaffected. |

`restricted-dns` callers: the coordinator, tool Jobs, channel adapters and probes of the SAME namespace (every e2e user of `10.96.0.53` builds its
pod in `NAMESPACE`; the capability namespaces use their own resolver, INSTALL `:4897-4899`). An out-of-tree adapter in another namespace that
points `dnsConfig.nameservers` at `restricted-dns` is the one behaviour change (section 6).

## 4. The least-privilege reference (M4)

`git mv deploy/reference/deployer-rbac.yaml deploy/reference/deployer/deployer-rbac.yaml`; new `deploy/reference/deployer/kustomization.yaml` and
`install-namespace.yaml` (local-config ConfigMap `kubeclaw-install-namespace`, `data.namespace: kubeclaw`). Replacements (verified): the
`namespaces` rule `rules.0.resourceNames.0` (whole value, FIRST: the later blocks select the ClusterRole by its original name, which the first
`metadata.name` rewrite changes, E10); then `metadata.name` and `rules.1.resourceNames.0-1`, `rules.2.resourceNames.0-2` with the first-segment
rule; the ClusterRoleBinding `metadata.name` and `roleRef.name`; the Role and RoleBinding `metadata.namespace`. The default render equals the
current file's content. Paths that name the file move (INSTALL five places, `docs_managed_volumes.rs`, `docs_warm_sandboxes.rs`, the header of the
file itself and of `admin-bootstrap.sh`). `admin-bootstrap.sh` takes an optional directory after `--secret-namespaces`
(`exec kubectl apply -k "${2:-$root/deploy/secret-namespaces}"`); the overlay argument (`:28`) already accepts a tenant copy.

## 5. The chart (M1, M2)

The generator needs one new row and the object count moves:

| # | Pattern (anchored) | Becomes | Count |
|---|---|---|---|
| 15 | `^([ \t]*name: )kubeclaw-(broker-dns\|restricted-dns\|coordinator-auth-delegator)$` | `\1{{ .Release.Namespace }}-\2` | 7 |

Row 15 runs with rows 2-4 (position after row 4 in `TABLE`, `generate.py:108`; the table-order pin in `chart_test.sh` lists the names). The
residue regex (`:45`) gains the same pattern so a new cluster-scoped name under `deploy/` fails loudly. The render gains one object
(`restricted-dns-ingress`): 40 objects, 39 generated in the chart (`chart_test.sh:107`, `:218`: 39 becomes 40 and the comments say 41/40 render
objects; the implementer recounts). A second release needs `--set network.restrictedDnsIP=... --set network.brokerDnsIP=...` and its own catalog
and OIDC values; `helm install tenant-a charts/kubeclaw -n tenant-a --create-namespace ...`. The chart README gets the `network.*` row reworded and
the bullet "One release per namespace; several per cluster with distinct DNS IPs". INSTALL "Install with Helm" `:151` and the README `:19` change
from "**One release per cluster.**" to "**One release per namespace.**" (the three docs pins are updated, section 9).

## 6. Behaviour changes

1. **`broker-ingress` rule 1 no longer admits any source.** A pod in another namespace that reached the broker on 8443 now needs the capability
   namespace label and `kubeclaw.io/role: capability`. Same-namespace pods are unaffected.
2. **`restricted-dns` is no longer reachable from other namespaces** (new `restricted-dns-ingress`). A pod in another namespace with `dnsPolicy: None`
   and `restricted-dns` as nameserver stops resolving; give it its own resolver or move it into the install's namespace.
3. **The production render of the default namespace changes in exactly these two policies** (the object count rises by one); cluster-scoped names,
   Services, addresses and env are byte-identical (a render test compares the default copy to the production render).
4. **The secret-backend component adds two env entries to the broker** with the default values; no effect on behaviour. An overlay that includes the
   component inside its namespace-setting kustomization keeps the defaults; one that includes it from a layer above a non-default namespace gets
   `<namespace>-secrets` and `<namespace>-secrets-external`.
5. **Non-default namespaces: the three cluster-scoped objects are renamed** (upgrade note below). The deployer reference moves and takes the namespace.

## 7. Upgrade notes

- Existing installs in `kubeclaw`: `kubectl apply -k` changes two NetworkPolicies and adds one (nothing is renamed). Check for out-of-namespace
  broker or resolver callers first (section 3's table); the broker and restricted-dns need no restart.
- Existing installs in another namespace built from a thin overlay: that setup never worked for the in-namespace URLs (the production replacement ran
  at `kubeclaw`), so it is a copy that already patches them; after the upgrade the five cluster-scoped objects get new names
  `<namespace>-...`. `kubectl apply -k` creates the new ones; delete the old `kubeclaw-broker-dns`, `kubeclaw-restricted-dns` (ClusterRole and
  ClusterRoleBinding) and `kubeclaw-coordinator-auth-delegator` once the new objects exist, or an upgrade leaves them behind. Do the delete only if no
  other install in the cluster uses the default namespace (they share these names today).
- `deploy/reference/deployer-rbac.yaml` moved to `deploy/reference/deployer/deployer-rbac.yaml` (apply with `kubectl apply -k`).
- The chart: `helm upgrade` in the default or any namespace renames nothing for the default namespace; in another namespace the ClusterRole objects are
  recreated under the new names (helm deletes the old ones, which are in its manifest).

## 8. Docs

- `docs/INSTALL.md`: new `## Several installs in one cluster (one install per tenant)` (before `## Upgrade notes: verifier ordering ...`, `:2189`)
  and a Contents entry in the "Running it" line (`:39`, slug `several-installs-in-one-cluster-one-install-per-tenant`); step 3 (`:285-360`): the
  two IPs are set in `install-network.yaml` of your overlay copy, the table gains two rows for that file (`restricted_dns_ip`, `broker_dns_ip`) and the
  prose count; step 4 (`:362-379`) points at the section; the Single-namespace section (`:2123`) says it works per install; `:2163` and `:5169`
  (secret namespaces are no longer fixed, with the env variables and the tenant procedure); the env tables (broker `:3317`, secret backends `:5137`);
  `:4905-4906` (the broker HAS an ingress policy; risk 214 reworded); the "Install with Helm" bullet `:151`; the Upgrading section (`:2683`) gets
  the upgrade note; the least-privilege paragraph `:375-379` and `:2169` (new path).
- `charts/kubeclaw/README.md` (`:19`, `:85-88`), `docs/scenario-gaps.md:75` (row to `present`, limits named), `docs/PROJECT-STATE.md` (status row,
  "Current numbers" bullet, risks 462-468 and the reworded 451, risk 214 note, section 5 "Current" `:2733`), `docs/specs/2026-09-27-v2-install.md`
  I3 erratum (after `:40`), `CHANGELOG.md` (operator changes; the BEHAVIOUR CHANGE lines), `docs/DOC-TESTS.md` (the manual `multi_install` test and
  the extended `chart_test.sh`).

## 9. Tests (three levels)

**Unit.** Broker `SecretNamespaces` (`from_lookup`): defaults; both overridden; one overridden; empty and whitespace rejected; invalid characters,
upper case, leading dash and 64 characters rejected; equal values rejected; a store built with custom namespaces issues its apiserver calls under
`/namespaces/<managed>/secrets` and reads external refs from `/namespaces/<external>/secrets` (the fake apiserver of the module records
`(method, path)`). Generator: a fixture for row 15 (all seven names, a near miss `kubeclaw-broker-dns-x` and `x-kubeclaw-broker-dns` stay, a
non-ClusterRole `name: kubeclaw-restricted-dns` is still counted because the rule is name-only), the table-order pin, a residue failure.
**Integration (no cluster).** `e2e/tests/install_render.rs` (fixtures built by copying `deploy/overlays/production` into `e2e/target/`): default
copy byte-identical to the production render; two-install fixture `tenant-a` and `tenant-b` with distinct IPs: no shared cluster-scoped name, no
shared ClusterIP, no cross-namespace policy peer except the opt-in label, every fan-out site equals the ConfigMap value, no `.kubeclaw.svc.` left
once the catalog is patched; single-namespace above a copy with a non-default namespace: no ClusterRole or ClusterRoleBinding; secret-namespaces
and the secret-backend component per namespace (and the default render identical); the deployer per namespace; the policies (no ingress rule
without `from`, no `namespaceSelector: {}`, `broker-ingress` and `restricted-dns-ingress` exact); `secret_manifests_internal.rs` rule-1 test
updated; `docs_install_b2` step 3 pins extended. `chart_test.sh`: `helm template -n tenant-a` names and IPs (cluster-scoped names carry the
namespace; two renders for two namespaces share no cluster-scoped name), the `-n other` leaf set, 40 objects, drift. Docs: the new
`docs_multi_install.rs` and the moved pins.
**e2e (manual).** `e2e/tests/multi_install.rs` (`#[ignore]` and `KUBECLAW_E2E_MULTI_INSTALL=1`), on its own minikube profile `kubeclaw-tenants` (8 GiB,
4 CPUs; stop two e2e shard profiles first when the host has less than 12 GiB available): two chart installs `tenant-a` and `tenant-b` with distinct
DNS IPs; both Ready; admin seeded in both by the hook; a login works in each; a tenant-a admin token is refused (401) by tenant-b's admin API; a
probe pod in tenant-a (no labels, so none of tenant-a's egress policies select it) cannot connect to tenant-b's broker 8443, postgres 5432 or
restricted-dns 53, while the same probe inside tenant-b reaches the broker and restricted-dns (positive control) and not postgres. Kustomize-only
features (secret namespaces, the deployer, single-namespace per install) are render-tested, not e2e'd. The full e2e gate also runs once because
`deploy/base` changes (`affected.map`: `deploy/base/* @full`).

## 10. Residual risks (new accepted risks 462-468; 451 reworded)

- **451 (reworded).** The chart is the base install of ONE RELEASE PER NAMESPACE; several per cluster need distinct `network.restrictedDnsIP` and
  `network.brokerDnsIP`; `helm upgrade` reverts in-place edits (unchanged). The bold lead `**The chart is the base install of one release per cluster,
  and `helm upgrade` reverts in-place edits.**` is pinned (`docs_ecosystem.rs:300`); the lead is kept or re-pinned in the same commit.
- **462. The capability-namespace label is not per install.** A namespace labelled `kubeclaw.io/capability-namespace=true` is reachable by every
  install's coordinator egress and may call every install's broker ingress; authentication still applies (capability identity tokens), but the
  network boundary is shared. Use one labelled namespace per install.
- **463. Shared nodes, CNI, kube-dns, API server, image registry and cluster admins.** Installs isolate data and credentials, not infrastructure: a node
  compromise, a CNI fault, an overloaded kube-dns or a cluster admin crosses every install.
- **464. Per-install overhead.** Each install runs five Deployments (Postgres, broker, broker-dns, restricted-dns, coordinator), its own database and
  keyring; budget about one install's sizing (INSTALL "Sizing") times the number of tenants.
- **465. NetworkPolicy enforcement depends on the CNI.** The between-install isolation of section 3 holds only where the CNI enforces NetworkPolicy
  (Cilium in the e2e and the shipped `CiliumNetworkPolicy` objects); on a CNI that does not, installs are separated by authentication only.
- **466. The namespace-prefix collision hazard.** Derived names (`<ns>-secrets`, `<ns>-secrets-external`, the cluster-scoped names) can collide with a
  namespace chosen by hand; the rule and the render test of section 1 contain it, nothing enforces it in a live cluster.
- **467. Tenancy exists between installs, never within one.** Users, roles and grants isolate principals inside an install; there is no tenant-scoped
  admin, no per-tenant budget pool inside one install and no tenant column.
- **468. A tenant overlay is a copy and the two DNS IPs are unchecked.** A copy of the production overlay does not follow later changes to it; and
  nothing checks that the two chosen ClusterIPs are inside the Service CIDR, free and distinct from every other install's (a Service with a taken
  address fails to create).

Highest accepted risk becomes 468 (next 469). `docs_multi_llm.rs:112-113` pins the older status row text "highest accepted risk 461 (next is 462)" and
"the next item is scenario 8 (multi-tenancy)"; those strings stay in the documents as history and the new status row states 468/469.

## 11. Errata found while grounding (these amend the decision log; the plan follows them)

- **E1 (Q3).** The secret-namespace replacement cannot sit in the production overlay: a replacement whose target env entry is absent fails the whole
  build. It lives in the `secret-backend-kubernetes` component, which must be included from a layer above the kustomization that sets `namespace:`.
- **E2.** The broker catalog ConfigMap embeds `.kubeclaw.svc.` twice (`deploy/base/broker.yaml:13`) and a replacement cannot reach inside a JSON
  string; a tenant overlay patches the catalog (INSTALL step 8 says so today). The chart already handles it (generator row 3). The two-install render
  fixture carries the catalog patch and the test asserts none is left.
- **E3 (Q4).** `deploy/reference/deployer/` cannot reference `../deployer-rbac.yaml` (nor a symlink); the file moves into the directory and five docs
  mentions and two test needles move with it.
- **E4.** `nameSuffix` was rejected because it renames namespaced objects too (the Services whose names the catalog, the DNS names and every
  document use); the first-segment replacement renames only the five cluster-scoped objects.
- **E5.** `docs_install_b2.rs` scans only `deploy/base` and `deploy/components`; the ConfigMap lives in `deploy/overlays/production`, so the scan
  extends to `deploy/overlays` and step 3 gains two rows (`**thirteen places**` becomes `**fifteen places**`). The base literals and their line pins
  do not move (the new policy goes at the end of `restricted-dns.yaml`).
- **E6.** `docs_multi_llm.rs:112-113` and `docs_ecosystem.rs:300,333,349` pin text this cycle rewords; see section 10 and the plan's T8.
- **E7.** `e2e/tests/secret_manifests_internal.rs:79-100` (`broker_ingress_leaves_8443_open_...`) asserts rule 1 has no `from`; it is rewritten (the
  file is in `scripts/fmt-baseline.txt`: edit by hand, do not rustfmt).
- **E8.** The reviewer's fixtures were thin overlays; the verified form is the same-kustomization copy (Q1), with the broker IP block added.
- **E9.** The chart object count rises to 40 generated objects (41 rendered with the Namespace).
- **E10.** kustomize replacement `fieldPaths` take no wildcards or list filters on list-valued keys: the deployer `resourceNames` are addressed by
  index, and a ClusterRole select by name must run before the block that renames it.
- **E11.** The e2e overlay (`e2e/manifests/kustomization.yaml:15-17`) includes the secret-backend component inside its namespace-setting kustomization:
  the component's replacement sees `kubeclaw` and the render only gains the two env entries (verified); `e2e/secret-namespaces` still patches the
  subject namespace after the default render.
