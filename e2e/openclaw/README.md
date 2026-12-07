# OpenClaw as a client of KubeClaw

`e2e/tests/openclaw_client.rs` runs the real [OpenClaw](https://docs.openclaw.ai) CLI against the e2e cluster. OpenClaw keeps its
own agent loop and model; when its model wants something executed it calls a tool that starts a KubeClaw agent run
(`POST /v1/agent-runs` with an API key). KubeClaw is the governed backend: grants, approvals, Jobs behind the broker, audit.

| File | What it is |
|---|---|
| `package.json`, `package-lock.json` | OpenClaw, pinned (`2026.12.2`). Installed here, never globally. |
| `plugin/` | The OpenClaw tool plugin `kubeclaw-runs`: `kubeclaw_run` (start a run and follow it to the end; it first checks the profile against `GET /v1/agent-profiles` and logs a clear message when the key may not use it) and `kubeclaw_run_status`. Reads `KUBECLAW_URL` and `KUBECLAW_API_KEY` from the environment. Hand-written ESM in `dist/index.js`; `openclaw.plugin.json` is generated from it. |
| `model-shim.mjs` | OpenClaw's model for the tests: forwards to the cluster's fake-llm (directly, or through the broker with a token) after removing OpenClaw's message envelope, so a prompt is the model's script (`CALL_TOOL:kubeclaw_run:{...}`). Logs the tool names OpenClaw offered. |
| `Dockerfile`, `build-image.sh`, `k8s/openclaw-client.yaml` | The image and manifests of the confined-pod test. |

## Run

    cd e2e/openclaw && npm ci          # about 660 MB; npm does not run OpenClaw's install scripts, and none are needed
    ./build-image.sh kubeclaw-e2e      # only for the confined-pod test: builds kubeclaw-e2e-openclaw:e2e and loads it into the profile
    cd e2e && KUBECLAW_E2E_PROFILE=kubeclaw-e2e cargo test --test openclaw_client -- --ignored --test-threads=1

Both tests are `#[ignore]`d, so the gate compiles them and does not run them: they need the npm registry, node 24.22.1+ and (the
second) Docker Hub for `node:26-slim`. They take about 80 s and 105 s. On the host, OpenClaw runs with a temporary `HOME`; a
developer's own OpenClaw install is not read or written.

## What the host test proves (`openclaw_keeps_its_loop_...`)

1. OpenClaw's own turn works against its model, and its local execution tools are denied in its config.
2. `kubeclaw_run` from OpenClaw's model becomes an API-started run; the tool is a Job; the output returns through OpenClaw's loop.
   The run belongs to the key's user and the tool call is audited under it. The model is never shown the key or the backend URL.
3. A gated tool does not exist for a run that did not ask for approvals.
4. With `approvals: true` the run parks while OpenClaw's turn waits on its tool call. OpenClaw's key cannot read `/v1/approvals`
   (403); the owner's approvals key approves, the run resumes, OpenClaw's user gets the output.
5. Denied by the owner: the model is told the user declined; no Job ran.
6. The operator revokes OpenClaw's key: the next call is refused with 401 and starts nothing.

In this test OpenClaw is only asked to stay inside KubeClaw: a few of its local tools are denied in its own configuration, and
the process has the host's network. The next test is the one that enforces it.

## Confined pod (`a_confined_openclaw_pod_...`)

`k8s/openclaw-client.yaml` runs OpenClaw where the cluster, not OpenClaw's configuration, decides what it can reach.

| Pod | May reach | Holds |
|---|---|---|
| `openclaw-client` (OpenClaw) | the coordinator's API listener (9002) and `openclaw-model` | its KubeClaw API key (a mounted file) |
| `openclaw-model` (`model-shim.mjs`) | the broker (8443); reachable only from `openclaw-client` | a broker token for the catalog entry `chat` |

Neither pod has DNS (addresses are ClusterIPs), a service account token, a writable root filesystem or any capability.

Why two pods: the broker serves its uncredentialed (passthrough) catalog entries to **any pod that can reach it, with no token**.
A pod allowed to reach the broker for its model could reach those upstreams too, so OpenClaw's pod is not allowed to reach the
broker at all. The test shows this on the control pod.

What the test proves:

1. From inside OpenClaw's pod, TCP to the broker, the model provider, the tool's upstream, cluster DNS, the Kubernetes API and a
   listener outside the cluster all time out; the KubeClaw API and its model pod are open. A control pod of the same image with no
   policy reaches every one of the denied targets, and the outside listener sees the control's connection and none from OpenClaw.
2. No other pod can connect to the model pod, and its broker token is refused (403) on a credentialed entry it does not name.
3. An OpenClaw turn in the pod (model through the broker) calls `kubeclaw_run`; the run's tool fetches from the upstream the pod
   itself cannot reach. The model was offered exactly `kubeclaw_run` and `kubeclaw_run_status` (every built-in tool is denied, and
   the list is read from what OpenClaw really sent).
4. With OpenClaw's own `exec` tool switched on for one turn, the tool runs (it reaches the KubeClaw API) and its requests to the
   broker, the upstream, DNS and outside fail, as does a write outside its scratch directories.

Limits: the model pod can still reach every passthrough entry of the broker catalog (it runs only the shim); OpenClaw's pod can
reach everything on the coordinator's API listener that its key is allowed (the key's grants are the boundary there); CPU and
process limits are not set; the policy is tested on Cilium, the e2e cluster's CNI.

## OpenClaw settings the test relies on

- `tools.toolSearch: false` and `tools.alsoAllow: ["kubeclaw_run", "kubeclaw_run_status"]`: by default plugin tools sit behind
  OpenClaw's tool search and are not offered to the model directly.
- `openclaw plugins install --link --force --accept-capabilities <plugin dir>`: a local plugin is not loaded until it is installed
  with its capabilities accepted.
- `openclaw agent exec --json --config <file>`: one embedded turn, no Gateway.

## Changing the plugin

    cd e2e/openclaw/plugin
    node ../node_modules/openclaw/openclaw.mjs plugins build --entry ./dist/index.js      # regenerates openclaw.plugin.json
    node ../node_modules/openclaw/openclaw.mjs plugins validate --entry ./dist/index.js
