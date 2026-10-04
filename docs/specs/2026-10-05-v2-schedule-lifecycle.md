# KubeClaw v2 — schedule lifecycle (interface gap G2)

STATUS: APPROVED — auto-develop round 2 (round 1 of the independent
coherence review rejected, round 2 approved, 2026-10-04). Base: `v2` @
`09f20a6e`. Roadmap: `docs/plans/2026-10-04-v2-interface-gaps-roadmap.md`
(G2).

Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` (trust
tiers, authorization = grants ∩ channel ceiling) and the M2a schedule design
(`docs/specs/2026-09-12-v2-m2a-coordinator.md` §6: pinned principal /
channel / conversation, fire-time re-authorization, "never a silent drop").
This spec adds list and cancel to schedules. It does not change
`authorize()`, the unverified-ceiling rule, `schedule_turn`'s creation
semantics, quota kinds, or the workload gateway.

## 1. Why

The user's aim: *"ensure that the foundational capabilities and interfaces
are designed so that kubeclaw can support a wide range of agentic usage, not
necessarily that rag is built into the product."*

Today a schedule can be created and never touched again. `kubeclaw/schedule_turn`
creates a row; `crates/store/src/schedule.rs` has `create_schedule`,
`grant_schedule_invoke`, `due_schedules`, `mark_schedule_failed`,
`set_pending_delivery`, `set_last_turn_id`, `clear_pending_delivery_by_last_turn_id`
and `advance_next_fire_at` — no read, no cancel. A user who says "stop
watching that fare" has no way to be obeyed; an operator who must remove a
user, a channel or a runaway recurring turn must edit SQL; and
`delete_channel_instance` (`crates/store/src/registry.rs` ~870-915, the query at ~910) refuses to
delete an instance while *any* schedule row exists, with no supported way to
remove those rows. Any long-lived automation built on schedules is blocked
by this.

## 2. Decisions

| # | Decision |
|---|----------|
| D1 | Two model built-in tools, `kubeclaw/list_schedules` and `kubeclaw/cancel_schedule`, plus admin routes and CLI verbs. **Capabilities cannot manage or create turn schedules**: `kubeclaw/*` tool names are refused at the workload gateway by design (`gateway/mcp.rs` ~465). A capability's own background work belongs in its own deployment using service-mode gateway access (author guide §5). This is a deliberate boundary, recorded in the roadmap. |
| D2 | Model scope = the **current conversation**: `(principal, channel_instance, conversation_ref)` from the turn's pinned `TurnContext`, never from tool arguments. A schedule can be cancelled only from its own conversation or by an admin. If the conversation or its channel is gone, the admin route is the recovery path (stated in the operator docs). |
| D3a | **Cancelled wins over failed.** `mark_schedule_failed` and `advance_next_fire_at` are SQL no-ops when `cancelled_at IS NOT NULL` and return a distinguishable `ScheduleWrite::SkippedCancelled` the scheduler logs (no failure audit written by the scheduler); `due_schedules` filters cancelled rows; status derivation checks cancelled first. |
| D3b | Quota: creation stays rate-limited (token bucket, `ScheduleCreate`); cancel refunds nothing; there is no active-count slot to free. Documented, not changed. List and cancel consume no quota. |
| D3c | Cancel leaves an **in-flight** turn and its delivery to complete (no retries exist). `last_turn_id` is kept. |
| D3d | Idempotent: cancelling an already-cancelled owned schedule succeeds with status `cancelled`. An unknown id and a not-owned id produce the **identical** result (no existence oracle). Role revocation is delete-if-exists. |
| D3e | Cancel is one transaction: `SELECT … FOR UPDATE` on the schedule row, set `cancelled_at = now()` and `cancelled_by`, delete both `schedule-invoke-<id>-user` / `-channel_instance` roles. The channel-instance delete guard excludes cancelled rows; cancelled rows are kept (orphaned after the channel is deleted — safe, `due_schedules` filters them). |
| D4 | No update tool. The cancel tool's description instructs: to change a schedule, create the new one first, then cancel the old; the pair is non-atomic (a failure between them leaves both active). |
| D5a | Store entry points: `cancel_owned_schedule(pool, principal, channel_instance, conversation_ref, id)` (scoped; the ownership predicate is always applied) for tools; `admin_cancel_schedule(pool, id, actor)` (unscoped) for the admin route. **No optional-predicate flag** and no shared "maybe-scoped" function. Admin cancel is audited through the existing admin-mutation audit mechanism (one `info` line naming the operator) and durably in `cancelled_by`. |
| D5b | Both tools are gated by `authorize(invoke, tool:kubeclaw/list_schedules | tool:kubeclaw/cancel_schedule)` — the same `authorize_tool` used at tool-list time and again at dispatch time — including the channel ceiling and the unverified-ceiling. A negative test on an unverified channel. |
| D6 | A turn that has started finishes. A not-yet-started fire is refused at fire-time re-authorization (the roles are gone) and, by D3a, does not mark the schedule failed. |
| D7 | Admin: `GET /admin/schedules?principal=&include_cancelled=&limit=&offset=` (default limit 100, max 500) and `DELETE /admin/schedules/:id` (soft cancel, idempotent); CLI `kubeclaw-admin schedule list|cancel`; new grant `admin:schedules` (covered by the bootstrap admin's `admin:*`, like every other `admin:<resource>`). |
| D8 | Model list: at most 50 entries, non-cancelled first then cancelled, each group newest first, `truncated: true` when more exist; `payload` and the failed reason are each truncated to 500 characters in the model view; fields `id`, `trigger`, `next_fire_at`, `payload`, `status`, `created_at` (+ `failed_reason` when failed). A list consumes no quota. |
| D9 | Failed schedules are listed with their reason and are cancellable. |

Resolutions of details the approved design left open (binding):

| # | Resolution |
|---|------------|
| R1 | Retired one-shots (`next_fire_at = 'infinity'`, 0006's retirement encoding) render `next_fire_at: null`; status stays `active` (the approved status set has no `completed`). The tool descriptions say "`next_fire_at: null` means a one-shot that has already run". |
| R2 | The model list includes cancelled rows (status `cancelled`), as D8's status set implies; there is no filter argument. **Ordering (controller ruling): non-cancelled rows (active and failed) first, newest first, then cancelled rows newest first, all inside the 50 cap, so cancelled rows can never crowd out live ones.** The admin list excludes cancelled rows unless `include_cancelled=true` and stays purely newest-first. |
| R3 | Not-found and not-owned both return the tool error text `no such schedule in this conversation` (an `isError` tool result, like `read_message`'s `no such message in this conversation`). A malformed `schedule_id` is a distinct argument error (it reveals nothing). |
| R4 | `principal` in the admin list is a **username** (like `audit authz --user`); an unknown username is 404. |
| R5 | Cancel does not touch `pending_delivery`. |
| R6 | `deny()` (the direct-audit deny path) now calls `mark_schedule_failed` **first** and writes its `authz_audit` row only if the write was `Applied`/`Missing`, so a cancelled schedule produces no scheduler-written failure audit. The deny row `authorize()` itself writes when the roles are already gone (§5.3) is the policy engine's own truthful decision record and is not suppressed. |
| R7 | `fire_one` runs `advance_next_fire_at` immediately after fire-time authorization allows (before `bind_turn` / `set_last_turn_id` / `set_pending_delivery`), so a cancel that lands between the authorization and the advance is caught by the advance's SQL predicate before any side effect. |
| R8 | `fire_one` becomes `pub` (`#[doc(hidden)]`) so the cancel-versus-fire race can be driven deterministically from an integration test by handing it a pre-cancel row snapshot. |

## 3. Data model

### 3.1 Migration `crates/store/migrations/0027_schedule_lifecycle.sql`

(0026 is `0026_identity_claims.sql`.)

```sql
-- crates/store/migrations/0027_schedule_lifecycle.sql
--
-- G2 schedule lifecycle (docs/specs/2026-10-05-v2-schedule-lifecycle.md).
-- A cancelled schedule is a SOFT delete: the row is kept (audit, status
-- display, channel-deletion orphan safety) and every reader that decides
-- "may this fire / is it live" filters on cancelled_at IS NULL.
-- `cancelled_by` records who cancelled: 'tool:<principal-uuid>' (the model
-- tool, running as that principal) or 'admin:<principal-uuid>' (the admin
-- route). Both columns are set together or not at all.
ALTER TABLE schedule
    ADD COLUMN cancelled_at TIMESTAMPTZ,
    ADD COLUMN cancelled_by TEXT,
    ADD CONSTRAINT schedule_cancel_pair
        CHECK ((cancelled_at IS NULL) = (cancelled_by IS NULL));

-- due_schedules' WHERE clause gains `cancelled_at IS NULL`; keep the partial
-- index matching it exactly (0006's comment).
DROP INDEX schedule_due_idx;
CREATE INDEX schedule_due_idx ON schedule(next_fire_at)
    WHERE failed_reason IS NULL AND cancelled_at IS NULL;

-- The model list and the cancel ownership predicate both filter on the full
-- (principal, channel_instance_id, conversation_ref) tuple and order by
-- creation time.
CREATE INDEX schedule_conversation_idx
    ON schedule(principal, channel_instance_id, conversation_ref, created_at DESC);
```

There is no `status` column. Status is derived (§3.2).

### 3.2 Status derivation

```rust
// crates/store/src/schedule.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus { Active, Failed, Cancelled }

impl ScheduleStatus {
    /// Cancelled is checked FIRST: a schedule that is both cancelled and
    /// failed (the cancel raced a fire-time deny) is `Cancelled`.
    pub fn derive(cancelled_at: Option<DateTime<Utc>>, failed_reason: Option<&str>) -> Self;
    pub fn as_str(self) -> &'static str; // "active" | "failed" | "cancelled"
}
```

### 3.3 Store row for list views

```rust
pub struct ScheduleSummary {
    pub id: ScheduleId,
    pub principal: PrincipalId,
    pub username: String,            // "user".username of `principal`
    pub channel_instance: String,
    pub conversation_ref: String,
    pub payload: String,             // full, untruncated
    pub trigger: Trigger,
    /// `None` = retired one-shot (`next_fire_at = 'infinity'`).
    pub next_fire_at: Option<DateTime<Utc>>,
    pub pending_delivery: bool,
    pub failed_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub cancelled_by: Option<String>,
}
impl ScheduleSummary { pub fn status(&self) -> ScheduleStatus; }
```

The selected `next_fire_at` expression is
`CASE WHEN s.next_fire_at = 'infinity'::timestamptz THEN NULL ELSE s.next_fire_at END AS next_fire_at`
(sqlx cannot decode `infinity` into `DateTime<Utc>`).

## 4. Store functions (exact signatures)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// This call cancelled it.
    Cancelled,
    /// It was already cancelled; nothing changed (idempotent success).
    AlreadyCancelled,
    /// No such schedule — for the scoped function this ALSO covers "exists
    /// but is not owned by this (principal, channel_instance,
    /// conversation_ref)". The two are deliberately not distinguishable.
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ScheduleWrite {
    Applied,
    /// The row is cancelled; the write was a SQL no-op (D3a).
    SkippedCancelled,
    /// No such row (deleted underneath the caller).
    Missing,
}

pub async fn cancel_owned_schedule(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    id: ScheduleId,
) -> anyhow::Result<CancelOutcome>;

pub async fn admin_cancel_schedule(
    pool: &PgPool,
    id: ScheduleId,
    actor: PrincipalId,
) -> anyhow::Result<CancelOutcome>; // NotFound = unknown id only

pub async fn list_conversation_schedules(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    limit: i64,
) -> anyhow::Result<Vec<ScheduleSummary>>;

pub async fn list_schedules_admin(
    pool: &PgPool,
    principal: Option<PrincipalId>,
    include_cancelled: bool,
    limit: i64,
    offset: i64,
) -> anyhow::Result<Vec<ScheduleSummary>>;

// signature changes (previously `-> anyhow::Result<()>`):
pub async fn mark_schedule_failed(pool: &PgPool, id: ScheduleId, reason: &str)
    -> anyhow::Result<ScheduleWrite>;
pub async fn advance_next_fire_at(pool: &PgPool, id: ScheduleId, trigger: &Trigger,
    now: DateTime<Utc>) -> anyhow::Result<ScheduleWrite>;
```

There is no function that takes an optional ownership tuple. Neither cancel
function substitutes a default for any ownership field; all are required
parameters. An empty `channel_instance` or `conversation_ref` is an equality
predicate on the empty string, not a wildcard.

### 4.1 SQL predicates

Ownership predicate (scoped cancel), inside the cancel transaction:

```sql
SELECT cancelled_at IS NOT NULL
FROM schedule
WHERE id = $1 AND principal = $2 AND channel_instance_id = $3 AND conversation_ref = $4
FOR UPDATE
```

Admin cancel:

```sql
SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = $1 FOR UPDATE
```

Both then call one private `finish_cancel(tx, id, already_cancelled, cancelled_by)`:

```sql
DELETE FROM role WHERE name = ANY($1);   -- $1 = ['schedule-invoke-<id>-user','schedule-invoke-<id>-channel_instance']
                                         -- role_permission / role_binding rows cascade (0002_rbac.sql)
UPDATE schedule SET cancelled_at = now(), cancelled_by = $2 WHERE id = $1;   -- only when not already cancelled
```

The role delete runs even when `already_cancelled` (delete-if-exists, D3d), so
a previously half-applied cancel converges. `cancelled_by` is
`tool:<principal-uuid>` for `cancel_owned_schedule` and `admin:<actor-uuid>` for
`admin_cancel_schedule`. If the SELECT returns no row the transaction is
dropped (rolled back) and `NotFound` is returned.

3a predicates:

```sql
-- due_schedules
WHERE next_fire_at <= $1 AND failed_reason IS NULL AND cancelled_at IS NULL

-- mark_schedule_failed
UPDATE schedule SET failed_reason = $2, pending_delivery = false
WHERE id = $1 AND cancelled_at IS NULL

-- advance_next_fire_at (cron)
UPDATE schedule SET next_fire_at = $2 WHERE id = $1 AND cancelled_at IS NULL
-- advance_next_fire_at (one-shot)
UPDATE schedule SET next_fire_at = 'infinity'::timestamptz WHERE id = $1 AND cancelled_at IS NULL
```

When such an UPDATE affects 0 rows, one follow-up query classifies it:
`SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = $1` → `Some(true)` ⇒
`SkippedCancelled`; `None` ⇒ `Missing`; `Some(false)` ⇒ `Err` (cannot happen —
nothing un-cancels — and must not be silently treated as success).

List queries (columns per §3.3, `JOIN "user" u ON u.id = s.principal`):

```sql
-- list_conversation_schedules ($4 = limit)
WHERE s.principal = $1 AND s.channel_instance_id = $2 AND s.conversation_ref = $3
ORDER BY (s.cancelled_at IS NOT NULL), s.created_at DESC, s.id DESC LIMIT $4

-- list_schedules_admin
WHERE ($1::uuid IS NULL OR s.principal = $1)
  AND ($2 OR s.cancelled_at IS NULL)               -- $2 = include_cancelled
ORDER BY s.created_at DESC, s.id DESC LIMIT $3 OFFSET $4
```

### 4.2 Channel-instance delete guard

`registry::delete_channel_instance` (`crates/store/src/registry.rs` ~870-915 (query ~910)):

```sql
-- before
SELECT EXISTS(SELECT 1 FROM schedule WHERE channel_instance_id = $1)
-- after
SELECT EXISTS(SELECT 1 FROM schedule WHERE channel_instance_id = $1 AND cancelled_at IS NULL)
```

`ScheduleInUse`'s display text and the 409 mapping are unchanged. Failed (not
cancelled) schedules still block deletion — by design they remain visible and
cancellable; the operator cancels them with `kubeclaw-admin schedule cancel`
(§7) and retries the delete. Cancelled rows remain after the instance is
deleted (orphaned; no FK since 0008).

## 5. Coordinator behaviour

### 5.1 Model tools

New module `crates/coordinator/src/schedule/lifecycle.rs`, re-exported from
`schedule/mod.rs` and `lib.rs`, registered next to `ScheduleTurnBuiltin` in
`kubeclaw-coordinator.rs`'s `builtins` vector. Both implement `BuiltinTool`
(`turn/tools.rs`); listing and dispatch authorization is the existing
`authorize_tool(policy, ctx, b.name())` in `visible_tool_list` and again in
`run_one_tool_call` — no new authorization code, so the grants ∩ channel
ceiling ∩ unverified-ceiling rule applies unchanged (D5b).

Constants:

```rust
pub const LIST_SCHEDULES_TOOL: &str = "kubeclaw/list_schedules";
pub const CANCEL_SCHEDULE_TOOL: &str = "kubeclaw/cancel_schedule";
pub const NO_SUCH_SCHEDULE: &str = "no such schedule in this conversation";
pub const MODEL_LIST_MAX: usize = 50;
pub const MODEL_TEXT_MAX_CHARS: usize = 500;
```

Pinning: `principal`, `channel_instance`, `conversation_ref` come from `ctx`
only. Neither arguments struct has a field for them (unknown JSON keys are
ignored by serde, exactly as `ScheduleTurnArgs`).

#### 5.1.1 `kubeclaw/list_schedules`

Description (exact):

```
List the scheduled turns created in THIS conversation (at most 50; live schedules first, then cancelled ones, newest first within each): both cron schedules and one-shot `at` schedules, including ones that have failed or been cancelled. Each entry has `id`, `trigger` ({"cron": ...} or {"at": ...}), `next_fire_at` (null for a one-shot that has already run), `payload`, `status` ("active", "failed" with a `failed_reason`, or "cancelled") and `created_at`. If more than 50 exist, `truncated` is true. Use an `id` with kubeclaw/cancel_schedule to stop a schedule.
```

Input schema (exact; `additionalProperties` deliberately not set, like
`schedule_turn`):

```json
{ "type": "object", "properties": {} }
```

Result (the `Value` returned by `call`):

```json
{
  "schedules": [
    {
      "id": "0b9f6f0e-6f58-4b47-9a53-5d7a2f4b7c11",
      "trigger": { "cron": "0 0 * * * *" },
      "next_fire_at": "2026-10-05T13:00:00+00:00",
      "payload": "check the fare",
      "status": "active",
      "created_at": "2026-10-05T12:01:14.250931+00:00"
    },
    {
      "id": "…",
      "trigger": { "at": "2026-10-04T09:00:00+00:00" },
      "next_fire_at": null,
      "payload": "…",
      "status": "failed",
      "failed_reason": "grant was revoked",
      "created_at": "…"
    }
  ],
  "truncated": false
}
```

Rules: `trigger` is `{"cron": <expr>}` or `{"at": <RFC3339>}`; timestamps are
`DateTime::to_rfc3339()`; `failed_reason` is present only when `status` is
`"failed"`; `payload` and `failed_reason` are truncated to
`MODEL_TEXT_MAX_CHARS` **characters**: if longer, the first 499 characters
followed by `…` (so the rendered value is at most 500 characters); an empty
conversation yields `{"schedules": [], "truncated": false}`; the handler
fetches `MODEL_LIST_MAX + 1` rows, returns the first 50 and sets
`truncated: true` iff a 51st existed. No quota is consumed.

#### 5.1.2 `kubeclaw/cancel_schedule`

Description (exact):

```
Cancel a scheduled turn created in THIS conversation so it never fires again. Provide `schedule_id` (from kubeclaw/list_schedules or from kubeclaw/schedule_turn). Cancelling an already-cancelled schedule succeeds. A turn that has already started still finishes. There is no update: to change a schedule, FIRST create the new one with kubeclaw/schedule_turn, THEN cancel the old one — the two steps are not atomic, so if the second fails both schedules stay active.
```

Input schema (exact):

```json
{
  "type": "object",
  "properties": {
    "schedule_id": { "type": "string", "description": "The schedule's id (a UUID)." }
  },
  "required": ["schedule_id"]
}
```

Results:

| Case | Result |
|------|--------|
| cancelled by this call | `{"schedule_id": "<id>", "status": "cancelled", "already_cancelled": false}` |
| already cancelled (owned) | `{"schedule_id": "<id>", "status": "cancelled", "already_cancelled": true}` |
| unknown id **or** not owned by this conversation | tool error (`isError: true`), text exactly `no such schedule in this conversation` — byte-identical for both |
| `schedule_id` is not a UUID | tool error, text `kubeclaw/cancel_schedule: invalid arguments: schedule_id must be a UUID` |
| missing `schedule_id` | tool error `kubeclaw/cancel_schedule: invalid arguments: <serde message>` |

On `Cancelled` the handler logs one `info` line: `tracing::info!(principal =
%ctx.principal.0, schedule_id = %id, "schedule cancelled by model tool")`.
No quota is consumed and none is refunded (D3b).

### 5.2 Admin routes

New `crates/coordinator/src/admin/schedule_routes.rs`, `const GRANT: &str =
"admin:schedules"`, order per the existing routes: `authenticated_principal`
→ `require_admin_grant` → validation → store. No escalation guard (a cancel
grants nothing; the same reasoning as `quota_routes.rs`). The list route
exposes other principals' payloads, so it is gated by its own grant (the
`audit_routes.rs` reasoning).

Routes registered in `admin/mod.rs`:

```rust
.route("/admin/schedules", get(schedule_routes::list_schedules_route))
.route("/admin/schedules/:id", delete(schedule_routes::cancel_schedule_route))
```

`GET /admin/schedules?principal=<username>&include_cancelled=<bool>&limit=<n>&offset=<n>`

- `principal` optional username; unknown ⇒ 404 (empty body).
- `include_cancelled` optional, default `false`.
- `limit` optional, default 100, must be 1..=500 else 400
  `limit must be between 1 and 500`; `offset` optional, default 0, must be
  ≥ 0 else 400 `offset must be 0 or greater`.
- 200 body:

```json
{
  "schedules": [
    {
      "id": "…uuid…",
      "principal": "…uuid…",
      "username": "alice",
      "channel_instance": "http-1",
      "conversation_ref": "conv-1",
      "trigger": { "cron": "0 0 * * * *" },
      "next_fire_at": "2026-10-05T13:00:00+00:00",
      "payload": "check the fare",
      "status": "active",
      "failed_reason": null,
      "pending_delivery": false,
      "created_at": "2026-10-05T12:01:14.250931+00:00",
      "cancelled_at": null,
      "cancelled_by": null
    }
  ],
  "limit": 100,
  "offset": 0,
  "has_more": false
}
```

  Payload is **not** truncated in the admin view; `next_fire_at` is `null`
  for a retired one-shot; `has_more` is true iff a row beyond `offset + limit`
  exists (fetch `limit + 1`). Order `created_at DESC, id DESC`.

`DELETE /admin/schedules/:id`

- `:id` not a UUID ⇒ 400 `schedule id must be a UUID`.
- `Cancelled` ⇒ 200 `{"id":"<id>","status":"cancelled","already_cancelled":false}`.
- `AlreadyCancelled` ⇒ 200 `{"id":"<id>","status":"cancelled","already_cancelled":true}`.
- `NotFound` ⇒ 404, empty body.
- Missing/foreign grant ⇒ 401/403 as for every admin route.

Audit (the existing admin-mutation mechanism: one structured `info` line per
successful mutation naming the operator, plus the `authz_audit` row the
`require_admin_grant` check itself writes). Exact line (emitted for both
`Cancelled` and `AlreadyCancelled`; `outcome` differs):

```rust
tracing::info!(
    admin = %principal.0, kind = "schedule", name = %id, action = "cancel",
    outcome = "cancelled" /* or "already_cancelled" */,
    "admin schedule cancel"
);
```

The durable record is `schedule.cancelled_by = 'admin:<operator-principal-uuid>'`
(written only by the call that actually cancels).

Grant seeding: `admin:schedules` needs no seed code. The bootstrap admin holds
`(admin, admin:*)` (`store/src/seed.rs:58`), which `matches_pattern` already
treats as covering every `admin:<kind>`. An operator who wants a narrower
role binds `{"verb":"admin","resource":"admin:schedules"}` through the
existing `role put` (the resource string is valid under `rbac::valid_resource_string`).

### 5.3 Scheduler semantics

`FireOutcome` gains a variant:

```rust
/// The schedule was cancelled before or while this firing was attempted.
/// Not a deny: no failure recorded, no scheduler-written audit row (D3a).
SkippedCancelled,
```

`fire_one` (made `pub`, `#[doc(hidden)]`, R8) changes:

1. After fire-time `authorize()`: on `Decision::Deny { reason }` call
   `mark_schedule_failed`; `SkippedCancelled` ⇒ return
   `FireOutcome::SkippedCancelled`; `Applied | Missing` ⇒ `Denied(reason)`.
2. After `Decision::Allow` and building `ctx`: call `advance_next_fire_at`
   **first** (R7). `SkippedCancelled` ⇒ return `FireOutcome::SkippedCancelled`
   with no further side effect (no `bind_turn`, no `set_last_turn_id`, no
   `set_pending_delivery`, no turn). `Missing` ⇒ `anyhow::bail!` (the row
   vanished mid-fire; `fire_due_schedules` logs and continues). Then
   `bind_turn`, `set_last_turn_id`, `set_pending_delivery(true)`, `run_turn`
   as today.
3. `deny()` (R6): call `mark_schedule_failed` first; only for
   `Applied | Missing` insert the `authz_audit` deny row; `SkippedCancelled`
   ⇒ return `FireOutcome::SkippedCancelled` and write nothing.
4. `fire_due_schedules` logs `tracing::info!(schedule_id = %id.0, "schedule
   fire skipped: cancelled")` for each `SkippedCancelled` outcome.

Race analysis (the four orderings of cancel C versus a fire F that already
holds a pre-cancel row snapshot):

| Order | Result |
|-------|--------|
| C commits before F's `authorize()` | roles gone ⇒ `authorize()` denies (writes its own deny audit row) ⇒ `mark_schedule_failed` is a no-op ⇒ `SkippedCancelled`; schedule stays `cancelled`, never `failed`. |
| C commits between `authorize()` Allow and F's `advance_next_fire_at` | the advance UPDATE's predicate matches 0 rows ⇒ `SkippedCancelled`; no turn runs. |
| F's `advance_next_fire_at` commits first | the fire is "started" (D6); the turn runs to completion, delivery completes (D3c); C then cancels the schedule for all later occurrences. |
| C and F's UPDATE contend on the row | `FOR UPDATE` / the UPDATE's row lock serialize them into one of the orders above. |

A scheduled turn **already running** when its schedule is cancelled continues
and is delivered; no later occurrence fires.

## 6. CLI

`crates/coordinator/src/bin/kubeclaw-admin.rs` gains `Command::Schedule(ScheduleArgs)`
with `--token` / `KUBECLAW_ADMIN_TOKEN` like every verb (`TokenArg`):

```
kubeclaw-admin schedule list [--principal <username>] [--include-cancelled] [--limit <1..=500>] [--offset <n>]
kubeclaw-admin schedule cancel <schedule-id>
```

- `list` issues `GET /admin/schedules` with the given query pairs and prints
  the response body pretty-printed (`render_manifest_json`).
- `cancel` issues `DELETE /admin/schedules/<id>` (id percent-encoded as one
  path segment by `admin_url`) and prints the response body pretty-printed.
  `<schedule-id>` is validated as a UUID client-side (clap value parser) as a
  convenience; the server re-validates.
- Error mapping through the existing `rbac_error_message(status, &body)`.
  A 404 on `cancel` prints exactly `not found` (that function's fixed 404
  text; no new mapping), pinned by the CLI test.

## 7. Operator and author documentation

- Operator (`docs/INSTALL.md`, new subsection under the operations checklist):
  list and cancel verbs; `admin:schedules`; that a **failed** schedule blocks
  `channel-instance delete` with 409 until cancelled; that cancel is a soft
  delete; that when a conversation or channel is gone the admin route is the
  only way to cancel; that cancel refunds no quota.
- Author (`docs/capability-author-guide.md`, new §5d "Turn schedules and
  capabilities"): the model tools exist, a capability cannot create or manage
  turn schedules (the gateway refuses `kubeclaw/*`), and the supported
  pattern for a capability's own background work (its own deployment +
  service-mode access, §5).
- `docs/PROJECT-STATE.md`: risks 136–139 (§10), G2 status.
- Roadmap: G2 status, plus the deliberate capability boundary line.

## 8. Reference vehicle

None. The tools are coordinator built-ins; the e2e drives them through the
existing mock-LLM `CALL_TOOL:` directive and the real `channel-http` adapter.

## 9. Tests

New fixtures go in the shared places, never copied: `crates/test-support/src/fixtures.rs`
(`grant_role_verb`, `insert_local_user`, `insert_schedule`) and `crates/coordinator/tests/common/mod.rs`
(`test_deps`, `NoopSink`, `due_schedule_fixture`, `insert_user`/`insert_channel`/`grant_role` MOVED from `origination.rs`; `run_cli`, `CliOutput`, `spawn_admin_server*` MOVED from `admin_cli.rs`; `http_login`, `turn_ctx` new) and `e2e/tests/support/mod.rs`; local-user seeding is `fixtures::insert_local_user`.

### 9.1 Unit
- `ScheduleStatus::derive`: table-driven over (cancelled?, failed?) — cancelled
  ∧ failed ⇒ `Cancelled`; failed only ⇒ `Failed`; neither ⇒ `Active`.
- `render_schedule` (model view): cron vs `at` trigger shape; retired one-shot
  ⇒ `next_fire_at: null`; `failed_reason` only when failed; payload and failed
  reason truncation at exactly 500 chars (500 stays, 501 becomes 499 + `…`;
  multi-byte characters are counted as characters).
- `render_list`: 50 entries ⇒ `truncated: false`; 51 fetched ⇒ 50 returned,
  `truncated: true`; 0 ⇒ empty array.
- Tool definitions: exact names, the `{ "type": "object", "properties": {} }`
  list schema, `schedule_id` required on cancel, the update-composition
  sentence present in the cancel description.
- `validation::schedule_page`: defaults 100/0; bounds 1..=500 / ≥ 0.
- CLI: clap parse of `schedule list` flags and `schedule cancel <uuid>`; a
  non-UUID id is rejected client-side.

### 9.2 Integration (real Postgres via `kubeclaw_test_support::fresh_db()`)
Store (`crates/store/tests/schedule.rs`):
- cancel revokes both roles and removes the row from `due_schedules`
  (positive control: before the cancel both roles exist and the schedule is due).
- ownership: another principal / another channel / another conversation ⇒
  `NotFound` and the row is untouched; the owner ⇒ `Cancelled` (**cross-conversation test**).
- unknown id and not-owned id are the same `NotFound` (**indistinguishability**
  at the store level).
- idempotent double cancel: second call `AlreadyCancelled`, `cancelled_at`
  unchanged, roles still absent; a schedule whose roles were re-inserted after
  a cancel loses them again (delete-if-exists).
- an empty-string ownership argument is an equality predicate, not a wildcard.
- `mark_schedule_failed` on a cancelled schedule ⇒ `SkippedCancelled`,
  `failed_reason` stays NULL (**precedence**); on an active schedule ⇒ `Applied`.
- `advance_next_fire_at` on a cancelled schedule ⇒ `SkippedCancelled`,
  `next_fire_at` unchanged (cron and one-shot); a missing id ⇒ `Missing`.
- list: conversation-scoped (a sibling conversation's schedule absent, with
  the own one present as positive control), non-cancelled first then cancelled (newest first within each), limit honoured, 50 newer cancelled + 1 old active ⇒ the active one is listed first and within the cap (positive control: the same rows ordered purely by `created_at DESC` would drop it),
  retired one-shot ⇒ `next_fire_at` `None`, cancelled and failed rows carry
  status and reason.
- admin list: `principal` filter, `include_cancelled`, `limit`/`offset`
  pagination without gaps or duplicates.
- admin cancel: unscoped; `cancelled_by = 'admin:<uuid>'`; unknown ⇒ `NotFound`.
- channel delete guard: an active schedule blocks (409 path), a failed one
  blocks, a cancelled one does not; the cancelled row is still present after
  the channel is deleted and `due_schedules` returns nothing.

Coordinator (`crates/coordinator/tests/schedule_lifecycle.rs`, new):
- **racing fire denied and NOT marked failed**: snapshot the due row, cancel,
  `fire_one(snapshot)` ⇒ `SkippedCancelled`; `failed_reason` NULL; status
  `cancelled`; `authz_audit` has a deny row for `schedule:<id>` and no allow
  row; `last_turn_id` NULL. Positive control: the same sequence without the
  cancel runs (`FireOutcome::Ran`).
- cancel-between-authorize-and-advance backstop: roles left in place but
  `cancelled_at` set directly ⇒ `fire_one` ⇒ `SkippedCancelled`, no turn
  (`last_turn_id` NULL), `next_fire_at` unchanged.
- a cancelled-and-failed row (fire-time deny racing cancel) reads
  `cancelled` in both list views.
- `deny()` on a cancelled schedule writes no scheduler audit row.
- tools: `list_schedules` returns only this conversation's rows (positive
  control: the owner's schedule listed, a sibling conversation's not);
  `cancel_schedule` of an own id ⇒ cancelled result; of a sibling
  conversation's id ⇒ error text `no such schedule in this conversation` and
  that schedule still active (positive control: its owner cancels it);
  unknown vs not-owned error texts byte-identical (**indistinguishability**);
  idempotent second cancel ⇒ `already_cancelled: true`; non-UUID argument ⇒
  argument error; injected `principal`/`conversation_ref` arguments ignored.
- authorization: `visible_tool_list` shows both tools only to a principal
  granted both (user grant ∩ channel ceiling); an unverified channel is
  refused for both tools and shown after `widen_unverified_ceiling` for each
  (positive control); `authorize_tool` (the dispatch-time check) agrees.
- admin routes (`admin_schedules.rs`, new): 401 without a token, 403 with a
  grant other than `admin:schedules` (positive control: 200 with it, and 200
  with the bootstrap admin's `admin:*`); list shape, filters, pagination,
  400s, 404 on unknown principal; DELETE 200/idempotent/404/400; the audit
  `info` line (captured via `common::shared_log_buf`) names the operator and
  the schedule id, and `cancelled_by` is `admin:<operator uuid>`.
- CLI (`admin_cli.rs`): `schedule list` and `schedule cancel` drive the real
  binary against an in-process admin server.

### 9.3 End to end (minikube, existing harness; `e2e/tests/schedule_lifecycle.rs`)
Through the real `channel-http` adapter and the mock LLM's `CALL_TOOL:`
directive, then the real `kubeclaw-admin`:
1. create two schedules via chat (A to cancel, B as the control) firing at the
   same near-future instant; create C in the first conversation;
2. `kubeclaw/list_schedules` reply contains A, B and C ids with status
   `active`;
3. `kubeclaw/cancel_schedule` for A ⇒ reply `cancelled`; DB: `cancelled_at`
   set, no `schedule-invoke-<A>-*` roles;
4. from a **second conversation** `kubeclaw/cancel_schedule` for C ⇒
   `no such schedule in this conversation`; C still `active`;
5. past the fire time: B fired (`last_turn_id` set — the positive control),
   A did not (`last_turn_id` NULL, `failed_reason` NULL, still `cancelled`);
6. `kubeclaw-admin schedule list --include-cancelled --principal <user>` shows
   A `cancelled`, B, C; `schedule cancel <C>` ⇒ `already_cancelled:false`,
   repeat ⇒ `already_cancelled:true`.

### 9.4 Mutation checks (atomic mutate/test/restore; mktemp backup + `cp` restore + `touch`)
1. Drop the ownership predicate from `cancel_owned_schedule`'s SELECT (remove
   `AND principal = $2 AND channel_instance_id = $3 AND conversation_ref = $4`
   and the binds) ⇒ the cross-conversation store test and the tool
   cross-conversation test fail.
2. Drop `AND cancelled_at IS NULL` from `mark_schedule_failed`'s UPDATE ⇒ the
   precedence test and the racing-fire test fail.
3. Skip role revocation (remove the `DELETE FROM role` in `finish_cancel`) ⇒
   the racing-fire test fails (the deny audit row is absent, an allow row
   appears) and the "cancel revokes both roles" test fails.
4. Make the not-found message carry the schedule id (`bail!("{NO_SUCH_SCHEDULE}: {}", id.0)`
   in `cancel_schedule`'s `NotFound` arm), so an unknown id and a not-owned id
   render different texts ⇒ the indistinguishability test fails.
5. Drop `AND cancelled_at IS NULL` from `advance_next_fire_at` (one-shot arm)
   ⇒ the backstop test fails.
6. Drop `AND cancelled_at IS NULL` from `due_schedules` ⇒ the due-exclusion
   test fails.
7. Remove `AND cancelled_at IS NULL` from the channel delete guard ⇒ the
   "cancelled does not block deletion" test fails.
8. Reverse `ScheduleStatus::derive`'s check order ⇒ the precedence unit test
   fails.

## 10. Accepted risks (continue PROJECT-STATE §4 numbering; highest today is 135)

136. **Cancel and create are not atomic (no update).** "Change the schedule" is
     create-then-cancel; a failure between the steps leaves both active, so
     the old one keeps firing until cancelled. Create-first was chosen so a
     failure never loses the user's automation. The cancel tool's description
     tells the model this.
137. **Quota cannot be reclaimed by cancelling.** `ScheduleCreate` is a token
     bucket rate limit, not an active-schedule count; cancel refunds nothing and
     there is no slot to free. A user who creates and cancels in a loop is
     limited by refill, the same as one who only creates.
138. **Cancel leaves an in-flight turn running.** A scheduled turn that has
     started (after `advance_next_fire_at`) completes and delivers; there is no
     turn-cancel mechanism (roadmap G5). Only later occurrences are stopped.
139. **Cancelled rows are retained.** The model list orders non-cancelled
     rows first (newest first) and then cancelled rows, so cancelled rows never
     crowd out live ones; with more than 50 live rows the oldest live rows
     are omitted (`truncated: true`) and the operator uses the admin list
     (full, untruncated, paginated). Cancelled rows of a deleted channel
     instance are orphaned and reappear in the model list (after the live
     ones) if a new instance later reuses the same id and conversation. A
     fire-time deny that races a cancel leaves one `authz_audit` deny row
     written by `authorize()` itself (accurate: the grant was already gone).

## 11. Out of scope

- **Capability-managed schedules (deliberate boundary):** no gateway route,
  token, or tool lets a capability create, list or cancel turn schedules;
  `kubeclaw/*` stays refused at `/mcp`. A capability's own background work
  runs in its own deployment with service-mode gateway access.
- An update/edit tool or route (D4).
- Turn cancellation / steering of an in-flight scheduled turn (G5).
- A `completed` status for retired one-shots, per-user schedule counts or
  caps, schedule retention/garbage collection of cancelled rows.
- Changes to `authorize()`, the unverified-ceiling, quota kinds or the
  workload gateway.

## 12. Plan-time corrections

- **C1 (R2, D8, §4.1, §5.1.1, §9.2): the model list orders non-cancelled
  rows first.** Controller ruling after approval: cancelled rows must never
  crowd live ones out of the 50-row cap. `list_conversation_schedules` uses
  `ORDER BY (s.cancelled_at IS NOT NULL), s.created_at DESC, s.id DESC`; the
  admin list is unchanged (purely newest-first). Supersedes the "newest
  first" wording of D8 and the crowding part of risk 139.
