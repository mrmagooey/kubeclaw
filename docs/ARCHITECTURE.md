# Architecture

Two rules shape KubeClaw: the **coordinator is the only mediator** (channels never talk to capabilities, tools never talk to
channels), and the **broker is the only way out** (it holds every secret, and workloads reach anything else, including the
LLM gateway, only through it). Solid arrows are direct connections; dashed arrows go through the broker.

```mermaid
flowchart LR
  U["Users<br/>local accounts · OIDC · API keys"]
  OP["Operators<br/>kubeclaw-admin · approval UI"]

  subgraph T1["T1 · channel adapters"]
    CH["web · Signal · Matrix · IRC · HTTP"]
  end

  subgraph T0["T0 · coordinator (trusted)"]
    direction TB
    ADM["Admin API :9002"]
    TURN["Turn engine<br/>quotas · approvals"]
    RBAC["RBAC<br/>(user ∪ groups) ∩ channel ceiling"]
    HOOK["Hook dispatch<br/>turn · tool call/result · attachment<br/>task · principal lifecycle"]
    GW["LLM / workload gateway :9003<br/>grants ∩ manifest uses"]
  end

  subgraph T3["T3 · tools"]
    TOOL["untrusted Kubernetes Jobs<br/>no service-account token"]
  end

  subgraph T2["T2 · capabilities"]
    CAP["MCP servers<br/>rag · transcription · workflow …"]
  end

  PG[("Postgres")]
  BR["Broker<br/>holds every secret · egress catalog<br/>optional Envoy data plane"]
  EXT["LLM providers · external APIs"]

  U --> CH
  CH -->|"gRPC :9000"| TURN
  OP --> ADM
  TURN --> RBAC
  TURN --> PG
  TURN --> HOOK
  HOOK -->|MCP| CAP
  TURN -->|"starts Job"| TOOL
  CAP ~~~ TOOL
  TURN -->|"model calls"| BR
  CAP -.->|"only via broker"| BR
  TOOL -.->|"only via broker"| BR
  BR -.->|"kubeclaw-gateway route<br/>delegation token"| GW
  GW --> TURN
  BR -->|"catalogued upstreams only"| EXT
```

| Topic | In one line |
|---|---|
| **Users** | A local account or OIDC identity, linked to its channel identities; an unlinked sender is the `anonymous` principal, which holds no grants. |
| **RBAC** | Allow-only grants (`invoke`, `read`, `admin` on `tool:`, `capability:`, `channel:`, `credential:`, `admin:` resources); a channel instance is a ceiling, never a grantor. |
| **Hooks** | Reserved MCP tool names a capability declares (`kubeclaw/on_turn_pre`, `on_tool_call`, `on_tool_result`, `on_turn_reply`, ...); the coordinator calls them, they can veto, rewrite or annotate, and the model never sees them. |
| **LLM gateway** | A tool or capability calls the model (and other capabilities) with a short-lived delegation token; the call gets the user's grants intersected with the manifest's `uses` and is charged to the user's quota. |
| **Network security** | One namespace, one static NetworkPolicy and a DNS with no upstream: workloads reach only the broker (channels also the coordinator), and the broker dials only catalogued upstreams. Optional: per-tool egress profiles, the Envoy egress data plane, Hubble drop reporting. |

Details: the binding design is `docs/specs/2026-09-12-v2-architecture-design.md` (topology §3, RBAC §4, broker §5, contracts §6, a
turn end to end §7); writing extensions is covered by the guides listed in the [README](../README.md#documentation).

## Job tokens

A tool Job's broker token is tied to the Job it was minted for and to the pod that runs it. The classes of broker-verified token, in one table:

| `typ` | Minted for | Checked against the job registry | Bound to the pod |
|---|---|---|---|
| `broker` | a channel, a capability exchange, the per-user credential in an unscoped task, the coordinator's own calls, the operator CLI; it never carries `jid` | never (a `broker` token whose workload is a UUID and that has no `jid` is the shape of a Job token from before this feature: accepted until its `exp` and counted) | never |
| `broker-job` | a foreground tool Job, a background tool Job, a per-call sandbox Job with a network; carries `jid`, equal to its `workload`, and no scope | always | per `KUBECLAW_BROKER_POD_BINDING` (`off`, `audit`, `enforce`; default `audit`) |
| `broker-scoped` | the same Jobs in a task with a target scope (carries `jid`), and the per-call user-credential token of a scoped capability call (no `jid`, 120 s at most, held by the capability) | the Job shape always; the credential shape never | the Job shape always (as in `enforce`); the credential shape never |
| `tunnel` | a channel tunnel | never | never |
| `broker-job-query` | the broker's own call to the registry route (30 s, audience `coordinator`) | not a broker credential | not applicable |

The coordinator registers each Job in Postgres (`egress_workload`: when it ended, its pod's address) before it mints a token, and ends the row on every path that ends the Job. The broker has no database: for each `jid` it asks the coordinator's workload gateway (`GET /v1/broker/jobs/:jid`) through a short cache and refuses a token whose Job ended, is unknown, or whose request does not come from the pod the Job runs in. One function, `job_gate`, runs after every egress-granting token verification on both data planes, so the Rust plane and the Envoy plane refuse identically; the Rust plane also closes an open CONNECT or WebSocket pipe within seconds of the Job's end. Fail closed: an unknown, unreachable or malformed answer is a refusal, or the bounded stale grace for a Job the broker saw live a moment ago, never an admission.

A turn-mode delegation (the gateway token a capability, a tool Job or a guard hook holds during a turn) carries a call id, `cid`: the gateway admits it only while the call it was minted for is in flight, and answers `401 call_ended` after. Operating detail, limits and the accepted risks: INSTALL "Job tokens: revocation and pod binding", PROJECT-STATE risks 570 to 575, design `docs/specs/2026-12-25-v2-token-binding.md`.
