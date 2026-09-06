# Redis IPC Protocol

> **`proto/kubeclaw/channel/v1` is authoritative.** This document is a
> human-readable tour of the Redis wire shapes; the `.proto` files under
> `proto/kubeclaw/channel/v1/` (generated into `src/gen/`, see
> [docs/PROTOCOLS.md](PROTOCOLS.md)) are the source of truth and are what the
> orchestrator actually validates inbound messages against
> (`src/ipc/validate.ts`). Where this document and the proto disagree, the
> proto wins — file an issue/PR to fix the doc.

KubeClaw uses Redis pub/sub channels and streams for inter-process communication (IPC) between the orchestrator, channel pods, and tool job containers. This document describes the naming conventions, message formats, and communication patterns.

## Overview

The Redis IPC system handles:

- **Pub/sub channels**: Broadcast messages from agents to group channels, task requests to the orchestrator
- **Streams**: Persistent, ordered message queues for agent input/output and tool pod communication
- **Atomic operations**: Coordinated job spawning and tool pod lifecycle management

All Redis names follow the `kubeclaw:` prefix convention to isolate KubeClaw data.

## Channel Naming Scheme

Pub/sub channels are used for:

1. Broadcasting messages to group chats
2. Routing task requests to the orchestrator
3. Publishing control commands to channel pods

### Message Output Channels

```
kubeclaw:messages:{groupFolder}
```

**Purpose**: Broadcast messages from tool jobs back to a specific group chat.

**Who writes**: Tool containers via `ContainerOutput` on the `output` topic.
**Who reads**: Orchestrator (in main mode) or channel pod (in channel mode).

**Wire format**: JSON object with fields `type`, `chatJid`, `text`:

```json
{
  "type": "message",
  "chatJid": "120123456789@g.us",
  "text": "Response to user"
}
```

**Authorization**:

- Main group agents can publish to any group's output channel
- Non-main agents can only publish to their own group's output channel

### Task Request Channels

```
kubeclaw:tasks:{groupFolder}
```

**Purpose**: Route task requests (schedule, pause, cancel, etc.) from agents to the orchestrator.

**Who writes**: Tool containers via Redis pub/sub.
**Who reads**: Orchestrator.

**Wire format**: One of the request messages in `proto/kubeclaw/channel/v1/task_requests.proto` (see [Task requests](#task-requests) below).

**Authorization**:

- Main group agents can schedule tasks for any group
- Non-main agents can only modify their own group's tasks

### Control Channels

```
kubeclaw:control:{channelName}
```

**Purpose**: Send control commands (`reload`, `capabilities_update`, `run_task`) from the orchestrator to a specific channel pod.

**Who writes**: Orchestrator.
**Who reads**: Channel pod identified by `{channelName}`.

**Wire format**: `ControlMessage` (`proto/kubeclaw/channel/v1/control.proto`):

```json
{
  "command": "reload|capabilities_update|run_task",
  "capabilities": "[{...}]",   // JSON-encoded CapabilityDiscoveryEntry[]; only for capabilities_update
  "taskId": "...",             // only for run_task
  "groupFolder": "...",        // only for run_task
  "chatJid": "...",            // only for run_task
  "prompt": "...",             // only for run_task
  "contextMode": "isolated|group" // only for run_task
}
```

`channelType`/`skillDocument`/`dependencies` remain in the proto for
wire-compatibility but have no current producer — they belonged to a
`configure` command that was removed when the channel host moved to
`kubeclaw-channel-template`.

| Command | Direction | Fields | Notes |
| --- | --- | --- | --- |
| `run_task` | orchestrator -> channel | `task_id`, `group_folder`, `chat_jid`, `prompt`, `context_mode` | The channel pod runs `prompt` through its own agent loop (same code path as a real inbound message) and reports the outcome back via a `task_run_report` task-request. The orchestrator no longer runs scheduled tasks itself — see the "Breaking changes" entry in CHANGELOG.md for why. |

## Stream Naming Scheme

Streams are used for persistent, ordered message queues where delivery guarantees matter. Each stream uses the Redis XADD/XREAD API.

### Input Stream

```
kubeclaw:input:{jobId}
```

**Purpose**: Messages and control signals sent _to_ a running tool job.

**Who writes**: Orchestrator, channel pods, tool pods.
**Who reads**: Tool container.

**Message types**:

- `type: "message"` — Text message to the agent
- `type: "close"` — Graceful shutdown request
- `type: "task_update"` — Task status change (paused/resumed/cancelled)
- `type: "eoi"` — End-of-input: tells a one-shot tool job to exit after it finishes the initial prompt (used by single-prompt agent jobs)

**Wire format** (Redis stream field pairs):

```
type: message
text: "User message text"
---
type: close
---
type: task_update
taskId: "task-123"
status: paused|resumed|cancelled
---
type: eoi
```

### Tool Calls Streams

```
kubeclaw:toolcalls:{jobId}:{category}
```

**Purpose**: Tool invocations from an agent to a specific tool pod category.

**Who writes**: Tool container.
**Who reads**: Tool pod (execution or browser service).

**Message types**:

- `browser` — Browser automation requests
- `execution` — Command execution requests

**Wire format** (example for execution tool):

```
toolName: bash
input: "ls -la /workspace"
```

### Tool Results Streams

```
kubeclaw:toolresults:{jobId}:{category}
```

**Purpose**: Responses from tool pods back to the agent.

**Who writes**: Tool pod.
**Who reads**: Tool container.

**Wire format** (example):

```
toolName: bash
result: "file.txt\ndir/"
exitCode: 0
```

### Job Status Key (String, not Stream)

```
kubeclaw:job:{jobId}:status
kubeclaw:job:{jobId}:output
```

**Purpose**: Persistent storage of final job status and output for fault recovery.

**Who writes**: Orchestrator (after job completes).
**Who reads**: Orchestrator (on startup for recovery).

## Stream-Based Operations

### Spawn Tool Job Stream

```
kubeclaw:spawn-agent-job
```

**Purpose**: Queue of tool job specifications for the orchestrator to spawn.

**Who writes**: Channel pods (when running directly without K8s RBAC).
**Who reads**: Orchestrator (`startToolJobSpawnWatcher`).

**Wire format** (Redis stream fields):

```
prompt: "What is 2+2?"
groupFolder: my-group
isMain: "true"
chatJid: "120123456789@g.us"
timeout: "30000"
assistantName: "Assistant"
...and optional fields...
```

### Spawn Tool Pod Stream

```
kubeclaw:spawn-tool-pod
```

**Purpose**: Queue of catalog-tool spawn requests for the orchestrator to turn into sidecar tool pods.

**Who writes**: Tool containers (agent-runner) and channel pods (direct-LLM runner).
**Who reads**: Orchestrator (`startToolPodSpawnWatcher`).

**Wire format** (Redis stream fields):

```
agentJobId: "agent-123"
groupFolder: my-group
category: web_search          # the tool NAME from the catalog (not a category)
timeout: "60000"
channel: "telegram"           # optional: for channel-specific PVC override
maxToolOutputBytes: "51200"   # optional: per-call output cap
```

The caller sends only the tool **name** (the `category` field, named for
historical reasons). The orchestrator resolves the full `ToolSpec` — image, IPC
pattern (`http`/`file`/`acp`/`cdp`), port, credentials, mounts, resources — by
name from the merged tool catalog (Helm baseline + admin-shell overrides). It is
the single authority on what image a tool name maps to; the caller never sends
`image`/`pattern`/`port`. The orchestrator also re-checks the resolved tool's
`channels` ACL against the requesting `channel`. If the name is unknown or the
channel is out of scope, it writes an error to
`kubeclaw:toolresults:{agentJobId}:{name}` instead of spawning. See
[TOOL_BRIDGE.md](./TOOL_BRIDGE.md) for the catalog model and the per-pattern IPC
contracts.

### Tool Job Result Stream

```
kubeclaw:agent-job-result:{jobId}
```

**Purpose**: Final result/output from a tool job, for the initiator to read.

**Who writes**: Orchestrator (after tool job completes).
**Who reads**: Channel pod that spawned the job (if applicable).

**Wire format**: Same as `ContainerOutput` structure.

### Task Request Stream

```
kubeclaw:task-requests
```

**Purpose**: Global queue of task requests (schedule, pause, cancel, etc.) from agents.

**Who writes**: Tool containers.
**Who reads**: Orchestrator (`startTaskRequestWatcher`).

**Wire format**: One of the request messages in `proto/kubeclaw/channel/v1/task_requests.proto` (e.g. `ScheduleTaskRequest`, `JobCancelRequest`) — see that file for the authoritative field list per `type`.

## Message Types and Wire Formats

### AgentOutputMessage

Messages sent from tool containers to the orchestrator via pub/sub:

```typescript
interface AgentOutputMessage {
  type: 'output' | 'task_request' | 'status' | 'log';
  jobId: string;
  groupFolder: string;
  timestamp: string;
  // 'task_request' payloads are one of the messages in
  // proto/kubeclaw/channel/v1/task_requests.proto, not this interface.
  payload: ContainerOutput | StatusUpdate | LogMessage;
}
```

**Fields**:

- `type`: Message category
- `jobId`: Identifier of the sending tool job
- `groupFolder`: Group folder name for authorization/routing
- `timestamp`: ISO 8601 timestamp
- `payload`: Type-specific content

### HostInputMessage

Messages sent _to_ tool containers via streams:

```typescript
interface HostInputMessage {
  type: 'message' | 'close' | 'task_update' | 'eoi';
  text?: string; // for 'message' type
  taskId?: string; // for 'task_update' type
  status?: 'paused' | 'resumed' | 'cancelled'; // for 'task_update' type
}
```

### Task requests

Task management requests from agents are defined message-by-message in
`proto/kubeclaw/channel/v1/task_requests.proto` — `ScheduleTaskRequest`,
`ListTasksRequest`, `CancelTaskRequest`, `PauseTaskRequest`,
`InstallCapabilityRequest`, `RemoveCapabilityRequest`,
`ListCapabilitiesRequest`, `SecretAddRequest`, `SecretRemoveRequest`,
`SecretListRequest`, `CatalogListRequest`, `GroupCapabilityAddRequest`,
`GroupCapabilityListRequest`, `GroupCapabilityRemoveRequest`,
`JobCancelRequest`, `JobLogsRequest`, `TaskRunReportRequest`. Each is a flat
bag of string fields (strict-parsed, unknown fields rejected); the `type`
field selects the schema. The orchestrator replies with `IpcResponse`
(`{ok, error?, result?}`) on the request's `result_stream` — except
`task_run_report`, which is fire-and-forget (see below).

| Type | Direction | Fields | Notes |
| --- | --- | --- | --- |
| `task_run_report` | channel -> orchestrator | `task_id`, `group_folder`, `chat_jid`, `status`, `result?`, `error?`, `duration_ms` | No reply stream — this is a fire-and-forget status report the orchestrator uses to update `scheduled_tasks`/`task_run_logs`. Reply half of the `run_task` control command above. |

### job.cancel

Cancels a **running tool job** (not a scheduled task — that is `cancel_task`).
Sent on the `kubeclaw:task-requests` stream and handled by the orchestrator's
`startTaskRequestWatcher`.

**Who writes**: Channel pods. The `/cancel` slash command is intercepted in the
shared channel inbound path (`onMessage`) and fires this IPC immediately,
out-of-band, so it interrupts a job whose `execute_agent` turn is currently
blocking the per-group message loop.

**Two forms**:

- **Group-level** (no `jobId`): the orchestrator looks up the group's active
  agent job, deletes it, and — on success — publishes a `"Cancelled"` notice to
  the group's output channel (which reaches the user's SSE stream). The channel
  does **not** also send "Cancelled" (single source). If no job is active it
  returns `{ ok: true, status: 'no_active_job' }` and the channel replies
  "No active job".
- **Targeted** (`jobId` present): cancels a specific job after a DB
  group-ownership check (the `DELETE /jobs/<id>` path).

**Result** (written to `resultStream`): JSON `{ ok, status?, jobName?, error? }`
where `status` is `'cancelled'` or `'no_active_job'`.

### StatusUpdate

Job status updates:

```typescript
interface StatusUpdate {
  status: 'running' | 'completed' | 'failed' | 'timeout';
  message?: string;
}
```

### LogMessage

Structured logging from containers:

```typescript
interface LogMessage {
  level: 'debug' | 'info' | 'warn' | 'error';
  message: string;
  context?: Record<string, unknown>;
}
```

## Message Lifecycle

### Tool Job Execution

1. **Spawn request**: Orchestrator or channel pod calls `jobRunner.runToolJob(spec)` or publishes to `kubeclaw:spawn-agent-job` stream
2. **Job initialization**: Tool container reads initial prompt, group folder, chat JID from environment
3. **Input stream polling**: Agent subscribes to `kubeclaw:input:{jobId}` and polls for incoming messages
4. **Tool execution**: Agent publishes to `kubeclaw:toolcalls:{jobId}:execution` or `browser`, reads results from corresponding `toolresults` stream
5. **Task requests**: Agent publishes task requests to `kubeclaw:tasks:{groupFolder}` pub/sub channel
6. **Output**: Agent publishes to `kubeclaw:messages:{groupFolder}` for user-facing messages
7. **Job completion**: Orchestrator captures final output and writes to `kubeclaw:job:{jobId}:output`
8. **Cleanup**: Tool pods are terminated, input stream entry expires (if TTL configured)

### Tool Pod Lifecycle

1. **Request**: Agent writes a tool call to `kubeclaw:toolcalls:{jobId}:{toolName}` and, the first time it uses a tool, publishes a spawn request (with the tool **name** only) to `kubeclaw:spawn-tool-pod`.
2. **Resolve + spawn**: The orchestrator resolves the tool name to its `ToolSpec` from the catalog, re-checks the tool's `channels` ACL, and spawns a K8s Job — a `kubeclaw-tool-bridge` container plus the catalog-specified image (the `user-tool` container, or a Chromium sidecar for `cdp`). Unknown name / ACL miss → an error is written to the tool's results stream instead.
3. **Communication**: The bridge reads tool calls from the stream and forwards them to the co-located container via the tool's IPC pattern (`http`/`file`/`acp`/`cdp`), writing results back to `kubeclaw:toolresults:{jobId}:{toolName}`.
4. **Cleanup**: Tool pod exits, orchestrator removes the associated K8s Job. Orchestrator cleans up via `cleanupToolPods(agentJobId)`.

### Task Scheduling

1. **Request**: Agent publishes `schedule_task` to `kubeclaw:tasks:{groupFolder}`
2. **Validation**: Orchestrator verifies authorization (main group can schedule for any group, non-main only for self)
3. **Creation**: Task is stored in SQLite with `next_run` computed from cron/interval/once expression
4. **Execution**: Task scheduler runs at scheduled time, spawns tool job with task prompt
5. **Modification**: Agent can publish `pause_task`, `resume_task`, `cancel_task`, `update_task` requests

## Authorization

Tasks and messages are subject to group-based authorization:

| Operation                           | Main Group | Non-Main Group         |
| ----------------------------------- | ---------- | ---------------------- |
| Send to any group's output channel  | Yes        | No (self only)         |
| Schedule task for any group         | Yes        | No (self only)         |
| Pause/resume/cancel/update any task | Yes        | Only own group's tasks |
| Register new group                  | Yes        | No                     |
| Refresh group list                  | Yes        | No                     |
| Deploy channel                      | Yes        | No                     |
| Control channel                     | Yes        | No                     |
| Deploy/remove MCP server            | Yes        | No                     |

Channel pods bypass pub/sub authorization since they use direct function calls for inbound messages.

## Concurrency and Ordering

- **Streams guarantee order per stream**: Messages on a single stream are delivered in order (FIFO)
- **Pub/sub is best-effort**: Subscribers must be connected to receive messages; messages published to idle subscribers are lost
- **No cross-stream ordering**: Task updates and output messages may race if sent to different channels
- **Stream TTL**: Entries can expire; design agents to handle missing or truncated history

## Connection Management

The Redis client singleton (`redis-client.ts`) provides two connections:

1. **Regular client** (`getRedisClient()`): For publishing, XADD, XREAD, key operations
2. **Subscriber client** (`getRedisSubscriber()`): Dedicated to pub/sub subscriptions (required by ioredis)

Both are configured with:

- Automatic reconnection with exponential backoff
- Username/password authentication (if `REDIS_USERNAME`/`REDIS_ADMIN_PASSWORD` set)
- Retry strategy with max 3 retries per request

## Implementation Notes

### Polling Pattern

Tool containers poll input streams with XREAD in a blocking call (5s timeout). This avoids constant CPU spinning while remaining responsive to messages:

```typescript
await redis.xread('COUNT', 1, 'BLOCK', 5000, 'STREAMS', streamKey, lastId);
```

### Race Condition Prevention

To avoid race conditions when watching streams (e.g., in `startToolPodSpawnWatcher`), the protocol avoids using `$` as a stream ID. Instead:

1. Resolve the actual last-entry ID at startup via `xrevrange`
2. Resume from that ID to catch any messages added between watcher restarts

### Error Recovery

- **Lost pub/sub messages**: If the subscriber disconnects, messages published during the outage are lost. Critical operations use streams instead.
- **Incomplete tool jobs**: If a tool container crashes, the orchestrator cleans up tool pods via `cleanupToolPods(agentJobId)`.
- **Orphaned streams**: Input streams may persist if the agent crashes. Consider TTL or periodic cleanup.

## Debugging Tips

- **Monitor activity**: `MONITOR` command shows all Redis ops in real-time
- **Inspect channels**: `PUBSUB CHANNELS` lists active subscription channels
- **Inspect streams**: `XLEN kubeclaw:input:{jobId}` shows pending messages
- **Tail streams**: `XRANGE kubeclaw:input:{jobId} - +` shows all entries
- **Watch a channel**: `PSUBSCRIBE kubeclaw:*` monitors all KubeClaw pub/sub traffic
