# V2 coordinator active/active high availability

Status: design, 2026-12-11. Nothing here is built. Written against `main` 5e883cfe (branch `programme/coordinator-ha`). It replaces `docs/specs/2026-12-11-v2-coordinator-ha-plan.md` (homing, channel proxy, standby mode, vector event ids and HTTP fan-out are rejected). Code was read, not run. Paths are relative to `crates/coordinator/src/` unless they start with `crates/`, `deploy/`, `docs/` or `e2e/`. Facts come from the plan, its expert review and a re-read of the code; section 10 records what was checked.

**User request (verbatim):**
1. "Merge this, then Task a fable subagent to make a plan so that kubeclaw coordinator can be run with multiple replicas in a high availability mode"
2. On the plan's questions: "1. I'd like active active, 2. I'd like channels to be served by arbitrary replicas not a specific one, 3. Not sure, 4. Deployer, 5. Breaking changes are currently fine, 6. Move into postgres"
3. On the review's questions: "1. Fencing, 2. Full stop, 3. Yes, 4. Agreed, 5. Sure, 6. No build the full active/active. Rewrite the design, then Deliver this using auto-develop"

Reading of answer 3: 1 database fencing, not timing alone; 2 a release that carries a migration is installed with a full stop; 3 detect and refuse a transaction-mode pooler; 4 listener and peer TLS are documented as unsupported in active mode at first; 5 chunks are dropped when the adapter's session is on another replica (the End carries the full text); 6 no interim standby mode.

## 1. Goal and non-goals

**Goal.** N coordinator replicas (2 minimum, 3 recommended) are all Ready and all serve: admin API, gateway, blobs, channel sessions, schedules, background runs. The loss of a replica interrupts only the turns it was running, and those resume on a peer. A rolling restart cuts a long turn at most once. A single replica keeps working, with unchanged behaviour, after every cycle.

**Non-goals.**
- Postgres HA, broker HA, DNS HA. They stay single points (`docs/INSTALL.md:3411-3419`). Postgres failover is handled only as "everything restarts" (HA-D25).
- TLS between peers, and active mode with listener TLS (HA-D24).
- Standby mode in any form (HA-D26).
- N-1 schema compatibility: a release with a migration is a full stop (HA-D6).
- Horizontal scaling of one channel instance beyond what falls out of the design; automatic rebalancing; multi-region.
- Shared rate limiting, durable activity buffers, zero-interruption failover of a running turn.
- Changing the channel or capability wire protocols other than additive fields.

## 2. Principles

P1. **The turn is the unit of ownership.** A turn row already carries `owner_instance`, `lease_until` and `execution` (`crates/store/src/turn.rs:97-103`). Nothing is homed on a replica by channel instance or conversation.
P2. **Rows are truth.** Every cross-replica decision (who owns, who may run, who decided, what was cancelled) is made by a statement on a row. Memory on one replica is a cache or an executor behind that statement.
P3. **NOTIFY is only a wake-up.** Every wait has a poll fallback of at most 2 s. A lost notification costs latency, never correctness (HA-D8).
P4. **Single replica keeps working after every cycle.** Each cycle is behaviour-neutral for `KUBECLAW_COORDINATOR_MODE=single` (the default), and its tests run in both modes where the code path differs.
P5. **Active mode is unreachable from configuration until R11.** Until then the mode is a config field with no environment variable, as `singleton_lock` is today (`config.rs:241-243`), so tests can force it and operators cannot.
P6. **Fence in the database, detect with locks.** Safety comes from owner and execution predicates on writes and from lease self-stop (HA-D2). The advisory locks are a fast detector, not the safety argument.

## 3. State inventory and HA treatment

Treatment key: **shared** = moved to Postgres rows; **owner** = stays in the owning replica's memory, other replicas forward or read the row; **approx** = per replica, effective limit N x, documented; **leader** = runs on one replica at a time; **cas** = safe on every replica through a compare-and-set or `SKIP LOCKED`; **none** = already multi-process safe.

| # | State or duty | Where | Treatment | HA-D |
|---|---------------|-------|-----------|------|
| 1 | Startup claim-all of foreign turns | `server/serve.rs:159-183`, `turn/recovery.rs`, `crates/store/src/turn.rs:545-570`, test flag `config.rs:236-239` | replaced by dead-owner recovery | D5 |
| 2 | `sweep_on_start` cancels every pending approval | `turn/approval_row.rs:303-311`, `server/db.rs:62` | replaced by per-turn cancel for dead owners | D5 |
| 3 | Periodic recovery ends a dead peer's turns `interrupted`, never resumes | `turn/recovery.rs` (`PASS_EVERY`) | resumes (dead-owner recovery) | D5 |
| 4 | Turn row writes (`mark_running`, `end`) carry no owner predicate | `crates/store/src/turn.rs:386-427` | **shared**, fenced | D2 |
| 5 | Lease renewal failure only logs | `turn/durable.rs:349-385` | self-stop as `Fenced` | D2 |
| 6 | Transcript appends of a turn | `crates/store/src/conversation.rs:695-880`, `turn/mod.rs:1524` | fenced through the guarded helper | D2 |
| 7 | Singleton lock ping shares one connection mutex with other statements | `singleton.rs:136-141`, `:395-404` | ping on its own connection | D3 |
| 8 | Transaction-pooler blindness | `singleton.rs:14-15` | detected, refused | D4 |
| 9 | Schedule firing (plain `SELECT`, in-memory slot, unconditional advance) | `schedule/mod.rs:265-281`, `:460`; `crates/store/src/schedule.rs:240-255`, `:437-462` | **cas** | D7 |
| 10 | Background Job reconcile and reap (in-flight set test) | `task/background.rs:84-104`, `:908-921`, `:1036-1049` | **leader** + supervisor owner column | D7 |
| 11 | Capability prober and health `seq` | `capability/probe.rs:156-179`, `capability/health.rs:268-280` | **leader**; database-ordered writes | D7 |
| 12 | Retention, pruners, task sweeper, warm and volume sweeps, service reaper | `retention.rs:549`, `channel/mod.rs:2877`, `:2912`, `turn/approval_row.rs:315`, `task/sweep.rs`, `task/warm_sweep.rs`, `task/volume_sweep.rs`, `secrets/lifecycle.rs:242` | idempotent deletes stay **cas**; sweeps that act outside a transaction are **leader** | D7 |
| 13 | Interrupted self-erase resume | `server/serve.rs:196-198` | **leader** | D7 |
| 14 | Lifecycle, task-event, hook, parked, service notice outboxes | `lifecycle.rs:351`, `task/events.rs:369`, `crates/store/src/task_event_outbox.rs:118-129`, `hook_notice.rs`, `parked_notice.rs`, `secrets/notice.rs` | none (`SKIP LOCKED`, gated on a local session) | D16 |
| 15 | Agent runs (owner, lease, fenced writes, self-stop) | `task/background.rs:104`, `:476-520`; `admin/agent_run_api.rs:55`, `:753-779` | none; the model for turns | D2 |
| 16 | Conversation slot, queue, cancel tokens (`TurnControl`) | `turn/control.rs:1-7`, `:22-28` | **shared** authority, **owner** executor | D9, D10 |
| 17 | Live-turn set, nested budget, agent slots, end watch, approval context, unpersisted attachments | `turn/live.rs:1-5`, `:253`, `:288`, `:336`; `gateway/mod.rs:1099`, `:1350`; `gateway/mcp.rs:1427`; `gateway/nested_approval.rs:44` | **owner**; gateway turn-mode calls forwarded | D11 |
| 18 | Per-turn refused-approval memory | `turn/approval.rs:1213-1217` | **owner**; lost on resume, harmless | D11 |
| 19 | Pending approvals of live turns | `turn/approval.rs:819-825`, `:972`; `turn/approval_row.rs:150-200`; decision at `admin/approval_api.rs:389-397` | **shared** CAS on the row | D12 |
| 20 | Approval SSE journal and ids | `turn/approval.rs:819-825`, `admin/sse.rs:200-234` | **shared** ordered `approval_event` | D13 |
| 21 | Activity hub (buffers, summaries) | `activity/mod.rs:1-3`, `:35-37`; `admin/activity_api.rs:178-243` | **owner**; list from `turn`; detail and stream forwarded | D14 |
| 22 | Channel sessions, current-session pin, supersede, promotion | `channel/registry.rs:150-181` (`pending`, `delivered`, `stored_sent`, `next_session`) | **shared** presence table | D15 |
| 23 | Outbound buffer and `(turn_id, kind)` dedupe | `channel/registry.rs:20`, `:41-49`; `channel/sink.rs:56-71` | durable outbox for must-deliver; best-effort dropped | D16 |
| 24 | Only Ends of `acks` instances are durable | `channel/outbox.rs:1-6`, `channel/sink.rs:69-70` | outbox for every must-deliver frame | D16 |
| 25 | Arrival-order gate per session | `channel/gate.rs:1-20` | per session; cross-session order by admission lock | D9, D15 |
| 26 | Credential revocation (rotate, delete) | `channel/registry.rs:675`; `admin/channel_instance_routes.rs:650`, `:711` | **shared** generation + notify + re-check | D18 |
| 27 | Per-message credential re-check | `channel/mod.rs:763`, `:2372` (attach and dequeue only; directly admitted inbounds do not re-check) | added on admit | D18 |
| 28 | Admin sessions | `admin/mod.rs:152-173`, `admin/session_routes.rs:431` | **shared** `admin_session` | D19 |
| 29 | Login limiter, failed approval-code limiter | `admin/login_limiter.rs:1-25`, `turn/approval.rs:344` | **shared** (Postgres) | D19 |
| 30 | `/mcp` in-flight cancel registry (turn, task, service scopes) | `gateway/inflight.rs:1-11` | turn scope follows forwarding; others broadcast | D21 |
| 31 | Registry-derived caches (health, listing, acks flags) | `admin/registry_routes.rs:833`, `:996`; `gateway/listing.rs:20-47`; `channel/registry.rs:176-178` | polled generation counter, 5 s | D20 |
| 32 | Gateway pools, `via` caps, service window, refusal and probe audit limiters, exchange buckets, egress ingest limits, usage reservations, SSE and long-poll caps, blob semaphores, LLM cooldown, JWKS cache, delegation cache, device and `/secret` limiters, health breaker | `gateway/permits.rs`, `gateway/service_window.rs`, `registration.rs:28-32`, `gateway/exchange.rs:394`, `gateway/egress_events.rs:107-117`, `usage.rs:666-668`, `admin/sse.rs:36-38`, `blob.rs:220`, `llm/router.rs:40`, `auth/oidc.rs:167`, `delegation.rs:385`, `channel/device.rs:33`, `secrets/chat.rs:147` | **approx** (N x) | D20 |
| 33 | Metrics (per-pod counters, backlog gauges sampled by every pod) | `outbox_metrics.rs:132`, `singleton.rs:40-43` | **approx**; dashboards sum | D20 |
| 34 | Signing keys, catalog, service policy (mounted files) | `deploy/base/coordinator.yaml:205-215`, `:248-258` | per replica; rotation restarts all | D20 |
| 35 | Listener TLS (one certificate, no client auth) | `net.rs:250-296`, `config.rs:291-320`, `deploy/base/coordinator.yaml:218-224` | refused in active mode | D24 |
| 36 | Postgres restart or failover | `singleton.rs:6-9` | all replicas exit 70 | D25 |
| 37 | Rolling restart against the resume cap | `docs/INSTALL.md` (resume text), `KUBECLAW_TURN_MAX_RESUMES` default 3 | version-aware claiming + drain | D6, D22 |
| 38 | Migrations run by every starter; old binary against a newer schema | `server/db.rs:48`, `crates/store/src/lib.rs:88-91` | full stop, enforced | D6 |
| 39 | Readiness checker, `LISTEN` connection, lock connection | `config.rs:155-156` | counted in pool sizing | D23 |

Checked and needing nothing: blobs (rows, `blob.rs:28-29`); egress ingest write (one transaction-level advisory lock, `crates/store/src/egress.rs:9-10`); OIDC (verification only); quota, volume, schedule and audit locks (transaction-level advisory locks in the store); inbound dedupe (`inbound_seen`, `crates/store/src/inbound.rs`).

## 4. Design decisions

Every decision below carries the decision-log row it implements. Schema names are proposals; migrations are numbered from `0110`. All new tables and columns are additive in the schema sense, but the release carrying them is a full stop (HA-D6).

### HA-D1. The turn is the unit of ownership (row 1)

- **Rule.** A turn runs on exactly one replica, named by `turn.owner_instance` while `lease_until` is in the future. Ownership changes only by `take_over` / `take_over_for_resume` (`crates/store/src/turn.rs:523-541`, `:580-583`), which bump `execution`. No replica owns a channel instance, conversation or session.
- **Schema.** None new. `execution` is the single name for the epoch (the plan's "epoch" is dropped).
- **Failure.** An owner that dies leaves its rows to dead-owner recovery (HA-D5); a partitioned owner is fenced (HA-D2).

### HA-D2. Database fencing and lease self-stop (row 2)

- **Rule.** Every write an owner makes for a turn carries `owner_instance = $me AND execution = $n`. The writes: `mark_running` (`crates/store/src/turn.rs:391`), `end` (`:415`), `release`, resume-record updates, transcript and message appends for the turn (`crates/store/src/conversation.rs:695-880`), approval row writes for the turn (HA-D12), lease renewal. A guarded write that affects zero rows returns `Fenced`, and the caller stops the turn locally without further writes.
- **Guarded-write helper.** `store::turn::fence(conn, turn_id, owner, execution) -> Result<(), Fenced>` runs `SELECT 1 FROM turn WHERE id=$1 AND owner_instance=$2 AND execution=$3 AND state <> 'ended' FOR SHARE`. Multi-statement writes (transcript append plus counters) call it first in the same transaction, so a takeover (`UPDATE ... FOR UPDATE` row lock) is serialised against them. Single-statement writes add the predicate inline. There is one helper per transaction, no ad hoc predicates.
- **Recovery path.** `claim_lapsed` and recovery end rows only after `take_over` in the same transaction (`turn/recovery.rs:282`, `:290`), so the new owner passes the predicate. `end` by an admin cancel of a row owned elsewhere goes through `cancel_requested_at` (HA-D10), never a direct `end`.
- **Lease self-stop.** `spawn_lease_loop` (`turn/durable.rs:349-385`) records the time of the last renewal that returned every live row of this owner (`renew_leases` returns the renewed ids). A turn whose row is not in the renewed set, or whose last confirmed renewal is older than `LEASE - RENEW_EVERY` (lease 60 s, renewal 20 s, `turn/durable.rs:21-23`), is stopped locally as `Fenced`, exactly as `heartbeat_once` does for runs (`task/background.rs:494-516`). The renewal statement carries a client-side timeout shorter than the lease; a timeout counts as unconfirmed.
- **Failure.** A frozen or partitioned replica that thaws finds its next write rejected and stops that turn. Its in-flight external side effects are not undone (section 8).
- **Hazards.** A guarded write inside a long transaction can wait on the row lock held by a taker; the wait is bounded by the statement timeout of the pool and ends as `Fenced`.

### HA-D3. Liveness: instance lock, lease, ping on its own connection (rows 3, 2)

- **Rule.** Each replica holds one session advisory lock `hashtextextended('kubeclaw-coordinator-instance:<uuid>', 0)` on a dedicated `PgConnection` outside the pool, as the singleton lock is held today (`singleton.rs:152-155`, `:244-268`). A peer is dead exactly when `pg_try_advisory_lock` on that key succeeds (the taker unlocks at once on the same connection). The lease is the safety net when a frozen process keeps its kernel-answered keepalive (the lock stays held but renewals stop; only lease expiry frees the rows).
- **Ping bound.** The lock connection runs nothing but the ping. Today the ping takes the connection mutex outside its timeout (`singleton.rs:395-404`), so any other user of the connection stretches the 8 s bound (`ping_every` 3 s + `ping_timeout` 5 s, `:136-141`). In active mode the leader poll and peer probes use a second dedicated connection (the **probe connection**), never the lock connection. Loss of either connection exits 70 within the bound; a lost lock session cannot be re-taken in place (`singleton.rs:6-9` reasoning stands).
- **Keepalives.** `set_keepalives` (`crates/store/src/singleton.rs:30-37`) applies to both connections; a half-open TCP session is detected in about 25 s.
- **Failure.** Lock session lost: exit 70, the instance row is left `stopped_at NULL`, peers see the lock free and recover. Clean stop: the replica writes `stopped_at` then releases the lock last (the order of `server/serve.rs:389-392`).
- **Docs.** `docs/PROJECT-STATE.md:2523` ("about 8 s") and `docs/INSTALL.md` ("about 15 s") disagree; both are rewritten to the derived figures in R1.

### HA-D4. Startup ordering and the pooler self-check (rows 3, 5)

- **Rule (active mode).** In order: (1) open the lock connection and the probe connection; (2) pooler self-check; (3) take the instance lock; (4) open the pool, take the migration decision (HA-D6); (5) insert the `coordinator_instance` row; (6) only then start dead-owner recovery, loops and listeners. A replica owns nothing (no turn row, no lease, no outbox claim) before steps 3 and 5 are both done. A row visible before its lock is held would look dead.
- **Pooler self-check.** On the lock connection: `SELECT pg_backend_pid()`, take a test session lock, then in a second statement `SELECT 1 FROM pg_locks WHERE locktype='advisory' AND pid = <pid> AND granted`. If the lock is not there (a transaction pooler moved the statements across backends), refuse to start with an error naming the pooler requirement, exit 70. Also run in single mode, as a warning only (single mode today does not detect it).
- **Schema.** `coordinator_instance(id uuid primary key, pod_name text, pod_ip text, gateway_port int, admin_port int, grpc_port int, tls boolean, binary_version text, schema_version int, mode text, started_at timestamptz, last_seen_at timestamptz, draining boolean default false, stopped_at timestamptz)`. `id` is the existing per-process instance id (`task/background.rs:292`, owner at `server/loops.rs:42`). `last_seen_at` is touched by the lease loop for operators; it is not the liveness authority.
- **Single mode.** Keeps the blocking singleton lock first (`server/db.rs:35-62`) and also registers a row after migrations. Active mode replaces the blocking acquire by the instance lock plus a non-blocking leader try (HA-D7).

### HA-D5. Dead-owner recovery with resume (row 20)

- **Rule.** Replace `claim_all_foreign_unfinished` and `sweep_on_start` (`crates/store/src/turn.rs:545-570`, `turn/approval_row.rs:303-311`) with: an owner X is dead when its instance lock is takeable, or its row has `stopped_at` set, or the turn lease has lapsed. A replica claims `state <> 'ended'` rows of dead owners with `FOR UPDATE SKIP LOCKED` (the `claim_lapsed` shape, `crates/store/src/turn.rs:493-541`) and decides with the existing resume path (`turn/resume_decide.rs`, `take_over_for_resume`). A running turn is **resumed**, not ended `interrupted` (the periodic pass today always ends it, `turn/recovery.rs:11-12`).
- **Fast and slow path.** Fast: the recovery pass probes the instance lock of each distinct foreign owner it sees (bounded; probe connection). Slow: the existing lapsed-lease pass. No fence grace is needed: the old owner is fenced by HA-D2 whatever it does after the claim.
- **Approvals.** Pending `approval_request` rows of a recovered turn are cancelled in the recovery transaction by `approval_request` CAS (HA-D12); `sweep_on_start` is deleted. Whether resume already cancels the resumed turn's pending approvals is in section 10.
- **Preference.** A replica that holds a session for the turn's instance claims first (a short stagger: 0 s for such a replica, 2 s for the others). Not required for correctness.
- **Self-erase and other startup tasks.** The startup claim-all test flag (`config.rs:236-239`) is removed; tests that ran two `Wiring`s with `startup_claim_all=false` now run the real path.
- **Failure.** Two replicas racing for one row: `SKIP LOCKED` plus the `execution` bump make one win. The loser's later writes are fenced.

### HA-D6. Version-aware claiming and the release rule (rows 23, 28)

- **Rule.** `coordinator_instance` records `schema_version` (the highest embedded migration number) and `binary_version`. At startup, before migrating, a replica reads the live peers (rows whose instance lock is held). If any live peer has a different `schema_version`, and this binary has migrations the database lacks, it **refuses to migrate**: exit 70 with "release carries a migration; scale the coordinator to zero and start it again". If the database holds a newer schema than this binary (a stale old pod restarting), it exits with "newer schema, binary too old" before serving (this also covers sqlx refusing unknown migrations; section 10).
- **Version-aware claiming.** A replica does not claim resumable `running` rows while a live peer registers a higher `(schema_version, binary_version)`. During a rolling update of a migration-free release, old pods therefore leave recovery to new pods, so a turn is cut at most once (by its own pod's drain) rather than once per pod it lands on. Ended-row work and non-resumable cleanup are not gated.
- **Release rule.** Releases that carry a migration are installed with a full stop (`replicas: 0` then up, or the Recreate override documented in INSTALL). Migration-free releases roll. The rule is enforced by the startup check, not only documented. The CHANGELOG marks each release `stop` or `roll`.
- **Failure.** The check can race with a starting peer; the instance lock plus row visibility order (HA-D4) makes a live peer visible once it passed step 5, and sqlx serialises the migrations themselves.

### HA-D7. Singletons: leader gate, schedule CAS, no gate where a CAS suffices (row 4)

- **Leader lock.** The existing key (`crates/store/src/singleton.rs:39-45`) becomes the **leader lock** in active mode. Every replica tries it non-blocking every 2 s on the probe connection; the winner holds it as a session lock until its session dies. A leader that loses the probe connection exits 70 (same loss action as the lock connection).
- **Gated (leader only), because the work is outside a transaction:** capability prober (`capability/probe.rs:156-179`), Job reconcile and reap (`task/background.rs:908-921`, `:1036-1049`), warm sandbox and volume sweeps, service reaper (`secrets/lifecycle.rs:242`), self-erase resume (`server/serve.rs:196-198`), task sweeper notifications, retention conversation step (takes in-memory slots, `retention.rs:15`). A `LeaderGate` wraps each loop; a non-leader pass reports idle so `kubeclaw_loop_*` stays meaningful (`supervise.rs:23-46`).
- **Not gated:** notice and outbox workers (`SKIP LOCKED`), idempotent pruners and retention store classes, turn lease and recovery, the readiness checker.
- **Schedule CAS.** The advance of `next_fire_at` becomes `UPDATE ... WHERE id=$1 AND next_fire_at = $read` in the same transaction as the running turn insert (`crates/store/src/schedule.rs:435-437`, `:437-462`); zero rows means another replica fired it, and this replica rolls back. The conversation slot comes from HA-D9, so two schedule fires of one conversation cannot overlap either.
- **Background Jobs.** `task.supervisor_instance uuid` records who supervises a Job. Reconcile and reap skip rows whose supervisor is alive and adopt only rows of a dead or absent supervisor (replaces the in-flight-set test, `task/background.rs:84-104`). The leader performs the adoption.
- **Prober health writes.** Ordered by a database timestamp column, not the per-process `seq` (`capability/health.rs:268-280`).
- **Failure.** Leader death: peers win the lock within 2 s plus the dead session's keepalive time (about 25 s worst case); gated work pauses for that time and nothing else does.

### HA-D8. Signal bus: NOTIFY plus poll (row 6)

- **Rule.** Each replica keeps one `LISTEN` connection (a third dedicated connection class, counted in pool sizing). Channels: `kc_cancel` (turn id), `kc_queue` (conversation key hash), `kc_approval` (approval id), `kc_outbox` (channel instance id), `kc_revoke` (channel instance id), `kc_registry` (generation), `kc_mcp_cancel` (cancel key). Payloads are short identifiers only; a handler always re-reads the row. NOTIFY is sent inside the transaction that changes the row, so it is delivered only on commit.
- **Poll fallback.** Every consumer also polls its table every **2 s** (credential re-check every 2 s too, HA-D18; registry generation every 5 s, HA-D20). A reconnect of the LISTEN connection triggers one immediate poll of every consumer. The LISTEN connection has the same 5 s statement bound; a dead LISTEN connection is reopened (unlike the lock connection, it holds no authority) and raises `kubeclaw_signal_bus_reconnects_total`.
- **Failure.** A lost notification, or a replica missing a window while reconnecting, costs up to 2 s. There is no peer HTTP for any signal.
- **Hazard.** The PgBouncer-in-transaction-mode case is already refused (HA-D4); session-mode pooling keeps LISTEN working.

### HA-D9. Conversation slots in Postgres (row 7)

- **Mutual exclusion.** Partial unique index `turn_one_running_per_conversation_idx ON turn (channel_instance_id, conversation_ref) WHERE state = 'running'`. A `queued -> running` update (`mark_running`) or a running insert (`insert_running`, scheduled and follow-up turns, `crates/store/src/turn.rs:386-407`) that would break it fails with a unique violation, which admission treats as "slot busy".
- **Queue.** `turn.queue_seq bigint default nextval('turn_queue_seq')`; queued rows of a key are ordered by it, not by `created_at`. The two caps (`MAX_QUEUED_PER_KEY` 8, `MAX_QUEUED_PER_OWNER` 4, `turn/control.rs:22-28`) are checked at admission under a per-conversation transaction advisory lock, `pg_advisory_xact_lock(hashtextextended('turn_admit:<len>:<instance>:<ref>', 0))`, the pattern of `crates/store/src/approval_notice.rs:128-135`. The same lock orders inbounds from two sessions of one instance on two replicas (the M6 case; the per-session gate, `channel/gate.rs:1-20`, still orders each session).
- **Hand-off.** `turn.admitted_by uuid` names the admitting replica. That replica keeps the waiter and runs the turn when promoted. When a running turn ends, the ender's transaction does `NOTIFY kc_queue`; the admitter's waiter promotes its row with `UPDATE ... WHERE id=$1 AND state='queued' AND queue_seq = (SELECT min(...))`. Fallback claim: a queued head row whose admitter is dead, or which has not been promoted within 5 s of the slot becoming free, is claimed by any replica through the recovered-inbound path (`turn/recovery.rs:6-9`), which takes it over and runs it.
- **Executor.** `TurnControl`'s in-memory slot/queue/cancel structure stays as the per-replica executor, with the database check placed in front of it. It is the most-tested invariant in the coordinator and is not rewritten.
- **Failure.** Admitter dies with queued rows: the fallback claim runs them in `queue_seq` order. Two replicas try to promote one row: the CAS gives one winner.
- **Hazards.** Release the slot before the next promotion in the same transaction as `end` where possible, so there is no window with a free index and no promotion trigger (the notify plus 2 s poll closes any remainder).

### HA-D10. Cancel, erase and delete as row flags (row 8)

- **Rule.** `turn.cancel_requested_at timestamptz`, `turn.cancel_requested_by uuid`. Admin cancel (`admin/turn_routes.rs:130`), conversation delete (`channel/delete.rs:41`), principal erase and disable (`principal_erase.rs:149`) and a user `/stop` (`channel/mod.rs:1950`) set the flag with one `UPDATE ... WHERE state <> 'ended'` and `NOTIFY kc_cancel`. The owner cancels its local token on the notify or its next 2 s poll of its own running rows; the resume gate reads the flag, so a cancel survives an owner failover (a resumed turn that has the flag ends `cancelled` instead of running). A queued row with the flag is ended by whoever sees it first.
- **Failure.** Owner gone: the flag is honoured by the recovering replica. A cancel and a normal end racing: the first `end` wins, `end` stays `state <> 'ended'` guarded.
- **No HTTP to the owner.** Same-process cancels keep the direct local call as a fast path in addition to the row.

### HA-D11. Live turn state stays on the owner; gateway calls are forwarded (row 9)

- **Rule.** `LiveTurns`, nested budgets, agent slots, end watch, approval context and unpersisted attachments (`turn/live.rs`) stay in the owner's memory. A turn-mode gateway request that reaches a non-owner is forwarded there. Task and service modes read rows (`gateway/mod.rs:1111`) and are served locally.
- **Owner lookup.** `turn.owner_instance` and `execution` joined to `coordinator_instance` (pod IP and ports). The cache key is `(turn_id, execution)`, which never changes owner (every takeover bumps `execution`), with a 30 s positive cap. A request for a turn nobody owns, or whose owner is not alive, answers `turn_ended` as today (`gateway/mod.rs:1099-1103`).
- **Forwarding rules.**
  1. **Verify the token first.** The forwarder validates the delegation token (signature, expiry, mode) before any database lookup or peer connection, so it is not an unauthenticated amplifier.
  2. **Headers.** Pass `x-kubeclaw-delegation`, `x-api-key` and `x-kubeclaw-token` and everything else unchanged; the broker strips `Authorization` (`gateway/egress_events.rs:13-17`) and the forwarder **never adds** `Authorization`.
  3. **One hop.** The forwarder adds `x-kubeclaw-forwarded: <instance id>`. A coordinator that receives this header never forwards; if it is not the owner it answers `turn_ended`. A caller who sets the header itself only disables forwarding and gets the existing refusal.
  4. **Timeouts.** Connect timeout 2 s; no total timeout on streams. Request and response bodies (up to 64 MiB, `blob.rs:28`) and long streams are streamed, never buffered.
  5. **Permits.** A forwarded call consumes a permit on the forwarding replica and on the owner (`gateway/permits.rs`); the pools are sized with that in mind.
  6. **Owner dies mid-request.** The stream ends; the caller sees the existing `turn_ended` on its next call. A connect failure answers `turn_ended` at once.
  7. **Audit.** The owner audits as today; the forwarder records a metric (`kubeclaw_gateway_forwarded_total{result}`), not an audit row.
- **Trust.** The peer NetworkPolicy lets coordinators reach each other on the gateway port. A coordinator already holds the signing keys, so a coordinator peer is no new trust (HA-D23). The gateway listener is plain HTTP, so forwarding is unaffected by listener TLS (HA-D24).
- **Coupling.** A forwarder restart cuts calls it was forwarding for healthy owners; those calls fail like any gateway restart and are retried by the tool layer.

### HA-D12. Approvals decided through rows (row 10)

- **Rule.** The `approval_request` row is the decision authority for live approvals, as it already is for parked ones (`admin/approval_api.rs:396-397`, `crates/store/src/approval_request.rs`). Any decision (API, UI, `/approve`, `/deny`, delegated, expiry) is one CAS `UPDATE approval_request SET state=$new, ... WHERE id=$1 AND state='pending'`; the first writer wins and the others see `Decided`/`Lost`. The owner's waiter (and nested waiter, `gateway/nested_approval.rs:44`) learns of the outcome by `NOTIFY kc_approval` plus a 2 s poll of its own pending ids. Expiry by the owner uses the same CAS, which removes the `row_view` `record_failed` hazard (`admin/approval_api.rs:163`).
- **Approval writes of a turn are fenced** (HA-D2): a creation by a stale owner is refused.
- **Chat code.** `/approve CODE` today first asks the in-memory registry and falls back to a parked-row lookup by `channel_code_hash` (`channel/mod.rs:1604`, `crates/store/migrations/0080_approval_notice.sql:25`). Live rows do not store the code hash (section 10), so live approvals created on another replica cannot be found. R8 populates `channel_code_hash` on live approval rows (with the arguments digest) and the chat path resolves live rows by the same lookup (`find_parked_by_code` generalised to live rows of the principal), with the same failure texts and no oracle.
- **Code limiter.** The failed-code limiter (`turn/approval.rs:344`) moves to Postgres with the login limiter (HA-D19).
- **Failure.** Decision on replica B for a turn on replica A: B commits the CAS and notifies; A's waiter wakes within 2 s. A dies before it learns: recovery of the turn (HA-D5) cancels still-pending rows; decided rows are read by the resumed turn.

### HA-D13. Ordered approval events (row 11)

- **Rule.** `approval_event(id bigint primary key, approval_id uuid, kind text, principal uuid, created_at timestamptz, payload jsonb)`. Rows are inserted under one transaction advisory lock (`pg_advisory_xact_lock(hashtextextended('approval_event', 0))`) with `id` taken from a sequence inside the lock, so sequence order equals commit order. `id` is the SSE event id everywhere; any replica serves any resume by `id > last_event_id` from the table (`admin/sse.rs:200-234`; the epoch token at `:223` becomes constant). `NOTIFY kc_approval` wakes streams; a 2 s poll covers a lost wake-up. The journal in memory (`turn/approval.rs:819-825`) is removed in favour of the table; the registry still emits to the local waiter directly.
- **Failure.** Failover no longer produces `reset {restart}`. Retention prunes events older than the approval retention.
- **Compatibility.** The UI (`kc-approval-ui`) treats ids as opaque strings (to confirm, section 10); a numeric id is a breaking change accepted by the user.

### HA-D14. Activity: list from rows, detail from the owner (row 12)

- **Rule.** Buffers stay in memory on the turn's owner. `GET /v1/activity/turns` lists from the `turn` table (so every replica lists every turn) with the summary the row can supply; a field only the hub holds (event counts) is shown only on the owner and is `null` elsewhere. `GET /v1/activity/turns/:id` and the per-turn event stream are forwarded to the owner by the HA-D11 rules, over the admin listener, with the caller's admin session passed unchanged (sessions are in Postgres, HA-D19, so any replica authenticates it). A cross-turn firehose, if the shape of `admin/activity_api.rs` has one (the file has `list_route`, `get_route`, `events_route`; the last takes an optional `turn` filter, `:408-440`), scatter-gathers over live peers with a per-peer 2 s timeout and a merged cursor of `(turn, seq)`.
- **Failure.** An owner that dies loses its buffers (unchanged, risk 390); the stream ends and the list shows the turn recovered or ended.

### HA-D15. Adapter sessions attach anywhere; `channel_session` presence (row 13)

- **Rule.** An adapter attaches to whichever replica the Service chooses. `channel_session(session_id uuid primary key, channel_instance_id text, instance uuid references coordinator_instance, attach_seq bigint, features jsonb, credential_hash text, attached_at timestamptz)`. `attach_seq` comes from a sequence. The **current session** of an instance is the row with the highest `attach_seq` whose coordinator instance is alive; supersede and promotion (`channel/registry.rs:150-181`) are computed from the table, with the in-memory registry holding only the live gRPC handles of this replica's sessions.
- **Features.** `acks` and the other capability flags are recorded per session, so `acks` decisions (`channel/registry.rs:176-178`) are made on the session that will actually send.
- **Order.** Inbounds from two sessions of one instance on two replicas have no order between them except the admission lock (HA-D9); this is stated, not hidden.
- **Failure.** A replica dying removes its sessions logically (its instance is dead); rows are pruned by the leader. The adapter reconnects to any replica and registers a new row; unfinished outbox rows follow (HA-D16).

### HA-D16. Outbound: must-deliver outbox, best-effort dropped (row 14)

- **Frame list.** *Must deliver* (durable, `channel_outbound`, for every instance, not only `acks` Ends, `channel/outbox.rs:1-6`, `channel/sink.rs:69-70`): `OutboundStart`, `OutboundEnd`, approval request, approval resolved, redact. *Best effort* (only when the turn's owner holds a session of the instance, otherwise dropped, as the protocol already allows, `channel/registry.rs:35-39`): chunks, thinking frames, presence, tool activity, typing.
- **Ordering rules.**
  1. One order only: outbox row id per instance. A sender never sends a newer turn's Start while an older row of that instance is unsent.
  2. The owner sends best-effort frames of a turn only after its own Start row is marked sent **on its own session**, and stops at the End row. If the Start was delivered by another replica's session, streaming for that turn is off; the End carries the full text.
  3. Delivery is at-least-once (as across a restart today). `acks` adapters dedupe; the per-process `(turn_id, kind)` set (`channel/registry.rs:41-49`) becomes a unique key on the outbox row `(instance, turn_id, kind, seq)` plus `sent_at`.
- **Sending.** The replica holding the instance's current session (HA-D15) sends rows in id order and marks them. If it is the owner it sends immediately after the insert; otherwise `NOTIFY kc_outbox` wakes the session's replica, whose existing worker sends (`channel/outbox.rs:270`) and which polls every 2 s. Expire/prune stay idempotent (`channel/outbox.rs:173-181`, `:236-256`).
- **Mid-turn move.** An adapter reconnecting to another replica mid-turn: the turn stays with its owner; remaining must-deliver frames follow through the outbox; streaming for that turn stops. Ownership moves only when the owner dies.
- **Failure.** No session anywhere: rows wait (expiry as today); the next session attaches and drains them.

### HA-D17. Where a turn runs (row 15)

- **Rule.** An inbound is admitted and run by the replica that received it, so replies need no relay in the normal case. A draining replica stores the inbound `queued` for a peer instead of running it (HA-D22). Unsolicited work (schedules, task follow-ups, notices) is fired by a replica that holds a session for the instance (the existing rule of `task/delivery.rs:637`, `:901`, `hook_notice.rs:37`, `parked_notice.rs:39`, `secrets/notice.rs:55`, extended to schedules); for an instance with no session anywhere it is fired by any replica after a 10 s delay. The schedule CAS (HA-D7) makes a race harmless.

### HA-D18. Credential revocation across replicas (row 16)

- **Rule.** `channel_instance.credential_generation bigint` is bumped by rotate and delete (`admin/channel_instance_routes.rs:650`, `:711`) in the same transaction, followed by `NOTIFY kc_revoke`. Every replica on the notify severs its local sessions of that instance whose `credential_hash` is stale (`channel/registry.rs:675`). Each session also re-checks its hash against the row every 2 s, and **every admitted inbound re-checks** (the gap today: `verified_hash_still_current` runs only at attach and dequeue, `channel/mod.rs:763`, `:2372`). Credentials are never cached across the registry-cache window (HA-D20).
- **Failure.** A lost notify: severed within the 2 s poll. A deleted instance: sessions end and the `channel_session` rows are removed by the same transaction.

### HA-D19. Admin sessions and limiters in Postgres (row 17)

- **Rule.** `admin_session(token_hash bytea primary key, principal uuid, issued_at timestamptz, expires_at timestamptz)`, the upgrade path the code names (`admin/mod.rs:158-161`). Issue, lookup and revoke (`DELETE /v1/session`, `admin/session_routes.rs:431`) are statements; the disable-time check against `"user".status_changed_at` stays (`admin/mod.rs:163-173`). Expired rows are pruned by the leader hourly. Sessions then survive restarts.
- **Limiters.** `login_limiter` (`admin/login_limiter.rs`) and the failed approval-code limiter become tables (`login_attempt(key text primary key, failures int, backoff_until timestamptz, updated_at)`, same for code keys) with the same semantics (consecutive failures, `FREE_FAILURES` 5, doubling backoff to 15 min, provisional failure on reserve). Check-and-reserve is one transaction with `SELECT ... FOR UPDATE` on the key row; a reserved attempt dropped without outcome counts as a failure. The source-IP key keeps the TCP peer rule (`admin/session_routes.rs:331-348`).
- **Failure.** Postgres unavailable: login refused (fail closed), as the authenticator needs the database anyway.

### HA-D20. Approximate limits and caches (row 18)

- **Rule.** The items in inventory row 32 stay per replica; the effective limit is N x and INSTALL documents each (risks 195, 218, 440, 496, 500 change text). Listing and registry-derived caches (health, `gateway/listing.rs`, acks flags, `admin/registry_routes.rs:833`, `:996`) are invalidated by a generation counter `registry_generation(id int primary key, value bigint)` bumped by every registry write and polled every 5 s with `NOTIFY kc_registry` as a hint (the refresher pattern of `server/loops.rs:48-49`, `output_rules/mod.rs:207`). Staleness is at most 5 s. Credentials, grants and approvals are never in these caches.
- **Metrics.** Per-pod counters are summed by dashboards; backlog gauges are sampled by every pod and not summed (`outbox_metrics.rs:132`).
- **Mounted files.** Signing keys, catalog and service policy are read at startup; a rotation restarts every pod (unchanged).

### HA-D21. `/mcp` in-flight cancel (row 19)

- **Rule.** Turn scope: the `notifications/cancelled` request is forwarded with the call (HA-D11). Task and service scope (`gateway/inflight.rs:3-7`): the receiving replica looks in its local registry; if absent it sends `NOTIFY kc_mcp_cancel` with the key `(sub, via, scope, depth, rpc_id)` hashed; every replica checks its registry and cancels a match. Best effort, no poll fallback (MCP cancellation is advisory).

### HA-D22. Drain (row 21)

- **Rule.** `KUBECLAW_COORDINATOR_DRAIN_SECONDS`: 120 in active mode, 0 in single mode (draining only lengthens the single-replica outage). On SIGTERM in active mode: (1) mark `draining` on the instance row and answer `/readyz` 503; (2) refuse new turns locally and store inbounds that arrive on this replica `queued` for a peer to claim (HA-D9 fallback), not refused; (3) close gRPC sessions that have no running turn at once so adapters move; (4) wait for running turns up to the drain window; (5) cut the rest and continue the existing sequence (`server/serve.rs:333-393`): gRPC grace 5 s (`:27`), HTTP drain up to 20 s (`crates/broker/src/shutdown.rs:31`), `shutdown_agents`, lease loop wait 3 s (`:54`), `release_leases`, `stopped_at`, instance lock release last.
- **Grace.** `terminationGracePeriodSeconds = drain + 45 s` (the fixed tail is 5 + 20 + 3 = 28 s; plus 30 s would leave 2 s before SIGKILL).
- **Rollout bound.** Three replicas replaced one at a time with a 120 s drain: about three times (120 s + startup), roughly eight minutes worst case. A turn longer than the window is cut once; with version-aware claiming (HA-D6) it is not cut again in the same rollout.
- **Failure.** SIGKILL before the end: rows lapse after one lease or are recovered at once by the instance-lock fast path.

### HA-D23. Deploy component, PDB, peer policy (rows 22, 27)

- **Packaging.** `deploy/base/coordinator.yaml` stays `replicas: 1`, `Recreate` (`:44-50`). A new opt-in component `deploy/components/coordinator-ha` sets `replicas: 3`, `strategy: RollingUpdate` (`maxSurge: 1`, `maxUnavailable: 0`), `terminationGracePeriodSeconds`, `KUBECLAW_COORDINATOR_MODE=active`, `KUBECLAW_COORDINATOR_DRAIN_SECONDS=120`, pod IP and ports from the downward API, topology spread across nodes, readiness (database reachable, instance registered, first recovery pass done, 503 while draining). The chart gains `coordinator.ha.*` (`charts/kubeclaw/templates/deployments.yaml:140-145`).
- **PDB.** A `PodDisruptionBudget` (`maxUnavailable: 1`) in the component, created by the **deployer Role**, which gains `policy` `poddisruptionbudgets` `get, create, patch` (`deploy/reference/deployer/deployer-rbac.yaml:92-106`, there is no such rule today). A PDB grants nothing.
- **Peer NetworkPolicy.** `coordinator-gateway-ingress` (`deploy/base/coordinator.yaml:404-421`) gains `{podSelector: {matchLabels: {app: coordinator}}}` on 9003 (gateway forwarding) and 9002 (activity detail forwarding); `coordinator-egress` (`:284-286`) gains coordinator to coordinator on the same ports. The trust argument: a coordinator already holds the signing keys and reaches the database.
- **RBAC.** No new coordinator permission (no Kubernetes Lease, HA-D3).
- **Connections.** Per replica: pool (`KUBECLAW_DB_MAX_CONNECTIONS`, default 10), readiness checker 1 (`config.rs:155-156`), lock connection, probe connection, LISTEN connection. Postgres `max_connections` must cover N x (pool + 4).
- **Single-namespace mode.** Nothing needs a cluster-scoped object; unchanged limits.
- **Broker.** The broker keeps one replica and calls the Service; forwarding makes any replica correct. Broker HA is a follow-up.

### HA-D24. Listener TLS refused in active mode (row 24)

- **Rule.** Startup in active mode refuses (exit 70, named error) when admin, blob or gRPC listener TLS is configured (`net.rs:250-296`, `config.rs:291-320`). The gateway listener is plain HTTP and unaffected. Documented as unsupported; a follow-up adds peer CA and name verification. `coordinator_instance.tls` records the setting for operators.

### HA-D25. Postgres restart or failover (row 25)

- **Rule.** Postgres restart or failover kills every lock, LISTEN and probe session at once. Every replica exits 70 and restarts; every running turn spends one resume. This is documented, tested (R11), and not mitigated. `KUBECLAW_TURN_MAX_RESUMES` (default 3) counts it.

### HA-D26. No standby mode (row 26)

- **Rule.** No warm-standby mode ships. The only reusable part of the rejected HA1, early health routes (`/healthz` 200 and `/readyz` 503 while starting), is built in R1 because the active startup order (HA-D4) needs them: listeners that serve only health bind first and the instance is not Ready until step 6.

### HA-D27. Mode gating and configuration (rows 27, 30; principle P5)

- **Names.** `KUBECLAW_COORDINATOR_MODE` = `single` (default) | `active`; `KUBECLAW_COORDINATOR_DRAIN_SECONDS` (`0..=600`, default 0 single / 120 active); `KUBECLAW_COORDINATOR_PEER_CONNECT_MS` (default 2000, `500..=10000`); `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS` (default 2000, `500..=10000`, test hook range); `KUBECLAW_COORDINATOR_LEADER_POLL_MS` (default 2000). Until R11 the mode is a `CoordinatorConfig` field without an environment variable (`#[doc(hidden)]`), set by tests only.
- **Single mode** runs exactly today's behaviours: blocking singleton lock first, startup claim of foreign rows (now the dead-owner path, which in single mode sees every other owner as dead), no forwarding, no signal listeners other than the local ones. Each cycle's tests assert that the single-mode suites are unchanged.

### HA-D28. Test strategy (row 29)

- Unit and integration tests per cycle (two `Wiring`s on one database are fine for logic that touches only rows).
- **Split-brain and failover tests use separate processes**: two `Wiring`s in one process share process-global statics (`registration.rs:68`, `channel/device.rs:72`, `delegation.rs:385`, the metric maps).
- Race tests force the race with a hook, never with timing; liveness tests kill the lock session with `pg_terminate_backend`, not the process, and a "frozen" replica is simulated by `SIGSTOP`.
- e2e: a dedicated HA profile with 3 replicas (R11). The host is flaky under load (`host-flaky-hardware`); a fourth cluster is optimistic, so the HA profile replaces one shard when the gate runs it.

## 5. Hazards table (review 7.4, outbound)

| Hazard | Rule | HA-D |
|--------|------|------|
| Frame order within a conversation | one order: outbox row id per instance; no newer Start before an older unsent row | D16 |
| Start through the outbox, chunks direct | owner sends chunks only after its Start row is sent on its own session; stops at End | D16 |
| Duplicate frames after failover | at-least-once; unique `(instance, turn_id, kind, seq)`; `acks` adapters dedupe | D16 |
| Adapter reconnects to another replica mid-turn | turn stays with owner; must-deliver frames via outbox; streaming for that turn stops | D16 |
| Two sessions of one instance on two replicas | presence table picks the routing target; admission lock orders inbounds | D9, D15 |
| Inbound replayed to another replica | safe: `inbound_seen` dedupe in Postgres (`crates/store/src/inbound.rs`) | D15 |
| Lost NOTIFY | 2 s poll | D8 |
| Stale owner writes after takeover | owner and execution predicates | D2 |
| Forwarder as amplifier | token verified before any lookup | D11 |

## 6. Residual risks

1. **Side effects outside Postgres are not fenced.** An LLM call, a tool Job, an egress request or a frame already sent by a replica that is later fenced cannot be undone. A resumed turn can repeat a side effect (`docs/INSTALL.md:3432-3435` already says so). Operators with non-idempotent tools set `KUBECLAW_TURN_MAX_RESUMES=0` or a longer drain.
2. **Per-replica limits are N x** (HA-D20); operators who sized limits for one replica divide.
3. **A Postgres restart costs one resume per running turn** (HA-D25).
4. **Node-loss detection is bounded below by about 25 s** (server-side keepalives), in every design; the lease (60 s) is the worst case for a frozen process.
5. **Forwarding adds a hop and a pod-to-pod dependency**; a NetworkPolicy mistake shows as `turn_ended` for a share of calls. A metric and a startup self-check against one peer are part of R10.
6. **Cross-session ordering** for two sessions of one instance is by admission order only.
7. **The leader is a soft hot spot** for gated duties; a leader change pauses them for up to about 25 s.
8. **Release discipline:** a release with a migration is a full stop (enforced at startup, HA-D6), so such a release has a short outage.
9. **Activity detail is lost with its owner** (unchanged).

## 7. Cycles

Order: R1 identity, R2 fencing, R3 recovery, R4 singletons, R5 admin state, R6 signal bus, R7 conversation slots, R8 approvals, R9 outbound, R10 forwarding, R11 active mode on. Dependencies: R2 before R3; R6 before R7, R8, R9; R7 before R9; R10 needs R1, R3 and R5; R8 needs R5 (limiter) and R6; R11 needs all. Nothing depends on a later cycle. Each cycle merges into `programme/coordinator-ha` on its own, with the gate green in single mode. R7 and R9 expect a review-and-fix cycle each.

### R1. Replica identity
- **Scope.** Migration `coordinator_instance`; instance lock before row; probe connection; pooler self-check; ping on its own connection; early health routes (listeners bind health-only first); instance row `stopped_at` on clean stop; `docs/PROJECT-STATE.md:2523` and INSTALL figures corrected; config field for the mode (no environment variable).
- **Decisions.** HA-D3, HA-D4, HA-D26, HA-D27 (field only).
- **Tests.** Unit: ping bound holds while another statement hangs on the probe connection; pooler self-check refuses a connection whose lock vanishes (simulated by running the check across a pooled connection); instance row visible only after the lock. Integration: two processes register distinct rows; `pg_terminate_backend` of the lock session makes the peer see the instance dead; clean stop sets `stopped_at`. e2e: existing `singleton_lock.rs` unchanged in single mode.
- **Single-replica.** The blocking singleton lock stays first; the new row and probe connection are added after; behaviour and exit codes unchanged.

### R2. Fencing
- **Scope.** `store::turn::fence` and guarded `mark_running`, `end`, `release`, transcript and message appends, resume-record writes, approval writes for the turn; lease self-stop as `Fenced`; renewal timeout; `turn.execution` plumbed into every writer. Split-brain test with two processes.
- **Decisions.** HA-D2.
- **Tests.** Unit: every guarded statement returns `Fenced` after a takeover; the helper serialises against `take_over` row locks. Integration: a turn whose renewals are blocked stops itself `Fenced` before the lease lapses and writes nothing afterwards. Process-level: replica A is paused (`SIGSTOP`) past the lease, B takes the row, A is resumed; A's writes are all rejected and B's turn completes once. e2e: none new.
- **Single-replica.** Predicates always match when one process owns every row; no new failure path.

### R3. Dead-owner recovery
- **Scope.** Replace `claim_all_foreign_unfinished` and `sweep_on_start` by dead-owner recovery with resume (fast path by instance lock, slow path by lease); per-turn approval cancel; remove `startup_claim_all`; staggered claim preference; periodic pass resumes.
- **Decisions.** HA-D5.
- **Tests.** Integration: a live peer's rows and approvals are never touched; a peer whose lock session is killed is recovered at once, its running turn resumed and its approvals cancelled; a stopped peer (`stopped_at`) likewise; two recoverers race for one row and exactly one resumes. Existing resume and restart suites pass unchanged. e2e: `restart_recovery.rs` unchanged.
- **Single-replica.** After a restart every other owner is dead, so recovery claims exactly what claim-all claimed.

### R4. Singletons
- **Scope.** Leader lock and `LeaderGate`; schedule CAS; `task.supervisor_instance` and adoption rule; prober and health write ordering; gated loops list of HA-D7; capability notifications once.
- **Decisions.** HA-D7.
- **Tests.** Integration: a due schedule fires once and spends quota once under a forced race; a background Job of A is neither adopted nor reaped by B while A lives and is adopted after A dies; each gated loop passes on exactly one process; leadership moves when the leader's probe session is killed. e2e: schedule and background-run files unchanged.
- **Single-replica.** The sole process always wins the leader lock; the CAS always matches.

### R5. Shared admin state
- **Scope.** `admin_session`, `login_attempt`/code limiter tables, `registry_generation` and its poller; the cache invalidations of HA-D20; leader prune of sessions.
- **Decisions.** HA-D19, HA-D20.
- **Tests.** Unit: limiter semantics identical to the in-memory tests (reuse them). Integration: a session issued on wiring A is valid and revocable on B and survives a restart; a manifest change on A is seen by B within the poll; the login limiter backs off across wirings. e2e: login and admin API suites unchanged.
- **Single-replica.** Same semantics against rows; sessions now survive restarts (a documented change).

### R6. Signal bus
- **Scope.** LISTEN connection and dispatcher; channel set of HA-D8; poll helper with the 2 s fallback and the post-reconnect poll; `kc_mcp_cancel` handler; metrics.
- **Decisions.** HA-D8, HA-D21 (broadcast half).
- **Tests.** Unit: dispatcher routes each channel; a lost notify is covered by the poll (notify dropped by a test hook, consumer still wakes within the poll). Integration: reconnect triggers one poll of every consumer; a `/mcp` cancel on A cancels a task-scope call on B. e2e: none.
- **Single-replica.** The bus runs against itself; consumers react to local notifies exactly as to their existing in-process wakeups.

### R7. Conversation slots
- **Scope.** Unique running index, `queue_seq`, `admitted_by`, admission lock, hand-off, fallback claim, `cancel_requested_at/_by` and the owner's cancel poll; `TurnControl` kept as executor.
- **Decisions.** HA-D9, HA-D10.
- **Tests.** Unit: the whole existing `TurnControl` suite unchanged. Integration (two wirings): two turns of one conversation never run at once under a forced race; queue order follows `queue_seq`; the admitter's death moves a queued head to a peer; cancel set on B stops a turn on A within the poll and survives A's death (resumed turn ends `cancelled`); conversation delete and principal erase cancel across replicas. e2e: existing conversation and cancel tests unchanged.
- **Single-replica.** The index and caps never trip against one process; the database check is a no-op.

### R8. Approvals
- **Scope.** CAS on `approval_request`; owner waiter by notify plus poll; `approval_event` table with the global-lock insert; SSE from the table; live rows store `channel_code_hash`; `/approve CODE` resolves live rows by the lookup; expiry by CAS; the `row_view` record-failed path removed.
- **Decisions.** HA-D12, HA-D13.
- **Tests.** Unit: CAS outcomes, event ids monotonic and equal to commit order under concurrent writers. Integration: a decision on B for a turn on A wakes A's waiter; `/approve CODE` on B decides A's live approval; expiry and decision racing give one winner; an SSE stream resumes on another wiring's listener from `Last-Event-ID` with no gap and no `reset`. e2e: approvals suites and the `kc-approval-ui` contract unchanged except the id format.
- **Single-replica.** Same observable behaviour; ids become numeric (documented).

### R9. Outbound
- **Scope.** `channel_session` presence and `attach_seq`; outbox for the full frame list and every instance; ordering rules; best-effort drop when the owner has no session; revocation generation, notify, re-check on short poll and on admit.
- **Decisions.** HA-D15, HA-D16, HA-D18, HA-D17.
- **Tests.** Unit: frame classification; ordering rule (no newer Start before an older unsent row). Integration: adapter attached to replica B receives the Start, approval prompt and End of a turn owned by A in order, and no chunks; the adapter moves to C mid-turn and the End arrives once; two sessions of one instance on two replicas route to the highest `attach_seq`; rotate on A severs the session on B within the poll; a directly admitted inbound with a stale hash is refused. e2e: channel matrix and Signal suites unchanged.
- **Single-replica.** The owner holds the only session: frames go direct as before; the outbox additionally records them.

### R10. Forwarding
- **Scope.** `forward.rs` (owner lookup, cache, reverse proxy, guard header, streaming); gateway turn-mode step; activity detail and stream forwarding; `/mcp` turn-scope cancel; peer NetworkPolicy; pod IP and ports from the downward API; forwarding self-check against one peer; metrics.
- **Decisions.** HA-D11, HA-D14, HA-D21 (forwarded half), HA-D23 (policy part).
- **Tests.** Unit: token verified before any lookup (a bad token causes no database query and no connect); header passthrough list and no `Authorization` added; guard header stops a second hop; connect timeout 2 s. Integration (two wirings): a gateway call for A's turn sent to B succeeds, counts against A's budget and streams a large body without buffering; an owner that died answers `turn_ended`; activity detail on B for A's turn. e2e: the gateway and `/mcp` suites unchanged in single mode.
- **Single-replica.** The owner is always the local replica; the forwarder is never entered.

### R11. Active mode on
- **Scope.** `KUBECLAW_COORDINATOR_MODE` and the other names of HA-D27 made environment-reachable; `deploy/components/coordinator-ha`, chart values, RollingUpdate, PDB and the deployer Role rule, grace period, topology spread, readiness; drain; version-aware claiming and the release rule enforcement; TLS refusal; INSTALL, PROJECT-STATE, ADMIN-API, CHANGELOG (`stop`/`roll` marker), capability author guide (a failover looks like a restart to a capability).
- **Decisions.** HA-D6, HA-D22, HA-D23, HA-D24, HA-D25, HA-D27.
- **Tests.** Unit: config parsing and refusals (TLS, pooler); the release-rule check. Integration: a rolling pair with different `binary_version` leaves resumable rows to the newer replica.
- **Full HA e2e suite** (`e2e/tests/ha_*.rs`, 3 replicas, dedicated profile; decision row 29): kill mid-turn; rolling restart under load (assert at most one resume per turn); singleton exactly-once (one-shot and cron schedule, background Job, leader kill between ticks); cross-replica cancel; cross-replica approval (API and chat code); SSE continuity across a replica kill; adapter moved to another replica mid-turn (End arrives once, in order); two adapters of one instance on two replicas; Postgres restart with three replicas (all exit 70, every running turn spends one resume, service recovers); a paused replica that thaws after takeover (fenced, no double effect); pooler refusal (start behind a transaction-mode pooler, expect the named error). Then one full gate with three replicas and the existing suite once against the HA profile.
- **Harness.** Per-pod port-forwards by pod name; `e2e/cluster-refresh.sh:287-308` waits with `rollout status` (now completes); `e2e/gate.sh` runs `ha_*` on the HA profile only and lists them in `e2e/gate/whole-file-retry.txt`.
- **Single-replica.** The default component is untouched; mode defaults to `single`.

## 8. Verify before building

Items the review marked unverified, with the answer where the code was read for this spec (answers marked **checked** were read; **open** must be confirmed by the named cycle).

1. **Do `/approve CODE` rows store what the code is checked against?** **Checked: no for live approvals.** Parked rows store `channel_code_hash` (`crates/store/migrations/0080_approval_notice.sql:25`, `crates/store/src/approval_notice.rs:99`), looked up by `find_parked_by_code` (`channel/mod.rs:1604`); live approvals keep the code in the in-memory registry only. R8 must populate the column for live rows (HA-D12).
2. **Does a directly admitted inbound re-check the credential hash?** **Checked: no.** `verified_hash_still_current` is called at attach (`channel/mod.rs:763`) and on the dequeue path (`:2372`) only. R9 adds the check (HA-D18).
3. **Shape of `admin/activity_api.rs`.** **Checked:** three handlers read the in-memory hub, `list_route` (`:178`), `get_route` (`:208`) and `events_route` (`:408`, optional `turn` filter), with a SSE adapter around the hub at `:275-400`. There is no separate cross-turn firehose; `events_route` without `turn` is the firehose. R10 forwards the filtered form and scatter-gathers the unfiltered form (HA-D14).
4. **sqlx migrator refusing unknown migrations and taking its own lock.** **Open.** `crates/store/src/lib.rs:88-91` uses `sqlx::migrate!(...).run(pool)` with sqlx 0.8 defaults (`crates/store/Cargo.toml:15`); the sqlx source is not in the local registry. From knowledge: `ignore_missing` defaults to false (an applied migration the binary lacks is an error) and `run` takes a Postgres advisory lock. R1 adds a test that starts a binary against a database with an extra migration row and asserts it exits before serving; HA-D6's startup check does not rely on it.
5. **Does turn resume cancel the resumed turn's pending approvals?** **Open** (R3): `turn/recovery.rs:11` does so for interrupted rows; read the resume branch before relying on it. HA-D5 cancels them explicitly in the recovery transaction either way.
6. **Are the service reaper's backend deletes and the startup creation of API anchor rows (`server/wiring.rs:552`) idempotent under concurrency?** **Open** (R4). The reaper is leader-gated anyway; the anchor rows need an `ON CONFLICT DO NOTHING` check.
7. **Can an agent run's gateway token be mapped to its owner from the claims alone?** **Open** (R10): `gateway/mod.rs:1088` suggests a run id is present; agent runs have their own owner column (`crates/store/src/agent_run.rs:308`). Background runs run on their owner and the lookup uses the run row.
8. **How foreground tool Jobs are labelled** (risk 494 optional sweep). **Open** (R4); the sweep is optional and stays out of scope unless the label already carries the owner.
9. **Does the approval UI treat SSE event ids as opaque?** **Open** (R8): read `kc-approval-ui` before changing the id format.
10. **Does `TurnControl` admission take any in-memory-only decision that the unique index and caps do not reproduce** (for example anonymous-owner fairness at `turn/control.rs:22-28`)? **Open** (R7): enumerate admission outcomes before the first edit; each must be reproducible from rows.
11. **Is the lease renewal statement's runtime bounded well under the lease?** **Open** (R2): `renew_leases` has no client timeout today (`turn/durable.rs:365-375`); the self-stop needs one.
12. **Tool-Job cleanup and capability lifecycle on a replica that never received the call.** **Open** (R10): confirm that no capability lifecycle hook depends on the replica that dialled it.

## 9. Config summary

| Name | Default | Notes |
|------|---------|-------|
| `KUBECLAW_COORDINATOR_MODE` | `single` | `single` or `active`; environment-reachable only from R11 |
| `KUBECLAW_COORDINATOR_DRAIN_SECONDS` | 0 single, 120 active | `0..=600` |
| `KUBECLAW_COORDINATOR_PEER_CONNECT_MS` | 2000 | forwarding connect timeout |
| `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS` | 2000 | poll fallback of every consumer (test hook range) |
| `KUBECLAW_COORDINATOR_LEADER_POLL_MS` | 2000 | leader lock retry |
| `terminationGracePeriodSeconds` | drain + 45 | set by the HA component |

## 10. Checked against the code (contradictions found)

- Confirmed as cited: `singleton.rs:1-15`, `:33-37`, `:136-141`, `:395-404`; `crates/store/src/singleton.rs` keepalives and lock key; `crates/store/src/turn.rs:386-427` (no owner predicate, by comment), `:493-541`, `:545-570`; `turn/durable.rs:349-385` (a failed renewal only logs); `task/background.rs:476-520` (the `Fenced` self-stop is at `:494-516`); `server/db.rs:35-62`; `server/serve.rs:27`, `:333-393`; `config.rs:236-243`; `admin/mod.rs:152-173`; `admin/login_limiter.rs`; `gateway/mod.rs:1099-1103`; `gateway/inflight.rs:1-11`.
- Plan, `:36` says peers need ports 9000, 9002 and 9003; with homing and the session proxy gone, only 9003 (and 9002 for activity detail) are needed. `deploy/base/coordinator.yaml:404-421` shows 9000/9001 from workloads, 9002 from admin clients, 9003 from the broker.
- The decision log row 15 says unsolicited work is fired by a replica holding a session; the existing rule (`task/delivery.rs:637`) applies to delivery, not to schedules (`schedule/mod.rs:265-281` has no session filter), so R9 and R4 add it.
- The plan's key `epoch` is the `execution` column (`crates/store/src/turn.rs:97`); the SSE "epoch" at `admin/sse.rs:223` is an unrelated per-process token. This spec uses `execution` for the former only.
- The `turn` table's instance column is `channel_instance_id` (not `channel_instance`); the proposed index uses it.
- `docs/PROJECT-STATE.md:2523` and `docs/INSTALL.md` give different stale-owner windows ("about 8 s" and "about 15 s"); neither includes the mutex wait. R1 corrects both.

## 11. As built

- [ ] R1 replica identity
- [ ] R2 fencing
- [ ] R3 dead-owner recovery
- [ ] R4 singletons
- [ ] R5 shared admin state
- [ ] R6 signal bus
- [ ] R7 conversation slots
- [ ] R8 approvals
- [ ] R9 outbound
- [ ] R10 forwarding
- [ ] R11 active mode on
