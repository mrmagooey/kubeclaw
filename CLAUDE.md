# KubeClaw

Personal AI assistant. See [README.md](README.md) for philosophy and setup. See [docs/REQUIREMENTS.md](docs/REQUIREMENTS.md) for architecture decisions.

## Quick Context

Four-tier pod architecture: **Orchestrator** (high priv, only K8s API access, Redis), **Channel** (low priv, user I/O, owns LLM conversation directly against providers), **Capability** (low priv, long-lived features like memory/MCP), **Tool Job** (no priv, short-lived specialist tasks, external images + IPC sidecars). Orchestrator mediates discovery and authorization; channels then talk directly to capabilities and tool jobs.

## Key Files

| File                                | Purpose                                                    |
| ----------------------------------- | ---------------------------------------------------------- |
| `src/index.ts`                      | Orchestrator: state, pod lifecycle, discovery               |
| `src/k8s/ipc-redis.ts`              | Redis IPC watcher and task processing                      |
| `src/k8s/job-runner.ts`             | Manages pod lifecycles and tool job creation                |
| `proto/`                            | Four wire-contract packages (`channel`/`capability`/`manifest`/`credential` v1); `npm run proto:gen\|lint\|check`; see `docs/PROTOCOLS.md` |
| `src/ipc/validate.ts`               | Strict proto3-JSON validation of inbound channel-pod IPC; rejects unknown fields |
| `src/k8s/channel-deploy.ts`         | Deploys a channel instance's Deployment/Secret/Service/NetworkPolicy from its manifest image |
| `src/capabilities/builders/service.ts` | Builder for the generic `kind: 'service'` capability (replaces `rag`/`transcription`) |
| `src/config.ts`                     | Trigger pattern, paths, intervals                          |
| `src/task-scheduler.ts`             | Runs scheduled tasks                                       |
| `src/db.ts`                         | SQLite operations                                          |
| `src/specialists.ts`                | @mention parser; resolves mentions against the global catalog |
| `src/specialists/types.ts`          | GlobalSpecialist interface + validator + wire-format parser  |
| `src/specialists/catalog-loader.ts` | Channel-side: mounts kubeclaw-specialists ConfigMap, fs.watch reload |
| `src/specialists/reconciler.ts`     | Orchestrator-side: merge(Helm baseline, SQLite overrides) → ConfigMap |
| `src/skills/orchestrator/specialist-registry.ts` | Admin-shell IPC tools: register / edit / remove / list specialists |
| `src/credential-injection/`         | Mode flag (`sidecar`/`istio`/`off`) + Envoy sidecar spec for tool-job pods; the broker itself moved to the separate `kubeclaw-infra` repo/chart |
| `src/llm-client.ts`                 | The one channel-host module the orchestrator still uses directly (moved from `src/runtime/llm-client.ts`) |
| `src/tool-selection/`               | Tool Selection Agent: tiered tool discovery — catalog (tier 1) / library (tier 2) / open discovery (tier 3); `agent.ts` orchestrates tiers; `discovery.ts` runs the registry-search → draft → coherence → probe pipeline; `probe/` runs sandboxed one-shot probe jobs; `provenance.ts` + `sweep.ts` track and prune auto-acquired tools |
| `e2e/WRITING_E2E_TESTS.md`          | **Read before adding/changing an e2e test** — phase choice, timing, probes, isolation, teardown |
| `conformance/`                      | Published fixtures/scripts (`run-channel-conformance.sh`, `run-capability-conformance.sh`, fake-orchestrator, fake-llm) so any channel or capability repo can verify itself against core's fixtures |
| `groups/{name}/CLAUDE.md`           | Per-group memory (isolated)                                |
| `groups/{name}/skills/{slug}.md`    | Accepted learned skills (git-trackable markdown)           |

## Skills

| Skill               | When to Use                                                       |
| ------------------- | ----------------------------------------------------------------- |
| `/customize`        | Source-code changes: new channel TYPES, behavior, triggers        |
| `/debug`            | Container issues, logs, troubleshooting                           |
| `/qodo-pr-resolver` | Fetch and fix Qodo PR review issues interactively or in batch     |
| `/get-qodo-rules`   | Load org- and repo-level coding rules from Qodo before code tasks |

For installing an existing channel (Telegram, Slack, etc.), use the orchestrator admin shell — see `docs/INSTALLING_A_CHANNEL.md`.

## Development

Run commands directly—don't tell the user to run them.

```bash
npm run dev          # Run with hot reload
npm run build        # Compile TypeScript
./container/build.sh # Rebuild tool container
```

Service management:

```bash
# Check orchestrator status
kubectl get pods -n kubeclaw

# View logs
kubectl logs -f deployment/kubeclaw-orchestrator -n kubeclaw

# Restart orchestrator
kubectl rollout restart deployment/kubeclaw-orchestrator -n kubeclaw

# Stop orchestrator
kubectl scale deployment kubeclaw-orchestrator --replicas=0 -n kubeclaw

# Start orchestrator
kubectl scale deployment kubeclaw-orchestrator --replicas=1 -n kubeclaw
```

## Troubleshooting

Run `/debug` for guided troubleshooting. For quick checks:

```bash
# Orchestrator status
kubectl get pods -n kubeclaw

# Recent tool jobs
kubectl get jobs -n kubeclaw --sort-by=.metadata.creationTimestamp | tail -10

# Orchestrator errors
kubectl logs deployment/kubeclaw-orchestrator -n kubeclaw --tail=100 | grep -E '"level":5[0-9]|"level":4[0-9]'
```
