# Changelog

All notable changes to KubeClaw will be documented in this file.

## Unreleased

### Breaking changes

- **Channels are installed from OCI images.** The npm bootstrap path (bootstrap Jobs, `channel-src` ConfigMap, manifest hashes, RWX runtime PVC, air-gapped npm mirror) is removed. Use image pull secrets for private or air-gapped registries. Existing `channel_manifest_overrides` rows from the npm era are dropped on upgrade (see `src/db.ts`); re-register with `register_channel_manifest`. `install_channel` replaces `bootstrap_channel_from_skill`/`upgrade_channel` — to upgrade an instance to a new image, re-register the channel type with `register_channel_manifest` (new `image` tag) and call `install_channel` again for that instance.
- **Capability kinds `rag` and `transcription` are removed from core.** Install them as `kind: "service"` images (a generic capability speaking `kubeclaw.capability.v1`'s `Preprocess`/`PostTurn`/`Health` RPCs) — from `kubeclaw-capability-rag` and `kubeclaw-capability-transcription` once those repos are published, or any image implementing the protocol today.
- **Channel-pod IPC is validated against `proto/kubeclaw/channel/v1`.** Malformed requests receive `{ok:false,error:"invalid_request: ..."}` on their result stream instead of being processed, and increment the new `kubeclaw_ipc_rejected_total{stream}` counter.
- **Group-capability discovery replies on a stream** (`kubeclaw:discovery:response:<requestId>`) instead of a string key — the channel Redis ACL has no `GET`, so a string-key reply was never reachable from a channel pod's own permissions.
- **The orchestrator is now the single owner of cluster-scoped capability Deployments/Services; the static `capability-pods.yaml` template is deleted.** Previously, Helm's `values.yaml` `capabilities:` block rendered a Deployment + Service named `kubeclaw-capability-<name>` via a static template that the orchestrator never knew about — the pod ran, but was unregistered, unprobed, and undiscoverable to channels. `CAPABILITIES_VALUES` is now wired from the chart into the orchestrator, which creates the same capability directly via the K8s API under the reconciler's name, `kubeclaw-cap-<name>`.
  - **Verified on a live minikube upgrade** (`helm upgrade` from a chart at the pre-fix commit to this one, throwaway namespace, one cluster-scoped test capability declared in `capabilities:`): the rename was clean, not an orphan. Because `kubeclaw-capability-<name>` no longer appears anywhere in the chart's rendered manifest, Helm's own release diff deleted the old Deployment and Service automatically as part of the `helm upgrade` — no manual cleanup was needed in this test, and the upgrade did not hit the Service-selector/Deployment-`spec.selector` immutability trap (irrelevant here because the new name is a distinct object, not an in-place field edit). ~15s after the new orchestrator pod became ready, its startup ingest of `CAPABILITIES_VALUES` created the new `kubeclaw-cap-<name>` Deployment + Service and logged `"Capability installed"` / `"Synced capabilities from values.yaml"`. The `metrics-servicemonitor.yaml` template was also repointed to `kubeclaw-cap-<name>` (a plain name change tracked by the same Helm release, so it follows the same automatic-prune-and-recreate pattern). `serviceaccounts.yaml` no longer creates a per-capability ServiceAccount at all — see the ServiceAccount ownership entry below.
  - **If your release's history is unusual** (e.g. the old capability objects were adopted into Helm out-of-band, or you're skipping straight from a much older chart where ownership annotations may be missing), Helm's diff-based prune depends on those objects being tracked by the same release — verify with `kubectl get deploy,svc -n <namespace> -l app=kubeclaw-capability-<name>` after upgrading and, if anything old survives, remove it by hand: `kubectl delete deploy,svc -n <namespace> -l app=kubeclaw-capability-<name>` (per capability).
  - **Update anything that names the old Service directly** — in-cluster URLs, `secrets.embeddingBaseUrl`, or bootstrap skill configs that hardcode `kubeclaw-capability-<name>` as a hostname — to `kubeclaw-cap-<name>` before or immediately after upgrading; DNS for the old name disappears with the old Service.
  - **This is also the actual fix, not just a rename.** Capabilities declared under Helm's `capabilities:` block are now really registered, probed, and dispatched to. If you have entries there that you assumed were inert (because the old pod ran but nothing ever called it), they will now genuinely participate — check your full `capabilities:` list, not just the one you're adding today.
  - **Bare capabilities (neither `probe` nor `healthPath` set) now default to a TCP-socket probe, not HTTP GET `/health`.** This is the safer direction — a TCP probe can't false-negative against a capability image that lacks a `/health` route or serves it on a non-default path, which an HTTP-default probe could. If your image *does* serve `/health` and you were relying on that check's stricter signal (e.g. to catch an app that accepts TCP connections but is otherwise wedged), set `probe`/`healthPath` explicitly — the new default will report ready sooner and looser than before.
  - **`capabilityPod.resources` (the chart's per-capability default requests/limits) is now honoured.** It previously reached nothing; capabilities without their own `resources:` silently got the builder's hardcoded 128Mi/256Mi (request/limit) instead. They now get whatever `values.yaml`'s `capabilityPod.resources` says — 256Mi/512Mi by default, confirmed on the live test pod's `Requests: memory: 256Mi`. That is double the memory per bare capability pod versus before. If you run several cluster-scoped capabilities on a node-capacity-constrained cluster, check `capabilityPod.resources` and your node budget before upgrading.
  - **Known limitation, unchanged by this fix: `CAPABILITIES_VALUES` is a one-shot startup ingest with no prune.** The orchestrator only ever adds/updates capabilities present in the current `values.yaml` list on boot (verified against `src/index.ts` and `src/capabilities/registry.ts` — there is no diff against the previous set). Deleting a capability from `values.yaml` and restarting the orchestrator does **not** delete its Deployment/Service or its SQLite row; it just stops being re-declared. To actually remove a capability, use the admin shell's `remove_capability <name>`.
  - **The orchestrator now creates the capability ServiceAccount itself; Helm no longer does.** `kubeclaw-cap-<name>` (referenced by the pod's `serviceAccountName` when `credentialInjection.mode != off`) used to be created by the `serviceaccounts.yaml` Helm template, and only for capabilities declared in `values.yaml`. Runtime-registered capabilities (installed via the admin shell or IPC `install_capability`, which Helm has never heard of) had no ServiceAccount at all — under the default `credentialInjection.mode: sidecar`, their Deployments could never schedule a pod (`ReplicaFailure`, `serviceaccount "kubeclaw-cap-<name>" not found`) even though `install_capability` reported success. `renderDeploymentAndService()` now emits the ServiceAccount as part of the same manifest as the Deployment, and `src/k8s/job-runner.ts`'s `applyYamlToK8s()` applies it first. The `serviceaccounts.yaml` template's `capabilities:` loop is deleted — there is exactly one creator now, for both Helm-declared and runtime-registered capabilities.
  - **Cluster capability pods now get the credential Envoy sidecar and a `serviceAccountName` — both brand new for runtime-registered capabilities.** Previously only Helm-declared capabilities (via the now-deleted static template) ever got these; runtime-registered ones ran with no sidecar and no SA. Now every cluster-scoped capability pod does, under the default `mode: sidecar`. This changes pod footprint (one extra container, two extra volumes) and egress path (outbound credentialed calls now go through the sidecar) for any capability you registered at runtime.
  - **Every cluster capability Service now has a second `metrics` port, and its primary port is renamed from unnamed to `http`.** This is an update to an existing Service's `spec.ports`, so the next orchestrator restart (which re-applies every capability's manifest) replaces the Service object in place — a brief (sub-second) connection interruption is possible during the swap, same as any Service update.
  - **The Redis credential block (`REDIS_URL`/`REDIS_USERNAME`/`REDIS_ADMIN_PASSWORD`) that briefly existed in an earlier draft of this branch has been removed before merge.** No capability-kind image reads these vars; keeping them would have handed every capability pod a `channel`-role Redis password with no consumer, widening credential blast radius for no benefit. Only the credential-free `KUBECLAW_CAPABILITY` self-identification env var is injected.
  - **Two capabilities are enabled by default and ingested on every orchestrator boot:** `filesystem` and `database`, both `scope: group` (per-group, scale-to-zero MCP pods — see `docs/PER_GROUP_CAPABILITIES.md`). Neither is a cluster-scoped Deployment, so neither is affected by the ServiceAccount/sidecar/metrics changes above; they're called out here because `values.yaml`'s `capabilities:` block is no longer inert — see the "not just a rename" bullet above.
  - **Flipping a capability's `scope` from `cluster` to `group` (re-registering the same name with a different spec) permanently orphans its old cluster Deployment/Service.** `installCapability()`/`removeCapability()` in `src/capabilities/registry.ts` gate all K8s calls on the *current* stored spec's scope; once the DB row is overwritten with `scope: group`, `removeCapability()` no longer knows a cluster Deployment ever existed for that name and skips deleting it. If you need to change a capability's scope, remove it (while it is still `scope: cluster`) before re-installing it as `scope: group`.
- **`kubeclaw-capability-policy`'s NetworkPolicy now actually applies to runtime-rendered capability pods, tightening both ingress and egress — with one new gap opened for metrics.** The pod-template `kubeclaw/capability` label this branch adds is what `kubeclaw-capability-policy` (`networkpolicies.yaml`) selects on; before this branch, runtime-rendered capability pods never carried that label, so under an enforcing CNI they were effectively unrestricted. Two functional edges to check after upgrading:
  - **Capability→capability traffic is now blocked.** Ingress is restricted to `kubeclaw/channel` pods and the orchestrator only. If one capability calls another directly (not documented as a supported pattern today, but not previously prevented either), that call now fails under an enforcing CNI. Not fixed by this branch — flagging for whoever owns cross-capability traffic if it turns out anyone relies on it.
  - **Egress to any in-cluster or external endpoint outside DNS/Redis/broker/80/443 is now blocked.** A capability image calling a non-standard port (e.g. a database on 5432 outside the sidecar-managed `postgres` container, or a custom internal service) will see connections silently dropped, not refused, under an enforcing CNI.
  - **Metrics scraping is not blocked** — `kubeclaw-capability-policy` gained an explicit ingress allow for `.Values.metrics.port` (default 9091) from any in-cluster source, so the `ServiceMonitor` this branch's Service change enables (see above) can actually reach the pod.
- **MCP capability images `kubeclaw-mcp-bundle` and `kubeclaw-postgres-mcp` have been removed.** Both filesystem and database MCP capabilities are now served from the `kubeclaw-agent` image via `node /app/dist/mcp-server.js --server <filesystem|database>`. Build and push only `kubeclaw-agent`, `kubeclaw-orchestrator`, and `kubeclaw-mock-llm` to your registry. The `postgres:16` sidecar for the database capability remains unchanged.
- **`agents.json` per-group specialist files are no longer read.** Specialists are now defined in a cluster-wide catalog via Helm `values.yaml` (`specialists: [...]`) or registered at runtime via the admin shell (`register_specialist`). See `docs/SPECIALISTS.md` (rewritten) and `docs/superpowers/specs/2026-05-16-global-specialist-catalog-design.md`.
- **`src/index.ts:373-559` (orchestrator-mode `processGroupMessages`) and the `_processGroupMessages` export have been removed.** They were dead code post-four-tier architecture.
- **`conversation_history` schema:** new `session_key` column. Additive migration with online backfill; no operator action needed.
- **MCP tool names are now prefixed with `mcp__<capability>__<tool>`.** Both cluster-scoped and group-scoped MCP tools follow this scheme. Pre-existing references in `groups/*/CLAUDE.md`, `groups/*/skills/*.md`, and any scheduled-task prompts must be updated. Grep for unprefixed tool names with:

      grep -rn '<tool-name>' groups/ docs/

  For example, a Qdrant capability's `query_vectors` tool becomes `mcp__qdrant__query_vectors`.

  In-flight conversations may produce one failed tool call after upgrade if the LLM tries a stale name; the next turn picks up the new names from the refreshed tool list.

- **The credential broker moves to a separate repo and chart: `kubeclaw-infra`** (image `kubeclaw-credential-broker`, chart `kubeclaw-infra`). Install it BEFORE this chart, into the same namespace — see `docs/MINIKUBE.md` or run `setup/minikube.ts --with-infra <path>`. `KUBECLAW_MODE=credential-broker` no longer exists in this repo's binary.
- `helm/kubeclaw/values.yaml`'s `credentialInjection.broker.image/port/replicas/configWatchIntervalMs/resources`, `.internalCA.*`, `.istio.*`, `.catalog[]`, and `.metrics.*` moved to kubeclaw-infra's values. `credentialInjection.mode`/`auditOnly` stay, plus a new `broker.address` (empty by default — `_helpers.tpl`'s `kubeclaw.brokerAddress` helper then resolves to the bare Service name `kubeclaw-credential-broker`, reachable via the pod's own-namespace DNS search path; override it if kubeclaw-infra's broker lives under a different release name or namespace).

### Features

- **`register_channel_manifest`/`channelManifests.<type>` accept a `capabilities` field** — the same seven informational `ChannelCapabilities` flags (`typing`, `groupSync`, `inboundImages`, `inboundPdfs`, `inboundVoice`, `markdownOutput`, `outboundMedia`) a channel's own `Channel.capabilities` object carries, passed through so admins/tooling can inspect a manifest without querying the running pod. No core code branches on it in v1.

- **Global specialist catalog with cluster-wide reuse.** Define a specialist once, every group can `@mention` it. Helm baseline + admin-shell overrides, reconciled into the `kubeclaw-specialists` ConfigMap, mounted into channel pods.
- **Parallel specialist dispatch.** Mentioned specialists run concurrently via `Promise.allSettled`; per-run errors do not abort siblings. Replies prefixed with `[@Name]`.
- **Per-specialist `memory.isolated`** is now real isolation. `conversation_history` is scoped by `session_key`, so isolated specialists do not see group history.
- **Per-specialist `llmProvider` override** for cost-optimised routing (e.g. Claude Opus for `@Expert`, cheap model for `@Helper`).
- **Per-specialist `tools` allowlist** for hardening.
- **`specialist_usage` SQLite telemetry** records dispatch with duration and success/error status.
- **Per-group MCP capability tier (`scope: group`)** — Capabilities can now be
  declared with `scope: group`, deploying one Deployment per (group ×
  capability) pair with scale-to-zero. Each instance has its own per-group K8s
  Secret for env-var credentials and an optional mount of the group's PVC
  subPath. The Redis-stream discovery handler scales pods up on demand. See
  `docs/PER_GROUP_CAPABILITIES.md`.
- New admin-shell IPC tools: `set_group_credential` and
  `unset_group_credential` manage env-var credentials on the per-(group,
  capability) Secret mounted by the per-group MCP Deployment.
- New pod labels: `kubeclaw.io/role` on orchestrator / channel / Redis pods
  (foundational for per-group NetworkPolicy ingress).
- New SQLite table: `per_group_capability_instances` tracks per-(group,
  capability) instance state (current replicas, last used timestamp).
- **Channel runtime consumes per-group MCP capabilities (Phase B, Spec 1).** Group-scoped MCPs now appear in the LLM tool list with `mcp__<capability>__<tool>` names, sourced from cached schemas the orchestrator scrapes on first reconcile. Tool calls resolve to a per-group MCP pod endpoint lazily via a Redis discovery RPC; the orchestrator scales the pod up on demand and back down after the idle threshold. See `docs/PER_GROUP_CAPABILITIES.md`.
- **New SQLite table `capability_tool_schemas`** stores scraped tool schemas per `(capability_name, image)`.
- **New orchestrator background loop:** schema scraper. Runs every 60 s, scrapes any (capability, image) pair without a cached schema, caps retries at 3 per orchestrator-process lifetime.
- **Per-group Deployments now expose a readinessProbe on `/health`** so the K8s API only reports them ready once the MCP server is accepting connections. Removes a race against scrape and discovery RPCs.
- **Filesystem MCP capability (Phase B Spec 2)** — default-on. Each
  registered group gets a per-group pod (scales to zero when idle) running
  the `kubeclaw-agent` image with `mcp-server.js --server filesystem`,
  exposing five tools to the LLM under the `mcp__filesystem__*` prefix:
  `read_file`, `write_file`, `list_directory`, `search_files`, `create_directory`.
  Files are stored on the group's PVC subPath; 100 MiB file-size cap (configurable
  via `KUBECLAW_FS_MAX_FILE_BYTES`).
- **Helm static-template gate for group-scoped capabilities** —
  capability-pods, serviceaccounts, and metrics-servicemonitor now skip
  entries with `scope: group`, leaving their deployment to the
  orchestrator reconciler. Prevents double-deployment of group-scoped
  capabilities.
- **New `hook` capability kind.** Admins register a container that channel
  pods call at `tool.pre`/`tool.post` to allow, deny, or mutate a tool call.
  Reuses the capability pipeline (`install_capability` via the admin shell,
  persistence, reconciliation, health probing, `channels[]` ACL). See
  `docs/HOOKS.md`.

### Fixes

- **Helm: default `credentialInjection.mode: sidecar` now actually boots a usable channel pod.** The private egress-CA Secret was mounted at `/etc/ssl/certs` on the Envoy sidecar container, replacing the directory and deleting the `ca-certificates.crt` that `envoy-sidecar-config.yaml`'s `validation_context.trusted_ca` reads — Envoy failed to load its trusted CA and the sidecar couldn't start. The mount is removed (Envoy never MITMs TLS, so it was never needed). The workload's `NODE_EXTRA_CA_CERTS`/`SSL_CERT_FILE` env vars and the `egress-ca` volume are also removed — they pointed at a path that was never mounted on the workload container in the first place, so nothing could have depended on them working. Direct `https://` calls a workload makes on its own are not tunneled through the sidecar (no CONNECT support); see `docs/CREDENTIAL_INJECTION.md`.
- **Helm: operator channel `envVars` (e.g. `HTTP_CHANNEL_USERS`) no longer silently dropped under `credentialInjection.mode: sidecar`/`istio`.** They were gated behind `mode == "off" || auditOnly`, so any channel declaring `envVars` in a non-default-off deploy lost that config with no error. The gate is removed; `envVars` now render in every mode. Operators must not declare LLM-provider credentials (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, …) via `envVars` under credential injection — see the warning in `values.yaml`.
- **`/cancel` now preempts a running tool job.** Previously the command was
  processed inside the per-group message loop, which blocks while an
  `execute_agent` tool job runs — so `/cancel` queued behind the running turn
  and could not interrupt it. It is now intercepted out-of-band in the shared
  channel inbound path (`onMessage`) for **all** channels and fires the
  `job.cancel` IPC immediately, interrupting a running job within seconds. The
  success "Cancelled" reply is now emitted once (by the orchestrator's published
  notice) instead of twice.
- **Helm: channel `Service` no longer disappears when `networkPolicy.enabled=false`.**
  The channel `Service` and metrics `Service` were rendered inside the
  `networkPolicy.enabled` conditional, so disabling network policies (a
  documented troubleshooting toggle) deleted the channel Service and made the
  channel unreachable via its Service. Now only the ingress `NetworkPolicy`
  depends on `networkPolicy.enabled`; the channel Service renders whenever the
  channel has an `httpPort`, and the metrics Service always renders.
- **e2e harness fixes.** The `tool-job-prune` and `/cancel` e2e suites were
  rewritten against the real HTTP channel API (`POST /message {text}`,
  `GET /stream`, `GET /jobs`, `/debug/tool-jobs/inject`) — they previously
  targeted a non-existent request/response shape. `e2e/global-setup.ts` now
  rebuilds the orchestrator image when `src/` is newer than the image (set
  `KC_E2E_REBUILD=1` to force), closing a silent stale-image trap; a root
  `.dockerignore` was added so `docker build` works from a git worktree. See
  `docs/TESTING.md`.

## [1.2.0](https://github.com/qwibitai/kubeclaw/compare/v1.1.6...v1.2.0)

[BREAKING] WhatsApp removed from core, now a skill. Run `/add-whatsapp` to re-add (existing auth/groups preserved).

- **fix:** Prevent scheduled tasks from executing twice when container runtime exceeds poll interval (#138, #669)
