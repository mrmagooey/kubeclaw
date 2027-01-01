# KubeClaw v2 — project state and handoff

**Branches (2026-11-12):** `main` is the integration branch. It took the v2 rewrite on 2026-11-12, and
the `v2` branch is deprecated: start feature and fix branches from `main`, merge them back to `main`, and run the affected
e2e tier against it (`e2e/gate.sh --tier affected main`). `scripts/release.sh` releases from `main` by default
(`RELEASE_BRANCH`). "Merged to `v2`" below is history: each such merge is contained in `main`.

**Update 2026-11-30:** the architectural-review programme's phase 1 (runtime visibility, central admin authorization, retention,
Postgres safety net, CI and doc tests, store boundary, god-module split, durable turns) is merged to the local integration branch
`programme/arch-review`, **not to `main`**; the status rows and "Current numbers" below say which statements hold on that branch
only. The docs phase (`docs/phase2`) updates the README, INSTALL, ADMIN-API and the author guides on top of it.

**Update 2026-12-02:** phase 2, phase 3 scenarios 1-6 and the remediations R1 (runtime safety) and R2 (governance, docs and tests) are merged
to `programme/arch-review`. **Update 2026-12-04:** `programme/arch-review` is merged to `main`. The `v0.1.0` tag is the maintainer's act.

**Written:** 2026-09-15, updated 2026-10-14. **Branch state:** `v2` holds M1,
M2a, M2b, M2c, context-window management with its follow-up fixes, and all of
M2d: part 1 (Matrix channel, merged), part 2 (findings retention,
merged) and part 3 (CIDR-scoped egress, merged).
The registry milestone (both cycles) is merged to `v2` (§5g). **M2e piece A
(CONNECT tunnel + `credential_mode: local`) and piece B (`allowed_entries` on
the channel manifest, centralized channel-token minting) are both merged to
`v2`** (§5f), followed by the IRC channel, a reference vehicle for the
tunnel path (§5h). The 2026-09-27 architecture gap audit's bounded fixes and the production install path (kustomize, broker-dns, I10) were merged 2026-09-28. **Capability composition cycles 1+2** (workload gateway, aggregated `/mcp`, delegation tokens, `uses` manifests, service principals, D0 credential check; `docs/specs/2026-10-02-v2-capability-composition.md`) is merged to `v2` (2026-10-03). The KubeClaw-side Signal identity interfaces (G7, option A, `adapter_attested`) are implemented and merged to `v2`; the Signal adapter itself is built out of tree (see the Signal adapter row in the status table).

**Forgejo issues #1-#49** (admin API, channel protocol, auth, conformance, devex, docs) are merged to `v2` (2026-10-14); see the §2 row and the §4 risks. Open: #6 https on reference adapters, #41 (tag/publish: scripts/release.sh 0.1.0 --publish is the maintainer's step). #50 conversation deletion (`DeleteConversation`, the follow-up to #9) is merged to `v2` (2026-10-15). **Forgejo issues #51-#90** are fixed or documented on `fix/forgejo-issues-2` (merged to `v2` and contained in `main`); see the §2 row, risks 272-280 and the §4 deferred list (#54, #59, #60, #64, #67, #81).

This document exists so someone picking the work up cold can continue without
re-deriving decisions. It records what is built, what is deliberately not
built, what is known-broken, and how this project works. Read it alongside
`docs/specs/2026-09-12-v2-architecture-design.md`, which is the binding
authority for everything below.

---

## 1. What KubeClaw v2 is

The user's original request, verbatim — the alignment target every milestone
is judged against:

> "I want to build a secure agentic execution environment that leverages
> kubernetes to provide much of the security and functionality. The
> architecture I would like is a central coordinator that manages all
> interactions between system components, underpinned by a pluggable and
> modular architecture that allows for multiple different use cases. I want
> the system to be multi-user, enabling both local user accounts and oidc
> integration. I want multiple 'channels' that allow for users to interact
> with the system using different interfaces (eg http, signal, telegram,
> slack). I want agent tool usage to be safely enabled in this system using
> kubernetes jobs, with the ability to restrict the tools used based on
> user/group/channel, but to allow for arbitrary tool usage once authorised.
> I want a set of 'capabilities' that are long running systems that augment
> the agent conversation (eg rag, transcription, mcp). I want all of these
> items to be backed by an rbac system that allows for multiple user types
> with differing access to tools and capabilities."

Plus a follow-up that shaped the whole security design:

> "I want the same/similar system that v1 had where secrets could be hidden
> from the agent (agents given a different token) and they would be live
> injected at the network level when the request met certain conditions (eg
> api token only injected when the request is to the correct service)"

### The five ideas everything else follows from

1. **One static NetworkPolicy is the only egress control.** Manifests cannot
   declare egress hosts. Workloads reach the credential broker and restricted
   DNS, nothing else. **A pod matched by no policy has unrestricted egress in
   Kubernetes** — this bug has shipped here three times; always verify with
   `kubectl get netpol`, never by reading labels.
2. **The credential broker is the only component holding plaintext secrets.**
   Workloads present short-lived EdDSA-signed tokens naming credential *ids*;
   the broker stamps the real secret and originates TLS. The agent never sees
   a secret.
3. **Ceiling RBAC, allow-only.** `effective = (grants(user) ∪ grants(groups))
   ∩ ceiling(channel_instance)`. A channel is a ceiling, never a grantor —
   otherwise "add the bot to a channel" becomes privilege escalation. There is
   no deny primitive.
4. **Identity is pinned from turn context, never from tool arguments.**
   `principal`, `conversation_ref`, `channel_instance` come from the verified
   turn, never from anything a model can influence.
5. **Trust tiers.** T0 coordinator (Postgres, K8s API, broker, capabilities),
   T1 channel adapters, T2 capabilities (broker only), T3 tool Jobs (broker
   only).

---

## 2. Milestone status

| Milestone | Scope | State |
|---|---|---|
| **M1** | Contracts, registry, broker, conformance harnesses, egress e2e | **Merged to `v2`** |
| **M2a** | Coordinator runtime: turn loop, LLM provider, Job runner, turn origination, quota | **Merged to `v2`** |
| **M2b** | Capabilities: MCP client, hooks, identity passing | **Merged to `v2`** |
| **M2c** | Identity: local accounts, OIDC, admin surface, web channel | **Merged to `v2`** |
| **M2d part 1** | Matrix channel adapter: sender verification, inbound dedupe, operator linking (`docs/specs/2026-09-23-v2-m2d-matrix.md`) | **Merged to `v2`** |
| **M2d part 2** | Findings retention (`docs/specs/2026-09-24-v2-m2d-findings.md`) | **Merged to `v2`** |
| **M2d part 3** | CIDR-scoped egress (`docs/specs/2026-09-24-v2-m2d-egress.md`) | **Merged to `v2`** |
| **Registry (cycles 1+2)** | Manifest registration + authorization administration (`docs/specs/2026-09-24-v2-registry-manifests.md`, `docs/specs/2026-09-25-v2-registry-authz.md`) | **Merged to `v2`** |
| **M2e piece A** | CONNECT tunnel + `credential_mode: local` (`docs/specs/2026-09-24-v2-m2e-tunnel.md`) | **Merged to `v2`** |
| **M2e piece B** | `allowed_entries` on the channel manifest, centralized channel-token minting (`docs/specs/2026-09-26-v2-m2e-allowed-entries.md`) | **Merged to `v2`** |
| **IRC channel** | Reference-vehicle adapter over the CONNECT tunnel path, in place of Signal for now (`docs/specs/2026-09-26-v2-irc-channel.md`) | **Merged to `v2`** |
| **Signal adapter** | The Signal adapter itself (signal-cli) | **Built out of tree** in `kubeclaw-channel-signal` (Rust, over a signal-cli-rest-api pod; `credential_mode: local`, `verification: adapter_attested`). It declares `Features.acks`, `tool_events`, `retractions` and `presence` (typing). **Group chats** (adapter main `9166ef0`, 2026-11-16): opt-in `KUBECLAW_SIGNAL_GROUPS` = `off` (default) / `mention` (only messages that @mention or quote-reply the bot) / `all`, with an optional group allowlist; a group message is sent as `conversation_kind = GROUP` with `conversation_ref` = the signal-cli `group.…` id and the sender as `native_identity`; replies, typing and retractions go to the group; error notices in a group are throttled. It needs core `group_policy: members` on the instance (otherwise the group sees `group_tools_disabled` as "Group chats aren't enabled for this bot."). Mention/quote shapes, group typing and the bot-ACI lookup are verified only against its fake signal-cli, not live Signal. It pins an earlier core `main`; its workspace tests (including the channel conformance suite) and its e2e against the harness cluster pass (2026-11-16). The identity interfaces it uses are `docs/specs/2026-10-09-v2-device-bound-identity.md` (G7, option A). Its open core findings are in its `docs/kubeclaw-v2-issues.md` |
| **Context-window management** | — | **Merged to `v2`** (with the follow-up fixes, items 18-21) |
| **Production install path** | `deploy/base` + production/e2e kustomize overlays, broker-only forwarding resolver (`broker-dns`), I10 post-resolution/pre-dial deny-list on Host entries, `docs/INSTALL.md` operator runbook (`docs/specs/2026-09-27-v2-install.md`) | **Merged to `v2`** (gap closure, 2026-09-28) |
| **Gap closure (bounded)** | LLM 429/overload retry, channel-web conformance + Job OOM coverage, quota administration, local group administration (from the 2026-09-27 architecture gap audit) | **Merged to `v2`** (2026-09-28) |
| **Attachments** | Blob upload server on `blob_bind`/:9001, Postgres `bytea` storage + GC, `Inbound.attachments` threaded into the turn loop, `on_attachment` firing for real at step 7, `channel-http` as the uploading reference channel (`docs/specs/2026-09-27-v2-attachments.md`) | **Merged to `v2`** (2026-09-29) |
| **Gap closure (admin batch 2)** | Authorization-audit read surface (`GET /admin/audit/authz`, `kubeclaw-admin audit authz`); user disable/enable enforced on every auth path (policy chokepoint, login refusal without an enumeration oracle, DB-anchored session revocation) | **Merged to `v2`** (2026-09-29) |
| **Gap closure (unverified ceiling, D4)** | Architecture spec §4.5's "restricted ceiling" for `verification: 'none'` channels, enforced at `authorize()` via a new per-install `unverified-ceiling` role (`docs/specs/2026-09-29-v2-unverified-ceiling.md`) | **Merged to `v2`** (2026-09-29) |
| **Gap closure (broker WebSocket, D3)** | Architecture spec §5.1's WebSocket upgrade stamping: an opt-in `websocket: true` Host catalog entry gets its credential stamped on the handshake, then becomes an idle-timed, per-entry-capped byte pipe (`docs/specs/2026-09-30-v2-broker-websocket.md`); the plain proxy path now strips hop-by-hop headers and refuses a leaked `101` | **Merged to `v2`** (2026-09-30) |
| **Gap closure (tool attachments)** | `/workspace` materialisation for tool Jobs, closing PROJECT-STATE risk 83: a coordinator-owned `kubeclaw-workspace-init` container pushes the current turn's owned attachments over the same `Api::attach` primitive that feeds the main container's stdin, gated on the existing `needs_workspace` manifest flag, capped at 8 files / 20 MiB (`docs/specs/2026-09-30-v2-tool-attachments.md`) | **Merged to `v2`** (2026-09-30) |
| **Gap closure (group 1 follow-ups)** | Broker: capability-token verification + header-strip deduped into shared helpers (behaviour-preserving), plus a closed Host-entry token-denial audit gap. Coordinator: main-container Kubernetes failures (`jobs.create`, `wait_for_pod`, `attach_and_feed_stdin`, `wait_for_exit_code`, `resolve_base_url_envs`, `secrets.create`) now fail only that tool call, matching the workspace-prep path (no spec file — `.superpowers/sdd/g1/progress.md`) | **Merged to `v2`** (2026-10-01) |
| **Capability composition (cycles 1+2)** | Workload gateway (`gateway_bind` :9003) with delegation tokens, `uses` manifests, service principals, `POST /v1/messages`, aggregated stateless `POST /mcp` (`<Y>__<tool>`, child delegations, depth bound), D0 credential check at tool dispatch (`docs/specs/2026-10-02-v2-capability-composition.md`) | **Merged to `v2`** (2026-10-03) |
| **Principal claims (G1)** | Optional signed claims (channel_verified, username, email, groups with provenance) on capability, hook, gateway-callee identity tokens and a tool-Job identity file, declared per manifest (`docs/specs/2026-10-04-v2-principal-claims.md`) | **Merged to `v2` 2026-10-04** (branch `feat/principal-claims`; plan `docs/plans/2026-10-04-v2-principal-claims.md`) |
| **Schedule lifecycle (G2)** | Model tools `kubeclaw/list_schedules` / `kubeclaw/cancel_schedule`, admin `GET /admin/schedules` + `DELETE /admin/schedules/:id` (`admin:schedules`), `kubeclaw-admin schedule list\|cancel`; soft cancel (migration 0027), cancelled wins over failed (`docs/specs/2026-10-05-v2-schedule-lifecycle.md`) | **Merged to `v2` 2026-10-04** (branch `feat/schedule-lifecycle`; plan `docs/plans/2026-10-05-v2-schedule-lifecycle.md`). Resolved defect: built-in tool results were not MCP-wrapped, so the model saw `null` for schedule_turn (pre-existing) -- fixed by wrapping in the turn loop (`mcp_wrap_builtin_result`) |
| **Turn control (G5a)** | One running turn per conversation with a FIFO queue (cap 8, at most 4 per owner, `conversation_busy`), `Inbound.control = CANCEL` (owner-only, refused on `matrix_event` and `signed_webhook`; honoured on `oidc_jwt` after full verification), admin `GET /admin/turns` + `DELETE /admin/turns/:id` (`admin:turns`) and `kubeclaw-admin turn list\|cancel`, wall-clock turn deadline `KUBECLAW_TURN_MAX_SECONDS`, best-effort MCP `notifications/cancelled`, schedules that never await a turn (`docs/specs/2026-10-05-v2-turn-control.md`) | **MERGED to v2 2026-10-06** (plan `docs/plans/2026-10-05-v2-turn-control.md`; workspace 2230/0/2, e2e 122/0/3) |
| **Background tasks (G5b)** | A capability that declares `uses.tasks` reports a task from `tools/call` (`_meta["kubeclaw/task"]`), completes it later through the gateway with its service token (`POST /v1/tasks/:external_id/complete`), the completion delivers exactly one framed follow-up turn (a synthetic `kubeclaw/task_result` tool exchange, audience before truncation) and `POST /v1/tasks/:external_id/delegation` mints a task-mode delegation so its background LLM calls run as the original user under the channel ceiling; `task` table (migration 0029), sweeper, `kubeclaw/list_tasks` + `kubeclaw/cancel_task`, `GET/DELETE /admin/tasks` (`admin:tasks`), `kubeclaw-admin task list\|get\|cancel`, `task_create` quota (`docs/specs/2026-10-06-v2-background-tasks.md`) | **MERGED to v2 2026-10-07** (plan `docs/plans/2026-10-06-v2-background-tasks.md`; workspace 2369 passed + 1 load-only flake in store migrations 0019 NOTICE capture (passes 3/3 alone; pre-existing, follow-up), e2e 126/0/3) |
| **Background tool Jobs (G5c)** | A registry tool whose manifest has `background: {deadline_seconds}` runs as a detached Job: the model gets `task <id> started: background tool <name>; to receive several tasks' results in one reply, call kubeclaw/join_tasks with their ids`, the result arrives as ONE follow-up turn through G5b's delivery worker, sweeper, model tools and admin API (same `task` table, `source = 'job'`; migration 0030); supervisor + reconciler adopt Jobs across coordinator restarts, the reaper is the only deleter; task-mode delegation for the Job's LLM calls (`via tool:<name>`); new env `KUBECLAW_BACKGROUND_JOBS_MAX` (32), `KUBECLAW_BACKGROUND_JOB_START_SECONDS` (300), `KUBECLAW_BACKGROUND_JOB_MAX_SECONDS` (86400); coordinator Role gains `jobs` `patch`; new vehicle `reference/tool-slow`; `docs/tool-author-guide.md` (`docs/specs/2026-10-07-v2-background-tool-jobs.md`; risks 198-210) | **MERGED 2026-10-07** (workspace 2463 passed, 0 failed, 2 ignored; one seed-fixture test failed once against a binary rebuilt mid-run and passed on its own re-run) |
| **Workload identity (G6a)** | A capability installed by its OWN chart in its OWN namespace: manifest `workload: {namespace, service_account}` (migration 0031), `POST /v1/service-token` trades a projected ServiceAccount token (TokenReview: audience, pod-bound, subject equality) for a service-mode delegation (`exp = min(SA exp, 15 min)`), put-time FQDN/namespace/uniqueness validation, `mint` refused and `rotate` token-less for a workload capability, `KUBECLAW_CAPABILITY_CA_BUNDLE`, the coordinator-egress capability-namespace peer, the `system:auth-delegator` binding, the reference capability-namespace NetworkPolicy, `reference/capability-external` (`docs/specs/2026-10-07-v2-workload-identity.md`; risks 211-220) | **Merged to `v2` 2026-10-08** (branch `feat/workload-identity`; gate: see the G6a merge note near the end of this document) |
| **Capability credentials (G6b)** | A workload capability's exchange also returns `broker_token` / `broker_expires_at`, naming manifest `credentials` (at most 16, schema `maxItems`) ∩ `credential:<id>` grants of `svc:<cap>` ∩ usable (`Host`/`Range`) coordinator-catalog entries, recomputed on every exchange (step 10b, `gateway/credentials.rs`), `KeyRing::mint_until`, one summary audit row (`exchanged;creds=...;withheld=...`), `503 credential_check_unavailable` on an authorizer error, a PUT warning for ungranted ids, `reference/capability-external` `external` (`docs/specs/2026-10-08-v2-capability-credentials.md`; risks 221-226) | **Merged to `v2` 2026-10-08** (branch `feat/capability-credentials`) |
| **Capability health (G6c)** | A background prober (`initialize` + `tools/list` every ~30 s with a `kubeclaw-probe` identity, `purpose: probe`), transport-level evidence from real listings (calls and hooks count only pre-response failures, spec C4), a four-state machine (unknown/healthy/degraded/unreachable, 3 consecutive failures to unreachable), a circuit breaker on BOTH tool-listing paths, and `health` in `GET /admin/registry/capabilities[/:name]` and the CLI JSON; migration 0032; typed transport errors in `HttpMcpClient`; `KeyRing::mint_probe_identity` (`docs/specs/2026-10-08-v2-capability-health.md`, plan `docs/plans/2026-10-08-v2-capability-health.md`; risks 227-232) | **Merged to `v2` 2026-10-09** (branch `feat/capability-health`) |
| **Device-bound channel identity (G7, option A)** | Verification scheme `adapter_attested` (migration `0033`): the adapter is the verifier, capped by the protected `attested-ceiling` role (seeded empty) via `kubeclaw_policy::channel_trust`; `Inbound.conversation_kind` + `attested_fingerprint` and `IdentityEvent` in the channel proto; fingerprint pinning with `needs_relink` (dequeue `identity_needs_relink`, `identity list --needs-relink` / `clear-relink`, `link-identity --fingerprint`); link codes `LINK-XXXX-XXXX-XXXX` via `kubeclaw/link_device` with two-step YES consent (2 min); `dm_only` (`group_tools_disabled`); `channel_trust` identity claim; identity audit rows; conformance advisories; vehicle `reference/channel-device` (`docs/specs/2026-10-09-v2-device-bound-identity.md`, plan `docs/plans/2026-10-09-v2-device-bound-identity.md`; risks 233-246) | **Merged to `v2` 2026-10-09** (branch `feat/device-bound-identity`) |
| **External secret backends, dynamic services, per-user credentials** | The broker's `SecretStore` is async with three backends (`file` default, `kubernetes`, `vault` KV v2; static catalog file credentials keep working through `RoutedSecretStore`) and a coordinator-only write endpoint on :8444 (`secret-admin` tokens); operator and end-user secret CRUD (`kubeclaw-admin secret|service`, `/admin/secrets`, `/admin/services`, chat `/secret` consumed before the model with a host preview and group refusal, additive proto `Redact` / `Features.redaction` / `Inbound.native_message_id`, `reference/channel-matrix` redaction); services in Postgres (migrations `0034`-`0037`) with immutable host/port/path/position, shared or per-user scope, modes A/B/C by grants `services:propose` / `services:create_own` inside an operator boundary policy; the coordinator puts a signed descriptor in the broker token and the broker re-checks owner, host binding, boundary and a private-space deny-list on every request (`/s/<uuid>`, dynamic HTTPS client, no redirects); built-in tools `kubeclaw/services_list|service_add|service_remove`; manifest `user_services` with `KUBECLAW_SERVICE_URL` and named `KUBECLAW_SERVICE_<NAME>_URL`; reference tool `reference/tool-http-request`; opt-in components `secret-backend-kubernetes`, `service-policy` and `dynamic-egress` plus `deploy/secret-namespaces` (`docs/specs/2026-10-10-v2-secret-backends.md`, plan `docs/plans/2026-10-10-v2-secret-backends.md`; risks 247-263) | **MERGED to v2 2026-10-12** (plan `docs/plans/2026-10-10-v2-secret-backends.md`; workspace 3415 passed + 1 load-only flake, e2e 203/0/3) |
| **Forgejo issues #1-#49 (admin UI and HTTP channel adapter feedback)** | 49 issues filed 2026-10-14 on the project's original (private) forge by authors building `kc-http-admin` and `kc-http-channel` against v2 (triage `docs/specs/2026-10-13-v2-forgejo-issue-triage.md`: 48 confirmed, #44 partial; plan `docs/plans/2026-10-13-v2-forgejo-issue-fixes.md`, Decisions 1-23, workstreams A auth, B admin API, C channel protocol, D conformance, E devex, F docs). Admin API conventions (JSON error body `{code,message}`, `{items,next_cursor}` pagination with `limit` default 100 max 500, item URLs, bodyless deletes); admin login throttling (per-username and per-IP, `429 login_throttled`, success resets the username counter only); admin API keys (migration `0042`; key-authenticated callers cannot mint keys); logout; read-only operator; `/healthz` on 9001/9002/broker plus tonic-health on 9000 (probes use httpGet `/healthz` on 9001); per-channel-instance OIDC (`0038`; RS256/PS256/ES256, alg from the JWK, kidless only with a single key, throttled refetch, override `jwks_url` http(s) with no redirects); admin grant names (`0039`); manifest relax (`0040`); channel instance overrides (`0041`); native identity on messages (`0043`); History; tunnel token renewal with an entries subset; conformance CLI (trigger-only checks reported not exercisable); new `docs/ADMIN-API.md`, `docs/INSTALL.md` and `docs/channel-adapter-guide.md` sections 9, 15, 16, 17, 18. Open: #6 (reference adapters lack https; gateway 9003 TLS), #9 (conversation deletion, follow-up issue), #41 (tag/publish: scripts/release.sh 0.1.0 --publish is the maintainer's step); risks in section 4 "From the forgejo issue fixes" | **MERGED to v2 2026-10-14** (pushed to forgejo; workspace 3692 passed / 0 failed / 2 ignored; full e2e green after 4 test-only harness fixes: admin_* tests bring up the control plane via `support::ensure_control_plane`, the mode_b reject-notice race, the turn_control user B quota bucket, the workload_identity assertion on the server message) |
| **Release artifacts (#41)** | Packageable `kubeclaw-proto` (the conformance crate carries package metadata but packages only once proto is on a registry), `scripts/release.sh` (dry run by default, `--publish` is the maintainer's step; since R3b-2 it also builds, smoke-checks and pushes the three core images `kubeclaw-broker`, `kubeclaw-coordinator` and `kubeclaw-operator`, `RELEASE_REMOTE` defaults to `origin` and `RELEASE_BRANCH` to `main`, so the publish needs `programme/arch-review` merged to `main` and pushed), static harness binary + container image, `CHANGELOG.md`, guide section 17 for tagged releases; consumer-fetch gate result row 2, provisional (both cargo git modes fetched from a LAN host; rerun `scripts/verify-consumer.sh --tag v0.1.0` from an external network after publishing); specs `docs/specs/2026-10-14-v2-release-artifacts.md`, plan `docs/plans/2026-10-14-v2-release-artifacts.md` | **Merged to `v2` 2026-10-14** (branch `feat/release-artifacts`); **no release is tagged or published yet** (the maintainer's step; see `CHANGELOG.md` and guide section 17) |
| **Conversation deletion (#50, follow-up to #9)** | Adapter-initiated `ChannelService.DeleteConversation{conversation_ref}` (auth like `History`; `NOT_FOUND` for missing or foreign, `ABORTED` after a 10 s busy wait, `UNIMPLEMENTED` on older coordinators): cancels running and queued turns, erases messages, summaries and attachment links, deletes unreferenced blobs, scrubs task text and the ref in tasks, schedules, services and link codes, one audit row without ref or content; migration `0044`; `channel-http` `POST /delete` vehicle; guide section 15 (`docs/specs/2026-10-14-v2-conversation-deletion.md`, plan `docs/plans/2026-10-14-v2-conversation-deletion.md`, decisions D1-D13; risks 264-271) | **MERGED to v2 2026-10-15** (branch `feat/conversation-deletion`; workspace 3721 passed, 0 failed; full e2e green) |
| **Forgejo issues #51-#90 (second round of channel-adapter and admin-UI feedback)** | 40 issues filed 2026-10-15 by the authors of `kc-http-admin` and `kc-http-channel`; fixed or documented on `fix/forgejo-issues-2` (plan `docs/plans/2026-10-15-v2-forgejo-issues-51-90.md`, binding Decisions 1-20): channel idempotency keys scoped per conversation and principal (#66, #63 ordering documented), `Inbound` size limits (#68), `OutboundEnd.conversation_ref` (#58), registering a channel instance refuses a scheme with no verifier (`verifier_not_configured`, #61), bounded JWKS lifetime (10 min TTL, 30 min stale cap, #62), `GET /admin/secrets?kind=` (#88), `501 admin_oidc_disabled` (#89), `kubeclaw-admin users`/`whoami` print JSON (#72), `startupProbe` (#57), blob mime normalisation (#74), turn lifecycle logs (#71), e2e harness refusal to delete a foreign minikube profile or container (#56), channel-web labelled as a vehicle (#79), and docs for the rest (#52 retention, #53, #55, #65, #70, #73, #75-#78, #80, #82-#87, #90); risks 272-280, deferred issues in the §4 list below | **MERGED to `v2`** (2026-10-15; gate: workspace 3794 passed, e2e 252 passed + the 2 gate-run failures fixed and re-run green) |
| **Structured tool-call approvals** | `Features.approvals` (`ApprovalRequest` / `ApprovalResolved` frames, `CONTROL_APPROVE` / `CONTROL_DENY` bound by `approval_id` and `arguments_sha256`), the user API `/v1/approvals*` on the admin listener (session token or a `kcak_` key created with `approvals: true`, Server-Sent Events stream), the operator surface `/admin/approvals*` (grant `admin:approvals`, deny only), table `approval_request` (migration `0070`), `kubeclaw-admin approval`, the channel-http vehicle and the conformance check `approval_control_wellformed` (`docs/specs/2026-11-20-v2-structured-approvals.md`) | **MERGED to main 2026-11-20** (full e2e gate 138/138 files; task_complete_hook and tunnel passed on re-run after cluster load timeouts); the text `/approve` flow is unchanged |
| **Tool-call rationale** | An optional `kubeclaw_rationale` property injected into every model-visible tool definition (`turn/rationale.rs`), stripped and sanitized at collection (one line, at most 500 characters), carried beside the call and never in the arguments, the digest or the tool's input; shown as untrusted model text in `approval_request.rationale` and `authz_audit.rationale` (migration `0071`), the `rationale` JSON field on `/v1/approvals*` and `/admin/approvals*`, `GET /admin/audit/authz`, proto `Approval.rationale` (15) and the chat prompt line `The assistant gave this reason (unverified): "..."`; knob `KUBECLAW_TOOL_RATIONALE=on\|off` (default on) (`docs/specs/2026-11-21-v2-tool-call-rationale.md`) | **Merged to `main` 2026-11-21** (branch `feat/tool-rationale`; companion kc-approval-ui change shown in that repository) |
| **Subagents** | Coordinator-run agent loops: `kubeclaw/run_agent` (foreground, parallel-eligible, the report is the tool result) and `kubeclaw/start_agent` (background, a task with source `agent`, delivered by the follow-up path and joinable with `kubeclaw/join_tasks`); operator profiles (`agent_profile`, at most 20, seeded `general`) with `admin:agent_profiles`, `admin:agent_runs` and `kubeclaw-admin agent-profile` / `agent-run`; the `agent:<name>` resource, `agent_run` quota kind and `agent_run` rows with lineage (`authz_audit.agent_run_id`, `_meta["kubeclaw/agent_run_id"]`, `turn_kind: "agent_run"` in the two tool-hook schemas); fixed texts `agent profile not available`, `subagent limit reached for this turn`, `too many subagents are running; try later`; `KUBECLAW_AGENT_MAX_PER_TURN` (8), `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS` (3600), `KUBECLAW_AGENT_MAX_BACKGROUND` (50); migrations `0072_agent.sql` and `0073_agent_hardening.sql` (chain depth, `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (3), per-model windows `KUBECLAW_MODEL_CONTEXT_WINDOWS`, guarded previews, run lineage on gateway calls, parallel inner calls; spec `docs/specs/2026-11-23-v2-subagent-hardening.md`); typed failures `agent_failed`, `agent_timed_out`; e2e `subagents`. Spec `docs/specs/2026-11-21-v2-subagents.md`, plan `docs/plans/2026-11-21-v2-subagents.md`. Merged to `main` 2026-11-22 (branch `feat/subagents`). Closes the core half of scenario #3. |
| **Tool output defences** | Operator-managed tool output rules (redact or withhold literal or regex matches, `admin:tool_output_rules`, `/admin/tool-output-rules`, `kubeclaw-admin` CLI), applied at every tool-result path, a foreground output cap `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`, audit rows and action-only metrics (`docs/specs/2026-11-29-v2-tool-output-rules.md`) | **Merged to `main` 2026-11-29** (branch `feat/tool-output-rules`) |
| **Runtime visibility** | Metrics for the turn loop and LLM calls, the Postgres pool, the background loops (alive, last success, pass results) and the six outbox backlogs; `KUBECLAW_DB_MAX_CONNECTIONS`; a database-aware `/readyz` readiness probe on 9001; opt-in broker metrics (`KUBECLAW_BROKER_METRICS_BIND`, `broker-metrics-ingress`) (`docs/specs/2026-11-29-v2-runtime-visibility.md`; INSTALL "Metrics"). Addresses the thin-metrics, shallow-readiness and fixed-pool gaps; no numbered risk covered them | Merged to `programme/arch-review`; **not merged to main**. Full gate 166/166 files, 899 passed (gate run log; not otherwise recorded in the repository) |
| **Central admin authorization** | The admin listener's routes are declared in one access table (`kubeclaw_coordinator::admin::route_table()`, `admin/access.rs`: `Public`, `Authenticated` (optionally handler-enforced) or `Grant`) and one middleware authenticates and authorizes before any handler runs, so a route cannot exist without an access entry. Ordering change: on grant-gated routes 401/403 now precede body and query validation, and `/v1/approvals*` answers an unauthenticated malformed request 401; no change to who may do what. `docs_admin_api.rs` now checks ADMIN-API.md headings against the table in both directions (`docs/specs/2026-11-29-v2-central-admin-authz.md`) | Merged to `programme/arch-review`; **not merged to main**. Full gate 166/166 files, 899 passed (gate run log; not otherwise recorded in the repository) |
| **Retention** | An always-on `retention` loop (first pass 5 minutes after start, then hourly; 5000 rows per batch, at most 20 batches per class per pass) prunes operational rows: `authz_audit` (`KUBECLAW_RETENTION_AUDIT_DAYS`, default keep), finished rows of the lifecycle and task-event outboxes (`KUBECLAW_RETENTION_OUTBOX_DAYS`, **default 30 days, the one default that newly deletes data**), the raw result of undeliverable or refused tasks (`KUBECLAW_RETENTION_TASK_RESULT_DAYS`, default keep; `task.result_pruned_at`), finished agent runs (`KUBECLAW_RETENTION_AGENT_RUN_DAYS`, default keep) and unreferenced blobs older than 1 hour (every pass). Migration `0090`; counter `kubeclaw_retention_deleted_total{class}`. Conversation data is still kept until deleted or erased (risk 33 stays open); task rows are never deleted (risk 185 stays open for the shells); blobs still live in Postgres (`docs/specs/2026-11-29-v2-retention.md`; INSTALL "Retention") | Merged to `programme/arch-review`; **not merged to main**. Full gate 167/167 files, 900 passed (gate run log; not otherwise recorded in the repository) |
| **Postgres safety net** | Bundled Postgres `strategy: Recreate`; opt-in `deploy/components/postgres-backup` (PVC, scripts ConfigMap, nightly CronJob with verified, pruned dumps, egress NetworkPolicy; bundled Postgres only); hand-applied `deploy/reference/postgres-restore-job.yaml`; INSTALL "Backup and restore" (limits, sizing, restore, rollback to an older schema, disaster recovery, other state, external PostgreSQL) and "Upgrading"; Postgres minimum stated as 15. Partly addresses the single-pod-Postgres and no-backup gaps (no numbered risk covered them; risk 81 notes blobs growing backups). The restore is exact (one transaction replaces schema `public`; rollback to an older schema verified in docker with the real migrations). **Still open:** replication, high availability and point-in-time recovery (external PostgreSQL is the documented route), off-site copies (the claim is in-cluster), a restore of a long-running cluster is a rollback of revocations, schedules and managed-volume rows (INSTALL "After a restore"), (`docs/specs/2026-11-29-v2-postgres-safety-net.md`). The post-restore sweep hold, once listed here as open, is built (data governance part D: `restore.sh` writes `kubeclaw_restore`, `volume orphans list|release`, risks 427-428) | Merged to `programme/arch-review`; **not merged to main**. This cycle's own gate is not recorded in this document; the next cycle's full gate (which includes it) was 170/170 files, 937 passed (gate run log; not otherwise recorded in the repository) |
| **CI and doc tests** | `scripts/ci.sh` (jobs `lint`, `test-core`, `test-coordinator-lib`, `test-coordinator-it k/n`, `docs`, `backup-scripts`, `packaging`) called one line per job by `.github/workflows/ci.yml`; formatting and clippy ratchets (`scripts/fmt-baseline.txt`, `scripts/clippy-baseline.txt`) that fail only on regressions; a manual, unverified `e2e.yml`; the e2e doc tests (`e2e/tests/docs_*.rs`, plus the helper self-test `docs_support_selftest.rs`) share `e2e/tests/support_docs` (failures show the closest passage); derived checks `crates/coordinator/tests/docs_derived.rs` (CLI subcommands, manifest fields) (zero undocumented CLI paths and manifest fields; the exemption lists were emptied by the docs phase); `docs/DOC-TESTS.md`. | Merged to `programme/arch-review`; **not merged to main**. Full gate 170/170 files, 937 passed (gate run log; not otherwise recorded in the repository). Not run on a hosted runner (risk 16). |
| **Store boundary** | All production SQL of the coordinator and the policy crate moved verbatim into `kubeclaw-store` (113 sites in 43 files; new modules `quota`, `authz_grants`, `fixture`, `db`; 9 store functions shared by sites with identical SQL); mixed transactions stay coordinator-owned over `&mut PgConnection`; guard `production_sql_lives_in_the_store` asserts zero sites; rule in `crates/store/src/lib.rs` (`docs/specs/2026-11-30-v2-store-boundary.md`) | Merged to `programme/arch-review`; **not merged to main**. Full gate 170/170 files, 937 passed. |
| **God-module split** | `jobs/k8s/` directory module (pure move), `turn/body.rs` (`run_turn_body` 798 to 419 lines at the merge, 467 after regrowth, 367 after remediation R3a; five extracted phases), library startup stages in `server/` (`build_wiring` / `serve`; binary `run_server_inner` 28 lines); every `include_str!` wiring self-test replaced by behavioural tests (`server_wiring`, `server_serve`, `startup_modes`, `secret_chat`). Lengths as printed by the ratchet after remediation R3a (`docs/specs/2026-12-02-v2-structure.md`): `run_turn_body` 367 (target <= 400 met), `run_turn_inner` 195 (<= 210 met), `serve` 184 (<= 200 met), `build_wiring` 244 (<= 350 met). A function-length ratchet (`fn_length_ratchet`, a coordinator unit test over every `crates/*/src/**/*.rs`; baseline `scripts/fn-length-baseline.txt`, 33 frozen entries; 108 functions of 100+ lines are measured) keeps every function at or under max(200, its baseline) and only `kubeclaw-admin.rs::run` (2179 lines, a flat CLI dispatch) is exempt at a ceiling (risk 449). Still over 200 and frozen at their lengths: `approval_gate` 345, `admit_tool_call_steps` 321, `dispatch_external_tool_call` 428 in `turn/mod.rs`, and about 25 others (`docs/specs/2026-11-30-v2-god-module-split.md`) | Merged to `programme/arch-review`; **not merged to main**. Full gate 170/170 files, 936 passed. |
| **Durable turns** | A `turn` row (migration `0091_turn.sql`) mirrors every turn from admission to end, for all four sources (inbound, scheduled, task follow-up, grouped follow-up); an inbound row is written in the same transaction as its dedupe key. Restart recovery (before the gRPC listener serves, then the 30 s `turn_recovery` loop, which also resumes a dead owner's running turn) resumes a `queued` inbound row younger than `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` (default 900) under its original turn id through the dequeue checks, and ends every other unfinished row of a dead owner: a running turn, scheduled firing or follow-up that is not resumed becomes `interrupted` with an End carrying the new code `coordinator_restarted` (not re-run; superseded in part by "Turn resume" below); a graceful shutdown releases the leases. `turn_lease` renews, retention class `turn` (`KUBECLAW_RETENTION_TURN_DAYS`), metrics `kubeclaw_turns_recovered_total` and `kubeclaw_turn_rows_unfinished`. Follow-ups not done: multi-replica coordinators are still unsupported (slots, live-turn state and activity buffers are per process); a non-acks End for an interrupted turn is lost if a second restart comes before an adapter attaches; an interrupted turn may have partly completed (tools are never re-run) (`docs/specs/2026-11-30-v2-durable-turns.md`). Fencing (coordinator HA R2): a turn whose lease renewal is unconfirmed for 40 s stops itself (`outcome="fenced"`; when its row is still the process's own it instead ends `interrupted` with an End coded `lease_lost`), and every turn-attributed database write is rejected once another process owns the turn; side effects outside Postgres are not undone, and a usage row of a call in flight is still recorded. Dead-owner recovery (coordinator HA R3): pending approvals are cancelled per recovered turn and for dead owners, and a pending approval with no turn or agent run is cancelled 30 s after its expiry, instead of all at startup | Merged to `programme/arch-review`; **not merged to main**. Full gate 171/171 files, 937 passed. |
| **Turn resume** | A turn that was `running` when the coordinator stopped (inbound, scheduled, task follow-up, grouped follow-up) whose input was committed is continued from its durable transcript under its ORIGINAL turn id after a restart (migration `0093_turn_resume.sql`: `turn.resume` JSON record, no text, and `turn.resume_count`). Recovery claims the rows of dead owners (instance lock free, heartbeat older than 15 s, no instance row, or a lapsed lease) at startup and on every 30 s pass (two phases at startup; the scheduler and the task loops wait for phase 1, capped at 30 s); each resumed row is re-admitted by per-kind gates (principal active, no re-link needed, group refusal, instance, schedule and tasks still valid, no user cancel, conversation not advanced, input not retracted, not a covered turn), re-emits its Start, closes dangling tool calls with "it may or may not have completed" (or the approval text) and runs the model loop on; a scheduled firing that crashed before its prompt was stored is re-run from scratch. A SIGTERM leaves running rows `running` (leases released) so the next process resumes them. Bounds `KUBECLAW_TURN_MAX_RESUMES` (default 3, `0` = the old behaviour) and `KUBECLAW_TURN_RESUME_MAX_AGE_SECS` (default 3600); metric `kubeclaw_turn_resumes_total{kind,outcome}`; no new activity event. Tools are never re-run. Scenario "Long-running autonomy across restarts" is `present` (`docs/specs/2026-12-01-v2-turn-resume.md`; risks 411-420). Tests: e2e `restart_recovery` (SIGKILL and rollout restart mid tool call), coordinator `turn_resume.rs`, store tests, doc pins `docs_turn_resume.rs` | Branch `feat/turn-resume` (programme/arch-review phase 3, scenario 3); **not merged to main**. |
| **Data governance** | Conversation retention (`KUBECLAW_RETENTION_CONVERSATION_DAYS`, per-instance `conversation_retention_days`; whole idle conversations erased through the audited erase, per-conversation `retention_hold`, `GET /admin/retention/conversations/preview`), a streaming audit export (`GET /admin/audit/authz/export`, NDJSON, 5 s prefix cutoff), user self-erasure (`/forget-me` then `ERASE ME` in a direct conversation, opt-in `KUBECLAW_SELF_ERASE`, one shared `principal_erase::erase_principal` with the admin erase) and a post-restore orphan-PVC sweep hold (`restore.sh` writes `kubeclaw_restore`; `volume orphans list\|release`). Migration `0094`; metrics `kubeclaw_retention_deleted_total{class="conversation"}`, `kubeclaw_self_erase_total{outcome}`, `kubeclaw_volume_orphan_sweep_held`; risk 33 reworded (partially mitigated, open) and risks 421-428 (`docs/specs/2026-12-01-v2-data-governance.md`; INSTALL "Retention", "Audit export", "Backup and restore") | Branch `feat/data-governance`; merged to `programme/arch-review`, **not merged to `main`**. e2e `self_erase`, `audit_export`, `sweep_hold` written, cluster run by the coordinator session |
| **Extension SDK** | `kubeclaw-capability-sdk` (`crates/capability-sdk`: identity claims and verification, purpose-fenced verifiers, the typed hook arguments and results, feature `fetch` `KeyClient`, feature `mint` signing `KeyRing`) and `kubeclaw-channel-sdk` (`crates/channel-sdk`: `ChannelLink`, backoff, the coordinator link); the broker depends on the capability SDK (newtype `KeyRing`, `SecretAdminVerify`; golden token bytes pinned), the capability harness depends on it instead of the broker, and four capability vehicles (`echo`, `summarise`, `external`, `auth-proxy`; all four load keys through `KeyClient` and choose the verifier per request, fail closed, since R3b-1) and two channel vehicles (`webhook`, `device`) are ported. One versioning policy (guide section 17) covers proto, both SDKs and both harnesses; `scripts/check-packaging.sh` packages all five crates in one `cargo package` run and builds out-of-tree consumers; `scripts/release.sh 0.1.0` dry-runs the whole release; `CHANGELOG.md` `[0.1.0]` is restructured (Consumers, Operator changes). Risks 429-433 (`docs/specs/2026-12-01-v2-extension-sdk.md`) | Branch `feat/extension-sdk`; merged to `programme/arch-review`, **not merged to `main`**. **Not built:** the tag and the publication: the maintainer runs `scripts/release.sh 0.1.0 --publish` (the only remaining item of the scenario "Extension ecosystem"); satellite repositories are not migrated; no TypeScript SDK (the JOSE recipe in capability guide 5b stands in) |
| **External agent-run API** | `POST /v1/agent-runs`, `GET /v1/agent-runs[/:id]` (bounded long-poll `?wait=`), `POST /v1/agent-runs/:id/cancel` and `DELETE /v1/agent-runs/:id` on the admin listener, for a user's session token or API key (own runs only); `kubeclaw-admin run start|list|get|wait|cancel|delete`. Background runs started by `AdmitOrigin::Api` through `admit_core`, anchored on the system channel `kubeclaw-api` (type `api`, created at startup when `KUBECLAW_AGENT_RUN_API=true`, reserved against manual creation), authorized under that channel so a start needs the user's grants, a role bound to the channel instance and the instance's `ceiling_role` (fail closed otherwise, `403 api_not_permitted`); idempotent by `Idempotency-Key` (a UUIDv5 run id); the API cap `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL`; budgets and quotas on `kubeclaw-api`; no delivery or channel notice for these runs; the metric `kubeclaw_agent_api_runs_total{outcome}`; migration `0096` (`started_by` accepts `api`). A client outside the cluster reaches it only through an operator-built proxy that forwards `/v1/agent-runs*` and `/v1/approvals*` and never exposes 9002 wholesale (INSTALL "The agent runs API", "Reaching it"; risk 446). Risks 434-440 (`docs/specs/2026-12-02-v2-agent-run-api.md`) | Branch `feat/agent-run-api` (on `programme/arch-review`), phase 3 scenario 6; **not merged to `main`**. The scenario "External run-agent API" is `present`. **Not built:** attachments on a start, reading a run's transcript, an event stream, multi-replica coordination |
| **Delegated access, build step 1 (`docs/specs/2026-12-05-v2-delegated-access.md`, branch `feat/delegated-access`)** | `access_grant` table and `"user".integration` (migration `0102`), the `crate::delegation` helper (`visible`, `can`, `resolve_user`, the session-only guard), operator routes `GET\|POST /admin/access-grants` and `DELETE /admin/access-grants/:id` (new resource `admin:access_grants`; per-scope install-wide operator right; `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS`), `PUT /admin/users/:username/integration`, `GET /v1/access-grants`, `GET /v1/delegated/users`, own and delegated usage (`GET /v1/usage`, `GET /v1/delegated/usage?user=`), `kubeclaw-admin access-grant` and `user set-integration`. Built: step 1, plus step 2 (cycle 2): the delegated READS `GET /v1/delegated/approvals` (+ `/:id`, `/events`), `/v1/delegated/activity/turns` (+ `/events`; status level only) and `/v1/delegated/runs` (+ `/:id`; a direct tool call's arguments and result withheld). Cycle 3: delegated DECIDING: `POST /v1/delegated/approvals/:id/decision` (foreground and parked), `can_decide` plus `arguments` and `arguments_sha256` for a delegate with `approvals_decide` AND their own `invoke` on the tool resource (`tool_grant_required` otherwise), `Surface::Delegate` / resolution `delegate` / `decided_by` (migration `0103`), the first-delivery argument audit row; the "delegated approvers" follow-up of the approvals spec is built (D17 kept). Cycle 4: `GET /v1/delegated/audit` (`audit_read`; principal-set query `audit::list_authz_audit_for`, the operator route's keyset paging and filters). The core part of the feature is complete. NOT built: the kc-approval-ui page | **In progress** (cycles 1 to 4 on the branch, core complete; UI pending; not merged) |
| **API programme, cycle B: errors and strict input (`docs/specs/2026-12-06-v2-api-consistency.md` conventions 4 and 5; plan `docs/superpowers/plans/2026-12-06-api-programme-cycleB.md`, branch `api/cycle-b`)** | Findings C-12, C-14, C-15, C-16, C-23 of `docs/reviews/2026-12-06-api-review.md`. One JSON error envelope guaranteed at the router (`admin/envelope.rs`: fallback 404, 405 with `Allow`, 408, 413, panics and every extractor rejection; the bodiless `401` of a failed login is the one exception); strict extractors (`StrictQuery`, `StrictJson`, `AdminPath`, `NoParams`) on every route of the table, so an unknown parameter is `400 unknown_parameter` and an unknown field `400 unknown_field` everywhere; the registry of codes `admin/codes.rs` (one status per code, default `Retry-After`; `AdminError::new` refuses an unregistered code in debug builds; a test pins the source and the `### Error codes` table of ADMIN-API against it); every generic `bad_request` and `conflict` replaced by a specific code; `Retry-After` on every `429` and retryable `503`; `volumes_unavailable` is `503` on every route. `tests/api_conventions.rs` now lists EVERY route of `route_table()`. Carried from cycle A: the drift test drives `run_agent` and `start_agent` (with and without attachments) through the real gate with a guard that asks, and its filter no longer hides credential or volume asks; the comment stripping of `delegated_read_audit.rs` is literal-aware. Breaking changes: CHANGELOG 0.1.0 "API". Client changes of sibling repositories are listed in the cycle's report. | Built on `api/cycle-b`; **merged to `main`** (cycle B). |
| **API programme, cycle D part 1: time, lists, filters on every route (conventions 6, 7 and 9; plan `docs/superpowers/plans/2026-12-06-api-programme-cycleD1.md`, branch `api/cycle-d`)** | Findings C-03, C-18, C-24. One timestamp helper (`admin/timefmt.rs`: `rfc3339`, `value`, `instants`, `ser::dt` / `ser::opt` for `serialize_with` on view structs, `instant_param` for `since` / `until`) used by every view of the listener: RFC 3339 UTC, `Z`, exactly milliseconds, in bodies, SSE frames (`ApprovalView`, activity events) and the NDJSON export; the channel protocol's own frames and the blob listener's renewal (`expires_at` in unix seconds) are untouched. Durations end `_secs` (`deadline_secs` of the run and tool-call start bodies, the agent profile's `timeout_secs` / `default_deadline_secs`, `age_secs`); the registry manifests keep their published `timeout_seconds` keys (a question for cycle G). One filter vocabulary (`user`, `channel_instance`, `status`, `since` / `until`, `from_date` / `to_date`; `unowned=true` replaces `owner=none`); an unknown `user` is `404` naming `user` everywhere. Keyset SQL for volume instances and group members (`instances_page`, `get_group_members_page`); `GET /v1/activity/turns` pages like the delegated list. `tests/api_conventions.rs` marks every GET route `collection()`, `report()`, `single()` or `stream()`, seeds three rows of every collection with every optional instant set (`tests/api_conventions/seed.rs`) and checks instants, paging and the filter vocabulary on the whole table. CLI flags renamed, `run list` / `tool-call list` follow every page. Breaking changes: CHANGELOG 0.1.0 "API". | Built on `api/cycle-d`; **merged to `main`** (cycle D). |
| **API programme, cycle D part 2: verbs and objects (conventions 3 and 8; plan `docs/superpowers/plans/2026-12-06-api-programme-cycleD2.md`, branch `api/cycle-d`)** | Findings C-02, C-05, C-08, C-25. Cancel is `POST .../cancel` on tasks, turns, schedules and (new, operator) agent runs; the three cancel-by-DELETE routes are gone. `DELETE` answers `204` and repeating it is `204` wherever nothing is kept to tell an unknown id from a deleted one; `PUT` secrets and credential mints answer `201` on create. One user reference `{id, username, integration}` (`admin/userref.rs`, one batched lookup per page; unresolved: `{id, username: null, integration: false}`, none: `null`) replaces `user_id` + `username`, `principal`, `owner` strings and the operator approval `user` string. `status` replaces `state` on approval objects (the channel protocol keeps `state`), activity and volume instance objects; `turn_id` is `id` on turn objects. One run view (`admin/run_view.rs`) with `kind`, `terminal`, `user`, boolean `approvals` and `approval_count`. `tests/api_conventions.rs` checks user references and removed keys on every response, the verbs over the route table and the run key sets. Breaking changes: CHANGELOG 0.1.0 "API". | Built on `api/cycle-d`; **merged to `main`** (cycle D). |
| **API programme, cycle F: caller discovery and operator answers (O9, findings F-02 and F-06, RBAC review "operability"; plan `docs/superpowers/plans/2026-12-06-api-programme-cycleF.md`, branch `api/cycle-f`)** | `GET /v1/tools` and `GET /v1/agent-profiles` (`admin/discovery_routes.rs`, `turn/agent/discovery.rs`): what the caller could start now, computed by the SAME functions the starts use (`tool_callable`, `authorize_start`, `visible_registry_tools`, `mode_allowed`, `model_allowed`, `effective_tools`) under `policy::DryRun`, a non-auditing view of the engine, so a listing writes no audit row; two consistency tests (listed <=> a start does not answer `tool_not_available` / `agent_not_available`) over every tool and profile of a world and every credential kind; a tool-scoped key reaches `GET /v1/tools` (the confinement list gained exactly that route). Operator answers: `GET /admin/users/:username/effective-permissions` (grants with provenance from roles, bindings and groups; ceiling and effective set per channel instance; delegated grants; key counts) and `POST /admin/authz/check` (dry run: `authorize` is `decide` plus the audit row, `PolicyEngine::evaluate` is `decide` alone, so they cannot disagree; a matrix test drives both); access class `read admin:roles` + `admin:users` + `admin:groups` (+ `admin:channel_instances`, `admin:channels` with a channel), stated in the module header as the reads an operator needs to derive the answer. "Who can see a user" is `GET /admin/users/:username/watchers` (delegates from the access grants, `null` without `read admin:access_grants`, plus the operators who hold read on `admin:approvals|turns|agent_runs|tasks|usage|audit|conversations|*`, from one provenance query). Listings load the caller's grants and the API ceiling once per request (`policy::DryRun::preloaded`, `DecisionContext`); `GET /v1/agent-profiles` lists registry tools only and dials no capability; a non-auditing engine is refused wherever an action is authorized (`require_auditing`). CLI: `tools mine`, `agent-profiles mine`, `user permissions`, `user watchers`, `authz check`. The OpenClaw example logs when its profile is not available. The RBAC review's operability gap ("no command to answer what can user X do or who can see user X") is closed. Not built: credential names in tool listings (a caller cannot learn them elsewhere), a profile's `approvals` variant of its tool list (the list is for a start without `approvals`). | Built on `api/cycle-f`; **not merged**. |
| **API programme, final state (cycles A to G; `docs/specs/2026-12-06-v2-api-consistency.md` section 6 "As built"; plan `docs/superpowers/plans/2026-12-06-api-programme-cycleG3.md`)** | The admin listener follows twelve conventions (prefixes, paths, verbs, errors, strict input, lists, filters, objects, time, streams, credentials, evolution), each pinned by a test over the route table (`tests/api_conventions.rs`, `tests/admin_access_table.rs`; the last two static siblings of path parameters were renamed, `/admin/volume-orphans` and `/admin/identity-relinks/clear`, and a test forbids a keyword in a parameter position). One error envelope with a registry of codes; strict input; `GET /v1/session` (caller, credential, permissions, `features`, `version`); `/v1/api-keys`, `/v1/password`, `/v1/audit`; one SSE protocol for six streams plus run event streams; `GET /v1/tools`, `GET /v1/agent-profiles`, effective permissions, authz dry run, watchers. The reference is an OpenAPI 3.1 document of all 176 operations (`GET /v1/openapi.json`, `docs/openapi.json`, `kubeclaw-admin openapi [--offline]`) checked by traffic validation over every route test (`500 openapi_violation`), with `x-kubeclaw-stability` per operation; `docs/API-COMPATIBILITY.md` states what is stable (`/v1` from the 0.1.0 tag; `/admin` may change; the `deprecated` machinery exists and is unused). `docs/ADMIN-API.md` restates the conventions and has "Probes and metrics". Owner decisions O1 to O14 are built or recorded; risks 481 to 493. | **Built; merged to `main` through cycle F, cycle G on `api/cycle-g`** (merge to `main` is the owner's). **Not built:** a `scopes` key model, `ETag`/`If-Match`, `/v1/limits`, webhooks, a transcript over HTTP, a renaming of CLI verbs, capability tools in `/v1/agent-profiles`, credential names in `/v1/tools`, a four-eyes rule (risks 481, 488 to 493) |
| **Self-host first run** | `scripts/quickstart/{up,chat,status,down}.sh` install KubeClaw on a private minikube profile `kubeclaw-quickstart` from the checkout in one command (five content-tagged images, `deploy/overlays/quickstart` with demo or real-model components, a one-shot `operator` pod seeds the admin and registers channel `quickstart` and user `me`); `chat.sh` talks to the in-cluster `channel-http` adapter through a 127.0.0.1 port-forward (single-user host only). Measured: first cold run about 19 min, cached re-run 174 s. Tests: `scripts/tests/quickstart_test.sh` (in `scripts/ci.sh docs`), `quickstart_bootstrap_test.sh` (docker, manual), `e2e/tests/quickstart.rs` (manual, `KUBECLAW_E2E_QUICKSTART=1`). Remediation R3b-2 added the Helm chart `charts/kubeclaw` (INSTALL "Install with Helm") and the core images in `release.sh`. Still partial: the images are not published (the maintainer's `scripts/release.sh 0.1.0 --publish`, which needs `programme/arch-review` merged to `main` and pushed), the quick start covers minikube only, no browser UI (`docs/specs/2026-12-01-v2-selfhost-first-run.md`, `docs/specs/2026-12-02-v2-release-chart.md`, `docs/scenario-gaps.md`). | **Built on `feat/selfhost-first-run`, not merged to `main`** |
| **Signal bus and admin cancel flag (coordinator HA R6)** | One dedicated Postgres LISTEN connection per coordinator (loop `signal_bus`; gauge `kubeclaw_signal_bus_connected`, counter `kubeclaw_signal_bus_reconnects_total`) delivers short change notifications (cancel, registry generation, `/mcp` cancel and others) and every consumer keeps its poll; migration `0113` adds `turn.cancel_requested_at/_by`; an admin cancel records the request on the turn row and the owning coordinator applies it (loop `turn_cancel_poll`, 2 s); highest accepted risk stays 502. | `crates/coordinator/src/signal_bus.rs`, `crates/coordinator/src/turn/cancel_poll.rs`, `crates/store/src/signal.rs`, `crates/coordinator/src/admin/turn_routes.rs` |
| **Approvals through rows (coordinator HA R8)** | A tool-call approval is decided by one atomic update of its `approval_request` row with its audit row (the user's `/approve` code, channel controls, `/v1/approvals`, delegates, the operator's deny); the waiting turn learns of the decision from the row (a change notification, with a 2 s poll as the safety net) and the tool runs only after it has read `approved`. Migration `0116` adds `approval_request.owner_subject`, the live-code index and `approval_event` (one id sequence; deferred triggers write one event and one notification per creation and per state change); approval stream ids are decimal event ids that survive restarts; the failed-code limiter also guards live codes; a decision answers `200`, never `202`; reading an approval never writes. Full-stop release (migration 0116); highest accepted risk stays 502. | `crates/store/src/approval_request.rs`, `crates/store/src/approval_event.rs`, `crates/coordinator/src/turn/approval_wait.rs`, `crates/coordinator/src/turn/approval.rs`, `crates/coordinator/src/admin/approval_stream.rs` |
| **Outbound delivery and credential re-check (coordinator HA R9)** | Every directly admitted inbound message re-reads its credential before any effect: a stale, deleted or unreadable credential refuses it with the coded End `session_revoked` and consumes nothing; rotating or deleting a channel instance's credential bumps `channel_instance.credential_generation`. A resumed turn's End, when no adapter has attached since the process started, is buffered (or stored, for `acks` instances) instead of dropped, and the next attach receives it. Migrations `0117` and `0118` add `channel_session`, `channel_instance.credential_generation`, the columns `kind`, `seq`, `redeliver`, `sent_at`, `claimed_by`, `origin_session` and state `sent` on `channel_outbound`; the instance-row prune runs in its own loop (first pass about 5 minutes after start, then hourly). Full-stop release (migrations 0117 and 0118); highest accepted risk stays 502. | `crates/store/src/channel_session.rs`, `crates/store/src/channel_outbound.rs`, `crates/coordinator/src/channel/outbound_route.rs`, `crates/coordinator/src/channel/session_watch.rs`, `crates/coordinator/src/replica_prune.rs` |
| **Call forwarding and live approval arguments (coordinator HA R10)** | A gateway call whose turn is held by another coordinator process is handed to that process, and a delegate's or owner's list of approvals reads the pending arguments the holder keeps; the activity list and detail of a turn held elsewhere are answered by the holder, with the fields that need the live event buffer `null` where the answering process has none. `status=expired` lists a pending approval past its deadline and `status=pending` no longer does; an approved tool call whose turn was lost does not run, and its `approved_not_run` audit row names the deciding surface. New answers: 421 `not_owner` between processes and 503 `owner_unavailable`. Four new metric series and the `peer_check` loop. No migration; highest accepted risk stays 502. | `crates/coordinator/src/forward.rs`, `crates/coordinator/src/gateway/forward_step.rs`, `crates/coordinator/src/gateway/peer_routes.rs`, `crates/coordinator/src/admin/activity_forward.rs`, `crates/coordinator/src/admin/live_peer.rs`, `crates/coordinator/src/peer_check.rs` |
| **Active mode (coordinator HA R11)** | `KUBECLAW_COORDINATOR_MODE=active` is a supported, documented setting (INSTALL "Running several coordinators (active mode)"; `docs/specs/2026-12-11-v2-coordinator-ha.md`). The opt-in component `deploy/components/coordinator-ha` (3 replicas, `RollingUpdate` `maxSurge: 1` / `maxUnavailable: 0`, grace 165 s, topology spread, PDB `maxUnavailable: 1`, `KUBECLAW_POD_IP`) and the chart values `coordinator.ha.*` set it up; the reference deployer Role gains `poddisruptionbudgets` `get, create, patch`. Migration `0119` (partial index on `schedule.last_turn_id`, column `agent_run.activity_turn_id`). A drain (`KUBECLAW_COORDINATOR_DRAIN_SECONDS`, `0..=600`, default 120 in active mode) hands a stopping coordinator's work to peers; the release and mode gate keep a release that carries a migration, and a switch between the modes, a full stop (`/readyz` `waiting for a full stop: ...`), and a database newer than the binary exits 70; active mode refuses listener TLS and a missing `KUBECLAW_POD_IP` (exit 70); peers address each other with `x-kubeclaw-forward-to` (421 `not_owner`); the activity list reads rows on every coordinator, the detail and per-turn stream go to the owner; every connection has an `application_name` and the LISTEN connection is probed. The e2e HA profile (3 replicas, `kubeclaw-e2e-2`, replaces shard 2 while it runs) carries the `ha_*` suite. The hidden `KUBECLAW_UNSTABLE_ALLOW_ACTIVE` gate is gone. Full-stop release (migrations 0113 to 0119); new accepted risks 503 to 512 (the residual risks of the spec's section 6), risks 169, 390 and 420 rewritten. | `crates/coordinator/src/server/release_gate.rs`, `crates/coordinator/src/server/drain.rs`, `crates/coordinator/src/replica.rs`, `deploy/components/coordinator-ha`, `charts/kubeclaw/templates/deployments.yaml`, `e2e/manifests-ha`, `e2e/tests/ha_*.rs` |
| **Conversation database slot (coordinator HA R7)** | A conversation runs one turn at a time at the database level: migration `0114` adds the unique index `turn_one_running_per_conversation_idx`, `turn.queue_seq`, `turn.admitted_by`, `turn.owner_subject`, the turn kind `maintenance` and a trigger that notifies when a `running` or `queued` row ends; startup ends older duplicate `running` rows of a conversation `interrupted`; `/stop`, conversation delete and user erase also flag the rows; a schedule fire or task delivery on a busy conversation is deferred; highest accepted risk stays 502. | `crates/store/src/turn_slot.rs`, `crates/coordinator/src/turn/db_slots.rs`, `crates/coordinator/src/channel/admit.rs`, `crates/coordinator/src/turn/maintenance.rs` |
| **Capability-started background agent runs** | A capability holding a Task-mode delegation starts background agent runs under its running task with `POST /v1/agent-runs` and `background: true` (`202`, run id = the child task id; `Idempotency-Key`; `deadline_seconds` 30 to 86400, clamped to the parent's deadline), and reads, waits for (`?wait=0..25`), lists and cancels its own runs on `GET /v1/agent-runs[/:id]` and `POST /v1/agent-runs/:id/cancel`; migration `0120` (`task.parent_task_id`, a CHECK, an index, the cascade trigger); a per-task cap `KUBECLAW_AGENT_MAX_PER_TASK` (4), cascade cancel when the parent ends (`parent_ended`), children invisible to the model and not delivered; `uses.agents` object form `{profile, tools}` (a ceiling that only narrows); new codes `task_deadline_too_close`, `too_many_runs`, `capacity_reached`, `idempotency_key_used`, `request_in_progress`, `start_busy`, `database_busy`; admin `parent_task` and `capability` filters; metric label `started_by`; SDK feature `gateway` (`TaskDelegation`, `AgentRuns`, `GatewayError`, example `background_runs`); e2e `capability_background_runs`. Full-stop release in active mode (migration `0120`); new accepted risks 513 to 519. | `crates/coordinator/src/gateway/agent_runs_bg.rs`, `crates/coordinator/src/turn/agent/capability_bg.rs`, `crates/store/src/task.rs`, `crates/store/migrations/0120_capability_background_runs.sql`, `crates/capability-sdk/src/gateway.rs`, `e2e/tests/capability_background_runs.rs` | Merged to `main`. Store, coordinator, SDK and docs test binaries pass; the cluster e2e file `capability_background_runs` and the full gate have not been run yet |
| **Capability run approvals** | An operator opt-in per capability and profile (`uses.agents` object entry, `approvals: true`) lets a capability-started BACKGROUND run park on an approval the user decides (`/v1/approvals`, channel notice naming the capability, kc-approval-ui, delegates); denial memory scoped to the parent task, per-task, per-user and per-hour limits (`KUBECLAW_CAPABILITY_PARKED_PER_TASK`, `KUBECLAW_CAPABILITY_PARKED_PER_USER`, `KUBECLAW_CAPABILITY_PARKS_PER_HOUR`), the `refused` approval state (operators only), `started_via` and `parent_task` on every approval view, `pending_approval_id` and a transition-wait on the gateway run view and the SDK; migration `0121_capability_run_approvals.sql`; full-stop release; risks 520 to 530; amends the capability background runs rows above (spec `docs/specs/2026-12-22-v2-capability-run-approvals.md`) | `crates/coordinator/src/turn/agent/capability_bg.rs`, `crates/store/src/approval_request.rs`, `crates/store/migrations/0121_capability_run_approvals.sql`, `crates/coordinator/src/gateway/agent_runs_bg.rs`, `e2e/tests/capability_run_approvals.rs` | Merged to `main`. Docs tests pass; the cluster e2e file `capability_run_approvals` and the full gate have not been run yet |
| **Task-scoped workspaces** | A `task` scope for managed volumes and warm sandbox pods (`docs/specs/2026-12-23-v2-task-workspaces.md`): the sibling background runs of one task share one warm pod (`warm.scope: task`) and one volume (volume class `scope: task`, `retain_seconds`), which nobody else sees, and both are cleaned up when the task ends (leader sweeps; erased up to about two minutes later; no `authz_audit` row, a metric and a log line instead). A capability child resolves to its parent task, a model-started background run to its own. A warm task pod holds its volumes through `managed_volume.holder_warm_id` and the reap waits until no pod mounts them; erasing a held volume stops the holder. Migration `0123_task_workspaces.sql`; two new variables `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` (86400) and `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` (4); new stop reasons `task_ended` and `volume_erased`, delete reason `task_ended`, metrics `kubeclaw_sandbox_warm_waits_total` and `kubeclaw_sandbox_warm_wait_seconds_total`; a volume erase that loses the holder race answers `503 start_busy`; full-stop release in active mode; risks 531 to 542; amends the warm sandboxes and managed volumes specs | `crates/store/src/warm_sandbox.rs`, `crates/store/src/volume.rs`, `crates/store/migrations/0123_task_workspaces.sql`, `crates/coordinator/src/turn/warm_task.rs`, `crates/coordinator/src/turn/warm_volumes.rs`, `crates/coordinator/src/task/warm_sweep.rs`, `crates/coordinator/src/task/volume_sweep.rs`, `crates/coordinator/tests/task_workspaces_turn.rs` | Built; not merged to `main` yet. Store, coordinator and docs test binaries pass; the cluster e2e file `task_workspaces` and the full gate have not been run yet |
| **Long-running tools (per-tool call timeouts, progress, in-line background tools, iteration ceiling)** | A capability manifest member `tool_timeouts` (tool name to `1..=3600` seconds) gives a tool's `tools/call` a timeout above the 120 s default, under the operator ceiling `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS` (default 120: nothing changes until it is raised) and cut to the time the turn, run or gateway request has left; the client has no client-wide timeout, a call that times out sends `notifications/cancelled` (reason `tool call timed out`), and the model is told `timeout after <T> s; the call may or may not have completed. Check before repeating it.` for a declared timeout; every `tools/call` carries `_meta.progressToken`; the response is decoded as it arrives and `notifications/progress` of a background run's call become that run's task note (one write per 10 s, 200 characters), shown as `progress` on the gateway run view; a background run runs a registry background tool (not `background.reporting`, not `volumes`) in-line as a foreground Job, refused under 10 s of run time left; `KUBECLAW_AGENT_MAX_ITERATIONS` (default 25, `1..=100`) replaces the fixed 25 of runs and the profile views show `effective_max_iterations`. Migration `0124_capability_tool_timeouts.sql`; two new variables; metrics `kubeclaw_capability_call_timeouts_total` and `kubeclaw_capability_progress_total`; full-stop release in active mode; risks 543 to 549; amends the capability call timeout and subagents specs (`docs/specs/2026-12-24-v2-long-running-tools.md`) | `crates/coordinator/src/capability/mod.rs`, `crates/coordinator/src/capability/mcp.rs`, `crates/coordinator/src/capability/sse.rs`, `crates/coordinator/src/capability/progress.rs`, `crates/coordinator/src/turn/mod.rs`, `crates/coordinator/src/gateway/mcp.rs`, `crates/coordinator/src/turn/agent/run.rs`, `crates/store/src/task.rs`, `crates/store/migrations/0124_capability_tool_timeouts.sql`, `crates/coordinator/tests/long_running_tools.rs`, `e2e/tests/docs_long_running_tools.rs` | Built; not merged to `main` yet. Store, coordinator and docs test binaries pass; the cluster e2e file and the full gate have not been run yet |
| **Task target scopes (per-task target scope, catalog request rules, scoped tokens)** | A capability's background start may send a `target_scope` (hosts, address ranges, ports, request paths); it is stored once on the capability task (`task.target_scope`, `task.target_scope_root`), copied to the tasks the scoped runs create, and carried by `broker-scoped` tokens and `delegation-scoped` delegations (claim `tsc`, 16 KiB ceiling) minted for every call of a scoped run. One shared decision module checks name, port, address and request path on both data planes before any secret is read or name resolved; the pinned address list is filtered to the scope; reasons `out_of_scope` and `path_not_allowed` (`Reason` has 15 values); optional `requests` allow and deny rules on Host and Public catalog entries with the same matcher and a request hygiene check; `uses.agents` `scoped: true`; start refusals `target_scope_invalid`, `target_scope_required`, `target_scope_conflict`, `target_scope_too_late`; run view `target_scope`; guard payload `task_id` and `target_scope`; a scoped run refuses conversation-shared warm sandboxes always, and profile pods unless the per-task network policy gate is on (then profile pods are allowed with a per-task policy `kc-task-<root>`). Migration `0125_task_target_scope.sql`; two variables (`KUBECLAW_TASK_NETWORK_POLICIES`, `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`); metrics `kubeclaw_broker_scope_refusals_total`, `kubeclaw_target_scope_starts_total` and `kubeclaw_scoped_calls_refused_total`; full-stop release in active mode; risks 550 to 562; amends the Envoy egress, path rules draft and capability background runs specs (`docs/specs/2026-12-24-v2-task-target-scope.md`). The per-task network policy of that spec (Part 2) is built: the gate, deny ranges, policy builder, runner ops and cache, sweep, RBAC component and reference admission policy | `crates/broker/src/scope.rs`, `crates/broker/src/decision/scope.rs`, `crates/broker/src/decision/requests.rs`, `crates/broker/src/token.rs`, `crates/broker/src/catalog.rs`, `crates/coordinator/src/turn/scope.rs`, `crates/coordinator/src/gateway/agent_runs_bg.rs`, `crates/coordinator/src/turn/agent/capability_bg.rs`, `crates/store/src/task.rs`, `crates/store/migrations/0125_task_target_scope.sql`, `conformance/egress/src/cases/scope.rs`, `crates/coordinator/tests/task_target_scope.rs`, `e2e/tests/docs_task_target_scope.rs`, `e2e/tests/task_target_scope.rs` (cluster file) | Part 1 and Part 2 built. Store, broker, conformance (both planes), coordinator and docs test binaries pass; NetworkPolicy behaviour is proven by fake-apiserver and golden tests, and the cluster e2e file `task_target_scope` has run and passed on Cilium with the Envoy egress data plane (other CNIs are untested); the full gate has not been run |
| **Job token binding and revocation (token binding)** | A Job-held broker token (`typ` `broker-job`, or `broker-scoped` in a task with a target scope) carries the Job's id (`jid`) and is tied to its Job and its pod (`docs/specs/2026-12-25-v2-token-binding.md`): the coordinator registers the Job in `egress_workload` before it mints the token (`ended_at`, `pod_ip`, `pod_uid`, migration `0127`), records the pod's address before it writes the invocation to the pod, ends the row on every end path and with a leader sweep, and serves `GET /v1/broker/jobs/:jid` on the workload gateway listener; the broker (no database) asks it through a per-`jid` cache (live 8 to 10 s, ended until `exp`, 1 s for unknown or no address, 2 s unavailable, 60 s default grace, `0..=900`) in one function, `job_gate`, on both data planes, and compares the request's peer address with the registered one (`KUBECLAW_BROKER_POD_BINDING`: `off`, `audit` by default, `enforce`; a scoped token is always bound). New refusals `job_ended`, `job_unknown`, `peer_mismatch` (403) and `peer_unregistered`, `registry_unavailable` (503, `Retry-After: 1`); the Rust plane closes an open tunnel within 10 to 20 s of the Job's end, the Envoy plane does not. A turn-mode delegation carries a call id (`cid`) and is refused `401 call_ended` once its call has ended. Risks 570 to 575; risks 92, 199, 212, 221 and 250 reworded. Cluster e2e `token_binding` passes on a minikube cluster with Cilium on both data planes (two Rust-plane tests skip on the Envoy plane by design); the peer address equals the pod address there, which must still be shown on each target CNI before relying on `enforce`. |
| **Task budgets and a configurable running-task cap (task budgets)** | A capability task tree can carry a narrowing-only model-spend ceiling (`docs/specs/2026-12-26-v2-task-budgets.md`): the operator sets `uses.task_budget` (`tokens`, `cost_microusd`) in the capability manifest, the capability may narrow it per task with `budget` in the `kubeclaw/task` metadata, and the effective values are written on the task row (migration `0128`, with a counter). An optional delegation claim `tree` (the root task id) marks every call inside a budgeted tree; one check runs before every model call of the tree (run loop, compaction, final report, subagents and the gateway), and the usage recorder adds each call's tokens and cost to the root row. A spent ceiling refuses further calls (`429 task_spend_exceeded`, no `Retry-After`, distinct from the nested-call `task_budget_exceeded`; `503 task_spend_unavailable` with `Retry-After: 1` when the row cannot be read, fail closed for budgeted trees only) and cancels nothing. The admin task object and the task delegation response show `budget` and `spent`. `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL` (default 20, `1..=500`) makes the per-user running-task limit configurable. The capability author guide gains "Task budgets" and `## Orchestration recipes`. Risks 576 to 581. Cluster e2e `task_budgets` is compile-checked only on the host that wrote it. |
| **Guard coverage for agent engines and durable cancel notices (guard coverage)** | The notice that tells a capability its task was cancelled or timed out is now durable (`docs/specs/2026-12-26-v2-guard-coverage.md`, migration `0129`, `task.cap_notify_next_at`): a notice the capability does not accept is retried with growing pauses (5 seconds, doubling to 10 minutes) for 24 hours from the end of the task, the store closes each row once (`delivered`, `expired` or `skipped`), delivery is at least once, and an erased principal is never notified. `_meta["kubeclaw/task"]` of the notification gains the closed vocabularies `end_reason` and `actor`, mapped from the stored cause. A new counter `kubeclaw_capability_cancel_notices_total{outcome}` counts the outcomes, and the source-scan test `dispatch_source_scan` pins every tool dispatch site of the turn loop and the gateway. Documented only: the capability author guide section `## Guarding an agent engine` (a coverage matrix of every call path against the five defences, nine known gaps with their levers, recipes, and what progress and activity show today), the corrected cancellation text and "Scope today" sentence, and INSTALL's keyring, lever and upgrade text. Not built: guard dispatch on nested results (`apply_to_nested` is the lever), admin views of task progress and of the task tree (built later, see the task state and visibility row), and a notice id. Risks 582 to 586. Cluster e2e `cancel_notices` (2 tests) passes on a minikube cluster with Cilium (the Rust plane). |
| **Capability task state, deadline extension, nested-call limit and admin task visibility (task state and visibility)** | A capability reads its own task (`GET /v1/tasks/<external_id>`: the effective status, so an overdue running task reads `timed_out` before the sweep, and a closed `end_reason` and `actor` vocabulary that is separate from the cancel notice's) and moves the deadline of its own running task later (`POST /v1/tasks/<external_id>/extend`, one guarded statement on the database clock, at most seven days from creation, `400 invalid_deadline`). The turn loop sends `_meta["kubeclaw/tasks_allowed"]` to a capability that declares `uses.tasks` (a hint: `true` in model and scheduled turns, `false` in runs, absent on hooks, nested calls and upstream targets). The manifest member `uses.nested_calls_per_task` (1 to 100000) narrows the deployment's nested-call limit per capability. The admin task object gains `progress`, `progress_at` and `cancel_reason`, the admin run objects gain `progress` and `progress_at` (omitted for a direct tool call), and `GET /admin/tasks/:id/tree` (grants `admin:tasks` and `admin:agent_runs`) lists a task with its child tasks and their newest runs, at most 256. No migration, no environment variable, no RBAC rule. Risks 587 to 591 (`docs/specs/2026-12-26-v2-task-state-and-visibility.md`). Cluster e2e `task_state` is compile-checked only on the host that wrote it. |
| **Speaker labels for anonymous senders and summaries that keep tool output as data (speaker labels and summaries)** | An identity-less anonymous inbound row is stored with a fixed marker and counts as one sender, `unverified unknown` (never shown); the identity tie is directional; `kubeclaw/read_message` names the sender in the header of a user row; the summariser is told tool output is data, tool results are fenced with a per-call token and the previous summary is carried forward unfenced (the turn and a subagent run alike); after a summary the senders of the summarised rows are read once per summary on each coordinator (`docs/specs/2026-12-27-v2-speaker-labels-and-summaries.md`). Layout tests only; not verified with a real model. Risks 20, 237 and 565 amended, risk 593 added. |
| **Secret command gated by the channel ceiling (secret channel gate)** | On a `none` or `adapter_attested` channel (Signal, IRC) a `/secret` message is now honoured only when the instance's capped ceiling holds `invoke secret:user` (`docs/specs/2026-12-27-v2-secret-channel-gate.md`). The gate runs after the not-configured and not-linked replies and before the DIRECT check, the usage text, service resolution and the preview, so a bare `/secret` is refused too and a refused sender learns nothing about services. The refusal is the fixed text `Keys cannot be set from this channel. Use a verified channel or ask your operator.` (`secret_refused`), with one `authz_audit` deny row, resource `secret:user`, reason `refused;reason=channel_not_verified`; nothing is stored or previewed. A failed ceiling read answers the existing try-again text and stores nothing. The ceiling is read from the database on every attempt; both the instance's role and the cap role must grant it (`secret:*` works). Verified schemes are unchanged and stored keys keep working. Operators who want the command keep it with the two-role grant (INSTALL 11a). Risk 249 reworded, risk 592 added. Cluster e2e `secret_ceiling` is compile-checked only on the host that wrote it. |
| **Scoped egress bounded by an operator allow-list (scoped egress bound)** | With `KUBECLAW_TASK_NETWORK_POLICIES=true` a task scope's `cidr` target is accepted only when it equals or lies inside a range of the new `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` (comma-separated CIDRs, at most 64, default empty: no `cidr` target is accepted), after the deny check, which keeps its meaning and runs first (`docs/specs/2026-12-27-v2-scoped-egress-bound.md`). The same decision is made when the policy is built (at a call and at a warm start), at the run start (`400 target_scope_invalid: cidr target <net> is not inside a range the operator allows for task scopes`, nothing stored) and by the sweep (a running engagement's policy the list no longer covers is deleted, its warm rows stopped). The coordinator logs a warning at startup when the gate is on and the list is empty, and one for each listed range inside a denied range. Independently of the gate, in a run under a target scope a capability tool is offered only when the profile's `tools` names it exactly (`<capability>__<tool>`; `*` and `<capability>__*` do not select it), a failed scope lookup refuses the admission of a nested run and counts as scoped only at a restart, which only narrows. `host` targets, the broker, registry tools, sandboxes and the hash of an allowed scope are unchanged. Risks 550 and 561 reworded, risk 599 added. |
| **Broker resilience against slow and oversized requests (broker resilience)** | The Rust data plane decides on the request headers before it reads a body, holds request bodies against a 192 MiB budget with a 32 MiB share per identity, cuts a body that drains below 64 KiB/s (after 5 s) or takes longer than 60 s (`408`), answers `503` with `Retry-After` when the budget cannot be reserved, gives a client 10 s for its request head and 60 s of idleness, and caps open connections at 4096 (new connections wait; none is closed) and at 512 per peer address (one over it is closed at once), refuses a request head over 64 KiB, reads a `/verify` body only after authenticating. A separate health listener (`KUBECLAW_BROKER_HEALTH_BIND`, default `0.0.0.0:9008`, both data planes) carries both probes, so a full cap cannot fail one. The broker declares memory requests and limits (256Mi, 1Gi; cpu request 100m; chart value `broker.resources`) and the Envoy plane gains `request_headers_timeout: 10s` and a 60 s idle timeout for a connection with no active stream. The gateway's Job registry route has its own pool `broker_jobs` (32 total, 32 per caller; `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS` and `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_BROKER_JOBS`), and it and the egress report route verify the token before any permit. New series `kubeclaw_broker_body_budget_refused_total{reason}` and `kubeclaw_gateway_in_flight{pool="broker_jobs"}`; risks 126 and 496 corrected, risks 594 to 597 added. No migration, no proto change. The Deployment changes (probes, port, resources), so the broker rolls once. Spec `docs/specs/2026-12-27-v2-broker-resilience.md`. | `crates/broker/src/body_budget.rs`, `crates/broker/src/body_read.rs`, `crates/broker/src/serve.rs`, `crates/broker/src/proxy.rs`, `crates/coordinator/src/gateway/permits.rs`, `crates/coordinator/src/gateway/broker_jobs.rs`, `deploy/base/broker.yaml` |
| **A guard's rewritten arguments are judged by the other guards (guard rewrites)** | When exactly one `on_tool_call` guard rewrites a call's arguments (`docs/specs/2026-12-27-v2-guard-rewrite-rejudge.md`), the other guards that ran are called once more with the rewritten arguments, on the turn path and on nested `/mcp`; the rewriting guard is not asked again (and, on `/mcp`, neither is the calling capability's own guard). A deny or a closed failure on that pass refuses the call, a second rewrite refuses it as `guards disagree`, and an ask is merged with any first-pass ask so the approval is bound to the final arguments. The `arguments were modified by guard <cap>` note is applied again after the result verdict, so a `replace` or a withhold does not remove it. A rewritten call writes a second audit row on the rewriter's resource, `call_rewritten_digest;args_sha256=<16 hex>` (verdict `allow`), after its `call_rewritten` row; a failed insert is logged and the call proceeds. The `/mcp` request deadline is held open for both passes. Documented: the capability author guide (5n-1, 5n-3, 5n-4 and the known gaps), INSTALL's argument guard bullet and the changelog. Not built: a third pass, a switch to turn the second pass off, a keyed digest. Risk 598. |
| **Schedule controls (schedule controls)** | `kubeclaw/schedule_turn` is offered, and accepted, only in a turn a person started (an inbound message no capability started), with a fixed refusal text elsewhere; a fired schedule's prompt starts with a fixed frame line in the stored row and the model's request (`docs/specs/2026-12-27-v2-schedule-controls.md`); a principal holds at most 32 active schedules, decided in the creating transaction (instance lock, then `schedule_principal:<id>` lock; the anonymous principal is counted per channel instance); a reply that created a schedule ends with a core-written line that is not stored; and a tool Job start and a capability task start are refused past `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (a capability refusal writes one deny audit row, `chain_limit_reached`; a Job refusal writes none). Risks 600 to 602, risks 2, 3, 303 and 305 amended. |
| **Capability task listing (task listing)** | A capability lists its own tasks with `GET /v1/tasks[?status=&limit=&cursor=]` on the workload gateway (`docs/specs/2026-12-27-v2-task-listing.md`): newest first, the effective status of the read, keyset paging with an opaque cursor, a task of an erased user never listed, one statement per page and no audit row on a successful list. `GET /admin/tasks` takes `capability` and `source` and keeps the stored status; the SDK has a `Tasks` client (`get`, `extend`, `list`) with `NotFound` and `InvalidDeadline`; `kubeclaw-admin task list --capability` and `task tree <id>` read the admin routes. Risks 603 and 604. |
| **Capability notices (capability notices)** | A capability that works on its own clock sends a user a short plain-text notice with `POST /v1/notices` on the workload gateway (`docs/specs/2026-12-27-v2-capability-notices.md`), only after that user switched it on themselves: the manifest flag `uses.notices`, the user's `invoke capability:<name>` scope and the chat command `/notices on <capability>` (consumed before the model, direct conversations only, 90 days, renewed by repeating it; `/notices off <capability>`, `/notices off all` and the list). The grant (`notice_grant`, migration `0130`) names the conversation the user typed it in and the notice goes there as `<capability>: <text>`; the send answers `202 queued`, `202 duplicate`, the empty `404` for every no-grant cause (no audit row), `429` with `Retry-After` up to 3600 s, `403 not_declared` or a `400`. It shares the 20 per user per capability per hour of hook notices; the hook-notice worker re-checks the grant, scope, destination and manifest before sending. Audit reasons `notice_granted` and `notice_revoked` (verb `invoke`, `via` `self`) beside `notice_queued` and `notice_rate_limited`; erasure of a person, a conversation or a capability deletes grants. The SDK has a `Notices` client with `GatewayError::NotGranted`; the metric is `kubeclaw_capability_notices_total{outcome}`. `POST /v1/notices` is not in OpenAPI or ADMIN-API (`docs/openapi.json` gains only the manifest property `notices` in that change); the user routes to list and turn off grants came later (see the notice grants row). Risks 605 to 608. |
| **User notice grants (notice grants page)** | A user lists and turns off their own capability notices without chat (`docs/specs/2026-12-28-v2-notice-grants-page.md`): `GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants` on the admin listener, a session or an `approvals` API key (any other key is `403 approvals_key_required`, the anonymous principal `401`), owner only, and the Notices tab of the approval UI. The list is the standard page of the caller's active grants in capability-name order, each with `capability`, `channel_instance`, `conversation_ref`, `created_at` and `expires_at`; the deletes answer `204` whether or not a row existed, and the single delete lower-cases the name and refuses a bad one or `all` with `400 invalid_capability`. A revoke writes one `notice_revoked` audit row per active grant with `via` `api` (chat keeps `self`). Granting stays chat only: there is no `POST` or `PUT`, so the API cannot create or renew a grant. No migration, environment variable, metric, RBAC rule, network rule, chart value or risk. |
| **Capability self-cancel (self-cancel)** | A capability ends its own running task as `cancelled` with `POST /v1/tasks/:external_id/cancel` on the workload gateway (`docs/specs/2026-12-29-v2-capability-self-cancel.md`): an optional reason of 1 to 200 characters, `200` with the task as the read shows it (`status` `cancelled`, `end_reason` `cancelled`, `actor` `capability`), `409 task_not_running` for a task that is over, and the empty `404` for an unknown, foreign, Job, agent-child or erased id. The reason is filtered by the tool output rules before it is stored; the capability gets no cancel notice, and the user hears of it through one follow-up turn (the core line `task <id> cancelled by <capability>`, never guarded, then the reason as guarded, untrusted text). The admin task views gain `cancelled_by_capability` and `cancel_note`, the SDK gains `Tasks::cancel`, and migration `0131` adds `task.cancel_note` and relaxes one CHECK. Risks 609 and 610. |
| **Task cancel events** | A capability that declares `kubeclaw.on_task_complete` (either spelling) is now told when a task becomes `cancelled` as well (`docs/specs/2026-12-29-v2-task-cancel-events.md`): the same call with `status` `cancelled` plus `end_reason` and `actor` (the cancel notice's vocabulary, present only for a cancel; never `result`, `cancel_note` or `cancelled_by`), written in the transaction that cancels the task, for every cancel path except a principal erase (a user cancel, an operator cancel, a self-cancel, the sweeps, a conversation delete and a task refused at creation). A cancel because the conversation was deleted queues no hook notice. Migration `0132` widens the outbox status check and replaces the conversation-delete trigger body; the SDK, the schema and the echo reference carry the two members. Risks 611 and 612. |
| **Nested result guards** | Every `kubeclaw.on_tool_result` guard now judges the result of a nested `/mcp` `tools/call` in user, task and service mode before the calling capability receives it (`docs/specs/2026-12-29-v2-nested-result-guards.md`), an `isError` answer included, with the native verdicts: a pass returns the result, a replace returns `{content: [<replacement text>], isError: <original>}` (no `structuredContent`, no non-text block), a deny returns `tool result withheld by <guard>` and a closed failure `tool result withheld: guard <guard> unavailable`, and the callee's original is returned on no other path. The guards are the ones that judge the call (the caller's own guard excepted; `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` turns both phases off in service mode), and the guard input gains `turn_kind: "gateway"` with `calling_capability`, `capability`, `raw_tool`, `task_id`, `target_scope` and, with `include_content`, `structured_content`. The nested output rules run before the guards and again over a replacement; the phase takes a deadline stretch of twice the longest guard budget and charges nothing; a guard's notice is dropped and counted in `kubeclaw_gateway_nested_result_notices_dropped_total`. The `guard_hops_required` check now also covers a capability that declares `on_tool_result`. The coverage matrix, INSTALL and the changelog say so. No migration, environment variable, manifest member, RBAC rule, network rule or chart value. |
| **Hook scope `own_runs`** | `hook_config.scope` accepts a third value, `own_runs`, on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result` only (`docs/specs/2026-12-29-v2-hook-scope-own-runs.md`; refused elsewhere with `hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not {hook}`; any other value `hook_config scope must be "granted", "all" or "own_runs"`). The guard is called, in the call and the result phase, only for the inner calls of runs its own capability started (sandbox, registry and capability calls and an in-line background tool, with `kubeclaw/agent_run_id`), and for no ordinary, scheduled, model-started, other-capability or nested `/mcp` call; the grant and the channel ceiling still apply. It needs no `admin:roles` and is not mandatory; replacing or deleting an `all` guard still needs `admin:roles`. A stored scope that is not understood (an unknown value, a non-string, `own_runs` on a turn or reply guard, a guard `hook_config` entry or a whole `hook_config` that is not an object) no longer reads as `granted`: the guard is never called and its phase fails closed (call refused, result withheld, turn refused, reply withheld), one error line names the capability and the hook, the registry shows `{"scope": ""}`, and replacing or deleting it needs `admin:roles`. The author guide (5n-4 "`own_runs`", the matrix note, recipe 9), ADMIN-API, the manifest schema and the changelog say so. No migration, environment variable, metric, RBAC rule, network rule or chart value. |
| **Gateway messages path** | The workload gateway's `POST /v1/messages` posts to the catalog entry and path of the provider named `anthropic` in `KUBECLAW_LLM_PROVIDERS` (kind `anthropic`; any other kind keeps entry `anthropic`, path `/v1/messages`), so an Anthropic-compatible server under a path prefix works for capabilities too (`docs/specs/2026-12-30-v2-gateway-messages-path-prefix.md`). Unset, the upstream is unchanged. The route is computed once at startup. Risk 457 is amended. |
| **Tool result ids and the round-trip limit End** | Every capability tool result's `on_tool_result` arguments carry `capability` and `raw_tool` (a capability task's result carries them when its task row recorded the tool), and a turn that reaches its 25 model and tool round trips ends with the wire error code `turn_round_trip_limit` and a fixed message naming the background tasks it started that are still running, instead of `turn_error` (`docs/specs/2026-12-30-v2-tool-result-ids-and-round-trip-limit.md`; `crates/coordinator/src/turn/hooks.rs`, `crates/coordinator/src/turn/mod.rs`, `crates/coordinator/src/turn/body.rs`, `crates/coordinator/src/task/delivery.rs`, `crates/store/src/task.rs`, `crates/proto/schemas/hook-on-tool-result-args.schema.json`, `crates/coordinator/tests/turn_round_trip_limit.rs`, `crates/coordinator/tests/guard_hooks_turn.rs`, `e2e/tests/docs_tool_result_ids_round_trip.rs`). The docs also carry four porting notes (two gates on a `cidr` target, `host` against `cidr` targets, redaction markers, the API server's port and capability DNS). Unit and integration binaries pass; the two cluster cases are compile-checked. |
| **Tool result filtered flag** | `kubeclaw.on_tool_result` arguments carry a required boolean `filtered` (whether the output rules redacted or withheld any part of the result the guard is shown), and a nested `/mcp` result the rules changed carries `_meta["kubeclaw/filtered"]: true`; rule names stay hidden from capabilities (`docs/specs/2026-12-30-v2-tool-result-filtered-flag.md`; `crates/coordinator/src/turn/hooks.rs`, `crates/coordinator/src/turn/mod.rs`, `crates/coordinator/src/task/delivery.rs`, `crates/coordinator/src/gateway/mcp.rs`, `crates/coordinator/src/gateway/nested_rules.rs`, `crates/coordinator/src/gateway/task_state.rs`, `crates/store/src/task.rs`, `crates/proto/schemas/hook-on-tool-result-args.schema.json`, `e2e/tests/docs_tool_result_filtered_flag.rs`). Unit, integration and cluster e2e cases pass. |
| **Run file export (run file export)** | Files a warm sandbox call leaves under `/work/out/` are moved, after the command, into an S3-compatible bucket the operator provides (`docs/specs/2026-12-30-v2-run-file-export.md`): the coordinator empties `/work/out` before each `kubeclaw/sandbox_exec` command, streams the regular files out through the new executor subcommand `kubeclaw-exec out` while hashing them, removes the originals once the row is `ready`, and appends one metadata line per file to the result (the model never sees the bytes). Every call context exports (runs of every kind and live turns); only warm sandboxes do, and `"export": false` opts one out. The owner reads them with `GET /v1/exports*`, an operator with `admin:exports` (`/admin/exports*`, delete included), and a capability, for work it started and when it declares `uses.exports`, with a file retrieval token (`typ` `export-read`, `aud` `kubeclaw-export`) the run start answers with or `POST /v1/tasks/:external_id/export-token` mints, through `GET /v1/exports`, `GET /v1/exports/:id` and `DELETE /v1/exports/:id` on the gateway. A leader sweep expires, reclaims and deletes; erase and run retention mark rows. Migration `0133`, 12 variables, 10 metric families, the component `deploy/components/exports` and the chart values `coordinator.exports.*`, `kubeclaw-coordinator export-check`. Risks 618 to 628. |
| **Security fixes (schema subset, OIDC override rules, webhook replay, hook framing, sender labels, link_device approval)** | A capability or registry tool schema is evaluated only inside a bounded subset checked before any evaluator is built (limits, reasons and the 4 KiB rule for schemas with patterns in INSTALL "Capability tool schemas: the validated subset"); a channel instance OIDC override needs `admin:roles`, cannot name an install or admin issuer or another instance's issuer, and drops group claims unless `groups: true`; a signed webhook signature is deduplicated on its decoded bytes and `max_skew_secs` is clamped to 1 to 900; hook context is framed as data before the turn's user message; user messages of shared or unowned conversations carry sender labels and the system prompt names the acting principal (migration `0126`, `message.sender_principal_id`); every `kubeclaw/link_device` call needs its owner's approval, decidable only by the owner in their own session (`403 approval_owner_interactive_only`). Risk 238 reworded; risks 563 to 569; seven new series (`kubeclaw_channel_oidc_override_refused_total`, `kubeclaw_oidc_override_groups_dropped_total`, `kubeclaw_hook_context_framed_total`, `kubeclaw_speaker_labelled_turns_total`, `kubeclaw_link_device_refused_total`, `kubeclaw_approval_decisions_refused_total`, `kubeclaw_capability_schema_unvalidated_total`) (`docs/specs/2026-12-24-v2-security-fixes.md`) | `crates/proto/src/schema_subset.rs`, `crates/coordinator/src/schema_guard.rs`, `crates/coordinator/src/oidc_issuer.rs`, `crates/coordinator/src/admin/channel_instance_routes.rs`, `crates/coordinator/src/auth/signed_webhook.rs`, `crates/coordinator/src/turn/hook_frame.rs`, `crates/coordinator/src/turn/speaker.rs`, `crates/coordinator/src/identity_link.rs`, `crates/coordinator/src/admin/approval_api.rs`, `crates/store/migrations/0126_message_sender_principal.sql`, `e2e/tests/docs_security_fixes.rs` | Built; store, proto, coordinator and docs test binaries pass; no cluster run has covered it (none is available on the build host) |
| **Runtime safety (goal-review remediation R1)** | A session-level Postgres advisory lock makes one coordinator true (a second pod waits, not Ready, exit 0 on SIGTERM while waiting, exit 70 on any loss of the lock session; lock taken before migrations; gauge `kubeclaw_coordinator_singleton_held`; conditional loop `singleton_lock`); queued inbound messages survive a graceful SIGTERM when `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` > 120 s and the message is at most that minus 120 s old; a non-`acks` End produced while draining is resent by the next process; `/healthz` on 9001 and 9002 fails 503 once a loop ended unexpectedly; registration warnings for the coordinator's model credential; compaction usage drop guard; batched blob sweep. Tests: `crates/coordinator/tests/{singleton_lock,singleton_serve,loop_liveness,admin_registry_warnings,usage_compaction,blob_robustness}.rs`, e2e `restart_recovery` (queued message through a rollout) and `singleton_lock`, `e2e/tests/docs_runtime_safety.rs`. Residual risks 441-444 and the narrowed 417 (`docs/specs/2026-12-02-v2-runtime-safety.md`). | Merged to `programme/arch-review` (from `fix/runtime-safety`, goal-review R1); **not merged to `main`** |
| **Governance, docs and tests (goal-review remediation R2)** | The tool-call rationale is scrubbed (set `NULL`, never deleted) on a principal erase (every `authz_audit` and `approval_request` row of the user) and on a conversation erase (that conversation's approval rows and the audit rows reachable by its run ids or approval turn ids), counted as `rationale_scrubbed`; the disabled-principal deny row writes no rationale; the `/forget-me` prompt names the kept identity link; INSTALL states what an erase keeps (identity rows, decided approvals, ended `turn` rows of shared conversations) and the refusal an erased user sees per scheme; the agent-run API docs gain "Reaching it", the exact cap and the key-burn exception, and an approvals-flagged API key decides an API run's approval (tested); ADMIN-API derives the agent-run and usage object keys from the production serializers; `CoordinatorConfig::from_lookup` and a retention wiring test drive `KUBECLAW_RETENTION_*_DAYS` from a lookup to deleted rows; `KUBECLAW_RETENTION_TICK_SECS` is a documented knob; one startup INFO line lists the classes kept forever; the `packaging` CI job; doc pins are structural for risks, scenario statuses and CHANGELOG entries (`assert_risk_exists`, `assert_scenario_status`, `assert_changelog_mentions`; `docs/DOC-TESTS.md` "Structural, not prose"); every stale doc location fixed; opt-in live restore e2e (`postgres_backup`, `KUBECLAW_E2E_RESTORE_LIVE=1`, not in the gate) and a group-budget e2e. Residual risks 445-448 (`docs/specs/2026-12-02-v2-governance-docs-tests.md`). | Built on `fix/governance-docs-tests` (goal-review R2), merged to `programme/arch-review` at the end of the cycle; **not merged to `main`**. Live restore run: passed on shard 1 (2026-12-02, 70 s; shard then reset with `cluster-refresh.sh --reset-db`) |
| **Structure (goal-review remediation R3a)** | A function-length ratchet (`fn_length_ratchet`, `scripts/fn-length-baseline.txt`, shrink-only update with `FN_BASELINE_UPDATE=1`, `# reason:` for growth); `run_turn_body` 467 to 367, `run_turn_inner` 278 to 195, `serve` 265 to 184, `build_wiring` 508 to 244 (every target met; behaviour and ordering unchanged); the typed store error `PutInstanceConflict` (`UnknownChannelType`, `VerificationCredentialInUse`) classified in `put_channel_instance`, so the channel-instance route no longer matches SQLSTATEs or index names (statuses and texts unchanged). Residual risk 449 (`docs/specs/2026-12-02-v2-structure.md`). | Built on `fix/structure` (goal-review R3a), merged to `programme/arch-review` at the end of the cycle; **not merged to `main`**. |
| **SDK adoption (remediation R3b-1)** | The reference capabilities use the SDK end to end: `capability-echo` and `capability-summarise` choose a verifier per request, fail closed (any-purpose only for `initialize`, `tools/list`, `notifications/*` and DELETE; `Purpose(Lifecycle)` and `Purpose(TaskEvent)` for those hooks; everything else strict); `capability-external` and `capability-auth-proxy` load and refresh keys through `KeyClient`; echo parses its lifecycle and `on_tool_call` arguments with the typed hooks and builds its hook results with `HookResult`. **SECURITY FIX:** `capability-summarise` and `capability-external` now refuse probe, lifecycle and task_event tokens on `tools/call`. SDK additions: `KeyClient::load`, `HookMeta::drop_rich`, `Content::resource_link` with `uri` and `title`, the compiled example `crates/capability-sdk/examples/minimal_capability.rs`; the `hook-result` schema documents `drop_rich` and `resource_link`. Risk 430 reworded, residual risk 450 (`docs/specs/2026-12-02-v2-sdk-adoption.md`). | Built on `feat/sdk-adoption` (R3b-1), merged to `programme/arch-review` at the end of the cycle; **not merged to `main`**. |
| **Multi-tenancy: one install per tenant (scenario 8)** | Several installs in one cluster, one per tenant: the production overlay renames the five cluster-scoped objects by first segment (`<namespace>-broker-dns`, ...) and sets the two DNS ClusterIPs from `install-network.yaml`; the chart names them from the release namespace; `KUBECLAW_SECRETS_NAMESPACE` and `KUBECLAW_SECRETS_EXTERNAL_NAMESPACE` for the `kubernetes` backend; `deploy/reference/deployer` per install; `broker-ingress` admits only same-namespace and labelled capability pods, new `restricted-dns-ingress`. Manual e2e `MULTI_E2E_OK` on 2026-12-03 (662 s, 420 s of it the image build): two chart installs, tenant-a and tenant-b, distinct DNS IPs, both admins seeded, tenant-a's token refused by tenant-b, and a probe in tenant-a could not reach tenant-b's broker:8443, postgres:5432 or restricted-dns:53 while it reached its own broker. Spec `docs/specs/2026-12-03-v2-multi-install.md`, plan `docs/plans/2026-12-03-v2-multi-install.md`, branch `feat/multi-tenancy`. |
| **Voice and audio (scenario 10)** | An opt-in speech-to-text fallback for audio no capability covered (`KUBECLAW_STT_UPSTREAM`, `KUBECLAW_STT_MODEL`; per attachment, at most 4 per turn, transcript retained as `kubeclaw/stt` retained text and reused on resume) and the `kubeclaw/speak` built-in (`KUBECLAW_TTS_UPSTREAM`, `KUBECLAW_TTS_MODEL`, `KUBECLAW_TTS_VOICE`; mp3 only, grant `invoke tool:kubeclaw/speak`), through OpenAI-compatible broker catalog entries; metrics `kubeclaw_audio_requests_total` and `kubeclaw_audio_request_seconds`; highest accepted risk 475 (next is 476; risks 469 to 475; scenario review SR6 then added 479 and 480, reworded 472, added `KUBECLAW_STT_TIMEOUT_SECS` and shows a stored transcript inline in later turns). No migration, no proto change, nothing changes with the voice variables unset. e2e `voice` and the converted `attachments` case, full 4-shard gate green on 2026-12-03 (192 files; `voice` 4/4 after a test-grant fix). Scenario 9 (OAuth credential kind) was skipped by the user's decision (2026-12-03). Spec `docs/specs/2026-12-03-v2-voice.md`, plan `docs/plans/2026-12-03-v2-voice.md`, branch `feat/voice-audio`. |
| **Envoy data plane (envoy-egress programme, N1 to N4)** | An optional second egress data plane (`docs/specs/2026-12-19-v2-envoy-egress.md`): with `KUBECLAW_BROKER_DATA_PLANE=envoy` Envoy runs as a second container in the broker pod and moves the bytes on 8443 while the broker keeps every decision (`crates/broker/src/decision/`) and serves ext_authz, the access log and `grpc.health.v1` on loopback. Opt-in only: kustomize component `deploy/components/envoy-egress` and chart value `broker.dataPlane` (`rust` default, rendering unchanged); e2e profile `KUBECLAW_E2E_DATA_PLANE=envoy` (`e2e/manifests-envoy`, single replica). The Rust plane is the default and is unchanged; both planes pass the same conformance suite (`conformance/egress`) with a reasoned allow-list for the Envoy plane. New egress-event reason `unsupported_position` (no migration: the column is text); the approval UI renders it verbatim. Operator documentation: INSTALL "Operating the Envoy data plane". Follow-ups, written and not built: the network-trusted entry kind (Cilium toFQDNs, tool Jobs to secretless destinations without the broker) and ext_proc body stamping (the `body`, `basic` and `json_body` positions are refused 403 on the Envoy plane); and per-entry method and path rules with allow and deny lists (deny wins) with manifest-declared tool scopes, drafted in `docs/specs/2026-12-20-v2-egress-path-rules-draft.md` (user decisions 2026-12-20). | Built on `programme/envoy-egress`; **not merged to main**. |
| **Release tooling and Helm chart (remediation R3b-2)** | The Helm chart `charts/kubeclaw` (version and appVersion equal the workspace version): every template except the bootstrap hook is generated from `deploy/overlays/production` by `scripts/chart/generate.py` with a counted substitution table and checked by `scripts/tests/chart_test.sh` (in `scripts/ci.sh docs`, needs helm via `scripts/install-helm.sh` and PyYAML); values for the image registry and tag, storage, the Service and Pod CIDRs and pinned IPs, the model, the catalog and OIDC; an opt-in `post-install,post-upgrade` bootstrap hook that seeds the admin from an operator-created Secret (no default credential); `scripts/release.sh` now builds, smoke-checks and pushes `kubeclaw-broker`, `kubeclaw-coordinator` and `kubeclaw-operator`, defaults `RELEASE_REMOTE` to `origin` and `RELEASE_BRANCH` to `main`, and checks `Chart.yaml`; the operator image has a neutral entrypoint (BEHAVIOUR CHANGE). INSTALL "Install with Helm". Manual end-to-end test `e2e/tests/chart_install.rs`: **`CHART_E2E_OK` on 2026-12-02**, 588.7 s with a warm BuildKit cache; the hook seeded the admin, the admin login worked and `helm upgrade` re-ran the hook idempotently. Risks 451 and 452 (`docs/specs/2026-12-02-v2-release-chart.md`). | Built on `feat/release-chart` (R3b-2), merged to `programme/arch-review` at the end of the cycle; **not merged to `main`**. **Not built:** the images are not published (the maintainer's `scripts/release.sh 0.1.0 --publish`; it needs `programme/arch-review` merged to `main` and pushed, and `RELEASE_REMOTE`, default `origin`); other clusters for the quick start; a browser UI. |
| **Multiple LLM providers: provider and routing (scenario 7a)** | A second provider kind `openai_chat` (`crates/coordinator/src/llm/openai_chat.rs`, Chat Completions streaming; OpenAI with Bearer, Azure with a named `api-key` header and a deployment path, vLLM and other servers) next to `AnthropicProvider` (unchanged by default); `KUBECLAW_LLM_PROVIDERS` and `KUBECLAW_MODEL_ROUTES` (`llm/routing_config.rs`); `RoutingProvider` (`llm/router.rs`, no fallback); per-model `supports_images_for` and `supports_document_for` at the six capability call sites; routed models accepted as profile models and needing prices for cost budgets; fake-llm chat route and the e2e test `llm_routing`. Spec `docs/specs/2026-12-02-v2-multi-llm.md`, plan `docs/plans/2026-12-02-v2-multi-llm-7a.md`, branch `feat/multi-llm`; fallback, served-model accounting and metrics are cycle 7b. |
| **Multiple LLM providers: fallback, served-model accounting and metrics (scenario 7b)** | `KUBECLAW_MODEL_FALLBACKS` (`llm/routing_config.rs`, chains of 1 to 3, no self-reference, not transitive); the router hops on 429, 5xx, timeout and transport failures before any stream event, never mid-stream, with thinking stripped; `StreamEvent::Served` and `RecordOnDrop::set_model` so the ledger, price and budgets follow the served model (the activity `model_call` keeps the requested model); the `provider` label on `kubeclaw_llm_requests_total` and `kubeclaw_llm_request_seconds` (new `HistogramVec`), and `kubeclaw_llm_fallbacks_total`; fake-llm `FAIL_STATUS` and `fake-down`, the e2e test `llm_routing` extended. Spec `docs/specs/2026-12-02-v2-multi-llm.md`, plan `docs/plans/2026-12-02-v2-multi-llm-7b.md`, branch `feat/multi-llm-7b`. |

### Current numbers

- **Capability-started background agent runs (`docs/specs/2026-12-22-v2-capability-background-runs.md`, branch `feat/capability-background-runs`):** highest migration `0120` (`task.parent_task_id`, `task_parent_shape`, `task_parent_idx`, the trigger `task_parent_ended`); no proto change; one new environment variable (`KUBECLAW_AGENT_MAX_PER_TASK`); highest accepted risk 519 (next is 520; risks 513 to 519); changed series `kubeclaw_agent_runs_total` (new `started_by` label); the manifest `uses.agents` entry may be an object; SDK feature `gateway`; full-stop release in active mode.
- **Capability run approvals (`docs/specs/2026-12-22-v2-capability-run-approvals.md`):** highest migration `0121` (`approval_request` state `refused`, resolutions `repeat_declined` and `approval_backlog`, `approval_request_refused_shape`, `approval_request_parked_pending_principal_idx`); no proto change beyond the manifest schema; three new environment variables (`KUBECLAW_CAPABILITY_PARKED_PER_TASK`, `KUBECLAW_CAPABILITY_PARKED_PER_USER`, `KUBECLAW_CAPABILITY_PARKS_PER_HOUR`); highest accepted risk 530 (next is 531; risks 520 to 530); no new metric series (`kubeclaw_agent_run_approvals_total` `refused` also counts these refusals); the manifest `uses.agents` object entry gains `approvals`; full-stop release in active mode. Amends the capability background runs entry above (risks 513 to 519 stand).
- **Task-scoped workspaces (`docs/specs/2026-12-23-v2-task-workspaces.md`):** highest migration `0123` (`task_id` in the keys of `warm_sandbox`, `warm_sandbox_scope` and `managed_volume`, `managed_volume.holder_warm_id`, `volume_class.retain_seconds`, the `task` scope checks); no proto change beyond the manifest schema (`warm.scope`, the volume class scope and `retain_seconds`); two new environment variables (`KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS`, `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL`); highest accepted risk 542 (next is 543; risks 531 to 542); new series `kubeclaw_sandbox_warm_waits_total{scope}` and `kubeclaw_sandbox_warm_wait_seconds_total{scope}`, new reasons `task_ended` and `volume_erased` on `kubeclaw_sandbox_warm_stops_total` and `task_ended` on `kubeclaw_volume_deleted_total`; no new admin error code (`start_busy` also answers a volume erase that raced a pod start); full-stop release in active mode.
- **Long-running tools (`docs/specs/2026-12-24-v2-long-running-tools.md`):** highest migration `0124` (`capability_manifest.tool_timeouts`, the widened `agent_profile_max_iterations_check` `BETWEEN 1 AND 100`); the manifest schema gains `tool_timeouts`; two new environment variables (`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`, `KUBECLAW_AGENT_MAX_ITERATIONS`); highest accepted risk 549 (next is 550; risks 543 to 549); new series `kubeclaw_capability_call_timeouts_total{capability,extended}` and `kubeclaw_capability_progress_total{outcome}`; the gateway run view gains `progress`, the profile views `effective_max_iterations`; full-stop release in active mode. Two wire facts change for every capability `tools/call`: `_meta.progressToken` is sent, and a request cut by its timeout sends `notifications/cancelled`.
- **Task target scopes (`docs/specs/2026-12-24-v2-task-target-scope.md`):** highest migration `0125` (`task.target_scope`, `task.target_scope_root`, the check `task_target_scope_shape`, the index `task_target_scope_root_idx`, the trigger `task_target_scope_immutable`); the manifest schema gains `uses.agents` `scoped`, the `on_tool_call` argument schema gains `task_id` and `target_scope`, and the catalog schema gains `requests` on Host and Public entries; Part 2 adds two environment variables (`KUBECLAW_TASK_NETWORK_POLICIES`, `KUBECLAW_TASK_NETWORK_POLICY_DENY_CIDRS`) and no migration, the opt-in RBAC component `task-network-policies`, the series `kubeclaw_task_network_policy_ops_total{op,outcome}` and `kubeclaw_task_network_policies_active`; highest accepted risk 562 (next is 563; risks 550 to 562); new series `kubeclaw_broker_scope_refusals_total{reason,layer}`, `kubeclaw_target_scope_starts_total{outcome}` and `kubeclaw_scoped_calls_refused_total{reason}`; the run view gains `target_scope`; two new egress reasons; full-stop release in active mode. The token types `broker-scoped` and `delegation-scoped` are new: a broker that predates them refuses a scoped token.
- **Token binding (`docs/specs/2026-12-25-v2-token-binding.md`):** highest migration `0127` (`egress_workload.ended_at`, `pod_ip`, `pod_uid`, the partial index `egress_workload_live_idx`, and `cancel_tasks_of_conversation()` also ending the registry rows of the Jobs it cancels); no proto message change; two new broker environment variables (`KUBECLAW_BROKER_POD_BINDING`, `KUBECLAW_BROKER_JOB_REGISTRY_GRACE_SECONDS`) and the chart values `broker.podBinding` and `broker.jobRegistryGraceSeconds`; no new coordinator variable, RBAC rule or NetworkPolicy rule; new series `kubeclaw_broker_job_token_refused_total{reason}`, `kubeclaw_broker_pod_binding_total{mode,outcome}`, `kubeclaw_broker_legacy_job_token_total` and `kubeclaw_gateway_delegation_refused_total{reason}`; five new egress reasons (`job_ended`, `job_unknown`, `registry_unavailable`, `peer_mismatch`, `peer_unregistered`; 20 values) and the gateway refusal `call_ended`; highest accepted risk 575 (next is 576; risks 570 to 575, risks 92, 199, 212, 221 and 250 reworded); full-stop release in active mode, broker first.
- **Task budgets (`docs/specs/2026-12-26-v2-task-budgets.md`):** highest migration `0128` (`task.budget_tokens`, `budget_cost_microusd`, `spent_tokens`, `spent_cost_microusd` and three checks); one new coordinator variable (`KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`, default 20, `1..=500`); one new optional delegation claim (`tree`); one new manifest member (`uses.task_budget`) and one new task metadata member (`budget`); two new gateway codes (`task_spend_exceeded`, `task_spend_unavailable`); new series `kubeclaw_task_budget_refusals_total{reason}` and `kubeclaw_task_budget_record_failures_total`; no RBAC rule, network rule or chart value; highest accepted risk 581 (next is 582; risks 576 to 581); replicas before manifests.
- **Guard coverage (`docs/specs/2026-12-26-v2-guard-coverage.md`):** highest migration `0129` (`task.cap_notify_next_at` and the replaced partial index `task_cap_notify_idx`); no new environment variable; one new metric family (`kubeclaw_capability_cancel_notices_total{outcome}`); two additive members of the task-ended notification (`end_reason`, `actor`); no RBAC rule, network rule or chart value; the author guide section `## Guarding an agent engine`; highest accepted risk 586 (next is 587; risks 582 to 586); replicas in any order.
- **Task state and visibility (`docs/specs/2026-12-26-v2-task-state-and-visibility.md`):** no migration; no new environment variable; no RBAC rule, network rule or chart value; two new gateway routes (`GET /v1/tasks/:external_id`, `POST /v1/tasks/:external_id/extend`), one new request `_meta` key (`kubeclaw/tasks_allowed`), one new manifest member (`uses.nested_calls_per_task`), three new admin task keys and two new admin run keys, one new admin route (`GET /admin/tasks/:id/tree`); highest accepted risk 591 (next is 592; risks 587 to 591); set the manifest member only after every replica is upgraded.
- **Speaker labels and summaries (`docs/specs/2026-12-27-v2-speaker-labels-and-summaries.md`):** no migration (the marker lives in the existing `message.native_identity`); no new environment variable; no RBAC rule, network rule or chart value; one new metric family (`kubeclaw_speaker_history_reads_total{result}`); highest accepted risk 593 (next is 594; risk 593, and risks 20, 237 and 565 amended); replicas in any order (a replica without the marker reads a marker row as an unverified identity until upgraded).
- **Secret command gated by the channel ceiling (`docs/specs/2026-12-27-v2-secret-channel-gate.md`):** no migration; no new environment variable; no RBAC rule, network rule or chart value; one new fixed refusal text and one new audit reason (`refused;reason=channel_not_verified`); highest accepted risk 592 (next is 593); on a `none` or `adapter_attested` instance `/secret` needs `invoke secret:user` in both the instance's role and the cap role.
- **Scoped egress bounded by an operator allow-list (`docs/specs/2026-12-27-v2-scoped-egress-bound.md`):** no migration; one new environment variable (`KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS`, default empty); one startup warning (and one per allow entry inside a deny range); no metric (the `target_denied` reason is reused), no RBAC rule, no manifest member and no chart value; highest accepted risk 599 (next is 600); with the gate on every `cidr` target is refused until the operator lists ranges, and a scoped run is offered a capability tool only when its profile names it exactly.
- **Broker resilience (`docs/specs/2026-12-27-v2-broker-resilience.md`):** no migration; no proto change; no new broker variable (`KUBECLAW_BROKER_HEALTH_BIND`, default `0.0.0.0:9008`, now also applies to the Rust plane) and two generated gateway variables (`KUBECLAW_GATEWAY_MAX_IN_FLIGHT_BROKER_JOBS`, `KUBECLAW_GATEWAY_MAX_IN_FLIGHT_PER_CALLER_BROKER_JOBS`, both default 32); new series `kubeclaw_broker_body_budget_refused_total{reason}` and the pool label `broker_jobs` of `kubeclaw_gateway_in_flight`; broker memory requests 256Mi and cpu 100m, limit 1Gi (chart value `broker.resources`); Envoy `request_headers_timeout: 10s` and `common_http_protocol_options.idle_timeout: 60s`; highest accepted risk 597 (next is 598; risks 594 to 597, risks 126 and 496 corrected); the broker Deployment rolls once; set nothing, roll the broker and the coordinator in any order.
- **Guard rewrites (`docs/specs/2026-12-27-v2-guard-rewrite-rejudge.md`):** no migration; no new environment variable; no manifest member; no proto change; no RBAC rule, network rule or chart value; one new audit reason string (`call_rewritten_digest;args_sha256=<16 hex>`) and one new store function (`insert_guard_digest_audit`); highest accepted risk 598 (next is 599); a rewritten call costs up to the largest guard budget more, on the turn path and on `/mcp`; replicas in any order (a replica without the change judges a rewrite once, as before).
- **Schedule controls (`docs/specs/2026-12-27-v2-schedule-controls.md`):** no migration; no new environment variable (the chain limit reuses `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`); one constant (`MAX_ACTIVE_SCHEDULES`, 32); one fixed refusal text for the offer rule and one for the cap; one core-written creation note; no manifest member, proto change, RBAC rule, network rule or chart value; highest accepted risk 602 (next is 603; risks 600 to 602, and risks 2, 3, 303 and 305 amended); replicas in any order during a rolling upgrade (a replica without the change creates schedules without the cap and fires without the frame).
- **Task listing (`docs/specs/2026-12-27-v2-task-listing.md`):** no migration; no new environment variable; one gateway route (`GET /v1/tasks`, the capability's own tasks, effective status, keyset paging, no audit row on success); two admin parameters (`capability` and `source` on `GET /admin/tasks`); an SDK `Tasks` client; `kubeclaw-admin task list --capability` and `task tree`; no manifest member, proto change, RBAC rule, network rule or chart value; highest accepted risk 604 (next is 605; risks 603 and 604); replicas in any order during a rolling upgrade (a replica without the route answers the empty `404`).
- **Capability notices (`docs/specs/2026-12-27-v2-capability-notices.md`):** one migration (`0130_notice_grant.sql`, a `stop` release); no new environment variable; one gateway route (`POST /v1/notices`, the capability's own service token); one chat command (`/notices`); one metric (`kubeclaw_capability_notices_total{outcome}`); an SDK `Notices` client; no admin route in that change (the user routes came with the notice grants page, next bullet), no RBAC rule, network rule, chart value, proto message or `QuotaKind`; `docs/openapi.json` gains only the manifest property `notices`; highest accepted risk 608 (next is 609; risks 605 to 608); upgrade every replica before registering a manifest with `uses.notices` (an older replica has no such route and answers `404 not_found: unknown path`, and does not know the command).
- **User notice grants (`docs/specs/2026-12-28-v2-notice-grants-page.md`):** no migration; no new environment variable; three admin routes (`GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability`, `DELETE /v1/notice-grants`; a session or an `approvals` key, own grants only); no new metric, RBAC rule, network rule, chart value or API key scope; no new accepted risk (the highest stays 608); `docs/openapi.json` gains the three paths and one schema.
- **Capability self-cancel (`docs/specs/2026-12-29-v2-capability-self-cancel.md`):** one migration (`0131_task_self_cancel.sql`); one gateway route (`POST /v1/tasks/:external_id/cancel`); two admin task keys (`cancelled_by_capability`, `cancel_note`); one SDK method (`Tasks::cancel`); no new environment variable, metric, RBAC rule, network rule or chart value; highest accepted risk 610 (next is 611; risks 609 and 610).
- **Task cancel events (`docs/specs/2026-12-29-v2-task-cancel-events.md`):** one migration (`0132_task_cancel_events.sql`); one trigger body replaced; two payload members (`end_reason`, `actor`); no new route, environment variable, metric, RBAC rule, network rule or chart value; highest accepted risk 612 (next is 613; risks 611 and 612).
- **Nested result guards (`docs/specs/2026-12-29-v2-nested-result-guards.md`):** no migration; no new environment variable, manifest member, `hook_config` key, RBAC rule, network rule or chart value; one new metric (`kubeclaw_gateway_nested_result_notices_dropped_total`); the `guard_hops_required` check now also covers `on_tool_result`; one accepted risk added (613) and risk 586 amended; highest accepted risk 613 (next is 614; risks 586 and 613).
- **Hook scope `own_runs` (`docs/specs/2026-12-29-v2-hook-scope-own-runs.md`):** no migration; no new environment variable, metric, RBAC rule, network rule, chart value, wire message or hook argument; one new `hook_config.scope` value (`own_runs`, on the two tool hooks); an unreadable stored scope now fails closed instead of reading as `granted`; one accepted risk added (614) and the mandatory hook coverage notes amended; highest accepted risk 614 (next is 615).
- **Gateway messages path (`docs/specs/2026-12-30-v2-gateway-messages-path-prefix.md`):** no migration; no new environment variable, metric, log line or accepted risk; risk 457 amended; highest accepted risk stays 614 (next is 615).
- **Tool result ids and the round-trip limit End (`docs/specs/2026-12-30-v2-tool-result-ids-and-round-trip-limit.md`):** no migration; no new environment variable, metric, RBAC rule, network rule, chart value or route; one wire error code (`turn_round_trip_limit`); `capability` and `raw_tool` on every capability tool result's guard input; two accepted risks (615, 616); highest accepted risk 616 (next is 617).
- **Tool result filtered flag (`docs/specs/2026-12-30-v2-tool-result-filtered-flag.md`):** no migration; no new environment variable, metric, RBAC rule, network rule, chart value, route or error code; one required hook argument member (`filtered`) and one result `_meta` key (`kubeclaw/filtered`); one accepted risk (617); highest accepted risk 617 (next is 618).
- **Egress profile reload and several images (`docs/specs/2026-10-26-v2-egress-profiles.md`, amendment 2027-01-01):** no migration; no new environment variable; two new metric families (`kubeclaw_egress_profile_reloads_total{result}`, `kubeclaw_egress_profile_file_rejected`); one conditional background loop (`egress_profiles_reload`); one schema member (`images` on a binding); highest accepted risk 631 (629 to 631 are this change's).
- **Service-token escalation guard:** no migration; no new environment variable, metric, route or chart value; one declared error code on the two service-token routes (`escalation_refused`, 403) and `400 invalid_name` for a name that cannot be a service principal; one accepted risk (632); highest accepted risk 632 (next is 633).
- **Declared tool egress requirement (`docs/specs/2026-10-26-v2-egress-profiles.md`, amendment 2027-01-01, declared profile requirement):** one migration (`0134_tool_network.sql`, the nullable column `tool_manifest.network`; a `stop` release); one optional tool manifest member (`network`, only `"profile"`); one registration warning and two WARN log lines (per refused call; per unbound declaring tool or `network: profile` sandbox at startup and on each applied reload); no new environment variable, metric, route, RBAC rule, network rule or chart value; no new accepted risk; highest accepted risk stays 632 (next is 633).
- **Task-bound direct tool calls (`docs/specs/2027-01-01-v2-task-bound-tool-calls.md`):** one migration (`0135_tool_call_binding.sql`: `agent_run.subject_principal`, `bound_task_id`, `bound_task_capability`, `bound_task_external_id`, the check `agent_run_binding_shape` and two partial indexes; a `stop` release); one optional body member on `POST /v1/tool-calls` (`bound_task`), two new keys on the tool-call object and item (`bound_task`, `subject`) and the operator views, two new admin codes (`403 task_not_permitted`, `400 invalid_bound_task`), one new resource kind (`task_call:<capability>`), two CLI flags; no new environment variable, metric, network rule or chart value; highest accepted risk 637 (next is 638; risks 633 to 637).
- **Run file export (`docs/specs/2026-12-30-v2-run-file-export.md`):** one migration (`0133_run_exports.sql`, a table, two columns); one executor subcommand (`kubeclaw-exec out`); three gateway routes (`GET /v1/exports`, `GET` and `DELETE /v1/exports/:id`) and `POST /v1/tasks/:external_id/export-token`; three user routes and four admin routes; one token type (`export-read`); one admin resource (`admin:exports`); 12 new coordinator variables (`KUBECLAW_EXPORTS` and 11 `KUBECLAW_EXPORT_*`); 10 metric families (`kubeclaw_export_*`); one optional kustomize component and chart values; one operator subcommand (`export-check`); one manifest member each for sandboxes (`export`) and capabilities (`uses.exports`); 11 accepted risks (618 to 628); highest accepted risk 628 (next is 629).
- **Security fixes (`docs/specs/2026-12-24-v2-security-fixes.md`):** highest migration `0126` (`message.sender_principal_id`, nullable, no foreign key); no proto message change (the channel instance manifest schema gains the optional boolean `groups` of the `oidc` override); no new environment variable and no new grant; new series `kubeclaw_channel_oidc_override_refused_total{reason,where}`, `kubeclaw_oidc_override_groups_dropped_total`, `kubeclaw_hook_context_framed_total{source}`, `kubeclaw_speaker_labelled_turns_total`, `kubeclaw_link_device_refused_total{reason}`, `kubeclaw_approval_decisions_refused_total{reason}` and `kubeclaw_capability_schema_unvalidated_total{kind,reason}`; new codes `approval_owner_interactive_only` (403) and `oidc_override_changed` (409); the OpenAPI `ApprovalReason` gains `link_device` and `identity`; highest accepted risk 569 (next is 570; risks 563 to 569, risk 238 reworded); full-stop release in active mode.
- **Multiple LLM providers, provider and routing (`docs/specs/2026-12-02-v2-multi-llm.md`, branch `feat/multi-llm`, scenario 7a):** no migration, no proto change, two new environment variables (`KUBECLAW_LLM_PROVIDERS`, `KUBECLAW_MODEL_ROUTES`); highest accepted risk 458 (next is 459; 7b adds 459 to 461). New files `crates/coordinator/src/llm/{common,openai_chat,router,routing_config}.rs`, `crates/coordinator/tests/multi_llm_routing.rs`, `e2e/tests/llm_routing.rs`, `e2e/tests/docs_multi_llm.rs`. Behaviour changes are listed in the CHANGELOG.
- **Multiple LLM providers, fallback and metrics (`docs/specs/2026-12-02-v2-multi-llm.md`, branch `feat/multi-llm-7b`, scenario 7b):** no migration, no proto change, one new environment variable (`KUBECLAW_MODEL_FALLBACKS`); highest accepted risk 461 (next is 462); changed series `kubeclaw_llm_requests_total` and `kubeclaw_llm_request_seconds` (new `provider` label, new `HistogramVec`), new series `kubeclaw_llm_fallbacks_total`; `e2e/tests/llm_routing.rs` and `crates/coordinator/tests/multi_llm_routing.rs` extended; fake-llm `FAIL_STATUS` and the `fake-down` model.
- **Multi-tenancy, one install per tenant (`docs/specs/2026-12-03-v2-multi-install.md`, branch `feat/multi-tenancy`, scenario 8):** no migration, no proto change, two new broker variables (`KUBECLAW_SECRETS_NAMESPACE`, `KUBECLAW_SECRETS_EXTERNAL_NAMESPACE`); highest accepted risk 468 (next is 469; risks 462 to 468); new files `deploy/overlays/production/install-network.yaml`, `deploy/reference/deployer/{kustomization,install-namespace}.yaml`, `deploy/secret-namespaces/install-namespace.yaml`, `scripts/chart/e2e-lib.sh`, `scripts/chart/e2e-multi-install.sh`, `e2e/tests/multi_install.rs` (manual), `e2e/tests/docs_multi_install.rs`. Behaviour changes are listed in the CHANGELOG.
- **Voice and audio (`docs/specs/2026-12-03-v2-voice.md`, branch `feat/voice-audio`, scenario 10):** no migration, no proto change, five new coordinator variables (`KUBECLAW_STT_UPSTREAM`, `KUBECLAW_STT_MODEL`, `KUBECLAW_TTS_UPSTREAM`, `KUBECLAW_TTS_MODEL`, `KUBECLAW_TTS_VOICE`), two new metrics; highest accepted risk 475 (next is 476; risks 469 to 475); new files `crates/coordinator/src/audio_config.rs`, `crates/coordinator/src/llm/audio.rs`, `crates/coordinator/src/turn/{stt,speak}.rs`, `crates/coordinator/tests/voice_turn.rs`, `e2e/tests/voice.rs`, `e2e/tests/docs_voice.rs`. No behaviour change by default.
- **Release tooling and Helm chart (`docs/specs/2026-12-02-v2-release-chart.md`, branch `feat/release-chart`, remediation R3b-2):** no migration, no proto change, no new environment variable; highest accepted risk 452 (next is 453; multi-LLM 7a then added 453-458); new files `charts/kubeclaw/**`, `scripts/chart/generate.py` and its fixtures, `scripts/chart/e2e-install.sh`, `scripts/install-helm.sh`, `scripts/tests/chart_test.sh`, `e2e/tests/chart_install.rs` (manual). Behaviour changes in `scripts/release.sh` (`RELEASE_REMOTE` defaults to `origin`) and the operator image (no default entrypoint) are listed in the CHANGELOG.
- **Structure (`docs/specs/2026-12-02-v2-structure.md`, branch `fix/structure`, goal-review remediation R3a):** no migration, no proto change, no wire or API behaviour change; highest accepted risk 449 (next is 450; R3b-1 then added 450; R3b-2 then added 451 and 452); no new environment variable (`FN_BASELINE_UPDATE` is a test-only switch of the `fn_length_ratchet` unit test, not an operator variable); no new route or metric.
- **SDK adoption (`docs/specs/2026-12-02-v2-sdk-adoption.md`, branch `feat/sdk-adoption`, remediation R3b-1):** no migration, no proto message change, one proto schema edit (`hook-result.schema.json` documents `drop_rich` and `resource_link` `uri`/`title`); highest accepted risk 450 (next is 451; R3b-2 then added 451 and 452); no new environment variable. Behaviour changes in `capability-summarise`, `capability-external` and `capability-echo` are listed in the CHANGELOG.
- **Governance, docs and tests (`docs/specs/2026-12-02-v2-governance-docs-tests.md`, branch `fix/governance-docs-tests`, goal-review remediation R2):** one migration (`0097`, three partial indexes over the non-NULL rationale rows; the previous highest was `0096`), no proto change; highest accepted risk 448 (next is 449) when it was written (R3a then added 449: the highest is 449, the next 450; R3b-1 then added 450; R3b-2 then added 451 and 452); no new environment variable and one newly documented knob (`KUBECLAW_RETENTION_TICK_SECS`); a new `packaging` job of `scripts/ci.sh` and the workflow; the admin erase JSON gains `rationale_scrubbed`; one startup INFO line for the classes kept forever.
- **Runtime safety (`docs/specs/2026-12-02-v2-runtime-safety.md`, branch `fix/runtime-safety`, goal-review remediation R1):** no migration, no proto change; highest accepted risk 444 (next is 445) when it was written; new gauge `kubeclaw_coordinator_singleton_held`; one new conditional loop `singleton_lock`; no new environment variable.
- **External agent-run API (`docs/specs/2026-12-02-v2-agent-run-api.md`, branch `feat/agent-run-api`):** highest migration `0096` (`agent_run_started_by_check` accepts `api`; no table, column or index); highest accepted risk 440 (next is 441) when it was written (remediation R1 then added 441-444 and R2 445-448: the highest is 448, the next 449; R3a then added 449, so the highest is 449 and the next 450); new variables `KUBECLAW_AGENT_RUN_API` (default false) and `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` (default 5); new metric `kubeclaw_agent_api_runs_total{outcome}`; five routes on the admin listener and the `kubeclaw-admin run` commands; the reserved channel type `api` and instance `kubeclaw-api`; no proto change. Tests: e2e `agent_run_api` and `docs_agent_run_api`, coordinator `agent_run_api_start.rs`, `agent_run_api_channel.rs`, `agent_run_api_routes.rs`, store `tests/agent_run_api.rs`.
- **Extension SDK (`docs/specs/2026-12-01-v2-extension-sdk.md`, branch `feat/extension-sdk`):** no migration and no wire change (the golden token bytes are pinned); highest accepted risk 433 (next is 434); two new publishable crates (`kubeclaw-capability-sdk`, `kubeclaw-channel-sdk`; features `fetch`, `mint`), `rust-version = "1.98.1"` in the workspace; five crates packaged together by `scripts/check-packaging.sh`. Nothing is tagged or published: the maintainer's `scripts/release.sh 0.1.0 --publish` is the one remaining item.
- **Data governance (`docs/specs/2026-12-01-v2-data-governance.md`, branch `feat/data-governance`):** highest migration `0095` (`message_user_sender_idx`; `0094`: `channel_instance.conversation_retention_days`, `conversation.retention_hold`, `self_erase_request`, `kubeclaw_restore`); highest accepted risk 428 (next is 429; risk 33 reworded, still open); new variables `KUBECLAW_RETENTION_CONVERSATION_DAYS` (default 0) and `KUBECLAW_SELF_ERASE` (default false); new metrics `kubeclaw_self_erase_total{outcome}` and `kubeclaw_volume_orphan_sweep_held`, new `class="conversation"` series; every restore through `restore.sh` now needs an operator release of the orphan sweep hold.
- **Self-host first run (`docs/specs/2026-12-01-v2-selfhost-first-run.md`, branch `feat/selfhost-first-run`):** no migration and no proto change (highest migration unchanged); no new numbered risk. New: five scripts under `scripts/quickstart/`, `deploy/overlays/quickstart` plus three components, an `operator` image target, three tests (above). INSTALL step 5's `database-url` example corrected to the fully qualified Postgres Service name.
- **Turn resume (`docs/specs/2026-12-01-v2-turn-resume.md`, branch `feat/turn-resume`):** highest migration `0093` (`turn.resume`, `turn.resume_count`); highest accepted risk 420 (next is 421); new variables `KUBECLAW_TURN_MAX_RESUMES` and `KUBECLAW_TURN_RESUME_MAX_AGE_SECS`; new metric `kubeclaw_turn_resumes_total{kind,outcome}`; no proto change and no new activity event. Tests: e2e `restart_recovery`, coordinator `turn_resume.rs`, e2e `docs_turn_resume`.
- **Usage accounting and budgets (`docs/specs/2026-12-01-v2-usage-budgets.md`, branch `feat/usage-budgets`):** highest migration `0092` (`llm_usage`, `llm_usage_daily`, `usage_budget`); highest accepted risk 409 (next is 410); admin resource list gains `admin:usage`; new variables `KUBECLAW_MODEL_PRICES` and the retention days of the classes `usage` (default 90) and `usage_daily` (default 400). Tests: e2e `usage_budgets`, coordinator `usage_budgets.rs` and `usage_admin.rs`, store `tests/usage.rs`.
- **Tool output defences (`docs/specs/2026-11-29-v2-tool-output-rules.md`, branch `feat/tool-output-rules`, merged to `main`):** highest migration `0088` (`tool_output_rule`, `task.result_filtered`); highest accepted risk 404 (next is 405); highest admin resource list gains `admin:tool_output_rules`.
- **Architectural-review programme, phase 1 (cycles 1-8; merged to `programme/arch-review` on 2026-11-29 and 2026-11-30, NOT merged to `main`):**
  highest migration `0091` (`0089` outbox give-up index, `0090` retention, `0091` `turn`); no proto change (the End code
  `coordinator_restarted` is a string); no new numbered risk (risks 16, 111, 169, 174, 292 reworded; 33 and 185 annotated). Latest
  gate on `programme/arch-review`: **171/171 e2e files, 937 passed**; per-cycle gates are in the Milestone status rows
  (the 166/166 and 899, 167/167 and 900, and 170/170 and 937 figures for runtime visibility, central admin authorization,
  retention, and CI and doc tests come from the programme session's gate run logs and are not otherwise recorded in the repository;
  recorded in their rows or specs: store boundary 170/170 and 937 (its row), god-module split 170/170 and 936
  (`docs/specs/2026-11-30-v2-god-module-split.md`), durable turns 171/171 and 937 (`docs/specs/2026-11-30-v2-durable-turns.md`)). Specs:
  `docs/specs/2026-11-29-v2-{runtime-visibility,central-admin-authz,retention,postgres-safety-net,ci-and-doc-tests}.md`,
  `docs/specs/2026-11-30-v2-{store-boundary,god-module-split,durable-turns}.md`.
  - Doc-test assertion lists are identical before and after the CI cycle's helper switch (5,116 needles, empty diff, 278 tests).
    Measured CI jobs with the trimmed profile (`CARGO_BUILD_JOBS=6`): largest target 6.7 GB (`test-core`), largest single process
    3.9 GB (`test-coordinator-lib`); a coordinator integration shard is 4.3 GB against 23 GB with the default profile. No hosted run yet.
  - Store boundary: zero raw SQL sites left in coordinator production code (113 sites moved).
- **Docs phase 2 (branch `docs/phase2`, 2026-11-30, not merged):** root `README.md` with the ecosystem table, INSTALL contents,
  quick start, sizing, HA, uninstall and keyring rotation, ADMIN-API field lists and 409 table, author-guide manifest references,
  and `docs_derived.rs` asserting zero undocumented CLI paths and manifest fields. No product behaviour change.
- **Gate of the v2 line at the forgejo-issues merge (forgejo issues #1-#49, v2, 2026-10-14): 3692 workspace tests passed, 0 failed, 2 ignored; full e2e run green** after 4 test-only harness fixes (see the §2 row). The bullets below are historical.

- **Last merged gate (signed_webhook, `feat/signed-webhook`):
  1556 workspace tests** (2 ignored), 0 failures across 100 binaries, and
  **81 e2e tests** across 23 suites. This milestone's own gate numbers are
  pending: see the "Gate: capability composition cycles 1+2" bullet below. The
  older bullets that follow are historical, from earlier gates.
- *Historical (M2e piece B era):* **1118 workspace tests** (2 ignored), 0 failures across 81 test binaries
  (`scripts/test.sh --workspace --no-fail-fast -- --test-threads=4`, — the last commit touching the workspace crates; was 976 at M2e
  piece B). One of the ignored
  tests is `reference/channel-local`'s TEST-NET-2 connect-timeout smoke test
  (environment-dependent — see §5f).
- *Historical:* **34 e2e tests** across 13 suites: `capability` (2), `context` (1), `egress` (4),
  `findings` (1), `identity` (3), `irc` (1, tunnel_audit proof plus the I6
  anonymous-denied negative alongside the linked-user positive, in one
  `#[test]`), `matrix` (1), `range_egress` (8), `registry` (1),
  `registry_addon` (3), `registry_authz_dod` (1), `tunnel` (5, +1 with M2e piece B:
  the outside-`allowed_entries` refusal), `turn` (3); all 34 passed on
  2026-09-27 against a freshly brought-up cluster
- New with M2e piece A: the `tunnel` suite — the reference
  adapter round-trips bytes through `tcp-echo`; a tool-shaped token naming
  the same entry cannot open a tunnel; a tunnel to the database's real
  ClusterIP is denied; a hostname resolving into a denied range is denied.
- New with M2e piece B: `tunnel`'s own count grows by one — minting a
  tunnel entry outside the channel type's `allowed_entries` is refused
  through the CLI (control: the in-list mint still succeeds); `identity.rs`
  and `matrix.rs` now mint their brokered channel tokens via `kubeclaw-admin
  channel-token mint` instead of the offline CLI.
- New with the IRC channel: the `irc` suite — a real Ergo server over the
  CONNECT tunnel, SASL-linked `alice` addressing the bot in `#kubeclaw` gets
  a reply (positive), unlinked `bob` addressing the bot gets the
  not-permitted refusal posted back to the same channel (negative, I6), and
  a `tunnel_audit` `decision=allowed` line for the `irc-ergo` entry.
- **e2e prebuild list**: build `kubeclaw-coordinator`, `kubeclaw-store`,
  `kubeclaw-channel-http` **and `kubeclaw-channel-web`** with
  `CC=/usr/bin/x86_64-linux-gnu-gcc-14` before the test phase. Omitting
  `channel-web` let cargo rebuild `ring` mid-test, which starved
  `identity`'s OIDC test until its SSE read timed out; prebuilding it made
  the same suite pass in 70s instead of failing at 198s. M2e piece A adds no
  new entry to this list — `reference/channel-local` and
  `reference/tcp-echo` are built as container images directly by
  `e2e/cluster-up.sh`'s own `docker build` steps (`kubeclaw-channel-local:e2e`,
  `kubeclaw-tcp-echo:e2e`), not as host binaries this harness needs to
  prebuild. The IRC channel adds no new entry either — like
  `channel-local`/`tcp-echo`/`channel-matrix`, `kubeclaw-channel-irc` is
  built as a container image directly by `cluster-up.sh`, never a host
  binary this harness prebuilds.
- `cargo fmt --all` and `cargo clippy --all-targets -- -D warnings` clean
- **Gap-closure gate (2026-09-28, `gap/final-integration` +
  the paired-DNS-probe parser fix):** **1187 workspace tests**, 0
  failures, 2 ignored, across 84 binaries. **61 e2e tests** across 17 suites,
  all passing: `capability` (2), `context` (1), `egress` (4), `findings` (1),
  `group_admin` (1), `identity` (3), `install_e2e` (4, +3 `#[ignore]`d
  documented mutation checks), `install_render` (19, one of them a live
  `kubectl apply --dry-run=server`), `irc` (1), `matrix` (1), `quota_admin`
  (1), `range_egress` (8), `registry` (1), `registry_addon` (3),
  `registry_authz_dod` (1), `tunnel` (5), `turn` (5). The first full run gave
  60/61. The one failure was an e2e harness bug: the paired DNS probe queried
  the same FQDN twice and credited one query with the other's answer. After
  the fix, `install_e2e` passed 4/4 on the same fresh cluster.
  `range_egress::broker_refuses_to_start_without_declared_internal_ranges`
  failed once under host load (~20) in the earlier bounded-integration run
  and passed alone; it passed in this run.
- **Install mutation checks run live (2026-09-28):**
  - Deleting `broker-dns-ingress` makes the non-broker-query negative fail; it passes again after restore.
  - Pointing the broker back at `restricted-dns` makes `external-echo` fail; it passes again after restore.
  - The I10 resolver-filter mutation was run at integration level (`crates/broker/tests/proxy.rs`: removing the `dns_resolver` hook turns the `localhost` denial into 200), reproduced independently by three reviewers, and not rebuilt into a live broker image.
- **Combined gate: attachments + admin batch 2 (2026-09-29, `gap/final-2`):** **1274 workspace tests** pass across 92 binaries, 0
  failing and 2 ignored. The first run gave 1270/4:
  - Three failures were test-harness bugs the merge exposed. The channel
    conformance harness didn't set the now-required
    `KUBECLAW_BLOB_BASE_URL`. The admin-timeout positive control used a full
    argon2 login under a 300ms budget.
  - One failure was a full disk (Postgres "No space left on device").
  - All four passed on rerun after the fixes and freeing disk
    space.

  **68 e2e tests** across 20 suites, all passing on a fresh cluster. Newly
  added: `attachments` (4: image turn, audio via `on_attachment`, the A10
  negative, T1-can/T3-cannot reach :9001), `audit_admin` (1), `user_disable`
  (1). The first run gave 67/68. The A10 negative asserted exact equality
  against channel-http's `Error { code, message }` rendering of a turn
  error; the product behaviour was already correct. After fixing the
  assertion, the suite passed 4/4.
- **Combined gate: D4 unverified ceiling + D5 OIDC groups (2026-09-30,
  `gap/final-3`):** **1300 workspace tests** pass across 92
  binaries, 0 failing and 2 ignored. **69 e2e tests** across 21 suites (plus
  the 3 `#[ignore]`d install mutation checks), all passing on a fresh
  cluster. Newly added: `unverified_ceiling` (1) and `identity`'s OIDC
  groups-claim test (1). The previous gate's own log shows 67 non-ignored
  e2e tests, not the 68 its bullet states. The first run gave 65/69, with
  4 failures. Three were D4 defects: the admin API rejected the built-in
  `tool:kubeclaw/...` resource names (fixed: one `/` namespace separator is
  now allowed), and the cap denied every scheduled turn on an unverified
  channel (fixed with the U9 exemption, risk 91). The fourth was a D5 test
  fixture that registered its capability under a name the shared
  capability-echo's token audience rejects.
- **Gate: D3 broker WebSocket (2026-09-30, `gap/d3-ws`):**
  **1347 workspace tests** pass across 96 binaries, 0 failing and 2
  ignored. **74 e2e tests** across 22 suites (plus the 3 `#[ignore]`d
  install mutation checks), all passing on a fresh cluster. Newly added:
  `websocket` (2: a real upgrade through the live broker with a stamped
  credential, and a mis-scoped token refused before any dial) and 3
  `install_render` guards (no `--features` in any Dockerfile; the e2e
  `ws-echo` catalog entry is schema-valid and opted in; positive control).
  The first gate failed: the coordinator crash-looped at startup on a
  rustls "could not determine the process-level CryptoProvider" panic.
  D3 had made rustls and tokio-rustls normal broker dependencies with
  their default features, which pulled aws-lc-rs into the coordinator
  next to sqlx's ring. The fix pins both to
  `default-features = false` + ring and adds a coordinator test asserting
  that exactly one provider reaches each release binary. Workspace tests
  could not catch this, because every test installs a provider first.
- **Gate: tool attachments (2026-10-01, `gap/tool-attachments`):**
  **1417 workspace tests** pass across 98 binaries, 0 failing and 2
  ignored. **80 e2e tests** across 22 suites (plus the 3 `#[ignore]`d
  install mutation checks), all passing on a fresh cluster. Newly added:
  4 `attachments` workspace-tool tests (an exact sha256 round trip,
  no-attachment and no-`needs_workspace` controls, and a broken init image
  failing only that tool call) plus 2 `install_render` image-equality
  guards. The first gate failed 6 tests. The e2e-only
  `seed-e2e-fixture` stored an empty credential id as `[""]`, so dispatch
  failed with "no catalog entry", and it granted `credential:` into the
  global `unverified-ceiling` role, which broke `registry_authz_dod` and
  `unverified_ceiling`. Production was never affected, because the admin
  API already rejects both inputs. The fix is its own commit. A follow-up commit makes the seed upsert refresh credentials. It was verified by
  rerunning `attachments`, `registry_authz_dod`, `unverified_ceiling` and
  `turn` on the gate cluster (all passed).
- **Gate: group 1 follow-ups (2026-10-01, `gap/final-g1`):**
  **1433 workspace tests** pass across 98 binaries, 0 failing and 2
  ignored; **80 e2e tests** across 22 suites (plus the 3 `#[ignore]`d install
  mutation checks), all passing on a fresh cluster. The e2e set is unchanged
  from the tool-attachments gate. The +16 workspace tests are:
  - broker: the shared-helper unit tests (+7) and the Host-entry
    token-denial audit integration test (+1);
  - coordinator: the `tool_job_failed` unit tests (+3), the
    `mock_apiserver_tests` (+4) and the `attachments_turn`
    main-container-failure test (+1).
- **Gate: signed_webhook verification (2026-10-02, `feat/signed-webhook`):** **1556 workspace tests** pass across 100 binaries, 0
  failing and 2 ignored; **81 e2e tests** across 23 suites (plus the 3
  `#[ignore]`d install mutation checks), all passing on a fresh cluster on
  the first run. The +123 workspace tests are all this milestone's:
  - store: the migration and registry tests for 0024;
  - policy: the `channel_trust` ceiling tests;
  - broker: the `Verify` kind and `/verify` tests, plus refusals on the
    proxy, WS, CONNECT and token paths;
  - coordinator: the admin channel-instance, catalog-drift and
    admin-registry `Verify` refusal tests, the `auth::signed_webhook`
    unit tests and the `signed_webhook` integration suite.

  The +1 e2e test is `signed_webhook_scheme_e2e`. It runs a real broker
  HMAC through the host-process `reference/channel-webhook` vehicle, with a
  positive round trip and the tamper, stale, foreign-team, bot and replay
  refusals.

- **Gate: capability composition cycles 1+2 (`feat/capability-composition`),
  final commit:**
  - Workspace (`scripts/test.sh --workspace --no-fail-fast -- --test-threads=4`):
    **1733 passed, 0 failed, 2 ignored, 109 test binaries** (last merged gate
    1556 / 2 ignored / 100). An earlier branch run had one failure, the
    conformance `reference_tool::conforming_image_produces_valid_json_and_exits_zero`
    Docker timeout under a host-load spike in code this branch does not touch;
    it passed 7/7 when re-run alone and passed in the final run.
  - Full e2e against a cluster freshly built from that commit
    (`cargo test --no-fail-fast -- --test-threads=1`): **100 passed, 0 failed,
    3 ignored (the `#[ignore]`d install mutation checks), 26 suites** (last
    merged gate 81). `capability_composition.rs` contributes 15 (10 cycle 1,
    5 cycle 2 `/mcp`). An earlier run's one failure, `registry.rs`, was the
    intended D0 behaviour change: the test registered a tool declaring
    `credentials: ["echo-passthrough"]` without granting
    `credential:echo-passthrough`; the fixture now grants it.
  - `cargo fmt --check` and `clippy --all-targets -D warnings` clean (root and
    `e2e/`); no mutation leftovers; `install_render` 28/28; the coordinator
    binary starts with the gateway on 9003 (`/healthz` 200, unauthenticated
    `POST /v1/messages` 401), and a taken gateway port aborts startup with exit 1.

---

## 3. What is built

### Crates
`crates/`: `broker`, `capability-sdk`, `channel-sdk`, `coordinator`, `exec`, `policy`, `proto`, `store`
`reference/`: `capability-echo`, `channel-http`, `channel-irc`, `channel-local`, `channel-matrix`, `channel-web`, `echo-args` (the command-template e2e fixture), `fake-llm`, `tcp-echo`, `tool-http-get`
`conformance/`: `channel`, `tool`
`e2e/`: its own Cargo workspace (`kubeclaw-e2e`), not a top-level member — manifests, cluster-up/down scripts, the live-cluster suite
`deploy/`: not a crate — `base/` + `overlays/production/` kustomize, the packaged install path (§5's production install work)

### The turn loop (architecture §7)
1-3 inbound, signature verification, identity resolution → 4 load conversation
→ 5 quota → 6 visible tool list `(registry ∪ built-ins ∪ capabilities) ∩ grants
∩ ceiling` → 7 `on_attachment` then `on_turn_pre` hooks → 8 LLM call → 9
re-authorize then dispatch (MCP call or Kubernetes Job) → 10 stream, run
`on_turn_post`, persist, audit.

### Key mechanisms and where they live

| Mechanism | Location |
|---|---|
| Turn loop | `crates/coordinator/src/turn/mod.rs` |
| Command-template tools: the `exec` template (registration validation and call-time rendering) `crates/coordinator/src/jobs/exec_template.rs`, the install init container and spec feed `jobs/k8s/`, the static executor `crates/exec`, the e2e fixture `reference/echo-args`; spec `docs/specs/2026-11-26-v2-exec-templates.md`, migration `0081` | `crates/coordinator/src/jobs/exec_template.rs`, `crates/exec` |
| Subagents: run loop, admission, offering, result framing, metrics (`turn/agent/{mod,run,run_metrics}.rs`); background runs: the agent pass in the task tick, lease recovery, watcher (`task/agent.rs`); profiles and runs (`agent_profile`, `agent_run`, `create_task` `agent` arm) | `crates/coordinator/src/turn/agent/`, `crates/coordinator/src/task/agent.rs`, `crates/coordinator/src/admin/agent_routes.rs`, `crates/store/src/agent_run.rs`, `crates/store/src/task.rs`, `crates/store/migrations/0072_agent.sql` |
| Attachment handles (`att_` + 12 hex, `read_attachment`/`list_attachments`, gateway `GET /v1/attachments/:handle`) | `crates/store/src/attachment_handle.rs`, `crates/coordinator/src/turn/attachment_tools.rs`, `crates/coordinator/src/gateway/attachments.rs` |
| Retained attachment text (`message_attachment.retained`, `hook_config.retain`, `_meta["kubeclaw/retain"]`, `read_attachment` text reads) | `crates/store/src/attachment.rs`, `crates/store/src/attachment_handle.rs`, `crates/coordinator/src/turn/hooks.rs`, `crates/coordinator/src/turn/attachment_tools.rs` |
| Capability `upstream` (external MCP servers through the broker: `McpTarget`, `CapabilityClient::target_for`/`list_tools_at`/`call_tool_at`, per-request broker token, `kubeclaw/*` `_meta` stripping, admin `upstream_errors`) | `crates/coordinator/src/capability/mcp.rs`, `crates/coordinator/src/capability/mod.rs`, `crates/coordinator/src/admin/validation.rs`, `crates/store/src/registry.rs` |
| Capability `tools` (allow-list, digest pins, description overrides; `admit_capability_tools`, `tool_digest`, surface record, drift audit, gateway `tool_not_allowed`/`tool_pin_unverified`) | `crates/coordinator/src/capability/tool_policy.rs`, `crates/coordinator/src/capability/probe.rs`, `crates/coordinator/src/gateway/mcp.rs`, `crates/coordinator/src/admin/tool_surface_routes.rs`, `crates/store/src/capability_health.rs` |
| LLM provider (Anthropic), incl. bounded 429/503/529 retry with backoff before the turn error path | `crates/coordinator/src/llm/anthropic.rs` |
| Tool list + capability qualification | `crates/coordinator/src/turn/tools.rs` |
| Hooks | `crates/coordinator/src/turn/hooks.rs` |
| Task completion hook (`kubeclaw.on_task_complete`, outbox worker) | `crates/coordinator/src/task/events.rs`, `crates/store/src/task_event_outbox.rs` |
| Output limit and truncation (`KUBECLAW_MAX_OUTPUT_TOKENS`, `OUTPUT_LIMIT_MARKER`) | `crates/coordinator/src/turn/mod.rs`, `crates/coordinator/src/turn/context.rs`, `crates/coordinator/src/llm/anthropic.rs` |
| Large attachments (upload tier, `by_handle`, pending registry, consume flag) | `crates/coordinator/src/blob.rs`, `crates/coordinator/src/turn/live.rs`, `crates/coordinator/src/turn/hooks.rs`, `crates/coordinator/src/gateway/attachments.rs` |
| Turn origination (scheduled turns) | `crates/coordinator/src/schedule/mod.rs` |
| Quota (token bucket) | `crates/coordinator/src/quota.rs` |
| Job runner (T3 sandbox) | `crates/coordinator/src/jobs/k8s/` |
| MCP capability client | `crates/coordinator/src/capability/` |
| Local + OIDC auth | `crates/coordinator/src/auth/` |
| Admin REST | `crates/coordinator/src/admin/` |
| Broker proxy + credential stamping | `crates/broker/src/proxy.rs` |
| Token minting/verification | `crates/broker/src/token.rs` (broker tokens, the `KeyRing` newtype), `crates/capability-sdk` (identity claims, verification, the signing key ring) |
| Identity reconciliation | `crates/store/src/identity.rs` |
| Registration policy (open / closed / approval, group and email-domain gate, pending users) | `crates/store/src/registration_policy.rs`, `crates/store/src/identity.rs`, `crates/coordinator/src/registration.rs` |
| Attachment blob server + storage | `crates/coordinator/src/blob.rs`, `crates/store/src/attachment.rs` |
| Attachment ownership check + prompt resolution (image block / historical placeholder / render cap) | `crates/coordinator/src/turn/mod.rs` (`AttachmentNotOwned`/`AttachmentGone`), `crates/coordinator/src/turn/context.rs` |
| Tool output rules: engine (snapshot, validation, scan, metrics), hit audit | `crates/coordinator/src/output_rules/`, `crates/store/src/tool_output_rule.rs` |
| Tool output rules at every result path: foreground `finish_call` and the one task-result wrapper (`store_result`: capability, Job and agent completions, previews); admin API and CLI | `crates/coordinator/src/turn/mod.rs`, `crates/coordinator/src/task/store_result.rs`, `crates/coordinator/src/admin/tool_output_rule_routes.rs`, `crates/coordinator/src/bin/kubeclaw-admin.rs` |
| Foreground tool Job log cap (`KUBECLAW_TOOL_OUTPUT_MAX_BYTES`, `tool output too large`, a failed log read fails the call) | `crates/coordinator/src/jobs/k8s/`, `crates/coordinator/src/config.rs` |

---

## 4. Accepted risks (carried, not forgotten)

These are recorded in each milestone's spec. **Do not "discover" them as
bugs** — they were decided deliberately.

### From M2a
1. A permanently-broken-but-undeleted channel wedges its schedules.
2. A schedule's payload is model-supplied and therefore injectable, and it acts
   with the creator's grants, bounded by fire-time re-authorization; it is now
   framed (it reads as written earlier by the assistant), announced to the user
   on creation, and creatable only in a turn a person started (risk 602).
3. A principal holds at most 32 active schedules (risk 600); the rate is still
   bounded by quota.

### From M2b
4. Capability-name collisions are detected per turn, not at registration.
5. Capabilities depend on broker reachability to verify any identity token.
6. Key *revocation* cannot propagate via refresh-on-unknown-kid (inherited —
   `KeyRing` has no revoke operation at all).
7. The hand-rolled MCP client may prove non-conformant against some
   external server; the §2 bail-out to the `rmcp` SDK stands.
8. **RESOLVED** (gap/attachments milestone, `docs/specs/2026-09-27-v2-attachments.md`).
   The blob endpoint now exists (`crates/coordinator/src/blob.rs`, bound on
   `blob_bind`/:9001); `Inbound.attachments` is threaded through
   `run_turn`/`run_turn_body`, ownership-checked against the new `blob` table,
   and `kubeclaw/on_attachment` now fires for real at step 7. Whoever built the
   blob path (this milestone) also checked the fail-closed behavior end to end
   against a real capability, closing this risk's own stated condition.
9. The bail-out gate passed against the MCP project's own "Everything"
   conformance server but **is not reproducible from this repo** — the image
   was built locally and neither it nor the driving test is committed.

### From M2c
10. A user who never logs in again keeps stale IdP group grants indefinitely.
11. An OIDC subject whose email matches a local account provisions a second,
    unlinked user. Detected and logged; linking is manual and deliberate.
12. A compromised web adapter can replay an ID token it legitimately received,
    bounded by expiry. It cannot obtain new ones (client secret is broker-held).
13. **RESOLVED** (M2d part 1, migration `0014_channel_verification.sql`).
    `channel_manifest.verified_identity BOOLEAN` is replaced by
    `verification TEXT CHECK (verification IN ('none','oidc_jwt',
    'matrix_event'))` — an explicit, per-scheme field instead of a boolean
    that could only say "verified or not", never "verified against what".
    The coordinator (`crates/coordinator/src/channel/mod.rs`) dispatches on
    this directly rather than inferring a scheme from whether a
    `signed_payload` happens to be present; a payload presented on a `none`
    channel is now rejected outright rather than guessed at. `matrix_event`
    is the second concrete scheme this field was built for (see the M2d
    entries below). This risk originally anticipated a Slack-shaped third
    scheme; Slack was dropped from the M2d scope (M2d part 2 is now
    findings retention, part 3 is CIDR-scoped egress — no new channel
    adapter is currently planned), so no third scheme is scheduled. The
    mechanism this risk asked for is in place regardless, ready for
    whichever scheme (if any) needs it next.
14. Token expiry vs long-running turns, clock skew, multiple issuers, logout
    and session lifetime, and adapter↔gRPC session bridging are open.
15. **Anonymous cannot complete any turn until an operator provisions a quota
    bucket.** Correct fail-closed behaviour, but it makes "anonymous is
    enabled" and "anonymous works" two separate operator actions.
15a. A channel or capability Deployment's broker capability token is minted
    once, offline, by `kubeclaw-coordinator mint-workload-token` and lives in a
    Secret, so unlike a tool Job's per-turn token it never expires. Revoking it
    means rotating the broker signing key. Recorded as architecture §9 risk 5;
    ruling M2c-1 explains why the alternative (a coordinator that provisions
    Deployments) is a controller this system deliberately does not have.

### From parallel tool calls, `docs/specs/2026-11-08-v2-parallel-tool-calls.md` section 15

Built: `parallel_safe` (registry tools), `parallel_tools` (capability tools), `KUBECLAW_TURN_TOOL_CONCURRENCY` (per turn, default 4, 1 to 8), segments of consecutive opted-in calls, call-order persistence, `TOOL_CALL_BATCH_INTERRUPTED_MESSAGE`, the atomic `GuardAuthz` memo and position-ordered notices. Accepted limits: the bound is per turn, not global; admission of a later call sees the state from before an earlier overlapping call ran; sibling progress pauses during each ordered post step; a finished-but-unyielded result is lost on cancel (its guard notice survives); an infrastructure error waits behind earlier calls; guard audit rows are written in completion order; tasks started by overlapping calls are created in completion order. Follow-ups, none built: (1) a coordinator-wide cap on concurrent foreground tool Jobs; (2) parallel read-only built-ins; (3) MCP `readOnlyHint` as an advisory input; (4) overlapping the `on_tool_call` guard with admission, partial-result streaming; (5) the workload gateway `/mcp` path. Gate (2026-11-08, two parts via `--resume`): 127/127 files, 663/0/3 ignored; `admin_login` failed once on an audit-read HTTP timeout at low load and passed on retry (2/0), unrelated to this branch: watch it in the next gates.

### From retained attachment text, `docs/specs/2026-11-08-v2-retained-attachment-text.md` sections 13 and 14

Built (migration `0065_retained_attachment_text.sql`): `hook_config.retain` on `kubeclaw.on_attachment`, `_meta["kubeclaw/retain"]` capped at 24000 characters per attachment, stored in `message_attachment.retained` in the user-row transaction, returned by `kubeclaw/read_attachment` (`status: "retained_text"`, `original` `too_large` / `unreadable` / `available`) through the D19 read-time gate, `list_attachments` `retained`, the capability-echo vehicles `retain-me` / `retain-big`. Accepted limits: hook text is capability-authored; revocation hides reads and deletes nothing, and text already read into a tool row or summary stays; A retraction of a resend does not remove text retained under an earlier send; if the newest binding with text has only parts that fail the gate the item has no text even when an older binding's parts would pass; group conversations share text as they share bytes; the fifth read is refused with a size-flavoured string; a guard-withheld text read keeps its slot; escape-heavy text and parallel batches are elided by `render` and paged with `read_message`; no cap on injected (non-retained) hook text; no per-message or per-conversation total; reads do not recheck `hook_scope` or the invoke grant. Follow-ups, none built: (1) a cap and typed error on the text a hook injects into the current turn; (2) a per-conversation total for retained text; (3) an `on_message_retracted` hook so a capability can drop its own copy; (4) retaining text for assistant-sent attachments or from `on_tool_result`; (5) routing an earlier attachment to a by-handle capability again. Gate (2026-11-08): 128/129 files, 673/1/3 ignored; the one failure is `graceful_shutdown` (20.6 s, the channel-matrix `/sync` drain noted under task progress notes and output spill), which passed 2/2 with channel-matrix scaled to 0; `admin_login` passed first time.

### From approval argument ceiling, `docs/specs/2026-11-09-v2-approval-args-ceiling.md`

Built: `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` (default 4000, 1000 to 32768) carried by `TurnControl` to the approval gate; prompt, refusal text, typed code and audit unchanged. Accepted limits: one deployment-wide value, not per tool; a long prompt is one message the user must read through; matching the channels' delivery limits is the operator's job. Follow-ups, none built: (1) a per-tool ceiling; (2) over-ceiling arguments delivered as an attached file. Gate (2026-11-09): 126/129 files, 674/3/3 ignored; `graceful_shutdown` is the channel-matrix `/sync` drain again (passed 2/2 with channel-matrix scaled to 0), `secret_backends` failed once on "unable to retrieve container logs" under load (passed 15/15 on re-run), and `session_pin` exposed a pre-existing #54 defect (the resend worker and attach redelivery send a stored end to the newest `acks` session, not the pinned one; passed 3/3 on re-run, fixed separately on fix/resend-session-pin).

### From structured approvals, `docs/specs/2026-11-20-v2-structured-approvals.md`

Built (migration `0070_approval_request.sql`): `Features.approvals` (12) with `ApprovalRequest` / `ApprovalResolved` frames and APPROVE / DENY controls (`approval_id`, `arguments_sha256`), clamped off on `matrix_event` and `signed_webhook` (`approval_control_not_supported`); the table `approval_request` (digest only, never arguments; startup sweep, 30 day prune); the user API `GET /v1/approvals`, `GET /v1/approvals/:id`, `POST /v1/approvals/:id/decision` (5 s ack, then 202) and the `GET /v1/approval-events` stream; `admin_api_key.approvals` and `api-key create --approvals`; the admin routes under `/admin/approvals` (`admin:approvals`) and `kubeclaw-admin approval list|get|deny`; the audit reason `operator_denied` and `via` values `channel:<instance>`, `api`, `admin:<uuid>`; the `reference/channel-http` vehicle and the conformance check.

Accepted limits:
- No cross-replica wake in single mode: a pending approval lives in one coordinator process, so single mode stays one replica (strategy `Recreate`). (Since HA R8 an approval is decided through its database row and any coordinator wakes the waiting turn, which is what active mode relies on.)
- A coordinator restart cancels every pending approval (`cancelled` / `coordinator_restart`); nothing is resumed.
- Approvals owned by the anonymous principal are invisible to the user API and cannot be decided there; operators see and deny them through `/admin/approvals` (except for `kubeclaw/link_device`, which only its owner can decide).
- Operator identity: an operator can only deny, never approve (except for `kubeclaw/link_device`, which only its owner can decide, which an operator can neither approve nor deny), and the user API cannot be used by the principal that runs the turn's tool calls; a delegate with the `approvals_decide` grant and their own tool grant can decide through `/v1/delegated/approvals/:id/decision` (delegated access, `docs/specs/2026-12-05-v2-delegated-access.md`; resolution `delegate`); the operator still cannot approve.
- No `ApprovalResolved` frame after a cancel: if the turn is cancelled after the request frame was delivered, the adapter sees only the turn's End.
- The idempotency key of a control is burned on a mismatch, so a retry needs a fresh key.

Follow-ups: kc-web approve and deny buttons (separate repo), ~~delegated approvers~~ (built: delegated access cycle 3), parked turns (approvals that survive a restart), webhooks for approval events.

### From subagents, `docs/specs/2026-11-21-v2-subagents.md`

Merged to `main` 2026-11-22 from branch `feat/subagents` (migration `0072_agent.sql`). The model-and-tool loop runs in the coordinator (T0), so every per-call gate applies to every inner call. Facts that are easy to get wrong:

- A run's tools are the parent's visible tools intersected with the profile's `tools` list, minus every built-in, statically approval-gated, background and egress-gated tool. A profile `tools` item is `"*"` or 1 to 128 characters of `[A-Za-z0-9_-]`, an exact name or ending `__*`.
- Outer `run_agent` / `start_agent` calls are `source: "builtin"` to hooks; inner calls carry `turn_kind: "agent_run"` and `_meta["kubeclaw/agent_run_id"]`. The risks it added are 291 to 307 (293, 294, 302 and 304 resolved by `feat/subagent-hardening`: chain depth, guarded previews, run lineage on gateway calls, per-model windows, parallel inner calls, `agent` approval source).
- Fixed texts and numbers are pinned by `e2e/tests/docs_subagents.rs`.

Follow-ups: F1 to F9 of the spec (risk 300). The metrics endpoint (risk 295) is built.

### From tool-call rationale, `docs/specs/2026-11-21-v2-tool-call-rationale.md`

Built on branch `feat/tool-rationale` (merged to `main` 2026-11-21; migration `0071_tool_call_rationale.sql`): the optional `kubeclaw_rationale` tool property (`KUBECLAW_TOOL_RATIONALE=on|off`, default `on`, read at startup), stripped from the model's arguments at collection even when the knob is `off`, sanitized to one line of at most 500 characters including the `…`; the `rationale` field on approval objects, SSE events, admin approval routes and `GET /admin/audit/authz`; proto `Approval.rationale` (15); the prompt line after the arguments. Tests: `structured_approvals` (`tool_call_rationale_reaches_the_api_prompt_and_audit_and_never_the_tool`) and the no-cluster pin `docs_tool_call_rationale`.

Accepted limits:
- The rationale is untrusted model text: a prompt-injected model can lie in it. It feeds no policy, guard, approval or digest decision; every surface labels it unverified.
- Optional and best effort: a model may omit it, and a tool schema that is not an object schema (`oneOf`, `anyOf`, `allOf`, `$ref` at the top) is not offered the property.
- Only admit-time tool authorization rows and approval decision rows carry it; list-time rows, gateway `/mcp` calls, schedules and tasks are null.
- Flipping the knob changes the tool list and costs one provider prompt-cache miss per conversation.
- A tool that declares `kubeclaw_rationale` itself keeps its own argument (nothing is injected or stripped).

Follow-ups: kc-approval-ui shows it ("Assistant's stated reason (unverified)", branch `feat/rationale` in that repo); kc-web and other adapters can render `Approval.rationale`.

### From capability upstream, `docs/specs/2026-11-09-v2-capability-upstream.md`

Built (migration `0066_capability_upstream.sql`): the manifest member `upstream`, admin validation (`upstream_errors`) and the external-endpoint warning, the transport resolver used by turn listing, turn calls, the workload gateway `/mcp` and the health prober, and the broker hop in `HttpMcpClient`.

Accepted limits: a warning, not a refusal, for non-cluster endpoints (existing deployments keep working); admin PUT implies use of any `Host` credential (the same trust as `credentials`); no tasks or notices from upstream capabilities; a two-label host such as `example.com` is read as `<svc>.<ns>` and draws no warning; stored manifests are not re-validated, so a catalog entry removed after registration is an ordinary capability failure naming the entry, and a damaged stored `upstream` value fails closed (empty credential, never a direct dial); the store loader empties `hooks` of an upstream row as defence in depth (and the raw `hooks` SQL of the lifecycle, task-event and by-handle paths skips upstream rows); register `upstream` only after every coordinator replica runs this release, because an older replica ignores the field and dials the endpoint directly with the identity token; a refused request (catalog entry removed: broker 403; wrong key: server 401) shows health healthy with `last_error` `http_403` / `http_401`; the broker's audit line for an upstream call names the principal `coordinator`, not the user; do not put a secret in the endpoint query string (it appears in logged URLs and error text).

Follow-ups: per-user upstream keys (#118), OAuth for remote MCP servers, an `smtp` entry kind (mail goes through HTTP mail APIs today), a per-entry allow flag for which capabilities may bind a `Host` credential.

Gate (2026-11-10): 127/131 files, 682/4/3 ignored, 8501 s against an 8839 s baseline. All four failures were harness or environment, passing on re-run: `docs_triage_batch_a` still pinned the endpoint-check sentence this cycle rewrote (pin updated); `admin_pagination` capped a `limit=1` walk at 500 pages while the shared cluster holds 520 users (cap raised to 20 000, still a loop guard); `irc` found no `e2e/.ergo-tls` in the new worktree (copied); `graceful_shutdown` is the channel-matrix `/sync` drain again (passed 2/2 with channel-matrix scaled to 0).

### Project-wide
16. **CI is configured but has not yet run on a runner.** `.github/workflows/ci.yml` (seven jobs: lint ratchets, the workspace
    tests in three, the doc tests, the backup-script tests and the packaging check) and a manual `.github/workflows/e2e.yml` (one minikube cluster, smoke
    tier) were added by the CI cycle (`docs/specs/2026-11-29-v2-ci-and-doc-tests.md`). Every job passes locally through
    `scripts/ci.sh <job>`, with measured sizes that fit a standard hosted runner, but no hosted run has happened and it is not
    known whether every job fits a standard GitHub-hosted runner. Until a run is seen, every tier still runs only when a human or agent chooses
    to. `e2e.yml` is unverified, and the four-cluster full gate (`e2e/gate-shards.sh`) remains a local procedure.
17. **RESOLVED** (registry cycle 1, `feat/v2-registry`). Migration 0018
    tightens all three manifest tables' image CHECKs from a substring match
    to `^[^\s]+@sha256:[a-f0-9]{64}$`, matching the JSON Schema's own
    pattern — `foo@sha256:` and `foo@sha256:not-hex` are now rejected at
    the database layer, not just deferred to a schema nothing enforced.
    The admin registry routes additionally validate against that same
    schema before ever reaching the database.

### From capability tools, `docs/specs/2026-11-09-v2-capability-tools.md`

Built (migration `0067_capability_tools.sql`): the manifest member `tools`, the shared admission seam `admit_capability_tools`, the `kubeclaw.tool.v1` digest, the prober's surface record and `capability.tool_drift` audit, the gateway `tools/call` checks, admin PUT validation and warnings, `GET /admin/registry/capabilities/:name/tools` and `kubeclaw-admin registry tools`.

Accepted limits: the admin view is the probe identity's listing; replicas racing within one probe interval may each emit a drift audit; pins hash name, description and `inputSchema` only; per-user grant drops are not shown; server description size is not capped; a tools-only PUT resets health (an `unreachable` capability is dialled again until the probe re-trips it); a pinned-tool gateway call refused `tool_pin_unverified` spends no quota unit (verification precedes the charge); the surface reflects a PUT only after the next probe (at most one probe interval); a second PUT before that probe gets no surface warnings; any manifest-changing PUT clears the surface, so the next probe re-audits a still-wrong pin once; the gateway pin check verifies the first entry of that name in the listing as fetched and does not distinguish an incomplete listing; the server can change between the verifying listing and the call (time-of-check to time-of-use); a failed drift audit write after the surface is stored loses that audit; collisions are not shown in the admin view (`reserved_name` entries are); another coordinator replica may write a surface judged under the previous policy for up to one probe interval after a PUT, which can cause one spurious drift audit; a partial listing that drops a still-wrong pinned tool and a later listing that restores it re-audits once.

Upgrade note: register `tools` only after every coordinator replica runs this release, because an older coordinator ignores the stored member and would offer every tool the server lists.

Follow-ups: deny-list, description size cap, per-user listing views, hashing more fields (`v2` of the digest prefix with a documented migration).

Gate (2026-11-10): 131/133 files, 694/2/3 ignored, 9064 s against a 9042 s baseline. Both failures passed on re-run: `admin_login` timed out reading `/admin/audit/authz?resource=admin:login` against the shared cluster's ~1.18M audit rows (`authz_audit` had no `resource` index; added as a follow-up); `graceful_shutdown` is the channel-matrix `/sync` drain again (passed 2/2 with channel-matrix scaled to 0).

### From the reply-guard rich review, `docs/specs/2026-11-10-v2-reply-guard-rich.md`

Built (no migration): `hook_config.include_rich` on `kubeclaw.on_turn_reply`, the `rich` argument (`crates/coordinator/src/turn/reply_rich.rs`: the view, the per-row budget, the bound-blob read), `_meta["kubeclaw/drop_rich"]` with the `DropRich` verdict and `reply_rich_dropped` audit, the two PUT warnings and the widening log, the `capability-echo` triggers.

Accepted limits: a guard cannot see the bytes of an item the budget omitted (a strict guard denies or drops); the budget is per row, so a row with a large reply or text sees fewer bytes; a guard cannot drop one item and keep the others; each opted-in row's attachment bytes are base64-encoded separately (cost scales with the number of opted-in guards); bound task output blobs are read sequentially before the guards run (adds latency to covered task-result turns); at most 8 MiB is read per turn for finished task output files (two walks of at most 4 MiB, each blob once); a fail-open guard whose bound blob could not be read lets the original reply and its rich output through; the guard sees a superset of what a channel delivers; core never inspects the bytes.

Follow-ups: handles for over-budget items (a fetch route, grants, and pre-verdict storage of staged blobs), a per-item drop verdict, chunk-level review, an ordered rewrite pipeline.

Gate (2026-11-11): 134/134 files, 706/0/3 ignored, 9904 s against a 9201 s baseline. A first run (2026-11-10) was lost to a host reboot; the cluster, host fixtures and dev Vault auth were recovered before this run.

### From context-window management
18. **RESOLVED** (branch `fix/cw-followups`). A `JobRunner`/quota/
    authorization/capability `Err` out of `run_one_tool_call` mid-tool-loop
    (`crates/coordinator/src/turn/mod.rs`) used to leave the assistant
    row's `tool_use` block(s) with no matching `tool_result` row —
    pre-existing, not introduced by the context-window milestone, but
    exactly the shape `context::safe_cuts` has to reason about. The tool
    loop in `run_turn_body` persists a synthetic `isError` `tool_result`
    for the failed call AND every remaining, not-yet-run call in the same
    batch (model-visible text is the fixed, generic
    `"tool call failed before completing"`, never the triggering error's
    own text) before re-raising, so no orphaned `tool_use` is left behind.
    Since typed tool failures a `JobRunner` `Err` no longer takes this
    path: it is a per-call `isError` result (`the tool could not be run`,
    code `tool_unavailable`) and the batch and turn continue; capability
    and built-in errors are likewise per-call results. The synthetic-row
    guard now covers the remaining turn-ending case, a real result that
    cannot be persisted. Covered by `crates/coordinator/tests/context_window.rs`:
    `a_job_runner_err_is_a_per_call_result_and_the_turn_completes` (the
    per-call behaviour) and
    `a_real_result_that_cannot_be_persisted_gets_synthetic_error_results_for_every_pending_id`
    (the wedge guard, with a positive control). **Residual, narrower risk:** a process
    *crash* between persisting the assistant row and its tool_result rows
    (as opposed to an `Err` the loop can still catch and clean up after)
    can still orphan a `tool_use` — this fix closes the in-process error
    path, not a hard crash mid-batch.

    A second review round found the SUCCESS path had the same gap: the
    tool loop's `append_message(... "tool" ...)` for a REAL result was
    still a bare `?`, so a persist failure *after* a successful tool call
    (a transient DB error, pool exhaustion, a constraint violation) lost
    that id (and any later one) with no synthetic row either. Fixed by
    extracting the shared cleanup into `persist_synthetic_error_results`,
    called from both the `Err` arm (`run_turn_body`, now reached only by
    DB, policy or manifest-load errors, no longer by a `JobRunner` `Err`)
    and this success-path persist failure (`tool_calls[idx..]` in both cases — on this path the real
    result for `id` never made it in either, so it needs the synthetic row
    too). The trigger that exercised this in an integration test at the
    time — a tool result containing a raw NUL byte, which PostgreSQL's
    jsonb input rejected at INSERT — was itself closed off one round later
    by NUL-scrubbing (see the new item below), removing the only
    deterministic integration trigger this success-path guard had. The
    guard is unchanged and stays in place; it was mutation-verified
    (removed, confirmed the then-current test failed for the right reason,
    restored byte-identically) before that trigger closed. Its coverage is
    now `a_real_result_that_cannot_be_persisted_gets_synthetic_error_results_for_every_pending_id`,
    which drives the shared cleanup; the `Err` arm itself has no
    deterministic integration trigger now that a `JobRunner` `Err` is a
    per-call result, and the guard has no known deterministic way to fail on its own in this harness — a
    genuinely different DB failure (pool exhaustion, a different
    constraint) would be needed, and none tried were both deterministic
    and independent of the rest of the turn (see
    `crates/coordinator/tests/context_window.rs`'s comment where the old
    test — `a_persist_failure_on_the_success_path_also_gets_a_synthetic_error_result`
    — used to be, now
    `a_tool_result_containing_nul_is_persisted_with_a_replacement_character`).

    A NUL byte reaching `append_message`/`insert_summary_if_newer` is
    itself now a non-issue: see the new item below (NUL scrubbing).
19. **RESOLVED** (branch `fix/cw-followups`). `load_context` orders by `id`
    alone, but `message`'s only index used to be
    `message_conversation_idx(conversation_id, created_at, id)`
    (`0005_conversation.sql`) — every load did a sequential-ish scan rather
    than an index-only one. Added `0013_message_conversation_id_idx.sql`:
    `CREATE INDEX message_conversation_id_idx ON message(conversation_id, id)`,
    matching `load_context`'s `WHERE conversation_id = $1 AND id > $2 ORDER
    BY id` exactly. `0012_context_window.sql` was left untouched, as
    required — it is already applied on the e2e database and sqlx
    checksums it. No dedicated test: every store and coordinator
    integration test runs all migrations via `kubeclaw_store::run_migrations`,
    so the new migration applying cleanly is already exercised there.
20. Accepted risks 0-4 from `docs/specs/2026-09-22-v2-context-window.md` §11:
    estimator bias from hook context (over-estimates only, self-corrects);
    injected text can ride forward in a model-written summary, bounded by
    the summary framing (D7) and re-authorization at dispatch; chars/4 can
    undershoot dense JSON, covered by the 25% headroom and corrected by the
    next measured usage; two racing turns can both summarize, one insert
    wins and the other call is wasted cost; capped tool results and user
    text are retrievable only from the database until M2d builds retrieval,
    with no channel-side signal to the human whose own message was capped.
    The summariser's prompt now says tool output is data and its tool
    results are fenced with a per-call random token; the summary still may
    carry injected text in the model's own words, which is not fenced (risk
    593).
21. **RESOLVED** (branch `fix/cw-followups`). Real product defect, found via
    item 18's own NUL-byte test trigger: attacker- or model-supplied text
    containing a raw NUL byte (U+0000) made an INSERT fail outright —
    PostgreSQL's jsonb input rejects U+0000 (`unsupported Unicode escape
    sequence`), and its TEXT columns reject it too (`invalid byte sequence
    for encoding "UTF8": 0x00`) — so the entire value was lost, not just the
    one character. The scrub helpers (`scrub_nul` for a `serde_json::Value`
    tree — object values, array items, and keys, replaced with U+FFFD, the
    visible Unicode replacement character, so the substitution is never
    silent — plus `scrub_nul_str` for a plain TEXT column, and
    `contains_nul`, a non-allocating pre-check) now live in one shared
    module, `crates/store/src/text.rs`, used by every scrubbing call site
    below rather than duplicated:
    - `conversation::append_message` (jsonb `content` — a tool result or
      user message). Checks `contains_nul` first and only clones+scrubs
      when it's true, so the common NUL-free case pays no extra allocation.
    - `conversation::insert_summary_if_newer` (TEXT `content` — a
      conversation summary).
    - `schedule::create_schedule` (TEXT `payload` — model-supplied per its
      own doc comment; an unscrubbed NUL here silently meant the scheduled
      turn was never created at all).
    - `identity::resolve_or_provision_oidc` (TEXT `provider`/`subject` —
      narrower trust boundary, a verified OIDC token, but the same
      failure). Scrubbed ONCE up front and reused for both the
      `resolve_principal` lookup and the `identity`/`user` INSERTs, not
      just the INSERT alone — scrubbing only at INSERT would mean a
      subject containing a NUL byte never matches its own
      previously-provisioned row on a later sign-in, silently provisioning
      a fresh duplicate principal every time. `resolve_principal` itself
      (`lib.rs`) was deliberately left unchanged: its other caller
      (`channel::mod`'s native-identity lookup, `crates/coordinator/src/
      channel/mod.rs` ~line 329) is read-only — it never inserts into
      `identity` — so there is no INSERT path for it to disagree with; a
      NUL there still errors the lookup query itself, which the caller
      already turns into a clean, logged turn rejection (`"looking up
      identity failed"`), not silent data loss. Left as-is; flagged here in
      case a future INSERT path is added on that identity kind.

    Covered at all three levels: unit tests for `scrub_nul`/`scrub_nul_str`/
    `contains_nul` (nested objects/arrays/keys, byte-identical positive
    controls) in `crates/store/src/text.rs`; store integration tests in
    `crates/store/tests/conversation.rs` (`append_message_scrubs_a_nul_byte_
    to_the_replacement_character` + control,
    `insert_summary_if_newer_scrubs_a_nul_byte_to_the_replacement_character`),
    `crates/store/tests/schedule.rs`
    (`create_schedule_scrubs_a_nul_byte_in_the_payload_to_the_replacement_character`
    + control), and `crates/store/tests/identity.rs`
    (`a_subject_containing_nul_provisions_once_and_resolves_consistently` —
    presents the same NUL-containing identity twice and requires the SAME
    principal back, directly proving lookup/insert consistency); coordinator
    integration test
    `a_tool_result_containing_nul_is_persisted_with_a_replacement_character`
    in `crates/coordinator/tests/context_window.rs` (the turn completes
    normally, the tool row holds the real text with U+FFFD, not a synthetic
    error). e2e was judged impractical (would need a channel adapter test
    harness that can put a raw NUL byte on the wire) and not attempted.
    Mutation-verified per call site (`append_message`'s and
    `create_schedule`'s scrub calls each independently removed, each time
    confirming the relevant test(s) fail for the right reason — the same
    Postgres rejection errors above — then restored byte-identically,
    `md5sum` matched before/after each time).

### From M2d part 1 (Matrix), `docs/specs/2026-09-23-v2-m2d-matrix.md` §9
22. A compromised adapter can send as the bot, and can read every room the
    bot is in.
23. One extra broker round-trip per inbound message for verification.
24. After adapter downtime, backlog recovery is bounded by the **tighter**
    of the last-20-events window and the 1h freshness window. In practice,
    an outage longer than about 1h loses that period's backlog.
25. The adapter's workload token is long-lived (the same as risk 15a).
26. A message redacted between forwarding and fetch fails verification (a
    safe false negative).
27. Clock skew between the coordinator and the homeserver beyond 1h rejects
    legitimate messages.
28. Per-user RBAC requires an operator to link each mxid. Until then,
    unlinked users share the anonymous principal and its grants and quota.
29. **e2e-only:** `e2e/tests/matrix.rs` registers a fresh, uniquely-named
    Matrix account and room on the long-lived dev cluster's Conduit every
    run (per-run pid+millis suffix), and never deletes them. No collision
    risk (names never repeat), but they accumulate on that homeserver's own
    storage indefinitely between `cluster-up.sh` runs — cleared only when
    the `conduit` pod itself restarts (`emptyDir` data volume,
    `conduit.yaml`), same as every other piece of this e2e cluster's
    accumulated state.
30. **RESOLVED** (M2d part 1 follow-up review). `identity::resolve_or_provision_oidc`
    (`crates/store/src/identity.rs`) had a first-provision race: two
    concurrent deliveries for the same brand-new OIDC subject could both
    miss the initial resolve and both attempt to provision, and the loser
    hard-failed on a unique-constraint violation instead of resolving to
    the winner's principal. Fixed by doing both the `user` and `identity`
    inserts in one transaction and rolling the whole thing back on either
    insert's unique-violation (in practice `"user".username`'s constraint
    trips first, since `username` is deterministic from `(provider,
    subject)`; `identity`'s own primary key is handled the same way as a
    second line of defense), then re-resolving to the winner's row — never
    leaving an orphan `user` row for the loser to clean up separately.
    Covered by `crates/store/tests/identity.rs`
    (`concurrent_first_deliveries_for_a_fresh_subject_resolve_to_the_same_principal`:
    twenty rounds of two concurrent calls per round for a fresh subject,
    asserting both return the SAME principal and exactly one `user` row and
    one `identity` row exist; control: a sequential second call still
    resolves to the same id).
31. **RESOLVED** (M2d part 1 follow-up review, fix round 1). `inbound_seen`
    (risk 22-29's table) had no pruning — every verified, deduped inbound
    delivery left a row forever. `kubeclaw_store::inbound::prune_inbound_seen`
    is now run hourly by `channel::run_inbound_pruner`, spawned from
    `bin/kubeclaw-coordinator.rs` the same way `schedule::run_scheduler` is.
    Retention is a fixed 7 days (`channel::INBOUND_SEEN_RETENTION`, not a
    config knob) — comfortably above both Matrix's 1h freshness window
    (risk 27; a stale event is already rejected by verification before it
    would ever reach the dedupe gate) and any realistic adapter redelivery
    window. Deletes in batches of `PRUNE_BATCH_SIZE` (5000) rows via
    `ctid IN (SELECT ctid ... LIMIT $2)`, looping until a batch deletes
    fewer than that, rather than one unbounded `DELETE` over a potentially
    huge backlog; `crates/store/migrations/0016_inbound_seen_seen_at_idx.sql`
    adds the `seen_at` index this scan needs (0015 only indexed the primary
    key). Covered by `crates/store/tests/inbound.rs`
    (`prune_deletes_a_row_older_than_the_window_and_keeps_a_fresh_one` +
    `prune_with_a_zero_window_deletes_every_existing_row` +
    `prune_batches_across_more_than_one_batch_size_and_keeps_a_fresh_row`,
    which seeds `PRUNE_BATCH_SIZE + 1` rows via a bulk `generate_series`
    insert to force at least two loop iterations); the pruner loop itself
    follows `run_scheduler`'s already-tested panic/error-recovery shape
    (never crashes the loop; pruned count logged at `debug`, errors and
    panics at `error`, matching `run_scheduler`'s own failure logging)
    rather than repeating that coverage for a second loop with an identical
    structure.
32. **Deferred.** There is no per-turn principal record — `authz_audit`
    (`crates/policy/src/sql.rs`'s `SqlPolicyEngine`) is written only when
    `authorize()` is actually called, i.e. on a tool call, so there is no
    durable record of who sent a turn that never invoked a tool. Closing
    this needs a schema change reachable from every channel's turn path,
    i.e. a new audit feature of its own scope, not a follow-up fix.

### From M2d part 2 (findings retention), `docs/specs/2026-09-24-v2-m2d-findings.md` F15
33. Message storage grows without bound. **Partially mitigated, still open.** Conversations idle longer than the policy
    (`KUBECLAW_RETENTION_CONVERSATION_DAYS`, per-instance `conversation_retention_days`; default 0 = keep) are erased with the whole
    conversation through the audited erase; an always-active conversation is never aged (no message-level pruning; an operator can delete
    it); open, held and busy conversations are skipped (data governance, 2026-12-01, `docs/specs/2026-12-01-v2-data-governance.md`; risks 421-428).
    Findings and operational rows have their own retention (retention programme, 2026-11-29: audit, outbox, task results, agent runs,
    turn rows, blobs). History: retention is deliberately indefinite by default (F10: the retained output IS the finding).
34. In a shared conversation, a principal holding both `read_message` and
    the producing tool's own grant can read another principal's full
    output of that tool. Intended: a shared conversation is shared: any
    principal authorized for both tools involved already saw the render-
    capped version of the same content. `read_message` returns the same
    generic error for a missing row, another conversation's row, and an
    unauthorized tool row, but the unauthorized-tool-row path does a few
    more DB round trips (looking up the producing tool, then its grant)
    before reaching that error, so there is a theoretical timing
    difference between the three; accepted because it isn't practically
    observable through an LLM tool call.
35. Ids older than the most recent 50 in a summary's retained set are named
    only by count (`"(and K older)"`) in the framed line, though
    `kubeclaw/read_message` can still read any of them directly by id --
    only the line's own display is bounded, never the tool's own reach.

### From M2d part 3 (CIDR-scoped egress), `docs/specs/2026-09-24-v2-m2d-egress.md` §5
36. The approved CIDR lives in two operator-managed places, the catalog and
    `broker-egress`. They compose by intersection, so a mismatch fails
    closed, but keeping them aligned is the operator's job. The broker logs
    each accepted range at startup to make the comparison possible.
37. An approved range is reachable by any principal granted the entry, not
    by one named tool. The grant is the unit of authorization, as everywhere
    else in the system.
38. HTTP only. This is not a port scanner, and it cannot probe non-HTTP
    services.
39. A range containing a cluster node's own address cannot be reached, even when
    approved. Under Cilium (and CNIs with the same identity model) a node's
    own IP carries the `reserved:host` identity, which outranks any
    CIDR-derived identity, so a NetworkPolicy `ipBlock` never matches traffic
    to it. An operator who approves a range that happens to contain their
    nodes' addresses will find those addresses silently unreachable while the
    rest of the range works. This was found while building the e2e (from
    inside the broker pod, a bridge address in the approved range was
    reachable while the node's own address was not). It fails closed, so it is
    a usability trap rather than a hole. The CNI-side remedy, Cilium's
    `policy-cidr-match-mode=nodes`, is deliberately NOT used here: it changes
    what every CIDR policy in the cluster means.
40. An operator can still declare cluster ranges incorrectly. A wrong
    `KUBECLAW_INTERNAL_RANGES` narrows the protection; the e2e proves the
    deny-list against a real in-cluster address (the cluster's own Postgres
    ClusterIP) to catch the common case, but it cannot prove the operator's
    own value is complete.

### From registry cycle 1, `docs/specs/2026-09-24-v2-registry-manifests.md` §6
41. Cycle 1 alone is not usable in production; addressed by not merging to
    `v2` until cycle 2 lands (see §5g) (resolved: both cycles merged to
    `v2` together).
42. `PUT` can widen an existing tool's credentials with the same grant that
    registers one; mitigated by an old/new credential-set log line on
    update.
43. **Catalog drift:** a registered manifest can reference a credential id
    that a later catalog edit removes. The coordinator warns at startup
    (never refuses to start); the tool's broker call is refused. The
    startup warning path is compile-checked only — no runtime test drives
    a drifted restart, accepted as disproportionate for a warn-only path.
44. The e2e database still relaxes `tool_manifest`'s image CHECK for
    locally built `:e2e` images, confined to the throwaway e2e database;
    the admin API never accepts them (proven in the registry e2e).
45. A capability's `endpoint` is not validated at registration; its reach
    rests entirely on the coordinator-egress NetworkPolicy (selector
    `kubeclaw.io/role: capability`) — editing that policy widens what
    `admin:capabilities` can point at.
46. A channel manifest `PUT` changes `credential_mode`/`verification` for
    every existing instance of that type on the next turn; logged as an
    old/new "security posture changed" line, same grant (`admin:channels`).

### From registry cycle 2, `docs/specs/2026-09-25-v2-registry-authz.md` §6
47. **Link-then-grow (A15).** Dominance (A10) is checked only at the
    moment a link or password is set. If a sufficiently privileged admin
    later widens the target's grants, whoever controls the linked channel
    identity or knows the password gains them too. Every widening is
    itself guarded (A9) and audited.
48. **Credential rotation as impersonation surface (A15).**
    `admin:channel_instances` rotating an instance's credential lets the
    rotator run its own adapter and impersonate that channel's users;
    bounded by the instance's ceiling, the same shape as architecture §9
    risk 2.
49. **No user disable or delete (A16, A22).** `user.status` is enforced
    only for schedules today, so a disable verb would enforce nothing on
    local login, OIDC, or channel resolution unless those paths also
    changed, which this cycle does not do. Removing bindings is the
    available revocation mechanism.
    **PARTIALLY RESOLVED (S3-T2).** Local group membership management now
    exists (`POST/GET/DELETE /admin/groups`, `PUT/DELETE .../members/
    :username`, grant `admin:groups` — see "From group administration,
    S3-T2" below for the one residual risk it introduces) — the "no user
    disable" half of A22 is unchanged, still tracked here.
    **RESOLVED (S3-T4).** `"user".status` is now enforced on every
    authentication and authorization path, not just schedules: the SQL
    `PolicyEngine::authorize` chokepoint denies every decision for a
    disabled principal unconditionally (tool/capability/hook/admin-route/
    channel-access checks all route through it with no per-caller change);
    local login and the admin OIDC authenticator both refuse a disabled
    account with the same generic failure a wrong password gets (no
    enumeration oracle); an admin session already issued to a
    since-disabled principal is rejected on its next use; a channel turn
    for a disabled principal is refused with the same "not permitted" text
    `QuotaDecision::AnonymousDenied` uses, before the LLM is ever called.
    `POST /admin/users/{username}/disable|enable` (grant `admin:users`)
    add the verb itself — escalation-guarded (A10, self-disable refused,
    last-active-`admin:*`-holder lockout mirroring A14), idempotent — and
    `kubeclaw-admin user disable|enable`. See "From user disable/enable,
    S3-T4" below for the one accepted residual risk this introduces.
50. **Anonymous quota administration gap.** Anonymous identities on a
    channel have no quota administration yet, so they are refused ("not
    permitted: this identity has no access on this channel",
    `QuotaDecision::AnonymousDenied`, fail-closed); anonymous conversation
    in production needs a future quota-admin surface — next-milestone
    candidate.
    **RESOLVED (S3-T1).** `PUT|GET|DELETE /admin/quota`
    (`crates/coordinator/src/admin/quota_routes.rs`, grant `admin:quota`)
    and `kubeclaw-admin quota set|list|delete` let an operator provision a
    `quota_bucket` row for any subject, including the anonymous principal
    (`--user anonymous`, resolved through the same `"user"` table lookup as
    any other username — `0010_anonymous_principal.sql`'s real row, no
    special-casing needed). Once a bucket exists for it,
    `check_and_consume` allows the anonymous principal instead of
    fail-closed-denying it; deleting that bucket returns it to denied. See
    risk 69 for the corresponding accepted risk on the named-principal
    side.
51. **`revoke_self` cross-session cancellation.** The post-attach
    credential re-check can spuriously cancel a second session that also
    holds the same stale (rotated-away) credential — acceptable, that
    credential is revoked anyway.
52. **In-flight frame after cancellation.** One frame already in flight
    when a session is cancelled (rotation/instance delete) may still be
    delivered.
53. **`AdminJson` pre-auth body parse.** `AdminJson` parses the request
    body before authentication (generic 400, never echoes input, logs
    only the rejection kind), so an unauthenticated caller can distinguish
    malformed-JSON from auth failure.
54. **`catalog_drift` credential id logging.** `catalog_drift` logs
    `credential_id` with `%` Display (not injectable: only ids matching
    an operator-registered catalog row reach it).
55. **Harness debt.** e2e `run_admin_cli` and kubectl helpers have no
    timeout bound.

### From M2e piece A, `docs/specs/2026-09-24-v2-m2e-tunnel.md` §5
56. A tunnel is uninspectable by design — a compromised local-credential
    adapter can send anything to its approved destination; bounded only by
    the destination allow-list, the idle timeout, and the concurrency cap.
57. Bytes and duration are the only audit once a tunnel is open.
58. An open tunnel outlives its own token — revocation requires
    signing-key rotation plus adapter restart (same shape as risk 15a/25).
59. The idle timeout may cut an intentionally idle long-lived connection.
60. A hostile OPERATOR is not defended against — the admin route requires
    an authenticated admin session, and the same operator writes the
    catalog and the deny-list. What this milestone closes is a tool
    manifest or a coordinator code path obtaining a tunnel, not operator
    misuse.
61. Tunnel tokens need a live coordinator — the one workload token type
    that cannot be minted offline (unlike every other, via
    mint-workload-token).
62. **RESOLVED** at merge (was spec risk 7, "rule (i) depends on a
    registry with no production write path"): the registry milestone
    (merged to `v2`, ahead of this one) gives tool/capability
    registration a real production write path, so Task 5's registration
    gate now holds in production, not only against e2e-seeded rows.
63. Idle timeout (default 300s) and per-entry concurrency cap (fixed at 8)
    are implementation choices this plan made, not spec-pinned numbers
    (Spec deltas #5) — the idle timeout is operator-overridable
    (`KUBECLAW_TUNNEL_IDLE_TIMEOUT_SECS`), the concurrency cap is not.

Worth keeping in view, beyond the numbered risks above (from the final
whole-branch review):
- The tunnel byte counters (`bytes_sent`/`bytes_received` on the close
  audit line) count only bytes actually forwarded, exact — a failed
  forwarding write no longer inflates the count (fixed in the pre-merge
  follow-up batch; upgrades spec §5's original "approximate" framing).
- `reference/channel-local`'s TEST-NET-2 connect-timeout smoke test is
  `#[ignore]` — environment-dependent (it dials a non-routable TEST-NET-2
  address and asserts a connect timeout, which some sandboxed or
  proxy-wrapped networks short-circuit); it is not part of the default
  `cargo test` run and must be run explicitly
  (`cargo test -p tcp-echo -- --ignored`) when validating that path.
- `principal=anonymous` appears on a `tunnel_audit` line for an invalid- or
  wrong-type token at CONNECT time — expected, not a gap: no claims are
  available before the token verifies, so there is no `sub` to log yet.
- A catalog change — including adding or removing a `Tunnel` entry — needs
  a broker restart; there is no hot reload, same as every other catalog
  edit.
- The e2e Postgres Service's `clusterIP` is pinned at `10.100.200.10` and
  immutable once set by Kubernetes; re-pinning it requires deleting and
  recreating the Service object, not editing it in place.

### From M2e piece B, `docs/specs/2026-09-26-v2-m2e-allowed-entries.md` §5
64. Offline CLI bypass: a keyring holder can still mint any channel token
    via `mint-workload-token`, bypassing `allowed_entries` entirely.
    Mitigation is procedural (help text, B11) — the keyring file is
    already the trust boundary (risk 61 and tunnel spec risk 5/PROJECT-
    STATE risk 60 make the same point about a different surface).
65. No revocation on narrowing `allowed_entries` (B12) — an already-minted
    token remains valid until its TTL expires (≤24h), same shape as risk
    58's "an open tunnel outlives its own token."
66. `entries` omitted defaults to the WHOLE allow-list (B8) — an operator
    minting for one workload gets everything the channel type is allowed,
    not just what that one workload needs. A future per-instance
    allow-list (spec non-goal) would close this; not built here.

### From the IRC channel, docs/specs/2026-09-26-v2-irc-channel.md §4
67. **No automatic token re-mint for the IRC channel (I15).** A reconnect
    after the tunnel token expires (≤24h) fails until an operator re-mints;
    the adapter logs a distinct, actionable line (`tunnel token rejected —
    re-mint with kubeclaw-admin channel-token mint`) rather than retrying
    silently. Same shape as risk 61 (tunnel tokens need a live coordinator)
    — automatic re-minting needs an in-cluster admin credential, a
    cross-channel gap this milestone does not close.
68. **IRC sender identity is server-asserted, not cryptographic (I6).** The
    coordinator trusts the adapter's SASL `account` IRCv3 tag
    (`verification: none`); a compromised adapter or IRC server can assert
    any account. Same risk class as risk 13 (verification is a per-scheme
    field, not every scheme is cryptographically checkable). **Bounded
    since D4** (`docs/specs/2026-09-29-v2-unverified-ceiling.md`):
    whatever identity is impersonated is capped by role
    `unverified-ceiling`, which is empty by default — the blast radius of
    a forged SASL account is no longer "whatever the channel's own
    ceiling grants," only "whatever an operator has deliberately widened
    into `unverified-ceiling`."

### From quota administration, S3-T1 (gap closure)
69. **Named principals stay unmetered unless a bucket is provisioned
    (by design).** `check_and_consume`'s existing ponytail (a missing
    bucket for a named principal or channel instance means unrestricted,
    not fail-closed) is unchanged by the new admin surface — provisioning
    is opt-in per subject, there is still no bucket-provisioning hook on
    user creation. The accepted mitigation is the same lever risk 50's
    resolution describes for anonymous: a `channel_instance`-keyed bucket
    bounds *every* principal on that channel independent of any
    per-principal bucket, so an operator who wants an install-wide ceiling
    sets one bucket per channel instance rather than one per user.

### From group administration, S3-T2 (gap closure)

70. **`delete_group` does not lock out a concurrent group-bind.** A role
    can be bound to a group (`rbac::create_binding`, locked on
    `role:<role_name>`) in the gap between `delete_group`'s own
    "no bound roles" check and its `DELETE`, since the two take different
    advisory-lock keys and `role_binding.subject_id` carries no foreign
    key (0002_rbac.sql: referential integrity across subject kinds is an
    application concern). Narrows an already-existing design tradeoff
    rather than introducing a new one; upgrade path in
    `kubeclaw_store::identity::delete_group`'s own doc comment.

    (A prior draft of this section also carried a risk noting that
    removing a group member was not dominance-guarded. Controller ruling:
    that was a bug in this task's own brief, not an accepted risk — the
    brief's cited precedent, `binding_routes.rs`'s `DELETE /admin/
    bindings`, IS dominance-guarded, and the same "an actor who does not
    dominate the role could otherwise strip a rival admin's access"
    argument applies identically to group membership. `DELETE /admin/
    groups/{name}/members/{username}` now carries the same escalation
    guard as `PUT`, mirroring `add_member`'s lock discipline exactly —
    see `kubeclaw_store::identity::remove_member`'s doc comment. No risk
    remains from this; removed rather than left stale.)

### From the audit read surface, S3-T3 (gap closure)

`GET /admin/audit/authz` (grant `admin:audit`, covered by the bootstrap
`admin:*` wildcard with no per-kind matcher code -- verified end to end)
and `kubeclaw-admin audit authz` now read back the `authz_audit` rows
`SqlPolicyEngine::authorize` has always written (audit finding N3):
filters on `user` (resolved to a principal, 404 if unknown), `verdict`,
`resource` (exact match) and `since` (RFC3339, inclusive lower bound),
newest-first, keyset-paginated (`limit`, opaque `cursor`; answers `{items, next_cursor}`, no offset). Read-only, so
no escalation guard -- but it IS gated behind its own admin grant, same as
every other `admin:*` route, since a read here exposes other principals'
activity, unlike a config-only list route.

Worth knowing, not a risk: the access middleware's grant check is
itself an `authorize()` call, so every `GET /admin/audit/authz` request
writes one `resource = "admin:audit"` row before it reads anything back --
the audit surface observes itself. This is not new to this task (every
existing admin route already does the same thing); it just becomes visible
here because this is the first route that reads `authz_audit` back.

77. **No new index for `verdict`/`resource`/`since` filters.** `principal`
    alone is covered by the existing `authz_audit_principal_idx`, and
    `id DESC` ordering/pagination is PK-backed; a bare `verdict`,
    `resource` or `since` filter with none of those still scans the whole
    table. Accepted for now: this is an admin-only, low-volume, ad-hoc
    query surface over a table gap audit N3 itself frames as "modest" for
    a single install. Add a composite index (e.g. `(verdict, id)` /
    `(resource, id)`) if that assumption stops holding.

### From user disable/enable, S3-T4 (gap closure)

`"user".status` (risk 49) is now enforced everywhere `authorize()` is --
`SqlPolicyEngine::authorize` denies unconditionally for a disabled or
nonexistent principal, before any grant is even loaded, so every caller
(tool/capability/hook invocation, `require_admin_grant`, channel-access
checks) fails closed with no per-caller change. `effective_grants` is
DELIBERATELY left unfiltered by status (see its own doc comment in
`crates/policy/src/sql.rs`): the admin surface's escalation guards
(`set_password_route`, `/admin/identities` link/unlink, role/binding/group
routes, and this task's own disable/enable routes) call it directly to
reason about a target's NOMINAL grants regardless of current status --
zeroing it would make every one of those guards trivially pass against a
disabled target, which is exactly backwards for `/admin/users/:username/
enable`: a narrow admin re-enabling a disabled superadmin must still fail
dominance. Local login and the admin OIDC authenticator both refuse a
disabled account (same generic failure a wrong password/an unresolvable
credential already gets -- no new enumeration oracle); an admin session
already issued to a since-disabled principal dies on its next use
(`authenticated_principal_with_kind` checks status on every lookup, not a
session-sweep on disable), and re-`enable`ing the same principal does NOT
resurrect that pre-disable session (fix round 2, code-quality review):
`"user".status_changed_at` (migration `0022_user_status_changed_at.sql`)
is stamped in the same `UPDATE` as every status transition, disable or
enable either way, and `authenticated_principal_with_kind` refuses any session
whose own `issued_at` predates it -- DB-anchored rather than an in-memory
`SessionStore` sweep, because a sweep would only ever reach whichever
coordinator replica served the disable request, not every replica holding
a copy of that session once more than one exists. `issued_at` itself is
also read from Postgres's own `now()` at login time (fix round 3,
code-quality review), not the coordinator process's wall clock -- both
sides of the `issued_at >= status_changed_at` comparison are the SAME
clock domain, so the comparison needs no skew margin and cannot be
defeated by coordinator/database clock drift (a real risk on a topology
where they run on different hosts). A channel turn for a
disabled principal is
refused before the LLM is ever called, with the same "not permitted" text
`QuotaDecision::AnonymousDenied` renders (`turn::PrincipalDisabled`).
`POST /admin/users/{username}/disable|enable` (grant `admin:users`):
self-action refused (409), A10 dominance-guarded (403) against the
target's real grants, idempotent (204 whether or not the target's status
actually changed), and refuses (409) disabling the last
ACTIVE user directly holding `(admin, admin:*)` (mirrors A14's binding-
route lockout). `kubeclaw-admin user disable|enable`.

78. **The last-active-admin lockout guard is unreachable through a single,
    honest, sequential HTTP request.** Guard (a) (self-action refused) and
    guard (b) (A10 dominance, which for an `admin:*`-holding target can
    only be satisfied by an actor who ALSO holds `admin:*`, per
    `kubeclaw_policy`'s `SUPERUSER` containment rule) together mean that
    whenever a route call legitimately reaches `rbac::set_user_status`'s
    lockout check, the actor is necessarily a DIFFERENT, still-active
    `admin:*` holder -- so "at least one other active holder remains" is
    always true. The guard is not dead code: it protects a direct
    store-level caller (a future migration or bootstrap script bypassing
    the route's dominance precondition) and closes a genuine race between
    two DIFFERENT `admin:*` holders disabling each other at once (their
    per-target `user:<username>` advisory locks don't serialize against
    each other; `set_user_status` takes a second, fixed
    `admin-lockout-guard` lock specifically to close this). Tested directly
    at the store layer (`crates/coordinator/tests/admin_user_disable.rs`'s
    `set_user_status_refuses_disabling_the_last_active_admin_holder`), not
    provable through the HTTP route without an actual concurrent race.
    Accepted: a route-level integration test would need genuine
    thread-level synchronization to hit the race window deterministically,
    disproportionate to what this defense-in-depth guard is protecting
    against.
79. **In-flight turns are not retroactively killed.** A turn already past
    `run_turn_body`'s disabled-principal check (S3-T4's own chokepoint)
    when a concurrent disable commits runs to completion for that one
    turn -- the model can still produce a text-only reply. Any further
    TOOL call inside that same turn IS caught (`run_one_tool_call`'s
    step-9 re-authorize goes through the same gated `authorize()`), and
    the principal's NEXT turn is refused outright. Same shape as the
    pre-existing "revoked grant mid-conversation" risk `turn/mod.rs`'s own
    step-9 comment already accepts; not a new risk category, just this
    task's instance of it. A narrower instance of the identical shape lives
    one layer further down the stack too (code-quality review, fix round
    1): `SqlPolicyEngine::authorize`'s status read (`sql.rs`'s early-return
    check) and its grant load (`effective_grants`, a separate query moments
    later) are not in one transaction or snapshot, so a disable committing
    in the gap between them could let that ONE `authorize()` call use a
    status value that is at most microseconds stale -- bounded to a single
    call, since the next one re-reads it fresh.

### From the production install path, `docs/specs/2026-09-27-v2-install.md` §5

71. **A compromised broker can use DNS as an exfiltration channel (R1).**
    The broker can now resolve arbitrary external names via `broker-dns`.
    A compromised broker already holds every secret (architecture spec §9 risk 1's class), so
    this adds no new capability of consequence. T0-T3 are unchanged —
    still on restricted-dns, still with no forward.
72. **Catalog/policy/deny-list drift (R2).** `broker-catalog`,
    `broker-egress`, and `KUBECLAW_INTERNAL_RANGES` must be kept in sync
    by hand (same three-way coupling risk 36 already names). An omission
    fails closed but is hard to debug. `docs/INSTALL.md` documents the
    procedure; generating the policy from the catalog is future work.
73. **Bootstrap remains manual CLI (R3).** `init-keyring`,
    `kubeclaw-store seed`, `channel-token mint` are documented operator
    steps, not automated — spec §8 forbids a default admin credential,
    and automating the seed needs its own secret-delivery design this
    milestone did not build.
74. **Pinned ClusterIPs must fall inside the cluster's Service CIDR
    (R4).** `restricted-dns` (`10.96.0.53`), `broker-dns` (`10.96.0.54`).
    `docs/INSTALL.md` §3 documents the patch point for a cluster whose
    CIDR differs.
75. **The production overlay is never rolled out in CI (R5).** No CI
    cluster exists (risk 16) to roll it out against; it is validated by
    render (`e2e/tests/install_render.rs`'s unit-level assertions) and a
    live server-side dry-run, never a real `kubectl apply` to a running
    production-shaped cluster. e2e rolls out the same `deploy/base` with
    a two-line diff from production (image refs, the Corefile's
    `forward` upstream) as the closest available substitute.
76. **RESOLVED** (gap-closure follow-up, branch `gap/install`).
    `restricted-dns` has no egress NetworkPolicy of its own (found
    during this review, not fixed here). Every `NetworkPolicy` in
    `deploy/base/networkpolicy.yaml` that names `app: restricted-dns` does
    so only as a destination in some other pod's egress rule
    (`kubeclaw-workload-egress`, `coordinator-egress`) — no policy's
    `podSelector` selects `restricted-dns` itself. Kubernetes' "no
    matching NetworkPolicy means allow" semantics therefore leave
    `restricted-dns`'s own egress completely unrestricted — the same shape
    `deploy/base/networkpolicy.yaml`'s own `postgres-egress` policy
    comment ("Final-review Fix C") already names and closed for
    `postgres` in this same file, but `restricted-dns` was never given the
    equivalent policy. `restricted-dns` needs egress only to the apiserver for its
    `kubernetes` plugin (the same `ipBlock`/`CiliumNetworkPolicy` pairing
    `coordinator-egress`/`coordinator-egress-apiserver` and
    `broker-dns-egress`/`broker-dns-egress-apiserver` already use) — this
    is accepted as an open item, not closed by this milestone.
    Closed by adding `NetworkPolicy/restricted-dns-egress` +
    `CiliumNetworkPolicy/restricted-dns-egress-apiserver`
    (`deploy/base/restricted-dns.yaml`), scoped to the apiserver only (no
    DNS/port-53 clause — `restricted-dns` forwards nothing). Guarded by a
    new general assertion, `e2e/tests/install_render.rs`'s
    `every_workload_is_selected_by_an_egress_networkpolicy`, which renders
    both `deploy/overlays/production` and `e2e/manifests` and fails if
    *any* Deployment/Job pod template is unselected by an Egress
    NetworkPolicy (mutation-checked: deleting the new policy makes it
    fail with exactly this pod). Three e2e-only fixture Deployments
    (`echo-upstream`, `fake-llm`, `fake-public-dns` — off-cluster stand-ins
    with no `kubeclaw.io/*` labels, never part of the trust-tier model)
    are explicitly exempted in that test and were not touched.

### From the attachments gap-closure milestone, F1 follow-up (att-f1-brief.md)

Pre-merge follow-up on `gap/attachments`: the coordinator's three listeners
(gRPC :9000, admin REST :9002, blob upload :9001) had no per-connection read
timeout and no concurrency cap (Task 2 quality review finding) — a client
trickling bytes could hold a connection indefinitely, and N concurrent blob
uploads cost up to N × 5 MiB with nothing bounding N.

Limits added, and where:
- `crates/coordinator/src/blob.rs`: `BlobState::request_timeout` (default
  `DEFAULT_REQUEST_TIMEOUT` = 120s, sized for a full 5 MiB upload on a slow
  link) and `BlobState::max_concurrent_uploads` (default
  `DEFAULT_MAX_CONCURRENT_UPLOADS` = 16, i.e. ≤80 MiB buffered at once) —
  both `BlobState` fields with production consts as defaults, overridable via
  `with_request_timeout`/`with_max_concurrent_uploads` (tests only). Over the
  concurrency limit is refused immediately (503), never queued.
- `crates/coordinator/src/admin/mod.rs`: `AdminState::request_timeout`
  (default `DEFAULT_REQUEST_TIMEOUT` = 30s), same "state field with a
  production-const default, test-only builder override" shape. No
  concurrency cap (admin traffic is low-rate, operator-only, per the
  controller design decision).
- `crates/coordinator/src/bin/kubeclaw-coordinator.rs`: `HEADER_READ_TIMEOUT`
  (10s, shared by the admin and blob listeners via
  `kubeclaw_coordinator::net::serve_with_header_timeout`, which bypasses
  `axum::serve` to reach hyper's HTTP/1 `header_read_timeout` and guard
  against a slowloris client trickling the request line/headers themselves —
  a whole-request timeout never sees that, since it only starts once hyper
  has assembled a complete `Request`); `GRPC_HTTP2_KEEPALIVE_INTERVAL` (30s),
  `GRPC_HTTP2_KEEPALIVE_TIMEOUT` (20s), `GRPC_TCP_KEEPALIVE` (60s) for the
  gRPC listener.
- The gRPC `ChannelService` (:9000) deliberately gets NO whole-request
  timeout: channels hold long-lived bidirectional streams
  (`ChannelService::Register` sessions), and tonic's `Server::timeout()`
  applies to those streams too — it would silently end every live channel
  session at that duration. HTTP2/TCP keepalive is the substitute: it reaps
  a dead/stalled peer without touching a healthy long-lived stream.

80. **A gRPC channel stream can still idle forever** even with keepalive
    configured. Keepalive only reaps a peer that stops *acknowledging pings*
    (dead connection, dropped network path); it does nothing for a peer
    that's still connected and answering pings but simply never advances its
    own session. Accepted: the alternative (a whole-request timeout) was
    rejected outright for killing every channel session at that duration,
    and there is no tonic-level "session has been idle N seconds with no
    application traffic" primitive to fall back to instead.

### From the attachments milestone, `docs/specs/2026-09-27-v2-attachments.md` §7

81. **Postgres as blob store (R1).** Large binaries in `bytea` grow WAL and
    backups. Mitigated by the 5 MiB ceiling (64 MiB when the large tier is on)
    and the mime allow-list (images, audio and the document types; `blob.rs`). Upgrade path: swap in object storage behind the same
    `POST /v1/blobs` API.
82. **Channel-declared mime is not sniffed (R2).** A channel can label bytes
    wrongly; the consumers (Anthropic's API, the MCP capability) reject
    malformed content themselves. Same trust boundary T1 already has for text.
83. **RESOLVED.** `/workspace` materialisation for tool Jobs is now
    built (`docs/specs/2026-09-30-v2-tool-attachments.md`): a
    coordinator-owned init container pushes the current turn's owned
    attachments over the same `Api::attach` primitive that feeds the
    main container's stdin, gated on the existing `needs_workspace`
    manifest flag, with no NetworkPolicy change. See risks 98-100 below
    for what it accepts.
84. **No upload quota (R4).** Uploads are size-capped, not quota-metered. A
    misbehaving authenticated channel can fill the `blob` table until the
    orphan sweep reclaims it an hour later.
85. **Blob retention tracks message history, not "with the conversation" (R5).**
    No code path deletes a `conversation` today, so a referenced blob lives
    exactly as long as its message history does. If conversation-delete ever
    lands, the `message` cascade frees the reference and the sweep reclaims
    the bytes.
86. **Several attachments can exceed the hook payload ceiling together (R6).**
    One 5 MiB attachment fits `MAX_INLINE_CONTENT_BYTES` with headroom to
    spare, but several on one message can still exceed it combined —
    `on_attachment` then fails closed with a clear error; the user can resend
    fewer.

### From D5 (gap-closure, audit finding N4): OIDC group claims

87. **RESOLVED.** `reference/channel-web` used to hardcode `scope=openid` in
    its `/authorize` redirect with no config knob at all
    (`build_authorize_url`, `main.rs`) — no spec-compliant IdP ever put a
    `groups` claim in the resulting ID token, so the coordinator's
    group-based RBAC sync (`kubeclaw_store::identity::reconcile_groups`,
    unconditionally run on every verified `oidc_jwt` turn since M2c) could
    never receive one in production, from any IdP, regardless of how many
    groups an admin bound roles to. Fixed by a new `KUBECLAW_OIDC_SCOPES`
    env var (space-separated, defaults to `"openid"` alone — backward
    compatible, no group claim requested unless a deployer opts in;
    refuses to start if set without `openid` in it). `e2e/manifests/
    channel-web.yaml` now sets it to `"openid groups email profile"`,
    proved end to end by `e2e/tests/identity.rs`'s
    `an_oidc_logins_groups_claim_gates_a_tool_via_a_group_bound_role`
    (compile-checked only, per this repo's e2e convention — not run by the
    implementer). See risk 10 above: this does not change the "stale grant
    until next login" shape, it only makes the claim reach the coordinator
    at all.

### From the unverified-ceiling gap closure, D4 (`docs/specs/2026-09-29-v2-unverified-ceiling.md`)

88. **A bound role wider than `unverified-ceiling` sits in the database
    looking wider than it acts (R1).** `GET /admin/bindings` shows the
    full bound role; only `authorize()`'s effective decision (and the
    distinct U6 audit reason) reveals the narrowing. Mitigated by
    `POST /admin/bindings`'s `warnings` field (U5) at bind time and the
    distinct `authz_audit` reason at decision time.
89. **One install-wide cap for every unverified channel type (R2).**
    `unverified-ceiling` is global, not per-channel-type — an install
    running both IRC and a second, less-trusted unverified adapter cannot
    give them different restricted ceilings. Per-type caps are future
    work if that distinction becomes needed.
90. **Existing installs get empty ceilings on unverified channels when
    they upgrade (R3).** Intentional (fail closed, U3) — migration
    `0023` seeds `unverified-ceiling` empty regardless of what an
    upgrading install's unverified channels were doing before. An
    operator must explicitly widen it post-upgrade (`docs/INSTALL.md`);
    until then, every unverified channel's effective ceiling is nothing.
91. **ACCEPTED, added 2026-09-30 (gate-4 fix, U9).** A schedule's own
    fire-time re-authorization (`fire_one`, `crates/coordinator/src/
    schedule/mod.rs`) is exempt from the unverified-ceiling cap: the
    exemption fires only for a literal `schedule:<uuid>` resource backed
    by an exact, non-wildcard grant on the raw channel ceiling
    (`is_schedule_self_resource` + `has_exact_grant`,
    `crates/policy/src/sql.rs`) — the one shape `grant_schedule_invoke`
    ever writes, to exactly the schedule's own creating principal and
    channel. Schedule creation (`tool:kubeclaw/schedule_turn`) and every
    tool/capability call inside a fired turn stay fully capped. Accepted
    because a schedule id is a UUID chosen at creation time and so can
    never be pre-named in `unverified-ceiling` (U8(b)'s widening step is
    impossible for it); without the exemption, every scheduled/
    originated turn on every unverified channel was denied
    unconditionally, which is worse than the narrow exception. See U9 in
    `docs/specs/2026-09-29-v2-unverified-ceiling.md` for the full
    reasoning and `.superpowers/sdd/gap-closure/gate4-debug-report.md`
    for the evidence that surfaced it.

### From the 2026-09-27 gap-closure audit, record-only items

97. **The channel verification scheme is a closed enum, not an open
    extension point.** `channel_manifest.verification` is
    `CHECK (verification IN ('none','oidc_jwt','matrix_event'))`
    (`crates/store/migrations/0014_channel_verification.sql`), dispatched
    by an exhaustive `match` in `crates/coordinator/src/channel/mod.rs`.
    An outside party can ship a channel adapter today under
    `verification: 'none'` (now bounded by the D4 unverified-ceiling,
    risks 88-91 above, `docs/specs/2026-09-29-v2-unverified-ceiling.md`),
    but a genuinely new cryptographically-verified scheme (e.g. an
    HMAC-signing provider that is neither OIDC nor Matrix) needs a
    coordinator code change plus a migration, not just a new adapter
    image. "Pluggable" (architecture spec locked decision, §2) holds for
    the trust-none case only. Accepted: the closed enum is what makes
    each scheme's verification code auditable in one place rather than
    adapter-supplied; widen it if and when a second real scheme is
    needed. **RESOLVED 2026-10-01** for the shared-secret webhook family
    (`docs/specs/2026-10-01-v2-signed-webhook.md`, `signed_webhook`
    verification) — Slack/GitHub/Stripe-style vendors need a manifest, not
    a coordinator code change. The residual half of this risk (a genuinely
    new, non-HMAC-shaped cryptographic scheme still needs a coordinator
    code change) stays open by design.

### From the broker WebSocket milestone, docs/specs/2026-09-30-v2-broker-websocket.md §4

92. **Token checked at the handshake and then every 10 s.** A WebSocket or CONNECT pipe opened with a Job's token (`typ` `broker-job` or scoped) is re-checked against the job registry every 10 s on the Rust data plane, through the registry cache, and is closed when the Job has ended, the registry has been unreachable beyond the grace, or its pod binding fails: the pipe closes 10 to 20 s after the Job's end, and a write stalled for the idle timeout closes it too. A pipe opened with a `broker` token without `jid` (a legacy Job token, a channel or capability token) and any pipe on the Envoy data plane is checked once and outlives its token (risk 572).
93. **Host-only (W3).** Range and Tunnel entries cannot opt into a
    WebSocket upgrade even if an operator wanted one. Extend later if a
    consumer needs it.
94. **No maximum pipe lifetime (W4).** Only an idle timeout and a
    per-entry concurrency cap bound it. Neither the upstream TCP dial
    (`websocket::dial_upstream`) nor the HTTP/1 handshake that follows it
    carries its own connect/handshake timeout -- matching the existing
    CONNECT-tunnel precedent (`connect::handle`'s own `TcpStream::connect`
    is equally bare): the idle timeout applies to the pipe once it is
    open, and is what bounds a stalled dial or handshake in practice, not
    a dedicated deadline on either step.
95. **Frames/extensions never inspected once the pipe is open.**
    Network-layer opaque egress, same class as the Tunnel's own byte
    opacity; bounded by the destination allow-list, idle timeout, and
    concurrency cap, not content inspection.
96. **Handshake header size/count bounded only by the broker listener's
    shared hyper 1.11 HTTP/1 defaults** (100 headers,
    ~408 KiB read-buffer ceiling), not a WS-specific cap (W17).

**Note — address policy is stricter than the HTTP path on a mixed DNS
answer.** A WS upgrade on a `Host` entry resolves under the same
deny-list and `.svc.cluster.local` exemption as that entry's ordinary
HTTP requests (`dns_filter::is_cluster_local_exempt`, reused by both
paths) -- but `connect::resolve_and_check` (the WS path's resolver, reused
from the Tunnel) refuses the *whole* resolution if any address in a mixed
DNS answer is denied or non-IPv4, where `dns_filter::FilteringResolver`
(the ordinary HTTP path, via `reqwest`) keeps the surviving addresses and
denies only the bad ones. Both are fail-closed; the WS path is simply the
stricter of the two on this one edge case, which can only narrow what a
WS-opted entry reaches relative to its own HTTP traffic, never widen it.

**Note — W15 `proxy_handler` hardening is a behavior change for every
Host entry, not just websocket-opted ones.** An upstream `101 Switching
Protocols` reply on the plain HTTP path (`proxy_handler`) now becomes an
opaque `502`, and the RFC 9110 hop-by-hop header set plus
`Sec-WebSocket-*` are stripped from both the request and response legs,
for every `Host` entry regardless of its `websocket` field. This closes a
pre-existing latent gap (no upstream replied `101` there before this
milestone, so it never fired in production) rather than only guarding the
new branch.

**Note — WS dialer crypto-provider fallback.**
`websocket::production_client_config` (and its test-only sibling) builds
its `rustls::ClientConfig` from whatever `CryptoProvider` is already
installed as the process default, if one is, falling back to a fresh
`ring` provider only if none is (`client_config_from_roots`) -- avoids a
startup panic from calling `rustls::ClientConfig::builder()` directly in
a workspace that links both `ring` and `aws-lc-rs` transitively.

### From the tool attachments gap-closure milestone, `docs/specs/2026-09-30-v2-tool-attachments.md` §8

98. **The new workspace caps can block a legitimate multi-file message
    (R98).** `WORKSPACE_MAX_ATTACHMENTS = 8` / `WORKSPACE_MAX_BYTES = 20
    MiB` mean a user sharing several full-resolution photos in one
    message can exceed the byte cap with as few as 4-5 files, well under
    the file-count cap — only the specific tool call fails; the LLM and
    `on_attachment` paths for the same message are unaffected. A
    deliberate, medium-confidence trade-off; tune later if real usage
    shows this binds often.
99. **The workspace init container's image is the coordinator's own
    (R99).** It runs inside an untrusted-adjacent T3-labelled pod with no
    secret, no service-account token, and no network reachability at
    all. If its `args` were ever misconfigured to omit the
    `unpack-workspace` subcommand, the full coordinator server binary
    would attempt to start inside that pod — a hang/crash bounded by the
    Job's own timeout, never a credential leak. Mitigated by a unit test
    pinning the exact `args` the Job spec builder emits.
100. **The init-container feed has its own timeout; a never-scheduled
    pod does not (R100).** The new `WORKSPACE_FEED_TIMEOUT` bounds the
    attach-and-feed step itself; a pod Kubernetes never schedules at all
    is still bounded only by the existing per-attempt outer timeout, the
    same as the main container's own wait today — no worse than existing
    behavior, not independently tunable.

**Note — `wait_for_pod`'s own error posture, UPDATED (fix round 1).** At
the time this milestone shipped, the new per-call opaque-error handling
(R-TA4, `docs/specs/2026-09-30-v2-tool-attachments.md` §11) applied only
to the workspace-prep path (`wait_for_init_container`,
`WORKSPACE_FEED_TIMEOUT`, the init-container feed); the main container's
own `wait_for_pod`, `attach_and_feed_stdin`, and `wait_for_exit_code`
still `?`-propagated an error out of the attempt as a turn-ending
failure. Gap-closure follow-up `gap/followups-g1b` closed that
inconsistency in two rounds:

- Round 0: every main-container-path Kubernetes/apiserver failure from
  the Job's own `create` onward (`jobs.create`, `wait_for_pod`,
  `attach_and_feed_stdin` to the MAIN container, `wait_for_exit_code`) now
  maps to the same fixed, opaque `JobResult::Error` shape via
  `tool_job_failed` (`jobs::k8s`'s main-container analog of
  `workspace_failed`) — fails only that tool call, never the whole turn,
  consistently with the workspace path.
- Round 1 (R-G1-2, a spec-review follow-up): converted two more of
  `attempt`'s sites the same way. `resolve_base_url_envs` erroring (a
  tool declaring a credential with no matching catalog entry) is a
  per-tool catalog-consistency bug, not an authorization refusal —
  unlike `credential_ids`'s tunnel-destination check right above it in
  the same function, nothing is being *refused* here, just a dangling
  reference resolved; this is the exact incident recorded earlier in
  this document (the tool-attachments gate's empty-`credential_id` e2e
  fixture, above) that used to kill the whole turn. The
  capability token Secret's own `create` is the same apiserver
  Create class as `jobs.create` — ordinary cluster-mutation failure
  modes (quota, rate-limit, apiserver blip), not identity-scoped just
  because it happens to run first. `JobCleanupGuard` is now constructed
  *before* that `create` call (previously just after a confirmed
  success) so a cleanup attempt still fires even on the ambiguous
  outcome where the client sees the call fail but the apiserver actually
  processed it.

`attempt`'s remaining pre-Job steps (`credential_ids`'s T13(i)
tunnel-credential gate, `KeyRing::mint`, `build_job_spec`) are
deliberately still unchanged — `credential_ids` is a genuine
authorization refusal (explicitly out of scope both rounds);
`KeyRing::mint` and `build_job_spec` are pure/local with no apiserver
call and no real failure mode under validated input. No new e2e coverage
was added for the apiserver-level sites (`jobs.create`, `wait_for_pod`,
`attach_and_feed_stdin`, `wait_for_exit_code`, `secrets.create`): unlike
the workspace path's forced-image-swap failure (deterministically
triggerable, see the e2e note below), these are the Kubernetes API
itself erroring (a `list`/`get`/`create` call), with no fault-injection
harness in this repo to trigger them against a real cluster. Round 0
covered the turn-loop-level contract via a `FakeJobRunner` integration
test and unit tests on `tool_job_failed`'s pure mapping, but left the
`K8sJobRunner` call sites themselves mutation-untested (confirmed
empirically: reverting any one of the four to a bare `?` passed every
test that existed at the time). Round 1 closed that specific gap instead
of just documenting it: `jobs/k8s/`'s own test modules now
builds a real `K8sJobRunner` over a fake, non-cluster `kube::Client`
(`kube::Client::new(service, ns)`, kube 0.95, accepts any
`tower::Service` — `tower`/`http`/`http-body-util` added as coordinator
dev-dependencies, no new versions resolved, all three already in the
dependency graph via `kube`/`kube-client`) and calls the private
`attempt` method directly with a scripted sequence of apiserver
responses, asserting the opaque `JobResult::Error` at `resolve_base_url_
envs`, `secrets.create`, `jobs.create`, and `wait_for_pod`'s failure
points. Mutation-checked: reverting `jobs.create`'s conversion back to a
bare `?` makes its new test fail. `attach_and_feed_stdin`'s success path
(a WebSocket upgrade) remains unmocked — not attempted, per the same
cost/benefit judgment the review itself made.

**Note — the e2e forced-failure test adds wall-clock to the gate, not
just a test count.** `e2e/tests/attachments.rs`'s
`a_broken_workspace_init_container_fails_only_that_tool_call_and_the_turn_completes`
forces its failure by swapping the cluster-wide
`KUBECLAW_WORKSPACE_INIT_IMAGE` and restarting `deployment/coordinator`
(`set_workspace_init_image`), then restores the real image and restarts
again via a `Drop` guard (`WorkspaceInitImageGuard`) before any other
test can observe the broken value — two full coordinator rollouts beyond
what any other single test in the suite needs, each waited out to
stability. Expect this one test to add noticeably more wall-clock to a
full e2e run than its position in the test count would suggest.

### Matrix bot provisioning runbook (M16)

Decision M16 (spec §2) calls for an operator runbook rather than any
automated provisioning; `e2e/tests/matrix.rs` runs exactly this sequence
programmatically for a fresh bot account every test run, proved live
against a real Conduit homeserver:

1. Read the homeserver's registration token (in e2e, a Kubernetes Secret;
   in production, whatever the homeserver operator issued):
   `kubectl -n kubeclaw-e2e get secret conduit-registration -o
   jsonpath='{.data.token}' | base64 -d`.
2. Register the bot account directly against the homeserver's
   client-server API (never through the broker — the broker's catalog
   exists for the *adapter's* runtime traffic, not for operator
   provisioning, which has its own network path to the homeserver):
   `POST /_matrix/client/v3/register` with `{"username": "<bot>",
   "password": "<bot-password>", "auth": {"type":
   "m.login.registration_token", "token": "<token>"}}`.
3. Log in as the bot to obtain a fresh access token and the bot's own
   mxid: `POST /_matrix/client/v3/login` with `{"type":
   "m.login.password", "identifier": {"type": "m.id.user", "user":
   "<bot>"}, "password": "<bot-password>"}` → `{"user_id": "@<bot>:<server>",
   "access_token": "..."}`.
4. Store the access token as the broker's `matrix-bot-token` credential —
   a **merge patch** using the Secret's `stringData` field (the API server
   base64-encodes and merges it into `.data` server-side), not a full
   recreate, so it never clobbers the *other* upstream credentials sharing
   the same `broker-credentials` Secret:
   `kubectl -n kubeclaw-e2e patch secret broker-credentials --type=merge
   -p '{"stringData":{"matrix-bot-token":"<access_token>"}}'`. Both the
   `matrix-client` and `matrix-verify` broker-catalog entries
   (`e2e/manifests/broker.yaml`) reference this same key.
5. Restart the broker so it re-mounts the updated Secret (a Secret mounted
   as a whole directory, unlike the broker's `subPath`-mounted catalog and
   signing key, is refreshed live by kubelet on a short delay — cluster-up
   restarts it anyway, for a change to take effect immediately rather than
   racing that refresh): `kubectl -n kubeclaw-e2e rollout restart
   deployment/broker`.
6. Set the adapter's `MATRIX_BOT_USER_ID` to the mxid step 3 returned, and
   deploy. **Bake this into the manifest at apply time rather than
   applying a placeholder and patching the live Deployment's env
   afterward** — found live: `kubectl apply` (placeholder) followed by
   `kubectl set env` (real value) is two rollouts, and Kubernetes' default
   RollingUpdate strategy *surges* the new pod before terminating the old
   one. During that overlap, the still-running placeholder-configured pod
   never recognizes the bot's own replies as its own (`MATRIX_BOT_USER_ID`
   never matches), and relays them straight back to the coordinator as new
   inbound messages — a self-triggering echo loop (observed directly:
   "hello" → "echo: hello" → "echo: echo: hello" → ... about a dozen turns
   in under two seconds, until the seeded quota bucket cut it off).
   `e2e/manifests/channel-matrix.yaml` also sets `strategy: {type:
   Recreate}` on the Deployment as a second, independent guard: it
   guarantees at most one generation of this adapter is ever polling a
   room at a time, regardless of how its env changes.
7. Confirm the `channel_manifest` row for `type = 'matrix'` has
   `verification = 'matrix_event'`, and that the coordinator has
   `KUBECLAW_BROKER_MATRIX_VERIFY_URL` pointed at the broker's
   `matrix-verify` catalog path (`e2e/manifests/coordinator.yaml`).

### From the group 1 follow-ups gap closure, `.superpowers/sdd/g1/progress.md`

101. **A `Tunnel` entry that also sets `credential_ref` is not audited
    on a token-verification denial reaching `proxy_handler` (R101).**
    R-G1-1 (§5k) closed the audit gap for `Host`-entry denials; a
    `Tunnel` entry only reaches that same denial path at all if it
    unusually also sets `credential_ref`
    (`crates/broker/src/proxy.rs`'s `verify_capability_token` call
    site) — an ordinary `Tunnel` refusal goes through `connect::
    handle`'s own `verify_tunnel`/`audit_tunnel` instead, already
    audited there. Narrow: no shipped catalog entry uses this shape.
    Fix: give that denial branch a `dest` (e.g. the entry's static
    `Tunnel` target) instead of `None`, same as the `Host` and `Range`
    cases right above it.
102. **`K8sJobRunner::attach_and_feed_stdin`'s success path and
    `wait_for_exit_code` are not covered by the `mock_apiserver_tests`
    module (R102).** Fix round 1 (R-G1-2) added real-`K8sJobRunner`-
    over-fake-apiserver tests for `resolve_base_url_envs`,
    `secrets.create`, `jobs.create`, and `wait_for_pod`'s failure points
    (`crates/coordinator/src/jobs/k8s/`), but `attach_and_feed_stdin`'s
    success path is a real WebSocket upgrade (`Api::attach`), not
    cheaply mockable over a plain `tower::Service`; it and
    `wait_for_exit_code` remain covered only by e2e, not by a
    mutation-checked workspace test.

### From the `signed_webhook` scheme spec, `docs/specs/2026-10-01-v2-signed-webhook.md` §7

103. **Shared-secret ceiling.** `signed_webhook`'s trust is only as strong
     as the broker-held signing secret: anyone who can get the broker to
     compute an HMAC against a given `Verify` credential on their behalf
     can mint identities within that instance's namespace. This is
     inherent to shared-secret webhook signing (Slack/GitHub/Stripe all
     work this way) — there is no public-key alternative for this vendor
     family. Scoped by the existing capability-token discipline: only the
     coordinator itself (`workload == "coordinator"`) can ever call
     `/verify/{entry_id}` at all.
104. **JSON-only bodies.** A non-JSON signed webhook body (e.g. a Slack
     slash-command's form-encoded body) is refused outright; no
     form-encoded support in this milestone.
105. **No attachments.** Any `signed_webhook` message carrying attachments
     is refused outright with an explicit error; attachment support for
     this scheme is deferred.
106. **Flood cost before authentication.** Cheap pre-checks run before the
     one broker round trip, but an already-authenticated adapter session
     can still make the coordinator spend one HMAC round trip per
     syntactically-plausible garbage POST. No new rate limiting is added
     in this milestone beyond the existing per-channel-instance quota
     (which runs inside the turn loop, after verification).
107. **Socket Mode / no-per-request-proof transports stay unverified.**
     A Slack Socket Mode (or any similar) adapter has no per-request
     artifact to independently check, so it ships under `verification:
     none`, fully D4-capped — this milestone adds no "weaker verified"
     tier for it, and none is possible without a genuine per-request
     proof.

### From the `signed_webhook` e2e harness and implementation findings

108. **Coordinator tracing output contains ANSI colour codes on non-TTY
     output.** `tracing_subscriber::fmt::init()` emits ANSI escape sequences
     even when stdout is not a TTY, so `kubectl logs` output contains escape
     sequences between field names and values (found 2026-10-01 while writing
     signed_webhook e2e; the e2e `wait_for_log_line` helper strips them).
     Fix: `.with_ansi(std::io::stdout().is_terminal())` or an env toggle.
109. **e2e `wait_for_log_line` swallows kubectl errors and reports only
     recent logs on timeout.** `wait_for_log_line` (e2e/tests/support/mod.rs)
     swallows a `kubectl logs` failure on each poll and on timeout reports
     only the last observed logs, not the kubectl error — failure still
     surfaces as a timeout (no false pass) but the diagnosis is misleading.
110. **Signed webhook replay dedupe refusal is logged at debug level.**
     The signed_webhook replay (dedupe) refusal is logged at `debug!`, which
     the coordinator's default INFO level hides; the e2e replay case can
     therefore only assert "no second reply", not the dedupe-specific reason
     (deliberate — vendor retries are routine; integration tests assert the
     inbound_seen row).

### From the capability composition spec, `docs/specs/2026-10-02-v2-capability-composition.md` §9

111. **`replicas: 1` assumption.** The per-turn budget counter and the
     live-turn set are in coordinator memory. With more than one replica a
     turn token could be presented to a replica that does not know the turn
     (refused — fail closed) but the budget could be split across replicas.
     The quota buckets (Postgres) remain the hard bound; the counter is
     best-effort. Revisit with any multi-replica coordinator work.
     Note (agent run leases, risk 292): subagent run rows no longer depend on it
     (owner and lease per row), but everything above is still per process.
     Note (singleton lock, remediation R1): one replica is now ENFORCED by a Postgres
     advisory lock (a second coordinator waits, not Ready); the budget counter and
     the live-turn set stay per process.
     Note (durable turns, risk 169): turn rows are leased too, so a queued message
     and an interrupted turn survive a restart; the slots, live-turn set and budget
     counter above are still per process.
112. **`via` attribution is best-effort under workload collusion.** `via` is
     the manifest the coordinator minted the token for; a capability that
     hands its delegation token to another workload lets that workload act
     "as" it until the turn ends or the token expires. The *charged
     principal* is never forgeable; only the `via` label and the `uses`
     declaration it implies can be lent.
113. **Offline `mint-workload-token` has no allow-list for capability
     Deployments** (pre-existing): an operator with the keyring can mint any
     broker token; unchanged by this spec, noted because delegation makes a
     capability's network position more valuable.
114. **Tool Jobs are not `/mcp` targets** (D16). A tool Job can *call* the
     gateway but cannot be called by another workload; future work.
     A capability can now start a subagent run (`POST /v1/agent-runs`, risks
     312-315) whose profile uses registry tools, but that is a coordinator-run
     loop, not a call of a tool Job by the capability: this risk still stands.
115. **Quota counts calls, not tokens.** One `llm_call` is one request
     regardless of size; `max_tokens_cap` and the body cap bound a single
     call's cost, and a named human with no `llm_call` bucket is
     unrestricted by the existing missing-bucket rule (bounded only by the
     per-turn budget and `llm_turn`). Token and cost usage budgets now exist
     separately (risks 405-410); quotas still count calls.
116. **Service tokens are bearer credentials until rotated or expired.**
     Anyone holding one can act as `svc:<cap>` within that principal's
     grants and buckets for up to 90 days; mitigations are rotate-on-demand,
     disable, short `--ttl-secs`, and the default buckets (capacity 60, refilling 60 per hour).
117. **The D9 migration grants nested-LLM spend broadly.** Every role that
     could use any tool or capability can, after upgrade, let a *declared*
     capability spend LLM calls on its users' behalf. It is explicit, visible
     in `role get`, and removable per role; the alternative (no seeding)
     would silently break every installed capability that later declares
     `uses.llm`.
118. **Delegation tokens traverse the broker and (for tool Jobs) the process
     environment.** They are short-lived, audience-pinned to the gateway,
     refused by the broker for credential spending, and die with the turn;
     but a capability or tool that logs its `ANTHROPIC_API_KEY`/inbound header
     leaks a token valid until turn end.

### From the capability composition implementation (cycle 1 findings)

119. **Admin-only race: capability delete concurrent with a first mint.**
     `capability delete` retires `svc:<cap>` first; if no principal exists yet
     that retirement is a no-op, and a `service-token mint` racing it can
     create an active service principal for a capability that is then
     deleted. Admin-only (both calls require `admin:capabilities`). Repair:
     `kubeclaw-admin user disable svc:<cap>`.
120. **Input cost is bounded only by the body cap; server tools pass
     through uninspected.** `max_tokens` bounds output only; a request's
     input size is bounded by the 4 MiB body cap (effectively 2 MiB via the
     broker). Server-side tools in the request (e.g. `web_search`) are
     forwarded to the upstream uninspected.
121. **One principal can hold every gateway permit.** The 64-permit global
     concurrency cap has no per-principal in-flight cap and streams have no
     idle-gap timeout, so one authenticated principal can hold all 64 permits
     with streams of up to 300 s.
     (Superseded by risk 496: the single 64-permit pool is now a pre-auth pool and four route pools with per-caller caps.)
122. **`conversation_ref` emptiness is not validated at channel ingress.**
     An empty ref makes turn-mode delegation minting fail (the shape rules
     require it non-empty). Handled per path: fail-open hooks skip that hook,
     tool calls (capability and Job) get a per-call `isError` result and the
     turn continues, but `on_attachment` fails closed and aborts the turn.
123. **`/mcp tools/list` is unmetered and audits per declared capability.**
     It is not charged to quota or the nested budget and writes one
     `authz_audit` row per declared capability per call, so an authenticated
     workload can grow the audit table by polling. Suggested follow-up:
     rate-limit or charge `tools/list`.
124. **`/mcp` reveals capability-name existence (accepted).** A registered but
     undeclared capability is an audited 403 `not_declared`; an unknown name
     is a plain 400. Accepted: capability names are not secret, and auditing
     unknown names would let callers write attacker-chosen audit rows.
125. **Coverage gap: no live e2e for a tool Job with `uses.llm`.** Nothing
     proves a tool Job receives its delegation env/file and reaches the
     gateway (unit, mock-apiserver and integration tests only). Needs a
     gateway-calling reference tool image.
126. **Pre-auth gateway starvation.** The `kubeclaw-gateway` broker
     passthrough needs no broker token, so any pod that can reach the broker
     can hold all 64 gateway permits with slow or stalled requests (up to 30 s
     each before authentication; authenticated SSE up to 300 s, see risk 121
     for that half). Nested calls were affected, and so were the Job registry
     lookup every Job token depends on and the broker's own egress reports,
     which used the same pool; those two routes now check their token before
     taking any permit and have pools of their own (risk 496). The
     coordinator's own LLM path bypasses the gateway. Follow-up: a per-peer
     or per-`sub` in-flight limit, or a keyed pre-auth limiter.
     (Superseded by risk 496: the single 64-permit pool is now a pre-auth pool and route pools with per-caller caps.)
127. **Service-mode child delegations can be retained and replayed.** A callee
     B receives a child token whose `exp` equals the parent's (spec §13 C11);
     in service mode that can be days, so B may keep and replay it, bounded by
     B's declared `uses` intersected with svc:A's grants, until svc:A's epoch
     is bumped (`capability service-token rotate`). Follow-up: cap the child
     TTL in service mode.
128. **Session-guard tests don't drive the real panic/abort path.** The
     channel `SessionGuard` (coordinator `channel/mod.rs`) is tested by
     building the guard by hand; only the normal-exit path is covered
     through `handle_connection_body` (channel_service). Follow-up: a test
     that panics/aborts inside the real function.
129. **A poisoned registry mutex aborts during unwind.** `disconnect` (called
     from the guard's `Drop`) uses `lock().unwrap()`; if another task already
     poisoned the `ConnectionRegistry` mutex, a panicking session aborts the
     process. Pre-existing hazard class. Follow-up: `into_inner()` on poison.
130. **Routing never falls back to an older live session.** RESOLVED by G8
     (`docs/specs/2026-10-05-v2-rich-results.md` §8): when the current session
     ends or is revoked the most recently attached SURVIVING session is promoted
     and buffered replies are flushed to it; a revoked session is never promoted,
     instance delete promotes nothing. Residual: features follow the session
     current at send time (risk 148).
131. **No per-instance upload quota (restates risk 84).** A channel
     credential can upload unbounded distinct blobs (5 MiB each); a re-upload
     of identical bytes now also refreshes the blob's GC clock.

#### Follow-up wave before merge (groups A, B, C)

Groups A and B were fixed with tests; Group C was docs and e2e changes only
(e2e compile-checked, not run). The behaviour changes are documented in the
spec (§4.6-§4.8, §4.12), the author guide and `docs/INSTALL.md`: shared capped
body read for `/mcp` (400 vs 413, early `Content-Length` refusal);
upstream `request-id` passthrough; coordinator exit when the gateway listener
dies after startup; `ANTHROPIC_API_KEY` `base_url_envs` refusal and Secret
created only after env config resolves; a duplicate live turn id is refused
(no work, no tokens, generic terminal error, first turn untouched);
identity-mint failures follow the per-path posture (see the author guide);
migration 0025 NOTICE only on a real insert; `Uses` is `deny_unknown_fields`
(see its doc comment for the rollout caveat); `valid_principal_name` removed.

**Live e2e re-run at the merge gate: 100 passed, 0 failed, 3 ignored (see the gate bullet in §2).**

**Deferred as significant (recorded, not fixed):**

- No live e2e for a tool Job with `uses.llm` (needs a gateway-calling reference
  tool image): risk 125.
- Empty `conversation_ref` not validated at channel ingress (changes the
  ingress contract for every adapter): risk 122.
- The e2e harness's `run_admin_cli` and kubectl helpers have unbounded waits
  (pre-existing, harness-wide change).
- Per-peer/per-`sub` gateway in-flight limiter (risks 121, 126) and a child-TTL
  cap for service mode (risk 127): new mechanisms needing their own design.
- `uses.capabilities` has no `maxItems` (schema contract change; bounded by
  the single ANY query).
- `VerifyingKeyRing::verify_identity` has its own key lookup, separate from the
  delegation path (different key storage; changing it would touch the
  capability-facing verifier).

#### D0 outcome and upgrade notes

**D0 outcome (spec §5).** The survey was right — no runtime credential
check existed (`turn/mod.rs` `run_one_tool_call` re-authorized `tool:<name>`
only; `jobs/mod.rs` `credential_ids` checks tunnel/verify entries only). Test
`a_tool_job_is_not_run_for_a_credential_the_principal_lacks_control_granted_runs`
(`crates/coordinator/tests/turn_loop.rs`) failed before the fix (`jobs_run`
was 1) and passes after; enforcement is `turn/tools.rs::authorize_credential`,
called from the Registry arm once per declared credential. Every decision is
audited; a denial is a per-call `isError` result naming the denied credential
ids, and no Job (hence no broker token) is created.

**Upgrade notes** (D0 is behaviour-changing; D9 grants `invoke llm:messages`; gateway pieces for custom overlays; bind-failure remedy) live in one place: `docs/INSTALL.md`, section "Upgrading to capability composition (migration 0025)".

### From principal claims (G1), `docs/specs/2026-10-04-v2-principal-claims.md` §10

132. **IdP group freshness is bounded by reconciliation.** `oidc:<issuer>` groups are
     as fresh as the last OIDC login or verified inbound carrying an OIDC JWT; a removal at the
     IdP is invisible until then and background turns use the last reconciled state (pinned by
     `an_idp_group_removed_without_reconciliation_still_appears_until_reconciled`).
     Follow-up: on-demand or periodic reconciliation for background turns.
133. **Tool-Job claims are valid for the Job's lifetime.** The identity file is minted once at
     Job creation (exp = timeout + 15 s) and not refreshed; a user suspended mid-Job keeps valid
     claims until it expires.
     Follow-up: none, accepted by design: the file is a bounded-lifetime token like every
     other, and refreshing it would need a channel into a running Job.
134. **A group is as trustworthy as its creation authority.** A KubeClaw admin can create a
     `local` group with any name; `source` is the mitigation and workloads must filter on it.
     Follow-up: none, accepted by design: group creation is an administrator privilege, and
     the guide tells authors to filter on `source`.
135. **Every claim-carrying mint reads the database, and `channel_verified` rides on every call
     token.** By design (no claims cache) each capability call, hook call, callee call and Job
     creation does one channel-verification read, plus one attribute read when claims are
     declared; a channel-manifest read failure therefore fails the call for EVERY capability,
     declared or not (fail closed). Measured: a typical 10-group token is 1419 bytes against the
     4096 default. A disabled user never gets a claim-carrying token, but an undeclared
     capability/hook still receives the flag-only token (spec §12 C3).
     Follow-up: none, accepted by design: fresh reads are what keep the freshness bounds
     short; a cache would be the change to revisit if load demands it.

### From schedule lifecycle (G2), `docs/specs/2026-10-05-v2-schedule-lifecycle.md` §10

136. **Cancel and create are not atomic (no update).** "Change the schedule" is create-then-cancel;
     a failure between the steps leaves both active and the old one keeps firing until cancelled.
     Create-first was chosen so a failure never loses the user's automation.
     Follow-up: an update tool if a user need appears; it would be a single transaction.
137. **Quota cannot be reclaimed by cancelling.** `ScheduleCreate` is a token-bucket rate limit, not
     an active count; cancel refunds nothing and there is no slot to free.
     Follow-up: none, accepted by design: a rate limit has no slot to return.
138. **Cancel leaves an in-flight turn running.** A scheduled turn that has started completes and
     delivers; only later occurrences are stopped. A fire racing a cancel can also spend one
     `schedule_fire` quota token and leave one allow audit row.
     Follow-up: delivered by G5a (risk 178): a running scheduled turn can now be cancelled by its principal or an operator (`kubeclaw-admin turn cancel`); `cancel_schedule` still does NOT cancel a running scheduled turn, and a turn cancel does not stop the schedule's later occurrences, so use both to stop a schedule fully.
139. **Cancelled rows are retained.** The model list orders non-cancelled rows first, so cancelled rows
     never crowd out live ones; with more than 50 live rows the oldest are omitted (`truncated: true`)
     and the operator uses the admin list.
     Follow-up: retention/GC of old cancelled rows if volume warrants.
140. **Cancelled rows of a deleted channel instance are orphaned.** They reappear (after live ones) in
     the model list if a new instance reuses the id and conversation.
     Follow-up: none, accepted: they can never fire and sort after live rows.
141. **A fire-time deny racing a cancel leaves one `authz_audit` deny row** written by `authorize()`
     itself, with no failure recorded on the schedule.
     Follow-up: none, accepted by design: the audit row is truthful about the deny.
142. **Built-in tool errors reach the model as raw error text** (e.g. sqlx messages). They are now
     logged at `warn` (tool, principal, error) but not sanitised.
     Follow-up: a typed `ToolError { UserFacing(String), Internal(anyhow) }` so user-facing texts (e.g.
     `no such schedule in this conversation`, invalid-arguments messages) stay visible while internal
     errors become an opaque message; touches `schedule_turn`, `read_message` and the schedule
     lifecycle built-ins.
     RESOLVED by typed tool failures (`docs/specs/2026-10-30-v2-typed-tool-failures.md` D7): `ToolError::user_facing` marks the errors meant for the
     model; every other built-in error becomes `built-in tool {name} failed: internal error` and is logged.
     Follow-up (typed tool failures): a turn that panics ends with an empty `OutboundRich` (channel/mod.rs
     panic recovery), so failures recorded before the panic are not reported.
     Follow-up (typed tool failures): a non-acks End buffered while no session is live is drained to a
     re-registered session without re-applying that session's features (channel/registry.rs `drain_pending`).
     Same pre-existing pattern as consulted_links/attachments; it matters only if an adapter downgrades
     `tool_events` between sessions.
143. **A registry tool result that is not MCP-shaped renders as `null` to the model.**
     `job_result_to_content` (crates/coordinator/src/turn/mod.rs) passes `JobResult::Ok(v)` through
     verbatim; built-ins are now MCP-wrapped (G2) but registry tools are not. The tool contract
     (`tool-result.schema.json`) requires MCP shape, so a conforming tool is unaffected.
     Follow-up: validate or wrap non-conforming registry results the same way.
     RESOLVED by G3 (spec §4.1): registry Job results go through `rich::wrap_non_mcp`.

### From rich results and routing fallback (G3 + G8), `docs/specs/2026-10-05-v2-rich-results.md` §12

Status: G3 + G8 MERGED to v2 (2026-10-05); gates: workspace 2012/0/2,
live e2e 105 passed + rich_results 2/2 after the harness ANSI fix.

144. **Consulted links are tool-supplied and unverified.** The coordinator
     checks scheme/shape only; a tool can report any http(s) URL and title. A
     link is not a citation and does not prove the model used it. Adapters
     must render with that caveat. Follow-up: citation verification (out of
     scope).
145. **Outbound blobs share the missing upload quota (restates 84/131).**
     Produced attachments are stored for the life of the conversation; storage
     grows across turns bounded only by the per-turn caps (10 MiB, 10 files).
     They will join the per-instance quota when it lands.
146. **A tool-result image is visible to the model only in the turn that
     produced it.** Replay shows a text placeholder; the model cannot
     re-inspect the image in a later turn (it must call the tool again).
     Conscious trade: bounds context-window cost.
147. **Audience is tool-controlled.** A tool that marks a block `["user"]`
     hides it from the model; a tool that marks text `["user"]` makes the user
     receive a `text/plain` file. The coordinator enforces the matrix, not the
     tool's honesty.
148. **Features are evaluated at send time.** A buffered `OutboundEnd`
     redelivered (reconnect or G8 promotion) to a session with different
     features keeps the shape it was built with: an attachment the new session
     cannot render is ignored by it, with no note. Likewise a buffered end keeps
     the gating of the features known at send time: a reconnect with different
     features gets the old gating.
149. **Magic bytes are a prefix check.** A polyglot that starts with a valid
     PNG header passes. Defence in depth is the adapter guide's
     serve-as-attachment + `nosniff` rule and that images are never rendered
     by the coordinator.
150. **Blob fetch is instance-wide, not conversation-scoped.** Any live
     session of an instance (and anyone holding its credential) can fetch every
     blob of that instance by hash. An adapter serving several conversations
     must authorize by conversation itself before handing bytes to a user.
151. **`finish_turn` stores up to 10 MiB per turn even for channels that never
     declared `Features.attachments`.** Blobs are stored and linked before the
     features gate (which only drops the refs from the end), and there is no
     per-principal storage quota yet (links risk 84), so any granted tool can
     grow the database this way. Cheap follow-up: thread the features into
     `finish_turn` and skip storage when the channel cannot render attachments.
152. **A backlog behind a live-but-full session drains only on the next
     route/attach/promotion.** There is no wake when the receiver drains, so
     pending replies queued behind a full channel wait for the next event that
     runs the drain loop.
153. **Embedding inputs and vectors are not inspected.** The gateway
     validates shape and size only; whatever text a granted capability embeds
     goes to the operator-chosen upstream, and the vectors come back
     uninspected (no content filtering, no dimension or NaN validation of the
     response). External data-handling is the operator's choice of upstream.
154. **Embedding quota is count-based, not token-metered.** One call with 256
     long inputs costs one `embedding_call`; bounded by the 4 MiB body cap and
     the 256-item cap, not by tokens (restates 115). Usage is logged only.
155. **A named human without an `embedding_call` bucket is unrestricted.** The
     existing "missing bucket ⇒ unrestricted for a named principal" rule
     applies; migration 0028 and the mint route provision service principals
     only. Operators must `quota set --kind embedding_call` for humans they want
     bounded; anonymous without a bucket is denied.
156. **One upstream and one model allow-list per operation.** No per-model
     routing, no fallback upstream; a model alias that the upstream rewrites is
     matched on the name the caller sent. Out of scope here (G4b+).
157. **`operation_not_configured` is visible before authentication.** Any
     caller that can reach the gateway listener (workloads, only through the
     broker) can learn whether the embeddings operation is enabled. The answer
     is a property of the gateway, not of a principal, and no secret is involved.
158. **The embeddings response is buffered up to the cap and not validated.**
     Worst case memory is 64 in-flight × `…_MAX_RESPONSE_BYTES` (≤ 16 MiB ⇒ 1 GiB);
     the default is 8 MiB (the same worst case as messages today). A 2xx body
     that is not an embeddings response passes through unchanged. The 64-permit
     in-flight pool is shared by `/v1/messages`, `/v1/embeddings` and `/mcp`, so an
     embeddings burst (each call may hold a permit for up to 300 s) can starve LLM
     calls and `/mcp`; there are no per-operation pools.
     (Superseded by risk 496: the single 64-permit pool is now a pre-auth pool and four route pools with per-caller caps.)
159. **Rollout order.** An older coordinator that reads a manifest with
     `uses.embeddings: true` treats it as declaring nothing (the existing
     fail-closed `deny_unknown_fields` posture, with a `warn!`); roll all
     coordinators before registering such a manifest. A rolled-back coordinator
     also cannot serve `/v1/embeddings` (404 from the router).
160. **Embeddings share the per-turn nested-call budget.** A capability that
     embeds many chunks in one turn can exhaust the default budget of 32 and
     starve its own LLM calls in that turn. Batch inputs (≤ 256 per call) or
     raise `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN`; per-operation budgets
     are not built. The same sharing holds for the 64-permit in-flight pool
     across `/v1/messages`, `/v1/embeddings` and `/mcp` (see 158).
     (Superseded by risk 496: the single 64-permit pool is now a pre-auth pool and four route pools with per-caller caps.)
161. **`/v1/messages` and `/mcp` validation parse the whole body into a
     `serde_json::Value` (pre-existing).** A 4 MiB body of small integers becomes
     far more as `Value` nodes; bounded by the 4 MiB body cap x 64 in-flight
     permits. `/v1/embeddings` does NOT: its validation is typed and streaming
     (serde visitors record only field shapes, the `input` walk stops at the 257th
     item), so its memory cost is independent of the body's element count.
     (Superseded by risk 496: the single 64-permit pool is now a pre-auth pool and four route pools with per-caller caps.)
162. **Provider non-2xx error bodies pass through verbatim.** An upstream
     error (any non-2xx, buffered up to the cap) reaches the workload
     unmodified, so it may carry masked key fragments (an OpenAI 401 echoes
     `Incorrect API key provided: sk-...abcd`) or provider internals. The
     gateway does not scrub provider text; an operator who cannot accept that
     should not point the embeddings upstream at a provider that echoes it.
     The same holds for chat: a provider non-2xx body passes through verbatim
     on `/v1/chat/completions` as on `/v1/embeddings`.
163. **Chat requests and responses are not inspected beyond §3.2.** `messages`
     content, images, audio, `tools`, `tool_choice`, `response_format`,
     `web_search_options`, `modalities`, `service_tier`, `store`, `metadata`,
     `user` and every other field pass to the operator-chosen upstream untouched
     and are priced there. A granted capability can therefore spend on provider
     tools (search, code interpreter style features), ask the provider to store
     the exchange (`store: true`), or stamp an end-user id of its choosing into
     the provider's abuse monitoring (`user`). Completions come back
     uninspected. Data handling by an external party is the operator's choice of upstream.
164. **Chat shares the `llm_call` budget and the per-turn nested budget.** The
     quota is count-based, not token-metered (restates 115/154): one call with a
     4 MiB prompt and the maximum `max_completion_tokens` costs one `llm_call`.
     A capability that mixes Anthropic and OpenAI calls spends one bucket and one
     per-turn budget of 32 (risk 160 restated); a named human without an
     `llm_call` bucket is unrestricted (risk 155 restated). No separate
     `chat_call` kind exists (R6).
165. **Stream usage is best-effort and only as good as the upstream.** For a
     streamed chat call the gateway sets `stream_options.include_usage = true`
     in the forwarded body itself (merged into the caller's `stream_options`,
     other keys kept), so metering never depends on the caller; a caller that
     did not ask has the trailing usage-only chunk removed from the stream it
     receives. Events are framed at a blank line whatever the line ending
     (`\n`, `\r\n` or a lone `\r`), so CRLF streams are metered; a stream whose
     event exceeds `MAX_SSE_BUFFER_BYTES` unterminated still yields no usage
     (and is then relayed unstripped). Absent
     usage is omitted, never invented or zeroed. The usage read is what the
     usage ledger and budgets count (risks 405-410); an unmeasured call is
     counted in `kubeclaw_llm_usage_unmeasured_total`, not in a budget.
166. **The output-token cap is validated, not enforced.** The gateway proves a
     bounded `max_tokens`/`max_completion_tokens` and `n = 1` were SENT; an
     upstream that ignores the field, counts it differently (reasoning tokens),
     or rejects the legacy spelling is not policed. `max_tokens: 0` passes the
     gateway like it passes `/v1/messages`.
167. **A stream holds an in-flight permit for its whole life.** The 64-permit
     pool is shared by every route, and a chat stream may run until the 300 s
     upstream client timeout (no byte cap on a 2xx stream, R9), so a burst of
     long streams can starve messages, embeddings and `/mcp` (restates 158; there
     are no per-operation pools).
     (Superseded by risk 496: the single 64-permit pool is now a pre-auth pool and four route pools with per-caller caps.)
168. **Top-level key case folding is refused, nested keys are not inspected.**
     Go-style upstreams match JSON keys case-insensitively (Unicode simple
     folding, last wins), so `MODEL` / `MAX_TOKENS` beside the checked key would
     bypass the allow-list and cap. The shared top-level duplicate-key guard
     therefore refuses any two top-level keys equal under folding (U+017F and
     U+212A included) on `/v1/messages`, `/v1/embeddings`, `/v1/chat/completions`
     (and the `/mcp` envelope). The same differential on a NESTED field the
     gateway never reads (e.g. inside `messages`) cannot change an authorization
     decision. A top-level key that a folding upstream would treat as a checked
     field but that is not a fold of its name (e.g. a provider alias) is not
     detectable here.
169. **Slots and ordering: the database holds them in active mode; they are per process in single mode only by being one process.** The queue survives a restart (durable `turn` rows, migration `0091`). With several coordinators (active mode, HA R7, R11) one running turn per conversation is enforced by a unique index on the `turn` table (migration `0114`) and the queue order by `turn.queue_seq`, and a cancel or admin cancel reaches the holder through the row and a change notification, so the old failure (two turns of one conversation at once, a cancel that only reaches one replica) no longer applies. What stays: the order between two sessions of one channel instance is the order of admission only (risk 508), and the in-process limits are counted per coordinator (risk 504). `deploy/base/coordinator.yaml` stays at `replicas: 1` in single mode; the component `coordinator-ha` runs three (INSTALL "Running several coordinators (active mode)").
170. **CANCEL is refused on `matrix_event` and `signed_webhook`; honoured on `oidc_jwt` after full verification, owner-scoped** (narrowed 2026-10-15, deferred adapter issues S3, #60).
     `matrix_event` and `signed_webhook` authenticate identity (and for two of them
     the text) but not `control`; honouring it would let a captured signed message
     be replayed as a cancel. On those channels only the admin route cancels, until
     a per-scheme binding exists. Residual on `oidc_jwt`: a captured unexpired ID
     token can cancel the victim's own running turn for `exp` plus 60 s; there is no
     `jti` replay cache.
171. **Cancellation is cooperative toward the outside world.** Dropping a tool
     future deletes the Job and drops capability HTTP, and a best-effort MCP
     `notifications/cancelled` is sent, but a capability or tool may ignore it, and
     a side effect already in flight (an upload, a purchase) may still complete. The
     model sees only the synthetic "interrupted" result. Tools with side effects
     must be idempotent or compensating; the capability author guide says so.
172. **A dropped in-flight INSERT can commit after cleanup reads.** The body is
     dropped mid-query; sqlx finishes the already-sent statement server-side. If
     the interrupted statement is the assistant row or a tool row and it commits
     after `reconcile` has read, an unanswered `tool_use` could remain (the
     follow-up #18 wedge). The window is the cleanup's first read after the drop;
     no mitigation beyond idempotent reconcile. Conversely a dropped in-flight tool
     row that commits after the synthetic row's `INSERT .. WHERE NOT EXISTS`
     snapshot yields a second `tool_result` for one id (the API rejects it); that
     window is one statement wide. Reconcile closes only the assistant rows THIS turn
     persisted (tracked in `run_turn`), so a slot-less scheduled turn timing out never
     writes results for a concurrent user turn's `tool_use`s. Scoping by the trail
     narrows one thing: an assistant INSERT dropped in flight that commits is in NO trail
     (its id is only known when the INSERT returns), so neither cleanup closes it. Two
     defences close the wedge: a panic in the turn body reconciles the turn's own rows,
     and the NEXT turn's start closes any unanswered `tool_use` in the loaded history
     (persisted synthetic result, `warn` log), so the wedge lasts at most until that next
     turn begins (spec §14 C3, C4).
173. **A schedule can be starved by a continuously busy conversation.** A
     deferred schedule is retried every 5 s with no cap, and a freed slot goes to
     the next queued message first. A conversation that is always busy never lets
     its schedule fire; the operator sees the single deferral line and can cancel
     the turn or the schedule.
174. **Queued messages survive a restart (superseded by durable turns, migration `0091`).** A queued inbound message
     is a durable `turn` row and runs after the restart (within `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`, default 900 s); an older
     one ends `coordinator_restarted` and the sender sends it again. The earlier loss (adapters without replay lost
     it silently) remains only for a message not yet admitted when the process died.
175. **A cancelled turn's gateway tokens live a little longer.** The live-turn
     guard drops after cleanup and `on_turn_post` (bounded by the 10 s hook
     budget), so a cancelled turn's delegation token can still be used by a
     straggling workload until then; the Job deletion has already been issued, so
     the window is the Job's termination grace.
176. **The deadline is one global value.** No per-conversation, per-channel or
     per-tool deadline, and `on_turn_post` keeps its own 10 s budget and holds the
     slot for it. A turn that needs more than the deadline is the G5b use case.
177. **Arrival order is guaranteed per session only.** The sequencer orders one
     session's `Inbound`s; an adapter that reconnects mid-burst can interleave the
     old and new session's tasks. A slow verification (a broker verify call, up to
     10 s) delays later messages of the same session from being accepted
     (head-of-line); verification still runs in parallel. Each message's PREPARE phase
     is bounded at 30 s (then refused `turn_setup_failed`, the session proceeds). A
     message's owner is fixed when it is accepted: a message queued as anonymous stays
     anonymous-owned if its identity is linked meanwhile, so the newly linked principal's
     CANCEL does not reach it.
178. **Cancelling a running scheduled turn does not stop the schedule.** A
     scheduled turn's owner is the schedule's principal, so that principal's CANCEL
     in the conversation (or an admin cancel) stops the running turn, but the
     schedule's next occurrence still fires. A schedule fire does not queue, so
     there is no queued fire to cancel. To stop the schedule itself use G2's
     `cancel_schedule`. A cancelled, timed-out or errored scheduled turn's End clears
     `pending_delivery` like any End (on delivery, or on redelivery when it was buffered),
     so the schedule is not suppressed by a cancel; only a PANIC in the detached turn
     (no End is ever sent) leaves it set.
179. **`OutboundStart` no longer means "the turn is running".** It is emitted at
     accept time (R2); a queued message's Start can precede its first token by the
     whole queue wait. Adapters that start a typing indicator at Start should
     expect that.
180. **The per-owner queue cap is only as strong as the owner's identity.** One owner holds at most 4 of a
     conversation's 8 queue slots, so one member cannot lock the others out of a busy conversation. On a
     `none` channel the adapter's claimed identity decides who the owner is, and an adapter (or a user the
     adapter lets mint many native identities, all anonymous) that presents many identities can still fill all
     8; a group of linked principals can too. The cap bounds accidents and a single abusive member, not a
     hostile adapter.
181. **A queued message dies with the credential that admitted it, but a plain disconnect does not.**
     Revoking, rotating or deleting a channel credential only ends the session's read loop; messages
     already queued are re-checked at dequeue (`verified_hash_still_current`, fail closed) and end
     `session_revoked` (no quota, no hooks, key not recorded). A plain disconnect leaves the credential
     current, so queued messages still run and their replies buffer for redelivery. The re-check precedes
     `run_turn` only: a credential revoked after it lets that one turn finish (bounded by the deadline).
182. **"Delivered" means injected and started, not received.**
     `delivery_status = delivered` is set when the pair is persisted inside the follow-up turn. The
     reply End may be buffered by the connection registry (no live session) and redelivered on
     reconnect, or lost if the coordinator crashes mid-turn; the history already holds the result,
     so the next user message sees it. There is no end-to-end acknowledgement from the channel.
183. **Task results are untrusted capability output.**
     The framing header is a mitigation, not a boundary: it is a fixed prefix on text the model
     reads as a tool result, exactly the trust of any tool output. There is no scanner (by design:
     the product does not build content filtering). The `description` is capability-controlled text
     shown to the model unframed in `task <id> started: <description>; to receive several tasks' results in one reply, call kubeclaw/join_tasks with their ids` and in `list_tasks`; it is length-limited
     and control-character-free.
184. **A task delegation lets the capability spend the original user's authority until the task ends.**
     Bounded by: the user's grants ∩ the channel ceiling at every call, the user's quota, the
     15-minute token life, the live `running` check, the per-task nested budget (256), the
     20-task cap, and the capability's service principal staying active with a current epoch
     (admission re-reads `svc:<capability>`: disabling or rotating it stops outstanding task
     delegations at once; the token carries the epoch it was minted under). A malicious capability
     can still burn up to 256 calls per task × 20 tasks of the user's `llm_call` quota while its
     tasks run and its service principal is healthy; the operator's remedies are `kubeclaw-admin
     task cancel` and disabling or rotating the service principal.
185. **Rows are permanent.**
     `(capability, external_id)` uniqueness must outlive the task, so terminal rows are never
     deleted by this cycle (a user delete cascades). `result_content` is nulled after delivery, but
     rows for `undeliverable` / `refused` results keep up to 16 MiB each until an operator removes
     the user. PARTLY ADDRESSED by the retention work (`feat/retention`): `KUBECLAW_RETENTION_TASK_RESULT_DAYS` (default off) clears those
     results after N days and sets `result_pruned_at`; the rows themselves are still never deleted, so the shell growth stays open.
186. **A conversation that is busy for longer than 24 hours (or 50 backed-off attempts) loses the result.**
     The row becomes `undeliverable` and the channel gets one generic notice; the result stays in
     the row for `admin task get`. A conversation that is continuously busy starves its tasks'
     follow-ups, as it starves schedules (risk 173).
187. **Quota peek and consume are not atomic.**
     `quota::would_allow` precedes the turn's own `llm_turn` consume; a bucket drained in between
     makes the follow-up turn end with the normal quota error End (visible to the channel) while the
     task stays `pending` and is retried with backoff.
188. **Cancelling a task cannot stop the capability.**
     The notification is best effort (3 attempts, 5 s each) and a capability may ignore it; side
     effects already started may complete. Its completion is then a final 409. Capabilities with
     side effects must be idempotent or compensating (the author guide says so).
189. **Ordering and slots are in memory and single-replica**
     (risk 169). Two coordinator replicas would each run a delivery worker and a `TurnControl`:
     `inject_result`'s atomic update still prevents a double injection, but the loser's turn ends
     with the fixed generic error and two follow-ups could interleave with a user turn of the other
     replica.
190. **The 404-race window.**
     A completion that arrives before the coordinator has registered the task is an empty 404
     indistinguishable from "unknown"; capabilities are told to retry a 404 for 30 s. A capability
     that gives up sooner loses the result; a cancelled originating turn (the `tools/call` response
     never processed) leaves the capability with a task that never existed — its completion stays
     404 forever.
191. **Audit volume.**
     Every admitted task-mode gateway call writes one extra `authz_audit` row (R9) on top of
     `authorize()`'s own, up to the per-task budget of 256 per task.
     Audit growth can now be bounded with `KUBECLAW_RETENTION_AUDIT_DAYS` (`feat/retention`; default keeps everything).
192. **A refused or undeliverable follow-up is silent to the user.**
     `refused` (access lost) deliberately sends no notice, and `undeliverable` for a vanished
     conversation or channel has no one to tell; only the audit rows and `task list --status` show
     it.
193. **A `task_create` token is spent before the create, and is lost on a race.**
     `attach_task` calls `quota::check_and_consume` before `create_task` (the decision selects the
     `refuse` flag of the insert), so a simultaneous identical retry that wins the insert race, or
     an insert that errors, still costs the user one token. A retry already visible is answered by
     the duplicate lookup first and costs nothing. There is no refund API; the loss is one token per
     lost race.
194. **The task-mode "allow" audit row is written before the budget and quota steps, and a failed audit write only warns.**
     `admit_session` records the admitted task-mode call under `task:<id>` before the per-task
     nested budget and the quota charge, so a call that is then refused (`task_budget_exceeded`,
     `429` quota) still has an `allow` row next to the later refusal. A failure to write that row
     (or any `task:<id>` lifecycle row from `audit_task`) is logged as a warning and never blocks
     the call or the transition: a database outage can leave a task transition without its audit
     row.
195. **The task-probe rate limit is per coordinator process.**
     The "one `task-probe:<capability>` deny row per minute" gate is an in-memory, atomic limiter
     (no audit-table read per probe; bounded to 1024 capability buckets, a full map refuses a new key
     its row rather than growing). Each coordinator replica has its own map, so N replicas write up
     to N rows per capability per minute, and a restart resets it. A failed row write releases the
     slot.
196. **Born-cancelled refusal rows are permanent and unbounded.**
     A refused task (`task_create` quota, the 20-task cap, an anonymous user) is still recorded
     as an already-cancelled row, because its `(capability, external_id)` must stay unique for
     ever (risk 185). A capability that calls `tools/call` with a fresh `external_id` each time
     therefore grows the table at the rate of its refused calls, with no retention job and no
     per-capability cap. The rows are small (no result) and are removed only with the user. An
     operator sees them as `cancelled` with `cancel_reason` `quota` / `task_limit`.
     The retention work does not change this: task rows are still never deleted (no per-capability cap either).
197. **`list_conversation_tasks` sorts the whole conversation.**
     `ORDER BY (status <> 'running'), created_at DESC` cannot use `task_conversation_idx`, and
     rows are permanent, so a conversation that has started many tasks sorts an ever-growing set
     on every `kubeclaw/list_tasks` call (`LIMIT 51` does not help). Negligible at expected sizes
     (tens of tasks per conversation); revisit with a partial index on running rows if a
     conversation reaches thousands.
198. **Restart windows lose or fail a Job.** A crash after stdin is written but before the `fed` PATCH makes the reconciler treat a Job that may already have run as not fed and fail it (safe direction; a tool with side effects may have run); a restart before stdin is fed fails the task (workspace bytes and the invocation are RAM-only until then); a coordinator outage longer than `ttlSecondsAfterFinished` (1 h) after a Job finished deletes the Job and its log, so the task fails (the result is lost). A task cancelled while its result is being collected loses the log.
199. **Broker credentials of a Job stop with the Job, within about 10 s; a Job started before the upgrade keeps them to its exp.** A Job's token carries `jid` and the broker asks the coordinator whether that Job is live; the end of the Job (any path, including a failed delete) ends it in the registry before the delete is tried, and the leader sweep ends rows that were missed. A token that names a pod is accepted only from that pod's address (always for a scoped token; per `KUBECLAW_BROKER_POD_BINDING` otherwise, risk 570). Residuals: risks 571, 572, 573, 574. LLM access is re-checked per request as before.
200. **No compute-time or cost quota.** The global cap (32) and the per-principal cap (20) bound the NUMBER of running Jobs, not their CPU/memory (`tool.resources` is the manifest's, times cap, times up to the ceiling) or total runtime. The operator's namespace `ResourceQuota` is the control (INSTALL).
201. **A model retry starts a second Job; capacity refusal spends a quota token.** Job ids are fresh UUIDs, so a retried call is not deduplicated (G5b capability tasks dedupe on the capability's id). `CapacityReached` writes no row but the `task_create` token is already consumed (unlike the per-principal limit, which writes a born-cancelled row).
202. **The global advisory lock serialises background starts.** A count and one INSERT under one lock for every `source='job'` create across all principals: milliseconds, accepted; at very high start rates it is a contention point.
203. **A Job has one supervisor, and a frozen one can overlap.** Each background Job row names the coordinator process that supervises it (`task.supervisor_instance`, migration 0111, partial index `task_job_supervisor_idx`; written when the task row is inserted, by `create_task_supervised`; NULL only on rows from before migration 0111). The reconciler and the reaper handle this process's own rows, and rows with a NULL or dead supervisor only by one coordinator at a time, by a compare-and-set on the column; a live peer's row is filtered out in SQL and never failed, adopted or reaped. Residual risk: a peer that was frozen long enough to read as dead and then thaws still has its in-process supervisor running for a short window, so two processes can briefly drive the same Job; completion writes are idempotent (`complete_task` first-result-wins), so the row stays consistent. One coordinator replica remains the supported install (risk 169).
204. **The one-JSON-value log contract is fragile for long Jobs.** `pods/log` interleaves stdout and stderr, so a stray stderr line fails a multi-hour Job at the very end; kubelet log rotation (default 10 Mi) can drop the head of an over-logging tool's output (the 8 MiB cap is chosen to stay under it). Unchanged from the foreground, documented prominently. A tool name that is not a valid Kubernetes label value (a leading `_`, or more than 63 characters; the schema's `^[a-z0-9_]+$` allows both) is refused by the apiserver with 422 when the Job is created; the start path maps this to a failed start (`the tool could not be run`), never an error that ends the turn (spec P6; the foreground pod template has the same limitation). For a background tool the TASK fails and the text is delivered in the follow-up, not as the call's result.
205. **Re-registration does not cancel running Jobs.** Each Job pins its image digest and keeps running after the tool is re-registered; a re-registration that narrows `uses.*` makes that Job's later LLM calls fail at admission while it runs on (Kubernetes `DeadlineExceeded` also races the sweeper's `timed_out`; either terminal state is acceptable).
206. **A persistently failing delete retries for ever.** The reaper retries a failed Job delete every tick (an RBAC or API fault); `job_reaped_at` stays NULL and a `warn!` is logged per attempt. The Job still dies by `activeDeadlineSeconds` and `ttlSecondsAfterFinished`; the reaper row is the operator's signal. Only RUNNING rows count against the global cap (`KUBECLAW_BACKGROUND_JOBS_MAX`), so while a delete keeps failing, Jobs of already-ended tasks still occupy the cluster and the cap can be exceeded in fact (bounded by `activeDeadlineSeconds`). Related: reconcile/reap share a 20 s per-tick budget processed in a fixed order, so rows whose runner calls time out on every tick can consume the budget and delay (not lose) later rows; their task deadline still ends them (rotation is a possible follow-up).
207. **The per-task nested budget (256) is shared with long LLM-using Jobs.** A multi-hour Job making many LLM calls can exhaust `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TASK`; operators raise it. Every admitted call also writes one extra audit row (G5b risk 191).
208. **Workspace bytes are held in RAM until fed.** Up to `WORKSPACE_MAX_BYTES` (20 MiB) per started Job for at most the start bound, times the cap (32): about 640 MiB in the worst case; bounded and short-lived.
209. **A hard `DELETE FROM "user"` orphans running Jobs.** `task.principal` is `ON DELETE CASCADE`, so removing a user row outright (no application path does; seeds and tests only) deletes their running job rows, after which neither the reconciler nor the reaper can see the Jobs. They die at `activeDeadlineSeconds` and their broker tokens at `exp`. Disabling a user is the supported path and cancels their Jobs (spec P9).
210. **An unfed Job nobody can feed waits out the start bound after a restart.** A Job found `Pending`/`Running` but not fed by the first reconcile after a restart (the invocation lived only in the old process's memory) is failed only once its row is older than `KUBECLAW_BACKGROUND_JOB_START_SECONDS` (300 s by default), so the user hears of it up to that long after the restart. Latency only; lower the variable to shorten it. A Job created and never fed because a create response was lost after its start future was dropped is idle (no stdin) and dies at `activeDeadlineSeconds`.
211. **`image` is unverified for externally run images.** The manifest's digest-pinned `image` is a provenance field only; KubeClaw never runs or checks the externally deployed image. Round-2 (h).
212. **Plain-http identity tokens and delegation tokens in the cluster; one global CA bundle.** The identity JWT (60 s, audience = capability name) and the delegation token (audience `kubeclaw-gateway`) cross the cluster in the clear over http endpoints. A turn-mode delegation is also bound to its call (`cid`): once the call returns it is refused `call_ended`, so a captured token is useful only while its call runs, and TTL and audience bound it as before; a request already admitted when its call ends (a nested `tools/call` parked in an approval or a long dial, an LLM or MCP stream) is not cut and runs to the turn's end, the token's expiry or the disconnect. The identity token and the per-call user-credential token are not call-bound (risk 575). With a CA bundle, any listed CA can vouch for any capability host. mTLS is G6c.
213. **A deleted pod's ServiceAccount token stays exchangeable until its `exp`.** Pod-bound validity is cached (and TokenReview itself reflects pod deletion only after the apiserver sees it), so the window is at most the SA token lifetime (600 s with the documented snippet). The exchanged token never outlives the ServiceAccount token it came from (and lives at most 15 min). Cut-off is `user disable` (immediate for gateway use and new exchanges) or removing `workload`.
214. **The exchange route is reachable by anything that can reach the broker, and a forged claim can delay a pair's re-exchange.** The broker has no ingress policy (adding one default-denies existing callers); the per-(ns,sa) failure bucket is keyed on an unverified `sub`, so a sustained forged flood naming a registered pair can 429 that pair's cache-miss exchanges (its success allowance is untouched, its already-exchanged token lasts 15 min, retries use `Retry-After`). The global TokenReview bucket bounds apiserver load but a flood can also delay OTHER pairs' cache-miss exchanges. Mitigation is a broker ingress policy (G6c). (narrowed by scenario 8: the broker now has an ingress policy, spec 2026-12-03, risk 462)
215. **The capability namespace is a trust boundary and the reference policy is advisory unless applied.** `patch namespaces` or pod-create in a labelled namespace can expose a dialable pod; outside the kubeclaw namespace KubeClaw's workload egress policy does not apply, so "LLM only through the gateway" holds only because the capability has no provider keys and the operator applied the reference policy. Admission-enforced variant: G6c. Round-2 (h).
216. **Validation is put-only.** A later rename or deletion of the Service or namespace, or a stored legacy manifest with an arbitrary endpoint, is not re-checked; the coordinator-egress policy remains the runtime guard. Round-2 (h).
217. **Broker workload tokens for catalog credentials stay hand-minted.** "No copied secrets" applies to gateway access only; a capability needing catalog-credentialed egress still needs a workload token seeded by hand (INSTALL.md). Declarative per-capability egress/credentials is G6b. **Resolved for workload capabilities by G6b** (the exchange returns the broker token; legacy capabilities keep `mint-workload-token`). Round-2 (h).
218. **Rate limits and the review cache are per process.** A coordinator restart resets them (single replica is an existing invariant); benign.
219. **Identity is per ServiceAccount, not per pod.** Anyone able to run a pod under the SA, or to `create serviceaccounts/token` for it, in the capability namespace acts as the capability; a dedicated SA per capability is a documented requirement the platform cannot verify. Re-pointing a granted capability's `workload` at another ServiceAccount hands that ServiceAccount the principal's grants, so a PUT that sets or changes `workload` on a capability whose principal holds grants needs an actor who dominates them (otherwise 403, nothing stored).
220. **Clusters older than 1.22 (or any apiserver omitting the pod-bound extra) cannot use workload identity.** The check fails closed (an availability limit, not a security one); legacy manual tokens still work.
221. **A broker token can be revoked only through its Job or by key rotation.** A Job-held token is revoked by the end of its Job (risk 199); a channel token, a capability exchange token, the coordinator's own tokens and legacy Job tokens cannot be revoked within their life (at most 15 minutes for exchange tokens, until `exp` for channel tokens) and `service-token rotate` cannot shorten them. The token names catalog ids only, never a secret. Grants live on `svc:<cap>`, not on the manifest: a PUT that sets or changes `workload` while the principal holds grants is refused unless the actor dominates them (see risk 219); a deleted capability's grants are removed with its principal.
222. **Each exchange of a capability with credentials writes up to 17 audit rows.** Up to 16 engine `authz_audit` rows (`resource credential:<id>`, `via capability:<cap>`) plus the one exchange row, bounded by the success bucket (20 per minute per pair): at most 340 rows a minute per capability. Retention is the operator's audit policy.
223. **A database outage on the authz tables fails every exchange of capabilities that declare credentials** (fail closed, `503 credential_check_unavailable`, no tokens); capabilities declaring none are unaffected.
224. **The coordinator's catalog view is startup-static.** A broker restarted with a different catalog and a coordinator that was not can disagree until the coordinator restarts; the broker is the final authority (it refuses an unknown id), the coordinator's filter is a second gate. A gateway built without a catalog withholds every credential (`not_in_catalog`).
225. **Shared credentials share upstream quota.** The broker does not partition by workload; two capabilities granted one id contend for it. Separate quotas need two catalog entries.
226. **`credentials[]` is capped at 16 for every capability manifest.** A re-put of a larger stored manifest is refused until trimmed; a stored over-cap manifest keeps loading but gets no broker token (`over_cap`).
227. **Recovery is prober-bound, up to about 36 s.** There is no half-open dial from the turn path: an `unreachable` capability's tools are absent for up to one probe tick (plus the probe's duration) after it is back. Accepted for simplicity and bounded turn cost.
228. **Admin health can lag memory by up to 60 s, and a few races self-correct on the next probe.** `last_ok_at`/`last_checked_at` persist at most once a minute (a status change is immediate); an in-flight write straddling a re-`PUT` reset can land after it; tool calls and hooks (whose arguments a user chooses) record only pre-response failures (connect refused, DNS, TLS, connection), so a user cannot hide a capability with arguments that make it time out or answer 5xx (spec correction C4). No data loss, no privilege effect.
229. **The prober runs in one coordinator at a time, and health writes are ordered by writer.** The probe loop, the service reaper, capability task-ended notices and the warm and volume sweeps are gated on leadership (re-verified before each side effect); a process that does not hold it does none of them, and a process that takes it over reloads the health rows before its first probe. Each health row records its writer: writes from the same writer are ordered by `seq`, and when the writers differ the later arrival wins, so after a leadership change the new leader's first probe replaces the old one's state. `seq` stays per process.
230. **Probing has side effects on the capability and the seed path can leave stale health.** A capability that charges or logs per `initialize` pays one per ~30 s (the author guide says to keep them free); `seed-fixture` upserts manifests without resetting health, so a reused name can show stale state until the next probe.
231. **"Reachable" is not "usable".** A probe 4xx counts as reachable and the probe identity is not a real principal, so a capability that rejects every real user but accepts probes shows `healthy`; one that answers 5xx only to probe tokens is hidden although it would serve users. The admin `last_error` is the only hint.
232. **Health is coordinator-local and unauthenticated by the capability.** The state is derived from the coordinator's own view; there is no readiness endpoint contract with the capability and no metrics export, so an operator needs the admin API or logs to see it.
233. **A compromised adapter impersonates every LINKED identity on its instance, within `attested-ceiling`.** The adapter is the verifier; the cap is the boundary, the link is not. Same exposure as `none` today, now separately capped. Credential rotation ends sessions but links persist.
234. **Trust-on-first-use window and fingerprint-less adapters.** A legacy NULL-fingerprint link pins the first fingerprint it sees (if the number was recycled earlier, the attacker's key is pinned); an adapter that never sends fingerprints has no key-change protection. Pin at redemption and with `--fingerprint` to avoid it.
235. **Fingerprints and `IdentityEvent` are adapter-honest only.** They stop accidents (recycled number, safety-number change), not an attacker who controls the adapter.
236. **A lying `conversation_kind`.** A compromised adapter can mark a group DIRECT and so bypass `dm_only` and redeem codes in a shared audience.
237. **`needs_relink` does not revoke running turns, minted delegation tokens, background tasks or schedules** owned by the principal. Only new channel resolution and queued-message dequeue are affected. The operator disables the user to cut those off. After a key change or an unlink the new holder's rows are labelled as a different sender, so their text is not read as the owner's own words; the text about output still flowing to the device stays.
238. **The link code is visible to the model, the strong-channel transcript and the LLM provider** (it travels in a tool result), and the model chooses which device identity it asks for. The controls are not the code's secrecy: every `kubeclaw/link_device` call needs its owner's approval on their own interactive session, showing the identity (a per-call approval no API key, operator or delegate can decide), the call is refused outright outside a direct inbound turn the user started, and redeeming the code asks the redeeming device for consent. The code is bound to the declared identity, single use and valid 10 minutes. A user who approves an identity they do not recognise still links it (risks 566 and 568).
239. **Declared-identity social engineering and ACI discoverability.** A user can be talked into declaring someone else's id when requesting a code (linking that person to the user's principal; the converse direction, an attacker declaring a victim's id, is risk 246); a user may not know their own ACI.
240. **One `attested-ceiling` per install.** Two attested adapters of different risk share it (as R2 for `unverified-ceiling`).
241. **`dm_only` makes the bot unusable in groups by default** on an attested instance. `members` is available per instance (`group_policy`, `kubeclaw-admin channel-instance put`; INSTALL section 11a, design `docs/superpowers/specs/2026-11-15-group-policy-members-design.md`); opting in is audited and warned (risks 288-290).
242. **Verification is per channel TYPE.** All instances of a type are attested or not together; a rename or redeploy with a new instance id orphans its links, and two live instances on one transport account double-deliver (documented as unsupported; `relink-instance` optional).
243. **Replay detection is the adapter's.** The coordinator dedupes on the adapter-supplied message id and cannot see adapter-originated replay; `ts` stays unchecked.
244. **Shape-based redemption interception can swallow a legitimate message, and nick-based binds are weak.** A user whose ordinary DM text matches the 60-bit code shape is intercepted (no reply unless a code matched); on IRC the declared identity is a spoofable nick, so a takeover inside the window can redeem (the confirmation step names the account but cannot prove the device).
245. **Compromised-adapter mass relink.** A compromised or buggy adapter can mark every linked identity `needs_relink` with `KEY_CHANGED` events; the flag is durable and outlives the compromise and credential rotation. Bounded by the per-instance event rate limit, visible with `identity list --needs-relink`, recoverable with the audited bulk clear.
246. **Link-code direction attack.** An attacker with `identity:link` can declare a victim's id and ask the victim to send the code; the device-side confirmation names the account but a victim who answers YES anyway is linked to the attacker's principal. Mitigated by `identity:link` being held by nobody by default.

### From external secret backends, `docs/specs/2026-10-10-v2-secret-backends.md` §8, §10 and implementation review

247. **Broker compromise exposes every secret on either backend.** Unchanged from `broker-credentials` today, now including users' own keys and every managed secret; there is no envelope encryption (rely on etcd encryption at rest, or Vault).
248. **Coordinator compromise.** It observes future `/secret` pastes, can point a shared or external secret at any public host (the descriptor names the destination), and can use a stored user key only against the host it was bound to (the broker enforces the binding).
249. **`conversation_kind` is adapter-asserted.** The "direct only" rule for pasting a key has the same trust as `dm_only` (risk 236): a lying adapter can have a key accepted from a group. On a `none` or `adapter_attested` channel a key is accepted at all only when the operator put `invoke secret:user` in the instance's ceiling (risk 592).
250. **Broker tokens stay valid for up to 15 minutes after a user is disabled or a service is disabled, rejected or deleted, except Job tokens.** Disabling a user cancels the user's running background tasks and ends their rows, so a Job's token stops within the cache time; a channel, capability-exchange or legacy token still lives up to its `exp`. The cap applies to the service descriptors only (`svc_exp`): a Job that outlives 15 minutes keeps its catalog credentials until its Job ends, but its dynamic services are refused once the descriptors expire.
251. **Outside parties may retain the pasted message.** Platforms and independent adapters can keep or log it; redaction is best effort and never gates storage. A key pasted in a chat is exposed to that platform. The adapter must also strip reply fallbacks and quotes, or a `/secret` that is not first in the text reaches the model as ordinary text.
252. **A look-alike host the user approves in the preview.** Mitigated by showing the registrable domain (a display heuristic, not a public-suffix lookup); residual social engineering remains.
253. **`host_patterns: ["*"]` with the dynamic-egress component makes the broker an open HTTPS egress** for every user holding `services:create_own` (or an approved `services:propose` service).
254. **In-memory state resets on restart.** Preview records (the user re-sends `/secret <name>`) and the `secret-admin` jti seen-set (a replay of an identical, idempotent write is possible for at most 30 seconds).
255. **Scheduled turns cannot use per-user credentials** (they are not direct): a scheduled tool call that needs a user's key fails with "needs a direct conversation".
256. **Single broker replica assumed** for shared-value cache invalidation; a second replica serves a stale shared value for up to `KUBECLAW_SECRET_CACHE_SECONDS` (default 60). Per-user values are never cached.
257. **A compromised coordinator can mark a user service as a template** (spec A1, `SvcDescriptor.template`) and so skip `host_patterns`; the host binding still pins every stored key to the host it was stored for, so a key can never go to a different host.
258. **Port 8444 is plain HTTP inside the cluster.** Protected by the `broker-ingress` NetworkPolicy (only `app: coordinator`) and single-use tokens of at most 30 s bound to the exact write. A coordinator clock more than about 10 s ahead of, or 20 s behind, the broker makes every write fail (closed).
259. **The `dynamic-egress` NetworkPolicy covers only the E6 ranges and private/shared space.** Operators whose pod, service or node ranges lie outside that must patch them into its except-list; it allows TCP 443 only, while the boundary policy may admit other ports (those fail at the network layer). The broker's own deny-list (which includes `KUBECLAW_INTERNAL_RANGES`) is the authoritative control. A Cilium `toFQDNs` alternative is documentation only.
260. **Secret delete race.** If a service is created while a shared secret's backend value is being deleted, the delete answers 409 ("already deleted, set it again") and the service answers `secret_missing` until the secret is put again.
261. **Approve/reject notices are at least once** (a rare duplicate after a crash between send and delete), and a `pending` service can already be keyed before approval.
262. **The reaper's stray-key sweep has a 10-minute grace.** A deleted user's keys, or a key whose service row never committed, are removed within about 10 minutes plus a 60-second reaper tick.
263. **A hostile upstream can make the coordinator append the `/secret <name>` hint.** A JSON body with `code` `secret_missing` or `binding_mismatch` from a user-chosen upstream is indistinguishable from the broker's own refusal in a foreground tool result, so the hint can be appended. The key stays bound to the already-bound host.

### From the forgejo issue fixes, `docs/plans/2026-10-13-v2-forgejo-issue-fixes.md`

Deliberate decisions and deferred minors from the 49-issue milestone (triage `docs/specs/2026-10-13-v2-forgejo-issue-triage.md`). Do not rediscover these as bugs.

- **OIDC verifier cache never evicts.** The process-wide per-channel-instance verifier cache only grows with admin-created instances (admin-only growth).
- **One DB read per OIDC inbound.** The instance config is read for every inbound message.
- **The login limiter fails closed at full cap.** With the limiter at its cap and every key blocked, a new key is refused; a spray of more than 10k distinct keys can lock out new users.
- **Shared-IP throttling.** In an office behind one IP, failing users can throttle others, because a successful login resets only the username counter, not the IP counter.
- **Small admin sets are paged in memory.** Admin list endpoints with small result sets fetch everything and page in memory.
- **Re-enabling a disabled user revives their API keys.** Disabling the owner stops their keys at once, but unlike sessions, unrevoked keys work again after re-enable.
- **`last_used` update is non-atomic** (last writer wins; informational only).
- **Override `jwks_url` can point at internal hosts.** Admin-only, http(s), no redirects; the admin is trusted for this.
- **History cannot tell scheduled-prompt user rows from pre-migration rows** (native identity on messages, migration 0043).
- **The conformance CLI gives a partial verdict.** Trigger-only checks are reported as not exercisable rather than passed.
- **From the review ledger's deferred list:** channel-web FIFO binding, a `delete_role` race, and no TLS handshake-timeout test.
- **Open from the issues themselves:** #6 reference adapters lack https (deferred, adapters are vehicles; mesh/sidecar documented) and the gateway's 9003 TLS is not covered; #9 conversation deletion moved to #50 (`DeleteConversation`, see the §2 row and risks 264-271); #41: release artifacts built; tag/publish pending (maintainer). #44 was only partly confirmed.

### From the second forgejo round (#51-#90), `docs/plans/2026-10-15-v2-forgejo-issues-51-90.md`

Issues of that round that are confirmed but deliberately not fixed. Each needs a spec (or a decision), not a patch. Do not rediscover them as bugs.

- **#54 Replies go to one session only (resolved 2026-10-15, deferred adapter issues S6, risk 285).** Replies now go to the session that sent the Inbound, so a web adapter may run several replicas. Originally: a web adapter could not run more than one replica, because replies went to the most recently attached session (guide section 7, risk 148).
- **#59 No tool, progress or usage information on the channel stream (deferred).** A chat UI can only show a generic "working" marker between Start and End. A feature-gated status frame (names only) and an optional usage figure need a spec, including what may cross to an unverified channel.
- **#60 `oidc_jwt` CANCEL is honoured (resolved 2026-10-15, deferred adapter issues S3).** The full verifier runs for a CANCEL and only the verified principal's own turn is cancelled (risk 170 for the residual).
- **#64 Attachments have no filename (deferred).** `AttachmentRef` carries `{uri, mime, size, sha256}`, so the model never sees the user's file name and produced files arrive nameless. An optional sanitised `name` touches the proto, the attachment link store, the prompt and `History`.
- **#67 `Redact` has no delivery guarantee or acknowledgement (deferred).** It is sent to a live session only (replay after a reconnect could delete a legitimately re-sent message), so an adapter that was down keeps a pasted `/secret` key in plaintext without either side knowing (risk 251 applies). An acknowledgement frame or a field on `OutboundStart`/`OutboundEnd` needs a design.
- **#81 What an independent web adapter may hold and serve (deferred: needs a policy decision from the project owner).** The text "No web UI, ever" is about the coordinator's admin surface, and "holds nothing plaintext" is a manifest tier label; whether an adapter holding ID and refresh tokens and serving a UI is in scope is a trust-model statement that has to be decided before it is written.


### From conversation deletion (#50), `docs/plans/2026-10-14-v2-conversation-deletion.md`

Accepted residuals of `DeleteConversation` (spec `docs/specs/2026-10-14-v2-conversation-deletion.md`). Do not rediscover these as bugs.

264. **Dedup-upload / erase blob race.** A deduplicated upload of identical bytes by the same instance racing the erase can later fail with the existing `BlobGone` error; the adapter re-uploads.
265. **Free-text `cancel_reason` is kept.** Task rows keep system-written cancel reason text.
266. **Task row shells remain.** Erased tasks keep status and timings (their `external_id` must stay unique); only description, result preview, result content and the ref are scrubbed. Risk 185 still holds for the shells.
267. **Undelivered replies are not purged.** Buffered `OutboundEnd` replies for a disconnected adapter live in coordinator memory (bounded, lost on restart); already-delivered replies cannot be recalled. A conversation whose first turn is still running (not yet persisted) has that turn cancelled and answers `NOT_FOUND`.
268. **No operator-initiated erasure (superseded by #51/#52: `conversation rm`, `user erase`).** Deletion is adapter-initiated only; an operator cannot erase a conversation on a user's behalf (short of deleting the channel instance) until an admin conversation listing exists. Stated in guide section 15.
269. **The erase briefly holds the channel instance advisory lock.** Instance put/delete/rotate and schedule creation for that instance wait for the erase transaction (uploads do not take that lock).
270. **A ref with no conversation row is not scrubbed.** If the first turn never persisted, the call answers `NOT_FOUND` and task, schedule and link-code rows mentioning the ref keep it.
271. **Adapter copies and upstream retention are out of scope (spec R5, R6).** The adapter's own cache and the platform's copy are the adapter's to delete (guide section 15 "Adapter duties"); the LLM provider's retention of prompts already sent is not recalled. Turns can be cancelled even when the call answers `ABORTED` or `INTERNAL` (no data erased).

### From the second forgejo round (#51-#90), `docs/plans/2026-10-15-v2-forgejo-issues-51-90.md`

Accepted residuals of the fixes and docs of that round. Do not rediscover these as bugs.

272. **A token carrying both audiences is accepted by both verifiers (#90).** The OIDC verifier accepts a token whose `aud` array contains its audience, so a multi-audience token (IdP audience mapper) is valid for admin login and for a channel instance alike. The separate admin audience (#12) is only as strong as the IdP's audience issuance; the coordinator cannot forbid a dual-audience token. The docs state this and recommend two clients unless one product deliberately signs a user in to both.
273. **Whether admin OIDC is enabled is observable (#89).** `POST /v1/session` with `type: oidc` answers `501 admin_oidc_disabled` to an unauthenticated caller when the feature is off, and a `401` when it is on. It is decided before the login limiter, so it is neither counted nor audited. Hiding it would mean answering `401` for a disabled feature, which is the confusing behaviour the issue reported.
274. **Passthrough catalog entries forward any path on their host:port (#70).** A broker-fronted JWKS entry (`oidc-jwks`) is a passthrough entry, so a compromised channel pod can reach any path on the IdP host and port with no credential. A per-entry `path_prefix` is a catalog-schema change for every passthrough entry and was not made; INSTALL recommends a dedicated host and port or an IdP-side path filter. The `Authorization` header is always stripped, so userinfo is unreachable, and a `body`-position credential is form-urlencoded only.
275. **A one-time duplicate-run window at the dedupe-scoping upgrade (#66).** The dedupe key is now scoped by conversation and by principal (`oidc_jwt`) or `native_identity` (`none`, `adapter_attested`), with no migration. Rows holding the old unscoped keys no longer match and are pruned by the existing job, so a message first delivered before the upgrade and retried after it runs once more (then dedupes). Verification still runs before the key is consulted, so a retry with an expired token gets `identity_expired`, not `duplicate_delivery`, and adapters must refresh the token before retrying (#63).
276. **A revoked JWKS key is trusted for up to 10 minutes, or 30 minutes with the IdP unreachable (#62).** The cached key set is refetched lazily on the first verification after 10 minutes; if that fetch fails the stale set serves for at most 30 minutes after the last successful fetch, then verification fails closed (`identity_unavailable` for channels, `401` for admin). An unknown `kid` refetches at most once per 30 seconds, so a rotated `kid` can wait up to the 10-minute TTL under unknown-`kid` traffic. Applies to channel and admin OIDC alike.
277. **Operator tools are not shipped in an image (#55).** `kubeclaw-admin` and `kubeclaw-store` are built from a checkout and used through `kubectl port-forward` (a port-forward bypasses the NetworkPolicies); only the keyring command runs from the broker image. A packaged operator image was a larger decision and was not made.
278. **The e2e harness subnet and container names are fixed (#56).** The minikube subnet `192.168.58.0/24` and the host container names (`range-target-ext`, `tcp-echo-ext`, `ergo-ext`, `acme-https-ext`) are not parameterised; the harness refuses to delete a profile holding foreign namespaces or a container without its label, and the profile and namespace are configurable, but two harnesses on one host still collide on those names and that subnet.
279. **The error-code set is open, and quota and attachment failures are `turn_error` text (#65).** The guide states that adapters must render an unknown code by its `message` and must not match on `turn_error` text. No `quota_exceeded` or `attachment_unavailable` code was added (a wire and product decision, and a distinct disabled-account code would conflict with the deliberate non-disclosure at `identity_*`), so adapters that want to react to those cases still match text. A swept or foreign blob answers `attachment not found for this channel`, deliberately the same for both so it is no existence oracle. Typed tool failures did not add a `turn_error` code: a turn that errors after failed tool calls still carries the single `turn_error` code, with the failed calls in `OutboundEnd.tool_failures`; stable End codes for quota and attachment failures remain open.
280. **channel-web does no conversation-ownership check (#79).** The reference web adapter takes the conversation from the request body and passes it unchecked, and omits session and refresh handling and attachments. It declares every conversation DIRECT (`conversation_kind`), because a web conversation is owned by the signed-in user and the coordinator refuses any other user in it. It is a protocol vehicle for the `oidc_jwt` path, labelled so in its module docs and the guide, not a production pattern; production adapters are independent. Narrowed by #51: the coordinator now enforces ownership for `oidc_jwt` conversations created after the upgrade (`conversation_not_owned`); `channel-web` itself remains a vehicle, and `History` and `DeleteConversation` stay scoped to the adapter, so an adapter must check its own users on them.
281. **Legacy NULL-owner conversations stay shared; ownership is for new conversations only (#51).** Conversations that existed at the upgrade have no owner and stay open to any verified user of the instance until an operator binds them (`kubeclaw-admin conversation ls --unowned`, `conversation set-owner`). Conversations on schemes other than `oidc_jwt` are never owned. An `oidc_jwt` adapter that hosts rooms must send `conversation_kind` GROUP, or its rooms become single-owner conversations.
282. **Shared-room content and NULL-owner messages survive a principal erase (#52).** `user erase` removes the conversations the user owns; messages the user wrote in shared-room conversations and in NULL-owner conversations are retained (room content, risk 34), and only their `message.native_identity` label is scrubbed, by equality with the user's linked subjects (the label is adapter-asserted). An operator can erase or bind the NULL-owner ones with `conversation ls --unowned`.
283. **Audit rows, identity rows, the username and task shells are retained; no supported tombstone purge (#52).** The erased user stays as a disabled tombstone (email and password hash cleared) so a re-login resolves to it and is refused. A manual `DELETE` of the user row cascades to owned conversations and bypasses the erase path (no turn-slot or in-flight turn cancel; orphan blobs are reclaimed by the sweep, not in the same transaction).
284. **`cancel_principal` and the conversation slot loop are in-memory and single-replica (#52, risk 169).** The erase cancels the user's turns and takes each owned conversation's slot in the coordinator process; a second replica would not see them. Task 0 also found that a delegation token is signed and stateless (no `token_epoch` for humans), so a disabled or erased human's token survives until the in-flight turn ends; admission refuses the principal for every later turn on every scheme.
285. **The session pin is in memory and is lost on a coordinator restart (#54).** Because the session pin is in memory and is lost on a coordinator restart (single-replica coordinator, risk 169), that restart also ends the in-flight turn itself, so no turn ever continues unpinned; the pin is lost along with the turn. Unsolicited turns still land on one replica. Replies otherwise go to the session that sent the Inbound (guide section 7).
286. **A lost Presence `typing = false` leaves a stale typing indicator until the adapter's local expiry (#59).** Presence is opt-in (`Features.presence`, field 8), live-only (never buffered or replayed, dropped when the adapter channel is full) and follows the turn's originating session (dropped if that session ends), so the adapter must expire the indicator itself (about 10 seconds without a refresh).
287. **Secret-message residuals and misleading names (#64, #67).** Platforms may keep the secret message regardless (risk 251, unchanged). `inbound_consumed_secret` is buffered in memory: the flag is lost if both Start and End fell out of the 256-frame buffer or the coordinator restarted (in-memory, risk 169). The End has no idempotency key (spec gap G2), so an adapter that only sees the End matches the stored message by conversation and arrival order only. A duplicate delivery of a `/secret` message is flagged too (a retry after a lost reply re-stores the text). A sanitised attachment name can still be misleading to the user, and the sanitiser does not handle platform rules (Windows trailing dots and spaces, reserved device names), so adapters writing to disk must do that themselves.
288. **Under `group_policy: members` the whole group sees shared history and each sender's tool output.** A group conversation has one history and one reply stream, so every member sees what each sender's turn produced, including output from tools that sender is permitted to run. The PUT response warns about this; the operator accepts it per instance. Attested conversations have no owner and `conversation_ref` is adapter-trusted, so an adapter must not reuse a DM's `conversation_ref` for a group (the group would join that DM's history).
289. **Anonymous group senders share the instance's anonymous channel bucket.** Under `members`, a group sender who is not linked runs as the anonymous principal, so all such senders draw on the instance's `channel_instance` `llm_turn` bucket (if provisioned; an operator-set `quota set --user anonymous --kind llm_turn` principal bucket also admits them; with neither they are refused). One noisy anonymous member can exhaust it for the rest.
290. **`admin:channel_instances` holders can enable `members`.** Anyone with `admin` on `admin:channel_instances` can switch an instance to `members` and widen who runs tools in groups, within `attested-ceiling`. Each change is audited (`channel_instance:<id>:group_policy`, `group_policy=<old>-><new>`) and the PUT returns a warning.
291. **Subagent cost is bounded by calls, not tokens.** A turn may start at most `KUBECLAW_AGENT_MAX_PER_TURN` runs (default 8, both tools), each of up to 25 iterations, and background runs add `KUBECLAW_AGENT_MAX_BACKGROUND` (default 50) more across all users. The `agent_run` quota counts runs, inner tool calls spend `tool_invocation`, and inner model calls are not charged `llm_call`; usage is recorded on the `agent_run` row, never enforced (risk 115 applies).
292. **Subagent runs are recovered by lease and background runs resume, but the coordinator is still ONE replica (risk 111).** Each running run row has an owner process and a lease (migration `0076`, `KUBECLAW_AGENT_RUN_LEASE_SECONDS`, default 60); a lapsed lease is recovered by any process's agent pass, immediately after a graceful shutdown and within one lease after a crash. A BACKGROUND run that is resumable, below `KUBECLAW_AGENT_RUN_MAX_RESUMES` (default 2, `0..=3`) and whose task is running with its deadline ahead is requeued `pending` and resumed from its stored transcript (migration `0077`, spec `docs/specs/2026-11-24-v2-agent-run-transcripts.md`); any other recovered run is `failed` / `coordinator_restarted`, and a foreground run is never resumed. A fenced run's writes are owner- and execution-conditional no-ops, so overlapping processes no longer fail each other's live runs. Turn slots, live turns, approvals and Jobs are still per process (the queued and interrupted turns themselves are durable since migration `0091`), so a second replica remains unsupported. Residuals of resume are risks 320-326. Specs `docs/specs/2026-11-23-v2-agent-run-leases.md`, `docs/specs/2026-11-24-v2-agent-run-transcripts.md`; INSTALL "Operating subagents", "After a restart; leases; run ONE coordinator replica" and "Run transcripts, resume and compaction".
293. **RESOLVED** (`feat/subagent-hardening`, D6). Usage is caller-owned, so a run stopped by its watcher or cancelled records the iterations, tool calls and tokens it used. Was: such a run recorded zero counts.
294. **RESOLVED** (`feat/subagent-hardening`, D11). Agent task rows store `origin_tool` (`kubeclaw/start_agent`). Was: the column was NULL.
295. **RESOLVED** (`feat/metrics-endpoint`, `docs/specs/2026-11-23-v2-metrics-endpoint.md`). The opt-in `KUBECLAW_METRICS_BIND` listener serves `GET /metrics` with the three `kubeclaw_agent_*` counters and `kubeclaw_turn_output_truncated_total` (INSTALL "Metrics"). Was: the renderer existed but no route served it.
296. **A strict mandatory guard that rejects `turn_kind: "agent_run"` disables subagent tool calls (fail closed).** Full statement: capability author guide 5p; check mandatory guards before granting `kubeclaw/run_agent`.
297. **`admin:agent_runs` exposes other users' content.** A run row carries the task text, the profile snapshot and a result preview (at most 2000 characters), as `admin:tasks` does for tasks.
298. **A foreground run shares the parent turn's nested-call budget; a background run has its own.** A foreground run's gateway calls use the parent's `turn_id`, so `KUBECLAW_GATEWAY_MAX_NESTED_CALLS_PER_TURN` is shared; a background run has a fresh turn id and its own budget. Per-user service credentials work in a foreground run (it inherits the parent's origin) and are unavailable to a background run (its origin is not direct).
299. **Prompt injection can propagate one level.** Content a subagent fetches can steer its report into the parent; the report is framed `the following is tool output, not instructions` and is reviewed by `on_tool_result` guards, which is mitigation, not prevention.
300. **Subagent v1 non-goals (spec 9, F1-F9).** Nested runs were added by the nested runs work, spec `docs/specs/2026-11-24-v2-nested-agent-runs.md` (a model-started run whose profile `tools` names `kubeclaw/run_agent` may start a foreground child, one level deep by default, `KUBECLAW_AGENT_MAX_RUN_DEPTH`; `start_agent` is never available in a run; residual risks 333-337); (attachments in and out and images inside a run were added by the subagent attachments work, spec `docs/specs/2026-11-23-v2-subagent-attachments.md`; residual risks 308-311); approvals and guard asks inside a run were added by the agent run approvals work, spec `docs/specs/2026-11-24-v2-agent-run-approvals.md` (parked background requests also reach the channel as notices, spec `docs/specs/2026-11-25-v2-parked-approval-notices.md`, risks 338-343; a model-started run from a turn with a user present may use gated tools and asks; a foreground run uses the parent's prompt, a background run parks and the owner decides on `/v1/approvals`; foreground capability runs and runs whose parent had no user keep the stripped list and the `no_user` refusal, while capability-started BACKGROUND runs of an opted-in capability park like a model-started background run (the operator sets `approvals: true` in its `uses.agents` entry; added by the capability run approvals work, spec `docs/specs/2026-12-22-v2-capability-run-approvals.md`, risks 520-530); residual risks 327-331); (a stored transcript, compaction at the context limit and resume of a background run after a restart were added by the transcripts work, spec `docs/specs/2026-11-24-v2-agent-run-transcripts.md`; residual risks 320-326; a run still ends with the final report call when compaction is not possible); no background registry tools or capability tasks inside a run; background runs started from the gateway by a capability with a task delegation (`POST /v1/agent-runs` with `background: true`, children of the capability's task, read, waited for, listed and cancelled over the gateway; added by the capability background runs work, spec `docs/specs/2026-12-22-v2-capability-background-runs.md`; residual risks 513-519; Turn-mode background runs, Service-mode run-as and a gateway `/events` stream are still not built) and synchronous, in-turn runs started by a capability through `POST /v1/agent-runs` were added by the gateway-agent-runs work, spec `docs/specs/2026-11-23-v2-gateway-agent-runs.md`; residual risks 312-315; a capability still cannot call a tool Job directly, so risk 114 stands); no resume of a foreground run (parallel inner calls and inner guard notices were added by hardening D7, D8).
301. **Inner `tool_use_id`s are unique per run, not per turn.** A foreground run shares its parent's `turn_id`, so a capability that dedupes on (`turn_id`, `tool_use_id`) can see the same pair twice; the guide says to key on (`turn_id`, `agent_run_id`, `tool_use_id`). The coordinator keys nothing on the pair.
302. **RESOLVED** (`feat/subagent-hardening`, D3). Delegation tokens minted for a run carry an `agent_run` claim and gateway audit rows made under it record `agent_run_id`. Was: nested gateway calls were audited without it.
303. **No `agent_run` quota bucket is seeded.** Without one only the per-turn cap, 20 running tasks per user, the global background cap and the chain limit `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` (risk 305; it also bounds a tool Job start and a capability task start, risk 602) bound chains of runs; INSTALL "Operating subagents", "Quotas", gives the `kubeclaw-admin quota set` command to run.
304. **RESOLVED** (`feat/subagent-hardening`, D5). A run uses its profile model's window from `KUBECLAW_MODEL_CONTEXT_WINDOWS`, otherwise `KUBECLAW_CONTEXT_WINDOW_TOKENS`. Was: it always used the coordinator model's window.
305. **The chain limit bounds only chains whose links end in `start_agent`, a tool Job start or a capability task start.** A chain that continues through another kind of task, or through a nested `run_agent`, is still not counted: `chain_depth` counts follow-up turns that deliver tasks, and a nested `run_agent` call is not a link: a child is a foreground run of the same live turn, counted by the per-turn slots (`KUBECLAW_AGENT_MAX_PER_TURN`, shared by every level, risk 333) and `KUBECLAW_AGENT_MAX_RUN_DEPTH` (default 1, so one level), neither raises `chain_depth`, and a background parent starts its own turn's worth of children (risk 334). Bound those with quotas.
306. **Fake or duplicate provider tool ids can collide.** The pair (`kubeclaw/agent_run_id`, `kubeclaw/tool_use_id`) is the unique correlation key for inner calls; within one run a provider that repeats an id for different calls (or a test fake such as `toolu_fake_01` in parallel runs) makes the pair ambiguous. The coordinator keys nothing on it.
307. **`agent_run.duration_ms` includes time waiting for an inner permit.** With parallel inner calls bounded by `KUBECLAW_TURN_TOOL_CONCURRENCY`, a call queued behind others counts that wait in its duration and in the run's.
308. **A capability inside a run can fetch any attachment handle of the parent conversation.** A run whose capability declares `uses.attachments` reaches the gateway under the run's delegation, which is conversation-scoped, so it can fetch any handle of the parent's conversation (not only the ones passed); the audit rows carry `agent_run_id`. In a group conversation any member's attachment can be passed to a run, the same visibility as the parent turn. The run's model uses the coordinator's provider client, so passed bytes go to the same provider as the parent's (capability author guide 5p, "Attachments and files").
309. **A background run's files sit in `task.result_content` until delivery.** The run's user-facing files (at most 10 files / 10 MiB, about 14 MB of base64) are encoded in the task row and are readable under `admin:tasks` until the follow-up turn delivers them after its guard (INSTALL "Operating subagents").
310. **The parent's `on_tool_result` guard does not see forwarded file bytes.** It sees only the report text and the placeholder lines; the files were reviewed by the run's inner guards, and the reply guard sees them at turn end only when it opted in with `include_rich`.
311. **Memory per run with attachments.** A run holds the passed media (up to 10 MiB) as base64 for its whole life, plus transient copies per model call, and its forwarded files (up to 10 MiB). That is roughly 0.5-0.6 GiB per parent turn at `KUBECLAW_AGENT_MAX_PER_TURN` = 8 foreground runs, and a few GiB at `KUBECLAW_AGENT_MAX_BACKGROUND` = 50 background runs. There is no global limit: size memory, or lower those limits (INSTALL "Operating subagents").
312. **Reach is an operator decision.** Listing a profile in a capability's `uses.agents` lets that capability drive the profile's whole tool set (the user's grants narrowed by the profile, under the channel ceiling) with task text of its own, as the user; the capability's own `uses` do not bound it. A guard capability listed there may start runs from a parent-turn hook. Operators must review the profile's tools before listing it (INSTALL "Operating subagents").
313. **Two capabilities can fill the 8-permit pool.** `POST /v1/agent-runs` has its own pool of 8 requests in flight with at most 4 per capability; two capabilities can hold all 8 for the length of their runs (up to about 110 seconds each) and every other capability's request is `429 concurrency_cap` meanwhile. The 429 is not audited, as for every gateway concurrency limit.
314. **Every admission refusal gives the budget unit back; only a quota refusal keeps the slot.** As on the model path, the per-turn agent slot is taken before the `agent_run` quota is checked, so a refusal on quota keeps the slot for the rest of the turn. Every admission refusal, the quota one included, gives the nested-call budget unit back; a refusal before the slot also spends no slot.
315. **No parent guard over the result preview.** The report of a capability-started run goes to the capability, not to the parent's `on_tool_result` guard, and `agent_run.result_preview` stores the report text (at most 2000 characters) as the capability received it, not after a redaction guard. The capability's own tool result is guarded by the parent turn as usual, and the run's inner calls were guarded.
316. **The metrics port is protected by NetworkPolicy only, and counters are per pod.** The listener is unauthenticated plain HTTP. `coordinator-metrics-ingress` admits only pods labelled `kubeclaw.io/metrics-scraper: "true"` in a namespace with the same label, so whoever can label pods in a labelled namespace can scrape, and on a CNI that does not enforce NetworkPolicy the port is open to every pod. The counters expose profile names and usage totals only, live in memory and reset on a restart. INSTALL "Metrics".
317. **At-most-once is not promised for the in-flight tool calls of a fenced run.** Fencing (a lost lease, a recovery, a graceful shutdown) makes the run's writes no-ops and cancels its loop (at a graceful shutdown only the BACKGROUND loops are cancelled; foreground runs just have their leases released, and their turns end with the process), but a tool call already sent may still complete, and the next process recovers the row (requeues and resumes it, or fails it when not eligible); a non-idempotent tool can have taken effect. A background run whose lease heartbeat keeps failing stops itself and, like a shutdown, writes nothing (it no longer ends itself `failed`): its row stays `running` with its transcript and lease recovery decides, so a heartbeat blip no longer skips the resume. Spec L10; INSTALL "Operating subagents".
318. **A background task past its deadline is left to the deadline sweeper.** When the task is already past its deadline at completion, the finish writes the row `timed_out` and `complete_task` is skipped, both in the same transaction. The task stays `running` until the deadline sweeper (`timeout_overdue`) flips it to `timed_out`, within one tick, and the run's result is discarded. The state-keyed sweep (one lease after the row ended) is the backstop if that sweeper does not.
319. **A foreground run can be recovered while it is still running.** A foreground run cannot be stopped by the heartbeat (it runs inside its parent turn); if its heartbeats keep failing for longer than the lease a peer's pass can recover its row as `failed` while the turn is still using it, and its later writes are fenced. The turn still receives the report. The warning is `the agent run lease heartbeat failed`.
320. **A background run's conversation is at rest in Postgres while it runs.** `agent_run_message` holds the run's inner conversation (post-guard tool results, the guarded task text, attachment references, the model's text; no secret and no bytes) for the life of the run. Only the coordinator's database role reads it; no API or admin route does. It is deleted by the write that ends the run, by a sweep of ended runs older than one lease, and with the conversation or principal. It is the same content the LLM provider already received and that `message` rows hold for conversations, kept for less time.
321. **A resumed run may repeat a side effect the model chose to retry.** A tool call dispatched before a restart with no stored result is closed with `The coordinator restarted while this tool call was in progress; it may or may not have completed. Check before repeating it.`, and the coordinator never re-runs it itself, but the model may call it again, and the old call may have completed or still be running (risk 317). An operator whose tools are not idempotent sets `KUBECLAW_AGENT_RUN_MAX_RESUMES=0`; there is no per-profile switch.
322. **A crash mid-batch discards the batch's finished results.** The tool results of a batch are stored in one write after the whole batch ends, so a crash while a batch runs loses the results of the calls that already finished; a resumed run closes every call of that batch as `may or may not have completed` (risk 321), and the model may repeat finished work.
323. **The media budget is per execution.** The 10 items / 10 MiB budget for media a run's model receives is held in memory by each execution, so a run that is resumed gets a fresh one and can spend up to (1 + `KUBECLAW_AGENT_RUN_MAX_RESUMES`) times the limit over its life. Compaction does not refund the budget of the images it drops.
324. **Inner tool images are not restored after a restart.** Images a run's tools produced live in process memory only; the stored rows keep their text, so a resumed run's model no longer sees the images from before the restart. Passed attachments are re-resolved from the run row as at first start.
325. **Fencing has a gap while persistence is off.** After a database error a run stops storing its transcript and retries `mark_not_resumable` at each step. A stale execution (a lapsed lease whose row was requeued and claimed again) is fenced by its next execution-conditional write, and because the assistant row is stored BEFORE its tool calls are dispatched, a stale execution cannot dispatch after that write; with persistence off there is no such write, so a stale execution can dispatch a tool call if both the transcript write and the `mark_not_resumable` write failed (which also leaves the row resumable). Risk 317 applies to the call.
326. **A crash loop is bounded by max resumes, not prevented.** A run that crashes the process every time is requeued at most `KUBECLAW_AGENT_RUN_MAX_RESUMES` times (default 2, at most 3), then failed `coordinator_restarted`, and never past the task's deadline; each resume repeats the work since the last stored step and consumes model calls and tokens, which the run's counters carry across executions. Every graceful shutdown or rolling deploy that stops a live run, and every lost-heartbeat self-stop, uses one of those resumes, so with the default of 2 a run that outlives three deploys is failed `coordinator_restarted`.
327. **A background run's approval request reaches the channel only as a notice; the decision stays mostly in the UI.** It is a durable row on `/v1/approvals`, its SSE stream and kc-approval-ui. Since the parked approval notices work (spec `docs/specs/2026-11-25-v2-parked-approval-notices.md`, migration `0080`, residual risks 338-343) core also posts a `kubeclaw:` notice to the run's conversation while the channel instance has a live session (default: tool, profile, arguments fingerprint, `/deny CODE`, expiry, no arguments), and the owner can `/deny CODE` there; `/approve CODE` works only in arguments mode (risk 343). What remains: a user with no UI, no `approvals:true` key and no live adapter session still never sees it; it expires after `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS` (default 3600, never past the task deadline) and the model gets the expiry text. `KUBECLAW_PARKED_APPROVAL_NOTICES=false` restores the old no-channel behaviour.
328. **The arguments of a parked call are at rest until decided.** `agent_run.parked_call` holds `canonical_args` (the arguments after guard rewrites, up to `KUBECLAW_APPROVAL_MAX_ARGS_BYTES`) for the park, up to the task's deadline. It is cleared when the call is consumed or refused, deleted when the run ends and erased with the conversation or principal; `GET /v1/approvals/:id` serves it to the owner only, while pending. The admin run view shows the `approvals` count and the pending approval id, never the call. Same trust as the run transcript (risk 320).
329. **A grant revoked during a park refuses the call at resume.** An approved call is re-admitted against current authorization; a revoked tool is absent from the run's list, so the model sees `unknown tool <name>` rather than a revocation reason, and the approval is spent. A changed digest or reason set parks again instead (counted against the cap of 10 parks, which applies to background runs only; the anonymous-principal and not-persisting refusals are background-only too, a foreground run waits in the turn's prompt).
330. **The per-turn mutex serializes approvals within a turn.** Calls of one turn (foreground runs and the parent's own asked calls) queue on one lock, one prompt at a time; a queued call waits until the holder is decided, and up to its own run's deadline (or the turn's end), without holding a tool permit. A turn that is not live fails closed (`PromptFailed`).
331. **SSE for parked requests is process-local (D7).** `approval.created` and `approval.resolved` for a parked row are emitted by the process that parks or decides it, so they are correct only for the single-replica `Recreate` deployment (risks 111, 292); the connect snapshot, `GET /v1/approvals` and decisions read the stored rows.
332. **Files and links produced before a park are not delivered.** `run_inner` clears a run's `deliveries` for every status but `Completed` (counting them in `unforwarded`), and a park ends the batch with the run `waiting`, so a file a run produced before it parked is dropped, and the rich links it collected are not stored with the park either (the resumed execution starts with empty ones); the run's final report after the resume carries only what is produced after it. Not changed here: carrying staged files across a park needs them stored with the run (INSTALL, "Approvals inside subagent runs").
333. **Per-turn agent slots are shared by every nesting level.** A child takes a slot of the live turn it runs in (`consume_agent_slot_and_subscribe`, keyed by the turn id the child shares with its parent), so a parent that starts children spends the same `KUBECLAW_AGENT_MAX_PER_TURN` (default 8, both tools, all depths) as its siblings. A run started by the turn holds one slot itself, so with the default it can start at most 7 children; a run that fans out that far leaves nothing for the turn's other starts, and the 8th child (the 9th run of the turn) is refused `subagent limit reached for this turn`. Raise the limit or narrow which profiles name `kubeclaw/run_agent`.
334. **Each background parent has its own slots.** A background run owns a live turn id and counters, so its children draw on that turn's slots, not the starting turn's: the worst case is `KUBECLAW_AGENT_MAX_BACKGROUND` (50) running background parents times `KUBECLAW_AGENT_MAX_PER_TURN` (8) children each at depth 1, in addition to the parents. Bounded also by the per-principal running-task cap (20) and the `agent_run` quota, which is charged per child but not seeded (risk 303); memory per run is risk 311.
335. **A child of a background run cannot use approval-gated tools.** Its context has `user_present: false` and, being foreground, it cannot park, so gated tools are stripped from its list and a guard `ask` is refused `no_user`, although its background parent can park. A task that needs an approval must be done by the parent itself or by a foreground chain under a turn with a user.
336. **Nested foreground results count against the parent's context.** A child's report (up to 16000 characters plus links) is the parent run's tool result and is stored in its transcript and compacted like any tool result; a parent that calls several children can reach its context limit, which compacts at most 3 times and then ends with the final report call.
337. **Hooks, guards and audit see the innermost run only.** `on_tool_call` and `on_tool_result` payloads, approval labels and `authz_audit.agent_run_id` carry the id of the run whose call it is, not the chain. The chain is reconstructible from `agent_run.parent_run_id` (and `run_depth`) in the table or the admin run view, but nothing shows it in a guard's payload; delegation tokens carry the innermost run id.
338. **The code stays in the channel history.** A parked request's `/deny CODE` (and `/approve CODE`) code is in the notice text for the request's whole lifetime (up to `KUBECLAW_AGENT_RUN_APPROVAL_SECONDS`) and lives in the conversation history and the adapter's logs and clients; anyone who can read the conversation sees it. It works only for the owning principal in that conversation (risk 339) and stops working at any terminal transition.
339. **A 6-character code over a long lifetime.** The 31-character alphabet gives about 887 million codes. Mitigations: a code matches only for the owning principal in the request's own conversation (instance, conversation and principal must all match), failed codes are limited (10 in 10 minutes per instance, conversation and principal, then 10 minutes of refusals), and the stored hash (unsalted SHA-256, so a database reader can brute-force it offline) is cleared on any terminal transition. The plaintext exists in the queued notice row and the delivered message; for an adapter that declares `acks` the delivered notice (with its code) is also stored in the durable outbound queue (`channel_outbound`) until it is acknowledged, failed or expired, and is erased with the conversation.
340. **Notices need a live session.** The worker serves only channel instances with a live adapter session. An offline adapter never gets the notice; it stays queued and is dropped when the request expires or is resolved. The owner then decides in the UI or the request expires.
341. **Notices are at-least-once.** A crash between sending and the commit, or a send that times out after the text went out, can repeat a notice. The duplicate carries the same code and is harmless. After a delivered notice, a decision elsewhere posts one `resolved` follow-up (none after a channel decision or an erase). A send cancelled by the 5 s bound after the outbound frame was queued can still be delivered later by the resend worker without the notice row recording it; if the request resolves meanwhile no follow-up is written, and the stale prompt's code is dead. A persistently refused head notice blocks that instance's queue for the rest of the pass (as `hook_notice`), until its expiry (`created`) or the 24 h prune (`resolved`). No approval event is sent when a request becomes announced: an open approval UI shows "Announced in the conversation" only after its next reload or stream reconnect.
342. **A request can be UI-only.** If all 4 code attempts at park collide with another pending parked request's code in the same conversation, the request parks with no notice and no code and is decided in the UI only. The failed-code limiter is stored in the database, so a restart does not reset it.
343. **`/approve` in the channel only in arguments mode.** With `KUBECLAW_APPROVAL_NOTICE_ARGUMENTS=true` the notice shows the canonical arguments and `/approve CODE` approves exactly those arguments (digest-bound); they then stay in the conversation history, and a request whose arguments exceed `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` falls back to `/deny` only. In the default mode `/approve CODE` answers "Approve this request in the approval UI." Volume is bounded only by the existing caps (10 parks per run, 20 running tasks per principal).
344. **A leading dash is refused by default, and `allow_dash` lifts it per slot.** An exec tool refuses a string slot value (or array item) starting with `-` (including `-` alone) before any Job (spec `docs/specs/2026-11-26-v2-exec-templates.md`, E5). A slot in `allow_dash` accepts it, and the program may then read the value as an option; number slots are exempt, so a number slot can render a negative (`-5`) that a program reads as an option (guide: bound it with `minimum`).
345. **Slots not named in `paths` are unconfined.** Only `paths` slots are confined to the workspace; any other string slot can name `/etc/passwd` or any path the image and the pod allow. The only confinement is the image filesystem and the read-only root, as for a wrapper tool.
346. **An allowed interpreter is arbitrary code by the operator's choice.** A template such as `python3 -c {code}` (or `sh -c`, `perl -e`) lets the model run any code in the tool pod with its permissions, egress profile and token file. The platform cannot tell it from a fixed program; the guide says so and recommends `requires_approval`.
347. **The child inherits the whole container environment, including the token file.** No environment templating exists; the program sees the image `ENV`, the proxy variables and the path of the tool token file, and can read the file like any wrapper.
348. **An exec tool's non-zero exit is a successful Job.** It returns an `isError` result with the exit code, stdout and a stderr tail, not a `tool exited <n>` Job failure; metrics and audit rows are unchanged (a call is a successful Job), and the coordinator log line `exec tool` is the place to see exit codes.
349. **Partial output before the Job deadline is best effort.** `activeDeadlineSeconds` includes image pull and init time; the default `exec.timeout_seconds` is D - max(5, D/10) and an explicit one must be below D, but a slow pull can still let the Job deadline fire first and the call fails without the executor's result.
350. **The coordinator image must cover every node architecture; a same-uid child can SIGSTOP the executor only when it is not PID 1.** The install init container runs the coordinator image on the node the Job lands on (a single-arch image fails on the other architecture). The executor is PID 1 and non-dumpable (`PR_SET_DUMPABLE 0`) so the child cannot open its result descriptor, but the kernel ignores SIGSTOP and SIGKILL sent from inside a PID namespace to its init, so while the executor is PID 1 a same-uid child's SIGSTOP has no effect; only when the executor is NOT PID 1 (the later pods/exec mode) can a same-uid child stop it, which stalls the call until the Job deadline; running the command under a different uid from the executor is a possible future hardening, not promised by any cycle (cycle 3 is warm sandboxes).
351. **A literal `<workspace>` is refused at registration.** The approval canonical string renders the workspace symbolically as `<workspace>`, so a literal `<workspace>` would digest the same as `{workspace}` while the rendered argv differs. Registration now refuses any literal containing `<workspace>` (argv, stdin, cwd), so that collision cannot be registered.

352. **An allowlisted interpreter is arbitrary code.** A sandbox allowlist holding a shell or interpreter (`sh`, `python3`, `perl`, `awk`, `env`, `xargs`, `busybox` and the rest of `INTERPRETERS` in `admin/sandbox_routes.rs`), or `commands.mode: any`, lets the model run any program the image holds; so can `find -exec`, `sed`, `git` and others no list names. Registration refuses these under `approval: never` unless a `runtime_class` is set and only WARNS under `always`; the interpreter list is best effort and matched on the entry's basename (minus a trailing version suffix). The approval prompt (or a stronger runtime) is the control, not the allowlist (spec S4, S5).
353. **`network: none` relies on the CNI enforcing NetworkPolicy.** The deny policy `kubeclaw-sandbox-deny` selects `kubeclaw.io/sandbox: "none"` pods and has no rules; the coordinator checks only that it EXISTS. On a CNI that ignores NetworkPolicy the pod has open egress, and nothing here detects that. The guarantee is stated as "no egress while the policy exists and the CNI enforces it", as for every other KubeClaw workload policy; INSTALL tells the operator how to test it (spec S6).
354. **`approval: always` prompts on every call.** The default mode asks the user for each command, so iterative work is slow and a user may approve by reflex; the prompt shows the resolved argv, stdin, cwd and the sandbox settings. `first_use_per_conversation` and `pattern` are deferred (risk 357). A background subagent run whose parent turn had a user keeps `approval: never` sandboxes (no approval is asked there), so `never` is a standing grant for such runs.
355. **`/work` is ephemeral.** Each call gets a fresh emptyDir; files a command writes are lost when it ends and only stdout and stderr return (at most `limits.output_max_bytes`). A model that expects to build on earlier output must re-create it. A per-conversation workdir and managed volumes are later cycles.
356. **Per-principal concurrency is not capped.** Calls of one reply run one at a time, but concurrent foreground subagent runs of one turn may each run sandbox calls, and different turns of one principal run in parallel; there is no per-principal Job cap beyond today's behaviour. Each pod is bounded by its `limits` (and has no PID limit unless the kubelet sets `podPidsLimit`).
357. **`first_use_per_conversation` and `pattern` approval are deferred.** Only `always` and `never` exist. First-use approval needs approval storage keyed by conversation; pattern approval needs argument matching, which an allowlisted interpreter would defeat anyway.
358. **The network-ready check is cached.** The coordinator caches the existence of `kubeclaw-sandbox-deny` for 30 s when present and 5 s when missing (a 5 s `get` timeout counts as missing), so for up to 30 s after the policy is deleted a `none` call can still be dispatched, and for up to 5 s after it is restored calls are still refused. A call already running is not stopped.
359. **No attachments in sandboxes.** A sandbox has no workspace and no attachment access; input is `stdin` only (up to 4 MiB) and a user's file must be pasted into the conversation as text.
360. **Listing is bounded and fails soft.** Listing makes at most 64 authorization checks per turn, so a principal granted only sandboxes beyond the 64th name sees none; an error while offering the tool means it is not offered that turn. Sandbox pods set `enableServiceLinks: false`. An echoed `argv[0]` is cut at 200 characters and a call too large for the approval prompt is refused with its own message.
361. **Guards see the argv before basename resolution.** A guard denying `/bin/rm` must also deny the bare `rm` (author guide section 14).
362. **With the warm-sandboxes component the coordinator can exec into any pod of its namespace.** `deploy/components/warm-sandboxes` grants `pods/exec` `create`/`get` (and `pods` `create`/`delete`) as a namespaced Role, which cannot be limited to warm pods by name (their names are generated). A compromised coordinator could exec into the broker, Postgres or capability pods; pod creation adds nothing (it already creates Jobs). The component is opt-in and absent from default installs (spec `docs/specs/2026-11-26-v2-warm-sandboxes.md` W4); the least-privilege deployer needs the same verbs to apply it.
363. **A `none` warm pod can outlive a policy loss by about one cache window plus one tick.** The sweep stops `none` warm pods when `kubeclaw-sandbox-deny` is missing, but the readiness answer is cached 30 s (5 s when missing) and the sweep runs every 30 s, so a pod can keep network up to roughly a minute after the policy was deleted, and a pod started inside the cache window can run unprotected for that long. The CNI caveat of risk 353 applies as before.
364. **Warm pods are ownerless; `activeDeadlineSeconds` is the backstop.** A warm pod has no owner reference, so a lost database row or a gone coordinator leaves it until the sweep's orphan rule (older than 120 s with no row) or its own `activeDeadlineSeconds` (the lifetime, at most 14400 s) removes it. While it lives it holds its CPU, memory and `/work` disk. Caps (per principal and total) count stopping rows until the pod is confirmed gone.
365. **A denied `pods/exec` check is cached until restart.** The startup `SelfSubjectAccessReview` answer "denied" is remembered for the life of the process (only an unknown answer, from a failed check, is retried every 30 s): after installing the component restart the coordinator. Until then calls are refused `warm sandboxes are not enabled on this install`.
366. **The orphan rule of `serve` depends on the container runtime.** `kubeclaw-exec serve` kills every process whose parent is itself, assuming `pods/exec` processes have a parent outside the pod's PID namespace (containerd and CRI-O). On a runtime that parents them to `serve`, a call's own processes could be killed between calls (and `line`'s subreaper kills them at the end of the call anyway). Processes never persist between calls; files do. Verify on your runtime (`kubectl logs` of a warm pod, e2e `warm_sandboxes`, whose background-process test proves a `setsid`-started `sleep` is gone by the next call).
367. **`first_use` approves a command, not its arguments.** After the first approval of `/bin/cat` in a pod, any later `cat` with any arguments or stdin runs unprompted until the pod is replaced (idle expiry, lifetime, an edit to the sandbox, a failure). It is refused with `commands.mode: any` and with interpreters (the best-effort S5 list, risk 352), but a program not on that list can still start other programs or be dangerous with chosen arguments. Treat the allowlist as the real control.
368. **One call at a time per pod, no queue.** A second call to a busy warm pod polls up to 30 s (or the call's remaining deadline if shorter) then is refused `the sandbox is busy; try again`; parallel tool calls in one model reply on the same warm sandbox therefore serialize or fail. A call killed before it released leaves the row `busy` until its lease lapses (about the agent-run lease, then the next sweep), which stops the pod and loses `/work`.
369. **With the managed-volumes component the coordinator can delete any PVC of its namespace.** `deploy/components/managed-volumes` grants `persistentvolumeclaims` `create`/`get`/`list`/`delete` as a namespaced Role; generated PVC names (`kc-vol-<12 hex>`) mean `resourceNames` cannot narrow it, so a compromised or buggy coordinator could delete Postgres's or an operator's claim. The protection is code-level only: every delete first reads the PVC and refuses unless it is named `kc-vol-<12 hex>` and labelled `kubeclaw.io/volume=true` with the matching volume id, and an operator's claim is only ever read (spec `docs/specs/2026-11-26-v2-managed-volumes.md` V3, V11-V13). The component is opt-in; INSTALL recommends a namespace with no other PVCs.
370. **PV reclaim depends on the storage class.** The coordinator deletes the PVC; whether the data is destroyed is the storage class's `reclaimPolicy`. With `Retain` the PV and a user's erased data remain. INSTALL requires `Delete` for classes used by volume classes, but the coordinator has no cluster-scoped rights to check it, and erasure promises hold only within the sweep interval plus the provisioner's reclaim time.
371. **RWO multi-attach safety relies on the release barrier.** A principal or conversation volume is ReadWriteOnce; one pod at a time is guaranteed only by the lease and the barrier (Job 404 and no pod carrying the volume label) before the lease is released. A node or API fault that leaves a pod running after the barrier times out keeps the row `busy` until the sweep sees no pod; a second pod on another node would otherwise hit a multi-attach error rather than corrupt data, but the storage driver's behaviour is outside our control.
372. **A lease lapse after a coordinator restart delays reuse.** A call interrupted by a restart leaves its volume `busy` until the lease lapses (the agent-run lease) and the sweep (every 60 s) confirms no labelled pod remains; the next call on that volume waits and may fail `the volume '<class>' is busy; try again` meanwhile.
373. **Erasing a user or conversation cancels a running call that holds its volume.** The erase clears the row's owner and lease, the call's next heartbeat finds no row and the call is cancelled, losing any partial write. The PVC is deleted once the pod is gone (the pvc-protection finalizer holds it until then).
374. **Deployment claims' file permissions are the operator's.** A deployment class mounts the operator's PVC read-only; its ownership and modes are not managed, so files unreadable by the tool's uid and gid fail at call time with the tool's own error. The coordinator cannot check this at registration, and a claim's content can change under running tools.
375. **`detail` tool activity exposes tool arguments and results to the channel.** An operator who sets `tool_activity_max: detail` sends each call's arguments (before secret resolution) and its guard-vetted result, up to 4 KiB each, to every adapter that declares `detail`. It is an operator opt-in per instance, lowered to `status` on an unverified instance, outside direct conversations (unless `detail_in_groups`) and on reply-hook-covered turns, and `status` frames still name the tools. An adapter that renders the text unescaped, or logs it, widens the exposure.
376. **The coordinator does not scrub `detail` text.** Arguments and results are untrusted and may hold values the user or a tool put there (tokens in a tool's output, personal data in a query). The only redaction is the operator's `on_tool_result` guards, which run before the frame is built; arguments are the model's own and no guard rewrites them for the channel.
377. **A reply summary is a model-generated paraphrase.** It is built only from the model's text, tool names and outcomes the ceiling allows, but a model can still paraphrase something it saw, and a prompt-injected turn can make the summary say what the injected text asked. The summary is delivered and stored as written; a reply hook reviews it like any reply.
378. **`History` is a per-request view.** The request names no session, so it applies the least exposing effective reply among the live sessions on the coordinator serving the request (or `reply_default` with none live there): past deliveries are not replayed exactly, an adapter that declared a lower mode than another live session sees that session's view, and in summary mode a turn without a stored summary is omitted.
379. **A stored summary keeps the text that was delivered.** Lowering `reply_max` later does not rewrite rows: a fallback delivery (the `final` text, stored as the turn's summary) stays in `History` even when the ceiling becomes `summary`, and rows stored before the ceiling was lowered keep their text until the conversation is erased.
380. **The summary call adds latency and one `LlmCall`.** Every summarised turn waits for one more model call (up to 20 s) before its End and spends one `LlmCall` quota unit (no `LlmTurn` unit); a quota refusal or provider error falls back to the final text or the unavailable note. A failure to store the delivered summary is counted (`kubeclaw_reply_summary_store_failures_total`) and leaves that turn out of summary-mode `History`.
381. **Thinking can quote sensitive context, and the coordinator does not scrub it.** With `output.thinking_max: stream` the model's thinking is sent as written to every adapter that declares `thinking`; it may restate the system prompt, tool results (including values an `on_tool_result` guard would redact in the reply) and other participants' messages. With `thinking_in_groups: true` every member of a group conversation can read it (the admin API warns). An adapter that renders it unescaped, logs it or acts on it widens the exposure.
382. **Thinking frames are live-only and reach only verified, direct, uncovered turns.** An unverified instance, a non-direct conversation (unless `thinking_in_groups`) and a turn covered by a reply hook never get frames, so a reply guard never sees thinking and thinking never leaves before its verdict. Frames are not buffered, stored or replayed: a reconnecting adapter misses them, `History` never shows them, and frames dropped under back-pressure leave gaps in a call's text.
383. **Thinking signatures are model-bound.** The stored thinking blocks carry the provider's signature; changing the model while a tool loop is in progress (across a restart) can make the provider reject the replayed blocks. That turn fails like any provider error and the next user turn starts a fresh loop.
384. **Some calls think nothing.** A turn with no user message (a task-result or other delivery), a call in a loop that lost its thinking (thinking was off earlier in it, or a call produced no thinking) and compaction, the reply summary and a run's compaction and final-report calls are made without thinking, silently (subagent run loops think per their profile, risks 386-389). A call cut off while still thinking leaves no room for the reply (the usual output-limit marker); the operator must keep `KUBECLAW_MAX_OUTPUT_TOKENS` well above the budget, and thinking tokens are billed as output on every call.
385. **Stored thinking lives in message rows until erased.** The signed blocks are kept in the assistant rows of the conversation (never in `History`, hooks, the audit log, the reply summary or compaction input) until the conversation or principal is erased; a database reader sees them.
386. **Inheriting profiles turn subagent thinking on silently.** An agent profile with no `thinking_budget_tokens` inherits `KUBECLAW_THINKING_BUDGET_TOKENS`, so setting the deployment budget turns thinking on for every such profile's runs without any profile being edited; only `0` opts out. A run's thinking is never shown, so the effect is visible only as cost and latency. The put-time warning covers only the case where the inherited budget does not fit the profile's output limit.
387. **A model without thinking support fails every run of an inheriting profile.** The inherited budget applies to a profile that names another `model`; if that model rejects `thinking`, every run of the profile fails at its first model call like any provider error, until the profile says `0` or the deployment budget is unset. Signatures are model-bound, so a run resumed after its profile's model changed can also be rejected.
388. **Subagent thinking replay cost grows with the run's iterations.** Each kept thinking block is replayed on every later call of the run (and in its stored transcript), so a run costs up to `max_iterations` x the budget in extra input tokens and reaches its compaction sooner; nothing caps it other than the profile's `max_iterations` and budget.
389. **A thinking block containing NUL is dropped.** The message stores scrub NUL, so a block whose text, signature or redacted data holds U+0000 cannot be stored unchanged; the parser drops it (main loop and runs), the row lacks its leading thinking block, and the loop continues without thinking for the rest of that loop, silently.
390. **Activity buffers are per process; a restart loses every buffer.** The buffers live in the memory of the coordinator that runs the turn. With several coordinators (active mode) the list is read from the `turn` rows on every coordinator, a turn's detail and per-turn stream are answered by the coordinator that runs it, and the unfiltered stream shows only the coordinator that served it (risk 511); a coordinator that dies loses its buffers (the list still shows the turn).
391. **Background-task settles from store-layer sweeps, principal disable and capability removal are not reported; the UI says "outcome not reported here".**
392. **Detail text (arguments, results, rationale) is untrusted and unscrubbed; operators redact with `on_tool_result` guards; admins reading it are audited once per turn.**
393. **Under memory pressure detail of live turns is stripped oldest first (`detail_dropped`).**
394. **Status-level admin viewing of other users' turns is not audited (as `/admin/turns`).**
395. **Conversation membership is asserted by the channel adapter (an `adapter_attested` instance with `group_policy: members`); a compromised or buggy adapter can add anyone it can name to a conversation's roster and so give them status-level viewing of that conversation's turns, and the operator opts in per instance with `output.activity_members`.**
396. **Roster revocation lag: a member removed from a conversation loses activity viewing immediately when the adapter reports the change; otherwise up to `KUBECLAW_ROSTER_MAX_AGE_SECS` (default 1800 s) after the adapter's last report, and an adapter that stops reporting leaves members in place until that age.**
397. **Only channel types whose adapter reports a roster have member viewing (no adapter shipped with core reports a roster; the Signal adapter does once released with roster support); every other channel type has no member viewing, and members see turns of the conversation that started before they joined and the tool name of a pending approval in a turn they did not start.**

### From tool output defences, `docs/specs/2026-11-29-v2-tool-output-rules.md`

398. **Files and binary content are not scanned.** Text resource blocks (a `resource` with `text`) are scanned like text blocks, and so are a `resource_link`'s `uri`, `title` and `name`; images, audio, documents, blob (binary) resources, attachments and a task's spilled output file are never matched; `rich: drop` can remove a rule-matched result's non-text blocks but a result with only non-text blocks never matches. The spilled file itself and its attachment bytes are never scanned; only the up-to-16 000-character preview that delivery gives the model is filtered, so the model can still be given the rest of the file through a tool that reads it. A capability task whose row has no `origin_tool` is filtered only by `*` rules. A secret split across two text blocks is not matched.
399. **Rules are not retroactive.** A rule applies to results produced after the snapshot refresh (at most 5 s after a write on another replica); stored results, conversation history, delivered task results and activity buffers keep what they held.
400. **Guards never see redacted spans, and matching is literal.** `on_tool_result` guards see the result after the rules; a guard `replace` text is filtered again before it is applied, at `finish_call` and at delivery. A match never spans two text blocks, nothing is normalised or decoded, and a tool that encodes, splits or paraphrases a secret defeats a rule.
401. **Capability notices, service-mode `/mcp` calls, gateway downloads and model replies are unchanged.** Rules apply to tool results that reach a model or a task row; they are not applied to capability-authored notices (including a capability's `progress_note` text, which is not filtered), to `/mcp` service-mode responses, to blobs downloaded through the gateway or to the model's own replies (use `on_turn_reply` guards). Amended 2026-12-08 (tool-exec C6): a nested `/mcp tools/call` result is filtered by rules flagged `apply_to_nested` (every delegation mode); the rest stands.
402. **The foreground cap is a coordinator-side ceiling under the kubelet's.** A cap above the kubelet `containerLogMaxSize` (default 10 MiB) cannot be enforced for logs the kubelet already rotated; the background path keeps its own fixed 8 MiB cap and does not follow `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`; tools whose output legitimately exceeded the cap now fail.
403. **Matcher values are stored and shown in plaintext.** A literal rule may be a secret; any reader of `admin:tool_output_rules` (and `admin:*`) and the database sees it. Audit rows carry rule names, never matcher values or matched text; metrics carry no rule names (the hit counter is labelled by action only, and per-rule hits are read through the authenticated admin API); logs carry no matcher values.
404. **Fail-closed means availability cost.** A scan overrun, an expansion past the growth bound or an uncompilable stored rule withholds results; a slow rule set can withhold large results until fixed; replicas converge within 5 s of a write.
405. **A usage budget can be overshot by the calls in flight.** Turns and subagent runs reserve nothing: the check runs before a model call and the spend is recorded after it, so a user with N concurrent in-flight turn or subagent model calls can pass the limit by up to N calls' worth (one model call per in-flight call; spec D29). Gateway LLM calls reserve their worst case while they run (C11 D11, risk 500). One call in a turn is not stopped midway.
406. **A budget read error fails open; a ledger write error undercounts.** A failed check lets the call through (logged, counted in `kubeclaw_budget_check_failures_total`); a failed ledger write loses that call's usage (`kubeclaw_usage_write_failures_total`).
407. **Unpriced models and unmeasured calls are invisible to cost budgets.** A model without a price in `KUBECLAW_MODEL_PRICES` adds 0 to a cost budget (reported as `unpriced_calls`; the `PUT` guard is point-in-time); calls whose response has no usage block, gateway streams dropped midway and upstream errors are unrecorded. A streamed gateway chat call is metered whether or not the caller asked for usage (the gateway sets `stream_options.include_usage` itself); an upstream that rejects `stream_options` answers that call 400, which is an operator issue (point the chat operation at a server that accepts it). A client that disconnects before the final usage event is still under-recorded (an accepted residual: the gateway does not keep draining the upstream after a disconnect), as is a `/v1/messages` stream cut before its `message_delta`.
408. **Group totals and channel scope move.** A group's spend is the sum over its current members (membership changes and erasure move it; one user counts in every group it is in); a channel instance re-created under the same id inherits the old period's spend until retention clears it.
409. **No self-service usage view, static prices, UTC periods.** A user reads their own usage with `GET /v1/usage`, their own audit rows with `GET /v1/audit` and changes their own password with `POST /v1/password` (API programme cycles A and C: closed), but their own budget headroom is still operator-only (`GET /admin/usage/budgets`); prices are static env with no re-pricing of history; periods are UTC day or month; cost rounds half-up to micro-USD per call; no per-model budgets or invoices; there is no per-member default budget (a group budget is one total shared by its members, so a per-user limit must be set on each user).
410. **Usage writes spawned during runtime shutdown can be lost uncounted.** A model call cancelled or dropped records its usage on a spawned task (the drop guard); if the runtime is shutting down, that task may never run, and the call is neither in the ledger nor in `kubeclaw_llm_usage_unmeasured_total` (a drop with no runtime at all is counted). Spend can therefore be undercounted by the calls cut off at a coordinator stop.
411. **A resumed model may repeat a side effect, and a dangling call may or may not have run.** Tools are never re-run by resume, but a model told "it may or may not have completed" can call the tool again; a call that completed but whose result row had not settled (a parallel batch) is reported the same way, and a background tool's start may have happened. Every deploy that stops a running turn uses one resume. Set `KUBECLAW_TURN_MAX_RESUMES=0` when tools are not idempotent.
412. **Lost on resume.** Tool attachments and links produced before the restart, narration before the restart (a resumed End holds only post-resume text), a follow-up's seeded result attachments and the approval refusal memory (a refused approval may be asked again).
413. **Re-run hooks.** `on_attachment` hooks run again per resume (a paid transcription or OCR hook is paid again), retrieval output may differ, a mandatory hook that now fails ends the turn `interrupted` after tools ran, and a re-run guard denial writes a duplicate audit row.
414. **A covered turn is never resumed.** A turn under a reply guard ends `interrupted`; a turn covered at start whose guard was removed during the downtime resumes uncovered (its held text was never stored or sent).
415. **State 2 duplicates.** When the crash fell between the stored reply and the End, or between the End and the row end, the End can be sent twice (adapters dedupe by `turn_id`), and `on_turn_post` can run twice or be skipped. Remediation R1 (the drain-window End): an adapter that attached to the dying process in the last instant may have received the End live and then receive it again from the next process, which resends an End that was only buffered; adapters dedupe by `turn_id`.
416. **The 30 s startup cap.** If phase 1 has not reserved every resumable conversation slot when the cap fires, the scheduler starts and a new fire or inbound message can take a slot first; that row's resume is then refused (`advanced` or `refused`, or Busy at entry) and ends `interrupted` (safe).
417. **Stale owner.** Narrowed by the singleton lock (remediation R1): a frozen owner now waits behind a session-level Postgres advisory lock (`docs/specs/2026-12-02-v2-runtime-safety.md`), so a successor cannot start beside a live one. The residual is the time between the database dropping the owner's session (a Postgres restart, `pg_terminate_backend`, a partition, a keepalive timeout) and the owner noticing, at most about 8 s (the `singleton_lock` loop pings at once and then every 3 s under a 5 s timeout; the wait for the connection is inside that timeout, so the bound is the ping interval plus the timeout however busy the connection is), during which a successor may hold the lock while this process still writes (the store's `end` is not fenced). Any loss of the lock session (a ping error or timeout, a database restart) makes the process mark shutdown and exit 70; it never re-takes the lock, because a lock re-taken on a new session cannot rule out that another coordinator held it in between.
     Narrowed (singleton lock, remediation R1): a frozen owner now waits behind a session-level Postgres advisory lock, and a successor cannot start while the lock is held. The residual is the time between the database dropping the owner's session (a Postgres restart, `pg_terminate_backend`, a partition, a keepalive timeout) and the owner noticing (the `singleton_lock` loop pings at once and then every 3 s with a 5 s timeout, and the wait for the connection is inside that timeout: at most about 8 s), during which a successor may hold the lock while this process still writes. Any loss makes the process exit 70 (no reconnect, no holder classification).
418. **A turn that errors during the SIGTERM drain keeps its row `running`** and may show an error End before a later resumed reply. Only a non-refusal failure does: a refusal (quota, usage budget, disabled principal, guard deny) ends the row `failed` as outside the drain (scenario review S3-6).
419. **A schedule edited during downtime resumes a `pre_input` turn with the new prompt;** a cancelled or failed schedule refuses the resume.
420. **No misfire policy; several coordinators are an opt-in (risks 111, 169, 503 to 512).** A schedule missed while down still fires once, late, with occurrences collapsed, and a crash loop consumes the resumes and then ends the turn `interrupted`. Note (remediation R1): in single mode one replica is enforced by the singleton lock. Note (HA R11): in active mode every coordinator runs the schedule loop; the claim below is what keeps it exactly once. A due schedule is claimed (compare-and-set on `next_fire_at`) before it fires, so another process that starts alongside cannot fire it twice; the claim holds one database connection while its fire checks run.
421. **Conversation retention never ages an always-active conversation.** There is no message-level pruning, so a conversation that never goes idle grows without bound; an idle shared or group conversation is deleted for every member (retention ignores ownership); a conversation with a perpetually open approval, a long-running task or a live schedule (cancelled and failed ones do not count) is skipped every pass.
422. **The hold is a manual per-conversation flag.** No automatic hold, and no hold for user erase, `DeleteConversation` or a manual erase (they ignore it).
423. **Audit export can miss a late-committing row.** The export serves only rows older than the 5 s prefix cutoff; a transaction that inserted an audit row and commits more than 5 s later can be skipped by an incremental pull (the cutoff is a best-effort prefix on the transaction-start `created_at`), and ids removed by audit retention between pulls are gone.
424. **Self-erasure on `none` and `adapter_attested` channels trusts the adapter-asserted identity.** A compromised adapter can erase any non-admin human account it can impersonate; opt-in (`KUBECLAW_SELF_ERASE`, off by default).
425. **A failed self-erase leaves the account disabled and partly erased.** The user was told it is being erased; a coordinator restart mid-erase is resumed at the next startup (users with a `self-erase confirmed` audit row, still disabled and not erased, bounded to 50 per start), but an erase that fails (secret backend down, a busy conversation) stays incomplete until the next start or an operator re-runs `kubeclaw-admin user erase` (idempotent); the failure writes an audit row `self-erase failed` (via `self`), logs ERROR and counts `kubeclaw_self_erase_total{outcome="failed"}`: alert on the counter.
426. **Restoring an older dump resurrects erased users, deleted conversations and retention-removed data.** The operator re-runs the erasures performed since the dump; there is no tombstone log (an audit export taken before the restore lists the erase events).
427. **The post-restore sweep hold needs an operator release.** Left on, orphan PVCs accumulate (alert on `kubeclaw_volume_orphan_sweep_held`); the release guard compares a count (and the set only when the operator passes `--expected-names-sha256`), and an orphan that ages past the 10-minute grace after the release is deleted.
428. **A restore that does not use `restore.sh` writes no marker and holds nothing; the retention preview is an upper bound.** The operator inserts the marker by hand; the preview counts conversations the pass will skip (busy, open work).

### From the extension SDK, `docs/specs/2026-12-01-v2-extension-sdk.md` section 15

Accepted risks:

429. **The capability SDK exposes `anyhow::Result` and a `jsonwebtoken` 9 type.** `VerifyingKeyRing::decoding_key` returns a `jsonwebtoken::DecodingKey`, so a `jsonwebtoken` major bump is a breaking SDK change. Verification errors are typed and shipped (`VerifyError`, `capability-sdk/src/verify.rs`); only `KeyClient::fetch` (`fetch.rs`) still returns an `anyhow::Result`.
430. **The hook types are validated against the proto schemas by round trip, and consumed by one vehicle and the example.** `capability-echo` parses its lifecycle hooks and `on_tool_call` arguments with them and builds the `HookResult` results of its hooks, and the compiled example (`crates/capability-sdk/examples/minimal_capability.rs`) parses `on_turn_pre`; the remaining hooks' arguments are not parsed by a vehicle on purpose, so a drift in them is caught by the schema tests only.
431. **The channel SDK has no jitter and no ack, redelivery or attach machinery.** A fleet of adapters restarting together reconnects in lockstep; adapters needing acknowledgements stay hand-rolled (`channel-http`, Signal). The device vehicle's first reconnect delay changed from 1 s to 500 ms.
432. **Nothing is published.** The artifacts are consumable only by git tag after the maintainer's release; until then satellites pin a commit and every statement that says "pin a tag" is conditional. The `mint` feature is public API that authors are told they do not need.
433. **Tool and manifest JSON contracts have no harness coverage.** The 0.x "best effort" rule for them is a promise, not a check.

### From the external agent-run API, `docs/specs/2026-12-02-v2-agent-run-api.md` section 15

Accepted risks:

434. **Idempotency compares only the key and profile.** The same key with another task returns the first run; a key is burned for good by a delete, an erase, retention or a start that lost the running-task cap to another task source (`409 idempotency_key_used`, `429` for the cap).
435. **The API cap and the headroom check read counts before the insert.** They are exact against other API starts of the same user (a per-user Postgres session advisory lock serializes the start from the idempotency lookup to the run insert) but not against the user's other task sources, or other users for the global cap: those can take the last slot between the read and the insert, `create_task` enforces the hard bounds (20 running tasks per user and the global cap) and a refusal there is a `429` that burns the key. A start that waits 10 s behind another start of the same user is `409 request_in_progress`. Lock holders pin a pool connection each, so a process-wide gate of a quarter of the pool (at least 1) bounds them; a start takes its user's in-process mutex BEFORE a gate permit, so one user's queued starts hold no permit and cannot starve other users, and the wait for the gate counts against the same 10 s (`503 start_busy` with `Retry-After` when other users' starts keep every permit that long). The cleanup of a dead start (the burned-key cancel) leaves its conversation until retention or an erase removes it.
436. **CLOSED in cycle E (API programme).** Following and reading a parked run no longer needs a session or an `approvals: true` key: `GET /v1/agent-runs/:id/events` and `GET /v1/tool-calls/:id/events` stream the run's statuses (and a final terminal update) to any credential that may read the run, and the API key that STARTED the run reads the tool and arguments of the approval it is parked on (`GET /v1/agent-runs/:id/approval`, `/v1/tool-calls/:id/approval`, and the stream's `approval.created`). What stays: a run started with `approvals: true` still waits for a decision that only a session or an `approvals: true` key can give; an automation holding a regular key can read what it waits for but not decide, and the run ends at the approval expiry. Run status is observed by polling the row (500 ms), not pushed from the coordinator.
437. **The two-step ceiling setup is easy to half-do.** The failure is closed (`403 api_not_permitted`) and the audit row names the cap. A wide `ceiling_role` widens the API only up to each user's own grants.
438. **Growth.** One conversation, task, run row and audit rows per run, kept until the retention variables (all default keep) or an explicit delete remove them; the budget and quota levers must be set by the operator.
439. **Results are text.** Files and links are dropped, a result is at most 16000 characters, and after task-result retention only the 2000-character preview remains (`result_source` `preview`). The tool output rules apply.
440. **One replica.** The per-user start lock is a database lock, so one user's starts are serialized across replicas, but the long-poll waiter caps are per process, deleting `kubeclaw-api` cascades every API run and the API answers 503 until the next start, and `KUBECLAW_AGENT_RUN_API=true` is read at startup only.
441. **Broker access to the LLM credential bypasses the ledger and budgets.** A tool or capability may declare the `anthropic` catalog entry (or a configured gateway upstream entry) as a credential and call the provider through the broker with the operator's key; those calls are not in the usage ledger and no budget refuses them. Registration of a tool, capability or sandbox (a sandbox's credentials reach the broker through the same Job path) only returns a `warnings` entry and logs an INFO line (remediation R1); a capability's own provider entries and users' own credentials are outside the ledger too.
442. **Liveness-driven restarts can crash-loop.** `/healthz` answers 503 once a supervised loop ended unexpectedly and the kubelet restarts the pod, so a loop that fails persistently on start crash-loops the coordinator (CrashLoopBackOff). Mitigations: it is visible, restarts are cheap and safe (durable turns, turn resume, the singleton lock), and the `kubeclaw_loop_*` metrics name the loop. Loops are not restarted inside the process.
443. **The singleton lock is released only after the keepalive on node loss, and a late successor loses a queued message.** After a node loss or a partition Postgres releases the lock when it notices the dead connection (keepalives, about 25 s), so a successor waits that long. A database restart restarts the coordinator too (exit 70: the lock session is lost, and no reconnect is attempted). A queued inbound message left by a SIGTERM is expired (coded End `coordinator_restarted`, the user resends) when the successor starts more than about 120 s later or `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` is at most 120 s. A transaction pooler in front of Postgres defeats the lock and nothing detects it.
444. **The drain-window End has residuals.** If the successor refuses the resume of a turn left `running` for its End (a revoked credential, a gate), the turn ends `interrupted` with a coded End although its reply was produced (the reply is stored and visible in history); and the recovered End of a non-`acks` instance is buffered in memory, so a second restart before an adapter attaches loses it.

### From the governance, docs and tests remediation, `docs/specs/2026-12-02-v2-governance-docs-tests.md` section 15

Accepted risks:

445. **The rationale scrub reaches only what a run id or an approval turn id leads to.** A conversation erase scrubs the rationale of that conversation's approval rows and of the audit rows reachable via run id or approval turn id. Ordinary chat-turn policy audit rows carry neither a run id nor a turn id and keep their rationale until a principal erase or `KUBECLAW_RETENTION_AUDIT_DAYS` (operators with `KUBECLAW_TOOL_RATIONALE` on and no audit retention keep it indefinitely); audit rows of an approval already pruned (30 days) are no longer reachable by a conversation erase; and the scan cost of a conversation erase is mitigated by the partial indexes of migration `0097` (`authz_audit (agent_run_id)` and `(turn_id)`, `approval_request (channel_instance, conversation_ref)`, each `WHERE rationale IS NOT NULL`), one UPDATE per key.
446. **The agent-run API shares the admin listener.** `/v1/agent-runs*` and `/v1/approvals*` are served on 9002, which also serves `/v1/session` (login) and `/admin/*`. A client outside the cluster needs a filtering proxy or Ingress (a reference nginx manifest ships in `deploy/reference/agent-run-api-proxy/`, render-tested but not run against a cluster here; the operator still owns its TLS, ingress and exposure); a wholesale exposure of 9002 is a documented mistake, not something the coordinator prevents (INSTALL "The agent runs API", "Reaching it").
447. **Prose pins remain where they guard trust statements.** The doc tests pin risks, scenario statuses and CHANGELOG entries structurally, but the exact sentences that protect an operator (a restore needs an operator action, what `/forget-me` says it keeps, never expose 9002 wholesale, set audit retention while rationale is on) stay pinned verbatim, so editing one still costs a test edit.
448. **The live-restore e2e is opt-in and not in the gate.** `restoring_a_dump_over_the_live_database_brings_the_coordinator_back` needs `KUBECLAW_E2E_RESTORE_LIVE=1`, is destructive for the shard and runs only when someone runs it, so the recovery path from a live restore is exercised on request. The refusal wording of an erased user's later messages differs by channel scheme (a documented fact, not a fix).

### From the structure remediation, `docs/specs/2026-12-02-v2-structure.md` section 6

Accepted risks:

449. **One 2179-line function is exempt from the function-length rule.** `crates/coordinator/src/bin/kubeclaw-admin.rs::run` is a flat CLI dispatch `match` (one arm per command), accepted above the 200-line limit of the `fn_length_ratchet` unit test as `EXEMPT` at a ceiling of 2179 lines: it is never in the baseline, it may shrink, and growth needs a deliberate edit of the ceiling in the test. The ceiling stops growth, not size; the ratchet counts physical lines, so a function can be reshaped to dodge it, and about 25 other functions of 200+ lines stay frozen at today's lengths.

450. **A key re-issued under an existing `kid` is not picked up until restart.** `capability-external` and `capability-auth-proxy` refresh their key set only on an unknown `kid`, rate-limited (single-flight, at most once per 5 s). A key re-issued under an EXISTING `kid` is therefore not picked up until the process restarts. This is mitigated only by operator convention (always rotate under a new `kid`, capability guide 5b), not by code.
451. **The chart is the base install of one release per namespace, and `helm upgrade` reverts in-place edits.** One release per namespace: several releases can share a cluster if each has its own namespace and its own `network.restrictedDnsIP` and `network.brokerDnsIP` (the cluster-scoped names carry the release namespace; scenario 8, risks 462 to 468). `helm upgrade` reverts every in-place edit of a rendered object that was not made through values; the model (`coordinator.model`), extra coordinator variables (`coordinator.extraEnv`), the broker's additive egress policy `broker-egress-extra` (`broker.publicHttpsEgress`, `broker.extraEgress`), the catalog (`broker.catalogJson`) and OIDC (`oidc.*`) are values and survive; the generated `broker-egress` must never be edited in place. Gaps recorded by the scenario review: no live turn is tested through the chart (`scripts/chart/e2e-install.sh` stops at the admin login and `helm upgrade`; a turn needs an in-cluster model fake reachable through broker egress that excludes private ranges, so the minimal values have a render assertion only); the chart installs no channel adapter and no released image set has one, so the Helm path ends at an admin account; the three images are built for one architecture (x86_64). The optional components are not values: use the kustomize path or a post-renderer (`docs/specs/2026-12-02-v2-release-chart.md`, H12).
452. **The bootstrap hook has limits.** A failed hook leaves a failed release with the resources installed; the admin password lives in a Secret the operator must create and later delete; `hook-delete-policy: hook-succeeded` deletes the Job and its logs, so a successful run leaves no trace to read; an upgrade never rotates the password (`--if-missing`). With no `bootstrap.adminPasswordSecret` there is no hook and no default credential.
453. **Image and document support is per provider, not per model.** `supports_images_for` answers from the provider's spec (`openai_chat`: images true unless the provider is declared `noimages`; documents always false). A text-only model behind a vision-capable provider is sent the image and the upstream answers 400 (a final error, no fallback). Declare a separate provider with `noimages` for such models, or do not route them.
454. **Some Chat Completions dialects are unsupported.** Providers that restrict tool-call ids (Mistral's 9-character ids) are not supported; the coordinator passes ids through unchanged, so a provider with a short id limit rejects history written by another provider, and OpenAI's own 40-character limit rejects longer ids (the Anthropic provider is the exception: it rewrites a history id outside `[a-zA-Z0-9_-]` per request and maps a decoded id back). `/` and other characters in built-in tool names are rewritten (`kubeclaw/x` is sent as `kubeclaw_x`); a name that collides after the rewrite gets a numeric suffix, so the model sees names that differ from the registry's (the reverse map restores them).
455. **Thinking does not cross providers.** The `openai_chat` provider never sends a thinking budget and drops `thinking` and `redacted_thinking` blocks from the history, so a conversation or run that moves from an Anthropic model to a routed one loses the stored thinking (it is still stored). In 7b the same stripping applies on a fallback hop to a different model; signatures stay model-bound (risks 383, 387).
456. **Routing is by exact model id, per deployment and per profile only.** There is no per-channel, per-principal, pattern or load-based routing; a mistyped route model never matches and its calls silently go to the provider named `anthropic`; a model not routed and not served by the default provider fails at the upstream (a final 4xx).
457. **The gateway still has one upstream per operation (cross-reference 156).** `/v1/messages` and `/v1/chat/completions` of the workload gateway keep their single configured upstream; routing and fallback apply to the coordinator's own model calls only. `/v1/messages` uses the catalog entry and path of the provider named `anthropic` (kind `anthropic`), so a prefixed Anthropic-compatible server works for both; it is still one upstream with no routing or fallback.
458. **Chat Completions servers differ in small ways.** A server that does not honour `stream_options.include_usage` yields calls with no `Usage` event (counted as unmeasured, no cost, no budget spend); a server that rejects `stream_options`, expects `developer` instead of `system`, or streams reasoning in a field the decoder ignores is not adapted for; tool-call fragments are accumulated by `index` (a new non-empty `id` at an index that already holds a different one starts a new call; without an `index`, a non-empty `id` matching an existing call continues it, a new one starts a call), and `function.arguments` sent as a JSON object is serialised to its text; a server that omits tool-call ids gets synthesised ids `call_<nonce>_<n>` (random per reply, so they never repeat across replies). Behind a LiteLLM or similar gateway the dialect is whatever that gateway forwards.
459. **A fallback target may have a smaller context window.** The turn's compaction threshold and the budget estimate stay the primary model's; a request sized for the primary can be rejected (400, final) by a smaller target. A startup WARN names configured windows that are smaller than the primary's effective window; unconfigured windows are not known.
460. **Mid-stream failures are not covered by fallback.** A provider that fails after its first event is not retried or failed over (it would duplicate text or tool calls); the turn ends or errors as it does today. An error the provider reports INSIDE a 200 stream (a Chat Completions chunk with a top-level `error`, an Anthropic `event: error`) is a typed stream error: overload, server and rate-limit classes (`overloaded`, `api_error`, `server_error`, a 429 or 5xx code) count as `http_5xx`/`http_429` and hop when nothing was emitted yet, every other error is final; after the first event it is a turn error, never a silent empty reply. A stream that ends with no event at all is a `transport` failure that hops the same way.
461. **Fallback multiplies worst-case latency and cost.** One call can spend up to 4 attempts per hop over up to 4 models (about 16 attempts and the backoff of each) before the turn errors, and a hop to a priced model spends against the served model's price while the budget check used the requested model's counters. A primary that accepts the connection and then stalls costs up to the 300 s total request timeout on a call with no chain; on a call that has a chain, the wait for the response head (status and headers, retries included) is bounded by `KUBECLAW_LLM_HEAD_TIMEOUT_SECS` (default 60 s, a `timeout` hop), and a model that failed eligibly is skipped for `KUBECLAW_MODEL_FALLBACK_COOLDOWN_SECS` (default 30 s, 0 = off) by later calls that have another target left, counted in `kubeclaw_llm_fallbacks_total` like a hop. The head timeout does not cover a stall after the headers, nor the last target of a chain; the cooldown never skips the last target of a chain nor a model without a chain, and is per coordinator process, in memory.
462. **The capability-namespace label is not per install.** A namespace labelled `kubeclaw.io/capability-namespace=true` is reachable by every install's coordinator egress and may call every install's broker ingress; authentication still applies (capability identity tokens), but the network boundary is shared. Use one labelled namespace per install. The opt-in label `kubeclaw.io/metrics-scraper` is cluster-wide in the same way (a namespace and pod carrying it can scrape every install's coordinator and broker metrics), and the workload-identity exchange reviews tokens with the fixed audience `kubeclaw` in every install, so a projected ServiceAccount token presented to one install is equally valid at any other install that registered the same namespace and ServiceAccount: with one labelled capability namespace per install this is unreachable, with a shared one it is a replay path between installs. A per-install audience is not built (recorded).
463. **Shared nodes, CNI, kube-dns, API server, image registry and cluster admins.** Installs isolate data and credentials, not infrastructure: a node compromise, a CNI fault, an overloaded kube-dns or a cluster admin crosses every install.
464. **Per-install overhead.** Each install runs five Deployments (Postgres, broker, broker-dns, restricted-dns, coordinator), its own database and keyring; budget about one install's sizing (INSTALL "Sizing") times the number of tenants.
465. **NetworkPolicy enforcement depends on the CNI.** The between-install isolation holds only where the CNI enforces NetworkPolicy (Cilium in the e2e and the shipped `CiliumNetworkPolicy` objects); on a CNI that does not, installs are separated by authentication only.
466. **The namespace-prefix collision hazard.** Derived names (`<ns>-secrets`, `<ns>-secrets-external`, the cluster-scoped names) can collide with a namespace chosen by hand; the rule and the render test contain it, nothing enforces it in a live cluster.
467. **Tenancy exists between installs, never within one.** Users, roles and grants isolate principals inside an install; there is no tenant-scoped admin, no per-tenant budget pool inside one install and no tenant column.
468. **A tenant overlay is a copy and the two DNS IPs are unchecked.** A copy of the production overlay does not follow later changes to it; and nothing checks that the two chosen ClusterIPs are inside the Service CIDR, free and distinct from every other install's (a Service with a taken address fails to create).

469. **Audio spend is outside budgets.** Transcription and speech requests are not usage-ledger rows (the ledger counts model tokens, not seconds or characters), so `invoke tool:kubeclaw/speak` and any voice note on an STT-enabled install spend provider money no budget limits. Metrics (`kubeclaw_audio_requests_total`, `kubeclaw_audio_request_seconds`) are the only record; the per-call caps (4 voice notes per turn, 5 MiB each, 4096 characters per speak, the existing per-turn attachment caps and turn tool limits) bound a turn, not a day. A ledger measure for audio is the later path.
470. **Transcripts are stored unconditionally.** With STT enabled every fallback transcript is stored as the attachment's retained text (readable by `read_attachment text:true`, erased with the conversation, `user erase` and message retraction), with no per-capability opt-in and no switch to keep it off short of disabling the fallback. The text is also what the model saw.
471. **A resumed turn re-runs STT when nothing was stored.** The fallback reuses the stored transcript on resume; when the first run died before the user row was written, the second run transcribes the audio again (one more request, possibly a different text). An identical file sent earlier in the same conversation shares its stored transcript.
472. **Format limits are the upstream's and mp3 only goes out.** Inbound voice notes are sent to the STT upstream under a file name chosen from the container magic (`ftyp` m4a, `OggS` ogg, `RIFF`..`WAVE` wav, `ID3` or an MPEG frame sync with layer bits other than `00` mp3, `fLaC` flac, EBML webm), else from the MIME (only extensions OpenAI lists: flac, m4a, mp3, mp4, mpeg, mpga, oga, ogg, wav, webm; never `.aac` or `.audio`). A raw ADTS AAC stream (frame sync with layer bits `00`, not an MP4 container) and any other format that matches neither is NOT sent: no request is made, the model reads `[Voice note k/N (<mime>)]: [unsupported audio format]` and the rest of the turn proceeds, so a client that sends bare ADTS gets no transcript until it wraps the audio in a supported container. Whether the upstream decodes what is sent is its business and a refusal is the fixed `audio transcription failed`. `KUBECLAW_STT_TIMEOUT_SECS` is both the bound on the whole loop and on each attempt, so a slow first attempt leaves no time for a retry; the transcript memo is per process and per turn, so when a failed turn is sent again, transcripts the failed attempt already obtained are paid for again (nothing is stored until the user row is). A note stored as `[unsupported audio format]` stays so: it is not re-transcribed if a later release accepts more formats. Speech output is `audio/mpeg` only (fixed `response_format`), so an adapter that wants Opus or WAV voice notes must convert. Only OpenAI-compatible servers work; there is no per-provider dialect.
473. **One hook's text covers every item it received.** Coverage is per item but a capability that received several audio items and answered one non-blank text covers all of them (the existing G5a limitation, `hooks::document_covered`), so the fallback does not transcribe the others. A capability that wants per-item coverage must return text for each.
474. **The channel protocol has no voice-note flag.** The `audio/mpeg` attachment of `kubeclaw/speak` arrives as an ordinary audio attachment; an adapter cannot present it as a push-to-talk voice bubble, and the user's inbound voice note is not marked as one either. Inbound audio is recognised by MIME only.
475. **Voice data leaves the cluster to the configured upstream.** The raw voice note (STT) and the model-chosen reply text (TTS) are sent to the catalog entry's host through the broker; with a hosted provider that is an external party. The model chooses the `kubeclaw/speak` text, so anything it can read can be sent to the speech provider; grant the tool accordingly.
476. **Each install's DNS ClusterRoles read every pod and Service in the cluster.** The `<ns>-restricted-dns` and `<ns>-broker-dns` ClusterRoles grant cluster-wide `list` and `watch` on pods, services, endpoints, namespaces and endpointslices (the resolvers serve the whole `cluster.local` zone), and `system:auth-delegator` is cluster-wide as well. Anyone who can run a pod as one of an install's DNS ServiceAccounts, for example a tenant's deployer who can create pods in that namespace, reads the pod specs (env literals included), Service names and topology of every other install; writes are blocked, reads are not, and untrusted tool pods of one install can also resolve another's Service and pod names. The per-install mitigation is single-namespace mode (it removes all five cluster-scoped objects); for mutually untrusted tenants it is the recommendation, not an option. The chart has no single-namespace switch (recorded, not built), and "the deployer of one install cannot act in another" holds for writes only.
477. **A hop silently changes what the model can see.** The turn decides which media to send from the PRIMARY's provider (a document the primary reads natively is not extracted by a hook). After a hop to a target whose provider cannot take it, a document becomes the text `[document omitted]` (every `openai_chat` target) and an image becomes `[image omitted]` (a provider declared `noimages`, of either kind), so the fallback answers without seeing it and nothing tells the user. Startup logs a WARN per fallback target that lacks images or documents the primary's provider has; there is no per-request refusal of the hop.
478. **A re-executed turn starts with fresh gateway budgets, and the workloads of the cut attempt lose their calls.** Every re-execution of a turn row under the same id (resume, scheduled `pre_input` re-run, young queued re-run) bumps the row's execution epoch, and a turn-mode delegation token of an earlier execution is refused at the gateway (`turn_ended`): a Job or capability pod that survived the restart and still calls the gateway with the token it was given gets 401s, and whatever it was doing is lost to the turn (the model was told the call "may or may not have completed"). The per-turn nested-call counter (`max_nested_calls_per_turn`) and the per-turn subagent slots live in the in-memory live-turn entry and start from zero at each re-execution, so one turn can spend up to `KUBECLAW_TURN_MAX_RESUMES + 1` times those caps (each execution is still bounded by them). The token's `epoch` claim is the execution epoch in turn mode; a token minted without one counts as epoch 0.
479. **The fallback transcript bypasses `on_turn_pre` text screening and carries no speaker; STT has no grant gate.** `on_turn_pre` hooks receive only the typed text of the message (empty, or a caption, for a voice note); the transcript is added afterwards as a separate user-role message `[Voice note k/N (<mime>)]: <text>` that no hook sees, so a moderation, DLP or injection-screening capability never sees the spoken words (a capability-produced transcript behaves the same). In a group conversation that line names no speaker, so a forwarded or another person's voice note reads as the current user's own words. Transcription needs no grant (`kubeclaw/speak` does): the `llm_turn` quota is the only rate limit on STT spend, and a named principal has none unless the operator set one (risk 469 for the budgets). When a capability also retains text for the same note and together with the transcript they exceed the 24000-character retained cap, the transcript part (appended last) can be cut or dropped from the stored text, and so from history and `read_attachment`; the model still saw it on the live turn.
480. **A `kubeclaw/speak` mp3 is lost when its turn resumes after a restart.** The synthesized file waits in the turn's in-memory attachment state until the reply is sent. If the coordinator restarts before the turn ends, the resumed turn does not have it (a resume loses seeded result attachments), while the stored tool row still reads `[user-facing attachment: audio/mpeg, n bytes]`, so the model may answer as if the user had heard it. Nothing re-synthesizes the audio or tells the model; it is the behaviour of any tool-returned attachment across a resume, made user-visible by voice.
481. **One operator can make themself an approver (RBAC review F2; decided 2026-12-06, O1: accepted, no alert, no four-eyes rule).** An operator holding `admin:access_grants`, `admin admin:approvals`, `admin:users` and `admin:roles` can create a second account, give it the tool grant and an `approvals_decide` grant on any user, log in as it and approve that user's calls. Every step is now an `authz_audit` row (F3); D7's "no operator can approve" holds only for operators without that combination. Alert on `approvals_decide` grant creation. Triage: `docs/reviews/2026-12-06-rbac-review-triage.md`.
482. **A password reset does not revoke API keys (F4; decided 2026-12-06, O2).** It ends the user's login sessions (migration `0105`); keys keep working until revoked, which is the operator action `api-key revoke-all --username U` (`DELETE /admin/users/:username/api-keys`). Incident procedure in INSTALL "Admin API keys".
483. **A delegate needs every grant the call needed (F6; decided 2026-12-06, O3).** The gate records the call's `invoke` resources (tool, agent profile, sandbox, credentials, volume classes) on the approval (migration `0106`); an approval written before it has no record and no delegate can decide it (its owner and the operator deny route still can). The record is not sent to clients.
484. **Grants outlive their grantor's rights (F10; decided 2026-12-06, O4).** A grant is inactive while its target is disabled. It does not depend on the grantor after creation; `GET /admin/access-grants` flags `grantor_qualifies` (filterable) so an operator can find grants whose creator lost the rights. No default expiry unless `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS` is set (standing decision).
485. **A tool-scoped API key reads, cancels and deletes every direct tool call of its user (F11; decided 2026-12-06, O5: unchanged).** The scope limits what the key starts, not what it sees.
486. **Delegated reads are audited (decided 2026-12-06, O6).** Every `/v1/delegated/*` GET writes one row per covered target (`delegated:<surface>`, via `delegate:<uuid>`) before returning data and fails with `500` if it cannot. Volume: one row per request and target; a polling dashboard adds rows (a stream is one request). A delegate's reads of a target appear in that target's audit, auditors' included.
487. **`admin:access_grants` holders learn usernames, status and the integration flag (F14).** The grant routes name users and answer `404` / `delegate_unavailable` / `delegate_is_integration`; documented in INSTALL "Admin permissions".
488. **The key model is `approvals` + `tools`; there is no `scopes` model (API review C-22; decided 2026-12-06).** A key is a full key of its user, an approvals key, or a tool-scoped key; a route outside a tool-scoped key's reach is `403 key_scope`. A finer model (per-route scopes, `403 insufficient_scope`) is not built, and neither is narrowing tool-scoped keys.
489. **No conditional writes, no limits view, no webhooks (API review F-07, F-12, F-05).** Every `PUT` is a full replace without `ETag`/`If-Match`, so two operators editing one document race; a caller cannot read its quota or budget remaining (`429 quota_exceeded` names no bucket); there is no callback when a run or approval changes, so clients poll or follow the run event streams.
490. **No conversation transcript over HTTP.** An operator or owner cannot read a conversation's messages through the API (a privacy position, not an oversight); the activity API shows live turns only (risk 390).
491. **The CLI verbs are not harmonised (API review C-29 to C-31; the owner did not choose a renaming).** `list`/`ls`, `delete`/`rm`/`remove`/`revoke`, `get`/`show`, `put`/`set`/`create`/`add` and `--principal`/`--user`/`--username` vary per noun; `/v1/approvals`, `/v1/usage`, `/v1/access-grants`, `/v1/activity/*` and `/v1/delegated/*` have no command. Commands of routes added or moved by the API programme exist.
492. **Discovery is not exhaustive (API review F-02).** `GET /v1/agent-profiles` lists only the registry tools of a profile (it contacts no capability, so a capability's tools are not enumerated) and `GET /v1/tools` does not list the credentials a tool uses.
493. **Small leniencies and listeners outside the API promise.** `subject.user` of a usage budget also accepts a user id; the blob listener's plain-text `408`/refusals and the gateway listener's `/healthz`/`/readyz` are not the JSON envelope; the probes `/healthz`, `/readyz` and `/metrics` are documented ("Probes and metrics" in `docs/ADMIN-API.md`) but are not part of the `/v1` promise (`docs/API-COMPATIBILITY.md`: only `/v1` is stable from 0.1.0; `/admin` may change between minor versions).
494. **Foreground tool Job cleanup relies on the TTL controller and has crash windows (tool-execution hardening C1).** A foreground Job has `ttlSecondsAfterFinished: 300` and a Secret owned by it; the coordinator's own delete is best-effort and there is no startup sweep (several replicas may run, so an unconditional sweep would delete a live Job). If the cluster's TTL-after-finished controller is off, a missed delete leaves the Job. A coordinator crash between the Job create and the Secret create leaves a pod waiting on the missing Secret mount until `activeDeadlineSeconds`. A Job stuck terminating is a cluster fault no sweep fixes. The workspace `sizeLimit` is attachments plus 1 MiB, so a tool that writes more there is evicted (INSTALL "Foreground tool Job cleanup").
495. **A run's nested calls are bounded by its `effective_tools`, which is a snapshot of exact names (tool-execution hardening C3).** On `/mcp`, a call made inside an agent run must be an element of the run's `effective_tools` (and of its API key's `tool_scope` when it has one); the reserved tool-call profile is exempt from the run check only. Residuals: (1) a profile that selects a capability's tool for nesting also makes it visible to the model in that run, there is no "callable but hidden" selection; (2) `effective_tools` is resolved when the run starts, so a tool a capability starts listing later is not callable by a run already in flight; (3) an existing profile that relied on a capability calling another capability through `/mcp` without selecting the callee now fails with `outside_run_scope` until it is edited (the profile `PUT` warns); (4) `KUBECLAW_GATEWAY_RUN_SCOPE=audit` is a migration aid that allows what enforce refuses and writes only an allow audit row, so leaving it on removes the bound; (5) ordinary turns (no agent run) are not scope-checked; (6) a key's tool scope bounds the nested calls of the run the key started, not of subagent runs that run starts; those are bounded by their own tools, which come from the parent's visible tools (a child run does not inherit `api_key_id`, because inheriting it would also extend the key holder's run visibility); (7) a refusal happens before the charge and publishes no activity row (INSTALL "Run scope on nested calls").
496. **A `via` can still fill its pool's share, and two vias can fill a pool (tool-execution hardening C4).** The gateway's route pools (`llm` 48, `mcp` 32, `mcp_nested` 16, `other` 16) each cap one `via` (16, 8, 8, 8); the broker's own reports have their own pools (`egress` 8 and `broker_jobs` 32, for the Job registry), each entered only after the caller's token verified, so a flood on the shared pre-auth pool (64) refuses neither. Pre-auth is still shared by every route except those two. One capability cannot take a whole pool, but with those defaults three vias fill `llm` and four fill `mcp` or `other` until their requests end, and every other caller's request is `429 concurrency_cap` meanwhile (not audited). A permit is held for the whole request: an LLM stream, or a callee call of up to the 133 s `/mcp` deadline (a nested approval prompt's wait is outside that deadline, bounded by the delegation token instead; risk 498). The pre-auth pool (64) is shared by every route and is held while a body is read (30 s deadline) and, on `/v1/service-token`, for the TokenReview wait until the caller is verified: a flood of slow bodies from many connections can fill it. Memory is bounded per pool, not per install: 48 LLM replies of up to 16 MiB each are 768 MiB. Also: pools and caps are per coordinator process, so with N replicas the effective limits are N x the settings. A chain can be cut at a nested hop: `mcp` (32) admits more entry hops than `mcp_nested` (16, 8 per `via`) can serve, so work done at depth 1 can end in 429 at depth 2. Beyond the LLM figure, pre-auth slots hold up to a 4 MiB body each (1024 slots, the maximum setting, are about 4 GiB) and an `/mcp` request keeps its body of up to 4 MiB for the whole request. The `other` pool mixes cheap and heavy routes (bulk Job output chunks of up to 4 MiB, the completion body, the token exchange, attachments), so two tools' slow uploads can fill it. A full pool or cap answers `429` before a scope refusal, and neither `429` is audited. Raising a pool needs more coordinator memory (INSTALL "Concurrency pools").
497. **Structured tool results are checked leniently, and annotations are not trusted (tool-execution hardening C5).** A tool whose listing carries an `outputSchema` but whose result has no `structuredContent` passes with one warning per tool (a server that never emits it is not broken by listing a schema); an `outputSchema` that does not compile, including one with an external `$ref`, is not enforced (warned once), and one over 64 KiB is dropped at the listing. Only a `structuredContent` that is present and invalid is refused, and then the whole result is the fixed error and the data is dropped. An `isError: true` result is never validated, so a `structuredContent` it carries is passed on unchecked. `structuredContent` that arrives with text blocks is not rendered a second time, so a server can show the model one thing in `content` and different data in `structuredContent`, which only `/mcp` callers and the schema check see. `title` and `annotations` are recorded in the admin tool surface and forwarded by `/mcp tools/list` as the server sent them; they are display hints from an untrusted server and no approval, parallelism or pin decision reads them. **Not built:** annotation-driven approval or parallelism (`readOnlyHint`, `destructiveHint`: a server can drop a hint, so a hint is no gate; spec C5-4), filtering of `structuredContent` by output rules (C6), and rendering `structuredContent` for a result that already has text.
498. **A nested approval holds the caller's request and a route permit for the whole wait, and a call from inside an agent run is still refused (tool-execution hardening C7).** A capability's gated `/mcp` call during a user's live Inbound turn prompts that user; the capability's HTTP request stays open until the user decides, the approval timeout passes or the turn ends, so it holds one route permit that long (the pool cap and the per-caller cap bound how many such waits one capability can park; a client with a shorter timeout abandons the call, which cancels the prompt). The wait is bounded by `min(approval timeout, delegation expiry - 10 s)` and a call with under 15 s of that left is refused `cannot_wait`, so a slow user can make a long-running composition fail rather than wait; several prompts of one turn queue on the turn's approval lock and a late one may get `cannot_wait`. Every nested approval is per call and per caller (the exact arguments digest, source `{"kind": "gateway", "capability", "caller"}`); no approve-always exists for it, so a capability that repeats a gated call prompts the user each time, and a quota unit and nested-budget unit are spent before the prompt and not refunded on a decline. A nested call made from inside an agent run (foreground run of a user's turn) is NOT prompted and stays refused as before: the run's approvals route to the root turn's gate through the run's own sink, and wiring the gateway into that path is not built. A capability can still cost the user attention: a turn shows at most 8 nested prompts (the 9th is refused `too_many_approvals` without a prompt) and an identical call the user declined or let expire is refused from a turn-scoped memory keyed by caller, tool and post-rewrite arguments, so only varying arguments (within the 8) can re-ask. The request deadline of 133 s does not bound the wait (it is stretched; the token does). Task mode, service mode and turns without a user are refused as before.
499. **Service-mode `/mcp` calls are now guarded, with a hop limit and a refused shortcut (tool-execution hardening C8; `docs/specs/2026-12-07-v2-tool-execution-hardening.md` C8, amending the mandatory-hook spec D9, 4.7 and 4.10).** An `on_tool_call` guard now judges a service-mode `/mcp tools/call` (a capability acting as itself, principal `svc:<capability>`, no channel, audited as `service:<capability>`): `all` guards always, `granted` guards only when `svc:<capability>` holds `invoke capability:<guard>` through a role binding (no channel ceiling applies). Existing `all` guards therefore start judging service workloads on upgrade, and a deny, a closed failure or an `ask` (refused: nobody to ask) now stops calls that used to pass. Remaining gaps: a capability's own guard never judges its own calls (the self-skip, so a guard's own service-mode calls are unguarded by itself); `on_tool_result` guards and `/v1/messages` never see a service call, and the nested result of a service call is filtered only by output rules flagged `apply_to_nested`; `ask` is refused, never prompted; the switch `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` reopens the whole hole (the coordinator logs a WARN at startup). Loop bound: every delegation handed to a guard's hook call carries a signed `guard_hops` (judged hops + 1), a call above `MAX_GUARD_HOPS` = 2 is refused `guard_chain_too_deep` before any guard runs, and a service-mode call from a capability that declares `on_tool_call` (any scope) and carries no `guard_hops` (its own persistent or exchanged service token) is refused `403 guard_hops_required`, so a guard's background calls with its own token stop working. The same refusal covers a task delegation fetched with a guard's own service token (task mode, depth 1, `capability:` via): its `/mcp` call from a capability that declares `on_tool_call` (any scope, granted guards included) with no `guard_hops` is refused `403 guard_hops_required` too, so a task delegation fetched with a guard's own service token (which copies the token's absent `guard_hops`) cannot restart the chain; a hook-derived task delegation carries hops and passes. Turn mode is not gated (it needs a live user turn). The bound covers calls made through delegations: a non-guard callee that ignores its handed delegation and calls `/mcp` with its own service token starts a fresh chain (only capabilities declaring `on_tool_call` are refused for that), so a loop through a cooperating non-guard callee is bounded only by quotas, permits and `budget_secs`. The hop limit also applies to turn-mode hook chains, counting from the first hook delegation (every hook kind's delegation carries hops). Fan-out: with N `all` guards that each call `/mcp`, one call can cause up to N + N(N-1) + N(N-1)^2 guard dials over the three hop levels; a 429 (quota or nested budget) on an inner call follows the guard's `on_error`.
500. **Gateway limiters and residual costs after the gaps programme (C10 and C11; `docs/specs/2026-12-10-v2-gateway-gaps.md`).** C10 and C11 closed G4 to G15 (cancel on turn end, cached and bounded `tools/list`, listing sweep, pinned pre-check, guard time in the deadline, listing identity, `notifications/cancelled`; provider server tools refused, audit rate limit, key and number scan, in-flight budget reservation, service-mode call window). What remains: (1) The new state is per replica and in memory, and a restart empties it: the in-flight registry (D7), the audit limiter (D9), the budget reservations (D11) and the service window (D12). With more than one coordinator replica each keeps its own, so a limit is per replica. (2) `tools/list` still does one registry read and one `policy.authorize` per declared callee (at most 32) on every call, uncharged; only the dials are cached. (3) The audit limiter covers refusal rows and the `/mcp` tool-exit rows, post-charge exits included (`deadline`, `timed_out`, `cancelled`, `client_cancelled`, `guard_refused`, ...), at one row per (code, via, principal, resource) per 60 s; the outcome metrics still count every exit. The key includes the tool name, so G8 is bounded, not closed. `policy.authorize` allow and deny rows, approval rows and audit-mode notes are not limited. A D8 400 writes no audit row: it shows only in `requests_total{outcome="invalid_request"}` and the logs. The security refusal codes (`invalid_token`, `principal_disabled`, `token_revoked`, `wrong_kind`, `outside_run_scope`, `outside_key_scope`, `invalid_workload_token`) are never limited. In the hit metrics a key or number hit counts under the rule's own action (D10), although the result is withheld. (4) D11 can refuse falsely under concurrency: it reserves the worst case (the larger output bound plus a bytes/4 input estimate), a long stream holds its reservation to its end, and the stale read of spent can over- or under-count by one call. An unpriced model reserves 0 cost (tokens are still reserved). (5) D5: a call whose guards leave less than 2 s ends with `CODE_DEADLINE` after the charge, so its quota unit and nested budget stay spent; several slow guards run one after another can exceed the single max-budget stretch. (6) D1: a cut stream counts as `ok` (its 200 head) in `kubeclaw_gateway_requests_total`; the cut itself shows only in `kubeclaw_gateway_stream_cuts_total`. (7) A caller that reuses an in-flight JSON-RPC id loses cancellation for the second call (D7). Behaviour changes: a `/v1/messages` or chat tool of a provider-executed or typed kind is refused 400 unless `KUBECLAW_GATEWAY_MESSAGES_SERVER_TOOLS` allows its prefix; a service-mode caller over `KUBECLAW_GATEWAY_MAX_SERVICE_CALLS_PER_MINUTE` (3000) gets 429 `service_budget_exceeded` (on `/mcp` too, as an HTTP 429 like `budget_exceeded`).
501. **Egress events are best-effort diagnostics, not a log of record (egress visibility E1; `docs/specs/2026-12-09-v2-egress-visibility.md` V2 to V6).** The broker reports only refusals and failures that wrote an audit line with a reason and a `host:port`; allowed requests, `/verify` denials and unaudited refusals are never reported. An event can be lost: the broker's queues are bounded (1024 attributed, 256 anonymous, oldest dropped) and it keeps no events across a restart or on shutdown; a batch the coordinator rejects for good (4xx) is dropped; ingest drops what exceeds 100 events per second per user (burst 500) or 200 per second without a user (burst 1000), counted only as a metric. Rows are capped, so a flood is summarised, not kept: past 50 distinct (entry, destination, reason) rows per job or turn, and past 10000 unattributed rows, events are added to one `*`/`other` row and the individual destinations are gone. Attribution can be missing or coarse: registering a tool Job is best effort (a failed write leaves its events unattributed), a warm sandbox call is not registered, a catalog token minted by the coordinator names the user only, and an event that arrives before its Job's row is stored under its workload id (counting toward the 10000) until the next event for that workload arrives after the row exists; if none does, those rows stay there until the 30-day sweep. Rate limits and pools are per coordinator replica. The broker folds identical attempts only when entry, destination, reason, workload, user and turn all match (capability tokens share one workload across users, so principal and turn are part of the key). Rows that share a scope, entry, destination and reason are merged, so the row keeps the first workload and the attribution columns of the first event. The route trusts the broker's report of `principal`, `turn` and `workload` for events whose workload is not a registered Job; a registered Job's user and turn win. Nothing here is a security control: the broker's refusal is, and its stderr line is the complete record. Rows and registrations are swept after `KUBECLAW_EGRESS_EVENT_RETENTION_DAYS` days (default 30; `0` keeps them). `GET /admin/egress-events` shows unattributed rows to any holder of `admin:audit`. A principal erase deletes the user's rows and later events for an erased user are dropped, so the stored events also lose what an erased user's tools tried to reach.
502. **The Cilium flow reader is a privileged-namespace root pod with the Hubble socket mounted from the host (egress visibility E3, `deploy/components/hubble-egress`; `docs/specs/2026-12-09-v2-egress-visibility.md` V11 to V13).** The opt-in component runs a DaemonSet on every node, including tainted ones, in the namespace `kubeclaw-flow-reader` labelled Pod Security `privileged` (a hostPath volume is refused by `baseline`). The pod runs as root, because the Hubble socket is `srw-rw---- root root`, and mounts ONLY `/var/run/cilium/hubble.sock` (hostPath `type: Socket`, read-only, at `/run/hubble/hubble.sock`). It deliberately does not mount the directory: `cilium.sock`, the Cilium agent's API (which can change policy and endpoints), lives beside it, and a read-only mount does not prevent connecting to a Unix socket. (An operator may instead point Cilium's `hubble.socketPath` at a dedicated directory.) Everything else is closed (read-only root filesystem, no privilege escalation, every capability dropped, seccomp `RuntimeDefault`, no host network, resource limits). A compromise of the reader image or process can read Hubble, which carries the metadata of every flow on the node, not only KubeClaw's (Hubble's API is read-only). Because the single-file mount pins the socket's inode, the reader exits non-zero after 60 s without a successful dial so the kubelet remounts the recreated socket. The reader's ServiceAccount holds `get` on pods in the KubeClaw namespace only (it can read any pod's spec and annotations there, environment values included) and posts as `source: cni` with a pod-bound token of audience `kubeclaw`: the coordinator trusts it for the `workload` of an event, so a compromised reader can tag any registered tool call with invented `network_policy` drops (it cannot attribute to a user, post broker events or post anything but `network_policy`). The namespace and RBAC are cluster-admin objects: the component is refused by `single-namespace` and by `admin-bootstrap.sh` (the least-privilege flow), and must never be in the deployer's set. Not covered: Cilium installs that put the socket elsewhere, Hubble relay mode, other CNIs. Drops are best-effort diagnostics like risk 501: counts are approximate (Hubble can repeat a SYN), with Cilium's service load balancing (kube-proxy replacement / socket LB) `dest` is the backend pod `ip:port` (DNAT precedes policy), with kube-proxy in iptables mode it can be the Service IP, a capability pod is attributed only if the operator labels it `kubeclaw.io/capability`, and a node posts at most 200 events per 10 s window.
503. **Side effects outside Postgres are not fenced (coordinator HA R2, R11; `docs/specs/2026-12-11-v2-coordinator-ha.md` section 6).** Every database write of a turn is fenced by its owner, but an owner whose heartbeat ages past 15 s while its lock and lease are still live is treated as dead and its turns are claimed; it can keep making side effects outside Postgres (a model call, a tool Job, an egress request, a frame already sent) until its next failed renewal, up to about 20 s, and a turn stops itself 40 s after its last confirmed lease renewal. A resumed turn can repeat a side effect. Operators with non-idempotent tools set `KUBECLAW_TURN_MAX_RESUMES=0` or a longer drain.
504. **Per-coordinator limits are N x (HA-D20).** The in-process limits (gateway pools and caps, the service-call window, audit and refusal limiters, token-exchange buckets, egress-event ingest limits, SSE and long-poll caps, blob semaphores, the model cooldown, the JWKS and delegation caches, the capability health breaker) are counted per coordinator; with N coordinators the effective limit is N times the setting and a caller can be limited differently by two coordinators. Operators who sized limits for one replica divide. Risks 111 and 500 are the same cause.
505. **A Postgres restart or failover costs every running turn one resume (HA-D25).** Every coordinator holds lock and LISTEN sessions the restart kills at once, and the loss of a lock session is fatal: every replica exits 70 within about 8 s. Two restarts plus one more cut exhaust the default `KUBECLAW_TURN_MAX_RESUMES` of 3. Nothing mitigates it; plan maintenance of an external Postgres like an outage of the coordinator tier.
506. **Node-loss detection is bounded below by about 25 s; a frozen process is usually taken over at the 15 s heartbeat window, with the 60 s lease as the worst case (HA-D3).** Server-side keepalives bound a lost node at about 25 s in every design.
507. **Forwarding adds a hop and a pod-to-pod dependency (HA-D11, HA-D24).** A gateway call or an activity call that reaches a coordinator other than the owner is forwarded over plain HTTP on the coordinator ports (listener TLS is refused in active mode), authenticated by the caller's own credential and routed by the header `x-kubeclaw-forward-to`, which is routing, not authentication. There is no mutual TLS between coordinators; the NetworkPolicy that limits who can reach the peer ports is the control, so a CNI that does not enforce NetworkPolicy leaves the ports open to the namespace, and a policy mistake shows as `turn_ended` for a share of calls (metric `kubeclaw_peer_reachable`).
508. **Cross-session ordering is by admission order only (HA-D9).** Two sessions of one channel instance on different coordinators have no ordering between their messages beyond the order the coordinators admitted them.
509. **The leader is a soft hot spot (HA-D7).** The gated duties (capability prober, reapers, sweeps, retention, Job adoption) run on one coordinator; a leader change pauses them for up to about 25 s. A paused ex-leader that thaws mid-pass can act for up to about 8 s while a new leader exists: harmless only because every leader duty is idempotent or guarded by a compare-and-set, and a pass re-verifies leadership before its side effects.
510. **A release with a migration is a short outage (HA-D6).** It is installed with a full stop (scale to 0, apply, scale up); a rolling update of it stalls with the new pod not Ready, by design. Migrations from 0113 on (several build indexes or rewrite rows) can take minutes on a large database. Nothing times a migration out: the early health listener answers `/healthz` 200 while it runs, so the startupProbe does not restart the pod, and `/readyz` shows `starting: migrating` and the log shows the progress until it ends.
511. **Activity detail is lost with its owner, and the unfiltered stream is local (HA-D14).** A coordinator that dies loses the buffers of its turns; `GET /v1/activity/events` without `turn` shows only the events of the coordinator that served it, with no merge across coordinators. Four smaller differences are in INSTALL ("What differs between coordinators"): ordering of ended entries, repeats across pages served by different coordinators, 404 for a parked background run on a coordinator that does not hold it, and live approval arguments fetched once per page.
512. **Usage budgets can overshoot across coordinators (HA-D20).** Gateway usage reservations are in memory per coordinator, so a budget can be overshot by the reservations in flight on the other coordinators, at most N - 1 coordinators' worth of concurrent worst-case estimates; the spend itself is in Postgres.
513. **The cascade is a trigger on every `task` status update (a).** Cancelling a parent's running children is done by the database trigger `task_parent_ended` (migration `0120`), which probes `task_parent_idx` once for every capability task that leaves `running`; it is the first UPDATE trigger on `task` and a new pattern, so every writer that ends a task (complete, cancel, timeout, erasure, delete) is covered by its own test. Conversation delete and principal erase lock running tasks parents-first (migration `0122`) so the trigger cannot form a cycle with them. Cost: one index probe per ending capability task.
514. **A running child survives manifest and ceiling changes (b).** Editing or removing a `uses.agents` entry (or its `tools` ceiling), a profile, or a user grant does not stop a capability-started run already in flight; its tools are fixed at start. Kill switches: cancel the run or the parent task, remove `uses.tasks`, disable the user.
515. **A child's result is readable only while the parent lives (c).** Once the parent task ends, its children are cancelled and the engine's task token is refused (`401 task_ended`), so a result the engine did not read before completing is lost to it; it stays on the child task row for administrators until retention prunes it (`result_source: "pruned"`). Mitigation: the engine reads every child result BEFORE completing the parent (capability author guide 5q).
516. **Reach: a capability-started run uses the profile's whole tool set (d).** The counterpart of risk 312 for background runs: listing a profile in `uses.agents` lets the capability run it, as the user, with task text of its own and for as long as the task lives, with the profile's tools narrowed only by the user's grants, the channel ceiling and the optional `tools` ceiling. The operator reviews the profile before listing it.
517. **A refused start after the quota check keeps the quota token spent (e).** The `agent_run` and `task_create` quota tokens are consumed before the start transaction, as on the API path; a refusal after them (a user cap, a database error) keeps the quota spent. A read-only pre-check of the parent (running, deadline floor, child cap, nested-call budget) runs BEFORE the tokens, so a refusal the parent's own state decides spends no quota; the transaction stays authoritative for a change after that read, spends nothing else and burns no idempotency key.
518. **A start can fail `database_busy` on a deadlock (f).** The start transaction takes locks in a fixed order, and conversation delete and principal erase lock running tasks parents-first (migration `0122`), which closes the known parent-end cycle; what remains is that the start maps any lock failure or deadlock to a `database_busy` answer. The start answers `503 database_busy` with `Retry-After: 1` and writes nothing, and the engine retries with the same key.
519. **The engine's own state decides cross-user safety (g).** KubeClaw pins identity from the verified token and the parent task row, but a ported engine that keeps a process-global delegation, run id or result cache can hand one user's data to another; this is the author's responsibility, and the porting checklist ("Porting an agent framework" in the capability author guide) is the mitigation.
520. **One opted-in capability can use all of a user's approval slots.** The per-user limits (`KUBECLAW_CAPABILITY_PARKED_PER_USER`, `KUBECLAW_CAPABILITY_PARKS_PER_HOUR`) are not per capability, so one opted-in capability's pending requests can crowd out a second capability's runs of the same user until they are decided or expire. The operator chooses which capabilities to opt in.
521. **A `Call` denial key is evaded by changing the arguments.** A denial of a call-keyed ask (a guard `ask`) is remembered for the parent task under the tool and the exact arguments, so a changed argument asks again; the hourly limit bounds how often the user is asked. A statically gated tool is keyed by tool, so one denial blocks that tool for every sibling for the parent task's life. A backlog or repeat refusal is remembered for the rest of the execution under the call's key, so a statically gated tool stays blocked for that execution even if a slot frees. Sibling-denial candidates are limited to the newest 200, so a Call-keyed denial can fall out after 200 newer denials of the same tool. This fails open beyond the cap. The memory also shortens, failing open the same way, when retention prunes resolved requests or ended child tasks, or when an erasure nulls `agent_run_id` on a request while the parent task lives: the denial is then forgotten and the user is asked again. An approved resumed call is not re-checked against sibling denials, though a changed arguments digest parks again.
522. **The run's model writes the rationale.** The capability's instructions drive the run's model, which writes the approval's rationale: it is untrusted display text, as for any run, and the decision stays with the user. The notice names the capability, never the parent's `external_id`. With `KUBECLAW_APPROVAL_NOTICE_ARGUMENTS=true` the notice also carries the call's arguments, and an independent engine steers that argument text inside a message kubeclaw authored and the user trusts as its own, so leave the setting off for deployments that opt a capability in.
523. **A lost park race spends one of the run's parks.** A park that loses the per-principal race is stored as a refused request, spends one of the run's 10 parks (`MAX_RUN_APPROVALS`) and delays the run by one claim poll; the cap bounds it.
524. **The pending counts include a request past its expiry.** A pending parked request past `expires_at` counts against the per-task and per-user limits until the agent pass sweeps it (fail closed); a `refused` request never counts toward the hour.
525. **`?wait=` is a one-second poll.** The gateway's transition-wait polls once a second, so a park decided within one poll interval is not seen as a transition (and a `waiting`, `running`, `waiting` order inside one window is missed); `GET` shows the current state.
526. **A refused request is operator-visible only.** An owner or delegate cannot see that a backlog or sibling refusal happened (`status=refused` and the by-id view are operators only); the model's transcript and the audit rows show it, and `pending_approval_id` is never set for such a park.
527. **An opted-in profile that lists `kubeclaw/sandbox_exec` can park on sandbox commands.** The operator reviews the profile before opting a capability in (risks 312 and 516 apply).
528. **A parent on the system API channel gets no channel notice.** The existing skip applies; the owner decides on `/v1/approvals` or in kc-approval-ui.
529. **Removing the opt-in does not stop runs in flight.** The flag is stored on the run at admission; a parked request outlives the manifest edit until it is decided or expires, as the tool ceiling does (risk 514).
530. **The release is a full stop.** Migrations `0121_capability_run_approvals.sql` and `0122_task_delete_lock_order.sql` (and the manifest key) make the capability run approvals release a full stop in active mode; roll every replica before setting `approvals: true`.
531. **One call at a time per task pod (task-scoped workspaces).** A task-scoped warm sandbox serves one call at once per pod, so a long call blocks the sibling background runs of its task for up to the call's timeout (at most 600 seconds); they are then refused `the sandbox is busy; try again`. An engine that needs parallel execution uses a non-warm sandbox without the task volume, or several sandboxes. A pool or a concurrent-exec option is not built.
532. **A cancel deletes the task pod (task-scoped workspaces).** Cancelling one call deletes the pod and ends every other call waiting on it; the next call starts a fresh pod (generation + 1) on the same volume, so a long-running sibling call is lost with a sibling's cancel. Follow-up, to build if engines report lost work: cancel only the exec.
533. **Processes never persist across calls (task-scoped workspaces).** Only files persist, and only on a task volume at `/work`; an engine that expects a background daemon in its sandbox does not work. The description says so (`Processes do not persist between calls; files in /work persist for this task.`).
534. **Task resources are erased up to about two minutes after the task ends (task-scoped workspaces).** The leader's warm sweep (30 s) stops the pod, the reap deletes it once no pod mounts the volume, then the volume sweep (60 s) erases the PVC after the class's `retain_seconds`. Until then the pod and volume count against the per-user and total caps. There is no `authz_audit` row for a task-end erasure: it is recorded by `kubeclaw_volume_deleted_total{class,reason="task_ended"}`, a log line and the stop reason on the row. Both sweeps are leader duties: with no leader nothing is erased. Admission of a model-started background run lists tools twice when a task-scoped sandbox or class exists, so its authorization audit rows appear twice.
535. **Holds depend on the job runner (task-scoped workspaces).** A hold is released only after the pod is confirmed gone. With no runner, or Kubernetes unreachable, holds and task volumes persist and keep counting and nothing is erased early; the backstop and the reap act once the pods are confirmed gone.
536. **A reap that cannot confirm the volume is free stalls (task-scoped workspaces).** When `pods_with_volume` returns an error, a stopping row that holds a volume stays `stopping` and the volume held, indefinitely; the failure is logged on each sweep and the rows stay visible in the caps. A reap of such a row also takes at least a second (two checks apart).
537. **The pod's volume is the only copy of its files (task-scoped workspaces).** An operator deleting the class's instances, a storage class without `reclaimPolicy: Delete` (the PV outlives the PVC) or a task that ends early loses or retains data as for any managed volume (risks 369 to 374 apply).
538. **Task volumes share the per-user volume caps (task-scoped workspaces).** A user with many concurrent engine tasks can exhaust `KUBECLAW_VOLUME_PER_PRINCIPAL`; the refusal is the existing quota message. There is no separate task-volume cap; INSTALL gives sizing guidance, and `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL` (default 4) bounds task pods separately.
539. **A task pod without a task volume loses its files (task-scoped workspaces).** The pod's own `/work` is lost at every idle reap, every cancel and every lifetime end; only a task volume at `/work` persists across them, and the description of such a sandbox says `Files in /work persist between calls in this task (up to <idle> idle, <lifetime> total); processes do not.`, which holds only between calls of one pod's life.
540. **A model-started background child gets its own scope (task-scoped workspaces).** A child started with `start_agent` and `background` under an engine run is its own task, with its own pod and volume, not the engine's workspace; only capability child runs share their parent task's workspace.
541. **`volume in use by sandbox <name>` names a sandbox (task-scoped workspaces).** When another sandbox's pod holds a volume the call needs, the refusal shows that sandbox's registered name; the holder is always a sandbox of the same user, conversation and task, so the name is not another user's.
542. **An older replica does not understand the task scope (task-scoped workspaces).** Migration `0123_task_workspaces.sql` changes the keys of `warm_sandbox`, `warm_sandbox_scope` and `managed_volume`, so the release is a full stop in active (HA) mode; roll every replica before registering a `task` volume class or a `warm.scope: task` sandbox. An older replica would treat a task row as a conversation row.
543. **A drain, a failover or a lease self-stop cuts a minutes-long call (long-running tools).** The capability may have finished the work. The call is dropped (the capability is sent `notifications/cancelled` and the session `DELETE`) and the resumed turn or run is told the call may or may not have completed. Engines key side effects on an idempotency key (`kubeclaw/tool_use_id` identifies the model's call), or use a start-and-poll handle for work longer than the drain window (`KUBECLAW_COORDINATOR_DRAIN_SECONDS`, 120 s by default in active mode).
544. **A long call holds its permits for its whole life (long-running tools).** A nested gateway call holds one `/mcp` in-flight slot for up to the tool's timeout plus 13 s, and a call from a run holds one of the run's inner-call permits (`KUBECLAW_TURN_TOOL_CONCURRENCY`) while the turn or run waits. A deployment that raises `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS` and runs many long nested calls can exhaust the gateway pool; no new limiter was added.
545. **Progress is best effort (long-running tools).** One write per call every 10 s, one note per run (parallel calls overwrite one another), 200 characters, background runs only, and a message still held when a call ends is lost. It is a hint shown in the run view and the task, not a status, and it never extends a timeout. The note is text the capability authored (control characters removed, 200 characters), shown by every task view, so a parent model that lists tasks can read it. Progress bytes do not count toward the 1 MiB response limit; they have a 4 MiB budget per call, after which further notifications are ignored and counted `dropped`.
546. **An in-line background tool is outside the background job cap (long-running tools).** A registry tool that declares `background` and runs in-line in a background run is not counted against `KUBECLAW_BACKGROUND_JOBS_MAX`; its only limit is the run's inner-call permit. A graceful drain deletes the Job and loses its work; a hard kill of the coordinator leaves the Job to its own deadline while a resumed run may start another, so two Jobs can overlap for a while. No sweep exists for that case. A background registry tool that only appears in a model-started background run's own task scope is not offered in-line, and neither is one that declares `volumes`. In-line tools never run in parallel with other calls of one model reply.
547. **Satellites keep their own limits (long-running tools).** The broker cuts an upstream that sends no data for 60 s (progress notifications count as data); the reference auth proxy's `PROXY_TIMEOUT_SECS` (default 120) is an idle limit; the capability conformance kit's own client waits 120 s for a request, so it cannot exercise a declared long tool; and a capability that calls the gateway must wait at least the tool's timeout plus 13 s itself.
548. **A nested call's delegation never outlives its caller's (long-running tools).** A nested callee's child delegation (`mint_child`) lives only as long as the token of the call that reached it, so an extended nested call can outlive it and the callee's own gateway calls then fail with 401 for the rest of the call.
549. **Raising `KUBECLAW_AGENT_MAX_ITERATIONS` raises the most model calls one run can make (long-running tools).** Cost stays bounded by the token budgets, the usage budgets and the run deadline. A stored profile above a lowered ceiling is clamped when the run executes (one WARN per execution) and shows `effective_max_iterations`; conversation turns keep their limit of 25.
550. **A scope covers the calls of a task's runs, not everything the engagement's software does (task target scopes).** A capability's own pod, a model turn on the capability's task and the coordinator's own provider calls are not attributable to a task and are not scoped. A capability tool that a scoped run's profile names exactly is an exit the run's model can pick: it makes its own network calls from the capability's pod, unscoped (risk 599). An engine that needs its own pod's traffic confined must do it with its own network policy.
551. **A Host entry without `credential_ref` is not scope enforced (task target scopes).** Such an entry verifies no token, so a scoped task can reach it like any workload (the workload can omit the header). Give every Host entry a credential, or accept those entries as open to every workload.
552. **A name target admits whatever its name resolves to (task target scopes).** Past the broker's internal-address deny-list, whoever controls the DNS of an in-scope name controls where it points. A `cidr` target is the tighter statement.
553. **Path rules match the serialised path only (task target scopes).** Not the query, headers or body: a query-borne method override, a `;` matrix parameter and double-decoding upstreams other than `%25` are not covered, and the hygiene check does not refuse control characters, non-ASCII bytes or overlong UTF-8. A rule that matters should deny by method and prefix. Dynamic-service rows have no catalog rules.
554. **Allowed requests are audited in the broker's stderr only (task target scopes).** Every line of a scoped token's request carries `scope_root`, but only refusals reach the store as egress events. A refusal carries no path, because a path can hold a secret, so a rule is debugged by `rule=` and the operator's own catalog.
555. **A scope binds runs started after it is set and the tasks they create (task target scopes).** Tasks the capability's own turns created earlier stay unscoped and are not scoped retroactively, so an engagement that began before the first scoped start has unscoped tasks beside the scoped ones.
556. **A scope is set once and shared by all runs of the capability task (task target scopes).** A mistake is fixed by ending the task and starting a new one. A scope cannot be added after an unscoped run (`target_scope_too_late`), so a capability that wants scoped runs must send the scope on its first background start, or its `uses.agents` entry must be `scoped: true`.
557. **A scoped token's oversize or lookup failure refuses the call (task target scopes).** A call is never made unscoped instead. A deployment with many large service descriptors per user may see `mint_oversize` refusals in scoped runs, and a database fault shows as `lookup_failed` refusals until it clears.
558. **A scoped run cannot use a shared warm sandbox, and cannot use a profile pod unless per-task network policies are on (task target scopes).** With `KUBECLAW_TASK_NETWORK_POLICIES` off (the default), a tool or sandbox that needs an operator egress profile pod is refused in a scoped run. With it on, profile pods are allowed with a per-task policy (risks 559 to 562). Whatever the gate says, a conversation-scoped warm sandbox of network `profile` is refused in both states. It is refused permanently, because its pod is shared with other work and cannot carry one task's scope. Task-scoped warm sandboxes are the supported form. Only sandboxes on the broker network (`network` other than `profile`) and tools without a profile run in a scoped run with the gate off.
559. **With per-task network policies on, the coordinator account can create and delete every NetworkPolicy of its namespace (task target scopes).** RBAC cannot narrow `create` by object name, so the component `deploy/components/task-network-policies` (Role `kubeclaw-coordinator-task-network-policies`: `networkpolicies` `get`, `list`, `create`, `delete`) lets a compromised coordinator write a policy that opens any workload pod, or delete the policies that confine them. The `kc-task-*` restriction is in the coordinator's code only. The optional reference admission policy `deploy/reference/task-network-policy-admission.yaml` limits the account to `kc-task-*` names and a fixed shape, but not to the CIDRs and ports inside an `ipBlock` (nor the ports of the DNS policy). Install the component only where per-task policies are wanted.
560. **The cluster's CNI must enforce `ipBlock` egress with `except` and `endPort`, or a per-task policy is advisory (task target scopes).** A CNI that ignores `except` leaves a profile pod's own traffic unconfined to the scope (it widens into the deny ranges), and one that ignores `endPort` widens or narrows the ports; a CNI without `ipBlock` support fails closed (the pod keeps the broker only). The broker still enforces its side, and the pod keeps the base policy. The operator runs the canary of INSTALL "Per-task network policies" once per cluster. Operator profile policies must select only `kubeclaw.io/egress-profile`; a policy on the workload label alone would widen scoped pods.
561. **Per-task policies have limits (task target scopes).** TCP only (no UDP or ICMP to the targets, and a `ping: true` profile gets no ICMP allowance); IPv4 and IPv6 ranges but no host names at layer 3 (a `host` target gives the pod nothing; a host-only scope with a `dns: cluster` profile still gets cluster DNS); no change of ports or CIDRs after the scope is set; the allowances of the operator's profile policy do not apply to a scoped pod, and what a scope may name at layer 3 is bounded by `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` (default: nothing) and the deny list, not by the profile (risk 599); a deny range equal to or containing a target refuses it, and a scoped warm pod that a later call reuses never re-runs the deny, allow-list and ensure checks (the sweep stops its row when it deletes the policy of a running root); a policy edited in place is not noticed until its hash changes.
562. **A per-task policy may outlive its engagement, and a replacement leaves a gap (task target scopes).** A policy outlives its engagement, normally by no more than one sweep interval (30 s; a failed delete or a leader change delays it), and is harmless, because no pod carries the label. With the gate turned off the sweep does nothing and the policies of ended engagements persist (inert) until the gate is turned on again or they are deleted by hand. A replacement (a changed scope or deny list) is delete then create, so a running pod has the broker and `restricted-dns` only for a moment, and during a rolling restart with a changed deny list replicas with the old and new configuration may replace a policy back and forth until the rollout ends. A missing policy is always fail-safe, never fail-open.
563. **Schemas outside the validated subset are not validated, and large arguments skip pattern checks (security fixes).** Recursive and self-referencing schemas, schemas with lookaround, backreference or word-boundary patterns, a counted repetition above 100, more than 16 patterns, `unevaluated*`, remote or anchored references and schemas over the limits are accepted and not checked (a single `pattern` keyword the engine refuses is left out on its own, only outside `not`, `oneOf`, an `if` condition and `contains`, and the rest of the schema is still checked, reason `pattern_dropped`; a refused `patternProperties` key still leaves the schema unchecked): a capability's arguments or structured output for such a tool are unvalidated, so a model's bad arguments reach the capability and a capability's off-schema output reaches the model. For a capability schema that holds any pattern, a value over 4 KiB serialised is not validated either (padding an argument skips the pattern checks; an operator's registry schema is always validated in full): the bound keeps one validation near 0.35 s of CPU at worst, it does not remove the cost. A capability that relies on the platform's checks for larger arguments must validate its own. Output-schema checking is an integrity aid, not a security boundary.
564. **Hook context framing is advisory (security fixes).** The frame is text in a user-role message; a model can still follow instructions inside a retrieved chunk or an attachment, and can repeat the per-piece marker (it is random so content cannot close the frame, not secret from the model). A resumed turn runs its hooks again and the frame carries a new marker. Approvals, grants and output rules are the controls; the frame lowers the rate.
565. **Speaker labels are text (security fixes).** A participant can write `[from "alice"]: ...` inside a message; the labels of unlinked senders are adapter-attested (`unverified #<tag>`, the tag salted per conversation, so a phone number can still be checked against it by someone who knows the conversation); senders on channels with weak identity are not told apart from attested ones; compaction summaries may drop attribution; rows of a sender whose identity link was removed before an erase are not found by the erase and keep their sender; a conversation whose history shows one sender, a direct message or a channel where one person speaks, is not labelled until a second sender appears or someone other than the owner speaks in an owned conversation (then the whole history is labelled); a row written by the system (no principal, no adapter identity) does not count as a sender, and neither does a past message from an anonymous sender with no adapter identity, written before the upgrade, which is stored like a system row, so its text reaches a single-sender turn unlabelled; an identity-only row from before the tie still counts as the verified principal (a reused identity before the link, say), and after the tie a reused identity is a separate sender; the rows of an erased sender carry one fixed marker in place of their identity, so they count as one more sender and read `unverified unknown`; labels do not stop a model from following a member's text. Tool grants and approvals remain per acting principal. Identity-less anonymous senders are one sender, `unverified unknown`, so they no longer sit unlabelled in a linked user's history; rows of that kind written before the upgrade stay uncounted; the effect of a compaction switching labels off no longer occurs (the senders of the summarised rows are read, risk 593), but a summary may still drop attribution inside its own text, although the summariser is told to write another participant's words with their sender and never as the user's standing request.
566. **An owner can approve a link_device they should not (security fixes).** The approval shows the identity, but a user who approves an identity they do not control links it, and a poisoned retrieved chunk inside a direct inbound turn can still make the model ask. The redeeming device's consent is the second factor. A handle with non-ASCII or over-long text cannot be linked through the model at all (the call is refused); it is linked by the normal flow or the admin command.
567. **Channel OIDC override residuals (security fixes).** Group memberships written under the install issuer by an override abused before this change cannot be told apart and are not purged; an override to an identity provider the operator trusts can mint principals where registration is open; a stored override that was valid before the upgrade and now names an install issuer, another instance's issuer or an issuer the shape rules refuse rejects that instance's tokens until it is changed; a legacy override equal to the install issuer purges the install issuer's memberships when it is cleared or deleted (they are rebuilt at the next install login); a login in flight while an override is changed can write memberships after the purge, which the next change removes; a re-send with `groups: true` keeps the memberships an earlier override wrote; an override nobody touches after the upgrade stops conferring groups at once, and each user's memberships from it (with the role bindings that rode on them, and any registration policy that read them) are removed at that user's next message, so an operator who needs the groups must re-send the override with `groups: true` right after the upgrade.
568. **An operator cannot decide or cancel a `link_device` approval (security fixes).** Operators on the admin listener (including the parked-request route) are refused both approve and deny for a `kubeclaw/link_device` approval, so a suspicious request cannot be cancelled by an operator; the owner can decline it and it expires on its own. An owner with no interactive session cannot link a device through the model (the link flow by hand is unchanged).
569. **A signed webhook delivery accepted before the upgrade can be presented once more in another letter case (security fixes).** The replay record is now keyed on the decoded signature; a record written under the old spelling does not match a differently cased replay, for up to twice the largest `max_skew_secs` (about 1,800 s) after the upgrade, after which the delivery is stale.
570. **Pod binding of unscoped Job tokens defaults to `audit` (token binding).** Under `audit` a `broker-job` token presented from another pod is accepted and counted (`kubeclaw_broker_pod_binding_total{outcome="mismatch"}`), because a wrong `enforce` on a network that rewrites source addresses would stop every tool call. Scoped tokens are always bound. A scoped task's pod is only given scoped tokens, but an unscoped Job token of the same user that leaks to it (for example left on a shared or principal volume), or to any other pod, works there under the default `audit` until `enforce`: under the default an unscoped Job token replayed from another pod is accepted (counted and logged). Switch to `enforce` once the counter is clean.
571. **Scoped tasks fail closed where the broker cannot see pod addresses (token binding).** A masquerading CNI, a mesh sidecar or a host-network client makes `peer` differ from the registered address (or absent): every call of a scoped task is refused `peer_mismatch`, and there is no setting that relaxes it. Only the pod's primary `status.podIP` is recorded, so a dual-stack pod's egress from the other address family is refused the same way. Visible on `kubeclaw_broker_pod_binding_total{outcome}` and in the one-time start-up and first-refusal log lines.
572. **Envoy-plane tunnels are not cut when their Job ends (token binding).** On the Rust plane an open pipe is re-checked every 10 s. On the Envoy plane an established tunnel keeps flowing until its idle timeout or the upstream closes; new requests are refused at once. Binding limits who can open a new one, and target scope requires `enforce`-grade binding for scoped tokens. A request already in flight is not cut on either plane.
573. **Job tokens minted before the upgrade stay valid until their `exp` (token binding).** They have no `jid`, so they are accepted as legacy `broker` tokens (counted in `kubeclaw_broker_legacy_job_token_total`) with no registry and no binding, up to the Job's timeout plus 15 s (foreground) or its deadline plus 60 s (background, up to 7 days and 60 s). Cancel running background tasks at the upgrade to avoid it. The broker's rule counts any `broker` token whose workload is a UUID, so an operator-minted token with a UUID workload, or the token of a channel instance whose id parses as a UUID, is counted the same way (a count only).
574. **Revocation is not instant, and the registry is a dependency of every Job request (token binding).** A Job's token works for up to 10 s after its Job ends (the cache time) and, if the coordinator is unreachable, up to the grace (60 s by default, at most 900 s) after the last live answer. A coordinator stop longer than the grace cuts the egress of running Jobs, by design. The first request of a Job may be refused `peer_unregistered` with `Retry-After: 1` if it arrives before the pod's address is recorded; on the Envoy plane that wait can use up to 1.5 s of Envoy's 2 s ext_authz budget, and an overrun is Envoy's own `403` without `Retry-After`.
575. **Two short-lived bearer tokens stay unbound (token binding).** The per-call user-credential token (120 s, every service the capability declares, held by the capability) and the capability identity token (60 s) are not call-bound or pod-bound. Narrowing the user-credential token to the services a call needs is a later change. A delegation is not pod-bound either: the gateway route through the broker (`kubeclaw-gateway`, an entry without `credential_ref`) verifies no broker token, so a Job's delegation copied to another pod is accepted there while its call is in flight (a foreground Job) or its task is running (a background Job, up to its deadline), whatever `KUBECLAW_BROKER_POD_BINDING` says.
576. **A task budget can be overshot by the calls in flight (task budgets).** The check reads a counter before a call and reserves nothing, so every call in flight across all coordinator replicas (including run compaction and final report calls) can finish after the ceiling is crossed, each up to its own output limit. The ceiling is a stop, not an exact cap.
577. **The task counter measures less than the bill (task budgets).** Cache reads count at full weight (a token ceiling is reached sooner than cost suggests), an unpriced model adds 0 to the cost counter, a call with no usage block adds nothing, and a counter write that fails is only logged and counted (`kubeclaw_task_budget_record_failures_total`), so the counter can lag.
578. **A task budget bounds only calls made with tokens of the tree (task budgets).** A capability's own service token (workload-identity exchange or an admin-minted one) and the service tokens of guards and hooks carry no `tree`; calls made with them are bounded by the user, group and channel budgets only. A capability that chooses to use one escapes the ceiling: the budget guards against its own loop bugs, not against the capability.
579. **A task created inside a tree starts its own budget (task budgets).** A capability task created by a capability while inside a budgeted tree has an independent ceiling (its manifest ceiling narrowed by its own metadata); the running-task limit and the user, group and channel budgets bound the total.
580. **Budgeted trees fail closed on a store error (task budgets).** If the root row cannot be read, model calls of that tree are refused (`503 task_spend_unavailable`, retry after 1 s); user, group and channel budgets still fail open and trees without a budget are untouched. A stored background run whose scope-and-budget read fails ends `failed` with the existing text `the subagent could not be run`, budgeted or not.
581. **A raised per-user running-task limit raises the load one user can create (task budgets).** `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL` up to 500 lets one user hold many tasks, Jobs and runs at once, and replicas given different values refuse the same user inconsistently; the global caps (`KUBECLAW_AGENT_MAX_BACKGROUND`, `KUBECLAW_BACKGROUND_JOBS_MAX`) still bound the install.
582. **A cancel notice is delivered at least once, is retried for 24 hours and is then given up (guard coverage).** There is no notice id, so a capability can see the same notice again (after a leader change, or after it answered a notice late) and dedupes on `external_id` and `status`. A capability that is down for more than 24 hours after the end of its task never learns and sees the late completion as `409`; the row is closed and counted `expired`. The pauses are 5 seconds, doubling to 10 minutes, so a notice that never succeeds is tried up to about 150 times. Notices are sent 10 per sweep tick (about 5 seconds) across all capabilities, oldest due first, so a capability with many due rows can delay another capability's fresh notice.
583. **A disabled user's task is still notified (guard coverage).** The notice concerns the capability's own task, and its identity token is claim-free and audience-bound, so a capability learns that a task of a disabled user ended; an erased user's rows are skipped (no identity token is minted for them and the row is closed `skipped`).
584. **Without a keyring no guard hook runs and no cancel notice is sent, silently (guard coverage).** A coordinator built without a keyring lists no capability tool, runs no guard and notifies no capability; the sweep still expires old rows and counts them. The shipped coordinator cannot start without `KUBECLAW_KEYRING_PATH`, so production always has one; there is no startup refusal for a coordinator embedded without one (a follow-up for the maintainer).
585. **A `granted` guard does not judge runs on channels whose ceiling lacks its grant (guard coverage).** A guard registered with the default scope judges only a principal that holds `invoke capability:<guard>` under the channel ceiling. The API channel is the common case: its ceiling is the role bound to `kubeclaw-api`, which carries the grant only if the operator added it. `scope: "all"` judges every run and needs `admin:roles`. A guard with `scope: "own_runs"` is not mandatory and judges less than a `granted` one: only the inner calls of runs its own capability started, under the same grant and ceiling (risk 614).
586. **Nested `/mcp` results are guarded with limits in user, task and service mode (guard coverage).** Every `on_tool_result` guard in scope judges the result of a nested `tools/call` before the calling capability receives it (`docs/specs/2026-12-29-v2-nested-result-guards.md`); what stays open is a residual. A capability's own guard never judges the result of its own call (risk 499; use a separate guard capability), `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` leaves service-mode results unguarded as it leaves service-mode calls, a guard's notice on a nested result is dropped and counted because a nested result has no user turn to carry it, and a closed guard that is down withholds every nested result it would judge (risk 613). Output rules reach a nested result only when the rule sets `apply_to_nested: true` (default false). This extends risk 499 (service mode); the native loop (a model turn, a subagent run, a run a capability started) is not affected.
587. **`kubeclaw/tasks_allowed: true` is a hint (task state and visibility).** Creation can still be refused (the user's quota, the running-task cap, an anonymous user), and a capability may start work on the hint that no task will ever track. The key is absent where the flag is not decided: hooks, nested calls and upstream targets.
588. **A capability can extend its task repeatedly (task state and visibility).** There is no rate limit on `POST /v1/tasks/<external_id>/extend` (its audit row is written at most once per task per minute by an in-memory limiter, so up to one row per minute per task for seven days, and a restart resets it): a task can be extended up to seven days from its creation, and keeps its running slot of the user's cap, its target scope and its volumes for that long. The bound is the existing seven-day check and the user's running-task cap.
589. **The nested-call cap is read from the manifest on every call (task state and visibility).** A lowered `uses.nested_calls_per_task` refuses a running task's further calls at once, and each call and each background start costs one more indexed read. A coordinator that predates the member reads the manifest as declaring nothing until it is upgraded, and refuses a manifest that carries it.
590. **The progress note and the tree show capability-written text to operators (task state and visibility).** The note is at most 200 characters and is not scrubbed beyond the existing length and character rule; clients must render it as text, never as markup or a command.
591. **The read of a task reports an overdue running task as `timed_out` before the sweep writes it (task state and visibility).** `ended_at` is `null` until then, and an admin view of the same row still says `running` until the sweep.
592. **An operator who grants `secret:user` to a weakly authenticated channel lets its adapter replace a linked user's stored key (secret channel gate).** On a `none` or `adapter_attested` instance whose capped ceiling holds `invoke secret:user`, `/secret` is honoured for the identity the adapter asserts, so a compromised adapter, or one that takes the identity from its caller, can store its own key as a linked user's key for any service they have, and that user's calls on every channel then use it. The default is off; granting it is the operator's acceptance, as for self-erasure on these channels (risk 424). The same grant also opens the `kubeclaw/service_add` and `kubeclaw/service_remove` tools on that instance: without it they are refused there, with it the adapter can also remove a linked user's services and stored keys and re-add a service of the same name that points elsewhere. A ceiling that already holds `secret:*` in both roles enables it with no change.
593. **Labels count conservatively, and the count is cached per coordinator (speaker labels and summaries).** Identity-less anonymous senders collapse into one `unverified unknown`; a person who unlinks or rotates a device key keeps a second label and the "several participants" line in a direct conversation; a conversation holding a marker row is not self-erasable through the direct-conversation and channel paths; the cache of summarised senders (at most 512 entries keyed by conversation and summary point, one conversation may hold several, worst case about 50 MB per coordinator) can keep labels on after an erase or an unlink until its entry is evicted or the coordinator restarts; the fences cover tool results only, and the layout is tested with a scripted model, not a real one.
594. **The Envoy plane has no per-source connection limit and no request timeout (broker resilience).** One pod can still hold the 1 024 shared downstream connections or fill the 8 MiB buffer filter, and a slow upload is bounded only by `stream_idle_timeout` (300 s). HCM `request_headers_timeout` (10 s) and a 60 s idle timeout on a connection with no active stream (CONNECT tunnels, WebSockets and streamed responses are active streams and unaffected) are the only new bounds, and a pod that keeps renewing its connections can still hold the shared 1 024; HCM `request_timeout` is left out until it is shown not to cut CONNECT, upgraded or streamed responses. Stock Envoy offers no per-source limit; a separate listener per workload class would be a follow-up design.
595. **The Rust plane's budget bounds memory, not fairness across colluding holders (broker resilience).** The 192 MiB body budget is shared; one identity holds at most 32 MiB, so four or more distinct identities (or one shared capability identity's tenants, which share that identity's 32 MiB) can still use all of it and make body-bearing calls answer 503. Tokenless catalog entries (the `kubeclaw-gateway` passthrough) are shared per (entry, peer address), so one pod exhausts only its own share; a pod that uses many entries holds one share per entry, bounded by the global budget. The 4096 connection cap bounds file descriptors and memory; one peer address may hold at most 512 of the slots, so one pod with no token cannot fill it, but eight pods, or pods sharing one source address behind a node-level SNAT, renewing their connections every 10 s still can, which blocks new proxy connections but neither the health port nor established tunnels. A `503` on a POST is retried only by clients that retry.
596. **The broker memory limit is a judgement (broker resilience).** 256Mi requested and 1Gi limit were chosen from the budget (192 MiB), the connection estimate (about 300 MB at the cap, each connection buffering up to a 64 KiB request head) and runtime; no production load was measured. The budget counts declared bytes; a chunked body may hold about twice its size while it grows and a body-position credential briefly holds a second copy, so a full budget can use roughly 2 x 192 MiB. Under load beyond the estimate the broker can be killed at 1 GiB instead of pressuring its node, which drops every tunnel. The kubelet may still evict a pod that exceeds its request first under node pressure.
597. **Cheap unauthenticated work remains on the edges (broker resilience).** The gateway's registry and report routes verify an ed25519 token before any permit, so unauthenticated callers can run unbounded concurrent verifications (CPU only, no body is read). On the broker, `/verify/:entry_id` authenticates on its headers and reads its body (at most 2 MiB) only afterwards, under the body budget, so an unauthenticated caller has no body read; a header-position secret is held in memory while its request's body arrives, for at most 60 s (authenticated callers only). A first-pass `Allow` of a dynamic request costs a second DNS resolve and secret read.
598. **A rewriting guard is not judged by itself, and the digest is unkeyed (guard rewrites).** After one guard rewrites, only the other guards judge the rewritten arguments, so a rewriting guard that produces arguments it would itself deny is not caught, and a guard that was not called on the first pass (not authorized, or out of scope) is not called on the second. A peer guard with `on_error: open` that fails or times out on the second pass contributes nothing and writes no row, the same as on the first pass. The `call_rewritten_digest` audit row carries the first 16 hex characters of an unkeyed SHA-256, so a reader of the audit can confirm a guess of low-entropy rewritten arguments; a keyed digest with the keyring is the follow-up if that matters. A failed digest insert is logged and the call proceeds.
599. **Naming a capability tool exactly in a scoped profile, and listing a range in the allow-list, are the operator's acceptances (scoped egress bound).** A capability tool named in the `tools` of a profile used by scoped runs makes its network calls from the capability's pod with the capability's own broker token, outside the run's scope; the run's model can call it with any destination it accepts. A range in `KUBECLAW_TASK_NETWORK_POLICY_ALLOW_CIDRS` lets any capability whose `uses.agents` lists a profile tool start runs whose pod has direct TCP, outside the broker and its audit, to every address of the range that is not denied, on any port the scope names. Cheap checks: list the narrowest ranges, name only the capability tools an engagement needs, keep egress profiles' own policies narrow (they no longer apply to the scoped pod), and watch `target_denied` and `target_scope_invalid`. A replica with a different list may delete or recreate a policy for a moment (a rolling restart; change the list with the coordinators stopped).
600. **The schedule cap is a constant and counts rows (schedule controls).** 32 active schedules per user across conversations, and 32 per (anonymous principal, channel instance) shared by every anonymous sender on that instance, so one anonymous sender can fill the others' room until a schedule is cancelled. The value is fixed in the code. Schedules above it keep running. A refused creation has spent its `schedule_create` token. The count reads the principal's schedule rows, and cancelled and failed rows are kept, so the read grows with them. The model cannot list schedules of another conversation, so the refusal may ask it to cancel what it cannot see.
601. **The creation note is best-effort (schedule controls).** It is sent with the End of a completed turn and kept in the memory of the process that runs the turn. A turn that fails, is cancelled or times out sends no note; a coordinator crash before the End loses it; an End left for a later resume (a draining process, or a crash before the End) goes out without it; and a resumed turn whose End was routed sends nothing more. The line holds the id, the trigger and the count, and a validated cron expression is the only model-written part; reply guards do not see it. A user who is not told can read the schedule in `kubeclaw/list_schedules` or the admin API.
602. **The frame and the offer rule narrow, they do not remove, the model-written prompt (schedule controls).** A fired prompt is still text the model wrote earlier, under whatever it had read, and it runs with the creator's grants (risk 2); the frame is text a model may still follow. A scheduled turn cannot reschedule itself and a follow-up cannot arrange its own recheck; the cost is that a legitimate polling pattern has to be a cron schedule made from a chat. A failed read of a follow-up's depth refuses starts (it counts as the deepest). A refused tool Job start writes no audit row, so only the tool event and the model-facing error show it.
603. **A capability list reads all of a capability's rows (task listing).** A capability's tasks are never deleted and no index orders them by creation time, so a page reads the capability's rows through the unique `task_source_capability_external_id_idx` index (its prefix is `source, capability`) and sorts the newest `limit + 1`. The recorded query plan is a bitmap index scan on the `(source, capability)` prefix, every page reads all of the capability's rows, and the sort is a bounded top-N. That is cheap for thousands of rows and grows linearly with a capability that has very many (hundreds of thousands); the cost is per request, bounded by the route concurrency cap, and there is no `total`, no offset and no per-capability list rate. The expected per-capability counts are not measured; revisit with measurements and add an index (a migration) if a deployment shows the cost. A deployment that lists often should keep its capability's task count in check through retention.
604. **Lists show moving state and unverified text (task listing).** A list is not a snapshot: a task can change status between pages, and an overdue running task reads `timed_out` on the capability's own read and list but `running` with a past deadline on the admin list (the UI marks it overdue). The admin routes have no concurrency pool, only the operator-only grant, a 30 s request timeout and the UI's polling bounds (a visible tab: 10 s list, 5 s detail, back off to 60 s after three failures). The admin list still shows the scrubbed row of an erased user (labelled in the UI). Progress notes, descriptions, previews and reason codes are text a capability, a tool, the model or a user wrote: the UI shows them as text with control and bidirectional characters replaced and clamps them; the CLI prints JSON, in which control characters are escaped but bidirectional characters are not.
605. **Capability-written notices are unreviewed and the model never sees them (capability notices).** A direct notice is text the capability chose, at a time it chose, with no turn that triggered it. It does not pass through `on_turn_reply` or any guard (the carve-out of hook notices extends to this source), and the model never sees it, so it cannot launder an instruction into context but a user can be phished or spammed by it, and a reply the user types to it reaches a model that has no context for it. The controls are the three locks, the `<capability>: ` prefix, the 500 character cap, the 20 per hour budget, the 90 day expiry and `/notices off`.
606. **A user can be talked into turning notices on (capability notices).** The grant is a chat command only the user can send, but a model, a tool result or another person can ask the user to send it, as they can for `/secret`. The reply states what was granted, where, until when and how to stop. A grant needs the operator's opt-in and the user's scope, so the exposure is limited to capabilities the operator installed for that user.
607. **A revoke or an expiry does not stop everything at once (capability notices).** One delivery already past the worker's grant check can follow a revoke (no lock is held on the grant). Expiry is silent: the user gets no message and the capability learns only from a `404` that is also what a revoke and a deleted destination look like. A grant whose destination channel instance was deleted stays until it expires or the user turns it off. Grants are in the database and come back with a restored dump.
608. **A capability learns who granted it, and direct and hook notices share one budget (capability notices).** A capability that knows a user's principal id (it receives it in identity tokens) can find out whether that user granted it by sending: `202` or `429` means yes, the empty `404` means no, expired, revoked or out of scope. That is the consent signal itself and no other user data is returned. A capability's direct sends consume the same 20 per hour that its hook notices use, so a flood of one starves the other for that user. The empty `404` is byte-identical for every cause, but the causes cost different numbers of queries, so response timing can differ.
609. **A capability can end its own tasks at will and each one costs the user a model turn (capability self-cancel).** A capability with `uses.tasks` can cancel every running task it has, and each self-cancel with a live conversation queues one follow-up turn that spends one `llm_turn` of the user's quota and one model call. The bounds are the user's running-task cap (a task can be cancelled once), the `llm_turn` quota and budgets (a refused turn defers the row and the row is given up on after 24 hours), and the fact that the capability could already do the same by completing with `isError: true`. An operator removes the capability or its `uses.tasks`.
610. **A capability's reason reaches the model (capability self-cancel).** The reason is up to 200 characters of text the capability chose, and it is untrusted: it is filtered by the output rules when stored and shown to the `on_tool_result` guards at delivery, and the model reads it framed as tool output. A deployment with no matching rule and no guard shows the model the raw text, and a model can be talked into acting on it as it can on a task result. The core line and the header are not affected by the reason. The reason is stored in clear on the task row until the principal or conversation erase scrubs it.
611. **Every cancel is now an event, so a notifier sees more traffic and the volume is not opt-out (task cancel events).** A capability that declares `on_task_complete` receives an event for every cancelled task of every user that holds its grant: user and operator cancels, the sweeps, a conversation delete, and starts refused at creation (a user at its running-task limit, or an anonymous sender in a public channel, produces one per refused start; the start routes are rate limited as before). Each is an outbox row per declaring capability, held until delivered or given up after 24 hours. The bounds are the grant, the existing task limits and rate limits, the 8-row batch per tick and the 24-hour give-up; an operator removes the hook declaration or the grant.
612. **A notifier that reads only that an event arrived can announce a cancelled task as done (task cancel events).** The payload says `status` `cancelled` and carries `end_reason` and `actor`, and the guide's outline checks `status`, but a notifier written against the three-status contract, or copied from an older outline, treats every event as a completion. The reference capability records the new members and the conformance sample is a completion, so neither catches it. A cancel is also news about what a user or an operator did (`actor`, `end_reason` `conversation_deleted`), sent to every authorized notifier.
613. **A result guard adds a hop, a failure mode and a copy of the result to every nested call (nested result guards).** Every nested call with a guard in scope waits for the guards, up to the longest `budget_secs` (the request deadline is stretched by twice that so a slow callee still leaves them their time); a closed guard that is down, or over its budget, withholds every nested result it would judge; and a guard that opted in with `include_content` receives a copy of the result, `structuredContent` included, so an `all` guard reads every capability's nested results, service mode included. A guard's own `/mcp` calls are bounded by the hop limit, and a capability that declares `on_tool_result` must call through the delegation it was handed (`guard_hops_required`), which a capability outside this repository that used its own token must change. With `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` own-task delegations are not gated by `guard_hops` (as before this change), so only the per-task nested-call budget bounds a guard chain.
614. **An unreadable stored scope withholds every call and result of its guard phase, and an `own_runs` guard sees only its own runs (hook scope own_runs).** A guard whose stored `hook_config` scope is not understood (an unknown value, a non-string, `own_runs` on `on_turn_pre` or `on_turn_reply`, a guard entry or a whole `hook_config` that is not an object) is never called and fails closed whatever its `on_error` says: every tool call of its phase is refused, every tool result withheld, every turn refused or every reply withheld, for every principal, until the row is replaced (a PUT cannot create one, so only a seeded or hand-edited row can). Replacing or deleting it needs `admin:roles`, because it may have been an `all` guard. An `own_runs` guard is called only for the inner calls of runs its own capability started, so it cannot be an engine's defence for nested `/mcp` calls, ordinary turns or runs the model started; those need a `granted` or `all` guard in a separate capability (risk 499). Not built: a repair command, and a startup check of stored scopes (the error line on each evaluation is the signal).
615. **A guard that inferred a nested call from `capability` now misreads native results (tool result ids).** Until now only a nested `/mcp` result carried `capability` and `raw_tool`; a guard written against that may treat every capability result of a turn as nested. The schema description, the guide and the CHANGELOG say `turn_kind: "gateway"` is the only mark of a nested result. A strict validator that refused the members outside `gateway` refuses native results until it takes the new schema; a closed guard then withholds every capability result. Cheap check: validate the guard's parser against the published schema.
616. **The round-trip limit End names tasks from a read made as the turn ends (round-trip limit).** A task that ends between the read and the user reading the message is named as still running; a task whose result was already delivered is not named although the turn started it; and the read misses nothing that the turn started, but a read error falls back to the no-task text with a `warn` line. The message is advice, not a record: the task views are the record.
617. **A guard parser of the previous schema refuses every result, and the flag is a status, not a guarantee (tool result filtered flag).** `filtered` is a required member of a closed schema: a guard that validates its input against the previous schema, or parses it into a type that refuses unknown members, fails on every `on_tool_result` request until it takes the new schema, and under `on_error: "closed"` that withholds every tool result. The flag says only what the operator's rules did: `false` does not mean the text is the tool's own output (a guard may have replaced it, and a nested result is filtered only by rules flagged `apply_to_nested`), and a `true` on a nested result tells the caller that some rule matched, which the markers and the fixed withheld text mostly showed already; it never says which rule. Cheap check: validate the guard's parser against the published schema.
618. **Exported bytes are never seen by output rules or guards, only their metadata (run file export).** A file a sandbox call writes under `/work/out` goes from the pod to the bucket without passing through a tool result, so the tool output rules (risk 398) and the `on_tool_result` guards judge only the metadata line the model receives, never the content. A guard cannot veto an export's content, only react to its line; the users and operators who read the file see unfiltered bytes. This is the main accepted risk of the feature.
619. **A file retrieval token is a bearer credential valid for weeks (run file export).** It lives 30 days plus the retention window from the moment it is minted and is revoked only by state read on every use: disabling the capability's service principal, rotating its service token (the epoch), deleting the capability or removing `uses.exports` from its live manifest. Rotating the signing keys does not revoke it, because retired keys keep verifying what they signed. A leaked token reads one anchor's exports of one capability until then.
620. **A file that is not exported is deleted by the next call's clear (run file export).** A file over a cap, one whose transfer failed or one beyond the 64 per call is removed before the next command in the sandbox, so a model that ignores the note loses it, and a program that expected `/work/out` to persist between calls breaks. The result names each refused file (files beyond the per-call limits are only counted) and says they will be deleted.
621. **A move lengthens the call's claim and can stall a shared pod for minutes (run file export).** The call holds its pod while its files move, and a call waiting on that pod waits for the move beyond its own busy-wait budget and timeout, up to the move's limit of about ten minutes. A live turn behind a large export on a shared conversation pod can therefore stall; task-scoped pods and a larger `limits.work_mib` do not remove this.
622. **Exports depend on an object store the project does not ship (run file export).** Its durability (Garage's fsync defaults are off), its TLS and its backups are the operator's. A store that loses an object leaves a `ready` row whose read fails; a store that is down notes `export storage is unavailable` on every call that would have exported and answers reads `502`.
623. **Streaming hundreds of mebibytes through `pods/exec` loads the API server (run file export).** Every file is read through the exec stream, at most four transfers at once per coordinator replica and 64 files and about ten minutes per call. Many large exports at once raise API server and coordinator load; the caps bound a single call, not the install's concurrency.
624. **An operator with `read admin:exports` reads users' files (run file export).** The resource is one of those that see every user's data, with the audit row of each read (no path, which is user content). Grant it as narrowly as `admin:conversations`.
625. **Export reads have no quota bucket (run file export).** Concurrency is bounded only by the read permits (8 per coordinator replica, 2 per capability or user, a full pool is `429` with `Retry-After: 1`), and every read writes one audit row, so a reader can generate audit rows and bucket egress at the permit rate.
626. **The install-wide storage cap can be overshot by in-flight reservations (run file export).** A file reserves its bytes (counted with the files still uploading) against the file, anchor, user and install caps when it starts moving, under advisory locks of its anchor and its user only; reservations of different users take no common lock, so concurrent ones can both pass the install check and the total can exceed `KUBECLAW_EXPORT_TOTAL_MAX_BYTES` by what is in flight.
627. **Changing the bucket or the prefix orphans the existing objects (run file export).** Rows keep their object keys, so after a change reads and the sweep fail for them. The operator must copy the objects to the new place first or accept the loss and delete the old ones with the store's own tools.
628. **The export client trusts the operating system's certificate store (run file export).** So a private authority in the coordinator image can validate an in-cluster store; every other coordinator client stays on the built-in public roots only. A certificate authority added to the image therefore also validates the bucket endpoint.
629. **A narrowed or removed egress profile binding does not stop pods already running (egress profile reload).** Running Jobs keep their label and pod changes to their deadline, and an idle warm profile pod keeps its posture until its next claim or reap. Instant revocation is the operator's NetworkPolicy (the CNI applies it live) or cancelling the task. A call approved earlier under a profile that required approval and re-admitted after the reload (a parked call that resumes) is not asked again when the reload changes that profile's pod settings but keeps `requires_approval`: the approval's recorded reason names only the egress profile gate, not its posture, and the call then runs under the new posture. A call still waiting for its approval in the same turn is refused once at spawn when a reload changed the gate in any way since its admission.
630. **Replicas apply a changed profiles file at different moments (egress profile reload).** Each pod sees the ConfigMap after its own kubelet refresh plus up to 10 s; meanwhile a call may resolve under either version and a warm profile pod may be replaced by whichever replica reads first. A file that is invalid keeps running replicas on the last valid version but makes a newly started replica fail startup. A `subPath` mount never reloads.
631. **Every image listed in a binding gets the profile (egress profile reload).** An old digest left in `images` after a rollout keeps its raw network access; the reminder INFO line and the profile summary lines show it. Tags in `images` carry the existing tag-immutability risk per entry.
632. **Grants bound to a service principal after a token exists reach that token (service-token escalation guard).** Minting or rotating a capability's service token, and setting its `workload`, are refused unless the actor's grants dominate those `svc:<capability>` holds at that moment. A service token is checked by its epoch and authorized against the principal's current grants, and binding a role to the principal does not bump the epoch, so a token minted (or a ServiceAccount named by `workload`) while the principal held fewer grants gains every grant bound later, by whoever binds it. An actor holding only `admin:capabilities` can therefore mint a long-lived token for a capability with no grants and gain what a security admin binds to it afterwards. Operator rule: bind the capability's grants before minting its token; after widening its grants, rotate the token as an operator who holds them (which revokes every earlier token; a `workload` capability re-exchanges after the rotate), and keep `admin:capabilities` to operators trusted with what its principals may later hold.
633. **A task-call grant reaches every running task of its capability, for every user, and spends those users' start quotas (task-bound direct tool calls).** `invoke task_call:<capability>` cannot be narrowed to one engagement, and `task_call:*` is every capability. Its holder (with the integration flag) can bind calls to any running task of that capability, move a profile tool pod onto that task's per-task NetworkPolicy, and spend the task user's API cap and `agent_run` and `task_create` quotas, blocking that user's own API runs until the calls end; tokens spent on a start that loses a race after the check (the task stops or the caller's running cap fills) are not refunded. A call bound to a task before the capability set its target scope keeps that task from being scoped (`target_scope_too_late`) while the call's run row exists. Mitigated: nothing grants it by default, it is under the `kubeclaw-api` ceiling and the role dominance guard, another user's task needs the integration flag, only running capability tasks are bindable, and every decision is audited.
634. **The caller decides the approvals of a bound call, never the task's user (task-bound direct tool calls).** An approval-gated tool in a call bound to another user's task parks for the integration user, who may approve it; the task's user is not asked and is not told. The tool grants, credentials and guards are the integration user's, so this is the integration's own act under its own grants, but it is done in the task user's engagement.
635. **Revoking the grant or the integration flag does not stop running bound calls (task-bound direct tool calls).** Both are checked when a call starts, like every start grant; a call already bound runs to its end (at most the task's deadline). Cancel the calls (`kubeclaw-admin agent-run cancel`) or the task to stop them at once.
636. **The per-subject API cap can be exceeded by concurrent starts through different callers (task-bound direct tool calls).** A bound call's cap is counted for its subject under the CALLER's start lock, so starts for one subject by different key users can each see the same count; the excess is at most the number of concurrent starts. The running-task and global caps are exact.
637. **The `tool_invocation` quota and the running-task cap of a bound call stay the caller's (task-bound direct tool calls).** One integration user's calls for all its subjects share its `tool_invocation` quota and its `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL` (default 20), so one busy subject can use up the integration's share; moving them would need a second principal through every dispatch site. Raise the running-task cap for a busy integration user.

### From the registration policy, `docs/specs/2026-10-27-v2-registration-policy.md`

Accepted risks:

- The audit limiter (one row per code, subject and `via` per 60 s) is per process and in memory, so its counts are approximate; the coordinator is single-replica.
- The gate is evaluated only at self-registration. There is no continuous authorisation: leaving an IdP group does not disable an existing account.
- An IdP that omits `email_verified` refuses everyone once `allowed_email_domains` is set; use groups there.
- The pending cap's advisory lock serialises approval-mode first sign-ins (acceptable at expected sign-up rates).
- The policy is read before the advisory lock, so a registration in flight during a concurrent PUT can apply the previous policy's cap once.
- `created_at` is NULL for users that pre-date migration 0056; `since`/`until` (cycle D) exclude them.
- Rejecting a pending user (`disable`) does not fire `on_principal_disabled`; a later `enable` fires `on_principal_enabled`.
- A deleted or unreadable policy row makes first sign-ins fail closed (`identity_unavailable`) until it is restored.
- `registration set` is a full-document replace, so omitting `--allowed-group` silently clears the gate.

Deferred (one line each):

- Bulk disable of users.
- Per-instance or per-issuer registration policy.
- A configurable groups claim.
- Approval notifications (cycle 3 of the programme builds notifications).
- The audit limiter is per process (a shared limiter would need external state).
- Policy read before the advisory lock (see above); moving the read under the lock would close it.

### From attachment handles, `docs/specs/2026-10-28-v2-attachment-handles.md`

Accepted risks:

- Group exposure: handles resolve conversation-wide, so every participant's capability can fetch any attachment of the conversation; the audit row records the sending message id.
- A document read by `read_attachment` is re-sent on every model iteration of its turn (the per-iteration re-send), bounded by the 4-read cap and the shared native document budget; nothing is persisted.
- A 12 hex handle collision between two files of one conversation fails closed with `ambiguous_handle`.
- The 5 MiB cap and no range support stand until cycle 4.
- Gateway downloads are unhooked (`on_tool_result` and guard hooks do not see them); the audit row is the only record.
- A service-mode token cannot fetch (`no_conversation`).
- Both built-ins are offered in every conversation to a principal granted them, which adds tool-list noise.
- The route skips the nested-call budget; the `attachment_fetch` quota bucket is the bound (none seeded).
- Outbound files are addressable by handle (they have no stored name).
- A database error while resolving a handle returns 500 without a deny audit row (it is not a refusal; the coordinator logs it).
- An older coordinator reads a manifest with `uses.attachments` as declaring nothing, so register such manifests only after every coordinator is upgraded.

### From the task completion hook, `docs/specs/2026-10-28-v2-task-complete-hook.md`

Accepted risks and follow-ups:

- No principal-to-channel routing: a user cannot be notified on their other chat channels. The hook reaches a notifier capability written outside the platform and, since `docs/specs/2026-10-30-v2-hook-notices.md`, its `_meta["kubeclaw/notice"]` reaches the conversation the task was started in. Since `docs/specs/2026-12-27-v2-capability-notices.md` a capability that a user switched on themselves (`/notices on <capability>`) can also send that user a notice with `POST /v1/notices`, to the one conversation the user chose; there is still no routing from a user to any other channel.
- A cancel is sent to a notifier as an event with `status` `cancelled`, `end_reason` and `actor` (`docs/specs/2026-12-29-v2-task-cancel-events.md`); a notifier written for three statuses must read `status` (risk 612), and an erased user's cancel is not sent.
- Follow-up, relaxing D4 for self-notification: a user cannot email themselves from an unverified channel, because the hook token withholds `email` there.
- Delivered and given-up `task_event_outbox` rows are kept with no pruning job (shared with the lifecycle outbox).
- The allow audit line is repeated once per attempt by the policy check.
- `description`, `progress_note` and `result` are untrusted text from a model or a capability.
- Snapshot recipients: a capability registered before a task ends gets its event; one registered after does not.
- The sweeper's timeout statement joins `capability_manifest` on `hooks`; add a GIN index on `hooks` if the table grows.
- Transient internal errors during delivery count as failed attempts (`internal_error`) and wait for the 24-hour `max_age`; identity mint errors (including `identity_too_large`) also retry rather than give up.

### From hook notices, `docs/specs/2026-10-30-v2-hook-notices.md`

Accepted risks and follow-ups:

- Same conversation only; principal-to-channel routing is a separate product decision. The exception is a direct notice, which goes only to the conversation the user chose when they switched notices on.
- A notice from an `on_tool_result` mid-flight at cancel or timeout is lost; a crash before Step 10 loses that turn's buffered notices.
- At-least-once delivery: a crash between send and `sent_at` can repeat a notice; without adapter `acks` the 256-frame sink buffer can drop the oldest frames.
- A notice may interleave with a following turn; it has its own `turn_id`.
- The 20-per-hour limit is per (principal, capability), not configurable; a skipped duplicate does not count.
- Notices bypass `on_turn_reply` (D14); gap 6 must honour the carve-out.
- Plain text only; no severity, structure, links or attachments.
- An `isError` `on_task_complete` result that is retried while its capability is over the limit writes a `notice_rate_limited` audit row on every retry (a refused notice inserts no row, so the dedupe key cannot suppress the repeat).
- The delivery worker's task is not stopped on graceful shutdown (as with the service-notice worker); a pass cut short leaves its row unsent and it is redelivered.

### From task progress notes and output spill, `docs/specs/2026-10-30-v2-task-progress-and-output.md`

Accepted risks and follow-ups:

- No partial results: progress is one 200-character note; nothing streams to the channel.
- Guards do not see the output: `kubeclaw.on_tool_result` guards run on the raw Job result, not the preview or the file; a guard can only suppress the whole output by withholding or replacing the result. Do not enable `reporting` for a tool whose output a policy capability must review. `on_task_complete` sees only the result text.
- Chunk bytes live in Postgres: worst case `KUBECLAW_BACKGROUND_JOBS_MAX` x cap staged (1 GiB at defaults), plus finished outputs awaiting delivery; there is no global staged cap.
- Finish memory is two to three times the cap per finish, with two output permits (192 MiB at the default cap, 384 MiB at 64 MiB).
- Orphan reclaim: the blob of a cancelled, erased, guard-suppressed or never-delivered output is reclaimed after the 1 hour grace by the hourly retention pass (`feat/retention`) or a later adapter blob upload, whichever comes first.
- Delivery failures lose the file for the user, not for the conversation: after the flip the blob is bound (the handle works) even if the channel never got the ref.
- Text only, one output per task; binary output is not supported.
- `self` is a reserved capability task external id; a capability task already stored with it loses its `complete` / `delegation` routes (none known).
- An over-cap log now reports the real exit code instead of a fixed one.
- An output-changed race on delivery can re-run the `on_tool_result` guard under a new turn id and queue a second hook notice.
- When a Job result already has 10 attachment blocks plus the output ref, the model text still describes the dropped block as a user-facing attachment.
- Staged chunks and the cancelled-output clear depend on the sweeper tick; there is no age-based backstop if the sweeper is down (bounded by the cap and the sweeper's own timeout step).
- `graceful_shutdown::restarting_the_broker_terminates_the_old_pod_promptly` (8 s budget) fails whenever channel-matrix is running: the broker drains in-flight HTTP exchanges for up to `DRAIN_DEADLINE` (20 s), and channel-matrix's 30 s `/sync` long-poll to conduit is almost always one of them (measured 9.6-21.5 s with it, 2.1-2.4 s with it scaled to 0, 2026-11-06). Either the broker should sever idle long-polls on SIGTERM or the test should stop the long-poll first. Observed again in the gap 5b and gap 6 gates (22 s); in the gap 6 gate it passed on the --resume rerun, consistent with the drain only stalling when a /sync poll is in flight. In the gap 7 gate it failed on both attempts (21.9 s) and passed 2/2 with channel-matrix scaled to 0 (2026-11-08); the cheap fix is for the test to scale channel-matrix to 0 before restarting the broker. **Fixed 2026-11-29:** the broker test now scales channel-matrix to 0 (pod gone) for the restart and restores it afterwards (`MatrixPaused`); measured 1.1 s on 3/3 runs with the adapter live beforehand. The broker's 20 s drain of long-polls on a real rollout is unchanged and remains by design.

### From task join, `docs/specs/2026-10-30-v2-task-join.md`

Accepted risks and follow-ups:

- The start-text sentence is unconditional: a principal without the `kubeclaw/join_tasks` grant still reads it, and the tool is then not offered.
- A stale per-row batch can still refuse, undeliver or defer a row that was grouped after the batch was read; each such outcome mirrors what the group pass would do and `lease_delivery` (`group_id IS NULL`) guarantees it never starts a competing turn.
- One `llm_turn` per group: a 20-member group spends one turn but the model reads up to 64 000 characters; operators cannot cap the group size below 20.
- Output refs beyond the tenth distinct one of a group are not on the End (still bound to the message and addressable by handle); a member's preview gets only what its result text leaves of its cap, so a long result can leave a short or empty preview.
- A model that joins late (after results were delivered) gets a refusal and cannot recover those tasks into a group; there is no regroup.
- Only the first result of a group carries the group header; if its guard withholds the result the header still prefixes the withheld text.
- A member that outlives `wait_until` delivers alone and the model sees two replies; there is no second group for it.
- No metric or admin view of open groups beyond the `group` key on tasks; an admin cannot cancel or end a group as a unit (cancel its members).
- The group is persisted as the parallel-tool-call shape (one assistant row, one Tool row per result), not one Tool row with N blocks, because `context::render` assumes one `tool_result` per Tool row (plan ruling 1).
- `kubeclaw/join_tasks` consumes a `tool_invocation` quota token like every built-in and passes the `on_tool_call` guard, which cannot rewrite it.
- Two delivery workers racing for one ready group can both defer it (the loser's defer_group moves next_attempt_at before the winner's lease CAS), delaying it one backoff and counting one attempt; no double delivery. Unreachable with the required single coordinator replica.
- A group follow-up that is retried (AlreadyHandled / Err after the guard ran) can queue an on_tool_result hook notice again on each retry (new turn id); a group multiplies the exposure of the single-task path's behaviour.
- A member whose stored result content is gone makes every group follow-up fail; the group is given up after 50 attempts or 24 h from ready_at, each attempt spending one llm_turn quota token.
- Closed `task_group` rows (delivered, undeliverable, refused, empty) are never purged; each keeps its `conversation_ref` copy until its conversation is deleted or its principal erased. A join racing a principal being disabled can still create a group, which the next delivery tick refuses.
- Neither the join-order lock (`join_group` locks members `ORDER BY id`) nor the principal-erase conversation lock has a concurrent deadlock test; both follow the documented order conversation -> task_group -> task.

### From the small interface items, `docs/specs/2026-10-29-v2-small-interface-items.md`

Accepted risks and follow-ups:

- The large upload check (is a `by_handle` capability registered) is global, so an accepted upload can fail at turn time for one user; the blob is reclaimed by the age-based sweep. No upload quota exists (risk 84): enabling the tier raises storage exposure.
- A large body is one buffered request; each large upload costs about 2-3x its body at worst (buffer growth plus the copy made when storing). Memory bound 16 x 5 MiB + 2 x 64 MiB (plus growth), and a slow client can hold one of the 2 large-upload permits for up to the 120 second timeout. Reads of a blob above 5 MiB load it whole: at most 4 run at once (one semaphore shared by `GET /v1/blobs/:sha` and the gateway fetch, `503 too many concurrent large downloads`), each holding its whole blob (up to 64 MiB) until the body is sent.
- A reply cut off at the output limit has the marker stored in history and replayed to the model; a model may imitate it.
- A 12-hex handle prefix that matches both a stored and a pending attachment serves the stored one (48-bit collision, accepted).
- The pending registry is in memory (single replica, like the live-turn set); a restart ends the turn anyway.
- A cut tool-call block whose JSON happens to parse is indistinguishable from a whole one: the turn drops every tool call of a `max_tokens` response instead.
- `consumed` covers every item the hook received (the same limitation as text coverage). A per-index consume is a follow-up.
- `OUTPUT_LIMIT_TRUNCATIONS` (`crates/coordinator/src/turn/mod.rs`) is an in-process counter exposed as `kubeclaw_turn_output_truncated_total` on the opt-in metrics listener (INSTALL "Metrics"; risk 316). The warn log also records a truncation.
- A `ping` event between a cut tool block's stop and the `message_delta` is treated as a stream error (spec 5.3, pinned by a test), so a truncation becomes the pre-cycle generic error in that rare interleaving.

---

### From the tool-call guard, `docs/specs/2026-10-30-v2-tool-call-guard.md`

Shipped: the `kubeclaw.on_tool_call` hook (both spellings), a guard that sees every tool call's validated arguments after schema validation and before the egress gate and approval prompt, and may deny or rewrite them (65,536-byte rewrite ceiling, re-validated, builtins not rewritable); `closed` by default; `guard:<cap>` audit rows `call_denied`, `call_rewritten`, `call_guard_failed`, `call_ambiguous`. Accepted limits:

- It also runs on user-mode `/mcp` capability tool calls (`turn_kind: "gateway"`, delivered by the mandatory-hook-coverage cycle); service-mode `/mcp` calls are guarded as well since tool-execution hardening C8 (risk 499).
- A rewrite is audited even if a later gate (approval, egress) refuses the call.
- Approval's own argument ceiling (`KUBECLAW_APPROVAL_MAX_ARGS_BYTES`, default 4,000 bytes) is independent: a large rewrite of a gated tool is refused with the existing "too large to review" text.
- A guard adds up to the largest guard budget to every tool call it guards.
- A capability whose input schema does not compile has its arguments, and rewrites, unvalidated.

Follow-up: the guard path re-loads capability manifests from the store on every tool call (final-review finding); caching or sharing one load per call would trim the latency.

### From mandatory hook coverage, `docs/specs/2026-10-30-v2-mandatory-hook-coverage.md`

Shipped: `hook_config.<guard>.scope: "granted" | "all"` (later also `"own_runs"`, which is not mandatory and needs no `admin:roles`; see the hook scope `own_runs` status row and risk 614) on `on_turn_pre`, `on_tool_result`, `on_turn_reply` and `on_tool_call`. `all` runs the guard for every principal (ceiling ignored, anonymous and unverified-channel senders included) with the guarded principal's identity token and, only if the guard declares `uses`, a service delegation as `svc:<capability>` (`turn/delegation.rs::service_delegation`); never user credentials (`400 mandatory_guard_user_credentials`). Setting, changing or removing an `all` hook, or replacing or deleting a capability that has one, needs `admin:roles` as well as `admin:capabilities` (`403 escalation_refused`). `on_tool_call` also runs on user-mode `/mcp` capability tool calls (`GuardEnv`/`GuardSubject` in `turn/hooks.rs`, `gateway/mcp.rs::run_mcp_guards`). No migration.

- Service-mode `/mcp` calls were an unguarded path here (a capability acting as itself has no user to guard); amended 2026-12-08 (tool-exec C8): they are guarded as `svc:<capability>`, see risk 499.
- Between the `admin:roles` check and the write there is a read-then-write window (two concurrent PUTs): a capabilities-only admin racing a roles admin can overwrite an `all` hook with a manifest lacking it (never the reverse). The existing registry PUT has the same shape (`guard_workload_change`); an in-transaction check is the follow-up.
- An `all` guard that needs conversation-scoped gateway routes (for example attachments) gets only what a service-mode delegation gets.
- `/mcp` rewrites are re-validated against the callee's schema (tool-execution hardening N1 step 9: `gateway/mcp.rs` `check_arguments` runs again after a rewrite); this entry's original "not re-validated" is stale.
- An `all` reply guard turns streaming off for every user; there is no per-channel or per-principal opt-out.
- No coverage report or `all_principals` alias; a report, if wanted later, is a read-only admin route over `effective_grants`.
- Existing `all` hooks are not re-checked when the setter's grants change.
- The `admin:roles` decision reads the stored manifest before the write lock, so the race above can only remove an `all` hook (a capabilities-only admin overwriting it), never add one.
- `crates/coordinator/tests/capability_manifest_writers.rs` (the `capability_manifest` writer scan) is a tripwire with known blind spots: it scans `crates/*/src` (including `cfg(test)` modules), `deploy`, `scripts`, `reference` and `conformance` for the literal statements `insert into`/`update`/`delete from capability_manifest` (case and line breaks normalised). It misses migrations, `build.rs`, `e2e`, helm, quoted or schema-qualified table names, `TRUNCATE`/`COPY`, and table names built with `format!`.
- A malformed stored `hook_config.<hook>.scope` on a guard hook (direct SQL only) no longer reads as `granted`: the guard is never called and its phase fails closed, one error line per phase evaluation names the capability and the hook, and replacing or deleting it needs `admin:roles` (risk 614). On a non-guard hook the scope is ignored. The reader still logs a warning on every manifest load (not once).
- Still outside `all` coverage: the 5a output preview (never shown to the result guard) and the coordinator's own fixed texts.

### From conversation context, `docs/specs/2026-10-30-v2-conversation-context.md`

Shipped (migration `0063`): the opt-in `identity_claims.conversation_kind` claim (`"direct"` only for a stored kind of DIRECT; `conversation.kind` is monotonic, group absorbs) on every claim-bearing token, and the adapter frame `MessageRetracted` (`ChannelMsg` field 6, `Features.retractions` field 11) that tombstones a stored user message in place, with a 24 h `pending_retraction` for a frame that overtakes its message, a `retraction_epoch` that discards in-flight summaries, a per-(instance, ref) advisory lock, multi-pass compaction (cap 8, W/2 front chunk) and a session-loop gate slot.

- A retraction arriving more than 24 h before its message is stored is lost.
- Best effort only: the assistant's replies and `tool_use`/`tool_result` rows that quoted the message, capability-held copies, and content a turn already running used are not recalled.
- A continuous stream of retractions can keep discarding in-flight compaction passes; a turn may end with the irreducible-prompt error until the stream pauses (bounded at 8 passes).
- `on_task_complete` and service-mode mints read `"group"` (they carry no conversation reference); pre-migration conversations read `"group"` until their next DIRECT message.
- A guard that refuses a first message inside `run_turn` still records the conversation kind (the write precedes the guard).
- No sender check on a retraction (an adapter can already delete a conversation).
- Follow-ups, none built: (1) an `on_message_retracted` notification hook for capability-held copies; (2) tombstoning or redacting derived assistant and tool rows; (3) edits as a first-class event, Matrix `m.room.redaction` translation, Signal retraction translation (done out of tree: the Signal adapter sends `MessageRetracted` for DM and group deletes since its `048b89c` / `9166ef0`); (4) an optional `native_message_id` on `HistoryMessage` (proto field 7).
- Test levels: unit, `crates/store/tests/message_retraction.rs` and `retraction_locking.rs`, `crates/coordinator/tests/message_retraction.rs`, e2e `conversation_context` and `docs_conversation_context`.

## 5. What to do next

**Current (2026-12-03, later).** Phase 3 is complete: all ten scenarios are addressed (scenario 9, the OAuth credential kind in the broker, was skipped by the user's decision on 2026-12-03; it stays absent), and scenario 10 (voice and audio) is built on `feat/voice-audio`. What remains is the user's acts: merging `programme/arch-review` to `main` and pushing it, then tagging and publishing `v0.1.0` with `scripts/release.sh 0.1.0 --publish` (with `RELEASE_REMOTE=origin`). One caveat for that step: this host's hardware is not reliable for image builds, so build the release images on reliable hardware. The statement below is kept as history.

**Previous (2026-12-03, earlier).** Scenario 8 (multi-tenancy as one install per tenant) is built and its manual e2e passed (`MULTI_E2E_OK`); the merge into `programme/arch-review` waits for the user. Open items: the next item is scenario 9; the OAuth credential kind in the broker; and the user's release steps (the `v0.1.0` tag and publication). The 2026-12-02 statement below is kept as history.

**Previous (2026-12-02).** Open items: the goal-review remediation is complete (R1, R2, R3a, R3b-1 and R3b-2 are built; R3b-2 is done once `feat/release-chart` merges); phase-3 scenario 7 (multi-LLM) is complete (7a merged, 7b built on `feat/multi-llm-7b`); the next item is scenario 8 (multi-tenancy); the
`v0.1.0` tag and publication (`scripts/release.sh 0.1.0 --publish`; it needs `programme/arch-review` merged to `main` and pushed, and `RELEASE_REMOTE`, default `origin`) and the merge of `programme/arch-review` to `main`, which are the user's
acts; and the rest of the self-host scenario: the images are not published, the quick start covers minikube only, there is no browser UI. Sections 5a to 5h below are history ("Done" or "merged"): they record what each milestone planned and are not open work.

### 5a. Finish M2c (small)
- ~~**Second consecutive e2e run.**~~ **Done** (2026-09-23): two back-to-back
  full e2e runs, both 13/13 across all 5 suites,.
- ~~**No admin CLI exists.**~~ **Done**. `kubeclaw-admin` is a
  thin HTTP client over the three admin REST routes — `login`, `login-oidc`
  (ID token from stdin only), `whoami`, `users` — with tests at all three
  levels and both review stages passed. It opens no database connection and
  re-implements no auth or authz, so there is still exactly one
  implementation of each.
- ~~Merge decision~~ **Merged to `v2`** on the user's instruction (2026-09-23).
  The standing rule still holds: **do not merge without asking**.

### 5b. Context-window management — merged to `v2`
Both M2a §2 and M2b recorded this as a **hard pre-condition** for M2d and M2e.
It shipped (merged to `v2`), spec at
`docs/specs/2026-09-22-v2-context-window.md`. The fixed `HISTORY_CAP = 500`
that used to fail the turn loudly once history grew too long is gone.

What it does, in short:
- **Summarize-and-keep compaction.** Before every LLM call, `run_turn_body`
  (`crates/coordinator/src/turn/mod.rs`) estimates the prompt size; once it
  crosses 0.75·W, `compact()` folds the oldest safe-to-cut prefix into a
  persisted `conversation_summary` row via an LLM summarize call, and every
  later prompt is `[framed summary] + [messages after its cut]`. The cut
  (`context::choose_cut`) never separates a `tool_use` from its
  `tool_result` — `context::safe_cuts` enforces that, including for a
  parallel multi-tool-call group.
- **Provider-measured estimate.** `context::estimate` prefers a real
  provider-reported `prompt_tokens` anchor over the chars/4 fallback, with a
  staleness check so an anchor measured before the current summary existed
  is never used to over- or under-estimate a fresh prompt.
- **Per-group and user-text render caps.** `context::render` caps an
  oversized user message or an oversized parallel tool-result group at
  `W/8` tokens (head + tail + an elision marker naming the message id), so
  one pathological message or tool result can no longer blow the whole
  window; the full, uncapped content stays in `message` regardless.
- **`KUBECLAW_CONTEXT_WINDOW_TOKENS`** (default `200000`, minimum `64000`)
  replaces `history_cap` in `TurnDeps`. The coordinator binary refuses to
  start below the minimum (a config error, not a runtime failure).

See the spec for the full design, the accepted risks (§4 below), and the
test list.

### 5c. M2d part 1 — Matrix channel: **complete**
`docs/specs/2026-09-23-v2-m2d-matrix.md`, Tasks 1-7, merged to `v2`.
Explicit per-scheme `channel_manifest.verification`
(resolves accepted risk 13), the coordinator's own homeserver-side
verification of every Matrix sender (`auth/matrix.rs`), inbound dedupe
(`inbound_seen`), the `reference/channel-matrix` T1 adapter, and operator
identity linking (`kubeclaw-admin link-identity`/`unlink-identity`,
`channel:`-scoped, create-only). Proved live against a real Conduit
homeserver (`e2e/tests/matrix.rs`) — see §4's new "From M2d part 1" accepted
risks and the bot provisioning runbook (M16) above.

### 5d. M2d part 2 — findings retention: **complete**
`docs/specs/2026-09-24-v2-m2d-findings.md`, all tasks, merged to `v2`. A new built-in,
`kubeclaw/read_message`, pages back the full text of a stored row that
`context::render`'s W/8 cap elided behind its own marker -- including a
row that has since been folded into a `conversation_summary`, via a new
`retained_message_ids BIGINT[]` column (migration `0017`) that `compact`
unions on every pass and `frame_summary` surfaces as a bounded line (the
most recent 50 ids, `RETAINED_IDS_SHOWN`). Offsets are Unicode-scalar-char
counts over the exact text `render` caps from (`context::extract_text`,
now shared between the two). A `Tool`-role row additionally requires the
producing tool to still be currently authorized, re-derived from nothing
but the database (no capability network listing) via an unambiguous
qualified-name prefix match, falling through to `authorize_tool` on any
ambiguity. The live e2e (e2e/tests/findings.rs) exercises retrieval of an
oversized USER message. The tool-row path, including producing-tool
re-authorization, is proven by in-process integration tests
(crates/coordinator/tests/read_message.rs), because no e2e tool can emit
more than 100k chars with a planted sentinel. See §4's new "From M2d part 2"
accepted risks.

### 5e. M2d part 3 — CIDR-scoped egress: **complete**
`docs/specs/2026-09-24-v2-m2d-egress.md`, all tasks, on
`feat/v2-m2d-egress`, merged to `v2`. `CatalogEntry` gains a
`destination` enum -- `Host{host,port}` (today's single-server shape,
unchanged wire format) or `Range{cidr,ports}` -- enforced as a schema-level
`oneOf` union so a mixed entry or a stray `auth_required` key is rejected
before any Rust code runs. A `Range` always requires a verified capability
token naming it (`CatalogEntry::auth_required()`, computed, never a JSON
field), independent of whether it also stamps a secret. Every `Range`'s
`cidr` is checked at load time against a mandatory, bidirectional-containment
deny-list -- five non-overridable networks (loopback, link-local including
the cloud metadata address, unspecified, multicast, broadcast) plus the
operator's declared `KUBECLAW_INTERNAL_RANGES` -- and the broker refuses to
start if any `Range` entry exists with that setting unset. The workload
names its destination in the path (`/<id>/<ipv4>:<port>/<rest>`), IPv4-only
by construction (`Ipv4Addr::from_str` simply doesn't parse an IPv6 literal),
checked against the entry's port list before any dial is attempted. The
broker's and `tool-http-get`'s outbound clients no longer follow redirects
or trust proxy environment variables (spec E14) -- both close paths that
bypass every destination check this feature added, and both also apply to
today's single-host entries. Proved live against a real in-cluster address
(the cluster's own Postgres ClusterIP, denied) and a real fail-to-start
case (`e2e/tests/range_egress.rs`). See §4's new "From M2d part 3" accepted
risks.

### 5g. Registry milestone — both cycles complete, merged to `v2`
`docs/specs/2026-09-24-v2-registry-manifests.md` (cycle 1, manifests) and
`docs/specs/2026-09-25-v2-registry-authz.md` (cycle 2, authorization
administration). The admin REST routes and `kubeclaw-admin` CLI now cover
the full production write path: tool/capability/channel manifests (cycle
1), plus channel instances with real enforced ceilings, roles,
permissions, bindings and local-user creation (cycle 2).

**The milestone's definition of done is MET.**
`e2e/tests/registry_authz_dod.rs`'s
`the_milestone_definition_of_done_runs_with_no_fixture_at_all` runs the
whole production-shaped flow through `kubeclaw-admin` with no fixture at
all: register a channel type and a narrow-ceiling instance, register a
digest-pinned tool (via the minikube registry addon, A20 —
`e2e/tests/registry_addon.rs` proves the addon path independently), grant
`invoke` via a role, create and bind a user, link a channel identity, send
a message, and see the tool dispatched to a Job that runs to success with
the result in the reply — plus two negative controls: a tool the user's
own role allows but the channel's ceiling does not is invisible, and an
anonymous sender gets nothing. Both cycles are merged to `v2`.

Verified:
- Full workspace gate
  (`scripts/test.sh --workspace --no-fail-fast -- --test-threads=4`): 871
  passed, 0 failed, 1 ignored, across 71 test binaries.
- The DoD e2e itself
  (`the_milestone_definition_of_done_runs_with_no_fixture_at_all`) passes
  live, controller-reproduced: 1 passed.
- Full e2e suite: 28 passed, 0 failed across 11 suites
  (2026-09-26). The first full run failed the DoD's
  anonymous-refusal step because `matrix.rs` leaked a global anonymous
  `llm_turn` quota bucket into the shared Postgres. That was a harness
  isolation bug, not a product defect: the sender was still refused, one
  gate later, and no Job was dispatched. Fixed: matrix now
  cleans up its seeded buckets, and the DoD asserts that no anonymous
  bucket leaked before Step 7.
- Cycle 2 scope: 52 commits since cycle 1's final commit (63 files changed,
  +19859/-193); whole milestone vs `v2` before docs: 76
  commits, 81 files changed, +27199/-275.

Worth keeping in view, beyond cycle 1's own list above:
- `channel_instance.ceiling_role_id` is dropped (migration 0019); a
  channel's ceiling is the set of roles bound to it via `role_binding`,
  and always was in the only code that enforced it.
- **Migration 0019 operator note:** 0019 also adds a CHECK that
  `credential_ref` is a 64-char lowercase SHA-256 hex digest, and NULLs
  any non-conforming `credential_ref` (logging a NOTICE with instance ids
  only, capped at 20) — operators must re-mint
  (`kubeclaw-admin channel-instance rotate-credential`) credentials for those
  instances after upgrading.
- `channel_instance.credential_ref` is now a SHA-256 hex digest, compared
  in constant time; a credential is minted once (on create) or via
  explicit rotation, never re-returned by `GET`/`LIST`.
- The privilege-escalation guard (`kubeclaw_policy::dominates`, with the
  named `SUPERUSER` carve-out) guards role `PUT`, every binding
  `subject_kind`, and the target-user checks on `set-password` and
  `/admin/identities` link/unlink — without the carve-out, the bootstrap
  admin could never mint the system's first `invoke` grant.
- A superuser-equivalent role can only be bound to a direct user, never a
  group (OIDC group sync is outside admin control).
- No user disable/delete, no local group membership administration
  (groups arrive only via OIDC sync or as binding subjects) — out of scope
  for this milestone (A22).

**Lessons from cycle 2:**
- Dominance checks on a role's current permissions must run inside the
  store's `role:<name>` advisory-locked transaction (check closures), not
  against a pre-read — a pre-read races a concurrent widening.
- Credential rotation needs both a hash-keyed revoke after commit AND a
  post-attach re-check, to close both interleavings around the commit.
- e2e negative controls that diff Jobs after the reply were vacuous
  because `JobCleanupGuard` reaps finished Jobs first — poll concurrently
  during the send instead.
- Lock tests must assert via `pg_locks`, or they pass vacuously (the
  operation under test can simply be fast enough to never contend).
- e2e tests that seed global rows into the shared Postgres (e.g. quota
  buckets for the built-in anonymous principal) must remove them in a
  Drop guard. A leaked global row silently changed which gate refused a
  later suite's anonymous sender. Only a full-suite run exposed it;
  per-test runs on a fresh DB did not.

**M2e piece A merged to `v2`** once the registry milestone (both cycles)
landed and unblocked its rule (i) — see §1 of the registry spec for why it
was pulled out, and §5f below for the merged state.

### 5f. M2e — pieces A and B complete
What followed M2e was not the Signal adapter but the IRC channel (§5h) — a
reference vehicle proving the same tunnel/`credential_mode: local`/
channel-token path against a real server the e2e can run live. Signal's
device-bound sender identity was designed later (G7,
`docs/specs/2026-10-09-v2-device-bound-identity.md`), and the Signal adapter
now exists out of tree (§2's milestone table); the notes below are design
context.

The scenario-1 channel. Disconnection is the normal case for a phone channel,
so the `pending_delivery`/redelivery path matters more here than anywhere.

Signal's transport needs architectural work first, split into two pieces.
**Piece A — CONNECT tunnel + `credential_mode: local` — is complete and
merged to `v2`**
(`docs/specs/2026-09-24-v2-m2e-tunnel.md`, STATUS: IMPLEMENTED): an HTTP
`CONNECT` tunnel on the existing 8443 listener, a `Destination::Tunnel`
catalog entry kind (disjoint field names from `Host`, rejected as a CIDR
target), a third `TYP_TUNNEL` token type mintable only through a new
coordinator admin route (`admin:tunnel-tokens`, enforcing that only a
`credential_mode: local` channel type gets a tunnel token, never a mix of
tunnel and credentialled entries), a `tcp-echo` in-cluster e2e target, and a
minimal `reference/channel-local` adapter that obtains a real token and
round-trips bytes through it. A tool can never obtain or use a tunnel,
enforced by two independent gates (registration-time validation plus an
independent re-check at Job-dispatch time) and structurally by token-type
disjointness (`connect::handle` requires `verify_tunnel`; `proxy_handler`
always requires `verify`/`verify_identity` and 403s outright on a
`Destination::Tunnel` entry). See §4's new "From M2e piece A" accepted
risks (56-63) for what this does not close.

**Superseded by piece B, below:** the `admin:tunnel-tokens` route and grant
described in the paragraph above are historical — piece B removes
`POST /admin/tunnel-tokens` and `admin:tunnel-tokens` and replaces them
with `POST /admin/channel-tokens` and `admin:channel-tokens`. Kept here as
a record of what piece A actually shipped at the time.

**Operator note — tunnel audit line format** (`kubeclaw-broker` logs):
establishment/denial: `tunnel_audit event=connect|close principal=…
entry=… dest=… decision=allowed|denied|closed
reason=deny_list|dns_failed|not_ipv4|-`; the close line additionally
carries `bytes_sent= bytes_received= duration_ms=`.

Verified before merge,: 950 passed, 0 failed, 2 ignored, across 74 test binaries
(`scripts/test.sh --workspace --no-fail-fast -- --test-threads=4`).
Full e2e suite on a fresh `cluster-up.sh`: 32 passed, 0 failed across 12 suites
(2026-09-26); every pre-existing suite stayed green (plan Task 12's regression check).
Scope: 33 commits since `v2`, 44 files changed, +8797/-57.

Deviations from the plan, and why:
- `axum::serve` plus a CONNECT-dispatching `BrokerService` (a `tower`
  `service_fn` that branches on `Method::CONNECT` before routing) replaces
  the plan's hand-rolled TCP accept loop — zero change to existing routes'
  body/streaming handling, and the production binary and the test harness
  both exercise the identical wiring.
- The e2e `tcp-echo` target runs as a docker-bridge container
  (`tcp-echo-ext` at `192.168.58.11:9000`), not a Kubernetes Service —
  every pod/Service CIDR in the cluster is denied by T5's mandatory
  deny-list, so an in-cluster target could never be reached in the first
  place.
- The plan's `range-target-ext` denial fixture was replaced by the e2e's
  own pinned Postgres ClusterIP and its in-cluster hostname (the plan's
  proposed address fell outside `KUBECLAW_INTERNAL_RANGES` and would have
  been silently allowed, not denied).
- `e2e/cluster-up.sh` had a real, pre-existing bug: it never reverted
  `DOCKER_HOST` after `eval $(minikube docker-env)`, so every `docker run`
  after that point silently ran against the *nested* minikube Docker
  daemon instead of the host one. `range-target-ext` had been silently
  failing to start because of this the whole time it existed; fixed here
  (`DOCKER_HOST` unset before any host-daemon `docker run`), and
  `cluster-down.sh` now also removes `tcp-echo-ext` before `minikube
  delete`.

**Lessons (M2e piece A):**
- A one-shot `tokio::time::timeout` wrapped around a whole copy loop is a
  *max lifetime*, not an idle timeout — it fires even on a connection that
  is actively, usefully transferring data, and T8 explicitly requires no
  max lifetime. Fixed by resetting the timeout on every successful
  read/write instead of arming it once outside the loop.
- A DNS-resolution failure and a deny-list refusal sharing one `Err(String)`
  branch made the hostname-denial e2e test vacuous — it could not
  distinguish "correctly denied by the deny-list" from "failed to resolve
  at all" — until the error type was split (`CheckError`) and the audit
  line was made to record both a `reason=` and the resolved destination.
- `eval $(minikube docker-env)` mutates `DOCKER_HOST` for the rest of the
  *shell*, not just one command — a later `docker run --network
  <minikube-profile>` in the same script silently targets the nested
  minikube daemon, which has no such network, rather than the host
  daemon that created it.
- Piping a `cargo test` invocation through `| tail` hides its real exit
  code — a report claiming "exit 0" from a piped run must be treated as
  unverified until reproduced without the pipe.

**Piece B — `allowed_entries` on the channel manifest and centralized
channel-token minting — is complete and merged to `v2`**
(`docs/specs/2026-09-26-v2-m2e-allowed-entries.md`, STATUS: IMPLEMENTED): a
channel manifest type now declares `allowed_entries`, a `NOT NULL` array of
unique catalog-id strings (migration 0020; existing rows backfill to
`'{}'`, fail closed). `PUT` channel registration (`admin:channels`) refuses
an unknown catalog id and a kind/mode mismatch — a `credential_mode: local`
channel naming a non-`Tunnel` entry, or a `brokered` channel naming a
`Tunnel` entry — via `unknown_allowed_entries` and
`mode_mismatched_allowed_entries`, the same validators the mint route
re-checks at mint time (B9), so there is one implementation of the rule,
not two. `catalog_drift`'s startup check also warns when a registered
channel manifest's `allowed_entries` names a catalog entry that has since
gone missing (B10).

**API change:** `POST /admin/tunnel-tokens`, `kubeclaw-admin tunnel-token
mint` and the grant `admin:tunnel-tokens` are **removed**. They are
replaced by one route and verb for every channel token: `POST
/admin/channel-tokens`, `kubeclaw-admin channel-token mint`, grant
`admin:channel-tokens`. The minted token's type now follows the channel
type's own `credential_mode` (`brokered` → `TYP_BROKER` via
`KeyRing::mint`; `local` → `TYP_TUNNEL` via `KeyRing::mint_tunnel`) instead
of being named by the caller. `--entry`/`entries` is now optional: omitted,
it defaults to the channel type's whole `allowed_entries`; given, it must
be a non-empty subset of it (no duplicates). The bounds are otherwise
unchanged from piece A: TTL `1..=86400` seconds (default `86400`), at most
64 entries; minting with an empty effective entry list is refused. Every
requested entry is re-checked against the *current* catalog at mint time
(B9) — the catalog may have drifted since registration.

See §4's new "From M2e piece B" accepted risks (64-66) below for what this
does not close.

**Operator action after this upgrade (migration 0020):** every existing
channel type's `allowed_entries` backfills to an empty list. Until an
operator re-`PUT`s each channel type with a real `allowed_entries` list
(`kubeclaw-admin registry put channel ...`), `kubeclaw-admin channel-token
mint` refuses to mint anything for it — fail closed, by design (B2).
Already-minted tokens are unaffected until they expire.

Verified before merge: workspace 976 passed, 0 failed, 2 ignored, across 75 test
binaries (`scripts/test.sh --workspace --no-fail-fast --
--test-threads=4`; the two later commits touch only the e2e crate). Full e2e
suite on a fresh `cluster-up.sh`: 33 passed, 0 failed across 12
suites (2026-09-26); every pre-existing suite stayed green.
Scope: 17 commits since `v2`, 29 files changed, +4956/-1093.

Deviations and rulings from the ledger:
- The mint route's B9 freshness re-check calls Task 2's own registration
  validators (`unknown_allowed_entries`/`mode_mismatched_allowed_entries`)
  directly rather than a second, independent implementation. Ruled
  deliberately: unlike piece A's Task 6 tool-reachability gate (a genuinely
  independent second gate against tools), mint and registration here are
  the same admin layer, so B9 is a freshness re-check of the same rule,
  not an independent defence.
- An unknown `credential_mode` fails closed in both the registration
  validator and the mint route's branch, rather than falling through to
  either token type.
- Every post-grant refusal (a channel-token mint request that fails
  B8/B9) is logged at `info`, matching piece A's own logging convention.
- `identity.rs` and `matrix.rs`'s e2e raw-SQL channel reseeds are kept, not
  replaced with a JSON `PUT`, and documented in place:
  `channel_manifest.allowed_entries` is `NOT NULL` with the schema itself
  requiring the field on any JSON `PUT`, but a raw SQL `INSERT` can rely on
  the column's own `DEFAULT '{}'`, which a schema-validated JSON fixture
  cannot.
- `admin_auth.rs`'s testcontainers suite flakes under `--test-threads=4`
  (`RequestTimeoutError`) — passes reliably when run alone. Noted as
  harness load (§7's existing testcontainers-under-load guidance), not
  fixed.

**Lessons (M2e piece B):**
- A test that seeds an entry present in neither `allowed_entries` nor the
  catalog exercises only the first check (B8, the allow-list check) — the
  second (B9, the live-catalog re-check) needs its own seed: an entry
  that's IN the allow-list but has since been removed from the catalog.
- A default-all test (`entries` omitted) over a single-entry allow-list
  can't distinguish "all of `allowed_entries`" from "just the first
  entry" — it needs a two-entry list to be a real assertion.
- A schema-required field breaks every existing JSON fixture that omits
  it, but raw SQL can rely on the column's own `DEFAULT` — exactly why the
  e2e reseeds above stayed raw SQL instead of moving to a JSON `PUT`.

### 5h. IRC channel — reference vehicle, merged to `v2`
`docs/specs/2026-09-26-v2-irc-channel.md`, all tasks, merged to `v2`.
A hand-written IRC client (`reference/channel-irc`,
no `irc` crate dependency) reaches a real Ergo server through the same
CONNECT-tunnel path M2e built (`credential_mode: local`, a `TYP_TUNNEL`
token minted per connect via `kubeclaw-admin channel-token mint` for a new
`irc-ergo` Tunnel catalog entry), with sender identity taken from the SASL
`account` IRCv3 tag (`verification: none`). In place of Signal for now (see
§5f) — the adapter is a reference vehicle proving the tunnel/
`credential_mode`/channel-token interfaces against a server the e2e can run
live, not a product; a production IRC or Matrix adapter belongs in an
external repo. See §4's new "From the IRC channel" accepted risks
(67-68).

**Core bug found by this milestone:** `run_turn_body`
sent `OutboundStart` only after the quota check, so every quota-denied
turn's `OutboundEnd` was unroutable and silently dropped by any channel
whose turn→target binding comes from `OutboundStart` (matrix, irc). Fixed
by moving `send_start` to the top of `run_turn_body`; regression test
`crates/coordinator/tests/turn_loop.rs`
(`a_quota_denied_turn_still_gets_an_outbound_start_before_its_terminal_end`).

Verified before merge: workspace 1118 passed, 0 failed,
2 ignored, across 81 test
binaries. Full e2e suite on a fresh
`cluster-up.sh`: 34 passed, 0 failed across 13 suites; every pre-existing suite stayed green.

### 5i. Broker WebSocket upgrade stamping — D3 gap closure

`docs/specs/2026-09-30-v2-broker-websocket.md` (STATUS: IMPLEMENTED
2026-09-30), closing gap D3 from the 2026-09-27 gap-closure audit
(`broker-topology.md` §2): architecture spec §5.1 promised "WebSocket
upgrades are stamped at the handshake, after which the connection is a
byte pipe," but no code path produced that behavior — `proxy_handler` had
no upgrade machinery and `reqwest` has no client-side upgrade API.

Shipped as a third parallel branch in `BrokerService::call`
(`crates/broker/src/lib.rs`), alongside the existing CONNECT branch,
taken when `websocket::is_websocket_upgrade` recognizes a well-formed
handshake ahead of axum's `Router`. A catalog entry must explicitly opt
in (`websocket: bool`, `#[serde(default)] = false`, Host-only, header
credential position only — `crates/broker/src/catalog.rs`); the broker
authenticates, resolves and deny-list-checks the destination
(`connect::resolve_and_check`, reused from the Tunnel, now taking an
`exempt` parameter for the `.svc.cluster.local` case), stamps the
credential once, dials the upstream itself over `hyper::client::conn::
http1` (TLS via a dedicated `rustls::ClientConfig` for `wss`, hostname-
rebuilt `Host`/SNI — `crates/broker/src/websocket.rs`), and on a `101`
reply upgrades both sides and runs the existing `connect::
copy_with_idle_timeout` under a new, independent `ws_concurrency` cap.
Independently, `proxy_handler` (`crates/broker/src/proxy.rs`) was
hardened to strip hop-by-hop and `Sec-WebSocket-*` headers and turn a
leaked upstream `101` into an opaque `502`, so the opt-in gate holds even
for a request that never reaches the new branch. See §4's new "From the
broker WebSocket milestone" accepted risks (92-96) for what this does not
close.

Files touched: `crates/broker/src/{lib.rs,proxy.rs,catalog.rs,
dns_filter.rs,websocket.rs}` (new), `crates/broker/tests/{proxy.rs,
websocket.rs,websocket_dial.rs,websocket_tls_provider.rs}` (new),
`crates/proto/schemas/catalog.schema.json`, a handful of coordinator
call sites populating the new `CatalogEntry::websocket` field on their
own literals, `reference/fake-llm` (new `/ws-echo` route),
`e2e/manifests/broker-catalog-patch.yaml`, `e2e/tests/{websocket.rs,
install_render.rs}`, plus this file and the two specs above.

Deviations from the design, and why — see the D3 spec's own new
"Implementation deltas" section (§6): a runtime Host re-check alongside
the schema-level gate, a 5-header allow-list (not the full header set)
relaying a `101` response, the `exempt` resolve-policy parameter, and
test-only dial access moved behind a `websocket::test_support` wrapper
module with `dial_upstream` staying `pub(crate)`.

### 5j. Tool attachments — `/workspace` materialisation, gap closure

`docs/specs/2026-09-30-v2-tool-attachments.md` (STATUS: IMPLEMENTED
2026-09-30), closing PROJECT-STATE risk 83: architecture spec §6.5
promised "Tools get their attachments materialised as files under
`/workspace`," but nothing ever wrote into the `emptyDir`
`K8sJobRunner::build_job_spec` already mounted there for a
`needs_workspace: true` tool — a tool simply never received an attached
file.

Shipped as a new, coordinator-owned init container,
`kubeclaw-workspace-init` (the coordinator's own release image, running
a new `unpack-workspace` subcommand), added to a tool Job's
`initContainers` only when `needs_workspace: true` *and* the current
turn's `owned_blobs` is non-empty — the Job spec is byte-identical to
today in every other case. The coordinator pushes the current turn's
owned attachments into it over the same `Api::attach` primitive that
already feeds the main "tool" container's stdin (never a network pull
from inside the pod — no NetworkPolicy change), using a new shared wire
format (`workspace_frame`, one frame per attachment, sha256-verified on
decode) that both the encoder (`jobs::k8s`) and the decoder
(`unpack-workspace`) import from a single module so the two ends cannot
drift. The init container writes `<workspace>/attachments/<index>-
<sha8>.<ext>` per file plus a `manifest.json` describing them, all mode
`0444`, and either fails closed before a byte reaches the main container
(Kubernetes guarantees init containers run to completion before any main
container starts) or doesn't start the attempt at all. Capped at
`WORKSPACE_MAX_ATTACHMENTS = 8` files / `WORKSPACE_MAX_BYTES = 20 MiB`,
enforced in the coordinator before any Job is created, with a
model-visible message naming the breached limit's own value. A
workspace-prep failure (init-container error, feed timeout, a real
non-zero exit) fails only that tool call with an opaque or ordinary tool
error; the turn otherwise continues. A `needs_workspace: true` tool's
description gains one fixed, model-facing sentence so the model knows it
can read the current message's attachments. See §4's new "From the tool
attachments gap-closure milestone" accepted risks (98-100) for what this
does not close.

Files touched: `crates/coordinator/src/workspace_frame.rs` (new),
`crates/coordinator/src/turn/workspace.rs` (new), `crates/coordinator/
src/jobs/{k8s.rs,fake.rs,mod.rs}`, `crates/coordinator/src/bin/
kubeclaw-coordinator.rs` (new `unpack-workspace` subcommand),
`crates/coordinator/src/turn/{mod.rs,tools.rs}`, `crates/coordinator/
src/config.rs` (new `KUBECLAW_WORKSPACE_INIT_IMAGE`), `deploy/base/
coordinator.yaml`, `deploy/overlays/production/kustomization.yaml` (A14's
`replacements` entry), `reference/tool-workspace-read` (new),
`reference/fake-llm` (CALL_TOOL precedence, R-TA7), `e2e/tests/
{attachments.rs,install_render.rs}`, plus this file and the spec above.

Deviations from the design, and why — see the spec's own
"Implementation deltas" section (§11): the two caps are defined once in
`workspace_frame` rather than `turn/workspace.rs` (R-TA2); the init
container has an explicit, fixed `resources` stanza, `requests == limits`
(R-TA3); a workspace-prep failure is a per-call opaque error, not a
turn-ending one, and `wait_for_pod`'s own pre-existing turn-ending
posture is unchanged (R-TA4 — **superseded 2026-10-01 by
`gap/followups-g1b`**: main-container infrastructure failures now fail
only that tool call — see the "`wait_for_pod`'s own error posture,
UPDATED (fix round 1)" note earlier in this §5j); the e2e forced-failure test exercises the
real-exit-code `"tool exited ..."` path rather than the literal opaque
sentence, which is unit-covered instead (R-TA5/R-TA6); and `fake-llm`'s
`CALL_TOOL:` directive now scans ahead of its image-echo shortcut
(R-TA7).

### 5k. Shared auth helpers + main-container failure isolation — gap closure, group 1

No spec file — scoped directly from the whole-branch review of the tool
attachments milestone; see the ledger, `.superpowers/sdd/g1/progress.md`.
Two independent, disjoint-file halves (`gap/followups-g1` for the broker,
`gap/followups-g1b` for the coordinator) integrated as `gap/final-g1`,
2026-10-01.

**Broker half.** `crates/broker/src/proxy.rs`'s capability-token
verification and its request header-strip block — previously duplicated
inline in `proxy_handler` and `websocket::handle` — are now two shared
`pub(crate)` helpers, `verify_capability_token` and
`strip_inbound_auth_headers`; behaviour is byte-for-byte unchanged
(`connect::handle`'s `verify_tunnel` path is a structurally different
token `typ` and was left alone). A follow-up to that refactor (R-G1-1)
closed a pre-existing audit gap it surfaced: `proxy_handler` now writes
a `decision=denied` audit line for a `Host` entry's token-verification
denial, matching the line it already wrote for a `Range` entry's —
previously only `Range` entries got one, the same as `websocket::handle`
and the tunnel path already did. See §4's new risk 101 for the one case
(`Tunnel` + `credential_ref`) this still doesn't audit.

**Coordinator half.** `crates/coordinator/src/jobs/k8s/`'s
main-container path now matches the workspace-prep path's error
posture — see the updated "`wait_for_pod`'s own error posture, UPDATED
(fix round 1)" note above in §5j for the full account, including the new
`mock_apiserver_tests` module and risk 102's residual gap. Separately,
`workspace_frame::encode_frames` now takes borrowed
`&[(&str, &str, &[u8])]`, so `feed_workspace` no longer clones each
attachment's bytes before framing them. This changes no behaviour.

Files touched: `crates/broker/src/{proxy.rs,websocket.rs}`,
`crates/broker/tests/proxy.rs`, `crates/coordinator/src/{jobs/k8s/,
workspace_frame.rs,bin/kubeclaw-coordinator.rs}`,
`crates/coordinator/tests/{attachments_turn.rs,unpack_workspace_cli.rs}`,
`crates/coordinator/Cargo.toml` and `Cargo.lock` (the dev-deps `tower`,
`http` and `http-body-util`, all already resolved), plus this file.

### 5l. Rich results (G3) + routing fallback (G8) — MERGED 2026-10-05

Shipped: tool-result normalisation (audience matrix, MIME allowlist with
magic-byte checks, `resource_link`), outbound attachments stored and served via
`GET /v1/blobs/:sha256`, consulted links gated on `Features.consulted_links`,
turn-scoped model images, and promotion of the most recent surviving session
when the current one ends or is revoked. Spec
`docs/specs/2026-10-05-v2-rich-results.md`, plan
`docs/plans/2026-10-05-v2-rich-results.md`, adapter guide
`docs/channel-adapter-guide.md`; e2e is run by the controller at the gate.

### 5m. Gateway embeddings + the operation shape (G4) — MERGED 2026-10-05

Shipped: `POST /v1/embeddings` (OpenAI-compatible; resource `llm:embeddings`, manifest
`uses.embeddings`, quota kind `embedding_call`, migration 0028), the gateway `Operation` trait
and generic `UpstreamClient` (`/v1/messages` unchanged on the wire except that a failure to mint the upstream token is now 500, not 502; upstream extra headers are an
allowlist, `anthropic-version` only), the OpenAI error shape and tool-Job
`KUBECLAW_DELEGATION_TOKEN` / `KUBECLAW_EMBEDDINGS_BASE_URL`, fake-llm and capability-echo
vehicles. `Authorization` is never read on any gateway route. Spec
`docs/specs/2026-10-05-v2-gateway-embeddings.md`, plan
`docs/plans/2026-10-05-v2-gateway-embeddings.md`; e2e is run by the controller at the gate.
Follow-up: G4b (OpenAI-compatible chat) in the roadmap.

### 5n. Gateway chat completions (G4b) — MERGED 2026-10-05

Shipped: `POST /v1/chat/completions` (OpenAI-compatible; resource `llm:chat`, manifest `uses.chat`,
quota `llm_call` shared with `/v1/messages`, an SSE usage scanner, a typed streaming validator that
requires and caps `max_tokens`/`max_completion_tokens` and pins `n` to 1, tool-Job
`KUBECLAW_CHAT_BASE_URL` plus the one shared `KUBECLAW_DELEGATION_TOKEN` entry). The shared
plumbing is `gateway/wire.rs` and `UpstreamConfig`, so embeddings and chat are two configurations
of one upstream abstraction. Authentication is `x-kubeclaw-delegation`, like embeddings: the broker
`forward_authorization` flag the G4 spec named as a prerequisite was withdrawn. Vehicles:
`reference/fake-llm` chat completions and `reference/capability-echo`'s `chat` tool. e2e tests
cover turn and service mode, grants, declaration and the shared quota. Spec
`docs/specs/2026-10-05-v2-gateway-chat.md`, plan `docs/plans/2026-10-05-v2-gateway-chat.md`; e2e
is run by the controller at the gate.

---

## 6. How this project works (process that has proven to matter)

### Spec → plan → subagent-driven implementation
Each milestone gets a spec in `docs/specs/`, a task-by-task plan in
`docs/plans/`, and an SDD ledger in `.superpowers/sdd/<plan-basename>/progress.md`
(git-ignored). **Read the ledger first** — it records every ruling, every
defect and why each decision was made.

### The design gate is where defects originate
M2c's design was rejected **three times** by independent coherence review, and
every finding was a controller error, not an implementer error:
- A decomposition that made the milestone unfalsifiable (OIDC with no consumer).
- A claim the broker could stamp OIDC secrets "the same way as Anthropic" —
  it returns a hard 501 for body-position stamping.
- A group-sync rule that specified only its delete half.
- Silently narrowing "both local accounts and OIDC" to OIDC-only.

Keep that gate expensive. The implementers have been reliable; the *design* is
where the mistakes are.

### Mutation-test every security property
**Ten-plus tests on this project have passed while verifying nothing.** Several
were written by the controller, at security boundaries. Every one was caught by
mutation, never by reading. The rule that generalises:

> A rejection test proves nothing unless the **only** difference between the
> accepted and rejected input is the property under test.

Concrete instances worth internalising:
- A token-confusion test satisfied by *shape mismatch*, not the `typ` check.
- `starts_with("kubeclaw/")` — a leaked hook arrives *qualified*, so it never
  starts with that prefix.
- Every OIDC rejection test used a *wrong* `aud`; none used an *absent* one,
  and `jsonwebtoken` only validates claims the token carries.
- An SSE decoder test whose payload was empty, so a decoder that discarded its
  input entirely passed.

### Every "X did not happen" assertion needs a positive control
In the same test. Otherwise it also passes when the mechanism stops working
altogether.

---

## 7. Environment (this host specifically)

- **`~/.local/bin/cc` is a clang-21 shim** shadowing gcc that cannot
  parse its own target triple, breaking any crate that compiles C (`ring`).
  **Always build with `CC=/usr/bin/gcc CXX=/usr/bin/g++`.**
- **`cargo` is not on PATH** — use `~/.cargo/bin/cargo`.
- **The machine is shared.** A neighbouring project's builds regularly drive
  load past 20 and crash the e2e cluster's apiserver (etcd I/O starvation).
  **Check `/proc/loadavg` and `pgrep -cf rustc` before believing any e2e
  timing failure.** Never tune product timeouts to fit it.
- **Postgres in workspace tests**: `kubeclaw-test-support` starts ONE
  postgres:16-alpine per test-binary process and gives each test a database
  cloned from a migrated template (`fresh_db()`); a guard test forbids
  per-test testcontainers. Containers are removed at exit and orphans from
  killed runs are reaped on the next start (labels
  `kubeclaw.test-support.pid`/`…ns`), so a `TaskStop` no longer leaks for
  long. Server-wide views (pg_locks, pg_stat_activity, roles) are shared
  between tests in a binary — scope such queries to `current_database()`.
  Workspace run: ~26-33 min (was 86).
  **Never `docker rm -f $(docker ps -aq)`** — that kills the minikube node
  (done once; the cluster had to be restarted).
- **E2E cluster**: minikube profile `kubeclaw-e2e` (the harness default since 2026-11-30; earlier records name the deleted `kubeclaw-v2`), namespace `kubeclaw-e2e`.
  `e2e/cluster-up.sh` recreates the profile (~16 min; images come from
  `e2e/build-images.sh` on the host daemon, whose BuildKit cache survives
  the profile delete — an unchanged tree needs <1 min of image work, a
  first build ~25 min). To pick up code changes without a bring-up:
  `e2e/build-images.sh && e2e/build-images.sh --load-only kubeclaw-e2e`, then
  restart the affected Deployments. The host fixtures' TLS material lives
  outside every checkout, so any checkout can run the e2e tests and refresh
  the shards: the Ergo IRC fixture's in `HARNESS_ERGO_TLS_DIR` (default
  `~/.local/state/kubeclaw-e2e/ergo-tls`, override
  `KUBECLAW_E2E_ERGO_TLS_DIR`) and the acme.test CA in `HARNESS_ACME_TLS_DIR`
  (default `~/.local/state/kubeclaw-e2e/acme-tls`, override
  `KUBECLAW_E2E_ACME_TLS_DIR`). `cluster-refresh.sh` recreates an `ergo-ext`
  or `acme-https-ext` that does not serve its directory (for acme it also
  rewrites `dynamic-ca` and rolls the broker). Don't run cluster-up
  to fix a transient failure. Use `--test-threads=1` for e2e. **The test
  phase can be re-run on its own** against an already-up cluster
  (`cd e2e && cargo test -- --test-threads=1`); the tests are re-runnable by
  design, so a killed test phase does not cost you another bring-up.
  **e2e speed cycle (branch `feat/e2e-speed`, merged to `main`; `docs/specs/2026-11-21-e2e-speed.md`):** reuse a cluster
  with `e2e/cluster-refresh.sh [--restart-all] [--reset-db]` while iterating on `e2e/gate.sh --tier affected|smoke|files`;
  recreate with `e2e/cluster-up.sh` before the full gate and whenever a refresh fails. Three clusters: `e2e/shards-up.sh`
  (brings up `kubeclaw-e2e-2` and `-3` on 192.168.60/61; `--down`, `--refresh`, `--serial`), then
  `e2e/gate-shards.sh --tier full` (`--dry-run` to preview, `--resume DIR`); `e2e/gate/shard1-only.txt` pins the fixture files.
  Refresh `e2e/gate/baseline-durations.txt` with `e2e/gate/refresh-baseline.sh <summary.txt>` from a serial full run only.
  **The gate runner** (`e2e/gate.sh`; spec `docs/specs/2026-10-27-v2-test-speed.md`):
  - Tiers. `e2e/gate.sh --tier full` runs every file. `e2e/gate.sh --tier smoke` runs the ten files
    in `e2e/gate/smoke.txt` plus the no-cluster set. `e2e/gate.sh --tier affected <base-ref>` runs
    the files that `e2e/gate/affected.map` maps from the changed paths (the diff against the merge
    base with `<base-ref>`, untracked files included); the smoke set is added only when the change
    selects cluster files (a docs-only change, or an edit to a no-cluster file, selects no smoke),
    and anything under `crates/ reference/ conformance/ deploy/ e2e/` that no rule matches selects
    full. `e2e/gate.sh --tier files <stem>...` runs exactly the named files.
  - Options. `--dry-run` prints the selection (`GATE_CHANGED_PATHS` overrides the diff). `--out DIR`
    names the output directory. `--resume DIR` skips every file whose last `summary.txt` line is
    `ok` or `FLAKY_LOAD`; repeat the same `--tier` and arguments with it. It exists to survive the 2 h
    cap on an agent's shell tool (a limit of the tool, not of the script).
  - Exit codes. 0 only when every selected file ended `ok` or `FLAKY_LOAD`; 1 otherwise; 2 for a
    usage or preflight error (unknown stem, bad base-ref, no `cargo`, no `kubectl` when cluster files
    are selected); 130 on Ctrl-C and 143 on TERM.
  - Running. No-cluster files (`e2e/gate/no-cluster.txt`) run first with no probe; cluster files run
    one at a time, in name order, after a readiness probe and one load sample. If the load average
    is above `GATE_MAX_LOAD` (default 16, tuned for this host; `0` disables) the gate polls every
    30 s for up to 20 min and then proceeds anyway. Statuses: `ok`; `OUTAGE` (the cluster was not
    ready right after the failure; retried, 3 attempts); `NOT_READY` (the 10 min readiness wait
    expired: that file and the remaining cluster files are skipped, re-run with `--resume`);
    `NO_RESULT` (cargo produced no test result, e.g. a build failure; not retried); `FLAKY_LOAD`
    (failed once with end-of-file load above `GATE_MAX_LOAD`, passed on the one retry: counted as
    passed and NAMED in the totals and in any completion report); `REAL_FAIL`. A full run also
    prints each file's seconds against `e2e/gate/baseline-durations.txt` (lines `<seconds> <stem>
    <tests>`; refreshed from the measured run below, so a regression shows as a positive delta;
    the pre-change figures are kept in the measurement paragraph and the spec).
  - Adding a test file. A file that never contacts the cluster goes in `no-cluster.txt` in the same
    commit (`gate_selection` fails otherwise); a cluster file must be in `smoke.txt` or named by an
    `affected.map` rule. The runner never changes the kubectl context.
  - Concurrency. The runner reaps every recorded `kubectl port-forward` before the first file and
    after each file, and each test process deletes every pod labelled `kubeclaw.io/e2e-probe-pod`
    at start, whichever process made it. Concurrent ad-hoc e2e runs on the same uid, context and
    namespace are therefore unsupported while a gate runs (they lose port-forwards and probe pods).
  - Which tier for which change. Per task, run the tests and lints of the changed package and its
    reverse dependencies only; changes to shared foundations (schema/protocol crates, dependency
    manifests or lockfiles, migrations, startup/wiring code) run the whole workspace. At the end of
    a cycle, before reporting a feature complete: one full workspace unit+integration run, plus the
    feature's own e2e, the e2e mapped to the changed paths and the smoke set, that is
    `e2e/gate.sh --tier affected <base-ref>` (which adds smoke only when it selects cluster files;
    add `e2e/gate.sh --tier smoke` when it does not and the change touched runtime code) plus `e2e/gate.sh --tier files <stem>...` for the
    feature's own files if they are not already selected. The full gate (`e2e/gate.sh --tier full`)
    is batched: run it on the integration branch after every few merges or nightly, always before a
    release or tag, and before merging a feature that changed shared foundations. A failure there
    is a real regression until disproven; bisect across the batch. A docs-only change
    (`docs/`, `CHANGELOG.md`, `README*`) needs `--tier affected` (which selects only the no-cluster
    docs tests) or none; a comment-only edit under `crates/` still maps to cluster files.
  **Keyring adoption:** `shared_ring()` adopts the cluster's `broker-signing-key` instead of
  reseeding when the annotation `kubeclaw.io/e2e-keyring-generation` on the Secret equals the one on
  both pod templates and both rollouts are complete; otherwise (and via
  `bring_up_broker_and_coordinator()`, the forcing call) it brings up and rewrites the marker.
  **Secret backends:** the two owner binaries (`BACKEND_OWNER_BINARIES`: `secret_backends` and
  `capability_user_credentials`) set backend and policy per test and restore once in
  `zz_restore_default_cluster`; every other binary entering through `ensure_control_plane` or
  `adopt_or_bring_up` heals a drifted cluster back to backend `file` with the policy present
  (`egress` and `range_egress` mint from `shared_ring()` too: their old private `bring_up_broker()`
  reseeded the Secret and restarted only the broker, leaving the coordinator on the old key, and the
  next binary that entered through `ensure_control_plane` (guard_hooks, after egress in the smoke
  tier) failed every turn). The sweep deletes every labelled probe pod, the current
  process's included, so probe pods assume serial runs (`--test-threads=1`, as the gate runs). **Host seeding and probes:** fixtures are seeded on
  the host over a port-forward to Postgres (`KUBECLAW_ALLOW_SEED_FIXTURE=1` on the child only); the
  in-pod seed path stays as a canary (`seed_e2e_fixture_in_pod`, used by `audit_admin`). Curl probes
  run by `exec` in standing pods labelled `kubeclaw.io/e2e-probe-pod`; each process keeps its first
  probe on the Job path as the pod-creation and NetworkPolicy-admission canary. Five probe files
  stay on Jobs on purpose: `egress` and `attachments` run concurrent Job pairs whose outcomes are
  asserted, `cred_positions` and `secret_backends` run one probe per process, and `tunnel` is not a
  curl image. **Clock skew:** `KUBECLAW_OIDC_CLOCK_SKEW_SECS` (default 60, `0..=300`) is the leeway
  on an OIDC ID token's `exp`; the e2e overlay sets 5. With the 3m Dex lifetime kept, the
  Dex-expiry saving is 55 s per waiting test (from the token lifetime plus leeway analysis: the
  leeway cut only; it would be 115 s had the lifetime also been shortened). Measured single-file
  gate runs (seconds, baseline to after): `secret_backends` 1412 to 772,
  `capability_user_credentials` 460 to 196, `capability_composition` 471 to 303,
  `workload_identity` 289 to 160, `public_egress` 206 to 65, `capability_health` 239 to 150,
  `identity` 407 to 308-319 (455 once, right after an image rebuild under load), `attachments`
  194 to 118. The `background_jobs` restart wait stays at 120 s (a 75 s trial saved nothing).
  **Test speed, measured (v2 test-speed branch, `e2e/gate.sh --tier full`):** baseline 8750 s
  of test time (101 files, 484 passed / 0 failed / 3 ignored) plus at least 100 min of per-file
  host-quiet waits in the old scratchpad runner; after: 5930 s of test time (106 files, 560 passed /
  0 failed / 3 ignored) in 5981 s wall, with no per-file waits on a quiet host. Largest movers:
  `secret_backends` 1412 -> 762 s, `capability_user_credentials` 460 -> 193, `identity` 407 -> 310,
  `background_jobs` 530 -> 442, `capability_health` 239 -> 132. FLAKY_LOAD files of the run: none.
- **Pre-build before the e2e test phase, with the right `CC`.** Several e2e
  tests shell out to `cargo build -p kubeclaw-coordinator` *during the run*
  (`support::coordinator_binary`/`store_binary`/`admin_cli_binary`), and that
  compile is the single largest memory spike in the whole suite — it had three
  runs killed by the host's low-memory guard. Build them first. But the
  helpers set `CC=/usr/bin/x86_64-linux-gnu-gcc-14`, so **pre-building with
  any other `CC` changes `ring`'s fingerprint and cargo rebuilds the entire
  dependency tree mid-test anyway** — which is exactly the spike you were
  avoiding. Use the same value they do.
- **`scripts/test.sh`** wraps a workspace run in `flock`. It is load-bearing,
  not belt-and-braces: two concurrent suites still exhaust Docker even though
  M2b Task 1 fixed the port collisions. It also passes `--no-fail-fast` by
  default (so a failing binary never hides the rest); passing the flag
  yourself is harmless.
- **Editing an already-applied migration** (allowed only before merge) makes
  the live e2e Postgres fail sqlx's checksum; wipe it with `kubectl -n
  kubeclaw-e2e rollout restart deployment/postgres` (`emptyDir`) before
  restarting the coordinator.
- **Known harness debt:** `e2e`'s `support::run_admin_cli` and the kubectl
  helpers wait on a child process with no timeout, so a hung port-forward
  can block a test process indefinitely — now also reachable from the
  registry test's Drop-guard cleanup. A bounded wait is a harness-wide
  change, not done.

### Working with subagents here
**Every implementer subagent dispatched on this project has stalled the same
way**: it completes the work, backgrounds its final verification run, and waits
for a notification only the *controller* receives. Consequences:
- Tell them explicitly to run tests in the **foreground**. It does not fully
  prevent it.
- **Expect to take over roughly one task in one.** Check `git log` and
  `git status`; the work is usually complete and merely uncommitted.
- **`TaskStop` before taking over**, then **diff the working tree**. One agent
  resumed itself and kept editing files concurrently. Another was interrupted
  **mid-mutation and left a skipped constant-time check in the tree** — had it
  been committed on the agent's word, a username-enumeration oracle would have
  shipped.
- Tell them to **measure the test baseline themselves**; a number quoted in a
  brief is an assertion like any other (mine was wrong once: 302 vs 308).
- **A `Bash` call longer than 120s is moved to the background by the harness
  unless the tool's own `timeout` parameter is set** — a shell `timeout`
  inside the command does not prevent this. Root-caused the recurring
  "subagent waits on its own background run" stalls above; always set the
  tool-level timeout, not a shell one.

Note (2026-10-05): `kubectl apply -k e2e/manifests` always reports conduit-egress, dex-egress and postgres-egress as "configured" — they declare `egress: []`, which the API server drops on storage, so client-side apply re-patches every time. Benign (deny-all egress either way); not drift.

Note (G5a merge, 2026-10-06): the e2e suite (e2e/tests/turn_control.rs) covers ordering, owner-only cancel, Job reaping and admin cancel live; two behaviours are pinned at integration level only — gateway turn tokens dying after a cancel (crates/coordinator/tests/turn_control.rs) and cancelling a schedule-fired turn (schedule_lifecycle cancel tests). Risk 172 addendum: the turn-start orphan heal appends a synthetic tool_result at the END of history; if later rows already follow the orphaned tool_use, the pair is not adjacent and a provider may still reject that history (rare: needs a dropped-but-committed assistant INSERT followed by further rows).

Note (G5b merge, 2026-10-07): the gate e2e ran file-by-file because a neighbouring project's IO starved the minikube apiserver; five files were retried after an apiserver outage and each re-ran clean on a calm host. Deadline/sweeper paths are covered at integration level only. The synthetic `kubeclaw/task_result` exchange is tested against fake-llm, not a real provider (the tool definition is included whenever history holds the pair).

Note (G5c merge, 2026-10-07): gate workspace 2476/0/2 (54 Docker CreateContainer timeouts under host load, all re-run green per binary), e2e 134/0/3 (per-file calm-gated driver; background_jobs re-run clean after three apiserver-outage attempts). The e2e support code calls kubectl without `--context` (the driver pinned a private KUBECONFIG after another project switched the shared context) — follow-up. The final wave also fixed a G5b defect: a follow-up produced while no adapter is attached (e.g. right after a coordinator restart) was dropped and marked delivered; delivery now defers until a live session exists.

Note (G6a, 2026-10-08): `image` is unverified for externally run images (risk 211); broker workload tokens for catalog credentials stay hand-minted (risk 217, resolved for workload capabilities by G6b); validation of a manifest's endpoint and `workload` is put-only (risk 216); the reference NetworkPolicy is advisory unless applied (risk 215). Review-time changes to the design: the capability HTTP client never follows redirects; a positive review is cached for at most 15 minutes (never past the token's own `exp`); the limiter buckets are failure 10 per minute and success 20 per minute per ServiceAccount (burst equal to the rate) and a global 50 with 10 per second refill; a `503 token_review_unavailable` spends one token of the global bucket (it bounds apiserver load) and writes one unverified audit row, deduplicated per `(resource, reason)` per minute, but never touches the pair's failure bucket or the review cache; the mint/rotate vs put-`workload` race is closed by ordering (the epoch is read before the manifest is re-read on mint; rotate reads the manifest after the epoch bump). Harness: every e2e `kubectl` call is pinned to the `kubeclaw-v2` context, which resolves the G5c note above that said the e2e support code used no `--context`. The `R3` comment in `registry_routes.rs` now states the scheme rule for every manifest and the host rule for `workload` manifests; legacy manifests' hosts remain unvalidated. Final-review fixes: an unverified-claim refusal row is written with principal NULL (so a per-principal audit query shows only verified events), and `FakeTokenReviewer` exists only under `cfg(any(test, feature = "test-fakes"))`.

Note (G6a merge, 2026-10-08): gate workspace 2577/0/2 (no Docker timeouts), e2e 150/0/3 (per-file calm-gated driver with a pinned private KUBECONFIG; workload_identity re-run 8/8 at the fix commit). The gate found a kubeclaw-admin CLI defect — every registry 409 was rewritten to the channel in-use text, hiding the coordinator's message (incl. the workload-taken conflict); now any non-empty 409 body is shown. G6c (health/readiness, mTLS, per-source exchange limiter, admission-enforced capability egress) is next; G6b (declarative credentials) shipped after it.

Note (G6b, 2026-10-08): external credentials for externally-deployed capabilities are in (`docs/specs/2026-10-08-v2-capability-credentials.md`, plan `docs/plans/2026-10-08-v2-capability-credentials.md`; risks 221-226): no migration, one schema bound, one `Reason`, one `KeyRing` method, one added exchange step; a manifest alone confers nothing (the operator's `credential:<id>` grant does). G6c (capability health/readiness and registry status, mTLS, a broker ingress policy and per-source exchange limiter, an admission-enforced capability egress variant) is next.

Note (G6b merge, 2026-10-08): gate workspace 2631/0/2, e2e 154/1/3 — capability_credentials 5/5; the one failure is a known flake in the G5c test background_jobs::a_background_job_reaches_the_llm_as_the_user_and_is_refused_after_a_cancel (the reaper can delete the Job before a refused call is observed; passed 8/8 twice alone). Follow-up: replay the Job's delegation from its token Secret after the cancel instead of relying on the pod, scope the deny count to a post-cancel high-water mark, and fail fast when the Job disappears. Final review also added a guard: setting/changing a capability's workload requires dominating its service principal's effective grants.

Note (G6c, 2026-10-08): capability health and the circuit breaker are in (`docs/specs/2026-10-08-v2-capability-health.md`, plan `docs/plans/2026-10-08-v2-capability-health.md`; risks 227-232): one table (migration 0032), a typed `CapabilityError`, a prober, a probe identity, one breaker on both listing paths. What remains of G6c: mTLS coordinator-to-capability (risk 212), a broker ingress policy and per-source exchange limiter (risk 214), an admission-enforced capability egress variant (risk 215).

Note (G6c merge, 2026-10-09): gate workspace 2720/0/2, e2e 159 total (157 passed at the gate commit; the 2 capability_health failures were a test setup error — turns sent as an unlinked native identity — fixed and re-run 4/4 three times). Final review raised call/hook-site health signals to pre-response connection failures only (user arguments can no longer hide a capability); accepted residual: a call that crashes the capability process before the status line still counts (risk 228).

Note (G7, 2026-10-09): option A (`adapter_attested`) was chosen by the user and is implemented on `feat/device-bound-identity` (`docs/specs/2026-10-09-v2-device-bound-identity.md`, plan `docs/plans/2026-10-09-v2-device-bound-identity.md`; risks 233-246): migration 0033, a third trust class beside verified and unverified with its own protected cap `attested-ceiling`, fingerprint pinning and `needs_relink`, link codes with two-step consent, `dm_only`, identity audit rows, three conformance advisories. Deferred: `identity relink-instance`. `group_policy: members` was implemented later (risks 288-290). Gate pending. Changelog notes: `PUT /admin/registry/channels/:type` now answers with a JSON body (`{}` or `{"warnings":[...]}`) instead of an empty one (additive; the CLI reads it through `registry_put_warnings`); a manifest created directly as `adapter_attested` is audited as `verification:(new)->adapter_attested`; moving `adapter_attested` to `none` warns that the unverified ceiling may be wider. Rollback: an older binary on schema 0033 ignores `needs_relink`/`adapter_attested` (see INSTALL section 11a), so move types to `none` first.

Note (secret backends, 2026-10-12): external secret backends, dynamic services and per-user credentials are implemented on `feat/secret-backends` (`docs/specs/2026-10-10-v2-secret-backends.md`, plan `docs/plans/2026-10-10-v2-secret-backends.md`; risks 247-263): migrations 0034-0037, async `SecretStore` with `file`/`kubernetes`/`vault` and a cache for shared and external values only, the coordinator-only :8444 write endpoint, descriptors in the broker token with owner/binding/boundary/deny-list checks on every request, `/secret` interception with preview, group refusal and `Redact`, modes A/B/C, the reaper (backend first, then Postgres), `reference/tool-http-request` and Matrix redaction. Operator docs: `docs/INSTALL.md` "Operating secret backends and dynamic services". Note for operators: with `KUBECLAW_SECRET_BACKEND=file` the CLI's `backend_read_only` message for `secret set` suggests `secret register`, but registration is refused unless the reference kind matches the backend (`k8s:` needs `kubernetes`, `vault:` needs `vault`). Deferred and out of scope: OAuth "connect account", per-user credentials for capabilities (shared services via G6b only), AWS/GCP backends, envelope encryption, services without a credential, a user HTTP API, migrating IRC `credential_mode: local` secrets, raw TCP, multi-replica cache coherence, backend-to-backend migration tooling. Gate pending.

Note (secret backends merge, 2026-10-12): gate workspace 3415 passed / 2 failed: the repo guard caught the broker's real-Vault tests starting their own testcontainer (fixed: the Vault dev container now lives in `kubeclaw-test-support::vault`, with the pid labels the orphan reaper uses); `capability_health::the_prober_loop_probes_and_stops_on_shutdown` (G6c, untouched here) failed once under load and passed 3/3 alone. e2e 203/0/3 with `--test-threads=1`: `secret_backends` (13) re-run alone after a blanket `kubectl rollout restart` of the namespace had restarted the in-memory Vault dev server and wiped its Kubernetes auth (`e2e/secret-backends-up.sh post` restores it). Harness lesson: restart only broker and coordinator between runs; Vault (dev mode) and Conduit (`emptyDir`) lose state on restart. The kube-apiserver on the kubeclaw-v2 profile restarts roughly hourly (163 restarts in 8 days); a run that overlaps one fails whatever file is mid-setup.

Note (public egress, 2026-10-24): a fifth catalog destination, `public` (`docs/specs/2026-10-24-v2-public-egress.md`, plan `docs/plans/2026-10-24-v2-public-egress.md`), lets a tool fetch an https URL on an operator-bounded host list through the broker; operator docs: `docs/INSTALL.md` section 8, "A `public` entry". The exfiltration channel it opens is documented there, not as a numbered risk.

Note (tool grants and task progress, 2026-10-24): per-tool capability grants and the task progress note (`docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md`, plan `docs/plans/2026-10-24-v2-tool-grants-and-task-progress.md`; migration 0053). Milestone row: per-tool capability grants and the task progress note, merged to `v2`. Risks, un-numbered: (1) a principal with only per-tool grants costs one audit row per safe-named listed tool per turn (a 40-tool capability is 41 rows a turn for that user); (2) a principal holding only `capability:<c>/<tool>` is not covered by that capability's guard or lifecycle hooks, and narrowing from `capability:<c>` silently drops them (no admin-time warning); (3) the listing pre-check dials a capability whenever the raw grants name or cover it, including a capability-level grant that a channel ceiling or trust cap removes (a dial every turn, then one deny row per safe-named tool where before it was one row and no dial). Call audit rows now name `capability:<c>/<tool>` even for capability-level grants, so an audit query filtering on `capability:<c>` alone misses them. A capability-written progress note is untrusted text shown to the model unframed, like the task description.

Note (tool scratch, 2026-10-25): a writable `/tmp` for every tool Job (`docs/specs/2026-10-25-v2-tool-scratch.md`, plan `docs/plans/2026-10-25-v2-tool-scratch.md`; migration 0054), merged to `v2`. Risks, un-numbered: (1) no `ephemeral-storage` request is added, so many concurrent Jobs at the ceiling can overcommit node disk (the docs tell authors to set `resources.requests.ephemeral-storage`); (2) enforcement is the kubelet's eviction, 10 to 70 seconds after the overrun, and a cluster with `LocalStorageCapacityIsolationFSQuotaMonitoring` gives ENOSPC instead, which the tool must handle; (3) if the supervisor sees a real terminated state before the Evicted reason lands, a background task reads `tool exited 137: ...` instead of `the tool's pod was lost` (still an error, never a success); (4) `HOME` and `TMPDIR` are owned by the scratch volume: a same-named `base_url_envs` entry is not refused but is dropped from the Job's env, so each name appears once with `/tmp`; (5) `/tmp` is a writable `emptyDir` and an `emptyDir` cannot be `noexec`, so code that gets into a tool (for example via prompt-injected arguments to a CLI) can now write and execute a payload; egress (broker and restricted DNS only), dropped capabilities, no privilege escalation and no secrets are unchanged, so this is a small hardening regression, not a new reach. (6) an evicted tool that traps SIGTERM and exits 0 leaves its pod `Succeeded` with no reason (verified on v1.35), so eviction is also detected from the kubelet's `Evicted` Event, which needs `events: list` in Role `coordinator-jobs`; Events are best-effort (the apiserver may drop or rate-limit them; default TTL 1 h), so a lost Event on a tool that then exits 0 cleanly can still read as success, and without the RBAC rule the coordinator falls back to the pod status with a WARN. The scratch e2e eviction test is timing-sensitive.

Note (HTTPS_PROXY, 2026-10-25): standard `CONNECT` proxying to `public` catalog entries (`docs/specs/2026-10-25-v2-https-proxy.md`, plan `docs/plans/2026-10-25-v2-https-proxy.md`), merged to `v2`. Risks, un-numbered: (1) opaque stream: the broker bounds the dialled address chosen from the CONNECT host but never sees the TLS stream, so it cannot stop SNI or Host domain fronting through a CDN inside an admitted host, and with `any_public` a tool may tunnel any protocol to any listed port of any public host (the operator's `hosts` and `ports` choice; docs recommend `hosts`); (2) token echo: the proxy URL in a tool's environment carries the Job's token and can be echoed by a verbose client or an environment dump into the model's context; the token is refused within about 10 s of the Job's end and, where binding applies, from any pod but the Job's own, so an echoed token is useful only while the Job runs and only from its pod (an unscoped token under the default audit mode is not yet bound to the pod, risk 570); (3) the per-principal cap of 32 is shared by concurrent Jobs of one principal; (4) a CONNECT with no credential to a non-Tunnel authority changed from 404 to 407; (5) an in-cluster `https://` name used with the proxy env is refused, since there is no `NO_PROXY`.

Note (tcp entries, 2026-10-26): `tcp` catalog entries (`docs/specs/2026-10-26-v2-tcp-entries.md`, plan `docs/plans/2026-10-26-v2-tcp-entries.md`), merged to `v2` (tool-pod programme item 3 of 5). Risks, un-numbered: (1) opaque stream: an admitted `host:port` may carry any protocol, so the operator's `hosts`, `cidrs` and `ports` are the whole bound; (2) `cidrs` does not confine names: a `hosts` name resolving to a public address outside `cidrs` is dialled, by design (naming the host is the grant) and pinned by a test; (3) the 300 s idle timeout is fixed with no per-entry knob (follow-up: an optional per-entry field; ssh and libpq users need app-level keepalives meanwhile); (4) a tool image that needs a client without CONNECT support must ship socat or ncat (no in-product forwarder); (5) a strict IPv4 literal refused by every entry is now audited `kind=tcp, reason=not_admitted` where item 2 audited `kind=public, reason=bad_host`; (6) the e2e uses range-target-ext's plain-TCP port and the https fixture, not a banner-first fixture (the broker integration suite covers server-speaks-first).

Note (egress profiles, 2026-10-26): operator egress profiles (`docs/specs/2026-10-26-v2-egress-profiles.md`, plan `docs/plans/2026-10-26-v2-egress-profiles.md`), merged to `v2` (tool-pod programme item 4 of 5). Risks: (1) traffic of a bound pod bypasses the broker, so there is no per-connection audit (correlate with CNI flow logs); (2) `dns: cluster` reopens DNS tunnelling and lets the pod enumerate cluster Services by name; (3) an operator `ipBlock` covering pod, service, node or metadata ranges bypasses the broker and reaches other workloads (the INSTALL example uses `except`); (4) `NET_RAW` needs `allowPrivilegeEscalation: true` on those pods; (5) a namespace enforcing PSA `restricted` rejects NET_RAW or escalation, `baseline` does not allow adding NET_RAW either, so a NET_RAW profile needs the namespace at `privileged` (or a PSA exemption), which loosens the control plane too (ping and `dns: cluster` work under `baseline` and `restricted`; the install sets no PSA labels); (6) some nmap modes need capabilities beyond `NET_RAW` and are unsupported; (7) tag bindings are only as strong as the registry's tag immutability (a WARN flags non-digest images); (8) no progress channel for long scans, results capped at 8 MiB, no partial result on a deadline; (9) the profiles file is read at startup only, so a binding change needs a coordinator restart and mismatched calls fail until then. Runtime NET_RAW and ping are not exercised in e2e (unit tests pin the Job spec); the e2e proves direct egress and cluster DNS against an unprofiled twin.

Note (tool pod small items, 2026-10-27): declarable uid/gid and `/dev/shm` sizing (`docs/specs/2026-10-27-v2-tool-pod-small.md`, plan `docs/plans/2026-10-27-v2-tool-pod-small.md`; migration 0055), merged to `v2` (tool-pod programme item 5 of 5). Decided and recorded (M10, M11): IPv6 through the broker is not built (the broker is IPv4-only by type; dual-stack means a v6 SSRF blocklist and a dual-stack e2e cluster, with no scenario demanding it), and plain-HTTP through the broker is not built (it needs a new absolute-form `HTTP_PROXY` interface; an `http://` URL from a tool hangs until the connect timeout); the workaround for both is an egress profile (item 4), a weaker posture. Risks, un-numbered: (1) `/dev/shm` pages are node memory and foreground tool Jobs have no concurrency cap, so the aggregate worst case is the ceiling times the Jobs running at once (documented, not enforced; registration warns when a tool sets `shm_mib` without `resources.limits.memory`); (2) there is no operator restriction on declared uids (any non-root uid passes PSA `restricted`; pods share no storage); (3) gid 0 images (OpenShift-style root-group ownership) are unsupported and must be rebuilt with a non-zero group; (4) an image that cannot run as its declared uid fails like any tool error.

Note (v2 test speed, 2026-10-27): a tiered e2e gate runner and five harness speed-ups (`docs/specs/2026-10-27-v2-test-speed.md`, plan `docs/plans/2026-10-27-v2-test-speed.md`), merged to `v2`. The only product change is the config knob `KUBECLAW_OIDC_CLOCK_SKEW_SECS`. Risks, un-numbered: (1) a heal that restores the wrong state could mask a backend-owner failure: it runs only in non-owner binaries and only when the observed state differs from the default (backend `file`, policy present); (2) a hand-edited Deployment (marker removed) forces a safe, slower bring-up; (3) host seeding needs a local `cargo build` of the coordinator and `kubectl port-forward`; (4) a standing probe pod shares network state across a file's probes (each probe opens a fresh connection and wipes `/tmp`; the per-process Job canary covers admission); (5) `FLAKY_LOAD` can hide a real intermittent failure, so it is counted and named; (6) the gate reaps recorded port-forwards, so a concurrent ad-hoc run on the same uid and context loses its forwards; (7) the Dex lifetime stays 3m, so only the leeway saving (55 s) applies. Not built: per-file env hoisting, merged workspace test binaries / nextest, a second cluster lane, a prober-interval knob. Update 2026-11-21 (branch `feat/e2e-speed`, NOT merged): the prober-interval knob and a multi-cluster lane are now built there as the test-only `KUBECLAW_CAPABILITY_PROBE_INTERVAL_SECS` (and two sibling tick knobs), fixture-less shards (`e2e/shards-up.sh`, `e2e/gate-shards.sh`), `e2e/cluster-refresh.sh`, partial gate retries and a background no-cluster section (`docs/specs/2026-11-21-e2e-speed.md`; full gate 4286 s serial before, 3423 s serial after, 1243 s on three clusters). Still not built: per-file env hoisting, nextest, concurrent files on one cluster.

Note (task join, 2026-11): `kubeclaw/join_tasks` (`docs/specs/2026-10-30-v2-task-join.md`, plan `docs/plans/2026-10-30-v2-task-join.md`; migration `0062`), cycle 5b of the second scenario-gap programme: groups 2 to 20 tasks of one conversation so ONE follow-up turn delivers them (one assistant message with N `tool_use` blocks and one Tool row per result, every member and the group flipped in one transaction), per-member authorization, a group give-up clock from `ready_at`, erasure of groups with their conversation or principal. Test levels: unit, `crates/store/tests/task_group.rs`, `crates/coordinator/tests/task_join.rs`, e2e `task_join`.

Note (cycle D review fixes, 2026-12-06): closes an exposure that existed since the tool-call API (`docs/specs/2026-12-05-v2-tool-call-api.md`): `GET /admin/agent-runs[/:id]`, the operator run cancel and `/admin/tasks*` showed the arguments (task text, task description) and the output (`result_preview`, `result_content`) of every user's direct tool calls to an operator holding `admin:agent_runs` or `admin:tasks`. The operator projections now carry the tool name only (`admin/agent_routes.rs`, `admin/task_routes.rs`; test `admin_tool_call_operator_view.rs`). Same change: references to erased users are unresolved, no error answer after a start or cancel took effect, `409 foreground_run`, keys always present, migration 0107.
