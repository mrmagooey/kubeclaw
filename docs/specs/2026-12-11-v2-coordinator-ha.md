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
P5. **Active mode is unreachable from normal configuration until R11.** Until then `KUBECLAW_COORDINATOR_MODE=active` is honoured only together with the hidden, unstable, test-only variable `KUBECLAW_UNSTABLE_ALLOW_ACTIVE=1` (HA-D27); without it the value is refused at startup. This lets the e2e harness run 2 replicas from R6 on. R11 removes the gate.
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
- **Attribution rule.** Every database write attributed to a turn goes through `fence` **or** sits behind owner admission (HA-D11 rule 0b: not `Fenced`, fresh lease confirmation). This covers writers outside `turn`: task and background-run inserts, usage spend, audit rows, tool-call rows, quota consumption, attachments and anything else R2's enumeration finds. A fenced turn creates no task, spend or tool-call rows.
- **Guarded-write helper.** `store::turn::fence(conn, turn_id, owner, execution) -> Result<(), Fenced>` runs `SELECT 1 FROM turn WHERE id=$1 AND owner_instance=$2 AND execution=$3 AND state <> 'ended' FOR SHARE`. Multi-statement writes (transcript append plus counters) call it first in the same transaction, so a takeover (`UPDATE ... FOR UPDATE` row lock) is serialised against them. Single-statement writes add the predicate inline. There is one helper per transaction, no ad hoc predicates.
- **Recovery path.** `claim_lapsed` and recovery end rows only after `take_over` in the same transaction (`turn/recovery.rs:282`, `:290`), so the new owner passes the predicate. `end` by an admin cancel of a row owned elsewhere goes through `cancel_requested_at` (HA-D10), never a direct `end`.
- **Lease self-stop.** `spawn_lease_loop` (`turn/durable.rs:349-385`) records the time of the last renewal that returned every live row of this owner (`renew_leases` returns the renewed ids). A turn whose row is not in the renewed set, or whose last confirmed renewal is older than `LEASE - RENEW_EVERY` (lease 60 s, renewal 20 s, `turn/durable.rs:21-23`), is stopped locally as `Fenced`, exactly as `heartbeat_once` does for runs (`task/background.rs:494-516`). The renewal statement carries a client-side timeout shorter than the lease; a timeout counts as unconfirmed.
- **Failure.** A frozen or partitioned replica that thaws finds its next write rejected and stops that turn. Its in-flight external side effects are not undone (section 8).
- **Hazards.** A guarded write inside a long transaction can wait on the row lock held by a taker; the wait is bounded by the statement timeout of the pool and ends as `Fenced`.

### HA-D3. Liveness: instance lock, lease, ping on its own connection (rows 3, 2)

- **Rule.** Each replica holds one session advisory lock `hashtextextended('kubeclaw-coordinator-instance:<uuid>', 0)` on a dedicated `PgConnection` outside the pool, as the singleton lock is held today (`singleton.rs:152-155`, `:244-268`). The single predicate for liveness is **`instance_alive`** = `stopped_at IS NULL AND last_seen_at > now() - 15 s` on the `coordinator_instance` row. Two signals combine: the row heartbeat (`last_seen_at`, refreshed every 5 s on its own tick, independent of the lease tick) is the authority for "alive"; the instance lock is the **fast path for "dead"**: if the lock is takeable (`pg_try_advisory_lock` succeeds, the taker unlocks at once on the same connection) the peer is dead at once, without waiting for the heartbeat to age. A peer is therefore dead when it is not `instance_alive` **or** its lock is takeable. A frozen process (kernel-answered keepalive, lock held) goes stale on the heartbeat within 15 s and on the lease within 60 s. The lease is the safety net when a frozen process keeps its kernel-answered keepalive (the lock stays held but renewals stop; only lease expiry frees the rows).
- **Ping bound.** The lock connection runs nothing but the ping. Today the ping takes the connection mutex outside its timeout (`singleton.rs:395-404`), so any other user of the connection stretches the 8 s bound (`ping_every` 3 s + `ping_timeout` 5 s, `:136-141`). In active mode the leader poll and peer probes use a second dedicated connection (the **leader connection**, which holds the leader lock and runs the probes), never the lock connection. The leader connection gets the **same ping and timeout bound** as the instance-lock connection (ping every 3 s, 5 s statement timeout, `singleton.rs:136-141`) on its own mutex-free path. Loss of either connection exits 70 within the bound; a lost lock session cannot be re-taken in place (`singleton.rs:6-9` reasoning stands).
- **Keepalives.** `set_keepalives` (`crates/store/src/singleton.rs:30-37`) applies to both connections; a half-open TCP session is detected in about 25 s.
- **Failure.** Lock session lost: exit 70, the instance row is left `stopped_at NULL`, peers see the lock free and recover. Clean stop: the replica writes `stopped_at` then releases the lock last (the order of `server/serve.rs:389-392`).
- **Docs.** `docs/PROJECT-STATE.md:2523` ("about 8 s") and `docs/INSTALL.md` ("about 15 s") disagree; both are rewritten to the derived figures in R1.

### HA-D4. Startup ordering and the pooler self-check (rows 3, 5)

- **Rule (active mode).** In order: (1) open the lock connection and the leader connection; (2) pooler self-check; (3) take the instance lock; (4) open the pool, take the migration decision (HA-D6); (5) insert the `coordinator_instance` row (not ready); (6) only then start dead-owner recovery, loops and listeners. A replica owns nothing (no turn row, no lease, no outbox claim) before steps 3 and 5 are both done. A row visible before its lock is held would look dead.
- **Pooler self-check.** On the lock connection: `SELECT pg_backend_pid()`, take a test session lock, then in a second statement `SELECT 1 FROM pg_locks WHERE locktype='advisory' AND pid = <pid> AND granted`. If the lock is not there (a transaction pooler moved the statements across backends), refuse to start with an error naming the pooler requirement, exit 70. Also run in single mode, as a warning only (single mode today does not detect it).
- **Schema.** `coordinator_instance(id uuid primary key, pod_name text, pod_ip text, gateway_port int, admin_port int, grpc_port int, tls boolean, binary_version text, schema_version int, mode text, started_at timestamptz, ready_since timestamptz, last_seen_at timestamptz, draining_since timestamptz, stopped_at timestamptz)`. `ready_since` is set when readiness passes (step 6 done) and cleared when it fails or draining starts. `last_seen_at` is refreshed on its **own 5 s tick**, independent of the lease tick (a slow lease statement cannot age the heartbeat). A peer is **currently ready** when `instance_alive` (HA-D3) holds, `ready_since IS NOT NULL` and `draining_since IS NULL`; `draining_since` is set on SIGTERM (HA-D22). `id` is the existing per-process instance id (`task/background.rs:292`, owner at `server/loops.rs:42`). `instance_alive` is used everywhere: dead-owner detection (HA-D5), the HA-D6 currently-ready check and the HA-D15 session routing.
- **Single mode.** Keeps the blocking singleton lock first (`server/db.rs:35-62`) and **also takes the per-instance advisory lock and registers its `coordinator_instance` row at the same point as active mode** (step 5, after migrations, so the row's `schema_version` is the post-migration value from the start and is never updated), so a peer never sees a single-mode process as dead. INSTALL treats a single-to-active switch, and back, as a **full stop** (scale to 0, change the mode, scale up). Active mode replaces the blocking acquire by the instance lock plus a non-blocking leader try (HA-D7); the active startup branch (steps 1-6 and the leader try loop) is built in R1 and reachable only with `KUBECLAW_UNSTABLE_ALLOW_ACTIVE=1` plus `KUBECLAW_COORDINATOR_MODE=active`.

### HA-D5. Dead-owner recovery with resume (row 20)

- **Rule.** Replace `claim_all_foreign_unfinished` and `sweep_on_start` (`crates/store/src/turn.rs:545-570`, `turn/approval_row.rs:303-311`) with: an owner X is dead when its instance lock is takeable, or its row has `stopped_at` set, or the turn lease has lapsed. A replica claims `state <> 'ended'` rows of dead owners with `FOR UPDATE SKIP LOCKED` (the `claim_lapsed` shape, `crates/store/src/turn.rs:493-541`) and decides with the existing resume path (`turn/resume_decide.rs`, `take_over_for_resume`). A running turn is **resumed**, not ended `interrupted` (the periodic pass today always ends it, `turn/recovery.rs:11-12`).
- **Fast and slow path.** Fast: the recovery pass evaluates `instance_alive` and probes the instance lock of each distinct foreign owner it sees (bounded; leader connection); an owner that is not `instance_alive` or whose lock is takeable is dead. Slow: the existing lapsed-lease pass. No fence grace is needed: the old owner is fenced by HA-D2 whatever it does after the claim.
- **Approvals.** Pending `approval_request` rows of a recovered turn are cancelled in the recovery transaction by `approval_request` CAS (HA-D12); `sweep_on_start` is deleted. Whether resume already cancels the resumed turn's pending approvals is in section 10.
- **Preference.** A replica that holds a session for the turn's instance claims first (a short stagger: 0 s for such a replica, 2 s for the others). Not required for correctness.
- **Self-erase and other startup tasks.** The startup claim-all test flag (`config.rs:236-239`) is removed; tests that ran two `Wiring`s with `startup_claim_all=false` now run the real path.
- **Failure.** Two replicas racing for one row: `SKIP LOCKED` plus the `execution` bump make one win. The loser's later writes are fenced.

### HA-D6. Version-aware claiming and the release rule (rows 23, 28)

- **Ordering.** Replicas are ordered by `(schema_version, binary_version)`. `schema_version` is the highest applied migration number. `binary_version` is `CARGO_PKG_VERSION` parsed as semver (an unparsable value sorts lowest). Equal pairs are equal peers; nothing is gated between equals.
- **Migration gate.** Before migrating, a replica reads the live peers (`instance_alive` rows, HA-D3). If this binary has migrations the database lacks and any live peer runs a different `schema_version`, it does **not** exit: it logs the reason ("release carries a migration; scale the coordinator to 0, apply, scale up") every 30 s, keeps `ready_since` unset (readiness false, with a readiness reason text naming the full-stop requirement), retries every 5 s, and migrates once no different-schema peer is live. If the database already holds a newer schema than this binary knows (a rollback, or a stale old pod restarting), startup refuses with a named error and exits 70 (the sqlx unknown-migration refusal, section 8 item 4, is a second line of defence).
- **Version-aware claiming.** A replica does not claim resumable `running` rows while a live peer with a strictly higher `(schema_version, binary_version)` exists and is **currently ready** (HA-D4: `instance_alive`, `ready_since` set, not draining; not merely "was ever ready"). Old pods therefore leave recovery to new pods during a rolling update of a migration-free release, so a turn is cut at most once (by its own pod's drain) instead of once per pod it lands on. Two escapes keep rows from stalling: an old replica claims anyway when (a) no newer peer has been currently ready for the last 60 s (not `instance_alive`, or `ready_since` null, or draining; and `started_at` older than 60 s), or (b) the row has been lapsed and unclaimed for more than 60 s. Ended-row work and non-resumable cleanup are not gated.
- **Release rule.** Releases that carry a migration are installed with a full stop: scale the coordinator to 0, apply, scale up. Migration-free releases roll. INSTALL documents the procedure and the rollback case (a binary too old for the schema refuses to start and must be replaced by the newer one or the database restored). The CHANGELOG marks each release `stop` or `roll`; a `stop` entry says that applying it as a rolling update stalls with the new pod not ready (the readiness reason text says why), which is the documented full-stop case.
- **Failure.** The check races with a starting peer; the instance lock plus row order (HA-D4) makes a live peer visible once it passed step 5, and sqlx serialises the migrations themselves. A new replica waiting for a full stop is harmless: it owns nothing and is not Ready.

### HA-D7. Singletons: leader gate, schedule CAS, no gate where a CAS suffices (row 4)

- **Leader lock.** The existing key (`crates/store/src/singleton.rs:39-45`) becomes the **leader lock** in active mode. Every replica tries it non-blocking every 2 s on the leader connection; the winner holds it as a session lock until its session dies. A leader that loses the leader connection exits 70 (same loss action as the lock connection), with the ping bound of HA-D3. **Each leader pass re-verifies leadership just before its side effects** (`pg_locks` check on the leader connection, bounded). Every leader duty is idempotent or CAS-guarded: Job reap and adoption are a CAS on `task.supervisor_instance`; sweeps are idempotent deletes; the prober's writes are database-ordered. The double-leader window that remains (a paused ex-leader that thaws mid-pass) is therefore harmless for these duties and is listed in residual risks.
- **Gated (leader only), because the work is outside a transaction:** capability prober (`capability/probe.rs:156-179`), Job reconcile and reap (`task/background.rs:908-921`, `:1036-1049`), warm sandbox and volume sweeps, service reaper (`secrets/lifecycle.rs:242`), self-erase resume (`server/serve.rs:196-198`), task sweeper notifications, retention conversation step (takes in-memory slots, `retention.rs:15`). A `LeaderGate` wraps each loop; a non-leader pass reports idle so `kubeclaw_loop_*` stays meaningful (`supervise.rs:23-46`).
- **Not gated:** notice and outbox workers (`SKIP LOCKED`), idempotent pruners and retention store classes, turn lease and recovery, the readiness checker.
- **Schedule claim.** The claim comes first. In `prepare_fire` (`schedule/mod.rs`; quota is consumed at ~:487 and the advance and turn insert are one transaction at ~:620-640), active mode opens a transaction **right after the `pending_delivery` check** (`:443-453`) that runs `SELECT ... FROM schedule WHERE id=$1 AND next_fire_at <= now() FOR UPDATE SKIP LOCKED` (`crates/store/src/schedule.rs:240-255` is today's unlocked due query). Zero rows means another replica holds or has fired the schedule: outcome **claimed elsewhere**, treated as Deferred (nothing consumed, debug logging only), distinct from today's `Suppressed` (the `pending_delivery` outcome, which keeps its warning). In the same transaction a check that no `running` turn row exists for the conversation key; if one does, the outcome is **Deferred** (`schedule/mod.rs:455-482`: the schedule stays due, retried next tick), again with nothing consumed. Quota consumption, authorize and deny audit writes, the `next_fire_at` advance (`advance_next_fire_at_tx`) and `insert_running` all happen inside this transaction or after the claim while it is held, and the transaction commits with the advance and the turn row (T10 atomicity kept). **Connection rule:** the deny, audit and `mark_schedule_failed` writes run on the claim transaction's own connection, or after the claim commits; they never run on another pool connection while the `FOR UPDATE` lock is held, because a write that touches the locked schedule row from another connection self-deadlocks (quota consumption, which touches other rows, may use the pool). A unique violation on `insert_running` (HA-D9 index) is a backstop, rolls back and yields Deferred. **General rule: the slot row is checked before any consuming side effect**, for schedule fires and for `task_result` / `task_group_result` deliveries. Deliveries already order this way: the quota step before the slot is a peek only (`quota::would_allow`, `task/delivery.rs:~640-653`, `:~907-915`), then `try_start` (`:662`, `:918`), and consumption and authorization come after; their active-mode form adds the same row check at the `try_start` point. Schedules never queue, so the per-key queue cap (`MAX_QUEUED_PER_KEY` 8, `turn/control.rs:22-28`) never applies to them; this mirrors single mode. Single mode may use the same order: it already checks the (in-memory) slot first, so its observable behaviour does not change; the added `FOR UPDATE SKIP LOCKED` never contends with one process. Which replica fires an instance's schedules (session-holding first) is HA-D17, built in R9.
- **Background Jobs.** `task.supervisor_instance uuid` records who supervises a Job. Reconcile and reap skip rows whose supervisor is alive and adopt only rows of a dead or absent supervisor (replaces the in-flight-set test, `task/background.rs:84-104`). The leader performs the adoption with `UPDATE ... SET supervisor_instance=$me WHERE id=$1 AND supervisor_instance IS NOT DISTINCT FROM $seen`.
- **Prober health writes.** Ordered by a database timestamp column, not the per-process `seq` (`capability/health.rs:268-280`).
- **Failure.** Leader death: peers win the lock within 2 s plus the dead session's keepalive time (about 25 s worst case); gated work pauses for that time and nothing else does.

### HA-D8. Signal bus: NOTIFY plus poll (row 6)

- **Rule.** Each replica keeps one `LISTEN` connection (a third dedicated connection class, counted in pool sizing). Channels: `kc_cancel` (turn id), `kc_queue` (conversation key hash), `kc_approval` (approval id), `kc_outbox` (channel instance id), `kc_revoke` (channel instance id), `kc_registry` (generation), `kc_mcp_cancel` (cancel key). Payloads are short identifiers only; a handler always re-reads the row. NOTIFY is sent inside the transaction that changes the row, so it is delivered only on commit.
- **Poll fallback.** Every consumer also polls its table every **2 s** (credential re-check every 2 s too, HA-D18; registry generation every 5 s, HA-D20). A reconnect of the LISTEN connection triggers one immediate poll of every consumer. The LISTEN connection has the same 5 s statement bound; a dead LISTEN connection is reopened (unlike the lock connection, it holds no authority) and raises `kubeclaw_signal_bus_reconnects_total`.
- **Failure.** A lost notification, or a replica missing a window while reconnecting, costs up to 2 s. There is no peer HTTP for any signal.
- **Hazard.** The PgBouncer-in-transaction-mode case is already refused (HA-D4); session-mode pooling keeps LISTEN working.

### HA-D9. Conversation slots in Postgres (row 7)

- **Mutual exclusion.** `CREATE UNIQUE INDEX turn_one_running_per_conversation_idx ON turn (channel_instance_id, conversation_ref) WHERE state = 'running';`. Only `running` rows occupy the slot; `queued` and `ended` do not. Every `kind` counts, including the new `maintenance` kind below. `channel_instance_id` and `conversation_ref` are `NOT NULL` (`0091_turn.sql:8-9`); an empty `conversation_ref` is a legal key like any other. A `queued -> running` update (`mark_running`) or a running insert (`insert_running`, scheduled and follow-up turns, `crates/store/src/turn.rs:386-407`) that would break it fails with a unique violation, which admission treats as "slot busy".
- **Queue.** `turn.queue_seq bigint default nextval('turn_queue_seq')`; queued rows of a key are ordered by it, not by `created_at`. The two caps (`MAX_QUEUED_PER_KEY` 8, `MAX_QUEUED_PER_OWNER` 4, `turn/control.rs:22-28`) are checked at admission under a per-conversation transaction advisory lock, `pg_advisory_xact_lock(hashtextextended('turn_admit:<len>:<instance>:<ref>', 0))`, the pattern of `crates/store/src/approval_notice.rs:128-135`. The same lock orders inbounds from two sessions of one instance on two replicas (the M6 case; the per-session gate, `channel/gate.rs:1-20`, still orders each session).
- **Hand-off.** `turn.admitted_by uuid` names the admitting replica. That replica keeps the waiter and runs the turn when promoted. When a running turn ends, the ender's transaction does `NOTIFY kc_queue`; the admitter's waiter promotes its row with `UPDATE ... WHERE id=$1 AND state='queued' AND queue_seq = (SELECT min(...))`. **Claimable rows:** a queued row is claimable when `admitted_by IS NULL`, or its admitter is dead, or its admitter has `draining_since` set. On drain the replica clears `admitted_by` on all its queued rows in one transaction (HA-D22); an inbound stored while the replica is draining is written already claimable. The **fallback claim** (any replica, through the recovered-inbound path, `turn/recovery.rs:6-9`) covers a claimable head row whether or not the slot is busy: the claimer takes the row over and **waits on the slot like any admitter**, so order is still `queue_seq`. A head row not promoted within 5 s of the slot becoming free is also claimable. A resumed turn on another replica holds the database slot (it is a `running` row), and new inbounds queue against it.
- **Inbound admission order (active mode).** One admission transaction runs under the per-conversation admission lock **before** `TurnControl::enter`. It (1) records the dedupe key (`try_mark_inbound_seen`), (2) checks the two caps against the `queued` rows, (3) inserts `running` if no `running` row exists for the key, otherwise `queued`. A unique violation on the `running` insert **demotes to a `queued` insert in the same transaction**; it never yields `KeyOnly` or `Proceed`. A failure of the transaction as a whole fails closed (no turn, key not recorded). `TurnControl` is entered only with the database result: a `queued` result enters as a waiter; a `running` result enters the in-memory slot as a grant. A new **"DB-granted, wait locally"** entry covers the case where the admission transaction returned `running` but the in-memory slot still holds a just-ended local turn: it waits for the local slot to free **without calling `admit_turn` again**, so no second row is created, and then runs with the already-inserted `running` row. **Single mode keeps today's order and today's `KeyOnly` behaviour** (in-memory `enter` first, then `admit_turn`).
- **Executor.** `TurnControl`'s in-memory slot/queue/cancel structure stays as the per-replica executor, with the database check placed in front of it. It is the most-tested invariant in the coordinator and is not rewritten. A non-owner's in-memory structure never holds a conversation's running turn: the database row does.
- **Admission outcomes (first pass, from `turn/control.rs` and its callers; R7's first task is to confirm this table against the code before the schema is committed).**

| Path (caller) | Today | Row | Database reproduction |
|---------------|-------|-----|-----------------------|
| Inbound message (`enter`, `channel/mod.rs:2209`) | idle: run; busy: FIFO queue, at most 8 per key and 4 per owner (`Busy(QueueFull)`, `Busy(OwnerCap)`); same idempotency key as running or queued: `Duplicate`, dropped; shutdown: `Shutdown` (`turn/control.rs:889-969`). Today the in-memory slot is granted first, then `admit_turn` (`channel/mod.rs:~1706-1760`) records the key and inserts the row in one transaction; a failed row insert alone yields `AdmitOutcome::KeyOnly` (savepoint, `crates/store/src/turn.rs:~372`), is logged and swallowed, and the turn runs without a row with the key still recorded | `inbound`, `queued` then `running` | see **Inbound admission order** below; caps under the admission lock; duplicates by `inbound_seen`; index guards `running`; shutdown leaves rows `queued` (claimable after drain) |
| Recovered queued inbound (`enter_recovered`, `turn/recovery.rs:657`) | as inbound, per-owner cap not applied, per-key cap applies | `inbound`, `queued` | claim, wait on the slot in `queue_seq` order; same cap rule |
| Resumed `running` turn (recovery, any replica) | re-runs, holds its slot | already `running` | `take_over` keeps the row `running`, so the resumed turn **holds the database slot on its new replica** and new inbounds queue against it |
| Scheduled fire (`try_start`, `schedule/mod.rs:460`) | busy: `Deferred`, nothing consumed, stays due (`:455-482`) | `scheduled`, `running` on insert | unique violation rolls back the fire transaction: `Deferred` (HA-D7) |
| Task and task-group result delivery (`try_start`, `task/delivery.rs:662`, `:918`) | busy: `defer` the row, never waits | `task_result`, `task_group_result`, `running` on insert | unique violation: `defer` |
| Orphan tool_use heal in recovery (`try_start`, `turn/recovery.rs:784`) | busy: skipped, healed on the next turn | none (transient slot) | takes a `maintenance` slot row for its duration, exactly as retention and delete do; if a `running` row exists for the key the heal is skipped as today |
| Retention conversation step (`retention.rs:473`) and conversation delete (`channel/delete.rs:47`) | `try_start` with a synthetic turn id; delete polls until a deadline, cancelling the key each pass | none today | these hold a slot across awaits with no turn row, so the index cannot see them: R7 inserts a `running` row of new kind `maintenance` (the `0091` `kind` CHECK is widened) for the duration, ended by the holder, fenced like any turn |
| Foreground subagent and nested run | runs inside the parent turn, takes no slot | none: `agent_run.parent_turn_id` is a TEXT column on `agent_run` (migration `0072_agent.sql`), not on `turn` | excluded by construction: no `turn` row, so no slot conflict with the parent that shares its conversation |
| Background run | a task plus an `agent_run`, no slot | none | its result later enters as `task_result` (row above) |
| Parked turn (a background run parked on an approval) | no slot; the run is parked, not a turn | none | n/a; the parked-approval rows are HA-D12 |
| Turn waiting on an approval | stays running, holds the slot | `running` | lease renewed as any running turn |
| Queued message cancelled (`Denied::Cancelled`) | queue entry removed | `queued` to `ended cancelled` | cancel flag (HA-D10) |

- **Failure.** Admitter dies with queued rows: the fallback claim runs them in `queue_seq` order. Two replicas try to promote one row: the CAS gives one winner.
- **Hazards.** Release the slot before the next promotion in the same transaction as `end` where possible, so there is no window with a free index and no promotion trigger (the notify plus 2 s poll closes any remainder).

### HA-D10. Cancel, erase and delete as row flags (row 8)

- **Rule.** `turn.cancel_requested_at timestamptz`, `turn.cancel_requested_by uuid`. Admin cancel (`admin/turn_routes.rs:130`), conversation delete (`channel/delete.rs:41`), principal erase and disable (`principal_erase.rs:149`) and a user `/stop` (`channel/mod.rs:1950`) set the flag with one `UPDATE ... WHERE state <> 'ended'` and `NOTIFY kc_cancel`. The owner cancels its local token on the notify or its next 2 s poll of its own running rows; the resume gate reads the flag, so a cancel survives an owner failover (a resumed turn that has the flag ends `cancelled` instead of running). A queued row with the flag is ended by whoever sees it first.
- **Failure.** Owner gone: the flag is honoured by the recovering replica. A cancel and a normal end racing: the first `end` wins, `end` stays `state <> 'ended'` guarded.
- **No HTTP to the owner.** Same-process cancels keep the direct local call as a fast path in addition to the row.

### HA-D11. Live turn state stays on the owner; gateway calls are forwarded (row 9)

- **Rule.** `LiveTurns`, nested budgets, agent slots, end watch, approval context and unpersisted attachments (`turn/live.rs`) stay in the owner's memory. A turn-mode gateway request that reaches a non-owner is forwarded there. Task and service modes read rows (`gateway/mod.rs:1111`) and are served locally.
- **Owner lookup.** `turn.owner_instance` joined to `coordinator_instance` (pod IP and ports), cached by turn id alone as in rule 0 (a takeover changes the owner of the same turn id, so `execution` cannot key the cache). The token's `execution` is checked on the owner (`gateway/mod.rs:1099-1103`, `is_live_at`). A lookup that finds no live owner is the forwarder's `turn_ended` case (rule 0), as today.
- **Forwarding rules.**
  0. **Ownership change.** A replica that receives a request **with** `x-kubeclaw-forwarded` and is not the owner (not `turn.owner_instance`, or the turn is locally `Fenced`, or the owner admission check of 0b fails) answers HTTP **421** with code `not_owner` and **never forwards**. A replica that receives a request **without** the header acts as the forwarder: it looks up the owner; if it is itself the owner and admission passes it serves; otherwise it forwards, and on a 421 it re-looks up once and retries once. **Only the forwarder converts to `turn_ended`**, in two cases: a second 421, or a re-lookup that finds no live owner. Nothing else in the gateway answers `turn_ended` for an ownership reason. The forwarder caches the owner **by turn id alone** and invalidates the entry on any 421, any connect failure, or after 30 s.
  0b. **Owner-side admission.** Every turn-mode gateway call, forwarded or direct, checks on the owner: (i) the turn is not locally `Fenced`, and (ii) the last confirmed lease renewal is fresh on a monotonic clock, `now - last_confirmed < lease - renew_interval` (60 s - 20 s, `turn/durable.rs:21-23`). If either fails the owner answers 421 and stops the turn locally. This is what protects a stale cache entry that points at a thawed ex-owner.
  1. **Verify the token first.** The forwarder validates the delegation token (signature, expiry, mode) before any database lookup or peer connection, so it is not an unauthenticated amplifier.
  2. **Headers.** Pass `x-kubeclaw-delegation`, `x-api-key` and `x-kubeclaw-token` and everything else unchanged; the broker strips `Authorization` (`gateway/egress_events.rs:13-17`) and the forwarder **never adds** `Authorization`.
  3. **One hop.** The forwarder adds `x-kubeclaw-forwarded: <instance id>`. A coordinator that receives this header never forwards; if it is not the owner it answers 421 `not_owner` (rule 0). A caller who sets the header itself only disables forwarding and gets the existing refusal.
  4. **Timeouts.** Connect timeout 2 s; no total timeout on streams. Request and response bodies (up to 64 MiB, `blob.rs:28`) and long streams are streamed, never buffered.
  5. **Permits.** A forwarded call consumes a permit on the forwarding replica and on the owner (`gateway/permits.rs`); the pools are sized with that in mind.
  6. **Owner dies mid-request.** The stream ends; the caller's next call re-looks up (rule 0) and gets `turn_ended` only if no live owner exists. A connect failure invalidates the cache entry and retries once.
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

- **Rule.** `approval_event(id bigint primary key, approval_id uuid, kind text, principal uuid, created_at timestamptz, payload jsonb)`. Rows are inserted under one transaction advisory lock (`pg_advisory_xact_lock(hashtextextended('approval_event', 0))`) with `id` taken from a sequence inside the lock, so sequence order equals commit order. `id` is the bigint, rendered as a **decimal string** in the SSE `id:` field, which clients keep treating as opaque; any replica serves any resume by `id > last_event_id` from the table (`admin/sse.rs:200-234`; the epoch token at `:223` becomes constant). `NOTIFY kc_approval` wakes streams; a 2 s poll covers a lost wake-up. The journal in memory (`turn/approval.rs:819-825`) is removed in favour of the table; the registry still emits to the local waiter directly.
- **Failure.** Failover no longer produces `reset {restart}`. Retention prunes events older than the approval retention.
- **Compatibility.** The id format change is a breaking change accepted by the user. R8 includes a `kc-approval-ui` check (it lives in a separate repository, public `kc-approval-ui`) and a UI fix there if the UI parses ids.

### HA-D14. Activity: list from rows, detail from the owner (row 12)

- **Rule.** Buffers stay in memory on the turn's owner. `GET /v1/activity/turns` lists from the `turn` table (so every replica lists every turn) with the summary the row can supply; a field only the hub holds (event counts) is shown only on the owner and is `null` elsewhere. `GET /v1/activity/turns/:id` and the per-turn event stream are forwarded to the owner by the HA-D11 rules, over the admin listener, with the caller's admin session passed unchanged (sessions are in Postgres, HA-D19, so any replica authenticates it). The **unfiltered** event stream (`events_route` without a `turn` filter, `admin/activity_api.rs:408-440`) shows only the events of the local replica; there is no scatter-gather. This is documented in ADMIN-API: the DB-backed list shows all live turns, and a per-turn stream is the way to follow one turn from any replica.
- **Failure.** An owner that dies loses its buffers (unchanged, risk 390); the stream ends and the list shows the turn recovered or ended.

### HA-D15. Adapter sessions attach anywhere; `channel_session` presence (row 13)

- **Rule.** An adapter attaches to whichever replica the Service chooses. `channel_session(session_id uuid primary key, channel_instance_id text, instance uuid references coordinator_instance, attach_seq bigint, features jsonb, credential_hash text, attached_at timestamptz)`. `attach_seq` comes from a sequence. The **current session** of an instance is the row with the highest `attach_seq` whose coordinator instance is `instance_alive` (HA-D3); supersede and promotion (`channel/registry.rs:150-181`) are computed from the table, with the in-memory registry holding only the live gRPC handles of this replica's sessions.
- **Features.** `acks` and the other capability flags are recorded per session, so `acks` decisions (`channel/registry.rs:176-178`) are made on the session that will actually send.
- **Supersede across replicas.** A new `channel_session` row sends `NOTIFY kc_session` with the instance id and `attach_seq` (and every replica polls the table every 2 s). The replica holding an older session of that instance closes it with the existing supersede close (`channel/registry.rs:150-181`).
- **Order.** Inbounds from two sessions of one instance on two replicas have no order between them except the admission lock (HA-D9); this is stated, not hidden.
- **Failure.** A replica dying removes its sessions logically (its instance is dead); the leader prunes the dead instance's `channel_session` rows 60 s after its lock is takeable, and prunes `coordinator_instance` rows whose `stopped_at` (or dead lock) is older than 7 days, always after their `channel_session` rows are gone, so operators can still see recent replicas. The adapter reconnects to any replica and registers a new row; unfinished outbox rows follow (HA-D16).

### HA-D16. Outbound: must-deliver outbox, best-effort dropped (row 14)

- **Frame list.** *Must deliver* (durable, `channel_outbound`, for every instance, not only `acks` Ends, `channel/outbox.rs:1-6`, `channel/sink.rs:69-70`): `OutboundStart`, `OutboundEnd`, approval request, approval resolved, redact. *Best effort* (only when the turn's owner holds a session of the instance, otherwise dropped, as the protocol already allows, `channel/registry.rs:35-39`): chunks, thinking frames, presence, tool activity, typing.
- **Ordering rules.**
  1. One order only: outbox row id per instance. Outbox inserts take a per-instance transaction advisory lock (`pg_advisory_xact_lock(hashtextextended('channel_outbound:<instance>', 0))`, the HA-D13 pattern), so row id order equals commit order per instance; senders still tolerate gaps in ids. A sender never sends a newer turn's Start while an older row of that instance is unsent.
  2. The owner sends best-effort frames of a turn only after its own Start row is marked sent **on its own session**, and stops at the End row. If the Start was delivered by another replica's session, streaming for that turn is off; the End carries the full text.
  3. **Semantics follow the adapter class, as today.** `acks` instances: at-least-once; the outbox is routing and replay (`channel/outbox.rs:1-6`), and the adapter dedupes. Non-`acks` instances: at-most-once; a row is **claimed (marked sent) before it is sent** and is never replayed after a crash, so the outbox only carries the frame to the replica that holds the session. The per-process `(turn_id, kind)` set (`channel/registry.rs:41-49`) becomes a unique key on the outbox row `(instance, turn_id, kind, seq)` plus `sent_at`.
  4. Single-mode observable behaviour is unchanged: no new replay, no new drops.
- **Sending.** The replica holding the instance's current session (HA-D15) sends rows in id order and marks them. If it is the owner it sends immediately after the insert; otherwise `NOTIFY kc_outbox` wakes the session's replica, whose existing worker sends (`channel/outbox.rs:270`) and which polls every 2 s. Expire/prune stay idempotent (`channel/outbox.rs:173-181`, `:236-256`).
- **Mid-turn move.** An adapter reconnecting to another replica mid-turn: the turn stays with its owner; remaining must-deliver frames follow through the outbox; streaming for that turn stops. Ownership moves only when the owner dies.
- **No session anywhere.** Today every frame, `acks` or not, is held in the instance's in-memory buffer (`RouteOutcome::Buffered`, at most `MAX_PENDING_PER_INSTANCE` 256, oldest dropped, delivered at the next attach; chunks are `Dropped`; `channel/registry.rs:15-50`, `channel/sink.rs:56-71`) and is lost with the process. Behaviour is kept identical: in **single mode** non-`acks` frames keep using that buffer and no non-`acks` row is written; in **active mode** a non-`acks` row with no session anywhere waits unclaimed (cap 256 per instance, oldest dropped, same expiry as `acks` rows) and the next session to attach claims and sends it. The one difference, documented, is that a waiting active-mode row survives a restart of every replica. Claimed rows are never replayed.

### HA-D17. Where a turn runs (row 15)

- **Rule.** An inbound is admitted and run by the replica that received it, so replies need no relay in the normal case. A draining replica stores the inbound `queued` for a peer instead of running it (HA-D22). Unsolicited work (schedules, task follow-ups, notices) is fired by a replica that holds a session for the instance (the existing rule of `task/delivery.rs:637`, `:901`, `hook_notice.rs:37`, `parked_notice.rs:39`, `secrets/notice.rs:55`, extended to schedules); for an instance with no session anywhere it is fired by any replica after a 10 s delay. This needs `channel_session`, so it is built in R9; before R9 any replica may fire (the schedule CAS, HA-D7, makes the race harmless).

### HA-D18. Credential revocation across replicas (row 16)

- **Rule.** `channel_instance.credential_generation bigint` is bumped by rotate and delete (`admin/channel_instance_routes.rs:650`, `:711`) in the same transaction, followed by `NOTIFY kc_revoke`. Every replica on the notify severs its local sessions of that instance whose `credential_hash` is stale (`channel/registry.rs:675`). Each session also re-checks its hash against the row every 2 s, and **every admitted inbound re-checks** (the gap today: `verified_hash_still_current` runs only at attach and dequeue, `channel/mod.rs:763`, `:2372`). Credentials are never cached across the registry-cache window (HA-D20).
- **Failure.** A lost notify: severed within the 2 s poll. A deleted instance: sessions end and the `channel_session` rows are removed by the same transaction.

### HA-D19. Admin sessions and limiters in Postgres (row 17)

- **Rule.** `admin_session(token_hash bytea primary key, principal uuid, issued_at timestamptz, expires_at timestamptz)`, the upgrade path the code names (`admin/mod.rs:158-161`). Issue, lookup and revoke (`DELETE /v1/session`, `admin/session_routes.rs:431`) are statements; the disable-time check against `"user".status_changed_at` stays (`admin/mod.rs:163-173`). Expired rows are pruned by the leader hourly. Sessions then survive restarts. Lookups go to Postgres on **every request with no cache**, so revoke and disable take effect at once on every replica.
- **Limiters.** `login_limiter` (`admin/login_limiter.rs`) and the failed approval-code limiter become tables (`login_attempt(key text primary key, failures int, backoff_until timestamptz, updated_at)`, same for code keys) with the same semantics (consecutive failures, `FREE_FAILURES` 5, doubling backoff to 15 min, provisional failure on reserve). Check-and-reserve is one transaction that first runs `INSERT ... ON CONFLICT DO NOTHING` for the key row and then `SELECT ... FOR UPDATE` on it (so a first-ever failure for a key serialises too); a reserved attempt dropped without outcome counts as a failure. The source-IP key keeps the TCP peer rule (`admin/session_routes.rs:331-348`).
- **Failure.** Postgres unavailable: login refused (fail closed), as the authenticator needs the database anyway.

### HA-D20. Approximate limits and caches (row 18)

- **Rule.** The items in inventory row 32 stay per replica; the effective limit is N x and INSTALL documents each (risks 195, 218, 440, 496, 500 change text). Listing and registry-derived caches (health, `gateway/listing.rs`, acks flags, `admin/registry_routes.rs:833`, `:996`) are invalidated by a generation counter `registry_generation(id int primary key, value bigint)` bumped by every registry write and polled every 5 s with `NOTIFY kc_registry` as a hint (the refresher pattern of `server/loops.rs:48-49`, `output_rules/mod.rs:207`). Staleness is at most 5 s. Credentials, grants and approvals are never in these caches.
- **Metrics.** Per-pod counters are summed by dashboards; backlog gauges are sampled by every pod and not summed (`outbox_metrics.rs:132`).
- **Mounted files.** Signing keys, catalog and service policy are read at startup; a rotation restarts every pod (unchanged).

### HA-D21. `/mcp` in-flight cancel (row 19)

- **Rule.** Turn scope: the `notifications/cancelled` request is forwarded with the call (HA-D11). Task and service scope (`gateway/inflight.rs:3-7`): the receiving replica looks in its local registry; if absent it sends `NOTIFY kc_mcp_cancel` with the key `(sub, via, scope, depth, rpc_id)` hashed; every replica checks its registry and cancels a match. Best effort, no poll fallback (MCP cancellation is advisory).

### HA-D22. Drain (row 21)

- **Rule.** `KUBECLAW_COORDINATOR_DRAIN_SECONDS`: 120 in active mode, 0 in single mode (draining only lengthens the single-replica outage). On SIGTERM in active mode: (1) mark `draining` on the instance row and answer `/readyz` 503; (2) refuse new turns locally; in one transaction clear `admitted_by` on this replica's queued rows (they become claimable) and set `draining_since`; inbounds that arrive afterwards are stored `queued` already claimable (HA-D9), not refused, so a follow-up for a conversation whose turn is running is run by a peer in `queue_seq` order; (3) close gRPC sessions that have no running turn at once so adapters move; (4) the draining replica's own in-memory queue waiters **stop promoting** from the moment draining starts, and peers claim its queued rows in `queue_seq` order; wait for running turns up to the drain window; (5) cut the rest and continue the existing sequence (`server/serve.rs:333-393`): gRPC grace 5 s (`:27`), HTTP drain up to 20 s (`crates/broker/src/shutdown.rs:31`), `shutdown_agents`, lease loop wait 3 s (`:54`), `release_leases`, `stopped_at`, instance lock release last.
- **Grace.** `terminationGracePeriodSeconds = drain + 45 s` (the fixed tail is 5 + 20 + 3 = 28 s; plus 30 s would leave 2 s before SIGKILL).
- **Rollout bound.** Three replicas replaced one at a time with a 120 s drain: about three times (120 s + startup), roughly eight minutes worst case. A turn longer than the window is cut once; with version-aware claiming (HA-D6) it is not cut again in the same rollout.
- **Failure.** SIGKILL before the end: rows lapse after one lease or are recovered at once by the instance-lock fast path.

### HA-D23. Deploy component, PDB, peer policy (rows 22, 27)

- **Packaging.** `deploy/base/coordinator.yaml` stays `replicas: 1`, `Recreate` (`:44-50`). A new opt-in component `deploy/components/coordinator-ha` sets `replicas: 3`, `strategy: RollingUpdate` (`maxSurge: 1`, `maxUnavailable: 0`), `terminationGracePeriodSeconds`, `KUBECLAW_COORDINATOR_MODE=active`, `KUBECLAW_COORDINATOR_DRAIN_SECONDS=120`, pod IP and ports from the downward API, topology spread across nodes, readiness (database reachable, instance registered, first recovery pass done, 503 while draining). The chart gains `coordinator.ha.*` (`charts/kubeclaw/templates/deployments.yaml:140-145`).
- **PDB.** A `PodDisruptionBudget` (`maxUnavailable: 1`) in the component, created by the **deployer Role**, which gains `policy` `poddisruptionbudgets` `get, create, patch` (`deploy/reference/deployer/deployer-rbac.yaml:92-106`, there is no such rule today). A PDB grants nothing.
- **Peer NetworkPolicy.** `coordinator-gateway-ingress` (`deploy/base/coordinator.yaml:404-421`) gains `{podSelector: {matchLabels: {app: coordinator}}}` on 9003 (gateway forwarding) and 9002 (activity detail forwarding); `coordinator-egress` (`:284-286`) gains coordinator to coordinator on the same ports. The trust argument: a coordinator already holds the signing keys and reaches the database.
- **RBAC.** No new coordinator permission (no Kubernetes Lease, HA-D3).
- **Connections.** Per replica: pool (`KUBECLAW_DB_MAX_CONNECTIONS`, default 10), readiness checker 1 (`config.rs:155-156`), lock connection, leader connection, LISTEN connection. Postgres `max_connections` must cover N x (pool + 4).
- **Single-namespace mode.** Nothing needs a cluster-scoped object; unchanged limits.
- **Broker.** The broker keeps one replica and calls the Service; forwarding makes any replica correct. Broker HA is a follow-up.

### HA-D24. Listener TLS refused in active mode (row 24)

- **Rule.** Startup in active mode refuses (exit 70, named error) when admin, blob or gRPC listener TLS is configured (`net.rs:250-296`, `config.rs:291-320`). The gateway listener is plain HTTP and unaffected. Documented as unsupported; a follow-up adds peer CA and name verification. `coordinator_instance.tls` records the setting for operators.

### HA-D25. Postgres restart or failover (row 25)

- **Rule.** Postgres restart or failover kills every lock, LISTEN and probe session at once. Every replica exits 70 and restarts; every running turn spends one resume. This is documented, tested (R11), and not mitigated. `KUBECLAW_TURN_MAX_RESUMES` (default 3) counts it. Two Postgres restarts within one turn's life plus one other cut (a drain, a node loss) exhaust the default 3 resumes. No mechanism change.

### HA-D26. No standby mode (row 26)

- **Rule.** No warm-standby mode ships. The only reusable part of the rejected HA1, early health routes (`/healthz` 200 and `/readyz` 503 while starting), is built in R1 because the active startup order (HA-D4) needs them: listeners that serve only health bind first and the instance is not Ready until step 6.

### HA-D27. Mode gating and configuration (rows 27, 30; principle P5)

- **Names.** `KUBECLAW_COORDINATOR_MODE` = `single` (default) | `active` (gated until R11); `KUBECLAW_COORDINATOR_DRAIN_SECONDS` (`0..=600`, default 0 single / 120 active); `KUBECLAW_COORDINATOR_PEER_CONNECT_MS` (default 2000, `500..=10000`); `KUBECLAW_COORDINATOR_SIGNAL_POLL_MS` (default 2000, `500..=10000`, test hook range); `KUBECLAW_COORDINATOR_LEADER_POLL_MS` (default 2000). Until R11, `active` is accepted only with `KUBECLAW_UNSTABLE_ALLOW_ACTIVE=1`, a hidden variable documented as unstable and test-only (not in INSTALL or the chart); without it startup refuses `active`. The e2e harness gets a `replicas` option in R3 and sets both. R11 removes the gate and the variable.
- **Single mode** runs exactly today's behaviours: blocking singleton lock first, startup claim of foreign rows (now the dead-owner path, which in single mode sees every other owner as dead), no forwarding, no signal listeners other than the local ones. Each cycle's tests assert that the single-mode suites are unchanged.

### HA-D28. Test strategy (row 29)

- Unit and integration tests per cycle (two `Wiring`s on one database are fine for logic that touches only rows).
- **Split-brain and failover tests use separate processes**: two `Wiring`s in one process share process-global statics (`registration.rs:68`, `channel/device.rs:72`, `delegation.rs:385`, the metric maps).
- Race tests force the race with a hook, never with timing; liveness tests kill the lock session with `pg_terminate_backend`, not the process, and a "frozen" replica is simulated by `SIGSTOP`.
- e2e: the harness can run 2 replicas from R3 (HA-D27) and R3, R4, R6, R7, R8, R9 and R10 each carry a 2-replica smoke test; R11 adds the dedicated HA profile with 3 replicas and the full suite. The host is flaky under load (`host-flaky-hardware`); a fourth cluster is optimistic, so the HA profile replaces one shard when the gate runs it.

## 5. Hazards table (review 7.4, outbound)

| Hazard | Rule | HA-D |
|--------|------|------|
| Frame order within a conversation | one order: outbox row id per instance; no newer Start before an older unsent row | D16 |
| Start through the outbox, chunks direct | owner sends chunks only after its Start row is sent on its own session; stops at End | D16 |
| Duplicate frames after failover | `acks`: at-least-once, adapter dedupes; non-`acks`: claim before send, at-most-once; unique `(instance, turn_id, kind, seq)` | D16 |
| Adapter reconnects to another replica mid-turn | turn stays with owner; must-deliver frames via outbox; streaming for that turn stops | D16 |
| Two sessions of one instance on two replicas | presence table picks the routing target; admission lock orders inbounds | D9, D15 |
| Inbound replayed to another replica | safe: `inbound_seen` dedupe in Postgres (`crates/store/src/inbound.rs`) | D15 |
| Lost NOTIFY | 2 s poll | D8 |
| Stale owner writes after takeover | owner and execution predicates | D2 |
| Forwarder as amplifier | token verified before any lookup | D11 |

## 6. Residual risks

1. **Side effects outside Postgres are not fenced.** An owner whose heartbeat ages past 15 s while its lock and lease are still live is treated as dead (`instance_alive`, HA-D3) and its turns are claimed; it can keep making side effects outside Postgres until its next failed renewal, up to about 20 s. An LLM call, a tool Job, an egress request or a frame already sent by a replica that is later fenced cannot be undone. A resumed turn can repeat a side effect (`docs/INSTALL.md:3432-3435` already says so). Operators with non-idempotent tools set `KUBECLAW_TURN_MAX_RESUMES=0` or a longer drain.
2. **Per-replica limits are N x** (HA-D20); operators who sized limits for one replica divide.
3. **A Postgres restart costs one resume per running turn** (HA-D25).
4. **Node-loss detection is bounded below by about 25 s** (server-side keepalives), in every design; the lease (60 s) is the worst case for a frozen process.
5. **Forwarding adds a hop and a pod-to-pod dependency**; a NetworkPolicy mistake shows as `turn_ended` for a share of calls. A metric and a startup self-check against one peer are part of R10.
6. **Cross-session ordering** for two sessions of one instance is by admission order only.
7. **The leader is a soft hot spot** for gated duties; a leader change pauses them for up to about 25 s. **Double-leader window:** a paused ex-leader that thaws mid-pass can act for up to its ping bound (about 8 s) while a new leader exists; harmless only because every leader duty is idempotent or CAS-guarded (HA-D7), and the pass re-verifies leadership just before side effects.
8. **Release discipline:** a release with a migration is a full stop (enforced at startup, HA-D6), so such a release has a short outage.
9. **Activity detail is lost with its owner** (unchanged); the unfiltered activity stream shows only the local replica.
10. **Usage budget overshoot.** Gateway usage reservations (`Reservations`, `usage.rs:665-668`) are in memory per replica, so a budget can be overshot by the in-flight reservations held on the other replicas (at most N-1 replicas' worth of concurrent worst-case estimates); the spend itself is in Postgres. `usage.rs` holds no other in-memory hard limit (checked); other per-process limits are in inventory row 32.
11. **Postgres restarts and the resume cap** (HA-D25).

## 7. Cycles

Order: R1 identity, R2 fencing, R3 recovery, R4 singletons, R5 admin state, R6 signal bus, R7 conversation slots, R8 approvals, R9 outbound, R10 forwarding, R11 active mode on. Dependencies: R2 before R3; R6 before R7, R8, R9; R7 before R9; R10 needs R1, R3 and R5; R8 needs R5 (limiter) and R6; R11 needs all. The active startup branch is built in R1 (gated), so R2 and R3 can run two real coordinator processes on one database; from R3 the e2e harness can run 2 replicas (HA-D27), and R3, R4, R6, R7, R8, R9 and R10 each carry a 2-replica smoke test. Nothing depends on a later cycle. Each cycle merges into `programme/coordinator-ha` on its own, with the gate green in single mode. R7 and R9 expect a review-and-fix cycle each.

### R1. Replica identity
- **Scope.** Migration `coordinator_instance`; per-instance lock before the row, in **both** modes (single mode registers too, HA-D4); the **active startup branch** (HA-D4 steps 1-6, the leader connection and the leader try loop, `LeaderGate` skeleton), reachable only with `KUBECLAW_UNSTABLE_ALLOW_ACTIVE=1` plus `KUBECLAW_COORDINATOR_MODE=active`; pooler self-check; ping on its own connection; early health routes (listeners bind health-only first; liveness passes during migrations); instance row `stopped_at` on clean stop; INSTALL: single-to-active (and back) is a full stop; `docs/PROJECT-STATE.md:2523` and INSTALL figures corrected; the mode config field and the `KUBECLAW_UNSTABLE_ALLOW_ACTIVE` gate.
- **Decisions.** HA-D3, HA-D4, HA-D7 (leader try loop only), HA-D26, HA-D27 (mode field and gate).
- **Single-mode behaviour changes (stated, pinned by tests).** (1) The coordinator now registers a `coordinator_instance` row and holds a per-instance lock in single mode. (2) Early health routes: `/healthz` answers 200 and `/readyz` 503 while the process is starting and migrating, where today nothing listens until the lock is held and migrations are done (`server/serve.rs`, `deploy/base/coordinator.yaml:225-231` startup probe); liveness therefore passes during a long migration. Pin tests assert both, plus that a refused or failed startup still exits with the same codes.
- **Tests.** Unit: ping bound holds while another statement hangs on the leader connection; pooler self-check refuses a connection whose lock vanishes (simulated by running the check across a pooled connection); instance row visible only after the lock. Integration: two real coordinator processes in active mode on one database register distinct rows and elect one leader; `pg_terminate_backend` of the lock session makes the peer see the instance dead; clean stop sets `stopped_at`. e2e: existing `singleton_lock.rs` unchanged in single mode.
- **Single-replica.** The blocking singleton lock stays first; the new row and leader connection are added after; behaviour and exit codes unchanged.

### R2. Fencing
- **First task.** Enumerate every turn-attributed writer and classify each as `fence` or behind owner admission (HA-D2 attribution rule): task and background-run inserts, usage spend, audit rows, tool-call rows, quota consumption, attachments, approval rows, and anything else found by grepping callers that take a turn id. The enumeration goes into section 8 before code changes.
- **Scope.** `store::turn::fence` and guarded `mark_running`, `end`, `release`, transcript and message appends, resume-record writes, approval writes for the turn; lease self-stop as `Fenced`; renewal timeout; `turn.execution` plumbed into every writer. Split-brain test with two real processes (the R1 active branch).
- **Decisions.** HA-D2.
- **Tests.** Unit: every guarded statement returns `Fenced` after a takeover; a fenced turn creates no task, spend or tool-call rows; the helper serialises against `take_over` row locks. Integration: a turn whose renewals are blocked stops itself `Fenced` before the lease lapses and writes nothing afterwards. Process-level: replica A is paused (`SIGSTOP`) past the lease, B takes the row, A is resumed; A's writes are all rejected and B's turn completes once. e2e: none new.
- **Single-replica.** Predicates always match when one process owns every row; no new failure path.

### R3. Dead-owner recovery
- **Scope.** Replace `claim_all_foreign_unfinished` and `sweep_on_start` by dead-owner recovery with resume (fast path by instance lock, slow path by lease); remove `startup_claim_all`; staggered claim preference; the periodic pass resumes; **e2e harness `replicas` option** (per-pod port-forwards by pod name, `e2e/harness-lib.sh`, `e2e/cluster-up.sh`, sets `KUBECLAW_UNSTABLE_ALLOW_ACTIVE=1`). The plain cancel of a dead owner's pending approvals (`UPDATE approval_request SET state='cancelled', ... WHERE turn belongs to the dead owner AND state='pending'`) lands here; R8 later makes every decision a CAS.
- **Decisions.** HA-D5.
- **Single-mode behaviour changes (breaking, stated and tested).**
  1. A dead owner's `running` turn is **resumed** by the periodic pass; today the periodic pass ends it `interrupted` and only the startup pass resumes (`turn/recovery.rs:11-12`). In single mode after a crash-restart this is not visible (the startup pass already resumed); it differs only for a row that lapses while the process lives, which in single mode is the process's own row and is not claimed.
  2. Pending approvals are cancelled **per dead owner's turn** instead of cancel-all by `sweep_on_start`. In single mode after a restart every other owner is dead, so the end state (all stale pending rows cancelled) is the same; a pending row of a live owner is never cancelled.
- **Tests.** Each single-mode end state is pinned: restart with a running turn, a queued turn and a pending approval gives the same rows as before (existing `restart_recovery.rs` and resume suites unchanged), plus new pins for the two changes above. Integration: a live peer's rows and approvals are never touched; a peer whose lock session is killed is recovered at once, its running turn resumed and its pending approvals cancelled; a stopped peer (`stopped_at`) likewise; two recoverers race for one row and exactly one resumes. **2-replica e2e smoke:** kill the owner mid-turn; a peer resumes the turn under its original id.
- **Single-replica.** After a restart every other owner is dead, so recovery claims exactly what claim-all claimed; the two differences above are the only ones.

### R4. Singletons
- **Scope.** Leader lock and `LeaderGate`; schedule CAS; `task.supervisor_instance` and adoption rule; prober and health write ordering; gated loops list of HA-D7; capability notifications once.
- **Decisions.** HA-D7.
- **Tests.** Integration: a due schedule fires once and spends quota once under a forced race (by construction, through the `SKIP LOCKED` claim); a conversation that is busy elsewhere consumes no quota and writes no audit row over several ticks; a background Job of A is neither adopted nor reaped by B while A lives and is adopted after A dies; each gated loop passes on exactly one process; leadership moves when the leader's probe session is killed. e2e: schedule and background-run files unchanged. **2-replica e2e smoke:** one schedule fires exactly once across 2 replicas.
- **Single-replica.** The sole process always wins the leader lock; the CAS always matches.

### R5. Shared admin state
- **Scope.** `admin_session`, `login_attempt`/code limiter tables, `registry_generation` and its poller; the cache invalidations of HA-D20; leader prune of sessions.
- **Decisions.** HA-D19, HA-D20.
- **Tests.** Unit: limiter semantics identical to the in-memory tests (reuse them). Integration: a session issued on wiring A is valid and revocable on B and survives a restart; a manifest change on A is seen by B within the poll; the login limiter backs off across wirings. e2e: login and admin API suites unchanged.
- **Single-replica.** Same semantics against rows; sessions now survive restarts (a documented change).

### R6. Signal bus
- **Scope.** LISTEN connection and dispatcher; channel set of HA-D8; poll helper with the 2 s fallback and the post-reconnect poll; `kc_mcp_cancel` handler; metrics; `turn.cancel_requested_at/_by` columns, the admin-cancel write and the owner's cancel poll; uses the R3 harness `replicas` option.
- **Decisions.** HA-D8, HA-D10 (admin cancel), HA-D21 (broadcast half).
- **Tests.** Unit: dispatcher routes each channel; a lost notify is covered by the poll (notify dropped by a test hook, consumer still wakes within the poll). Integration: reconnect triggers one poll of every consumer; a `/mcp` cancel on A cancels a task-scope call on B. **2-replica e2e smoke:** cross-replica cancel (turn cancelled through replica B's admin port while running on A; needs the `cancel_requested_at` column, which R6 adds with its consumer, the owner cancel poll).
- **Single-replica.** The bus runs against itself; consumers react to local notifies exactly as to their existing in-process wakeups.

### R7. Conversation slots
- **First task.** Confirm the admission-outcome table of HA-D9 against the code (every caller of `enter`, `enter_recovered`, `try_start`; the `maintenance` kind; subagent, nested, parked and approval-waiting paths) and correct the spec before any schema is committed. State in the spec that a resumed turn on another replica holds the database slot and new inbounds queue against it.
- **Scope.** A migration step that runs **before** the unique index is created: per `(channel_instance_id, conversation_ref)` it ends older duplicate `running` rows as `interrupted` (`end_reason='interrupted'`, `ended_at=now()`), keeping the newest by `started_at, id`. Then the unique index, `queue_seq`, `admitted_by`, claimable rows (`admitted_by NULL`, dead or draining admitter), admission lock, hand-off, fallback claim waiting on the slot, `cancel_requested_at/_by` consumers beyond R6 (conversation delete, principal erase, resume gate); the `maintenance` turn kind for retention and conversation delete; schedule and task-result fires deferring on a unique violation (HA-D7, same as today); `TurnControl` kept as executor.
- **Decisions.** HA-D9, HA-D10, HA-D7 (defer on busy).
- **Tests.** Unit: the whole existing `TurnControl` suite unchanged. Integration (two wirings): two turns of one conversation never run at once under a forced race; queue order follows `queue_seq`; the admitter's death moves a queued head to a peer; a draining replica's queued rows become claimable and a follow-up inbound stored while draining, for a conversation with a running turn, is run by a peer in order; cancel set on B stops a turn on A within the poll and survives A's death (resumed turn ends `cancelled`); a scheduled fire and a task-result delivery with a busy slot are `Deferred`/deferred, consume nothing and stay due, exactly as in single mode; retention, conversation delete and the orphan heal hold the database slot through a `maintenance` row; the index migration, run against seeded duplicate `running` rows for a key, ends the older ones `interrupted`, keeps the newest, and then creates the index. Admission order: B's in-memory slot is idle while A's row is `running`; B ends up `queued` with the dedupe key recorded once and no concurrent execution; a forced unique violation demotes to `queued` and never runs without a row. **2-replica e2e smoke:** two inbounds on two replicas for one conversation serialise.
- **Single-replica.** The index and caps never trip against one process; the database check is a no-op.

### R8. Approvals
- **Scope.** CAS on `approval_request`; owner waiter by notify plus poll; `approval_event` table with the global-lock insert; ids rendered as decimal strings in the SSE `id:`; SSE from the table; live rows store `channel_code_hash`; `/approve CODE` resolves live rows; expiry by CAS; the `row_view` record-failed path removed. **kc-approval-ui (separate repository, `kc-approval-ui`):** check whether the UI parses SSE ids and fix it there if it does.
- **Decisions.** HA-D12, HA-D13.
- **Tests.** Unit: CAS outcomes, event ids monotonic and equal to commit order under concurrent writers. Integration: a decision on B for a turn on A wakes A's waiter; `/approve CODE` on B decides A's live approval; expiry and decision racing give one winner; an SSE stream resumes on another wiring's listener from `Last-Event-ID` with no gap and no `reset`. **2-replica e2e smoke:** decide an approval on the other replica. Existing approvals suites unchanged.
- **Single-replica.** Same observable behaviour; ids become decimal strings of a bigint (documented).

### R9. Outbound
- **Scope.** `channel_session` presence, `attach_seq`, `kc_session` supersede notify; outbox for the full frame list and every instance with the per-class semantics of HA-D16; ordering rules; best-effort drop when the owner has no session; revocation generation, notify, re-check on short poll and on admit; **schedule and unsolicited-work firing on a session-holding replica, else any after 10 s** (HA-D17).
- **Decisions.** HA-D15, HA-D16, HA-D17, HA-D18.
- **Tests.** Unit: frame classification; ordering rule (no newer Start before an older unsent row); non-`acks` row claimed before send and not replayed after a simulated crash. Integration: adapter attached to replica B receives the Start, approval prompt and End of a turn owned by A in order, and no chunks; the adapter moves to C mid-turn and the End is applied once (delivered once to a non-`acks` adapter, deduped by an `acks` adapter); two sessions of one instance on two replicas route to the highest `attach_seq` and the older is closed via `kc_session`; rotate on A severs the session on B within the poll; a directly admitted inbound with a stale hash is refused. **2-replica e2e smoke:** an adapter on a non-owner replica gets Start and End. Channel matrix and Signal suites unchanged.
- **Single-replica.** The owner holds the only session: frames go direct as before; observable delivery semantics (at-least-once for `acks`, at-most-once otherwise) are unchanged.

### R10. Forwarding
- **Scope.** `forward.rs` (owner lookup cached by turn id, 421 `not_owner` handling, single retry, reverse proxy, guard header, streaming); owner-side admission (not `Fenced`, fresh monotonic lease confirmation) on every turn-mode gateway call; gateway turn-mode step; activity detail and per-turn stream forwarding; `/mcp` turn-scope cancel; peer NetworkPolicy; pod IP and ports from the downward API; forwarding self-check against one peer; metrics.
- **Decisions.** HA-D11, HA-D14, HA-D21 (forwarded half), HA-D23 (policy part).
- **Tests.** Unit: token verified before any lookup (a bad token causes no database query and no connect); header passthrough list and no `Authorization` added; guard header stops a second hop; connect timeout 2 s; 421 triggers one re-lookup and one retry; the cache entry is dropped on 421, connect failure and after 30 s; admission refuses a `Fenced` turn and a stale confirmation. Integration (two wirings): a gateway call for A's turn sent to B succeeds, counts against A's budget and streams a large body without buffering; an owner that died answers `turn_ended` only when no live owner exists; activity detail on B for A's turn. **Process-level:** SIGSTOP the owner past its lease, let a peer take over, thaw the owner, send a call through the stale cache entry; assert the old owner refuses (421, turn stopped locally) and the new owner serves it. Ownership changes between lookup and arrival: the first attempt gets 421 from the former owner and the retry reaches the new owner; a second 421 gives `turn_ended`. **2-replica e2e smoke:** a forwarded gateway call.
- **Single-replica.** The owner is always the local replica; the forwarder is never entered, and the owner-side admission check passes (the lease loop confirms every 20 s).

### R11. Active mode on
- **Scope.** Remove the `KUBECLAW_UNSTABLE_ALLOW_ACTIVE` gate; `KUBECLAW_COORDINATOR_MODE` and the other names of HA-D27 become the documented interface; `deploy/components/coordinator-ha`, chart values, RollingUpdate, PDB and the deployer Role rule, grace period, topology spread, readiness; drain; version-aware claiming and the release rule enforcement; TLS refusal; INSTALL, PROJECT-STATE, ADMIN-API, CHANGELOG (`stop`/`roll` marker), capability author guide (a failover looks like a restart to a capability).
- **Decisions.** HA-D6, HA-D22, HA-D23, HA-D24, HA-D25, HA-D27.
- **Tests.** Unit: config parsing and refusals (TLS, pooler); the release-rule check. Integration: a rolling pair with different `binary_version` leaves resumable rows to the newer replica.
- **Full HA e2e suite** (`e2e/tests/ha_*.rs`, 3 replicas, dedicated profile; decision row 29): kill mid-turn; rolling restart under load (assert at most one resume per turn); singleton exactly-once (one-shot and cron schedule, background Job, leader kill between ticks); cross-replica cancel; cross-replica approval (API and chat code); SSE continuity across a replica kill; adapter moved to another replica mid-turn (End arrives once, in order); two adapters of one instance on two replicas; Postgres restart with three replicas (all exit 70, every running turn spends one resume, service recovers); a paused replica that thaws after takeover (fenced, no double effect); pooler refusal (start behind a transaction-mode pooler, expect the named error). Then one full gate with three replicas and the existing suite once against the HA profile.
- **Harness.** Per-pod port-forwards by pod name; `e2e/cluster-refresh.sh:287-308` waits with `rollout status` (now completes); `e2e/gate.sh` runs `ha_*` on the HA profile only and lists them in `e2e/gate/whole-file-retry.txt`.
- **Single-replica.** The default component is untouched; mode defaults to `single`.

## 8. Verify before building

Items the review marked unverified, with the answer where the code was read for this spec (answers marked **checked** were read; **open** must be confirmed by the named cycle).

1. **Do `/approve CODE` rows store what the code is checked against?** **Checked: no for live approvals.** Parked rows store `channel_code_hash` (`crates/store/migrations/0080_approval_notice.sql:25`, `crates/store/src/approval_notice.rs:99`), looked up by `find_parked_by_code` (`channel/mod.rs:1604`); live approvals keep the code in the in-memory registry only. R8 must populate the column for live rows (HA-D12).
2. **Does a directly admitted inbound re-check the credential hash?** **Checked: no.** `verified_hash_still_current` is called at attach (`channel/mod.rs:763`) and on the dequeue path (`:2372`) only. R9 adds the check (HA-D18).
3. **Shape of `admin/activity_api.rs`.** **Checked:** three handlers read the in-memory hub, `list_route` (`:178`), `get_route` (`:208`) and `events_route` (`:408`, optional `turn` filter), with a SSE adapter around the hub at `:275-400`. There is no separate cross-turn firehose; `events_route` without `turn` is the unfiltered stream. R10 forwards the filtered (per-turn) form to the owner; the unfiltered stream is local-only (HA-D14).
4. **sqlx migrator refusing unknown migrations and taking its own lock.** **Answered in R1:** a database holding migration 99999 makes the binary exit 1 with "migration 99999 was previously applied but is missing in the resolved migrations", before serving, never ready, no `coordinator_instance` row (`crates/coordinator/tests/replica_process.rs`). Original note: `crates/store/src/lib.rs:88-91` uses `sqlx::migrate!(...).run(pool)` with sqlx 0.8 defaults (`crates/store/Cargo.toml:15`); the sqlx source is not in the local registry. From knowledge: `ignore_missing` defaults to false (an applied migration the binary lacks is an error) and `run` takes a Postgres advisory lock. R1 adds a test that starts a binary against a database with an extra migration row and asserts it exits before serving; HA-D6's startup check does not rely on it.
5. **Does turn resume cancel the resumed turn's pending approvals?** **Open** (R3): `turn/recovery.rs:11` does so for interrupted rows; read the resume branch before relying on it. HA-D5 cancels them explicitly in the recovery transaction either way.
6. **Are the service reaper's backend deletes and the startup creation of API anchor rows (`server/wiring.rs:552`) idempotent under concurrency?** **Open** (R4). The reaper is leader-gated anyway; the anchor rows need an `ON CONFLICT DO NOTHING` check.
7. **Can an agent run's gateway token be mapped to its owner from the claims alone?** **Open** (R10): `gateway/mod.rs:1088` suggests a run id is present; agent runs have their own owner column (`crates/store/src/agent_run.rs:308`). Background runs run on their owner and the lookup uses the run row.
8. **How foreground tool Jobs are labelled** (risk 494 optional sweep). **Open** (R4); the sweep is optional and stays out of scope unless the label already carries the owner.
9. **Does the approval UI treat SSE event ids as opaque?** **Open** (R8): read `kc-approval-ui` (separate repo) before changing the id format; fix there if it parses ids.
10. **`TurnControl` admission outcomes.** A first-pass table is in HA-D9. **R7's first task is to confirm it against the code** (every caller of `enter`, `enter_recovered`, `try_start`, the `maintenance` kind, and per-owner fairness at `turn/control.rs:22-28`) before the schema is committed.
11. **Is the lease renewal statement's runtime bounded well under the lease?** **Open** (R2): `renew_leases` has no client timeout today (`turn/durable.rs:365-375`); the self-stop needs one.
12. **Tool-Job cleanup and capability lifecycle on a replica that never received the call.** **Open** (R10): confirm that no capability lifecycle hook depends on the replica that dialled it.
13. **Turn-attributed writers (R2).** **Checked** against the code at HEAD fd5b0cd1 (the store and coordinator code is unchanged since db578b3b): every write that takes a turn id, a `TurnContext`, a `TurnLink` or a delegation claim, with the class that guards it. Tasks 2, 3 and 5 of R2 guard exactly the functions named here. Paths are relative to `crates/coordinator/src/` unless prefixed `crates/store/src/` (written `store/`); a store function and its coordinator callers share one row.

    Classes: **F** = guarded by `fence` in the write's own transaction (or by an inline `owner_instance`/`execution` predicate); **A** = behind `LiveTurns::admit` immediately before the write, so a fenced turn writes nothing; **O** = already conditional on the instance's own lease or on the `agent_run` owner and execution (not turn-attributed, no change); **X** = exempt, the reason in the row.

    | Id | Writer (store function; coordinator caller) | Class | How |
    |----|---------------------------------------------|-------|-----|
    | W1 | `turn::mark_running` (`store/turn.rs:391`); `durable::mark_running` (`turn/durable.rs:202`) from `channel/mod.rs:2406` | F | inline owner and execution predicate; `Fence` from `fence_of(turn_id)` |
    | W2 | `turn::end` (`store/turn.rs:413`); `TurnRowGuard::end` and `Drop` (`turn/durable.rs:251`, `:258`) | F | strict `Fence` captured at registration |
    | W3 | `turn::end` by `durable::end_row` fallbacks (`turn/durable.rs:180`; `channel/mod.rs:1846`, `:2413`, `:2448`, `:2506`, `:2519`; `schedule/mod.rs:432`; `task/delivery.rs:786`, `:1033`; `turn/recovery.rs:875`, `:919`) | F | `end_if_owned` (owner predicate only), ambiguity 6 |
    | W4 | `turn::end` by recovery (`turn/recovery.rs:282`, `:290` in `settle_row`; `:580` orphan sweep; `:679` over cap; `:740` `settle_refused_row`) | F | `take_over` first (new at `:282`, `:290`), then `end` with `Fence::of(&row)` |
    | W5 | `turn::release` (`store/turn.rs:430`) | F | follows `end` |
    | W6 | `turn::release_inbound_turn` (`store/turn.rs:437`); `channel/mod.rs:2492` | F | `fence` first in the same transaction |
    | W7 | `turn::set_conversation_id` (`store/turn.rs:657`); `durable::set_conversation` (`turn/durable.rs:210`) from `channel/mod.rs:2593` | F | inline predicate |
    | W8 | `turn::set_end_routed` (`store/turn.rs:643`); `turn/mod.rs:4704`, `turn/recovery.rs:979` | F | inline predicate |
    | W9 | `turn::merge_resume` (`store/turn.rs:286`); from `store/conversation.rs:959`, `store/task.rs:1467`, `store/task_group.rs:396` | F | inline predicate; the caller's transaction already holds `fence` |
    | W10 | `turn::null_payload` (`store/turn.rs:449`); `store/conversation.rs:964` (inside the `append_user_row_for_turn` transaction of W13) | F | inline predicate |
    | W11 | `turn::renew_leases` (`store/turn.rs:461`); `turn/durable.rs:369` | F | owner predicate exists; now returns `(id, execution)` |
    | W12 | `conversation::append_message` (`store/conversation.rs:695`) via `Transcript::append` (`turn/mod.rs:1532`; assistant row `turn/body.rs:1045`) | F | new `append_message_fenced` |
    | W13 | `conversation::append_user_row_for_turn` (`store/conversation.rs:880`); `persist_user_row` `turn/mod.rs:4269` (user row, attachment bind, retained text, retraction tombstone) | F | `fence` first in its transaction |
    | W14 | `conversation::finish_assistant_rows` (`store/conversation.rs:742`); `turn/mod.rs:396` | F | `fence` first |
    | W15 | `conversation::set_delivered_summary` (`store/conversation.rs:787`); `turn/body.rs:508` | F | `fence` first |
    | W16 | `conversation::insert_summary_if_newer` (`store/conversation.rs:1173`); compaction `turn/mod.rs:4231` | F | `fence` first |
    | W17 | `conversation::insert_tool_result_unless_answered` (`store/conversation.rs:2231`); `turn/mod.rs:5153` (panic reconcile), `turn/resume.rs:230` (dangling heal) | F | `fence` first; the heal passes the resumed turn's fence |
    | W18 | `task::inject_result` (`store/task.rs:1403`); `turn/mod.rs:5482` | F | uses `TurnLink` fence |
    | W19 | `task_group::inject_group_results` (`store/task_group.rs:301`); `turn/mod.rs:5515` | F | uses `TurnLink` fence |
    | W20 | `attachment::store_outbound_attachments` (`store/attachment.rs:341`); `turn/mod.rs:455` | F | `fence` first |
    | W21 | `approval_request::insert_in` (`store/approval_request.rs:113`); `turn/approval_row.rs:167` | F | fence argument; the row task carries the turn's `Fence` |
    | W22 | `approval_request::resolve_with_audit_by` (`store/approval_request.rs:155`); `turn/approval_row.rs:271` | F | same |
    | W23 | `task::create_task` (`store/task.rs:433`); `task/create.rs:153`, `task/background.rs:1195`, `turn/agent/mod.rs:1294`; `agent_run::insert` (`store/agent_run.rs:253`); `turn/agent/mod.rs:999`, `:1337` | F | `create_task_for_turn` and `insert` take `Option<&Fence>`; a fenced turn creates no task or run row |
    | W24 | quota `LlmTurn` consume (`turn/body.rs:574`) | A | `admit` before |
    | W25 | quota `ToolInvocation` consume (`turn/mod.rs:1915`, `admit_call`) | A | `admit` at the top of `admit_call`; covers W27 |
    | W26 | quota `TaskCreate` / `AgentRun` consume (`task/create.rs:137`, `task/background.rs:1173`, `turn/agent/mod.rs:1280`, `:953`) | A | `admit` before |
    | W27 | audit rows on the turn path (`turn/mod.rs:953`, `:1194`, `:2612`; `turn/hooks.rs:1163`; `turn/agent/launcher.rs:254`, `:267`; `turn/warm.rs:198`) | A | the `admit_call` admission; none written when refused |
    | W28 | hook notice enqueue (`turn/notice.rs:105`) | A | `admit` before |
    | W29 | tool output rule counters and audit (`turn/body.rs:729`, `:753`, `:764`; `task/store_result.rs:176`) | A | `admit` before |
    | W30 | egress workload registration (`turn/egress.rs:44`; store `register_workload` `store/egress.rs:167`) | A | `admit` before the Job |
    | W31 | gateway turn-mode writes after step 5: refusal audit (`gateway/mod.rs:991`), authorize audit (`policy.authorize` at `:1300`), approval-required audit (`gateway/mod.rs:1242`, `gateway/mcp.rs:1246`), run-scope audit note (`gateway/mcp.rs:902`), attachment read audit and quota (`gateway/attachments.rs:40`, `:93`), quota consume (`gateway/mod.rs:1394`) | A | step 5 (`gateway/mod.rs:1099`) swaps `is_live_at` for `admit`; every write above runs after it |
    | W32 | stored End frame: `channel_outbound::enqueue` and `mark_sent_by_turn` (`channel/sink.rs:589`, `:605`) | A | the `Fenced` ending sends nothing; R9 owns the durable outbox |
    | W33 | volume lease rows (`turn/volume.rs:173`, `:319`, `:544`, `:608`, `:658`, `:667`) | O | conditional on the instance's own lease owner |
    | W34 | warm sandbox rows (`turn/warm.rs:63`, `:137`, `:193`, `:251`, `:300`, `:486`, `:545`) | O | same |
    | W35 | `agent_run` transcript, park, finish writes (`turn/agent/run.rs:967`, `:1026`, `:1054`; `task/agent.rs`) | O | already owner and execution conditional (the model) |
    | W36 | `turn::release_leases` (`store/turn.rs:478`), `release_for_reclaim` (`:601`) | O | owner conditional |
    | W37 | new-row inserts: `admit_inbound_turn` (`channel/mod.rs:1734`), `insert_running` (`schedule/mod.rs:669`), `insert_followup_row` (`turn/durable.rs:189`; `task/delivery.rs:706`, `:964`) | X | create a row, no owner yet; slot ordering is R4 and R7 |
    | W38 | `take_over`, `take_over_for_resume`, `claim_lapsed*` (`store/turn.rs:493`-`:600`) | X | the fence's counterpart |
    | W39 | approval cancel-on-drop (`turn/approval_row.rs:283`, `:294`) | X | CAS `pending -> cancelled`; R8 |
    | W40 | `insert_turn_cancel_audit` (`turn/mod.rs:5662`, from `audit_turn_cancel`; callers `turn/mod.rs:5043`, `channel/mod.rs:2414`) | X | written by the canceller, not the owner |
    | W41 | egress ingest (`gateway/egress_events.rs:476`) | X | broker-originated, serialised by its advisory lock |
    | W42 | task-mode gateway writes (`gateway/tasks.rs`, `gateway/task_self.rs`, task-mode audit `gateway/mod.rs:1318`) | X | attributed to a task id, not a turn |
    | W43 | schedule fire: quota, deny audit, advance (`schedule/mod.rs:106`, `:493`, `:708`; `set_last_turn_id_tx` `:665`) | X | creates the turn; R4 CAS |
    | W44 | task delivery: quota peek, defer (`task/delivery.rs:641`, `:904`) | X | creates the turn; R4 |
    | W45 | usage ledger: `usage::record_at` (`store/usage.rs:70`) via `RecordOnDrop` (`turn/body.rs:896`, `turn/channel_output.rs:587`, `turn/mod.rs:4188`, `turn/agent/run.rs:447`, gateway turn mode `gateway/operation.rs:232`) | X | **Deliberate deviation from the literal HA-D2 text** (moved here from the draft's W23, ruling of the controller): an in-flight LLM call's tokens are real cost, and the usage ledger is append-only attribution, not turn state, so a fenced turn still records the call it already paid for |
    | W46 | `approval_request::cancel_pending_for_turn` (`store/approval_request.rs:304`), `restart_cancelled_for_turn` (`:824`); `turn/resume.rs:207`, `:211` | F | **Added.** Resume writes approval rows of the resumed turn after `take_over_for_resume`; `fence` first with the resumed turn's fence |
    | W47 | agent-run API start: quota, `create_task`, `agent_run::insert` (`turn/agent/api.rs:417`, `:459`, `:545`) | X | **Added.** Started by an API key, no owning turn; the run's own owner and execution model (W35) takes over after insert |
    | W48 | `schedule::clear_pending_delivery_by_last_turn_id` (`store/schedule.rs:392`); `turn/recovery.rs:949` | X | **Added.** Schedule-row flag cleared by recovery after it ended and routed the turn; keyed by turn id but idempotent and not turn state |
    | W49 | task-complete hook notice enqueue (`task/events.rs:341`) | X | **Added.** Attributed to a task event, not a turn (`turn_ref: None`); deduped by event id |

    Counts: **F 24** (W1 to W23, W46), **A 9** (W24 to W32), **O 4** (W33 to W36), **X 12** (W37 to W45, W47 to W49), 49 rows. W3, W4, W23, W31 and W45 each bundle several call sites.

    Corrections to HA-D2:
    1. **Recovery does not take over before it ends today.** HA-D2 says recovery ends rows only after `take_over` in the same transaction (`turn/recovery.rs:282`, `:290`); the code ends them with the row still naming the dead owner. R2 makes the code match: `take_over` first (bumping `execution`), then `end` with the new `Fence`.
    2. **A missing turn row is not fenced.** `fence` returns `Absent` and passes, so turns without a durable row (`AdmitOutcome::KeyOnly`, non-recorded test turns) still run; only a row held by another owner or execution, or ended, is `Lost`.
    3. **`renew_leases` returns a count today**, not the renewed ids HA-D2 describes; it becomes `(id, execution)` pairs.
    4. **Usage rows are exempt (W45).** HA-D2 says a fenced turn creates no spend row; R2 keeps recording the usage of an in-flight call because the tokens are real cost and the ledger is attribution, not turn state.
    5. **Fallback ends use an owner-only predicate (W3)**, because the turn has left the live set and its execution is no longer known in memory.
    6. **HA-D2's helper signature** `fence(conn, turn_id, owner, execution) -> Result<(), Fenced>` is refined by R2 to take a `Fence` value and return `FenceState` (`Lost`, `Absent`, held), with statement and lock timeouts counted as `Fenced`.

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
- The decision log row 15 says unsolicited work is fired by a replica holding a session; the existing rule (`task/delivery.rs:637`) applies to delivery, not to schedules (`schedule/mod.rs:265-281` has no session filter), so the schedule filter is built in R9 (where `channel_session` arrives), not R4. R4 ships the CAS only.
- The plan's key `epoch` is the `execution` column (`crates/store/src/turn.rs:97`); the SSE "epoch" at `admin/sse.rs:223` is an unrelated per-process token. This spec uses `execution` for the former only.
- The `turn` table's instance column is `channel_instance_id` (not `channel_instance`); the proposed index uses it.
- `docs/PROJECT-STATE.md:2523` and `docs/INSTALL.md` give different stale-owner windows ("about 8 s" and "about 15 s"); neither includes the mutex wait. R1 corrects both.

## 11. As built

- [x] R1 replica identity: merged 9fc6d45e. `coordinator_instance` (migration 0110), instance lock + row in both modes, leader session and supervised `leader_try` behind `KUBECLAW_UNSTABLE_ALLOW_ACTIVE`, pooler self-check (single: WARN on false or error; active: exit 70), ping bound incl. mutex wait, health-only listener after the singleton lock and before migrations, `/readyz` `starting: <phase>` until gRPC is bound and served, heartbeat and instance ping run from register until `Replica::stop`, rows pruned after 7 days by every replica (moves behind the leader gate in R9). Single-mode changes: row and instance lock registered; early health routes; `/readyz` waits for serve. Active mode skips `sweep_on_start` and the claim-all until R3. `KUBECLAW_POD_IP` (default 127.0.0.1) is hidden until R11.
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
