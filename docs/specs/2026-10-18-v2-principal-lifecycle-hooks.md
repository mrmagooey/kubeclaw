# v2 principal lifecycle hooks (forgejo #99)

Status: approved by the maintainer in chat (2026-10-17: "Fix the remaining open issues"; design choice: deliver
`disabled`, `enabled` and `erased`). Branch `feat/principal-lifecycle-hooks` off `v2` after the #118 merge. Precondition: the #109 merge has added guide
`## 5l. Conformance suite` (check the guide's last `## 5` heading before starting).

## 1. Problem

Capabilities that keep per-principal data (memory, RAG indexes, per-user workspace databases) are never told when a
principal is disabled, re-enabled or erased. The data outlives the user (a retention and GDPR problem), and the only
workaround is polling an admin API the capability has no grant for. The turn hooks (`kubeclaw/on_turn_pre`,
`on_attachment`, `on_turn_post`, `crates/coordinator/src/turn/hooks.rs`) are bound to a turn and cannot carry this.

## 2. Design summary

Three new reserved hooks a capability may declare in `hooks[]`:

| Hook | Sent when |
|---|---|
| `kubeclaw/on_principal_disabled` | `POST /admin/users/:username/disable` changes the status (not on an idempotent repeat) |
| `kubeclaw/on_principal_enabled` | `POST /admin/users/:username/enable` changes the status |
| `kubeclaw/on_principal_erased` | `POST /admin/users/:username/erase` completes for the first time |

The event is written to a durable outbox IN THE SAME TRANSACTION as the state change, one row per capability that
declares the hook at that moment. A background worker delivers each row with at-least-once semantics and retries with
backoff. Delivery is a `tools/call` of the reserved name with a `purpose = "lifecycle"` identity token, not tied to any
turn and not checked against the principal's RBAC (the principal is the subject of the event, not the caller).

## 3. Manifest and validation

- `crates/proto/schemas/manifest-capability.schema.json` `hooks[].items.enum` and `KNOWN_HOOK_NAMES`
  (`crates/coordinator/src/admin/validation.rs`) gain the three names. The drift test that pins `KNOWN_HOOK_NAMES` to
  `HookKind` gains a second exhaustive match over the new `LifecycleEvent` enum (section 5) and asserts the combined
  count equals `KNOWN_HOOK_NAMES.len()` (6); the "three values" doc comments on `KNOWN_HOOK_NAMES` and `unknown_hooks`
  are updated.
- Lifecycle hooks are hidden from the model like every `kubeclaw/` name (existing filter), and `run_hooks` never calls
  them (it matches on `HookKind`, which does not gain variants).

## 4. Store

New migration `0047_principal_lifecycle.sql` (#118 took 0046):

```sql
ALTER TABLE "user" ADD COLUMN erased_at TIMESTAMPTZ NULL;

CREATE TABLE principal_lifecycle_outbox (
    id              BIGSERIAL PRIMARY KEY,
    event_id        UUID        NOT NULL,
    principal       UUID        NOT NULL,
    event           TEXT        NOT NULL CHECK (event IN ('disabled','enabled','erased')),
    capability      TEXT        NOT NULL,
    occurred_at     TIMESTAMPTZ NOT NULL,
    attempts        INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    leased_until    TIMESTAMPTZ NULL,
    delivered_at    TIMESTAMPTZ NULL,
    gave_up_at      TIMESTAMPTZ NULL,
    last_error      TEXT        NULL,
    UNIQUE (event_id, capability)
);
CREATE INDEX principal_lifecycle_outbox_pending
    ON principal_lifecycle_outbox (next_attempt_at)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
CREATE INDEX principal_lifecycle_outbox_order
    ON principal_lifecycle_outbox (principal, capability, id)
    WHERE delivered_at IS NULL AND gave_up_at IS NULL;
```

No FK to `"user"` or `capability_manifest`: the user row is a tombstone that stays, and a deleted capability's rows
are given up by the worker (section 6).

`crates/store/src/lifecycle_outbox.rs`:

- `enqueue_in_tx(conn: &mut PgConnection, principal, event, occurred_at) -> Result<u64>`: one `event_id` (v4), one
  row per `capability_manifest` row whose `hooks @> ARRAY[<reserved name>]::text[]`, `occurred_at` = the transition instant
  (`clock_timestamp()` value used for `status_changed_at` / `erased_at`). Returns the row count. Called inside the
  caller's transaction only.
- `lease_due(pool, batch, lease_secs) -> Vec<OutboxRow>`: `UPDATE ... SET leased_until = now() + lease WHERE id IN
  (SELECT id ... WHERE delivered_at IS NULL AND gave_up_at IS NULL AND next_attempt_at <= now() AND (leased_until IS
  NULL OR leased_until < now()) AND NOT EXISTS (an earlier undelivered, un-given-up row for the same principal and
  capability: `p.principal = o.principal AND p.capability = o.capability AND p.id < o.id`) ORDER BY id LIMIT batch FOR
  UPDATE SKIP LOCKED) RETURNING *`. The `NOT EXISTS` keeps per
  (principal, capability) order: `enabled` is never delivered before the `disabled` it follows. Safe with several
  coordinator replicas. `id` order equals commit order per principal because both writers hold a row lock on the
  user (`set_user_status`: the `user:<name>` advisory lock plus `FOR UPDATE`; `erase_principal_rows`: `FOR UPDATE`) and
  enqueue before commit; a test pins this.
- `mark_delivered(pool, id, lease)`, `mark_retry(pool, id, lease, attempts, next_attempt_at, error)`,
  `mark_gave_up(pool, id, lease, reason)`: each is conditional on `leased_until = <the lease stamp lease_due returned>`,
  so a worker whose lease expired cannot overwrite a newer outcome (it logs and drops its result).

Writers:

- `rbac::set_user_status`: on `Changed`, `enqueue_in_tx(&mut tx, id, disabled|enabled, <the stamped
  status_changed_at>)` as the last statement before `commit` (after the lockout guard, whose early `Err` drops the tx,
  so a rolled-back change never enqueues). `Unchanged`
  enqueues nothing.
- `principal_erase::erase_principal_rows`: in its transaction, if `erased_at IS NULL`: set `erased_at =
  clock_timestamp() WHERE erased_at IS NULL` and enqueue `erased` only when that UPDATE affected a row;
  `PrincipalEraseCounts` gains `newly_erased: bool` (counted in the "erased something" test that drives `audited`).
  A re-run (already erased) enqueues nothing. The erase route stays resumable:
  if an earlier step fails, `erased_at` is not set and no event is sent, so a capability is told only after KubeClaw's
  own erase has completed.
- `set_user_status(to_active = true)` on a user whose `erased_at` is set is refused: the `SELECT id, status` also reads
  `erased_at`, and the check runs BEFORE the `Unchanged` shortcut and the UPDATE, returning new outcome `Erased`. The
  route's exhaustive match maps it to `AdminError::conflict("user_erased", "an erased user cannot be re-enabled")`.
  Other writers of `status = 'active'` (grep, including any OIDC/login re-provision path) must not resurrect an erased
  user; the implementer verifies none exists or applies the same check. Disable of an erased user is `Unchanged` (it is
  already disabled).

## 5. Delivery (coordinator)

`crates/coordinator/src/lifecycle.rs`:

- `pub enum LifecycleEvent { Disabled, Enabled, Erased }` with `reserved_name()` (`kubeclaw/on_principal_<x>`) and
  `as_str()` (`disabled|enabled|erased`).
- `spawn_lifecycle_worker(deps, every)`: same loop shape as `spawn_service_reaper_with_interval` (first pass at once,
  `catch_unwind` per pass so a panic is logged and the loop continues). `LIFECYCLE_TICK = 5 s`, `LIFECYCLE_BATCH = 8`,
  `LIFECYCLE_LEASE = 150 s` (longer than the worst-case initialize + initialized + tools/call at the client's 30 s per
  request). A leased batch is delivered with bounded concurrency (`buffer_unordered(8)`, so a batch is one wave inside the lease); the ordering guard already
  gives at most one row per (principal, capability). Deps: `LifecycleDeps { pool, client: Arc<dyn CapabilityClient>,
  keyring: Arc<KeyRing> }`, spawned in `kubeclaw-coordinator` next to the service reaper with the existing
  `capabilities` client and keyring (the keyring is always loaded).
- Per leased row:
  1. Load the capability manifest by name (new `kubeclaw_store::capability::load_capability_manifest(pool, name)`). Gone, or no longer declares the hook → `mark_gave_up(reason =
     "capability_unregistered" | "hook_not_declared")`, audited.
  2. Mint `KeyRing::mint_lifecycle_identity(audience = capability name, ttl = LIFECYCLE_TOKEN_TTL = 60 s)` (new consts
     `LIFECYCLE_SUBJECT` / `LIFECYCLE_PURPOSE` beside `PROBE_*`, re-exported from the broker crate): `sub =
     channel_instance = conversation_ref = LIFECYCLE_SUBJECT ("kubeclaw-lifecycle")`, `purpose = "lifecycle"`, no
     principal claims (the probe token's shape, `mint_probe_identity`).
  3. `CapabilityClient::call_tool(endpoint, token, reserved_name, arguments, delegation = None, &CallContext::default())`
     with
     `arguments = {"principal": "<uuid>", "event": "<disabled|enabled|erased>", "event_id": "<uuid>",
     "occurred_at": "<RFC 3339 UTC>"}`. No delegation, no `_meta`.
  4. Success = a JSON-RPC result whose `isError` is absent or `false` → `mark_delivered`. Anything else (transport
     error, timeout, JSON-RPC error, `isError: true`) → retry: `attempts + 1`, `next_attempt_at = now + min(5 s *
     2^attempts, 1 h)`, `last_error` = a short fixed-shape reason (never the capability's body).
  5. A row that has failed at least once and whose `occurred_at` is older than `LIFECYCLE_MAX_AGE = 7 days` at a
     failure → `mark_gave_up(reason = "max_age")`. A row that has never been attempted (it waited behind an earlier
     row) always gets at least one attempt. There is no attempt cap besides the age. The decision is a pure function
     taking `now`.
- Every terminal outcome (delivered, gave up) writes one audit row via `kubeclaw_store::audit::insert_audit`:
  principal = the subject principal, verb `admin` (`authz_audit.verb` is CHECK-constrained to invoke/read/admin),
  resource `capability:<name>`, verdict `allow`, reason `lifecycle:<event> event_id=<uuid>
  outcome=<delivered|gave_up:<reason>> attempts=<n>`, via `Some("lifecycle")`.
- Delivery does not feed capability health (`deps.health`) and is not subject to `HOOK_PHASE_BUDGET`; the per-request
  timeout of the capability client applies.

## 6. Capability side

- **Guide** (`docs/capability-author-guide.md`): new section `## 5m. Principal lifecycle hooks` after `## 5l.`: the
  three names, when each fires, the argument object, the token (`purpose = "lifecycle"`, `sub = "kubeclaw-lifecycle"`,
  `aud` = your name, verify exactly as section 5b; refuse these hooks for any other purpose and refuse a lifecycle token
  on every other tool: `verify_identity` accepts any purpose, so this fence is the capability's), the delivery contract (at-least-once, deduplicate by `event_id`, per-principal order preserved,
  retried for up to 7 days with backoff, a non-error result acknowledges), what to do (`erased`: delete everything held
  for the principal; `disabled`: stop background work for it, keep data; `enabled`: resume), and that a capability
  registered after an event does not receive it. Section 5i's hook list and the manifest `hooks` table gain the names;
  the identity-token claim table's `sub` and `purpose` rows (now "`probe` ... absent on every other token") include
  `kubeclaw-lifecycle` / `lifecycle`.
- **Reference:** `reference/capability-echo` (a test vehicle) lists the three hooks in `tools/list` like its existing
  hooks and declares them in its e2e manifest; it requires `purpose = "lifecycle"` on them and refuses a lifecycle
  token on every other tool, appends
  `{event, principal, event_id}` to an in-memory list, and a tool `lifecycle_events` returns the list as JSON text
  (for the e2e test).

## 7. Tests

**Unit**
- `LifecycleEvent` names; `KNOWN_HOOK_NAMES` drift test covers both enums; schema accepts the new names.
- Backoff schedule (5 s, 10 s, ... capped at 1 h); max-age give-up decision (a never-attempted row past 7 days still
  gets one attempt); success classification (absent/false
  `isError` → delivered; true/error → retry).
- `mint_lifecycle_identity`: `purpose`, `sub` (not a UUID), `aud`, 60 s ttl, no principal claims; `verify_identity`
  accepts it for the audience.
- Reference echo: a lifecycle token on `echo` is refused; a non-lifecycle token on a lifecycle hook is refused.

**Integration** (`crates/store/tests`, `crates/coordinator/tests`, pg fixture)
- `set_user_status`: a real flip enqueues one row per declaring capability, an idempotent repeat enqueues none, a
  rolled-back transaction (last-admin lockout) enqueues none; enable after erase → `Erased`.
- `erase_principal_rows`: first run sets `erased_at` and enqueues; second run enqueues nothing.
- `lease_due`: order per (principal, capability) (an `enabled` behind an undelivered `disabled` is not leased);
  a leased row is not leased again before its lease expires; two concurrent leasers never get the same row.
- Worker against an in-process MCP server: delivered on success with the right arguments and a lifecycle token;
  retried after a 500 then delivered; given up when the capability is deleted; audit rows written.

**e2e** (`e2e/tests/principal_lifecycle.rs`, calls `ensure_control_plane()`): with `capability-echo` registered
declaring the three hooks, disable a fresh e2e user → within 30 s `lifecycle_events` lists `disabled` for that
principal; enable → `enabled`; disable + erase → `erased`, with distinct `event_id`s and in that order; enabling the
erased user → `409 user_erased`.

**Docs gate** (`e2e/tests/docs_principal_lifecycle.rs`): §5m names the three hooks, the argument keys, the purpose,
`event_id` deduplication and the 7-day window; the CHANGELOG `[0.1.0]` bullet cites #99.

## 8. Accepted risks

0. **Head-of-line blocking per (principal, capability):** a failing `disabled` row holds back that principal's later
   `enabled`/`erased` rows for that capability for up to 7 days (other principals and capabilities are unaffected).
1. **At-least-once, not exactly-once:** a capability that answers after the lease expires may see a duplicate;
   deduplicating by `event_id` is the capability's job.
2. **Seven-day window:** a capability down for more than 7 days misses the event (audited as `gave_up:max_age`).
3. **Not retroactive:** principals disabled or erased before this ships, and capabilities registered after an event,
   get nothing, and there is no replay; documented in §5m.
4. **No RBAC on delivery:** every capability that declares the hook is told about every principal, including ones it
   was never granted to. The payload is a principal uuid and an event name only.

## 9. Out of scope

Events for service principals, group membership, role changes or per-user service deletion; an admin API to list or
replay the outbox; conformance-suite checks for lifecycle hooks.

## 10. Done when

Workspace and e2e gates green (each run reviewed), merged to `v2`, pushed to forgejo, #99 closed with a comment linking
§5m.
