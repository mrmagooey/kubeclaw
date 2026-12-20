# v2 single-user self-host first run

Status: approved r2 (auto-develop; coherent at round 2; r1 concerns applied). Phase 3, scenario 1 of the 2026-11-29 architectural-review programme (integration branch
`programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Scenario (programme list): "single-user self-host first run (chart, images,
bootstrap)". Current status (docs/scenario-gaps.md): partial — "the path needs a registry, kustomize with `replacements:`,
three hand-made Secrets and manual admin seeding; there is no single command".

Constraints: no outward-facing action without the owner (publishing images to a registry, tagging a release); least
privilege; no default credentials baked into images or manifests; INSTALL's production path stays as it is (the quick start
is an additional path); existing patterns (kustomize overlays and components, the e2e image Dockerfile, the owner's
`kubeclaw-local` scripts as prior art).

## 2. Facts (base `b73bba2e`)

- A first install is about 17 manual actions (INSTALL steps 1-12 plus admin CLI calls): build and push two images, edit the
  overlay's `images:`, possibly patch ten Service-CIDR literals, three hand-made Secrets (Postgres, broker credentials, the
  keyring from `kubeclaw-broker init-keyring`), a full `broker-catalog` JSON in an overlay patch with a broker-egress clause,
  `KUBECLAW_MODEL`, replace e2e OIDC values, apply, wait, port-forward Postgres and run a HOST-built `kubeclaw-store seed`,
  port-forward 9002 and `kubeclaw-admin login`, register a channel type and instance, create and link a user, run an adapter.
- No published images; `scripts/release.sh` publishes only the conformance kits. No Helm chart for core. The base needs
  Cilium (CiliumNetworkPolicy).
- The production images contain only `kubeclaw-broker` and `kubeclaw-coordinator` + `kubeclaw-exec`; `kubeclaw-admin` and
  `kubeclaw-store` are host binaries.
- `e2e/images.Dockerfile` has a target per image (broker, coordinator, fake-llm, channel-*); `e2e/build-images.sh --load
  <profile>` builds and loads them into minikube.
- A no-key trial is possible with `reference/fake-llm` answering `/anthropic/v1/messages` (echo or scripted replies).
- Core has no browser UI and no local-session channel scheme; `reference/channel-http` is an unverified (`verification:
  none`) HTTP adapter (`POST /message`); kc-http-channel (out of tree) has a browser UI with local users (`adapter_attested`).
- The owner's private `kubeclaw-local` scripts automates the whole flow on minikube but hard-codes host paths, needs sudo
  and host-built binaries, and runs the adapter on the host.

## 3. Decision log

| # | Question | Options | Chosen | Why | Conf. |
|---|---|---|---|---|---|
| Q1 | Shape of the one-command path | (a) scripts that install onto minikube from source; (b) a Helm chart; (c) docs only | (a) `scripts/quickstart/up.sh` plus `chat.sh`, `status.sh`, `down.sh`. The scenario names a chart: this cycle does NOT deliver one, because a chart is only useful with published images and publication is the owner's release decision; the committed `deploy/overlays/quickstart` is the packaged substitute, and the scenario stays "partial" with "no Helm chart, no published images" as the stated unmet part (Q11) | One command without a registry is what can be delivered without an outward-facing action | high |
| Q2 | Cluster target | (a) its own minikube profile; (b) any kube context | (a) only: profile `kubeclaw-quickstart` (docker driver, `--cni=cilium`, default Service CIDR so the base's literals hold), created if missing, reused if it exists and carries the quickstart label (`minikube profile list` + a marker ConfigMap); any other existing install is refused. `--context`/existing clusters/registries are deferred (F5) | One target, testable, no registry push | high |
| Q3 | Images | | Five images built from source with the release cargo profile and tagged with a CONTENT tag `qs-<12 hex>` = a hash of `git rev-parse HEAD` plus the diff of the tracked working tree (so a rebuilt image gets a new tag and pods roll): `broker`, `coordinator`, `fake-llm` (targets of `e2e/images.Dockerfile`), a NEW `operator` target in `e2e/images.Dockerfile` (Q5), and `channel-http` from `reference/channel-http/Dockerfile`. Loaded with `minikube image load` (new tags only, so no same-tag reload problem); the overlay's `images:` are rendered with these tags; old `qs-*` tags are removed from the node after a successful rollout. First build time is measured and documented, not assumed | Rebuilds roll; no registry | medium |
| Q4 | Secrets | | State dir `~/.kubeclaw-quickstart/` (0700, files 0600): Postgres password (random) and the `database-url` built from it (the `postgres-credentials` Secret keys exactly as INSTALL step 4 documents); keyring generated ONCE with `docker create <broker image> init-keyring /tmp/k.json` + `docker start -a` + `docker cp` (no sudo, no bind mount), skipped when the `broker-signing-key` Secret already exists (regenerating would invalidate issued tokens); admin password random, stored 0600, never printed in full by default (`status.sh --show-admin-password` prints it); `ANTHROPIC_API_KEY` read from the environment, written only into the `broker-credentials` Secret. Secrets are applied with `kubectl create secret --dry-run=client -o yaml | kubectl apply -f -` | No hand-made Secrets; nothing secret in the repo, argv or logs | high |
| Q5 | Bootstrap | (a) host-driven one-shot pod of an operator image; (b) host binaries; (c) Jobs writing Secrets | (a): the `operator` image (alpine base, static musl `kubeclaw-admin` and `kubeclaw-store`, plus `/usr/local/bin/quickstart-bootstrap.sh`) runs ONCE per `up.sh` as `kubectl run qs-bootstrap --rm -i --restart=Never` with labels `kubeclaw.io/postgres-client: "true"` and `kubeclaw.io/admin-client: "true"` (the base's `postgres-ingress` and admin-listener ingress policies admit exactly these), env `DATABASE_URL` from the `postgres-credentials` Secret (`--overrides` with a secretKeyRef, not argv), and the admin password on STDIN. Order inside the script: wait for Postgres; `kubeclaw-store seed --if-missing --admin-password-stdin` (it applies migrations; the coordinator also migrates at start and sqlx's migrator takes a Postgres advisory lock, so the two cannot race — verified by a test, T2); poll `kubeclaw-admin login --password-stdin` against `http://coordinator:9002` until the coordinator is ready; then idempotent registration (channel type `http` with `verification: none`, role `qs-chat`, instance `quickstart` with a freshly minted credential only when the instance does not exist yet, user `me`, `link-identity --provider channel:quickstart --subject me --username me`, binding `me`->`qs-chat`); the ONLY stdout line the script prints on success is `CHANNEL_CREDENTIAL=<hex>` when one was minted. `up.sh` captures it from the attach stream and creates the `quickstart-channel-credential` Secret from the host; the pod is deleted (`--rm`), so the credential exists only in the Secret and the state dir. No Job, no ServiceAccount, no in-cluster Secret writer | Feasible with the shipped NetworkPolicies; no host binaries; credential never in argv or retained logs | medium |
| Q6 | Model | | Demo mode (no `ANTHROPIC_API_KEY`): in-cluster `fake-llm`, the `anthropic` catalog entry points at it, model id fixed to the fake's (`claude-3-5-sonnet-fake`), printed loudly by `up.sh` and `status.sh`. Real mode: `ANTHROPIC_API_KEY` set AND `--model <id>` REQUIRED (no default id in the script); the `anthropic` catalog entry for `api.anthropic.com` (INSTALL's documented entry), `KUBECLAW_MODEL=<id>`, and an additive NetworkPolicy `quickstart-broker-egress-https` admitting broker egress to `0.0.0.0/0` port 443 except the cluster's pod and Service CIDRs — a plain NetworkPolicy (no FQDN/L7, so it works with the Cilium kernel shim); the broker's catalog allow-list remains the real gate on which hosts are proxied, which the docs state | Works without manual JSON or IP lookups; honest about the weaker network pin | medium |
| Q7 | Chat surface | | `reference/channel-http` in-cluster (Deployment + ClusterIP Service), labels `kubeclaw.io/workload: "true"`, `kubeclaw.io/tier: t1` (the T1 egress policy keys on them), env `KUBECLAW_COORDINATOR_ADDR`, `KUBECLAW_BLOB_BASE_URL`, `KUBECLAW_CHANNEL_INSTANCE_ID=quickstart`, `KUBECLAW_CHANNEL_CREDENTIAL_FILE` (mounted from `quickstart-channel-credential`). Security property, stated exactly: in-cluster only the coordinator may reach the adapter (the stock T1 ingress), and the operator reaches it through `kubectl port-forward` bound to 127.0.0.1 while `chat.sh` runs; any process of any user on that host can post as `me` through the forwarded port during that time, so the quick start is for a single-user host. `me` holds only `qs-chat` (no admin grant; no tools by default; the docs show how to grant tools). `chat.sh "text"` sends one message and prints the reply; with no argument it reads lines interactively. The browser UI (kc-http-channel local mode) is documented as the next step (F2) | Single user, no external service, no new auth scheme, honest exposure statement | medium |
| Q8 | Overlay | | Committed `deploy/overlays/quickstart`: the production overlay plus components `deploy/components/quickstart-demo` (fake-llm Deployment/Service, catalog entry pointing at it, its egress), `quickstart-real` (catalog entry for api.anthropic.com, `quickstart-broker-egress-https`), and `quickstart-channel` (channel-http). `up.sh` writes a small generated `kustomization.yaml` in the state dir that references the committed overlay and the one mode component and sets `images:` tags and `KUBECLAW_MODEL`; e2e OIDC env values are removed by the overlay | Reviewable, render-testable | high |
| Q9 | Lifecycle | | `up.sh` idempotent (re-run: rebuild when the content tag changed, re-apply, the bootstrap pod re-runs harmlessly); `status.sh` (deployments ready, mode, coordinator `/readyz`, how to chat); `down.sh` deletes the `kubeclaw-quickstart` profile (only that profile, after checking the marker), keeps the state dir unless `--purge` | Safe re-runs; nothing destroyed outside the profile | high |
| Q10 | Host requirements | | docker, minikube, kubectl with `replacements:` (checked); no sudo (keyring via `docker cp`; the Cilium kernel shim `e2e/cilium-kernel-compat.sh` runs through `minikube ssh`, applied when the node kernel needs it, as kubeclaw-local does); profile resources default 4 CPU / 8 GB, overridable (`--cpus`, `--memory`), with the measured idle footprint documented after implementation | Honest prerequisites | medium |
| Q11 | Docs | | INSTALL: new "Quick start on minikube (one command)" section before the manual path, with the exposure statement of Q7, demo vs real mode, what it does not do (chart, published images, other clusters, browser UI); README quick start points to it; scenario-gaps row updated: still partial, unmet "no Helm chart or published images" | Honest status | high |
| Q12 | Testing | | Unit: `scripts/tests/quickstart_test.sh` (stub `minikube`/`kubectl`/`docker` on PATH, as `harness_safety.rs` and `postgres_backup_test.sh` do): argument parsing (`--model` required with a key), content-tag computation, keyring skipped when the Secret exists, refusal of a foreign profile, `down.sh` only touching the quickstart profile, no secret in any stubbed command's argv. Render (Rust, cluster-free, like `e2e/tests/install_render.rs`): `deploy/overlays/quickstart` with each mode component renders; no `REGISTRY/` placeholders, no e2e OIDC values; the channel-http pod has the T1 labels and env; the real-mode egress policy excludes the cluster CIDRs. Integration (docker, like `postgres_backup_test.sh`): the operator image's `quickstart-bootstrap.sh` against a Postgres container and a coordinator container (`KUBECLAW_JOB_RUNNER=none`, as `tests/startup_modes.rs` runs it): seed + register succeed, a second run is a no-op that prints no new credential, the migration advisory lock prevents a race when coordinator and seed start together. e2e: `e2e/tests/quickstart.rs`, `#[ignore]` by default and run explicitly (`KUBECLAW_E2E_QUICKSTART=1`) because it builds five images and creates its own profile: `up.sh` in demo mode, `chat.sh "hello"` returns the fake reply, `status.sh` healthy, re-run `up.sh` is a no-op, `down.sh` removes the profile; it is run in this cycle and listed in docs/DOC-TESTS.md / the gate notes as a manual test for changes under `scripts/quickstart/**` and `deploy/**/quickstart*` | Three levels; the expensive e2e is explicit | medium |
| Q13 | Deferred | | F1 Helm chart and published multi-arch images (owner's release decision); F2 browser UI install; F3 non-default Service CIDRs; F4 kind/k3s; F5 existing clusters (`--context`) and registries | YAGNI | high |

## 4. Design summary

`scripts/quickstart/up.sh` creates (or reuses) the `kubeclaw-quickstart` minikube profile, builds five images from source
(broker, coordinator, operator, fake-llm, channel-http) with content tags, generates the secrets into `~/.kubeclaw-quickstart`,
renders `deploy/overlays/quickstart` with the demo or real-model component, applies it, runs one host-driven bootstrap pod
of the operator image (seed, then registration), stores the channel credential as a Secret from the host, and prints how to
chat. `chat.sh` talks to the in-cluster channel-http adapter through a port-forward as the
single user `me`. Nothing is published, nothing uses host-built binaries, and INSTALL's production path is unchanged.

## 5. Implementation notes

Binding notes from the round-2 review:
- The bootstrap script reads the admin password from stdin ONCE into a variable and feeds it to `kubeclaw-store seed
  --admin-password-stdin` and `kubeclaw-admin login --password-stdin` separately; it exports `KUBECLAW_ADMIN_TOKEN` (never
  `--token`, which would put it in argv) and `KUBECLAW_ADMIN_URL=http://coordinator:9002`.
- Every command's stdout except the final `CHANNEL_CREDENTIAL=<hex>` line goes to stderr; `up.sh` parses that line by its
  prefix (kubectl attach may interleave its own messages). `channel-instance put` prints the credential only on create (201).
- channel-http also needs `KUBECLAW_CHANNEL_TYPE=http` and a non-loopback `KUBECLAW_HTTP_BIND`; the credential Secret mount
  must be readable by the nonroot user (defaultMode 0440 with fsGroup 65532, as the base does for the keyring).
- The real-mode egress policy reuses the base's cluster CIDR literals (`10.244.0.0/16`, `10.96.0.0/12`) as exceptions; the
  `broker-catalog` ConfigMap is a single JSON string, so each mode component REPLACES `catalog.json` in full (restating the
  `kubeclaw-gateway` entry), as INSTALL documents.
- The operator image pins a minimal package set and runs as a non-root user; `kubectl run --overrides` replaces the pod
  spec, so the override JSON sets `securityContext` and `resources` explicitly.
- The content tag hashes HEAD, the tracked diff and untracked non-ignored files.
- The unit test's argv check covers the `kubectl run --overrides` JSON (a secretKeyRef is fine; the password must never appear).

### T1 results (operator image, bootstrap script, overlay)

- **Images** (`e2e` cargo profile, the build cache `e2e/build-images.sh` shares; the release profile is larger): `operator` 33.2 MB
  (alpine 3.20, `kubeclaw-admin` 8.1 MB + `kubeclaw-store` 7.0 MB static musl, the script), `coordinator` 75.2 MB, `broker` 30.9 MB.
  The `operator` stage adds `-p kubeclaw-store` to the musl builder's cargo invocation (`kubeclaw-admin` is a bin of
  `kubeclaw-coordinator`, already built). `e2e/build-images.sh` is NOT changed: its image list feeds `--load`, `--list-images` and
  the gate's image checks, so adding the operator would change e2e behaviour; up.sh builds it with `docker build --target operator`.
- **qs-chat grants: none (an empty permission set).** A plain chat turn needs a registered channel type, an instance and a linked
  identity, and no role or binding (docs/INSTALL.md "Running outside Kubernetes", the paragraph after the `curl` example; the one
  refusal, `not permitted: this identity has no access on this channel`, concerns UNLINKED senders and quota buckets). `llm:messages`
  is the workload gateway's resource and `llm:chat`, `invoke tool:*` and `admin:*` are separate grants, so none belongs here. The
  role exists so a later `role put qs-chat` (a tool grant) needs no new binding; the script never overwrites an existing role. The
  bootstrap integration test asserts the role holds no `verb`.
- **Catalogs.** The demo `anthropic` entry has NO `credential_ref` (deviation from the prior-art overlay, which pointed at an
  `anthropic-fake-key` Secret key): a passthrough Host entry needs no token or key (`CatalogEntry::auth_required`), so demo mode
  needs no broker-credentials Secret at all. Real mode is INSTALL section 8's entry verbatim.
- **OIDC values** are removed from the coordinator by a strategic-merge `$patch: delete` on the four env entries
  (`KUBECLAW_OIDC_ISSUER`, `KUBECLAW_OIDC_AUDIENCE`, `KUBECLAW_BROKER_OIDC_JWKS_URL`, `KUBECLAW_ADMIN_OIDC_AUDIENCE`) in
  `deploy/overlays/quickstart/coordinator-no-oidc-patch.yaml`.
- **What up.sh's generated kustomization (T2) must contain**, proven by the render tests (`quickstart_*` in
  `e2e/tests/install_render.rs`): `resources: [overlay]`, `components: [one mode component]`, `images:` for ALL FOUR names
  `REGISTRY/{kubeclaw-broker,kubeclaw-coordinator,fake-llm,channel-http}`, and the production overlay's coordinator-image ->
  `KUBECLAW_WORKSPACE_INIT_IMAGE` replacement REPEATED (kustomize runs replacements after `images:` within one kustomization, but the
  production overlay's already ran on the placeholder), plus in real mode a `KUBECLAW_MODEL` patch. Overlay and components are fixed to
  the namespace `kubeclaw` (the catalogs restate hosts for it). kustomize rejects an absolute directory in `resources:`: use a
  relative path from the generated directory.
- **Credential Secret ordering.** `quickstart-channel-credential` (key `credential`) is NOT optional: the channel-http pod waits in
  ContainerCreating until up.sh creates the Secret (kubelet retries the mount; `kubectl delete pod -l app=channel-http` skips its
  back-off). `optional: true` would start the container at once, find no file and crash-loop with a back-off of up to five minutes.
- **Fake-llm** is a Deployment with its own deny-all egress policy and an additive `quickstart-broker-egress-fake-llm` clause for the
  broker (a separate NetworkPolicy, not a JSON patch of `broker-egress`). The channel adapter's unused channel-type `image` is a
  `registry.invalid/...@sha256:000...` placeholder (shape-checked only; the coordinator starts no adapter pods).
- **Integration test** `scripts/tests/quickstart_bootstrap_test.sh` (docker; ~35 s with a warm build cache, the three images are
  built by it) is not a `ci.sh` job: `backup-scripts` runs only the Postgres backup test, and this one compiles the musl workspace. Its
  password checks: `docker inspect`, a `/proc/*/cmdline` sampler with a positive control, and the script text. The sampler is
  statistical (a very short process can be missed); the structural guarantee is that the script has no argv password flag at all.

- **INSTALL step 3** gained three rows (the channel pod's DNS literal and the two `except` CIDRs of `quickstart-real`) and says
  "thirteen places": `docs_install_b2` pins every CIDR literal under `deploy/components` to a row (the test's needle changed with it).

### T2 results (host scripts)

- **Files.** `scripts/quickstart/{lib,up,chat,status,down}.sh`; unit test `scripts/tests/quickstart_test.sh` (stub minikube, kubectl,
  docker, curl; real git in a scratch repository; the real `kubectl kustomize`, offline, renders the generated kustomization). It
  runs in seconds and is part of `scripts/ci.sh docs`.
- **Ownership marker.** Two signals, either suffices: the state-dir file `profile.marker` (`profile=kubeclaw-quickstart`), written by
  up.sh BEFORE `minikube start` when it creates the profile (removed again if the profile does not exist after a failed start), or the
  cluster ConfigMap `kubeclaw-quickstart` labelled `kubeclaw.io/quickstart=true` (read-only `kubectl get`), which re-adopts a profile
  after the state dir was lost. The file works while the cluster is stopped. A profile with neither is refused by up.sh, down.sh and
  status.sh before any change. down.sh removes the marker with the profile.
- **`--model`.** With `ANTHROPIC_API_KEY` set, `--model` is required (exit 2). Without a key, `--model` is REFUSED (exit 2) rather than
  ignored. An empty key counts as unset. Model ids are limited to `[A-Za-z0-9._:/-]`.
- **Cargo profile.** `release` by default (the Dockerfile default); `KUBECLAW_QUICKSTART_CARGO_PROFILE=e2e` reuses the e2e build cache.
  The profile is part of the content tag. `docker build --provenance=false --sbom=false` as `e2e/build-images.sh` does, so buildx is a prerequisite.
- **Names.** Images are `kubeclaw-qs/{broker,coordinator,operator,fake-llm,channel-http}:qs-<12 hex>` (never an e2e image name);
  `minikube start --driver=docker --container-runtime=docker --cni=cilium --keep-context` (same runtime as the harness; the shared
  current-context is never switched). The generated kustomization lives in `<state>/kustomize/` with relative paths to the repo.
- **Secrets.** postgres-credentials and broker-signing-key are created once and never rotated (kept when they exist); the Postgres
  password is not stored in the state dir. `broker-credentials` is mounted unconditionally by the base, so demo mode applies an empty one.
  `quickstart-channel-credential` is also kept in `<state>/channel-credential` (0600) so a crash between instance creation and Secret
  creation is recoverable.
- **Kernel shim.** `KUBECLAW_E2E_PROFILE=kubeclaw-quickstart e2e/cilium-kernel-compat.sh` runs after Cilium is ready (it probes the node
  through `minikube ssh` and is a no-op when the kernel has the CT target; no host sudo).
- **Not measured:** the idle footprint.

### T3 results (real run, e2e, docs)

- **Timings** (coordinator session, release profile, profile 4 CPU / 8 GB default): the first cold `up.sh` with an empty docker build
  cache for these targets spent about 19 minutes before reaching the rollout wait (the image builds dominate); a re-run with cached images
  completed in 174 s from a deleted profile (`down.sh --purge`, then `up.sh`).
- **First real chat** in demo mode answered `echo: hello from the quick start`.
- **Bugs found by the real run, both fixed:** (1) `3a5945b3`: `database-url` needs the fully qualified Postgres Service name, because
  the coordinator pod's DNS has no search domains; INSTALL step 5 had the same bug and was corrected. (2) `312440cb`: the mode
  component's objects landed in `default` because the overlay's namespace did not reach the component, and `chat.sh` exited 0 on a
  failed turn.
- **e2e** `e2e/tests/quickstart.rs`: `#[ignore]` and env-gated (`KUBECLAW_E2E_QUICKSTART=1`), no cluster client of its own, never the
  `kubeclaw-e2e` profile; refuses to run when a `kubeclaw-quickstart` profile exists (it deletes it at the end). Listed in
  `e2e/gate/no-cluster.txt` for the bookkeeping tests only (the gate runs 0 tests from it).



### Review fixes

Findings of the spec review and the quality review, fixed on `feat/selfhost-first-run` (each with a stub or render test):

- **A. Ownership fails closed.** `qs_profile_exists` no longer swallows a failed `minikube profile list`; the scripts die with minikube's message.
- **B. Mode switch.** When the mode differs from the cluster's marker (or the state file), `up.sh` deletes the previous mode's objects by name,
  pinned context, before the apply: demo to real removes `fake-llm`, its Service and its three NetworkPolicies; real to demo removes
  `quickstart-broker-egress-https`. (Refusing and pointing at `down.sh` was the alternative; deleting keeps the data.)
- **C. Demo warning.** `up.sh` ends a demo run with a separate `WARNING: DEMO MODE` line on stderr.
- **D. `--purge` guard.** `qs_state_init` writes `.kubeclaw-quickstart-state`; `down.sh --purge` canonicalises the path, refuses `/`, `$HOME`,
  any parent of `$HOME` and a directory without the sentinel, and decides before it deletes the profile. State dirs from before the sentinel
  existed are refused (delete them by hand).
- **E. Credential loss.** The bootstrap prints `CHANNEL_CREDENTIAL=` the moment the instance is minted and validated, before the user,
  identity and binding steps. `up.sh` runs the pod without `--rm`, parses the credential (attach output, else `kubectl logs qs-bootstrap` when
  the pod exists), stores it (state file and Secret) before it looks at the exit status, then deletes the pod. The docker test injects a failure
  after the mint and checks the line is on stdout.
- **F. `secret_exists`** treats only NotFound as absent; any other error dies.
- **G. Bootstrap `present()`** returns 1 only for the admin API's not-found (kubeclaw-admin exits 1 for every failure, so stderr is read:
  `not found: ...` or `404 Not Found`); anything else dies, so an existing role is never re-put. Tested with stub `kubeclaw-admin`/`kubeclaw-store` on the host.
- **H. `status.sh`** uses a non-fatal port-forward (`qs_port_forward_try`), keeps its stderr and still prints the report (exit 1).
- **I, Q. `chat.sh`** has no `--fail-with-body`: it appends `-w '\n%{http_code}'` and shows status and body on non-2xx; the message text reaches python on stdin.
- **J. Prerequisites:** the require message is generic, `up.sh` requires python3 where `relpath` falls back to it, INSTALL lists curl and python3.
- **K. Real-mode egress** excepts `169.254.0.0/16`, `100.64.0.0/10`, `10.0.0.0/8`, `172.16.0.0/12` and `192.168.0.0/16` as well; the pod and Service
  CIDR literals stay explicit (INSTALL step 3 rows moved to lines 27 and 28; the count stays thirteen).
- **L.** `quickstart-fake-llm-ingress`: only `app: broker` on 8080.
- **M.** `KUBECLAW_MODEL` is quoted in the generated YAML (`--model true` stays a string).
- **N.** The e2e test runs the scripts with a temporary `KUBECLAW_QUICKSTART_HOME` and `timeout -k 30`, with a drop guard that runs `down.sh` once it has started creating the profile.
- **O, S.** The unit test tracks stub PIDs instead of `pkill -f`, polls (bounded) instead of `sleep 0.3`, and avoids GNU `stat -c`.
- **P.** `up.sh` traps HUP; its exit cleanup removes the `qs-keyring-$$` container and the tmp dir.
- **R.** `git diff --no-ext-diff --no-color HEAD`; a failed `git rev-parse` is fatal; the kustomize probe dir is removed on every exit; the bootstrap
  initialises `ADMIN_PASSWORD=` before `read`; the seed retry loop retries connection errors only and stops with the message on any other.
- **T.** When `broker-credentials` changes on a re-run (a new key, or demo and real swapped), `up.sh` runs `rollout restart deployment/broker` after the apply.
- **U.** INSTALL troubleshooting states that a lost state dir with a surviving cluster cannot be recovered by the quick start (`down.sh --purge`,
  then `up.sh`); a reset command for the admin password and channel credential is a follow-up, not built.
- **Skipped (quality 20):** no `requests`/`limits` on the quick start's pods; this matches the base manifests.
- **Re-review fixes (2026-12-01).** The broker restart after a changed `broker-credentials` is persisted as `$QS_STATE/broker-restart-pending` (written before the Secret changes, removed after the restart and its rollout succeed); the `qs-bootstrap` pod is deleted by the exit trap; the mode switch always deletes the non-current mode's objects; `TRANSIENT_RE` knows Postgres restart messages. Verified 2026-12-01: `MINIKUBE_HOME=<fresh dir> minikube profile list -o json` prints `{"invalid":[],"valid":[]}` with exit 0 on this host's minikube.
