# KubeClaw

KubeClaw is a Kubernetes-native platform for running AI agents for many users at once.

- A **coordinator** admits messages from **channel adapters** (web, Signal, IRC, Matrix, HTTP, ...), runs the model turn, and
  runs **tools** (Kubernetes Jobs) and **capabilities** (MCP servers) under policy, quotas and approvals.
- A **broker** holds provider credentials and mediates all egress, so models, tools and adapters never see them.
- Users are local accounts or OIDC identities.

[![KubeClaw architecture: users reach the control plane through channels; capabilities and tools run in a locked network whose only exit is the proxy, approved by the broker](docs/images/architecture.png)](docs/ARCHITECTURE.md)

**Status.** Pre-release. No release has been tagged yet; `main` is the integration branch. See [Versioning](#versioning).

## Quick start

```sh
scripts/quickstart/up.sh          # one-command install on minikube (demo mode needs no API key)
scripts/quickstart/chat.sh "hello"
scripts/quickstart/down.sh
```

- **Production cluster:** follow [`docs/INSTALL.md`](docs/INSTALL.md) in order, or use the Helm chart in
  [`charts/kubeclaw`](charts/kubeclaw/README.md). Never apply `deploy/base` on its own.
- **Without a cluster:** INSTALL, "Running outside Kubernetes".
- **Extending it:** write an adapter, capability or tool with the guides below, then check it with the conformance harnesses.

## Repository layout

| Where | What |
|---|---|
| `crates/coordinator` | Control plane (`kubeclaw-coordinator`) and the operator CLI (`kubeclaw-admin`). Ports: channel gRPC 9000, blobs 9001, admin REST 9002, workload gateway 9003 |
| `crates/broker` | Credential and egress broker |
| `crates/store` | Postgres access and migrations; `kubeclaw-store seed` bootstraps the first admin |
| `crates/policy`, `crates/metrics` | Authorization and quota policy; Prometheus metrics |
| `crates/proto` | `kubeclaw-proto`: the channel wire contract (`kubeclaw.channel.v1`) and manifest JSON schemas |
| `crates/capability-sdk` | `kubeclaw-capability-sdk`: identity-token verification and typed hooks for capability authors |
| `crates/channel-sdk` | `kubeclaw-channel-sdk`: the adapter's coordinator link |
| `crates/exec`, `crates/flow-reader` | Command-template executor for exec-style tools; optional Hubble egress-drop reader |
| `conformance/` | Conformance harnesses for channels, capabilities, tools and egress |
| `reference/` | Reference channel adapters, capabilities and tools, plus test fixtures |
| `deploy/`, `charts/kubeclaw` | Kustomize base, overlays and components; Helm chart |
| `e2e/`, `scripts/` | End-to-end harness (own Cargo workspace); CI, release and packaging scripts |

## Documentation

| File | Contents |
|---|---|
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | One-page architecture diagram: trust tiers, broker, gateway, hooks, RBAC |
| [`docs/INSTALL.md`](docs/INSTALL.md) | Install runbook and operations reference |
| [`docs/ADMIN-API.md`](docs/ADMIN-API.md), [`docs/openapi.json`](docs/openapi.json) | Admin REST API reference and OpenAPI document |
| [`docs/API-COMPATIBILITY.md`](docs/API-COMPATIBILITY.md) | What clients may rely on (`/v1` is stable from 0.1.0) |
| [`docs/channel-adapter-guide.md`](docs/channel-adapter-guide.md) | Writing a channel adapter |
| [`docs/capability-server-guide.md`](docs/capability-server-guide.md), [`docs/capability-author-guide.md`](docs/capability-author-guide.md) | Writing a capability |
| [`docs/tool-author-guide.md`](docs/tool-author-guide.md) | Writing a registry tool |
| [`docs/ECOSYSTEM.md`](docs/ECOSYSTEM.md) | Adapters and capabilities in other repositories, and their compatibility |
| [`docs/scenarios.md`](docs/scenarios.md), [`docs/scenario-gaps.md`](docs/scenario-gaps.md) | Target user scenarios and gaps against them |
| [`docs/PROJECT-STATE.md`](docs/PROJECT-STATE.md) | What is built, what is not, accepted risks |
| [`docs/specs/`](docs/specs) | Design specs (the binding design record) |
| `CHANGELOG.md` | Changes to the published artifacts: contract, harnesses, SDKs |

## Tests

- `scripts/ci.sh --list` names the CI jobs; `scripts/ci.sh <job>` runs one (needs Docker). Avoid `cargo test --workspace` on a
  small machine.
- Docs are tested too: `scripts/ci.sh docs` (see [`docs/DOC-TESTS.md`](docs/DOC-TESTS.md)).
- End-to-end on minikube: `e2e/cluster-up.sh`, then `e2e/gate.sh --tier smoke|affected <base-ref>|full`.

## Versioning

**Versioning.** One tag versions every published artifact: `kubeclaw-proto`, `kubeclaw-capability-sdk`, `kubeclaw-channel-sdk` and the two conformance harnesses.
No release has been tagged yet. `0.1.0` is prepared (`CHANGELOG.md` `[0.1.0]`, `scripts/release.sh 0.1.0` dry run); tagging it is the maintainer's act.
Until then, pin a commit. The compatibility policy and how to move from `rev =` to `tag =` are in `docs/channel-adapter-guide.md` section 17.

## License

MIT; see [LICENSE](LICENSE).
