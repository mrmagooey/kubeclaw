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
