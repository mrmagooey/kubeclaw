> Superseded by docs/specs/2026-12-11-v2-coordinator-ha.md (active/active, no homing, no standby).

# V2 coordinator high availability: plan

Status: plan, 2026-12-11. Nothing here is built. Written against `main` cc2038f8 (branch `plan/coordinator-ha`). Code was read, not run: no build, no test and no cluster was used. Every claim about current behaviour cites `file:line`; section 9 lists what could not be verified.

**User request (verbatim):** "Task a fable subagent to make a plan so that kubeclaw coordinator can be run with multiple replicas in a high availability mode."

Paths below are relative to `crates/coordinator/src/` unless they start with `crates/`, `deploy/`, `docs/`, `e2e/` or `charts/`.

## 1. Summary

The coordinator is a hard singleton today, and the singleton is enforced: every process takes a session-level Postgres advisory lock before migrations and exits 70 when it loses the lock session (`singleton.rs:1-15`, `server/db.rs:35-62`). A second pod waits, binds no listener and is never Ready (`docs/INSTALL.md:3392-3410`).

The plan has two stages.

- **Stage 1, warm standby (cycle HA1).** Two pods, one active, one waiting on the existing lock. It needs a small change so the waiting pod is healthy instead of crash-looping. It gives failover on pod or node loss in about 5 to 40 s with the existing turn resume. It adds no new correctness surface.
- **Stage 2, active/active (cycles HA2 to HA9).** All replicas are Ready and serve. Per-conversation state stays in memory, but each channel instance is *homed* on one replica, and requests that reach the wrong replica are forwarded to the owner. True singletons run on a leader. Active mode stays unreachable from configuration until HA9, so no cycle leaves a supported deployment broken.

The plan deliberately does not move turn slots, approvals or live turns into Postgres. Section 4 explains why homing by channel instance is the smaller and safer change.

### The findings that matter most

1. **Multi-replica is blocked on purpose, and two startup steps would destroy live work if the lock were simply removed.** Startup recovery claims every unfinished `turn` row of any other owner whatever its lease (`crates/store/src/turn.rs:545-570`, `turn/recovery.rs:14-15`), and `sweep_on_start` cancels every pending approval (`turn/approval_row.rs:303-311`, called at `server/db.rs:62`). With two live replicas, each restart would steal the other's running turns (double execution) and cancel its approvals.
2. **Security: channel credential revocation is process-local.** Rotating or deleting a channel instance severs sessions only in the registry of the replica that served the admin request (`admin/channel_instance_routes.rs:650`, `:711`; `channel/registry.rs:675`). A session on another replica that authenticated with the old credential would stay attached.
3. **Security: admin sessions are an in-memory map** (`admin/mod.rs:152-173`). With N replicas a bearer token works on one replica in N, and `DELETE /v1/session` (`admin/session_routes.rs:431`) revokes nothing when it lands on another replica.
4. **Schedules would double-fire.** `due_schedules` is a plain `SELECT` (`crates/store/src/schedule.rs:240-255`), the conversation slot it takes is in memory (`schedule/mod.rs:460`), and the advance of `next_fire_at` is not conditional on the old value (`crates/store/src/schedule.rs:437-462`). Two replicas would each run the turn and each spend quota.
5. **Background Job supervision would be double-driven.** The reconciler treats "not in my in-flight set" as "nobody supervises it" (`task/background.rs:920`) and the reaper deletes on the same test (`task/background.rs:1047`); PROJECT-STATE risk 203 describes the result.
6. **Turn-mode gateway calls reach a random replica.** Workloads reach the gateway through the broker's `kubeclaw-gateway` catalog entry, which targets the `coordinator` Service (`deploy/base/broker.yaml:13`, `deploy/base/networkpolicy.yaml:162-170`), and the gateway accepts a turn token only if the turn is in the local live set (`gateway/mod.rs:1099`). On any other replica the call is refused `turn_ended`: fail closed, but tools and capabilities of every turn would break. Sticky routing cannot fix this, because the broker is the only client.
7. **Channel adapters hold one long-lived gRPC stream to one replica** (`server/serve.rs:230-266`), and outbound routing is a per-process map (`channel/registry.rs:164-181`). A scheduled turn, a recovered End or an approval prompt produced on another replica is buffered in that replica's memory (`channel/registry.rs:20`) or dropped.
8. **Cancel and approval decisions only reach the local process.** Admin cancel (`admin/turn_routes.rs:130`), approval decisions (`admin/approval_api.rs:389`, `admin/approval_routes.rs:120`), conversation delete (`channel/delete.rs:41`) and principal erase (`principal_erase.rs:149`) all act on in-memory registries.
9. **A failover in active mode would end turns instead of resuming them.** Only the startup pass resumes a `running` row; the periodic pass always ends it `interrupted` (`turn/recovery.rs:11-12`). A surviving replica has no startup pass.
10. **A lot already works across processes.** Turn rows, agent runs, warm sandboxes and volumes carry an owner and a lease (`crates/store/src/turn.rs:493-541`, `crates/store/src/agent_run.rs:308`, `crates/store/src/warm_sandbox.rs:32-33`, `crates/store/src/volume.rs:629`). The outboxes use `FOR UPDATE SKIP LOCKED` (`crates/store/src/task_event_outbox.rs:118-129`). Task delivery and the three notice workers already run only where the instance has a live session (`task/delivery.rs:637`, `:901`; `hook_notice.rs:37`; `parked_notice.rs:39`; `secrets/notice.rs:55`). The output rules already refresh from the database every 5 s for "another replica" (`server/loops.rs:48-49`). The plan builds on these.

## 2. Inventory

Severity: **S1** correctness or security hazard that must be fixed before more than one replica serves; **S2** user-visible failure or lost event; **S3** a limit or cache that only becomes approximate.

### 2a. Duties that must run exactly once

| # | Duty | Where | With N replicas | Sev |
|---|------|-------|-----------------|-----|
| A1 | Startup turn recovery, claim-all | `server/serve.rs:159-183`, `turn/recovery.rs:14-15`, `crates/store/src/turn.rs:545-570`, flag `config.rs:239` | A starting replica takes over live peers' running turns and bumps their epoch (`crates/store/src/turn.rs:523-541`): double execution, the peer's tokens die | S1 |
| A2 | `sweep_on_start` | `turn/approval_row.rs:303-311`, `server/db.rs:62` | Cancels every pending approval of live peers | S1 |
| A3 | Schedule firing | `schedule/mod.rs:265-281`, `:333`, `:460`; `crates/store/src/schedule.rs:240-255`, `:437-462` | Double fire, double quota, two turns in one conversation | S1 |
| A4 | Background Job reconcile and reap | `task/background.rs:908-921`, `:1036-1049`; in-flight set `task/background.rs:84-87` | A peer fails or adopts another replica's Jobs, or deletes a Job mid-start (risk 203) | S1 |
| A5 | Periodic turn recovery and orphan sweep | `turn/recovery.rs:1-27`, `PASS_EVERY` `:66` | Safe against peers (lapsed leases only, `SKIP LOCKED`), but never resumes: a dead peer's turns end `interrupted` | S2 |
| A6 | Interrupted self-erase resume | `server/serve.rs:196-198` | Two starters may both run it; the erase is idempotent (risk 425) | S3 |
| A7 | Retention | `retention.rs:549`, `server/loops.rs:45` | Redundant delete batches; the conversation step takes in-memory slots (`retention.rs:15`) that a peer does not see | S2 |
| A8 | Pruners (inbound, link code, approval) | `channel/mod.rs:2877`, `:2912`; `turn/approval_row.rs:315` | Redundant deletes only | S3 |
| A9 | Capability prober | `capability/probe.rs:156`, `:171-179`; health seq `capability/health.rs:268-280` | N times the probe load; writes are ordered by a per-process `seq`, so replicas overwrite each other (risk 229) | S2 |
| A10 | Task sweeper | `task/sweep.rs:1-5`, called from `task/mod.rs:165` | Batches are `SKIP LOCKED`, so rows are safe; capability notifications may repeat | S3 |
| A11 | Warm sandbox and volume sweeps | `task/warm_sweep.rs:1-3`, `task/volume_sweep.rs:1-3`, `task/mod.rs:253-255` | Designed to converge with several sweepers; N times the Kubernetes API load | S3 |
| A12 | Service reaper | `secrets/lifecycle.rs:242`, `server/loops.rs:81` | Duplicate backend deletes; assumed idempotent (unverified) | S3 |
| A13 | Channel outbox expire, prune, resend | `channel/outbox.rs:173-181`, `:236-256`, `:270` | Expire and prune are idempotent; resend only serves instances with a local `acks` session, so it is already session-local; `forget_stored_sends` is local | S3 |
| A14 | Lifecycle and task-event outbox workers | `lifecycle.rs:351`, `task/events.rs:369`, `crates/store/src/task_event_outbox.rs:118-129` | Safe: rows are leased and `SKIP LOCKED` | none |
| A15 | Hook, parked and service notice workers | `hook_notice.rs:1-6`, `:99`; `parked_notice.rs:108`; `secrets/notice.rs:113` | Safe: `SKIP LOCKED`, and nothing is sent without a local session | none |
| A16 | Migrations | `server/db.rs:48`, `crates/store/src/lib.rs:88-91` | Run by every starter; sqlx serialises them with its own lock (unverified, section 9). An older binary against a newer schema is the real problem (section 5) | S2 |
| A17 | Foreground tool Job cleanup | risk 494 (`docs/PROJECT-STATE.md:2623`) | No startup sweep exists because several replicas might run; crash windows stay | S3 |

### 2b. Per-request state that must be shared or routed

| # | State | Where | With N replicas | Sev |
|---|-------|-------|-----------------|-----|
| B1 | Conversation slots, queue, cancel tokens | `turn/control.rs:1-7`, `:217-224`, `:409-412` | Two turns of one conversation at once; a cancel misses (risks 169, 189) | S1 |
| B2 | Live-turn set, nested budget, agent slots, end watch, approval context | `turn/live.rs:1-5`, `:17-21`, `:253`, `:288`; used at `gateway/mod.rs:1099`, `:1350`, `gateway/mcp.rs:1427`, `gateway/nested_approval.rs:44` | Gateway calls on a non-owner are refused `turn_ended` (risk 111) | S1 |
| B3 | Channel sessions and outbound routing | `channel/registry.rs:164-181`, routes `:853-1084`; per-turn maps `channel/sink.rs:56-71` | Unsolicited output is buffered on the wrong replica or lost; the session pin is per process (risk 285) | S1 |
| B4 | Session revocation | `channel/registry.rs:675`; callers `admin/channel_instance_routes.rs:650`, `:711` | Old-credential sessions survive on other replicas. A per-message re-check exists on the dequeue path (`channel/mod.rs:2372`) and at attach (`channel/mod.rs:763`); whether directly admitted inbounds re-check is unverified | S1 (security) |
| B5 | Admin sessions | `admin/mod.rs:152-173`, `admin/session_routes.rs:431`, `docs/INSTALL.md:1575` | Random 401s; logout does not revoke | S1 (security) |
| B6 | Pending approvals of live turns | `turn/approval.rs:819-825`, `:972`; row task `turn/approval_row.rs:150-200` | `/approve`, the API and the UI only work on the owner; elsewhere the decision falls through to the parked path and answers 404 or 409 (`admin/approval_api.rs:389-397`); `row_view` may close a peer's expired row as `record_failed` (`admin/approval_api.rs:163`) | S2 |
| B7 | Cancel | `admin/turn_routes.rs:130`, `channel/mod.rs:1950`, `channel/delete.rs:41`, `principal_erase.rs:149` | The cancel is not delivered; an erased or disabled user's turn keeps running on a peer until its next gateway request (risk 284) | S1 |
| B8 | `/mcp` in-flight cancel registry | `gateway/inflight.rs:1-11`, `:24` | `notifications/cancelled` on another replica finds nothing | S2 |
| B9 | Nested approval waits | `gateway/nested_approval.rs:44`, `:135` | Follows B2: works only on the turn's owner | S2 |
| B10 | Approval SSE journal | `turn/approval.rs:819-825`, `admin/sse.rs:200-234` (epoch `:223`) | A stream sees only local events; a reconnect to another replica is `reset {restart}` and a local-only snapshot (risk 331) | S2 |
| B11 | Activity hub | `activity/mod.rs:1-3`, `:35-37`, `:405`; API `admin/activity_api.rs:195-434` | Viewers see only the turns of the replica they reached (risk 390) | S2 |
| B12 | Not-yet-persisted attachments | `turn/live.rs:336`, `gateway/mod.rs:525` | Follows B2 | S2 |
| B13 | Background Job supervisors | `task/background.rs:84-104`, `:767-808` | See A4 | S1 |
| B14 | Turn failover and fencing | lease loop `turn/durable.rs:349-385` (60 s lease, 20 s renewals, `:21-23`); a failed renewal only logs | A replica that cannot renew keeps running while a peer may claim its lapsed rows. Today the singleton lock prevents this | S1 |
| B15 | Registry-derived caches | health reset and forget `admin/registry_routes.rs:833`, `:996`; acks flags `channel/registry.rs:176-178` | A manifest or instance change made through one replica is not seen by the others | S2 |

### 2c. Limits and caches that only become approximate

All S3 unless noted. "N x" means the effective limit is multiplied by the replica count.

| # | Item | Where | Effect |
|---|------|-------|--------|
| C1 | Gateway route pools and per-`via` caps | `gateway/permits.rs:1-9`, `:192-198`, `:296`; `gateway/mod.rs:630-663` | N x (risk 496). They protect one process, so per-replica is the right scope |
| C2 | Service-mode window | `gateway/service_window.rs:1-2`, `:17` | N x per (`sub`, `via`) |
| C3 | Refusal audit limiter, probe limiter, unverified audit limiter | `registration.rs:28-32`, `gateway/mod.rs:514`, `gateway/tasks.rs:60-67`, `gateway/exchange.rs:570` | Up to N rows per window (risks 195, 500) |
| C4 | Exchange pair buckets and review cache | `gateway/exchange.rs:394` | N x (risk 218) |
| C5 | Egress event ingest limits | `gateway/egress_events.rs:107-117` | N x; the write itself is serialised in Postgres (`crates/store/src/egress.rs:9`) |
| C6 | Usage budget reservations | `usage.rs:666-668` | Concurrent overshoot bound becomes N x; the spend itself is in Postgres |
| C7 | Listing cache | `gateway/listing.rs:20-27`, `:41-47` | Stale for at most 10 s; pinned tools always list fresh |
| C8 | Login limiter | `admin/login_limiter.rs:1-25` | N x password guesses per key (security-relevant, low) |
| C9 | Failed approval-code limiter | `turn/approval.rs:344` | N x unless chat for an instance always reaches one replica (risk 342) |
| C10 | Device event limiter, `/secret` previews | `channel/device.rs:33`, `secrets/chat.rs:147` | Same as C9 (risk 254) |
| C11 | SSE, long-poll and export caps; blob semaphores | `admin/sse.rs:36-38`, `:299`; `admin/agent_run_api.rs:49-55`, `:93`; `admin/audit_export.rs:65`; `blob.rs:220` | N x (risk 440). Per-process is the right scope |
| C12 | LLM route cooldown, OIDC JWKS cache, delegation delivered-cache | `llm/router.rs:40`, `auth/oidc.rs:167`, `delegation.rs:385` | Each replica learns separately; benign |
| C13 | Capability health breaker | `capability/health.rs:268-280` | Each replica trips separately (see A9) |
| C14 | Metrics | per-pod counters (risk 316); `kubeclaw_coordinator_singleton_held` `singleton.rs:40-43` | Dashboards must sum over pods; backlog gauges sampled by every pod (`outbox_metrics.rs:132`) repeat the same value |
| C15 | Signing keys, catalog, service policy | mounted files, `deploy/base/coordinator.yaml:205-215`, `:248-258` | Read at startup by each replica; a rotation needs every pod restarted, as today |

Not coordinator state, but part of the picture: the broker ships at one replica and keeps single-use token ids and tunnel counters in memory (`docs/INSTALL.md:3411-3414`, `crates/broker/src/internal.rs:140`, `deploy/base/broker.yaml:24`); bundled Postgres is one pod (`deploy/base/postgres.yaml:13-18`).

## 3. Decisions

### Stage 1: warm standby

**HD1. Ship warm standby first, on the existing lock.** A second pod waits on the singleton lock exactly as today (`singleton.rs:33-37`: poll every 2 s). No row, turn or approval logic changes. Rationale: it is the only form of HA that adds no correctness surface, and the failover path (lock release, startup recovery with resume) is the one already tested by `e2e/tests/restart_recovery.rs` and `e2e/tests/singleton_lock.rs`.

**HD2. The waiting pod is healthy but not Ready.** Today nothing listens until the lock is held, so the startupProbe restarts the waiting pod every 300 s (`deploy/base/coordinator.yaml:225-231`, `docs/INSTALL.md:3402-3404`). Bind the blob listener's health routes before `singleton::acquire`: `/healthz` answers 200 and `/readyz` answers 503 `standby` while waiting. Not Ready keeps the pod out of the Service, which is the routing we want.

Rejected alternatives:
- *Ready standby selected out of the Service by a role label.* The pod would have to patch its own labels. `pods: patch` cannot be limited to the pod's own name, and a coordinator that can relabel pods can give a tool Job the labels the NetworkPolicies trust.
- *Ready standby that relays TCP to the active pod.* It makes `kubectl rollout status` and PodDisruptionBudgets behave, but it is throwaway code once stage 2 forwards per request. Reconsider it only if stage 2 is postponed.

**HD3. Standby mode keeps `Recreate` and has no PodDisruptionBudget.**
- A PDB counts Ready pods. With one Ready pod, any budget that protects it blocks every node drain; without one, a drain sends SIGTERM, the active releases the lock last (`server/serve.rs:389-392`) and the standby takes over within the 2 s poll.
- `RollingUpdate` with `maxUnavailable: 1` is expected to deadlock, because the new pod never becomes Ready while the old active lives (unverified, section 9). `Recreate` restarts both and one wins the lock: the same short outage as today.
- Known costs, to be documented: the Deployment shows 1/2 Ready for ever, `kubectl rollout status` and `helm --wait` do not complete, and replica-mismatch alerts fire. Stage 2 removes all three.

### Stage 2: active/active

**HD4. Leader election and peer liveness use Postgres advisory locks, not a Kubernetes Lease.**
- Each replica holds two session locks on its one dedicated connection: its own *instance lock* (`kubeclaw-coordinator-instance:<uuid>`) and, when it wins it, the *leader lock* (the existing key, `crates/store/src/singleton.rs:39-45`).
- The existing rule stays: any loss of that session exits the process with code 70 within about 8 s (`singleton.rs:121-124`, `:138-139`). So a replica that cannot prove it is alive stops writing by itself. This is the fencing mechanism for everything below.
- A peer is dead exactly when its instance lock can be taken. Before acting on that, the taker waits a fence grace of 10 s (ping interval plus ping timeout plus margin), unless the peer recorded a clean stop. This also narrows risk 417 in standby mode.
- Non-leaders poll the leader lock every 2 s on the same session and start the leader duties when they win it.

Why not a Lease: it needs new RBAC (`coordination.k8s.io/leases`), which the deployer cannot create (`deploy/reference/deployer/deployer-rbac.yaml:106` grants only `get` on Roles; `deploy/reference/admin-bootstrap.sh:38` is the only writer of RBAC). It also separates the election from the database that holds the state, so every write would need a fencing token. The advisory lock is already built, tested and documented, including its session-mode requirement (`singleton.rs:14-15`).

**HD5. A `coordinator_instance` table records the replicas.** Columns: id (the existing per-process id, `task/background.rs:292`, already the owner of turn rows at `server/loops.rs:42`), pod name, pod IP, binary version, started, last seen, draining, stopped. It is a directory for forwarding and for operators. It is never the liveness authority; the instance lock is.

**HD6. Group (a): leader-gated loops, plus compare-and-set where it is cheap.**
- Leader only: schedule firing for unhomed instances (HD9), the capability prober, retention, the three pruners, the service reaper, the task sweeper, the warm and volume sweeps, Job reconcile and reap for dead supervisors, the dead-peer sweep and the self-erase resume. A `LeaderGate` wraps each loop; a non-leader's loop reports an idle pass so `kubeclaw_loop_*` stays meaningful (`supervise.rs:23-46`).
- Every replica: `turn_lease`, the agent-run heartbeat, `turn_recovery` (own orphans only), the outbox and notice workers, `channel_outbox`, the readiness checker and the output-rule refresher.
- Belt and braces: the schedule advance becomes conditional on the `next_fire_at` that was read, in the same transaction as the turn row it already shares (`crates/store/src/schedule.rs:435-437`). A lost race is a no-op, so a homing bug cannot double-fire.
- Background Jobs get an owner: `task.supervisor_instance`. Reconcile and reap skip rows whose supervisor is alive and adopt only rows of a dead or absent supervisor. This replaces the in-flight-set test across processes (A4).

**HD7. Recovery is scoped to proven-dead owners.** Replace claim-all (A1) and `sweep_on_start` (A2) with "claim the unfinished rows of owner X after taking X's instance lock and waiting the fence grace". The decision path is the existing one (`turn/resume_decide.rs`, `take_over_for_resume`), so a dead peer's running turns are **resumed**, which fixes A5. Pending approvals are cancelled per recovered turn, which recovery already does for interrupted turns (`turn/recovery.rs:11`); whether the resume path does the same is to be confirmed in HA2. In standby mode every other owner is dead when the lock is won, so the behaviour is unchanged.

**HD8. Group (b): home each channel instance on one replica; do not distribute per-conversation state.**
A `channel_instance_home` row names the replica that owns an instance. All sessions, slots, queues, approvals, live turns, per-turn sink maps and limiters of that instance live in that one process, exactly as today.

- *Adapter connects to its home:* served locally.
- *Adapter connects elsewhere:* the receiving replica proxies the gRPC `Session` stream, starting with the adapter's own `Register` frame, to the home's normal port 9000. The home authenticates the credential itself, so there is no new trust surface.
- *No home, or the home is dead:* the receiving replica claims the home. Claiming a dead replica's home and claiming that instance's unfinished turn rows (HD7) happen in one transaction, so the replica that owns the slots is the one that resumes the turns.
- *Unsolicited work* (schedules, task follow-ups, notices) runs on the home. Delivery and notices are already gated on a local session; scheduling gains the same filter. The leader homes instances that have due work and no home.

Why this instead of shared state:
- The alternative needs a database conversation lock with FIFO hand-off, approvals decided through rows, cancel flags, an outbound relay for every frame type and a session presence table. Each replaces a tested in-memory invariant with a distributed one.
- Homing keeps `TurnControl`, `ApprovalRegistry`, `LiveTurns` and `RegistryOutboundSink` unchanged. It fixes B1, B3, B4, C9 and C10 by construction, including the revocation hazard: every session of an instance terminates on its home, so one local `revoke` severs them all, proxy legs included.
- Cost: one busy instance is served by one replica. This plan is for availability, not horizontal scale of a single instance.

Sticky routing at the Service level is not used anywhere: it cannot work for the broker (one client for all turns) or for adapters (one stream each, placed by kube-proxy).

**HD9. Requests for state owned elsewhere are forwarded as the original request.** A small reverse-proxy layer on the gateway and admin listeners forwards the unchanged request, credentials included, to the owner's pod IP with a loop-guard header. The owner runs its normal checks. A caller that sets the header itself only disables forwarding and gets the existing fail-closed refusal.
- Gateway, turn mode: owner looked up from the turn row, or the agent-run row, by the token's turn id and epoch. Ownership for one (turn, epoch) never changes, because every takeover bumps the epoch (`crates/store/src/turn.rs:523-541`), so the lookup is cacheable. Streaming responses pass through. Task and service modes need no forwarding: task mode is already checked against the row (`gateway/mod.rs:1111`).
- Admin: turn cancel, approval decide and read, conversation delete, and channel instance rotate and delete go to the owner or home. Principal erase and disable fan out to every live replica. The few reads of in-memory state (pending approvals `admin/approval_routes.rs:71`, activity detail `admin/activity_api.rs:141-217`) scatter to all replicas and merge.
- This fixes B2, B6, B7, B8, B9 and B12 and makes the per-turn budget exact again.
- Because peers exchange only public requests, mixed-version replicas are compatible whenever the public APIs are.

No LISTEN/NOTIFY is introduced. The codebase has none today, a notification is lost while the listener reconnects, and with forwarding every signal has a single addressee.

**HD10. Admin sessions move to Postgres** (`token_hash`, principal, issued, expires), the upgrade path the code already names (`admin/mod.rs:158-161`). Sessions then also survive a restart.

**HD11. Registry changes propagate by a polled generation counter**, the pattern of the output-rule refresher (`output_rules/mod.rs:207`). Each replica resets its health entries, listing cache and acks flags when the counter moves. Capability health writes are ordered by the database, not by a per-process `seq`.

**HD12. SSE and activity are merged at the serving replica.** The replica that serves a stream opens the same stream on every live peer with the caller's credential and multiplexes them. Event ids become a vector of per-source `<epoch>-<seq>` positions. A peer that goes away produces the existing `reset` and a fresh merged snapshot (`admin/sse.rs:6-11`). Buffers are still per process and are lost with their replica; that is unchanged (risk 390).

**HD13. Group (c) stays per replica**, documented as "N x", except B5 (HD10) and the items that homing makes exact again (C9, C10). No shared rate-limit store is built.

**HD14. Graceful shutdown drains.** Today running turns are cut at exit and resumed by the successor, which costs each turn one of its three resumes (`server/serve.rs:347-354`, `docs/INSTALL.md:3462-3463`); in a rolling restart a long turn could be cut more than once as its instance moves. New order on SIGTERM:
1. Mark draining, answer `/readyz` 503, and keep the listeners open for a short configurable delay so endpoints update.
2. Refuse new turns (`turn/control.rs:1251`) and release the homes of instances with no running turn, so their adapters reconnect elsewhere at once.
3. Wait for running turns up to `KUBECLAW_TURN_DRAIN_SECS` (default 0, today's behaviour).
4. Cut the rest, release leases and homes, record the clean stop, release the locks last (as `server/serve.rs:333-393` does now).

**HD15. Active mode is not configurable until the last cycle.** It is a config field without an environment variable, like `singleton_lock` (`config.rs:241-243`), until HA9 adds `KUBECLAW_HA_MODE=standby|active` (default `standby`).

## 4. Deployment

| Topic | Standby mode (after HA1) | Active mode (after HA9) |
|-------|--------------------------|-------------------------|
| Replicas | 2 | 3 recommended, 2 minimum |
| Strategy | `Recreate` | `RollingUpdate`, `maxSurge: 1`, `maxUnavailable: 0` |
| PodDisruptionBudget | none (HD3) | `maxUnavailable: 1` |
| Readiness | Ready only while holding the lock | Ready when the database is reachable, the instance is registered and its first recovery pass is done; 503 while draining |
| Service | unchanged (`deploy/base/coordinator.yaml:261-282`), no session affinity | unchanged, no session affinity |
| Placement | pod anti-affinity or topology spread across nodes | the same |
| Grace period | default | `terminationGracePeriodSeconds` = drain setting + 30 s |

- **Packaging.** `deploy/base` stays at one replica (`deploy/base/coordinator.yaml:41-50`). A new component `deploy/components/coordinator-ha` carries the HA settings, and the chart gains `coordinator.ha.*` values (`charts/kubeclaw/templates/deployments.yaml:140-145`).
- **NetworkPolicy (active mode).** Coordinator pods must reach each other on 9000, 9002 and 9003: one egress rule in `coordinator-egress` (`deploy/base/coordinator.yaml:284-286`) and `app: coordinator` as a peer in `coordinator-gateway-ingress` (`deploy/base/coordinator.yaml:404-421`). A forwarding replica is itself behind the same ingress rules, so the "9003 only from the broker" property holds transitively. The pod IP comes from the downward API.
- **RBAC.** No new coordinator permission in either mode (HD4). The PDB is a new object kind: either `admin-bootstrap.sh` creates it, or the deployer Role gains `policy/poddisruptionbudgets` (`deploy/reference/deployer/deployer-rbac.yaml:92-106` has no such rule). Recommendation: the deployer Role, because a PDB grants nothing.
- **Single-namespace mode.** Nothing in the design needs a cluster-scoped object. The existing limit of that mode (no TokenReview) is unchanged.
- **Broker and adapters.** The broker keeps calling the Service; pooled connections spread over replicas and forwarding makes any replica correct. Adapters reconnect after a dropped stream as they do after a restart today (`server/serve.rs:230-234`); nothing changes in the channel SDK.
- **Migrations.** Run at startup by whichever replica starts first, serialised by sqlx (unverified). Standby mode: the new active migrates after the old one has exited, as today.
- **Rolling-upgrade compatibility (active mode).** Old and new binaries share one schema during a rollout, so migrations must be additive for one release (expand, then contract in the next). A release that cannot comply is marked "not rolling" in the CHANGELOG and is installed by scaling to one replica first. An old binary that restarts after the schema moved is expected to refuse to start (unverified, section 9); that is fail-safe and the rollout replaces it.
- **Connections.** Each replica has its own pool plus one dedicated lock session; Postgres `max_connections` must cover N of each. The lock session still needs a session-mode connection (`singleton.rs:14-15`).

## 5. Cycles

Each cycle merges on its own. Standby mode is the only supported multi-pod shape until HA9; every cycle before that is behaviour-neutral for one active process.

### HA1: warm standby
- **Goal.** Two pods, one active, automatic failover, documented.
- **Files.** `server/db.rs`, `server/serve.rs`, `net.rs` (early health routes, `standby` readiness); `singleton.rs` (role gauge beside `kubeclaw_coordinator_singleton_held`); `deploy/components/coordinator-ha`; chart values; `docs/INSTALL.md` "High availability and restarts"; PROJECT-STATE.
- **Decisions.** HD1, HD2, HD3.
- **Tests.** Unit: the health routes answer before the lock is held and flip on acquire. e2e: extend `singleton_lock.rs` (the second pod stays not Ready and is *not* restarted for longer than the startup budget); new `ha_standby.rs`: kill the active pod during a turn, the standby serves within the bound and the turn resumes under its original id; graceful delete hands over within the poll interval.
- **Exit.** Measured failover time for graceful and forced loss recorded in INSTALL; the gate is green with the HA component on one shard.

### HA2: replica identity and dead-owner recovery
- **Goal.** Processes can tell a live peer from a dead one, and recovery touches only dead owners.
- **Files.** New migration (`coordinator_instance`); `crates/store/src/singleton.rs`, `singleton.rs` (instance lock, peer probe, clean-stop record); `turn/recovery.rs`, `crates/store/src/turn.rs` (claim by dead owner, with resume); `turn/approval_row.rs`, `server/db.rs` (drop `sweep_on_start` in favour of per-turn cancel); `config.rs` (HA mode field, tests only).
- **Decisions.** HD4, HD5, HD7, HD15.
- **Tests.** Integration with two wirings on one database (the pattern `turn/recovery.rs:14-15` mentions): a live peer's rows and approvals are never touched; a peer whose lock session is killed is recovered after the grace, its running turn resumed and its approvals cancelled; a clean stop skips the grace. Existing restart and resume suites unchanged.
- **Exit.** Standby behaviour identical in e2e; risk 417 text updated.

### HA3: leader-gated singletons
- **Goal.** Every group (a) duty runs once with several live processes.
- **Files.** `server/loops.rs`, `supervise.rs` (`LeaderGate`); `schedule/mod.rs`, `crates/store/src/schedule.rs` (conditional advance); migration for `task.supervisor_instance`, `task/background.rs`, `crates/store/src/task.rs`; `capability/probe.rs`; `retention.rs`; pruners; `secrets/lifecycle.rs`; `self_erase.rs`. Optional: label foreground Jobs with the owner instance and let the leader sweep those of dead owners (narrows risk 494).
- **Decisions.** HD6.
- **Tests.** Two wirings: a due schedule fires once and spends quota once under a forced race; a background Job started by A is neither adopted nor reaped by B while A lives, and is adopted after A dies; each leader loop passes on exactly one process; leadership moves when the leader's session is killed.
- **Exit.** Risks 203 and 229 closed in PROJECT-STATE.

### HA4: shared admin state
- **Goal.** No admin-plane state that differs between replicas.
- **Files.** Migration (`admin_session`); `admin/mod.rs`, `admin/session_routes.rs`; migration and poller for the registry generation; `capability/health.rs`, `gateway/listing.rs`, `channel/registry.rs` (acks flags); `admin/registry_routes.rs`.
- **Decisions.** HD10, HD11. The cycle starts with a grep-driven audit of every cache derived from registry tables; the list in B15 is not complete (section 9).
- **Tests.** A session issued through wiring A is valid and revocable through B and survives a restart; a manifest change through A is visible to B within the poll interval; health rows written by two processes keep database order.
- **Exit.** `docs/INSTALL.md:1575` and the ADMIN-API session text updated.

### HA5: owner forwarding
- **Goal.** A request that reaches a non-owner is served by the owner.
- **Files.** New `forward.rs` (owner lookup, cache, proxy, loop guard); `gateway/mod.rs` (turn-mode step); `admin/turn_routes.rs`, `admin/approval_api.rs`, `admin/approval_routes.rs`, `admin/delegated_decision.rs`, `admin/conversation_routes.rs`, `admin/channel_instance_routes.rs`, `admin/user_routes.rs` and `principal_erase.rs` (fan-out); scatter-gather helper for the in-memory reads; NetworkPolicy peer rules; pod IP env.
- **Decisions.** HD9.
- **Tests.** Two wirings: a gateway call with A's turn token sent to B succeeds, counts against A's budget and streams; cancel, approve and `notifications/cancelled` sent to B act on A's turn; erase through B stops a turn on A; a forged loop-guard header yields the normal refusal; an owner that died yields `turn_ended`.
- **Exit.** Risks 111 and 284 updated.

### HA6: session proxy, all instances homed on the leader
- **Goal.** The first runnable active shape: every replica serves the admin API, the gateway, blobs and background agent runs; all channel instances are homed on the leader. A leader change is a failover with warm peers.
- **Files.** Migration (`channel_instance_home`); `channel/mod.rs` (proxy at `Register`), new `channel/proxy.rs`; `schedule/mod.rs` (home filter); `turn/recovery.rs` (home takeover with the row claim); `server/serve.rs` (drain order).
- **Decisions.** HD8 with the simplest homing rule, HD14.
- **Tests.** Two wirings: an adapter attached to the non-leader gets replies, unsolicited turns and approval prompts; credential rotation through either replica severs the proxied session; leader death moves homes and resumes turns once. e2e on an HA profile with active mode forced: chat through each pod.
- **Exit.** "Multi-replica safe with leader-homed channels and leader-only singletons" holds in e2e.

### HA7: distributed homes
- **Goal.** Homes spread over replicas; losing a replica interrupts only its own instances.
- **Files.** `channel/mod.rs`, `channel/proxy.rs` (claim on attach), `turn/recovery.rs` (per-instance takeover), the leader's dead-peer sweep, `schedule/mod.rs`.
- **Decisions.** HD8 in full. No automatic rebalancing.
- **Tests.** Two adapters of one instance attached to different replicas share one queue and one running turn; killing a replica leaves the other replica's turns untouched; a drained replica's idle instances move without interrupting a turn.
- **Exit.** Risks 169 and 189 rewritten: one home per instance, guarantee kept.

### HA8: streams across replicas
- **Goal.** Approval, activity and run streams show every replica's events.
- **Files.** `admin/sse.rs` (multi-source feed, vector ids), `admin/approval_api.rs`, `admin/activity_api.rs`, `admin/delegated_stream.rs`, `admin/delegated_activity.rs`; ADMIN-API "Streams"; the approval UI repository if it parses event ids (unverified).
- **Decisions.** HD12.
- **Tests.** A stream opened on B shows a turn running on A; resume with a vector id replays per source; a dead peer gives `reset` then a merged snapshot and the stream stays open; caps still apply per caller.
- **Exit.** Risks 331 and 390 updated.

### HA9: active mode supported
- **Goal.** Operators can turn active mode on.
- **Files.** `config.rs` (`KUBECLAW_HA_MODE`, `KUBECLAW_TURN_DRAIN_SECS`, shutdown delay); the HA component and chart (RollingUpdate, PDB, grace period, anti-affinity); `deploy/reference/deployer/deployer-rbac.yaml`; metrics (role, peers, homes, forwards, takeovers); INSTALL, PROJECT-STATE, ADMIN-API, capability author guide (a failover looks like a restart to a capability), CHANGELOG upgrade rule.
- **Decisions.** Section 4.
- **Tests.** The full e2e HA suite of section 6, then one full gate with three replicas.
- **Exit.** The suite is green three times in a row; the support statement in INSTALL changes from "single instance" to the two modes.

What ships when: HA1 alone is a usable HA mode. HA2 to HA5 harden the single-active deployment and are worth having even if stage 2 stops there (sessions survive restarts, dead-owner fencing, exactly-once guards). HA6 is the first active shape; HA7 to HA9 complete it.

## 6. Testing

**Unit and integration** (per cycle above). The main tool is two `Wiring`s on one test database, which the recovery code already anticipates. Shared rules: every exactly-once test forces the race with a hook, not with timing; every liveness test kills the lock session with `pg_terminate_backend`, not the process.

**e2e HA suite** (`e2e/tests/ha_*.rs`, one minikube profile with three coordinator pods):
- *Kill mid-turn.* Force-delete the home pod while a turn waits on a slow fake-LLM response. Expect one second Start for the same turn id, one End, no duplicate tool row, and the adapter reattached elsewhere.
- *Rolling restart.* `rollout restart` under a steady chat load with the drain window set. Expect no failed turn and at most one resume per turn.
- *Singleton exactly-once.* A one-shot and a cron schedule fire once each; a background Job is started, collected and reaped once; kill the leader between ticks and check again.
- *Cancel across replicas.* Start a turn through an adapter attached to pod A, cancel through pod B's admin port, expect the cancelled End.
- *Approval across replicas.* Decide through pod B for a turn on pod A, by API and by chat code.
- *SSE continuity.* Hold a stream on pod B, kill pod A, expect `reset`, a snapshot and later events on the same connection.
- *Revocation.* Rotate a credential through pod B; the session held through pod A closes.

**Harness changes.**
- `e2e/harness-lib.sh` and the Rust harness forward to "the coordinator"; they need per-pod forwards chosen by pod name, plus the default Service forward.
- `e2e/cluster-refresh.sh:287-308` rolls and waits with `rollout status`; in standby mode that never completes, so the HA profile waits for the lock-holder gauge or for one Ready pod instead.
- `e2e/cluster-up.sh` and `e2e/shards-up.sh` gain an HA profile (the component applied, three pods). `e2e/gate.sh` runs the `ha_*` files only on that profile and lists them in `e2e/gate/whole-file-retry.txt`, because they restart pods.
- The existing suite keeps running on single-replica shards. In HA9 it runs once against the HA profile to catch tests that assume one pod (log scraping, `kubectl exec deploy/coordinator`, restart helpers).
- The host is small and flaky; the HA profile is a fourth cluster. Budget for it or run the HA suite in place of one shard.

## 7. Risks, non-goals and open questions

**New risks.**
- R1. Fencing rests on "a replica that loses its lock session exits within about 8 s" plus a 10 s grace. A process frozen for longer than that and then thawed still exits at its next ping, but a write already in flight could land. This is risk 417's shape, narrowed, not removed.
- R2. Forwarding adds a hop and a dependency on pod-to-pod reachability. A NetworkPolicy mistake shows up as `turn_ended` for a share of calls. A metric and a startup self-check against one peer are part of HA5.
- R3. Each home move interrupts that instance's running turns and spends a resume. Resume can repeat a side effect (`docs/INSTALL.md:3432-3435`). Operators with non-idempotent tools should set the drain window or `KUBECLAW_TURN_MAX_RESUMES=0`.
- R4. The stream proxy puts two processes in an adapter's path; either restarting drops the stream.
- R5. Limits in group (c) are multiplied by N. Operators who sized them for one replica must divide.
- R6. The leader is a soft hot spot (all singletons; in HA6 all channels).
- R7. Expand-and-contract migrations are a discipline, not a mechanism. One non-additive migration breaks a rolling upgrade.
- R8. Standby mode confuses tooling that expects all replicas Ready (HD3).

**Non-goals.**
- Broker HA, Postgres HA and DNS pod HA. They remain single points; INSTALL says so (`docs/INSTALL.md:3411-3419`). A broker plan is the natural follow-up.
- Horizontal scaling of one channel instance, automatic rebalancing of homes, and multi-cluster or multi-region operation.
- Shared rate limiting, durable activity buffers, and zero-interruption failover of a running turn.
- Changing the channel or capability protocols.

**Open questions for the user.**
1. Is stage 1 enough for now? It is roughly one cycle against nine.
2. Is "one instance, one replica" acceptable for the largest expected channel instance?
3. Should the drain window default to on in active mode, and at what value?
4. PDB creation: deployer Role (recommended) or admin bootstrap?
5. Is an N-1 schema compatibility rule acceptable for releases, given `v0.1.0` is not tagged yet?
6. Should the login limiter move to Postgres with the sessions (HA4), or stay per replica?

**PROJECT-STATE risks this plan closes or changes.**

| Risk | Effect |
|------|--------|
| 111 | Closed by HA5 and HA7: the budget is exact again and tokens reach the owner; the live set stays per owner by design |
| 169, 189 | Rewritten by HA7: slots are per home replica and each instance has one home; the guarantee holds with N replicas |
| 203 | Closed by HA3 (supervisor ownership) |
| 229 | Closed by HA3 and HA4 (leader-only prober, database ordering) |
| 284 | Closed by HA5 (erase and disable fan out) |
| 292, 420, 440 | Text changes: "one replica" is no longer the reason; the per-process caps of 440 become N x |
| 331 | Closed by HA8 |
| 390 | Changed by HA8: visible across replicas, still lost with the replica that held the buffer |
| 417 | Narrowed by HA2 (fence grace before any takeover) |
| 443 | Changed by HA1 and HA6: a successor is already running; the 25 s detection of a lost node stays |
| 494 | Narrowed if the optional Job sweep of HA3 is built |
| 195, 218, 496, 500 | Changed: per-replica limits are documented as N x |
| 316 | Changed: per-pod counters now need summing; guidance added |
| 285, 287, 342, 254 | Unchanged in substance: in-memory per home, reset when the home moves |
| 444, 478, 480 | Unchanged, but reached more often: every home move is a restart for the turns it cuts |
| un-numbered delivery race (`docs/PROJECT-STATE.md:2732`) | Stays unreachable: one delivery worker per home |

## 8. As built

Nothing yet.

## 9. Unverified

These were not confirmed by reading code or by running anything. Each is assigned to the cycle that must check it first.

- sqlx's migrator takes its own advisory lock and refuses to run when the database holds a migration the binary does not know. From knowledge of sqlx, not from this repository; `crates/store/src/lib.rs:88-91` only shows the default `run` call. (HA1, HA9)
- The Deployment controller deadlocks a `RollingUpdate` with `maxUnavailable: 1` when the new pod can never become Ready, and removes unready old pods first. From knowledge of Kubernetes, not tested. (HA1)
- Whether a directly admitted inbound re-checks its session's credential hash per message; only the attach and dequeue checks were found (`channel/mod.rs:763`, `:2372`). (HA6)
- Whether turn resume cancels the pending approvals of the resumed turn the way the interrupted path does. (HA2)
- Whether the service reaper's backend deletes and the startup creation of the API anchor rows (`server/wiring.rs:552`) are idempotent under concurrency. (HA3)
- The complete list of caches derived from registry tables (B15) and of admin reads of in-memory state (HD9). The lists here come from targeted greps, not an exhaustive audit. (HA4, HA5)
- Whether an agent run's gateway token can be mapped to its owner from the claims alone (`gateway/mod.rs:1088` suggests a run id is available). (HA5)
- How foreground Jobs are labelled today, and so how cheaply an owner label can be added. (HA3)
- Whether the approval UI and other SSE clients treat event ids as opaque. (HA8)
- Line numbers for comment-heavy YAML were taken from `grep -n` on the files at cc2038f8; ranges are approximate to within a few lines.
- No measurement exists for failover time, forwarding latency or the extra database connections. The numbers in this plan are derived from constants in the code.
