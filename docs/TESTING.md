# Testing

KubeClaw has three test levels:

- **Unit** — individual functions/classes with dependencies stubbed. Fast,
  no cluster.
- **Integration** — multiple components against real collaborators in-process
  (SQLite, fakes, `helm template`). No cluster.
- **End-to-end (e2e)** — the full system on a real Kubernetes cluster
  (minikube), exercised through its outermost interfaces (HTTP channel, IPC).

## Unit + integration

```bash
npm test            # vitest run — unit + integration suites
npm run test:watch  # watch mode
```

Unit/integration suites live next to the code as `*.test.ts` and
`*.integration.test.ts`. They require no cluster.

> The `container/agent-runner/` subpackage has its **own** `node_modules`.
> If its `*.test.ts` files fail to import (`Cannot find package
'@mariozechner/pi-agent-core'`), run `npm install` inside
> `container/agent-runner/` (or symlink that nested `node_modules` into your
> worktree).

## End-to-end (minikube)

The e2e suites run against a real cluster via:

```bash
npm run test:e2e -- e2e/<file>.test.ts
```

`e2e/global-setup.ts` runs once per invocation and:

1. Ensures minikube is up and `kubectl` points at it.
2. Builds the container images into the **minikube** Docker daemon (see below).
3. Ensures cert-manager is installed (needed by `credentialInjection`).
4. Installs a baseline `kubeclaw` release into the `kubeclaw` namespace —
   **unless** one already exists (it reuses the live release) or
   `KUBECLAW_SKIP_HELM_INSTALL=true` is set.

Most suites that need their own isolated cluster use the per-namespace helper
`e2e/lib/per-test-cluster.ts` (`setupTestCluster`), which installs a release in
its own namespace and tears it down afterward.

### Images and rebuilds

e2e pods use locally-built images in the minikube daemon (`pullPolicy: Never`,
tag `latest`). Build them with:

```bash
eval "$(minikube docker-env)"
./container/build.sh --all      # kubeclaw-agent, -orchestrator, -mock-llm (:latest)
```

`global-setup` rebuilds the **orchestrator** image automatically when anything
under `src/` (or `package*.json` / `tsconfig.json` / `Dockerfile`) is newer than
the existing image — so a source change is never silently tested against a stale
image. The `agent` and `mock-llm` images are built only if absent.

The repo ships a `.dockerignore` so `docker build` works from a git worktree
(without it the worktree's symlinked `node_modules` breaks `COPY . .`).

### e2e environment variables

| Variable                          | Effect                                                                                                          |
| --------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| `KC_E2E_REBUILD=1`                | Force `global-setup` to rebuild the orchestrator image even if it looks up to date.                             |
| `KC_E2E_SKIP_BUILD=1`             | Skip per-suite image builds/tagging; use whatever is already in the daemon.                                     |
| `KUBECLAW_SKIP_HELM_INSTALL=true` | `global-setup` does **not** install the baseline `kubeclaw` release; the calling suite manages its own install. |
| `KUBECLAW_MINIKUBE_PROFILE`       | Use a non-default minikube profile for `docker-env`.                                                            |

## Alerts and dashboards (Helm)

Three plain shell scripts under `tests/` cover the Prometheus alerting rules
and Grafana dashboards shipped by the Helm chart. They aren't vitest suites —
run them directly or via the npm scripts below.

```bash
npm run test:alerts      # tests/helm/alerts.test.sh
npm run test:dashboards  # tests/helm/dashboards.test.sh
npm run test:helm        # both of the above
npm run test:alerts:e2e  # tests/e2e/alerts-fire.test.sh
```

- **`test:alerts`** (`tests/helm/alerts.test.sh`) — `helm template` renders
  the chart's `PrometheusRule`, validated with `promtool check rules` and
  `kubeconform` when those are installed (skipped otherwise). No cluster.
  Requires `helm`, `python3` (with PyYAML). Seconds to run.
- **`test:dashboards`** (`tests/helm/dashboards.test.sh`) — `helm template`
  renders the Grafana dashboard ConfigMaps and checks the embedded JSON is
  valid with the expected panel count. No cluster. Requires `helm`, `python3`
  (with PyYAML). Seconds to run.
- **`test:alerts:e2e`** (`tests/e2e/alerts-fire.test.sh`) — spins up a
  **`kind`** cluster (separate from the minikube cluster the rest of e2e
  uses), installs kube-prometheus-stack plus the kubeclaw chart, pushes a
  synthetic metric, and verifies the `KubeclawGroupQueueSaturated` alert
  actually fires. Requires `kind`, `helm`, `kubectl`, `jq`. ~5-8 minutes;
  tears down the `kind` cluster on exit.

## Credential-injection e2e (sidecar vs istio)

The credential broker, its RBAC, and the Istio egress substrate moved to the
`kubeclaw-infra` repo, which deploys as a separate Helm release sharing this
chart's namespace. Core still owns and renders the Envoy sidecar (or the
istio-mode env rewriting) into its own channel and tool-job pods, and still
carries the `credentialInjection.mode` (`off` / `sidecar` / `istio`) value,
but core no longer runs the broker, so it no longer tests the broker's own
runtime behavior (header stamping, RBAC, the Istio egress gateway, or
Redis-ACL lifecycle) end to end — that suite now lives in `kubeclaw-infra`.

What core still tests, all of it static (no live cluster required):

- **`e2e/helm-channel-pod-llm-broker-env.test.ts`** — renders this chart for
  `credentialInjection.mode` = `off`, `sidecar`, and `istio` (plus
  `auditOnly=true`) and asserts the channel pod gets the right LLM env vars:
  operator-fallback sentinels + `http://` base URLs when injection is active,
  raw `secretKeyRef` vars when `mode=off`.
- **`src/credential-injection/sidecar-spec.test.ts`** and
  **`workload-env.test.ts`** — unit-test the sidecar container/volume specs
  and the workload's `HTTPS_PROXY`/`NO_PROXY` env, including a parity check
  (`execSync('helm template ...')`) that the Helm-rendered
  `kubeclaw.credentialSidecarEnv` and the TS `workloadEnvForSidecar` never
  drift apart.
- **`src/credential-config.test.ts`** — unit-tests parsing the
  `kubeclaw-credential-broker-config` ConfigMap that kubeclaw-infra publishes.

Run all of the above with `npm test` (no `test:e2e`, no cluster) except the
first, which needs `npm run test:e2e -- e2e/helm-channel-pod-llm-broker-env.test.ts`
(still cluster-free — it only shells out to `helm template`).

For the broker's own e2e suites (sidecar header-stamping against a live
upstream, Istio egress-gateway routing, per-group catalog credentials, and
Redis-ACL lifecycle), see `kubeclaw-infra`'s own test docs and its
`docs/CREDENTIAL_INJECTION.md` for what each mode does end to end.
