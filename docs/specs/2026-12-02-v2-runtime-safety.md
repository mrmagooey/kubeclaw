# v2 runtime safety (remediation R1 after the goal review)

Status: approved r3 (auto-develop remediation R1 after the goal review; coherent at round 3). Closes the runtime-safety gaps the Fable goal
review found in the 2026-11-29 architectural-review programme (integration branch `programme/arch-review`). Branch `fix/runtime-safety`.
Builds on `docs/specs/2026-11-30-v2-durable-turns.md`, `docs/specs/2026-12-01-v2-turn-resume.md` (cited as "TR"),
`docs/specs/2026-12-01-v2-usage-budgets.md`, `docs/specs/2026-12-01-v2-data-governance.md` and `docs/specs/2026-11-20-v2-structured-approvals.md`.

## Request and findings

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and absent
status scenarios", then, after scenario 6: "Once finished, task fable reviewers to re review the implementations vs their stated goals". The
review found gaps against goal items: phase 1 (1) "coordinator hard-singleton / in-memory turn queue and mid-turn restart loss with no end
frame", (6) "~18 unsupervised background loops", (3) "blobs ... opportunistic GC"; scenarios "token/cost accounting and budgets" and
"long-running autonomy across restarts". Constraints: no outward action; merge only into the local `programme/arch-review`; existing
patterns; YAGNI. Findings (facts verified in the tree on this branch):

- **F-singleton.** Startup recovery claims every foreign unfinished turn row whatever its lease (`store::turn::claim_all_foreign_unfinished_excluding`,
  `crates/store/src/turn.rs:547`, no `lease_until` predicate); `store::turn::end` and `mark_running` are unfenced ("no owner predicate, on
  purpose"); `server/db.rs::open_database` runs `approval_row::sweep_on_start`, which cancels EVERY pending approval. Only `replicas: 1` plus
  `Recreate` (`deploy/base/coordinator.yaml`) enforces one coordinator. A second live process (`kubectl scale`, a partitioned node, a wrong
  strategy) re-runs or ends the first one's turns: duplicate model calls and tool side effects, two Ends, cancelled approvals.
- **F-queue.** On SIGTERM `TurnControl::shutdown` (`turn/control.rs:1171`) denies queued waiters; `channel/mod.rs::run_dequeued` (arm
  `Err(Denied::Shutdown)`, `:2415`) ends the row `released`, frees the dedupe key and sends End `turn_error`. INSTALL ("A queued message is run
  again after a crash or restart", the durable-turns bullet), scenario-gaps row "Long-running autonomy across restarts" and CHANGELOG say queued
  messages survive a restart.
- **F-drain.** A turn that completes while the process drains on a non-`acks` instance gets `RouteOutcome::Buffered` (process memory only) from
  `send_end` (`turn/mod.rs:4513`); `set_end_routed` is recorded (`:4517`) and the row ends `completed` (`:4549`), so no later process ever resends
  the End.
- **F-loops.** A loop that ends outside shutdown stays dead (`supervise.rs` `EndGuard` logs once); `/healthz` is a constant `"ok"`
  (`net.rs:24`); no risk row; INSTALL's always-on loop list omits `turn_lease` and `turn_recovery`.
- **F-bypass.** A tool or capability may declare the `anthropic` catalog entry (`ANTHROPIC_CREDENTIAL`, `llm/anthropic.rs:32`) or a gateway
  upstream entry as a credential and call the provider through the broker with the operator's key: not in the usage ledger, not budget-checked.
  Nothing detects it; INSTALL says "every model call".
- **F-compaction.** Turn compaction (`turn/mod.rs` `compact`, `:3882-3907`) records usage inline; a turn cancelled or past its deadline mid-stream
  records nothing and counts nothing unmeasured. The other three `complete_metered` call sites use `usage::RecordOnDrop`.
- **F-blob.** `store::attachment::sweep_orphaned_blobs` (`attachment.rs:471`) is one unbounded `DELETE` with no lock or statement timeout, run by
  the hourly retention `blob` class (`retention.rs:335`) AND inline on every blob upload (`blob.rs:477`). (Review fix: the upload path no longer sweeps.)

## Scope

In: a process-lifetime Postgres singleton lock for the coordinator; queued inbound turns surviving SIGTERM; the drain-window End; loop
liveness; warnings for LLM credentials declared by tools and capabilities; the compaction drop guard; a batched blob sweep; their docs, tests
and risk rows.

Out: fencing every turn write by owner and execution (D1 option c, large, does not cover approvals or slots); a Kubernetes `Lease` object; an
automatic restart of a dead loop inside the process; refusing the LLM credential at registration; accounting for broker calls to the
`anthropic` entry (the warning only); non-inbound queued waiters (scheduled turns re-fire, follow-ups are redelivered by the delivery lease);
multi-replica coordination (still one replica, now enforced).

## Decision table (effective set; S ids replace the log's D ids)

| # | Question | Chosen | Why | Log |
|---|---|---|---|---|
| S1 | How to enforce one coordinator | A session-level Postgres advisory lock held for the process lifetime (`pg_try_advisory_lock(hashtextextended('kubeclaw-coordinator-singleton', 0))`), and the claim-all startup recovery and `sweep_on_start` stay as they are | One lock makes every "foreign rows are dead" assumption true at once without touching each write; honouring leases would still allow two live processes after 60 s; fencing is large; a `Lease` object needs RBAC and the DB is the shared truth anyway | D1 |
| S2 | Lock connection and wait | A dedicated connection outside the pool, taken before migrations in `open_database`; server-side keepalives; every statement bounded by 5 s (a timeout is an error: the connection is dropped and the attempt repeats on the poll); poll 2 s, WARN every 30 s, never time out, SIGTERM-aware at any point of the wait (exit 0) | A waiting newer pod must not migrate under a live coordinator; the pool is not reduced; a crash or node loss releases within seconds | D2' |
| S3 | Release | Explicit unlock and close LAST in `serve`, after loops, `shutdown_agents` and `release_leases`; a drop without unlock closes the connection | A successor must not claim while this process still writes | D2' |
| S4 | Lock lost at runtime | Conditional loop `singleton_lock`: ping at once, then every 3 s (5 s timeout); ANY loss of the session (ping error, ping timeout, a database restart) marks shutdown and exits 70 at once, no drain, no reconnect | A lock re-taken on a new session cannot rule out that another coordinator held it in between, claimed every turn and cancelled approvals; restarts are cheap because durable turns resume | D3'', D8'' |
| S5 | Test isolation | `CoordinatorConfig.singleton_lock: bool` (default true, no env var); lock functions take an explicit wait bound; an injectable loss action (production: `mark_shutting_down` then `exit(70)`; tests record the call and leave the process-global flag alone) | Tests must fail instead of hang or kill the test process | D4', D14 |
| S6 | Queued inbound on SIGTERM | Leave the row `queued` with its key and send no End, only when `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS` > 120 and the row's age <= max age - 120 s; else the old release + `turn_error` path | Makes the queue survive a planned rollout through the tested crash path; the margin covers the successor's start | D5'' |
| S7 | Non-inbound queued waiters | Unchanged; documented | YAGNI; their owners recover them | D6 |
| S8 | Drain-window End | Leave a completed row `running` (no `end_routed_at`) only when shutting down, non-`acks`, End only `Buffered`, `max_resumes > 0`, `resume_count < max_resumes` and within resume max age - 120 s; else today's behaviour | The next process's TR state-2 resend sends the End; bounded by `resume_count` | D7'' |
| S9 | Dead loops | Supervise records an "ended unexpectedly" set (cleared on `register`); `/healthz` on blob and admin answers 503 `{"status":"loop_ended","loops":[..]}` through an injected `LoopHealth`; the kubelet restarts the pod | Loops are `FnOnce` closures, so an in-process restart needs a factory for ~20 loops; a restart is now cheap and safe (durable turns, resume, S1) | D8', D8'' |
| S10 | Broker access to the LLM credential | Warn at tool and capability PUT (response `warnings` plus an INFO audit line); docs and a risk row; no refusal | A capability calling a provider directly is valid; the warning makes the spend visible to the operator | D9' |
| S11 | Turn compaction usage | `RecordOnDrop`, as `agent::run::collect` | Same guarantee as the other three call sites | D10 |
| S12 | Blob sweep | New `store::attachment::sweep_orphaned_blobs_batch(pool, limit)` with the `begin_batch` timeouts and `FOR UPDATE SKIP LOCKED`; retention's `blob` class loops it; the upload path runs one batch of 100, best effort | Bounds both paths and keeps prompt reclamation | D11 |
| S13 | Startup order | signal handler -> singleton lock wait -> migrations -> `sweep_on_start` -> catalog and keyring -> `build_wiring` -> `serve` (gateway listener, loops incl. `singleton_lock`, recovery phase 1, listeners) | One deterministic order | D15 |
| S14 | Exit codes | Lock lost to another holder = 70 (logged ERROR); SIGTERM during the wait = 0 | The kubelet restarts any non-zero exit; a waiting pod has started nothing | D16, D16' |
| S15 | Metric | `kubeclaw_coordinator_singleton_held` gauge (1 while held, 0 otherwise); `kubeclaw_loop_running` unchanged | Operators alert on it | D13 |
| S16 | Tests | Three levels (section 10); loop death and the zombie case have no e2e | Both are unreproducible in a cluster test | D14 |

## 1. The singleton lock

New module `crates/coordinator/src/singleton.rs` (`pub mod singleton;` in `lib.rs`). The statics and the gauge live there.

**Key.** `SELECT hashtextextended('kubeclaw-coordinator-singleton', 0)` is a signed `bigint` `k`. Advisory locks are scoped per database, so
two coordinators on different databases never contend.

**Connection.** `PgConnection::connect` from `config.database_url`, outside the pool: it does not reduce the pool but counts against Postgres
`max_connections` (INSTALL says so) and needs a SESSION-mode connection: behind a transaction pooler an advisory lock is meaningless (INSTALL
states this, as for the agent-run API start lock `store::agent_run::lock_api_start`, `agent_run.rs:1035`).

**Keepalives.** On the session: `SET tcp_keepalives_idle = 10`, `SET tcp_keepalives_interval = 5`, `SET tcp_keepalives_count = 3` (any user may
set them); a dead peer's session, and its lock, is gone within ~25 s (same node: the socket resets at once). Client side: TCP keepalive on the
socket where sqlx exposes it (implementer checks the pinned version; if not, the server-side setting is the contract and the 3 s ping covers us).

**API.**
```rust
pub struct SingletonLock { /* Arc<Mutex<Option<PgConnection>>>, identity, config */ }
pub struct LockIdentity { pid: i32, backend_start: Option<DateTime<Utc>>, postmaster_start: DateTime<Utc> }
pub async fn acquire(url: &str, shutdown: Shutdown, wait: Option<Duration>) -> anyhow::Result<Acquired>; // Acquired::{Held(SingletonLock), Shutdown}
impl SingletonLock {
    pub async fn release(self);                       // pg_advisory_unlock, then close
    pub fn spawn_loop(&self, shutdown: Shutdown, on_loss: LockLossAction, timing: LoopTiming) -> JoinHandle<()>;  // supervise::spawn_loop("singleton_lock", ..)
}
```
`wait` is `None` in production (never times out) and `Some(..)` in tests: exceeding it returns an error, so a mistaken test fails instead of hanging.

**Timeouts.** Every statement on the dedicated connection (and the connect) runs under `tokio::time::timeout` (5 s; connect 10 s). A timeout counts as an error: in `acquire` the connection is dropped and the attempt repeats on the 2 s poll. `acquire` `select!`s the shutdown signal around the whole connect/`try_lock` future, not just the sleep, so a hung statement cannot hold up SIGTERM. `release` bounds its unlock and close the same way. A `SingletonLock` dropped without `release` also wakes the loop (a `Notify`), which drops the connection at once.

**Wait.** `pg_try_advisory_lock($1)` every 2 s; the first FALSE logs WARN `another coordinator holds the singleton lock; waiting` and it repeats
every 30 s (the log names the cause). The wait `select!`s on `shutdown.wait()`: SIGTERM while waiting closes the connection and returns
`Acquired::Shutdown`, and the binary returns `Ok(())` (exit 0) at once; nothing was started. A waiting pod binds no listener, so every probe
fails; the startupProbe (`periodSeconds: 5`, `failureThreshold: 60`) restarts it after 300 s. That looks like a crash loop while another
coordinator is alive: intended, and INSTALL says so. On the success path the identity is recorded in one statement:
`SELECT pg_backend_pid(), pg_postmaster_start_time(), (SELECT backend_start FROM pg_stat_activity WHERE pid = pg_backend_pid())`.

**Startup order (S13).** `open_database(config, shutdown)` becomes: `singleton::acquire` (when `config.singleton_lock`) before the pool is even
built, then connect, `run_migrations`, `db_metrics`, samplers, readiness checker, `sweep_on_start`. It returns `Database { pool, readiness,
singleton: Option<SingletonLock> }`; the binary passes the lock through `Base` into `Wiring` (`singleton: Option<SingletonLock>`). In
`kubeclaw-coordinator.rs::run_server_inner` a `Shutdown` outcome returns `Ok(())` before `load_catalog_and_keyring`.

**Release last (S3).** `serve` ends with `release_leases`; the new last statement is `if let Some(l) = wiring.singleton.take() { l.release().await }`
(the loop `singleton_lock` stops with the other loops on the shutdown signal first; its connection is released through the shared mutex after
the loop task ended). An early return from `serve` drops the lock: `Drop` detaches and closes the connection (never returns it to a pool), which
releases the server-side lock; in-process `serve` tests therefore release it when `serve` returns.

**The loop (S4).** `singleton_lock` is a CONDITIONAL loop: add `"singleton_lock"` to `CONDITIONAL_LOOP_NAMES` (`supervise.rs:45`), spawned from
`server/loops.rs::spawn_background_loops` when the hook is on (always in production). It runs `SELECT 1` under a 5 s client timeout AT ONCE when
it starts and then every 3 s (`ping_every` 3 s, `ping_timeout` 5 s: a lost session is noticed within about 8 s), `handle.pass(Ok)` after each;
the gauge `kubeclaw_coordinator_singleton_held` is 1. ANY loss of the session (a ping error, a ping timeout, a database restart) is final:

1. Right before acting, re-check the shutdown flag. If a normal SIGTERM shutdown (or a release) is already under way, the loop stops quietly with
   `handle.finish()`: no exit 70.
2. Otherwise: gauge 0, `tracing::error!("the singleton lock session is lost; marking shutdown and exiting")`, then the loss action, with no drain:
   rows stay as they are and the successor recovers them; in-memory buffered non-`acks` Ends are lost (as for a crash). Production's action is
   `supervise::mark_shutting_down()` (so S9 does not 503 meanwhile) followed by `std::process::exit(70)`; the kubelet restarts the pod.

There is NO reconnect, zombie test or holder classification. A lock re-taken on a new session cannot rule out that another coordinator held it
in between, ran claim-all and cancelled approvals; restarts are cheap now, because durable turns resume.

**Test seam.** `LockLossAction` is `Arc<dyn Fn() + Send + Sync>`; `spawn_loop(shutdown, on_loss, timing)` takes it (and `LoopTiming`), so tests
pass a closure that records the call and does NOT touch the process-global shutting-down flag (test binaries are not polluted).

**Config hook.** `CoordinatorConfig.singleton_lock: bool` (`config.rs` next to `startup_claim_all:228`; defaults at `:765` and `:1832`; `Debug`
at `:382`), documented as a test hook with no environment variable. `serve_with` tests that run two `serve`s against one database set it
false. Coordinator tests use per-test databases (`kubeclaw_test_support::Guard` from `test_pool()`), and session advisory locks are per
database, so existing in-process `serve` tests (`turn_recovery_serve.rs:183`) take their own lock without contention. The implementer greps
every `serve(` and `open_database(` call in tests and sets the hook false only where two share a database.

**Metric.** `singleton::render(out)` appends `kubeclaw_coordinator_singleton_held` (HELP and TYPE always; the value 0 until acquired) to
`metrics::render_all` (`metrics.rs:22`), and to the HELP/TYPE list at `metrics.rs:89`.

## 2. The queued inbound turn on SIGTERM

`TurnControl::shutdown` is unchanged. `channel/mod.rs::run_dequeued`'s `Err(Denied::Shutdown)` arm (`:2415`) gains the gate:

- **Gates (all must hold)**: `deps.turn_recovery_max_age` > 120 s (config `turn_recovery_max_age_secs`; `0` or <= 120 keeps the old path); the
  turn has a durable row and, when it carries an idempotency key, that key is recorded (the case for adapter-sent inbounds); the row's age
  `now - created_at` <= `max_age - 120 s` (one `store::turn::get` read; a failed read takes the old path).
- **Margin.** 120 s covers the successor's start (image pull, lock wait). A successor that starts later finds the row older than max age and
  ends it `Expired` with the coded End `coordinator_restarted` (key kept, user told to resend) per `recovery.rs` `settle_row`: documented as
  "normally survives a rollout", never "always".
- **Kept path.** Nothing is written: the row stays `queued`, its dedupe key stays, no End is sent, the slot and the in-memory seen/idempotency
  bookkeeping that `release_turn_and_seen` (`:2454`) clears stay set (a replay by the adapter is deduped, not run twice). The arm returns the
  new `Dequeued::LeftForRecovery`; `handle_inbound_body` sends nothing and returns as for a session end. The row is owned by this process until
  `release_leases` hands it over at the end of `serve`; the next process's startup recovery takes it (`settle_row`: `(Inbound, Queued)` when
  young -> `take_over` -> `run_recovered_inbound`, `:2428`) under its ORIGINAL turn id through the same three dequeue gates.
- **Order.** Rows are claimed by `created_at, id` and admitted per-key FIFO (`admit_runs`), so the resumed running turn of a conversation runs
  before its queued successor (proven for SIGKILL by the e2e today).
- **Old path.** Max age 0, max age <= 120 s, too-old rows and failed reads keep `release_turn_and_seen` + `end_coded(turn_error)` and return
  `Released`.
- The non-`acks` End of the recovered turn is buffered in memory (the documented second-restart loss; one risk row, 444).

## 3. The drain-window End

In `turn/mod.rs` after `send_end` (`:4513-4525`): when ALL hold, `set_end_routed` is skipped and the row is left `running` through
`row_guard.leave_running()` instead of `row_guard.end(row_reason)` (`:4545-4551`): `deps.turn_control.is_shut_down()`; the instance is not
`acks`; `sent` is `Ok(RouteOutcome::Buffered)` (not `Delivered`); `deps.max_resumes > 0`; the row's `resume_count < max_resumes`; and its age
is within `turn_resume_max_age_secs - 120 s`. Otherwise today's behaviour. `resume_count` and `created_at` come from one read of the row
(`store::turn::get`); a failed read takes today's behaviour.

The implementer confirms the skipped `end` path has no other side effect: slot and dedupe release rely on the guard (`TurnRowGuard::Drop`
returns early when shut down and `leave_running` disarms it, `durable.rs:243-274`), the payload stays non-null (it is nulled by `end`), and
the assistant reply row is already stored. The next process's recovery resumes the row (`take_over_for_resume`); TR state 2 finds the stored
final reply, `end_already_routed` is false (`end_routed_at` unset, no stored End), and `resume.rs::resend_reply` sends the End once. Exhausted
resumes, `max_resumes = 0` and too-old rows end `completed` as before. Residual: if the successor refuses the resume for another reason
(credential revoked, gate), the turn ends `interrupted` with a coded End although its reply was produced; the reply row is stored and visible in
history. Also: an adapter that reattached to the dying process may already have received the End live (`Delivered` is excluded, so only a
`Buffered` End is resent, but a session attaching in the last instant can see both): a possible duplicate End (sentence added to risk 415).

## 4. Loop liveness

`supervise.rs`:

- `static ENDED: Mutex<Vec<&'static str>>` (unexpectedly ended loops), cleared for a name by `register(name)` (like `FINISHED`) and appended by
  `EndGuard::drop` only when `end_is_unexpected(name, is_shutting_down())` (`:221`).
- `pub struct LoopHealth(Arc<dyn Fn() -> Vec<&'static str> + Send + Sync>)` with `LoopHealth::global()` (the registry view; production) and
  `LoopHealth::fixed(..)` (tests inject a fresh one, so process-global statics poisoned by other tests cannot fail a health test).
- `net::healthz_router(health: LoopHealth)`: 200 `ok` while the set is empty, otherwise 503 with JSON body
  `{"status":"loop_ended","loops":["retention"]}` (sorted). The signature change touches `blob.rs:783`, `admin/mod.rs:686` (both pass
  `LoopHealth::global()` through their state) and the source-scan pin `admin/access.rs:447` (`.merge(crate::net::healthz_router())`, updated to the
  new text). The gateway listener's `/healthz` is its OWN handler (`gateway/mod.rs:1142`, `:1214`), not `healthz_router`: it stays a constant
  `ok` (the decision log said all listeners share the router; they do not). Only the liveness and startup probes on 9001 are consumers in the
  shipped manifests (`deploy/base/coordinator.yaml:225-243`); the implementer greps every other `/healthz` user (`e2e/tests/*.rs`,
  `admin_access_table.rs:221`, `metrics_endpoint.rs:48`) and keeps them green: with an empty set the answer is unchanged.
- The kubelet restarts the pod (liveness `periodSeconds: 10`, threshold 3 by default): a crash loop is visible as CrashLoopBackOff instead of a
  silent dead loop. The restart is cheap and safe (durable turns, TR resume, S1 lock).

**Early-return audit.** The implementer audits EVERY registration site (always-on and conditional, including the loops spawned by plain
`tokio::spawn` in `server/loops.rs:44-100`, the `guarded` ones, `retention`, `turn_lease`, `turn_recovery`, `channel_outbox`, the prober and the
new `singleton_lock`) for an `return` or `break` that ends the loop without `handle.finish()` and without being a shutdown: a legitimate end
(a loop with nothing to do for this configuration) calls `finish()`; any other early exit is fixed. A unit test per class that cannot be driven
end to end is replaced by the source-scan test in `supervise.rs` extended to flag a `return` in a registered loop body not preceded by a shutdown
select arm or `finish()` (best effort; the manual audit is the contract and is recorded in the commit message).

**Conditional classification.** `parked_notice` (`KUBECLAW_PARKED_APPROVAL_NOTICES`), `activity_sweeper` (activity hub) and `singleton_lock`
(hook) are in `CONDITIONAL_LOOP_NAMES`. The 503 applies to any loop that registered and ended unexpectedly, so a conditional loop that never
started cannot fail health. The INSTALL-vs-`LOOP_NAMES` doc test (T5) uses the same classification.

## 5. The LLM-credential warnings

`validation::llm_credential_warnings(kind: &str, name: &str, declared: &[String], llm_ids: &[String]) -> Vec<String>`; one warning per declared
id found in `llm_ids`, sorted:

> `credential anthropic is the coordinator's model credential: calls made through it bypass usage accounting and budgets; use uses.llm and the workload gateway instead`

**Targets.** `llm_ids` = `ANTHROPIC_CREDENTIAL` ("anthropic", `llm/anthropic.rs:32`) plus the configured ids of
`KUBECLAW_GATEWAY_EMBEDDINGS_UPSTREAM` and `KUBECLAW_GATEWAY_CHAT_UPSTREAM` (the `upstream` field of each configured `gateway::` operation
settings, `gateway/mod.rs:75`; `kubeclaw-gateway` itself is excluded by the existing config rule).

**Plumbing.** `AdminState.llm_credential_ids: Arc<[String]>` with `with_llm_credential_ids(..)` (`admin/mod.rs`, next to the other
`with_*` setters), set from `server/wiring.rs` where the gateway config and `ANTHROPIC_CREDENTIAL` are in scope; default empty (so every
existing test keeps its warnings array unchanged).

**Where.** Tool PUT (with or without `uses.llm`): after `egress_profile_warnings` (`registry_routes.rs:~462`), over `manifest.credentials`.
Capability PUT: after `ungranted_credential_warnings` (`:~902`), over `manifest.credentials` and, when set, `upstream.credential`. Each warning
also logs an INFO audit line (`tracing::info!(kind, name, credential, "manifest declares the coordinator's model credential")`) next to the
widening-declaration lines (`registry_routes.rs:96-230`). Never a refusal.

**Limits (docs state them).** Advisory only; a capability's own provider entries and users' own credentials are outside the ledger too; the
broker call itself is not metered.

## 6. The compaction drop guard

`turn/mod.rs::compact` (`:3882-3907`) replaces the inline `CallUsage`/`ledger.finish`/`record` block with the `agent::run::collect` pattern
(`run.rs:443-455`): `let mut rec = RecordOnDrop::new(&deps.pool, &deps.usage, usage_context(ctx, Source::Compaction), &deps.model);` the loop
sets `rec.usage`, then `rec.finish().await`; the stream error is returned after `finish`. A cancelled or deadlined turn drops the guard: it
settles through `RecordOnDrop::settle` (records what was measured, else `usage::unmeasured(Source::Compaction)`). The comment on never refusing
compaction stays. A call that fails to start (`complete_metered(..).await?`) still records nothing, as before.

## 7. The blob sweep batch

`store::attachment::sweep_orphaned_blobs_batch(pool, limit) -> anyhow::Result<u64>` (`attachment.rs`, beside `sweep_orphaned_blobs`, which stays
for the existing store tests and is documented as "unbounded; tests and tools only"). It opens `retention::begin_batch` (a `pub(crate)`
re-export; `lock_timeout` 2 s, `statement_timeout` 60 s, `retention.rs:16`) and runs TWO statements in it (review fix M1; the same pattern as
`delete_unreferenced_blobs`, "deletes in a NEW statement so its snapshot sees that commit"):

```sql
-- 1: pick and LOCK
SELECT b.channel_instance_id, b.sha256 FROM blob b
WHERE b.created_at < now() - interval '1 hour'
  AND NOT EXISTS (SELECT 1 FROM message_attachment ma WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256)
  AND {NOT_HELD_BY_TASK_OUTPUT}
ORDER BY b.created_at LIMIT $1 FOR UPDATE OF b SKIP LOCKED
-- 2: a NEW statement deletes the still-orphaned locked rows
DELETE FROM blob b USING unnest($1::text[], $2::text[]) AS p(channel_instance_id, sha256)
WHERE b.channel_instance_id = p.channel_instance_id AND b.sha256 = p.sha256
  AND b.created_at < now() - interval '1 hour'
  AND NOT EXISTS (SELECT 1 FROM message_attachment ma WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256)
  AND {NOT_HELD_BY_TASK_OUTPUT}
```
A bind that committed after the first statement's snapshot but before the lock was taken is invisible to statement 1 (a single statement would
delete the blob and hit the `message_attachment` foreign key), but statement 2 has a fresh snapshot, so its `NOT EXISTS` sees the reference and
the blob survives. Then the transaction commits. A row another transaction holds is skipped (`SKIP LOCKED`) and left for a later pass.

- **Retention.** `coordinator/src/retention.rs` `run_class`'s `_ =>` arm (`:330-337`) is replaced by a named `"blob"` arm (unknown classes bail) that loops
  `sweep_orphaned_blobs_batch(pool, BATCH)` like the other classes (`BATCH` 5000, `MAX_BATCHES` 20, `BATCH_PAUSE` 50 ms, `cap_reached`,
  `before_next_batch`, `counted_done`).
- **Upload.** The upload path does NOT sweep (review fix: a sweep on the request path ran deletes in an unauthenticated-adjacent hot path). The retention `blob` class (hourly, batched) is the only sweeper; orphans are eligible only after 1 h anyway.

## 8. Metrics

New: `kubeclaw_coordinator_singleton_held` (gauge, 0/1). Unchanged: `kubeclaw_loop_running`, `kubeclaw_loop_passes_total`,
`kubeclaw_loop_last_success_timestamp_seconds`; the new loop appears in them as `singleton_lock`. No new labels. INSTALL's metric table gets the
gauge row (the derived metric doc test needs it) and an example alert `kubeclaw_coordinator_singleton_held == 0`.

## 9. Docs to update (T5; line numbers as verified on this branch)

`docs/INSTALL.md`:
- `:1928` "The coordinator is not restarted (liveness stays on `/healthz`)": now "restarted when a registered loop ended unexpectedly (503)".
- `:2828-2833` "The coordinator runs exactly one replica, by design" and `:3662` "Run exactly one coordinator replica": now ENFORCED by the singleton
  lock; what a second pod does (waits, not Ready, WARN every 30 s, startupProbe restart after 300 s), session-mode connection, one extra
  `max_connections` slot, exit codes 0 (SIGTERM while waiting) and 70, a node loss releasing the lock after the keepalive (~25 s).
- `:2842-2845` "A queued message is run again after a crash or restart" and `:3729-3731` ("queued ones end `turn_error`") and `:3738` "A queued
  message survives a crash": SIGTERM now leaves queued inbound rows for the next process "normally"; max age 0 or a successor more than ~120 s
  late keeps the old behaviour (resend).
- `:3748-3751` the lost non-`acks` End bullet: the drain-window End and its limits.
- `:2877-2880` and `:3771-3774` ("Still ONE coordinator replica ... risks 111, 169, 417"): enforced; residual 417.
- `:4281-4285` loop list: add `turn_lease` and `turn_recovery` to the always-on list, a conditional list with `parked_notice`, `activity_sweeper`,
  `singleton_lock`; replace "is not restarted automatically" with the 503 and restart; `:3752` keeps its `turn_lease`/`turn_recovery` mention;
  metric row `kubeclaw_coordinator_singleton_held` in the table at `:4202`; example alert beside `:4293`.
- `:3462` "of every model call" becomes "of every model call made by the coordinator or through the workload gateway"; `:3529` "Invisible spend"
  bullet adds the broker `anthropic` credential bypass and the registration warning.
- The retention section: the `blob` class is batched; an upload never sweeps.

`docs/scenario-gaps.md`: `:70` (autonomy: the one-replica limit is enforced; queue and drain-window limits), `:69` (usage: the broker bypass
limit), `:71` (blob sweep batched), and the phase 1 "loop liveness" item at `:40` (liveness now fails on a dead loop).

`CHANGELOG.md` (the durable-turn entries sit in the `0.1.0 - unreleased` section, "Operator changes"): reword `:97` ("Every model call of the
turn loop, subagent runs, compaction and the gateway ... is recorded": add that a broker call with the `anthropic` credential is not), `:109`
(queued messages: "normally survives a rollout"; a successor more than ~120 s late or max age 0 asks for a resend), `:110` (non-`acks` End: the
drain-window End is left for the next process within the limits), `:111` ("The coordinator is still ONE replica": now enforced by the
singleton lock; slots and queue order stay per process) and `:113` (the two supervised loops: add `singleton_lock`; liveness now fails on a
dead loop). New entries in the same "Operator changes" list (behaviour change: a second coordinator pod waits for the lock; the 503
`/healthz`; the gauge; the warnings; the batched blob sweep). `[Unreleased] / Added` ("None.") is not used.

`docs/PROJECT-STATE.md`:
- Risk 417 (`:2479`) narrowed: a frozen owner now waits behind the lock; residual: the time between the session's server-side death and this
  process noticing it (<= ping 3 s + 5 s timeout, at most about 8 s), during which a successor may hold the lock while this process writes; only
  after the database itself dropped the session (restart, `pg_terminate_backend`, partition). The Any loss restarts the process (exit 70).
- Risk 415 (`:2480`) gains the duplicate-End sentence (section 3).
- Risks 111 (`:1664`), 169 (`:2036`) and 420 (`:2482`): notes that one replica is now enforced by the lock (slots and ordering stay per process).
- New risks from 441 (the highest existing is 440, `:2512`; `:145` says next is 441): **441** broker access to the LLM credential bypasses the
  ledger and budgets (warning only); **442** liveness-driven restarts can crash-loop on a persistently failing loop; **443** the lock is
  released only after the keepalive on node loss (and a successor more than ~120 s late loses a queued message); **444** the drain-window
  residual (interrupted End after a produced reply; the non-`acks` recovered End is buffered in memory, so a second restart loses it).
- The status row and `:145` (highest accepted risk 444, next 445; migration unchanged: none added).

## 10. Tests

**Unit** (in the touched crate source): `LoopHealth` 503 body and 200 on an injected set; `ENDED` set, cleared on `register`; the warning
builder (table: none, one, several, sorted, duplicates); the batch SQL text (limit parameter, both predicates, `SKIP LOCKED`); the key-half
masking of the lock key; the queued-gate arithmetic (max age 0, <= 120 s, exactly at the margin, too old) as a pure function; the drain gate as a pure
function (each of its six conditions false in turn); config default `singleton_lock == true`.

**Integration (database)**:
- `crates/coordinator/tests/singleton_lock.rs` (new): a second acquirer blocks (bounded wait errors) and succeeds after the first `release`;
  after a plain connection close and after a drop without release; SIGTERM while waiting returns `Shutdown` promptly (< 3 s); runtime loss
  (`pg_terminate_backend` on our backend) fires the injected loss action without touching the process-global flag; a hung ping (a SIGSTOPped or
  firewalled session is emulated with a statement that outlasts the timeout) counts as a loss; a SIGTERM already under way ends the loop quietly;
  the first ping is immediate; the gauge values.
- `durable_turns.rs:528` `a_queued_message_ended_by_shutdown_is_released_and_its_key_freed` and `channel_service.rs:3401`
  `a_queued_message_ended_by_shutdown_releases_its_recorded_key` are rewritten: the row stays `queued`, the key stays, no End, the running turn
  is `Running`, then a second process (`Recovery` with `with_resume`, as `turn_recovery.rs:507`) runs the message under its original turn id.
  New tests for the max-age-0, too-old and margin branches keeping the old release path and `turn_error`.
- Drain-window End (`turn_resume_recovery.rs` style): a turn completing after `shut_down` on a non-`acks` instance whose End is `Buffered` leaves
  the row `running` with `end_routed_at` null, and the next process resends the End once; `max_resumes = 0`, exhausted `resume_count`, an
  `acks` instance and `Delivered` all end `completed` as before.
- Loop death: a registered test loop that returns outside shutdown flips an injected `LoopHealth` to 503 on the real blob/admin router; the
  early-return audit's `finish()` cases stay 200; `graceful_shutdown.rs:304`-style liveness of all loops stays green.
- Compaction cancelled mid-stream (a `FakeLlm` stream that emits `Usage` then pends; the turn is aborted) records a `compaction` ledger row or
  counts unmeasured.
- Blob batch: respects `limit`, the age, the `message_attachment` and task-output predicates, `SKIP LOCKED` against a concurrent holder
  (`crates/store/tests/attachment.rs`, `task_output.rs`); the retention loop empties more than one batch; an upload deletes nothing (`blob_robustness.rs`); the M1 race (a bind committed between the lock and the delete) keeps the blob with no FK error.
- Registration warnings: tool PUT and capability PUT responses carry the warning for `anthropic` and a configured gateway upstream id, none
  otherwise, and the INFO line is logged (`common` log capture).

**e2e** (cluster):
- Extend `e2e/tests/restart_recovery.rs`: `resumed_turn_flow` (`:233`) sends the queued second message B for the rollout case too (today only
  `Interruption::Kill`, `:268-292`); after the rollout restart B is `queued` through the drain, then runs on the new pod under its original turn
  id after A's resumed End, with a normal End (`a_rollout_restart_resumes_the_running_turn_on_the_new_pod`, `:540`). The header comment is
  updated.
- New `e2e/tests/singleton_lock.rs`: scale the coordinator Deployment to 2 replicas; assert the second pod stays not Ready, its log has
  `another coordinator holds the singleton lock`, and the first pod stays Ready with its turns untouched; scale back to 1 and assert a single
  Ready pod. Registered in `e2e/gate` (cluster file, not in `no-cluster.txt`); the cleanup always scales back.
- Loop death and the zombie case have NO e2e (they cannot be provoked in a cluster test without a fault-injection hook); they are covered by the
  unit and integration tests above, and the real zombie case is not reproduced.

## 11. Residual risks (PROJECT-STATE 441-444, with the narrowed 417 and the 415 sentence)

- Frozen or zombie owner: at most about 8 s of writes beside a successor after the database dropped the session (417).
- A successor more than ~120 s after SIGTERM expires a left-queued message (the user resends); a recovered turn's non-`acks` End is buffered in
  memory and lost by a second restart (443, 444).
- The singleton lock does not make slots and ordering multi-replica (111, 169, 420 notes).
- A persistently failing loop crash-loops the pod (442); mitigated by CrashLoopBackOff visibility and the `kubeclaw_loop_*` metrics.
- A tool or capability can still spend the operator's model key through the broker (441); only a warning exists.
- A transaction pooler in front of Postgres defeats the lock; INSTALL states the requirement but nothing detects it.
