# Release tooling and Helm chart (remediation R3b-2)

Status: approved (auto-develop remediation R3b-2 after the goal review; decision log r1 and approval amendments N1-N8 merged below; where an
amendment and a first-round decision conflict the amendment wins). Closes goal-review finding F1 (partially met) and the release items of G2
of the 2026-11-29 architectural-review programme (integration branch `programme/arch-review`). Branch `feat/release-chart`. Follows
`docs/specs/2026-12-02-v2-sdk-adoption.md` (R3b-1). The next cycle is scenario 7 (multi-LLM).

## Request and goal

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios", then, after scenario 6: "Once finished, task fable reviewers to re review the implementations vs their stated goals".
Phase-3 scenario: "single-user self-host first-run (chart/images/bootstrap)". Constraints: no outward action (no push, tag or publish; never
`release.sh --publish`, `docker push` or `helm push`); merge only into the local `programme/arch-review`; follow existing patterns; YAGNI.
Items that inherently need a release stay `partial`, with the remaining maintainer step documented.

**F1 (partially met).** Bootstrap is the minikube-only quick start; there is no Helm chart (and the absence is recorded misleadingly as "a
release decision"); `scripts/release.sh` publishes only the two conformance images, with no broker, coordinator or operator image step, so a tag
alone would not publish the images the install references (an unrecorded gap); the production INSTALL path is still a host `kubeclaw-store
seed` and hand-made Secrets, and the operator image is not offered.
**G2 (low to medium).** `release.sh` defaults `RELEASE_REMOTE` to `forgejo`, but this checkout's only remote is `origin` (undocumented), and its
publish preflight needs `HEAD` contained in `$REMOTE/main` (`scripts/release.sh:93-94`), i.e. `programme/arch-review` merged to `main` and pushed
first, which no document says.

## Facts verified in the tree on this branch

- **`scripts/release.sh`** (253 lines). Dry run: `preflight` (`:74`), `cargo test` of five crates (`:124`), the packaging check, `extract_kit`
  (`:105`) which builds the targets `conformance-channel` and `conformance-capability` of `e2e/images.Dockerfile` with `docker build --load`,
  extracts the static binaries to `dist/`, release notes, `verify-release-artifacts.sh`. `--publish` (`:192`) runs five steps: tag, push tag,
  forgejo release, assets, then step `5/5 image` (`:234-238`): `docker manifest inspect` for idempotence, `docker tag`, `docker push` of the two
  conformance images. `check_versions` (`:57`) asserts the workspace version and every `version = "..."` literal of a first-party path
  dependency. Environment: `RELEASE_REMOTE` (`:15`, default `forgejo`), `RELEASE_BRANCH` (`main`), `RELEASE_REGISTRY_HOST`
  (`forge.example`), `RELEASE_IMAGE_REPO`, `RELEASE_CAP_IMAGE_REPO`. The usage text is `sed -n '2,8p'` of the header (`:26`). The pinned
  summary line at `:179` ("tag, push the tag, forgejo release with both kits, images; no registry") is asserted by `release_test.sh:109`.
- **`scripts/tests/release_test.sh`** (214 lines) builds a fixture git repo with stubs for git, curl, docker, cargo and ldd that log their argv;
  `outward()` (`:91`) forbids `git push|git tag -a|-X POST|--data|docker push|docker tag` in a dry run and after a failed preflight; the fixture
  remote is named `forgejo` and `run_release` (`:82`) sets `RELEASE_REMOTE=forgejo` explicitly. The `docker` stub (`:41-51`) has no `run` case.
  It runs in `scripts/ci.sh docs` (`:371`). `e2e/tests/harness_safety.rs:967-969` pins that `release.sh` contains `e2e/images.Dockerfile` and does
  NOT contain the text `KUBECLAW_E2E_CARGO_PROFILE` (anywhere, comments included): the released images are built with the Dockerfile's default
  `release` profile.
- **`e2e/images.Dockerfile`**. Targets `broker` (`:86`, ENTRYPOINT `kubeclaw-broker`), `coordinator` (`:91`, with `kubeclaw-exec`) and `operator`
  (`:155-166`: alpine 3.20, uid 65532, static `kubeclaw-admin` and `kubeclaw-store`, `quickstart-bootstrap.sh`, `ENTRYPOINT` = that script). The
  quick start builds exactly these (`scripts/quickstart/up.sh:135-137`). Both builders default to the `release` cargo profile. INSTALL step 1
  (`docs/INSTALL.md:153-165`) documents the per-crate `crates/{broker,coordinator}/Dockerfile` instead; `e2e/tests/install_render.rs:642` keeps
  those two files alive.
- **Smoke-check facts.** `kubeclaw-broker` and `kubeclaw-coordinator` `bail!("unknown subcommand: {cmd}")` on any unknown first argument before
  touching the environment (`crates/broker/src/bin/kubeclaw-broker.rs:170`, `crates/coordinator/src/bin/kubeclaw-coordinator.rs:162`): exit 1,
  stderr `Error: unknown subcommand: ...`. Both images are distroless (no shell). `kubeclaw-store` is a clap program (`crates/store/src/bin/
  kubeclaw-store.rs:2`), so `--help` exits 0.
- **The quick start's bootstrap pod** (`scripts/quickstart/up.sh:315-345`): `kubectl run qs-bootstrap -i --restart=Never --overrides=...`, container
  `qs-bootstrap` with `DATABASE_URL` from the `postgres-credentials` Secret key `database-url`, `KUBECLAW_ADMIN_URL`, `TMPDIR`, a restricted security
  context (uid 65532, `readOnlyRootFilesystem`, drop ALL, seccomp RuntimeDefault, `automountServiceAccountToken: false`) and an emptyDir `/tmp`.
  It relies on the image ENTRYPOINT. `scripts/tests/quickstart_test.sh:219-221` asserts the overrides JSON; `scripts/tests/quickstart_bootstrap_test.sh`
  creates the operator container without an entrypoint override at `:110` and `:181` (the manual docker test), and with `--entrypoint` elsewhere.
- **The production render** (`kubectl kustomize deploy/overlays/production`, 1100 lines, 40 objects: 5 Deployment, 12 NetworkPolicy, 3
  CiliumNetworkPolicy, 3 ClusterRoleBinding, 2 ClusterRole, 5 Service, 3 ServiceAccount, 3 ConfigMap, 1 PersistentVolumeClaim, 1 Role, 1
  RoleBinding, 1 Namespace). The namespace is `kubeclaw` in: 38 lines `namespace: kubeclaw` (object metadata and the subjects of the
  RoleBinding and three ClusterRoleBindings), 9 occurrences of `.kubeclaw.svc.` (the `broker-catalog` ConfigMap JSON line 189 holds two; the
  coordinator's seven URL variables at `:517-537`), and the value of the coordinator env key `KUBECLAW_NAMESPACE` (`:510-511`). The values
  `value: kubeclaw` of Postgres' `POSTGRES_USER` and `POSTGRES_DB` (`:649-651`) and the probe argument `kubeclaw` are NOT the namespace.
  Image refs: `REGISTRY/kubeclaw-broker:CHANGEME` (1, `:376`), `REGISTRY/kubeclaw-coordinator:CHANGEME` (2: the container `:547` and the env
  `KUBECLAW_WORKSPACE_INIT_IMAGE` `:523`), plus the pinned `postgres:16-alpine@sha256:...` and `coredns/coredns:1.11.3` (kept). Both overlay
  patches render `imagePullPolicy: IfNotPresent` (`:377`, `:548`). The PVC `postgres-data` asks `10Gi` with no storage class (`:337-348`).
  Network literals (all inside the Service CIDR 10.96.0.0/12 and Pod CIDR 10.244.0.0/16 defaults): `clusterIP: 10.96.0.54` (broker-dns
  Service, `:266`), `10.96.0.53` (restricted-dns Service `:325`, coordinator env `KUBECLAW_RESTRICTED_DNS_IP` `:521`, coordinator
  `dnsConfig` `:601`), `10.96.0.54` again in the broker `dnsConfig` (`:418`), `KUBECLAW_INTERNAL_RANGES=10.244.0.0/16,10.96.0.0/12` (`:375`),
  and `cidr: 10.96.0.1/32` three times (`:802`, `:902`, `:1095`, the API server). ClusterRole and ClusterRoleBinding names
  (`kubeclaw-broker-dns`, `kubeclaw-restricted-dns`, `kubeclaw-coordinator-auth-delegator`) are cluster-scoped and carry no namespace.
- **Docs pins.** `crates/coordinator/tests/docs_install_b2.rs` resolves the contents and quick-start links to headings (`:42`) and checks that
  every Service-CIDR literal under `deploy/base` and `deploy/components` is a row of INSTALL step 3 (`:119-128`); it does not read `charts/`.
  `e2e/tests/docs_ecosystem.rs` pins the release and versioning sentences of guide 17 and the README. No test pins "no Helm chart". The
  highest accepted risk today is 450 (`docs/PROJECT-STATE.md:2550`), pinned in `e2e/tests/docs_governance.rs:18`,
  `e2e/tests/docs_runtime_safety.rs:98` and the `install_render.rs:1513` guard (it forbids a `451. **` line); `docs_ecosystem.rs:283` and
  `:308` pin risk 450's own text.
- **CI.** `scripts/ci.sh` `job_docs` (`:352-374`) needs `kubectl`, runs the coordinator `docs_*` tests, the e2e no-cluster set, then
  `release_test.sh`, `ci_test.sh` and `quickstart_test.sh`. `.github/workflows/ci.yml` (the only workflow directory; there is no `.forgejo`) has one
  `scripts/ci.sh <job>` line per job, and `e2e/tests/ci_workflows.rs:154-160` allows other steps only if they are an action or a plain command
  that neither is a second `ci.sh` call nor contains `cargo `; every `uses:` must name a version tag. `e2e/gate/no-cluster.txt:78-79` lists the
  manual `quickstart` test (with a comment), `e2e/tests/gate_selection.rs` requires every test file to be in exactly one class and forbids
  cluster entry points and any kubectl spawner in a no-cluster file outside six allowed ones.
- **Tooling.** `helm` is not installed on this host or on the hosted runner image; `get.helm.sh` is reachable. Verified: `https://get.helm.sh/
  helm-v3.16.3-linux-amd64.tar.gz.sha256sum` answers `f5355c79190951eed23c5432a3b920e071f4c00a64f75e077de0dd4cb7b294ea`. `kubectl` 1.37 with
  kustomize 5.8 is present. `python3` 3.13 with PyYAML 6.0.2 is present on this host.

## Standing design constraint (the chart is derived from the manifests)

`docs/specs/2026-09-12-v2-m2a-coordinator-runtime.md:43-46` (and `docs/specs/2026-09-12-v2-architecture-design.md`) say a packaged Helm chart
"must be derived from this milestone's `e2e/manifests/` rather than written independently": an independently written chart was ranked the top
inheritance risk because it would reintroduce the root-forcing bug. The derivation chain here is `e2e/manifests` over `deploy/base` (the e2e
cluster applies the base with a two-line diff), then `deploy/overlays/production`, then the chart. The chart's templates are therefore
GENERATED from `kubectl kustomize deploy/overlays/production` by a committed script with a fixed, counted substitution table, and a test
regenerates them and fails on any difference. The one hand-written template is the opt-in bootstrap hook (H7), which has no counterpart in the
manifests.

## Scope

In: `scripts/release.sh` core-image build, smoke check, publish and docs; the `RELEASE_REMOTE` default; the Chart.yaml version check; the neutral
`operator` entrypoint; the chart (`charts/kubeclaw`), its generator, its tests and an install helper; the CI step; the manual chart e2e; INSTALL,
status docs, CHANGELOG, DOC-TESTS; two accepted risks.
Out: publishing anything (images, tag, chart); `helm package` and `helm push`; a chart repository; templating the catalog, OIDC, model or the
optional components (the kustomize path owns them); a browser UI; multi-LLM (scenario 7); a non-minikube quick start; any change to coordinator,
broker or store code, proto, migrations or environment variables.

## Decision table (effective set; B1-B9 and N1-N7 of the log collapse into H ids)

| # | Question | Chosen | Why |
|---|---|---|---|
| H1 | Core images in `release.sh` | A `build_core_images` step in `build()` builds the targets `broker`, `coordinator`, `operator` of `e2e/images.Dockerfile` with `docker build --load --provenance=false --sbom=false` and NO profile build-arg (the Dockerfile default is `release`; the harness_safety pin forbids the profile variable's name in the script), as local tags `kubeclaw-{broker,coordinator,operator}:$VERSION`. `smoke_core_images` runs: broker and coordinator `docker run --rm IMAGE bogus-subcommand` must exit non-zero with stderr containing `unknown subcommand` (distroless has no shell, and this proves the binary starts and links); operator `docker run --rm --entrypoint kubeclaw-store IMAGE --help` exits 0. Publish step `5/5` gains three pushes to `$RELEASE_CORE_IMAGE_PREFIX/kubeclaw-{broker,coordinator,operator}:$VERSION` (prefix default `$REGISTRY_HOST/mrmagooey`), each guarded by `docker manifest inspect` like the conformance images, so `--resume` skips pushed ones; `print_publish_commands` lists them. The dry run builds and checks and has no outward effect. | A tag alone must publish what the chart and INSTALL reference; one Dockerfile and one cargo build serve release, quick start and e2e. |
| H2 | Canonical Dockerfile for released images | `e2e/images.Dockerfile` targets. INSTALL step 1 offers "released images" (pull) or "build from the checkout" with the `images.Dockerfile` commands as primary; the per-crate Dockerfiles stay as a documented alternative. | One build definition, no third path; the per-crate files stay tested by `install_render.rs:642`. |
| H3 | Operator image entrypoint | `ENTRYPOINT []`, no `CMD`; the tools image is neutral. `up.sh`'s `kubectl run` container override gains `"command":["/usr/local/bin/quickstart-bootstrap.sh"]`; `quickstart_test.sh` asserts it; `quickstart_bootstrap_test.sh` passes `--entrypoint /usr/local/bin/quickstart-bootstrap.sh` where it ran the image bare. The Dockerfile comment at `:155-158` is rewritten ("operator tools image: kubeclaw-admin, kubeclaw-store and the quick start script"). | A released tools image must not run quick-start registration by default; the chart hook sets its own command. |
| H4 | Release remote and branch | `RELEASE_REMOTE` default becomes `origin` (the conventional name and this checkout's only remote; the maintainer can still set it). The header and usage document the variable and the prerequisite "`programme/arch-review` merged to `main` and pushed; release from `main`" (enforced at `:93-94`). The fixture of `release_test.sh` keeps its explicit `RELEASE_REMOTE=forgejo` and one new case asserts the default is `origin`. Errata, not edits: `2026-10-14-v2-release-artifacts.md` names `RELEASE_REMOTE (forgejo)` and `RELEASE_BRANCH (v2)`. | G2: undocumented default and an unstated prerequisite. |
| H5 | How the chart is built | `scripts/chart/generate.py` (python3, standard library only) renders `kubectl kustomize deploy/overlays/production`, drops the `kind: Namespace` object, splits the rest into kind-grouped template files, applies the substitution table below, and escapes every other `{{` as `{{ "{{" }}`. Each substitution is anchored and COUNTED: the generator exits non-zero if a pattern matches a different number of times than the table says, or if a forbidden residue (`REGISTRY/`, `CHANGEME`, `namespace: kubeclaw`, `.kubeclaw.svc.`, `10.96.`, `10.244.`) survives, so a new occurrence in `deploy/` fails loudly instead of silently shipping. `--check` regenerates into a temp dir and diffs against `charts/kubeclaw` (the drift test). The chart lives at `charts/kubeclaw`, outside `deploy/`. | Honours the standing constraint; drift is impossible to commit. python3 rather than sed because the namespace-valued env key needs two-line context and the output must be split by kind. |
| H6 | Chart values | `image.registry` (default `ghcr.io/mrmagooey`), `image.tag` (default empty = `.Chart.AppVersion`, `0.1.0`), `postgres.storage.size` (`10Gi`) and `postgres.storage.storageClassName` (empty = omitted), `network.serviceCIDR` (`10.96.0.0/12`), `network.podCIDR` (`10.244.0.0/16`), `network.kubeAPIServerIP` (`10.96.0.1`, rendered `<ip>/32`), `network.restrictedDnsIP` (`10.96.0.53`), `network.brokerDnsIP` (`10.96.0.54`), and `bootstrap.*` (H7). Values added by H13: the model, the catalog and OIDC. NOT values: the optional components and anything else (use the kustomize path or a post-renderer; the chart is the base install). No `pullPolicy` value: the overlay's `IfNotPresent` patches are kept as rendered. | YAGNI; the components stay opt-in kustomize components; the Service-CIDR pins become values instead of an INSTALL step-3 patch. |
| H7 | Bootstrap hook | `templates/bootstrap-job.yaml`, hand-written, rendered only when `bootstrap.adminPasswordSecret` is set (name of an operator-created Secret; empty means no hook and no default admin credential, spec section 8 stands). A `helm.sh/hook: post-install,post-upgrade` Job, `hook-delete-policy: before-hook-creation,hook-succeeded`, `activeDeadlineSeconds: 600`, a small `backoffLimit`, image `operator` of the release tag, `command: ["/bin/sh","-c","<retry while Postgres is not reachable>; kubeclaw-store seed --admin-username \"$ADMIN_USERNAME\" --if-missing --admin-password-stdin < /run/kubeclaw-bootstrap/<key>"]`. The password Secret is mounted readOnly with `defaultMode: 0400` (never env or argv); `runAsUser`/`runAsGroup`/`fsGroup` 65532, `runAsNonRoot`, `readOnlyRootFilesystem` with an emptyDir `/tmp`, seccomp RuntimeDefault, drop ALL, no privilege escalation, `automountServiceAccountToken: false`; the single label `kubeclaw.io/postgres-client: "true"`; `DATABASE_URL` from `postgres-credentials` key `database-url`. Values `bootstrap.adminPasswordSecret`, `bootstrap.adminPasswordKey` (`password`), `bootstrap.adminUsername` (`admin`). The retry exists only for "Postgres not ready" (`seed` migrates itself under the advisory lock; a concurrent coordinator migration is safe). `helm install --wait` is recommended (Helm waits for readiness before post-install hooks). Upgrades never rotate the password (`--if-missing`). | Closes "host seed" on the chart path without a default credential; copies the quick start's pod restrictions. |
| H8 | Version check | `check_versions` also asserts `charts/kubeclaw/Chart.yaml` `version` and `appVersion` equal `VERSION` (a missing file is an error); the die messages and the chart README name Chart.yaml in the version-bump instructions. The chart is distributed from the checkout or the tag; there is no `helm package` or `helm push`. | One tag versions the chart with everything else; publishing a chart is outward and YAGNI. |
| H9 | Tests | See section 6; helm-dependent parts of `scripts/tests/chart_test.sh` skip with a clear message when `helm` is absent unless `KUBECLAW_REQUIRE_HELM=1`; `ci.sh docs` sets it. `scripts/install-helm.sh DIR` downloads helm v3.16.3 (linux-amd64) with the pinned sha256 above; the workflow runs it. | Three levels; CI cannot silently skip. |
| H10 | e2e | `e2e/tests/chart_install.rs`, manual (`#[ignore]` and `KUBECLAW_E2E_CHART=1`), drives `scripts/chart/e2e-install.sh` on its own scratch minikube profile `kubeclaw-chart` (Cilium, like the quick start), local images only, never pushed. Listed in `e2e/gate/no-cluster.txt` like `quickstart` so the gate bookkeeping holds; it calls no cluster client itself. Run once this cycle and the result recorded. | The quick start precedent; keeps `gate_selection.rs` rules intact. |
| H11 | Status wording | F1 stays `partial`: chart and image release step built; nothing is published until the maintainer's `release.sh --publish`; the quick start is minikube only; no browser UI. | Honest: the remaining step is the maintainer's. |
| H12 | Accepted risks | **451**: the chart is the base install of one release per cluster (cluster-scoped names not templated), and `helm upgrade` reverts every in-place edit that was not made through values (the model, the catalog and OIDC are values, H13, so they survive). **452**: the bootstrap hook (a failed hook leaves a failed release with the resources installed; the password lives in a Secret the operator must create and delete; `hook-succeeded` deletes the Job and its logs). Highest becomes 452, next 453; the pins move (section 5). | Both are real, accepted limits that the docs must state. |
| H13 | Model, catalog, OIDC as values (N8) | So that an install is usable without in-place edits (INSTALL quick start step 5 says every install sets these in its own overlay). Verified in the render: `KUBECLAW_MODEL` is NOT set today, so `coordinator.model` defaults to empty and the env entry is omitted when empty. `broker.catalogJson` (string, default empty): when non-empty it replaces the `catalog.json` data of the `broker-catalog` ConfigMap (`:184-192`, a block scalar holding the fixture catalog); empty keeps the rendered fixture catalog. `oidc.issuer`, `oidc.audience`, `oidc.adminAudience`, `oidc.brokerJwksUrl` map to `KUBECLAW_OIDC_ISSUER`, `KUBECLAW_OIDC_AUDIENCE`, `KUBECLAW_ADMIN_OIDC_AUDIENCE`, `KUBECLAW_BROKER_OIDC_JWKS_URL` (the four contiguous coordinator env entries, `:524-531`). Defaults are the rendered values: `issuer` and `brokerJwksUrl` default to empty and fall back in the template to `http://dex.<namespace>.svc.cluster.local:5556` and `http://broker.<namespace>.svc.cluster.local:8443/oidc-jwks/keys` (values.yaml cannot name the release namespace), `audience` `kubeclaw-web`, `adminAudience` `kubeclaw-admin`; so the default render still equals the kustomize render. `oidc.enabled` (default true): false drops all four env entries (INSTALL says the OIDC variables are options, an absent entry disables OIDC). | The chart is usable from one values file; the e2e fixture values stay the defaults, keeping default equality. |

### The substitution table (the generator's contract; counts are of the render at this commit)

| # | Pattern (anchored) | Becomes | Count |
|---|---|---|---|
| 1 | the `kind: Namespace` document | dropped (install with `--create-namespace`) | 1 |
| 2 | `^\s*namespace: kubeclaw$` | `namespace: {{ .Release.Namespace }}` | 38 |
| 3 | `.kubeclaw.svc.` | `.{{ .Release.Namespace }}.svc.` | 9 |
| 4 | the `value:` line after `- name: KUBECLAW_NAMESPACE` | `value: {{ .Release.Namespace }}` | 1 |
| 5 | `REGISTRY/kubeclaw-broker:CHANGEME`, `REGISTRY/kubeclaw-coordinator:CHANGEME` | `{{ .Values.image.registry }}/kubeclaw-<n>:{{ .Values.image.tag \| default .Chart.AppVersion }}` | 1, 2 |
| 6 | `10.244.0.0/16,10.96.0.0/12` (before 7 and 10) | `{{ .Values.network.podCIDR }},{{ .Values.network.serviceCIDR }}` | 1 |
| 7 | `10.96.0.1/32` | `{{ .Values.network.kubeAPIServerIP }}/32` | 3 |
| 8 | `10.96.0.53` full token | `{{ .Values.network.restrictedDnsIP }}` | 3 |
| 9 | `10.96.0.54` full token | `{{ .Values.network.brokerDnsIP }}` | 2 |
| 10 | in the PVC document: `storage: 10Gi`; and after its `spec:` a `with .Values.postgres.storage.storageClassName` block | `{{ .Values.postgres.storage.size }}` | 1 |
| 11 | every remaining `{{` (applied first) | `{{ "{{" }}` | 0 today |
| 12 | after the `value:` line of `KUBECLAW_NAMESPACE` (row 4) | a `{{- with .Values.coordinator.model }}` block inserting `- name: KUBECLAW_MODEL` / `value: {{ . \| quote }}` | 1 insertion |
| 13 | the `catalog.json: \|` block scalar of `broker-catalog` | `{{- if .Values.broker.catalogJson }}` the value as a block scalar (`nindent 4`) `{{- else }}` the original block `{{- end }}` | 1 |
| 14 | the four contiguous coordinator env entries `KUBECLAW_OIDC_ISSUER`, `KUBECLAW_OIDC_AUDIENCE`, `KUBECLAW_BROKER_OIDC_JWKS_URL`, `KUBECLAW_ADMIN_OIDC_AUDIENCE` | wrapped in `{{- if .Values.oidc.enabled }}` ... `{{- end }}`, each `value:` replaced by its value (issuer and jwks URL with the namespace default of H13, run after rows 2-3 and replacing the then-templated text) | 1 wrap, 4 values |

The Postgres user and database `kubeclaw`, the label and name prefixes `kubeclaw-` and `kubeclaw.io/`, the ClusterRole and ClusterRoleBinding
names and the Postgres and CoreDNS images are deliberately untouched. Full-token means the literal is not preceded or followed by a digit or a dot.

## 1. `release.sh` and the operator image (H1-H4, H8)

- `release.sh` header and `usage` (the `sed -n '2,8p'` at `:26` becomes "from line 2 to the line before `set -euo`", the way `scripts/ci.sh` does
  it) describe: core images built and pushed, `RELEASE_REMOTE` (default `origin`), `RELEASE_CORE_IMAGE_PREFIX`, and the prerequisite that the commit is
  on `$RELEASE_REMOTE/$RELEASE_BRANCH` (merge `programme/arch-review` to `main` and push first). The step name `5/5 image` becomes `5/5 images`.
- `build()` gains `build_core_images` and `smoke_core_images` after the two `extract_kit` calls and before the release notes; they stay inside the
  `unset DOCKER_HOST ...` block. A failed smoke check names the image and the expected stderr text.
- The publish step pushes in this order: channel image, capability image, broker, coordinator, operator. The final "Next steps" text adds the
  chart install line.
- `print_publish_commands` keeps its pinned line and adds one line below it for the three core images.

## 2. The operator image and the quick start (H3)

The Dockerfile `operator` stage ends `USER 65532:65532` then `ENTRYPOINT []`. The quick start pod and the chart hook each state their own
`command`. Nothing else in `up.sh` changes.

## 3. The chart (H5-H8)

- `charts/kubeclaw/Chart.yaml` (apiVersion v2, name `kubeclaw`, `version` and `appVersion` quoted and equal to the workspace version, `type:
  application`, `kubeVersion: ">=1.27.0-0"`), `values.yaml` (every value of H6 and H7 with a comment), `README.md`, `templates/NOTES.txt`,
  `templates/bootstrap-job.yaml` (hand-written) and the generated files, grouped by kind: `serviceaccounts.yaml`, `rbac.yaml`,
  `configmaps.yaml`, `services.yaml`, `deployments.yaml`, `networkpolicies.yaml`, `ciliumnetworkpolicies.yaml`, `postgres-pvc.yaml`. Each generated
  file starts with a comment naming the generator and "DO NOT EDIT". `Chart.yaml`, `values.yaml`, `README.md` and `NOTES.txt` are committed
  by hand and are not touched by the generator; the drift test compares the `templates/` files the generator owns.
- The CiliumNetworkPolicy objects are unguarded: Cilium is a stated prerequisite, as for the kustomize path.
- README and NOTES.txt state: the three prerequisite Secrets `postgres-credentials` (keys `password` and `database-url`; the URL names the
  release namespace), `broker-credentials`, `broker-signing-key` (INSTALL steps 5 and 6) and that pods sit in `CreateContainerConfigError`
  without them; Cilium; one release per cluster; the CIDR values (and that INSTALL step 3 explains when they differ); `helm install kubeclaw
  charts/kubeclaw -n kubeclaw --create-namespace --wait`; that the catalog needs the `anthropic` entry (INSTALL step 8) and OIDC values default to the
  e2e fixture's: set `broker.catalogJson`, `coordinator.model` and `oidc.*` (or `oidc.enabled=false`) in a values file, which `helm upgrade` keeps, and a minimal values file is shown in both
  README and NOTES.txt (model, `catalogJson` with the `anthropic` entry linked to INSTALL, `oidc.enabled=false` or real OIDC values, `bootstrap.adminPasswordSecret`); other in-place edits are reverted by `helm upgrade`; the images
  exist only after the maintainer publishes, otherwise build locally and set `image.registry` and `image.tag`; the standing constraint
  (`docs/specs/2026-09-12-v2-m2a-coordinator-runtime.md:43-46`) and that the Service-CIDR literals are inherited from `deploy/`.

## 4. The bootstrap hook (H7)

The hook's pod is the quick start's `qs-bootstrap` pod minus the admin-API and channel steps: it only seeds. Registering a channel and a user
stays the operator's CLI step (INSTALL step 12). INSTALL line 8 ("scoped as an operator CLI step, not a Job or a hook") is reworded: the CLI step
remains the kustomize path; the chart offers an opt-in hook with an operator-provided password, still no default credential. Spec install
`docs/specs/2026-09-27-v2-install.md` I9 and R3 get an erratum line (the original text is not edited).

## 5. Docs and status

- `docs/INSTALL.md`: a new section `## Install with Helm` (placed before `## 0. Tooling`, linked from the contents and the quick start); line 8
  reworded; "What it does not do" (`:113`) no longer says "No Helm chart" (it says no published images yet and points at the chart and the
  maintainer's release); step 1 (`:153-165`) offers released images or the `images.Dockerfile` build commands first and the per-crate Dockerfiles
  as an alternative; "Operator tools" (`:1789-1829`) names the `kubeclaw-operator` image (`kubeclaw-admin`, `kubeclaw-store`, no shell
  entrypoint) and replaces "There is no tools image or release entry yet".
- `docs/specs/2026-09-27-v2-install.md` and `docs/specs/2026-10-14-v2-release-artifacts.md`: errata paragraphs (I9/R3; `RELEASE_REMOTE`,
  `RELEASE_BRANCH v2`). `docs/channel-adapter-guide.md` section 17 gains one sentence, outside every pinned needle, that the same tag names the
  three core images and the chart.
- `docs/scenario-gaps.md:68` and `docs/PROJECT-STATE.md:144` (self-host row), the section 5 "Current" open items (`:2716`), a status row for this
  cycle, a "Current numbers" bullet (no migration, no proto change, no new variable, highest accepted risk 452 and next 453), and risks **451**
  and **452** after 450 (`:2550`). `CHANGELOG.md` `[0.1.0]` (the line `:127` "Still unmet: no Helm chart" is replaced; release artifacts line `:53`
  gains the core images). `docs/DOC-TESTS.md` "Running them" (helm, `chart_test.sh`, the manual `chart_install`). The `scripts/ci.sh` header
  (`:13-14`) and the matching `.github/workflows/ci.yml` header line.
- Pins: `e2e/tests/docs_governance.rs:18` and `docs_runtime_safety.rs:98` (450 becomes 452, the comment follows), `install_render.rs:1513-1514`
  (forbids `453. **`, the message gains "451-452 in docs_ecosystem.rs"), `docs_ecosystem.rs:283` and `:308` (risks 451 and 452 and their key
  phrases). `docs_support_selftest.rs:329` is a self-contained fixture and is NOT touched. New pins for the chart wording go in
  `docs_ecosystem.rs` (structural helpers, as R3b-1 did).

## 6. Tests (three levels)

**Unit.** `scripts/tests/chart_test.sh`, generator fixtures: a small YAML in, the expected template out, for every row of the substitution table
(namespace lines, `.kubeclaw.svc.`, the namespace env key next to a `POSTGRES_USER` `value: kubeclaw` that must stay, the images, each CIDR with a
near-miss such as `10.96.0.10` that must stay, the PVC block, `{{` escaping) and for the failure modes (a count mismatch, a residue). Also
`install-helm.sh` rejects a wrong checksum (a fixture tarball and a bad sum, no network). `release_test.sh` (stubs): the dry run builds the three
core targets with `--load` and no profile build-arg, runs the three smoke commands, has no tag, push or POST; a stub broker image that exits 0
on `bogus-subcommand` (or prints other text) aborts the dry run before anything outward; publish pushes the three images after the conformance
images; `--resume` with everything present skips all five images; the default remote is `origin`; a Chart.yaml version or appVersion that differs
from `VERSION` aborts with a message naming Chart.yaml. `quickstart_test.sh`: the overrides carry the `command`.
**Integration.** `chart_test.sh` (no cluster; `kubectl kustomize`, helm, python3 with PyYAML): the drift test (`generate.py --check` reports no
difference); `helm lint charts/kubeclaw` clean (with and without the hook values); `helm template kubeclaw charts/kubeclaw -n kubeclaw` with default
values equals the kustomize production render as normalised object sets keyed `kind/namespace/name` (both converted to JSON by python3, the
Namespace excluded on the kustomize side), object by object; `--set-file broker.catalogJson=...` changes the ConfigMap data and nothing else; `oidc.enabled=false` removes exactly the four env entries; `coordinator.model` adds `KUBECLAW_MODEL`; the hook is absent by default and present, as a post-install and post-upgrade hook,
only with `--set bootstrap.adminPasswordSecret=...`; the hook's securityContext, volume mode 0400, label set and absence of the password in env
and args; no `{{` and no `10.96.`/`10.244.`/`REGISTRY`/`CHANGEME` literal left in `charts/kubeclaw/templates`; changed CIDR values change exactly
the addresses of rows 6 to 9; `check_versions` fixtures in `release_test.sh`. The existing `install_render`, `docs_install_b2` and `deploy_ops_render`
tests stay green (the chart does not touch `deploy/`).
**e2e.** `e2e/tests/chart_install.rs` (manual): on the scratch profile `kubeclaw-chart`, build the three images from the checkout (local tags
only), load them, create the namespace and the three Secrets, `helm install ... --wait --set bootstrap.adminPasswordSecret=...`, wait for the five
Deployments, assert the hook seeded the admin (the release has no hook Job afterwards; the operator image runs `kubeclaw-admin login` in a pod and
prints a token), `helm upgrade` leaves the admin and the data intact, `helm uninstall`, delete the profile. It runs once this cycle and the result
(duration, pass or the failures fixed) goes into PROJECT-STATE. No existing e2e test changes; the e2e gate is unaffected, so the gate runs only the
no-cluster set (`gate_selection`, `ci_workflows`, `harness_safety`, `install_render`, the docs files) at the end.

## 7. Residual risks

- The chart's correctness for a cluster other than minikube (a Service CIDR that is not the `/12`, a CNI other than Cilium) is exactly that of
  the kustomize path; the chart changes how the pins are set, not what they are.
- `helm upgrade` reverts in-place edits that were not made through values (risk 451); the model, catalog and OIDC survive because they are values (H13); the kustomize path remains the way to add components.
- The images exist only after the maintainer's publish; until then the chart install needs local images (documented).
- The helm checksum pins one release; a helm bump is a deliberate edit of `scripts/install-helm.sh`.
- `chart_test.sh` needs PyYAML for the object-set comparison; on the hosted runner it is installed by an explicit workflow step, which has not
  run on a hosted runner (the whole workflow has not).
- Risks 451 and 452 are new accepted risks, pinned by tests.
