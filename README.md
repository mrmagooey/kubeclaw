# KubeClaw core

KubeClaw is a Kubernetes-native platform for running AI agents for several users at once. A central **coordinator** manages every
interaction between the other parts: it admits user messages from **channel adapters** (web, Signal, IRC, Matrix, HTTP, ...), runs
the model turn, and runs **tools** (registry tools, started as Kubernetes Jobs) and **capabilities** (MCP servers the coordinator
dials, offering hooks and tools) under policy, quotas and approvals. A **broker** holds provider credentials and mediates all
egress, so models, tools and adapters never see them. Users are local accounts or OIDC identities. The architecture is bound by
`docs/specs/2026-09-12-v2-architecture-design.md`; `docs/scenarios.md` lists the user-facing scenarios it must support and
`docs/PROJECT-STATE.md` records what is built, what is not, and the accepted risks.

This repository is the core: the coordinator, the broker, the channel contract (`kubeclaw-proto`), conformance harnesses,
reference adapters and tools, the Kubernetes manifests and the end-to-end test harness. Channel adapters and capabilities that
live in their own repositories are listed under [Ecosystem](#ecosystem-and-compatibility).

**Status.** v2 is the current line; `main` is the integration branch (the `v2` branch is deprecated). No release has been tagged
yet (see [Versioning](#versioning)).

## Components

| Where | What |
|---|---|
| `crates/coordinator` (bins `kubeclaw-coordinator`, `kubeclaw-admin`) | The control plane: channel gRPC listener (9000), blob listener (9001), admin REST API (9002), turn engine, tool and capability gateways, approvals, schedules, retention. `kubeclaw-admin` is the operator CLI over the admin API |
| `crates/broker` | Credential and egress broker: holds provider keys, signs and verifies tokens, CONNECT tunnel for adapters |
| `crates/store` (bin `kubeclaw-store`) | Postgres access and migrations (all production SQL lives here); `kubeclaw-store seed` bootstraps the first admin |
| `crates/policy`, `crates/metrics` | Authorization and quota policy; Prometheus metrics |
| `crates/proto` | `kubeclaw-proto`: the channel wire contract (`channel.proto`, package `kubeclaw.channel.v1`) and the JSON schemas for manifests |
| `crates/capability-sdk` | `kubeclaw-capability-sdk`: identity-token verification, the typed hook arguments and results, an optional key fetcher (`fetch`) and an optional minting key ring (`mint`) for capability authors |
| `crates/channel-sdk` | `kubeclaw-channel-sdk`: `ChannelLink`, the adapter's coordinator link (connect, register, reconnect); used by `reference/channel-webhook` and `channel-device` |
| `crates/exec` | `kubeclaw-exec`, the static command-template executor used by exec-style tools |
| `crates/test-support` | Dev-only Postgres test fixtures |
| `conformance/channel`, `conformance/capability`, `conformance/tool` | Conformance harnesses for channel adapters, capabilities (built on the capability SDK) and tools |
| `reference/channel-*` | Reference channel adapters: `http`, `web`, `matrix`, `irc`, `webhook`, `local`, `device` |
| `reference/capability-*` | Reference capabilities: `echo`, `summarise`, `external`, `auth-proxy` |
| `reference/tool-*`, `echo-args`, `tcp-echo`, `fake-llm` | Reference tools, a TCP echo target and a fake model for tests |
| `deploy/` | Kustomize base, `production` and `single-namespace` overlays, optional components, reference manifests |
| `e2e/` | Cluster end-to-end harness and gate (its own Cargo workspace) |
| `scripts/` | `ci.sh`, `release.sh`, packaging and consumer checks |

## Ecosystem and compatibility

Every satellite is a separate repository on the same forge. "Pin" is the core revision the repository builds or tests against;
"current" compares it with this checkout. The channel contract is `kubeclaw.channel.v1`; the `kubeclaw-proto` crate in this
repository declares version `0.1.0` and no tag exists yet. The SDK crates in this repository (`kubeclaw-capability-sdk`,
`kubeclaw-channel-sdk`) are the supported way to build a Rust adapter or capability; no satellite below has been migrated to
them yet (they keep their own link and verification code and pin a commit).

| Repository | Purpose | Remote | Core pin | Contract and status |
|---|---|---|---|---|
| `kubeclaw-channel-signal` | Signal channel adapter (Rust; acks, tool events, retractions, typing, group forwarding, rosters) | https://forge.example/mrmagooey/kubeclaw-channel-signal.git | `0e7c750f` (git `rev` for `kubeclaw-proto` and the conformance crate) | `channel.proto` is unchanged since the pin, so the wire contract is current; the pin is behind core (as of `9dc7197a`, 182 commits; `git log --oneline 0e7c750f..HEAD` shows the current gap) |
| `kc-http-channel` (kc-web-channel) | Web chat adapter, OIDC or local users mode | https://forge.example/mrmagooey/kc-http-channel.git | `46962f58` (git `rev` for `kubeclaw-proto`) | Behind: `channel.proto` has gained fields since (for example the thinking and roster frames); it does not honour `inbound_consumed_secret` yet (its CHANGELOG) |
| `kubeclaw-capability-rag` | Long-term conversational memory capability (TypeScript MCP server on Qdrant) | https://forge.example/mrmagooey/kubeclaw-capability-rag.git | `46962f58` (default `KUBECLAW_REF` of its e2e; its README says "at or after") | No proto dependency; behind this checkout, not re-pinned |
| `kubeclaw-capability-transcription` | Speech-to-text hook capability (`kubeclaw.on_attachment`) | https://forge.example/mrmagooey/kubeclaw-capability-transcription.git | `46962f58` (default `KUBECLAW_REF` of its e2e) | No proto dependency; behind this checkout, not re-pinned |
| `kubeclaw-capability-workflow` | `workflow_run`: a background tool Job that runs a DAG of LLM calls | https://forge.example/mrmagooey/kubeclaw-capability-workflow.git | `46962f58` (default `KUBECLAW_REF` of its e2e) | No proto dependency; behind this checkout, not re-pinned |
| `kc-approval-ui` | Web UI for approving or denying one's own pending tool calls, plus activity and tools pages | https://forge.example/kc-approval-ui.git | none in code; README says core `main` at or after `41f3d5ba` (structured approvals, an ancestor of this checkout) | Talks to the admin API, not the channel contract |
| `kubeclaw-local` | Scripts for a local minikube install (core, rag, kc-web in local mode) | local only (not a git repository) | none: builds from the core checkout at `~/work/kubeclaw-core` (`lib.sh`) | Operator tooling, not versioned |

**Versioning.** One tag versions every published artifact: `kubeclaw-proto`, `kubeclaw-capability-sdk`, `kubeclaw-channel-sdk` and the two
conformance harnesses. No release has been tagged yet: the tags that exist (`credential-istio-complete`, `credential-migration-complete`,
`split-baseline`) are milestone markers. `0.1.0` is prepared (`CHANGELOG.md` `[0.1.0]`, `scripts/release.sh 0.1.0` dry run); tagging it is
the maintainer's act. The tag-time checklist is `docs/RELEASING.md`. Until then, satellites pin a commit; the policy, what counts as a breaking change per artifact, the tag scheme
(`vX.Y.Z`) and how to move from `rev =` to `tag =` are in `docs/channel-adapter-guide.md` section 17.

## Documentation map

| File | Contents |
|---|---|
| `docs/INSTALL.md` | Production install runbook and operations reference (catalog, seeding, upgrades, backup, retention, metrics, env vars, operating each feature) |
| `docs/ADMIN-API.md` | Admin REST API reference (port 9002) |
| `docs/API-COMPATIBILITY.md` | What a client may rely on: `/v1` is stable from 0.1.0, `/admin` may change, deprecation, feature detection |
| `docs/openapi.json` | The OpenAPI 3.1 document of the admin listener (also `GET /v1/openapi.json`) |
| `docs/channel-adapter-guide.md` | Writing a channel adapter: the gRPC protocol, auth, conformance, consuming the contract (section 17) |
| `docs/capability-server-guide.md` | Writing a capability, the MCP server side |
| `docs/capability-author-guide.md` | Using the LLM and other capabilities from a capability or tool |
| `docs/tool-author-guide.md` | Writing a registry tool, including background Job tools |
| `docs/scenarios.md` | The ten user-facing scenarios the platform should support |
| `docs/scenario-gaps.md` | Gap analysis of those scenarios against the code |
| `docs/PROJECT-STATE.md` | What is built, what is not, accepted risks, how the project works |
| `docs/DOC-TESTS.md` | How the documentation is tested |
| `docs/RELEASING.md` | The maintainer's tag-time checklist: every file and test that changes when a release is tagged |
| `docs/specs/`, `docs/plans/` | Design specs and implementation plans (the specs are the binding design record) |
| `CHANGELOG.md` | Changes to the published artifacts: contract, harnesses, SDKs |

## Quick start

- **Try it on one machine (minikube, one command):** `scripts/quickstart/up.sh`, then `scripts/quickstart/chat.sh "hello"`; see
  INSTALL "Quick start on minikube (one command)" (demo mode needs no API key).
- **Install on a cluster:** `docs/INSTALL.md`. It is an ordered runbook: section 0 (tooling), 1 (build and push images), 2 (image
  refs), 4 to 7 (namespace, Secrets, signing key, `kubectl apply -k deploy/overlays/production`), 8 (populate the catalog), 10 (seed
  the admin account), 12 (register manifests and mint credentials) and 13 (verify). Never apply `deploy/base` on its own.
- **Run on one machine without a cluster:** INSTALL "Running outside Kubernetes".
- **Single namespace:** INSTALL "Single-namespace mode".
- **Write an adapter, capability or tool:** the guides in the map above; check your work with the conformance harnesses.

## Tests

- `scripts/ci.sh --list` names the jobs (`lint`, `test-core`, `test-coordinator-lib`, `test-coordinator-it <k>/<n>`, `docs`,
  `backup-scripts`, `packaging`); `scripts/ci.sh <job>` runs one. The tests need a local Docker daemon. Do not run `cargo test --workspace`
  on a small host; use the jobs, or `scripts/test.sh -p <crate>`.
- Documentation is tested: `scripts/ci.sh docs` (see `docs/DOC-TESTS.md`).
- End-to-end: `e2e/gate.sh --tier smoke|affected <base-ref>|full` runs against a minikube cluster, and `e2e/gate-shards.sh` spreads
  one selection over several clusters. `e2e/cluster-up.sh` creates the cluster; its profile is `KUBECLAW_E2E_PROFILE` (the script
  default is `kubeclaw-e2e`; shards 2..4 are `kubeclaw-e2e-2..4`). Pin `kubectl --context` to it.
- CI: `.github/workflows/ci.yml` and `e2e.yml` exist but have not run on a hosted runner yet.
