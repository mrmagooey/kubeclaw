# Execution Modes

`kubeclaw-core` is orchestrator-only. Before the repo split, this binary
could also run as a channel pod (`KUBECLAW_MODE=channel`), loading a
compiled-in channel factory and running the agent loop in-process. That
host — the channel-pod runtime, `DirectLLMRunner`, the factory registry,
auto-registration via `onChatMetadata`, `jidToFolder` — left with the
channel host and now lives in `kubeclaw-channel-template` (vendored into
each `kubeclaw-channel-<type>` repo). `kubeclaw-core` no longer contains
that code and never runs with `KUBECLAW_MODE=channel` set for its own
process; core keeps no agent loop at all (see the CHANGELOG's
"Breaking changes" entry on `run_task`).

For channel-pod behavior (auto-registration, folder naming, in-process
agent execution, health port, etc.), see `kubeclaw-channel-template`'s own
docs — this file only covers the orchestrator, the mode `kubeclaw-core`
actually runs.

## Orchestrator mode

Entry point: `src/index.ts`. This is the only mode this binary runs; the
`KUBECLAW_MODE` environment variable still exists (`src/config.ts`,
default `'orchestrator'`) for wire/env-var compatibility with the deployed
channel pods, but core's own process only ever executes the orchestrator
path.

The orchestrator:

- Maintains a registry of explicitly registered groups (`groups/{name}/` folders) in SQLite.
- Spawns **Kubernetes Jobs** for tool execution via `src/k8s/job-runner.ts`. Each job runs an isolated container with IPC sidecars.
- Deploys channel instances from their registered image manifests (`src/k8s/channel-deploy.ts`) — see [docs/INSTALLING_A_CHANNEL.md](INSTALLING_A_CHANNEL.md).
- Dispatches scheduled tasks to the owning channel pod via the `run_task` control command (`src/task-scheduler.ts`) — the channel pod runs the prompt through its own agent loop and reports back; the orchestrator does not run the task itself.
- Groups must be registered manually, typically through a command sent in the main group (e.g. via `register_group` IPC), or auto-registered by the channel pod on first `onChatMetadata` (that auto-registration logic runs in the channel pod, not here).
- Redis is required for IPC between the orchestrator, channel pods, and tool jobs.

### Group registration in orchestrator mode

1. A user in the main group sends a `register_group` command (or equivalent tool call from the agent), or a channel pod auto-registers a new chat on first contact.
2. The IPC watcher in `src/k8s/ipc-redis.ts` calls `registerGroup(jid, group)`.
3. The group is persisted to SQLite and its folder is created under `groups/`.
4. Future messages from that JID are picked up by the owning channel pod.

### Redis IPC the orchestrator sends/receives

- `kubeclaw:messages:{groupFolder}` — scheduled messages and other output routed to a channel pod.
- `kubeclaw:control:{channelName}` — `reload`, `capabilities_update`, and `run_task` commands sent to a channel pod. See [docs/REDIS_IPC_PROTOCOL.md](REDIS_IPC_PROTOCOL.md).
- `kubeclaw:task-requests` — task/capability/secret requests from channel pods, including `task_run_report` (a channel pod reporting a `run_task` outcome).

## See also

- [docs/ADDING_A_CHANNEL.md](ADDING_A_CHANNEL.md) — the `Channel` interface, JID conventions and attachment handling.
- [docs/DEVELOPING_A_CHANNEL.md](DEVELOPING_A_CHANNEL.md) — building a channel image from `kubeclaw-channel-template`.
- [docs/REDIS_IPC_PROTOCOL.md](REDIS_IPC_PROTOCOL.md) — the Redis streams and pub/sub channels used for inter-pod communication.
