# OpenClaw as a client of KubeClaw

`e2e/tests/openclaw_client.rs` runs the real [OpenClaw](https://docs.openclaw.ai) CLI against the e2e cluster. OpenClaw keeps its
own agent loop and model; when its model wants something executed it calls a tool that starts a KubeClaw agent run
(`POST /v1/agent-runs` with an API key). KubeClaw is the governed backend: grants, approvals, Jobs behind the broker, audit.

| File | What it is |
|---|---|
| `package.json`, `package-lock.json` | OpenClaw, pinned (`2026.12.2`). Installed here, never globally. |
| `plugin/` | The OpenClaw tool plugin `kubeclaw-runs`: `kubeclaw_run` (start a run and follow it to the end) and `kubeclaw_run_status`. Reads `KUBECLAW_URL` and `KUBECLAW_API_KEY` from the environment. Hand-written ESM in `dist/index.js`; `openclaw.plugin.json` is generated from it. |
| `model-shim.mjs` | OpenClaw's model for the test: forwards to the cluster's fake-llm after removing OpenClaw's message envelope, so a prompt is the model's script (`CALL_TOOL:kubeclaw_run:{...}`). |

## Run

    cd e2e/openclaw && npm ci          # about 660 MB; npm does not run OpenClaw's install scripts, and none are needed
    cd e2e && KUBECLAW_E2E_PROFILE=kubeclaw-e2e cargo test --test openclaw_client -- --ignored --test-threads=1

The test is `#[ignore]`d, so the gate compiles it and does not run it: it needs the npm registry and node 24.22.1+. It takes about
80 s. OpenClaw runs with a temporary `HOME`; a developer's own OpenClaw install is not read or written.

## What the test proves

1. OpenClaw's own turn works against its model, and its local execution tools are denied in its config.
2. `kubeclaw_run` from OpenClaw's model becomes an API-started run; the tool is a Job; the output returns through OpenClaw's loop.
   The run belongs to the key's user and the tool call is audited under it. The model is never shown the key or the backend URL.
3. A gated tool does not exist for a run that did not ask for approvals.
4. With `approvals: true` the run parks while OpenClaw's turn waits on its tool call. OpenClaw's key cannot read `/v1/approvals`
   (403); the owner's approvals key approves, the run resumes, OpenClaw's user gets the output.
5. Denied by the owner: the model is told the user declined; no Job ran.
6. The operator revokes OpenClaw's key: the next call is refused with 401 and starts nothing.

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
