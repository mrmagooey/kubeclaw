# Live e2e suite — progress log

Tracks `npm run test:minikube-live` (52 files) run **one file at a time**, which
is the only mode that keeps the cluster alive (see "Why one at a time" below).

## Configuration

- Provider: OpenRouter, model **`z-ai/glm-5.3`** via gitignored `.env.test.local`.
- Cluster: minikube only. No second cluster.
- Command per file:
  `npx vitest run --config vitest.minikube-live.config.ts e2e/<file>`

## Why one at a time

The full 52-file run wedged minikube's etcd ~5 min in. The API server then
crash-looped (29 restarts) and `kubectl` returned connection-refused 1,178
times, while the tests kept running against a dead control plane and produced
18 failures that looked like product defects but were pure artifacts. A single
file keeps host load ~3 and leaves the cluster healthy.

## Model requirement

`openai/gpt-4o-mini` **cannot** run this suite: globalSetup's http-channel
bootstrap is LLM-driven and exhausts `MAX_TOOL_ROUNDS` (20) without creating
the channel — and the Job still exits 0 / reports `Complete`.

| model | bootstrap | result |
|---|---|---|
| `openai/gpt-4o-mini` | exhausts 20 rounds | globalSetup fails, 0/0 tests |
| `anthropic/claude-sonnet-4` | ok | 1/1 passed, 190.8s |
| `z-ai/glm-5.3` | ok | 1/1 passed, 184.9s |

## Results

| # | file | status | p/f/s | duration | note |
|---|---|---|---|---|---|
| 4 | `minikube-live-bash-echo` | PASS | 1/0/0 | 185s | validated glm-5.3 |
