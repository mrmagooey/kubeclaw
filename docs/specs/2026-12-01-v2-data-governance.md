# v2 data governance: conversation retention, audit export, user self-erasure, post-restore sweep hold

Status: approved r2 (auto-develop; coherent at round 2). Phase 3 scenario 4 ("data governance") of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`). Branch `feat/data-governance`. Builds on `docs/specs/2026-11-29-v2-retention.md`
(cited as "RET"), `docs/specs/2026-10-14-v2-conversation-deletion.md`, `docs/specs/2026-11-26-v2-managed-volumes.md` (V9-V11) and
`docs/specs/2026-11-29-v2-postgres-safety-net.md`.

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the partial and
absent status scenarios". Scenario "Data governance" (`docs/scenario-gaps.md`, partial): retention loop for operational rows,
`DeleteConversation`, operator user erase, Postgres backup and restore. Absent: a retention policy for conversations (risk 33), an audit
export, user self-erasure, and a post-restore sweep hold.

Constraints: no outward-facing action; existing patterns (`erase_by_id`, `acquire_slot`, the retention loop, stream routes, link-code
pending rows); the store crate owns all SQL; content-free rows, logs and metrics; every operator env var, route and CLI path documented
(`docs_derived.rs`, `docs_admin_api.rs`, `docs_env_reference.rs`); YAGNI. The row must become `present`, with its limits stated.

## 2. Scope

Four independent parts in one cycle and one migration (`0094`): (A) conversation retention with a per-conversation hold and a preview,
(B) a streaming audit export, (C) user self-erasure by a channel command, (D) a post-restore hold on the orphan-PVC deletion.

Out: message-level pruning (an always-active conversation is never aged), a legal-hold concept beyond one flag, file storage or a push
target for exports, an HTTP self-service API, a tombstone log of erasures, multi-replica coordination (one replica; risks 111, 169), a
switch to disable the orphan sweep outright (YAGNI), changing the sweep's steps (a)-(c).

## 3. Facts the design rests on (verified in the tree)

- `store::conversation::erase_core` (`crates/store/src/conversation.rs`) runs `erase`, `erase_by_id(pool, id, actor)` and the private
  `enum EraseBy { Channel, Admin(uuid) }`: one transaction under the instance advisory lock, `conversation` row `FOR UPDATE`, one
  `authz_audit` row `conversation:<uuid>` (`principal` NULL for Channel, `via` `channel:<instance>` or `'admin'`). Post-commit work is the
  caller's: `turn::approval_row::announce_erased_approvals`, `turn::warm::delete_pods`, `turn::volume::delete_pvcs`. The caller holds the
  conversation's turn slot (`channel::delete::acquire_slot`, cancel-and-retry; `BUSY_POLL`, `DEFAULT_BUSY_WAIT` 10 s).
- `TurnControl::try_start(key, Admission) -> Option<SlotGuard>` (`turn/control.rs`) never waits, never queues and never cancels; `None` =
  busy (also `Duplicate`, `Shutdown`). `cancel_principal(principal, Canceller)` cancels running and queued turns across keys.
  `Canceller::{Principal, Admin, Channel}` exist.
- `admin::user_routes::erase_user_route` holds the erase flow inline: guards (404, self 409 `cannot_erase_self`, anonymous/non-human 422
  `erase_not_allowed`, dominance 403, disabled 409 `user_not_disabled`), `cancel_principal`, `task::admin_cancel_task` per running task,
  owned conversations via `conversation::owned_conversation_ids` + `conversation_slot` + `acquire_slot` + `erase_by_id`, services via
  `secrets::lifecycle::delete_service`, stray keys via `secret_writer.delete` + `secret_meta::delete_secret_meta`, then
  `principal_erase::erase_principal_rows(pool, user, actor)` (one tx; `erased_at`, `on_principal_erased` enqueued in the lifecycle outbox;
  audit row with `via` hardcoded `'admin'` at `principal_erase.rs`), post-commit announcements and PVC deletes, an audit fallback row when
  the store wrote none. `AdminState` carries `turns`, `jobs: Option<Arc<dyn JobRunner>>`, `secret_writer`, `conversation_busy_wait`,
  `policy`. `TurnDeps` has `pool`, `turn_control`, `jobs` but neither `secret_writer` nor a busy wait.
- `channel/inbound_prep.rs::prepare` parses commands before the model: LINK code and YES (`identity_link::shape_matches`,
  `is_affirmation`, pending row via `link_code::pending_requester`, TTL `CONSENT_WINDOW_SECS` 120) only when `verified.weak`; `/secret`
  (`secrets::chat::parse_secret_command`), `/approve` and `/deny` on every scheme. Admit variants are handled in `channel/mod.rs`
  (sequenced, `record_seen` first, `respond(... Reply::Ack | Reply::Error)`). `device::conversation_is_direct`, `Verified.weak`,
  `Verified.weak_sender` (set only when a weak scheme resolved a linked, non-flagged identity). The channel service receives the secret
  writer through `with_secret_chat` (`server/serve.rs`).
- Retention: `retention.rs` (`CLASSES`, `run_pass_until`, `spawn`, hourly, first pass after 5 min, `DELETED` counter by class,
  `RetentionSettings::from_config`); `config.rs::parse_retention_days(var, raw, default, min, max)`. `retention::spawn` is called from
  `server/db.rs::open_database`, before any `TurnDeps` exists.
- Audit: `authz_audit(id BIGSERIAL, principal UUID NULL (no FK), resource, verb, verdict, reason, turn_id, via, rationale, agent_run_id,
  created_at)`; indexes `(principal, created_at)` and `(resource, id)`; none on `created_at` alone. `GET /admin/audit/authz` (grant
  `admin:audit`, newest first, `since`, pages of at most 500) builds its SQL in `store::audit::build_list_authz_audit`. Stream routes
  (`admin::stream_routes`, `activity_api::ActivityStreams::with_caps`, `StreamPermit`) are merged outside the request timeout.
- Sweep: `task/volume_sweep.rs::sweep_once` step (d) lists PVCs (`jobs.volumes()` -> `ManagedPvc {name, volume_id, created, owned,
  deleting}`) BEFORE reading `store::volume::all_ids` and `class_claims`, then deletes candidates older than `ORPHAN_AGE` (10 min).
  `ManagedPvc` carries neither size nor class. `JobRunner::volume_available()` gates every Kubernetes step.
- `restore.sh` drops and recreates schema `public` and loads the dump in one transaction fed to `psql`; `postgres_backup_test.sh` (job
  `backup-scripts`, Docker) compares restored schema and data with a fresh database loaded from the same dump.
- The e2e cluster already runs managed volumes (`KUBECLAW_VOLUMES=true` in `e2e/manifests/kustomization.yaml`; `e2e/tests/managed_volumes.rs`
  creates real PVCs) and the device vehicle (`e2e/tests/support/device.rs`: `adapter_attested`, linked ACI identities, `say`).
- Highest migration `0093`; highest accepted risk 420 (next 421); risk 33 is open ("message storage grows without bound").

## 4. Decision table (effective set)

"Log" is the id in the approved decision log; r2 rows replace r1 rows of the same number.

| # | Log | Decision |
|---|---|---|
| D1 | G1 | All four parts, independent, one cycle, one migration. |
| **A. Conversation retention** | | |
| D2 | G2' | Unit = whole idle conversations, through the existing erase (audited, complete). Risk 33 is reworded and stays open: an always-active conversation is never aged; an idle shared or group conversation is deleted for every member (retention ignores ownership). |
| D3 | G3, G19 | Idle = last `message.created_at` (else `conversation.created_at`); no new column. A schedule that fires into a conversation creates messages, so it is not idle. A conversation with a running or queued turn, an open approval, a running task or a non-terminal agent run is skipped for the pass. |
| D4 | G4' | `KUBECLAW_RETENTION_CONVERSATION_DAYS` (default 0 = keep) plus `channel_instance.conversation_retention_days` (NULL = deployment default, 0 = keep, `1..=3650`). |
| D5 | G5' | `conversation.retention_hold`, set by `PUT /admin/conversations/:id/hold`; audited; shown in the conversation list and item; skipped by retention; counted by the preview. Manual erase, `DeleteConversation` and user erase ignore it. |
| D6 | G6' | Coordinator-side step after the store classes in the same hourly loop: candidates oldest first (batch 50, at most 10 batches per pass), a non-cancelling `try_start`, the skip rules of D3, `erase_by_id`-equivalent with `EraseBy::Retention` (principal NULL, `via` `'retention'`), the post-commit steps of the admin route, shutdown-aware, per-pass INFO summary. |
| D7 | G17 | `GET /admin/retention/conversations/preview`; `would_delete` is an upper bound (the run skips busy conversations, open approvals and running tasks); skipped conversations are logged per pass. |
| **B. Audit export** | | |
| D8 | G7' | `GET /admin/audit/authz/export`: NDJSON, ascending id, keyset batches of 1000, own stream caps, a prefix cutoff (D9), one audit row at start; `until` added to the list route; CLI `audit export`. |
| D9 | G7' (minor 1) | The export serves only ids below the smallest id created within the last 5 s (section 7.2). A transaction that commits an older id later than the export passed it can still be missed (documented). |
| **C. Self-erasure** | | |
| D10 | G8', G11' | `/forget-me` in a direct conversation, parsed in `inbound_prep` on every scheme before the model; the confirmation `ERASE ME` is parsed only while an unexpired `self_erase_request` row exists for (principal, instance, conversation_ref); both consumed, never stored, never logged. |
| D11 | G9' | Available only with `KUBECLAW_SELF_ERASE=true` AND a direct conversation AND (scheme not weak OR `weak_sender` is Some) AND a human, non-anonymous principal AND no effective grant on an `admin:` resource. Fixed refusal texts. `adapter_attested` identity is adapter-asserted (documented caveat, opt-in only). |
| D12 | G10' (minor 2-4) | One shared coordinator function `principal_erase::erase_principal(deps, target, actor)` used by the admin route and by self-erasure. The self flow is: eligibility, consume the pending row, send the reply (route captured first), audit, DISABLE, then `erase_principal` (cancel turns and tasks, erase, post-commit). The admin route's disabled-first 409 stays in the route only. Its own `EraseDeps` struct; `erase_principal_rows` and the audit fallback take the actor's `via` (`'admin'` or `'self'`). |
| D13 | G10', minor 2 | After the confirmation the reply "Your account is being erased. Messages you send from now on are refused." is sent BEFORE the erase; slots are taken with `acquire_slot` as the admin path does; on failure: ERROR log, `kubeclaw_self_erase_total{outcome="failed"}`, and the operator re-runs the admin erase (idempotent). |
| **D. Post-restore sweep hold** | | |
| D14 | G12' | Marker table `kubeclaw_restore`, identical `CREATE TABLE IF NOT EXISTS` in migration `0094` and in `restore.sh` (parity test). The hold is ON while the row with the greatest id has `released_at` NULL. Never auto-released. |
| D15 | G12', G13 | Sweep step (d) does not run while held; steps (a)-(c) run. A hold-read error fails closed (held). |
| D16 | G12', minor 6-7 | `GET /admin/volumes/orphans` and `POST /admin/volumes/orphans/release {expected_orphans}` (grant `admin:volumes`; read, admin). The list, the release guard and sweep step (d) call ONE extracted orphan predicate that lists PVCs BEFORE reading rows. A Kubernetes listing failure never releases the hold. Gauge `kubeclaw_volume_orphan_sweep_held`. No env switch. |
| D17 | G18 | Docs: restoring an older dump resurrects erased users, deleted conversations and retention-removed data; the operator re-runs erasures (the audit export lists them). No tombstone log. |
| **Cross-cutting** | | |
| D18 | G14 | Metrics (section 11). `kubeclaw_audit_export_rows_total` is dropped (G7'). |
| D19 | G15 | Docs list (section 13). |
| D20 | G16, G20 | Tests at three levels (section 14). |

## 5. Data model (migration `0094_data_governance.sql`)

```sql
ALTER TABLE channel_instance
  ADD COLUMN conversation_retention_days INT NULL
  CHECK (conversation_retention_days IS NULL OR conversation_retention_days BETWEEN 0 AND 3650);

ALTER TABLE conversation ADD COLUMN retention_hold BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE self_erase_request (
  principal           UUID NOT NULL REFERENCES "user"(id) ON DELETE CASCADE,
  channel_instance_id TEXT NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
  conversation_ref    TEXT NOT NULL,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  expires_at          TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (principal, channel_instance_id, conversation_ref)
);
CREATE INDEX self_erase_request_expires_idx ON self_erase_request (expires_at);

-- BEGIN kubeclaw_restore
CREATE TABLE IF NOT EXISTS kubeclaw_restore (
  id          BIGSERIAL PRIMARY KEY,
  restored_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
  dump        TEXT,
  released_at TIMESTAMPTZ,
  released_by UUID
);
-- END kubeclaw_restore
```

`restore.sh` carries the statement between the same two marker comments (qualified `public.kubeclaw_restore` is NOT used: the DDL text is
byte-identical after whitespace normalisation, and `public` is the only schema). `released_by` has no foreign key (a restore replaces the
user table). The pending row is deleted by `erase_principal_rows` (no count) and by a fixed hourly pruner of expired rows (the
`link_code::prune` shape in `channel/mod.rs`); a used row is deleted at use.

## 6. Part A: conversation retention

### 6.1 Policy resolution

Effective days of a conversation = `channel_instance.conversation_retention_days` if not NULL, else `KUBECLAW_RETENTION_CONVERSATION_DAYS`;
0 = keep. `PUT /admin/channel-instances/:id` takes `conversation_retention_days` (integer `0..=3650`, absent = NULL; the PUT replaces the
whole instance as for every other field); manifest schema `manifest-channel-instance.schema.json` gains the property. A change writes one
audit row `channel_instance:<id>:conversation_retention` (`old -> new`, as `audit_group_policy`).

### 6.2 Candidate selection (store)

`conversation::idle_candidates(pool, default_days, scope: Scope, after: Option<(ts, uuid)>, limit) -> Vec<Idle {id, instance, conversation_ref,
last_activity}>`: join `conversation` to `channel_instance`; last activity = `COALESCE((SELECT max(created_at) FROM message WHERE conversation_id =
c.id), c.created_at)` (served by `message_conversation_idx`); `NOT retention_hold`; effective days > 0; `last_activity < now() - effective days`;
`ORDER BY last_activity, id`, keyset on `(last_activity, id)` so a skipped conversation is not selected again in the same pass. The scan is
O(conversations) per pass (documented). `Scope::Policy` (preview and pass), `Scope::Days(n, instance?)` (preview with `days`).
`conversation::idle_counts(...)` returns `total`, `held`, oldest and newest last activity for the preview with the same predicate.

### 6.3 The pass (`crates/coordinator/src/retention.rs`, new `conversation` step)

`run_conversation_pass(deps: &Arc<TurnDeps>, default_days, opts, stop)` runs after `run_pass_until`'s store classes in the same loop
iteration, in its own error scope and under the same `AssertUnwindSafe` guard. `CLASSES` gains `conversation` (last) for the metric
series only; the store classes keep their order. The `spawn` call moves from `server/db.rs` to `server/loops.rs::spawn_background_loops`
(where `TurnDeps` exist; the first pass is 5 minutes after start, so nothing observable changes). Per candidate, in order:

1. `stop()` true: end the pass (the step is shutdown-aware between conversations).
2. `turn_control.try_start(SlotKey::new(instance, ref), Admission{turn_id: "retention-<uuid>", owner: anonymous})`: `None` -> skip `busy`.
3. With the slot held, `conversation::has_open_work(pool, id)` (an `approval_request` row `state = 'pending'` for the instance and ref; a
   `task` `status = 'running'` of the conversation; an `agent_run` of the conversation in a non-terminal status, T2 verifies the status set
   against the CHECK constraint) -> skip `open_work`. A read error -> skip `error`, logged.
4. `conversation::erase_by_id_as(pool, id, EraseBy::Retention { days })`. Inside its transaction the `FOR UPDATE` lookup adds `NOT
   retention_hold` and the idle predicate again; no row -> `Ok(None)` -> skip `changed` (a hold set or a message arrived since selection wins).
5. Post-commit, exactly as the admin route: `announce_erased_approvals`, `warm::delete_pods`, `volume::delete_pvcs`,
   `activity().notify_roster_changed`. Metric `kubeclaw_retention_deleted_total{class="conversation"}` += 1.
6. The `SlotGuard` drops; a message that queued meanwhile creates a fresh conversation, as after any erase.

Audit row (written by `erase_core`): `principal` NULL, `verb` `admin`, resource `conversation:<uuid>`, `via` `'retention'`, reason
`conversation erased by retention policy (idle > <days> days): messages=.. attachments=.. blobs=.. tasks_scrubbed=.. schedules_cancelled=..`.
Retention never cancels a running turn. Per pass INFO: `conversation retention: examined=N erased=E held_skipped=0 busy=B open_work=W changed=C
failed=F` and, when B+W+C+F > 0, a second INFO line listing up to 20 skipped conversation ids with their reason. A failed erase stops
nothing: it is logged at WARN, counted `failed`, and the next candidate runs. Caps: batch 50, at most 10 batches (500 conversations) per pass.

### 6.4 Hold

`PUT /admin/conversations/:id/hold`, grant `admin:conversations` Admin, body `{"hold": true|false}` (`AdminJson`, unknown fields refused).
`200` `{"id","retention_hold"}`; `404 not_found` unknown id; `400` invalid id or body. Idempotent. One `authz_audit` row per CHANGE
(`conversation:<uuid>`, verb `admin`, `via` `'admin'`, reason `retention_hold false -> true`); a no-op writes none. `GET /admin/conversations`
and `/:id` gain `"retention_hold": bool`. CLI: `kubeclaw-admin conversation hold <id>` and `kubeclaw-admin conversation unhold <id>`.

### 6.5 Preview

`GET /admin/retention/conversations/preview[?days=N&channel_instance=ID]`, grant `admin:conversations` Read. `days` (`1..=3650`): a
hypothetical uniform policy for every conversation in scope, per-instance overrides ignored; absent: the effective policy per instance.
`channel_instance` narrows the scope (`404` unknown). `200`:
`{"days": N|null, "channel_instance": ID|null, "total": n, "held": h, "would_delete": n-h, "oldest_last_activity": ts|null,
"newest_last_activity": ts|null, "upper_bound": true}` where `total` counts idle conversations past the cutoff including held ones and the
two timestamps range over `would_delete` candidates. `400 invalid_query` for a bad `days`. No audit row (read). CLI:
`kubeclaw-admin retention conversations [--days N] [--channel-instance ID]` prints the JSON.

## 7. Part B: audit export

### 7.1 Route

`GET /admin/audit/authz/export?since=&until=&after_id=&user=&verdict=&resource=`, in `admin::stream_routes()` (outside the request
timeout), `Access::read("admin:audit")`. `since` (>=) and `until` (<) are RFC3339 on `created_at`; `after_id` a positive integer; `user`,
`verdict` (`allow|deny`), `resource` as the list route. `until` is also added to `GET /admin/audit/authz` (same semantics). Errors before
the body starts: `400` (invalid `since`, `until`, `after_id` or `verdict`), `404` unknown `user`, `429 export_limit` when a cap is reached
(`AuditExportStreams`, its own struct on `AdminState`: 8 in total, 2 per principal; `with_audit_export_caps` for tests, like
`with_activity_stream_caps`). `200 application/x-ndjson`: one line per row, ascending `id`, each line the JSON of the list route's item
(`id`, `user_id`, `username`, `resource`, `verb`, `verdict`, `reason`, `turn_id`, `via`, `rationale`, `agent_run_id`, `created_at`). An
empty result is an empty body. The stream permit is held for the stream's life.

### 7.2 Batches and the cutoff

Each batch is its own pool query (no connection is held across batches, so a slow client costs no connection):
`... WHERE a.id > $cursor AND a.id < $cutoff [filters] ORDER BY a.id ASC LIMIT 1000`, the cursor starting at `after_id` (default 0) and
moving to the last id sent; the stream ends at the first empty batch. The cutoff is a prefix cutoff computed per batch:

```sql
SELECT COALESCE(
  (SELECT min(id) FROM (SELECT id, created_at FROM authz_audit ORDER BY id DESC LIMIT 10000) w
    WHERE created_at > now() - interval '5 seconds'),
  (SELECT COALESCE(max(id), 0) + 1 FROM authz_audit))
```

Every id below the cutoff is older than its 5 s neighbours, so a puller that resumes with `after_id = last id received` skips nothing
that committed within the margin. The window of 10 000 newest ids is a deliberate bound: `authz_audit` has no index on `created_at`
alone, so an unbounded `min(id) WHERE created_at > ...` would scan the table (if more than 10 000 rows are younger than 5 s the cutoff
is the oldest id of the window, which only makes it more conservative). Residual: `created_at` is the transaction's `now()`, so a
transaction that committed an OLDER id after the export had passed it (a transaction open longer than the 5 s margin) can still be missed;
documented, risk 423. The grant `admin:audit` is re-checked before each batch (`policy.effective_grants(principal).allows(Read,
"admin:audit")`); a revoked grant ends the body with an error. A database error mid-stream aborts the body (the client sees a broken
chunked response, never a silently short success) and is logged at ERROR.

### 7.3 Audit row and CLI

One row at the start, before the first batch: principal = the caller, verb `read`, resource `audit:export`, `via` `'admin'`, reason
`audit export started: since=.. until=.. after_id=.. user=.. verdict=.. resource=..` (absent filters as `-`; the row count is not
recorded: it is unknown at the start). `kubeclaw-admin audit export [--user U] [--verdict V] [--resource R] [--since T] [--until T]
[--after-id N] [--token ..]` writes the NDJSON to stdout as it arrives and prints `exported <n> rows, last id <id>` to stderr on success;
a broken stream exits non-zero without that line.

## 8. Part C: user self-erasure

### 8.1 Parsing (`channel/inbound_prep.rs`)

New module `crates/coordinator/src/self_erase.rs` (parser, texts, handler). After the `/secret` interception and before `/approve`, on
EVERY scheme, with `control == None`, on the effective text (the verified body text for `signed_webhook`):

- `/forget-me` (direct conversations only, errata E2): the whole trimmed message equals `/forget-me` or `/forget-me@<botname>` (ASCII case-insensitive; the bot-name rule of
  `parse_secret_command`). Anything else (extra words) is ordinary text, and so is `/forget-me` in a group conversation. -> `Admit::SelfEraseRequest(SelfEraseAttempt)`.
- `ERASE ME`: the trimmed message equals `erase me` (ASCII case-insensitive), the conversation is direct, and
  `self_erase::pending(pool, principal, instance, conversation_ref)` finds an unexpired row. -> `Admit::SelfEraseConfirm(SelfEraseAttempt)`.
  Without a pending row it is ordinary text.

`SelfEraseAttempt` carries the verified principal, `weak_sender`, `weak`, `direct`, `idem`, never the text. `scrub_if_secret` is not
involved (nothing secret); the Admit is consumed like `LinkCode`: sequenced after `record_seen` on the message's own key (a duplicate
delivery gets Start + End `duplicate_delivery`), never a turn, never in history, never logged beyond the outcome counter.

### 8.2 Eligibility (`self_erase::eligibility`, first failing check decides)

| # | Check | Refusal text (verbatim) |
|---|---|---|
| 1 | not a direct conversation (defensive since errata E2: a group `/forget-me` is not intercepted, so this row is not reached from a channel) | `Send /forget-me in a direct conversation with me.` |
| 2 | `KUBECLAW_SELF_ERASE` false | `Self-erasure is not enabled on this deployment. Ask an operator to erase your account.` |
| 3 | principal anonymous, not `kind = 'human'`, or (scheme weak and `weak_sender` None) | `Your identity on this channel is not verified well enough to erase your account here. Ask an operator.` |
| 4 | the principal's effective grants (`policy.effective_grants`) include any grant whose resource starts with `admin:` (`admin:*` included; T3 adds a `PermissionSet` helper if the field is private) | `Accounts with administrator access cannot be erased this way. Ask another operator.` |

A refusal is a `Reply::Error` with code `self_erase_refused` (new constant beside `SECRET_REFUSED_CODE`), one deny audit row (principal,
verb `admin`, resource `user:<uuid>`, reason `self-erase refused: <check>`, `via` `'self'`; the anonymous principal is not audited) and
`kubeclaw_self_erase_total{outcome="refused"}`. The same checks run again at confirmation.

### 8.3 Request

Eligible: upsert `self_erase_request(principal, instance, ref, expires_at = now() + 120 s)` (a second request refreshes it), one allow audit
row `self-erase requested` (`via` `'self'`), outcome `requested`, and the reply (`Reply::Ack`, verbatim):

> Erase your account data? This permanently erases: your direct conversations (every message in them), your linked services and
> secrets, your schedules and tasks, your usage records, and your account's email and password. This keeps: messages you sent in group
> or shared conversations, audit records, and your username as a disabled account. Reply ERASE ME within 2 minutes to confirm.

### 8.4 Confirmation

1. `self_erase::consume(pool, principal, instance, ref)`: `DELETE ... WHERE expires_at > now() RETURNING` (single use); no row (the
   2 minutes ran out between interception and use) -> `Reply::Ack`: `That confirmation expired. Send /forget-me again to start over.`
   and nothing else happens.
2. Re-run the eligibility checks; a failure replies with its refusal.
3. Capture the route (instance, conversation_ref, turn id, sink) and send, as `Reply::Ack`, BEFORE touching any data (native identity is
   scrubbed by the erase, so the route cannot be resolved afterwards):
   `Your account is being erased. Messages you send from now on are refused.`
4. One allow audit row `self-erase confirmed` (`via` `'self'`), then DISABLE with the store call the admin disable route uses
   (`rbac::set_user_status_as(username, false, Some(user))`; the username is read by id, T3 adds the read if absent).
5. Spawn the erase (`tokio::spawn`, panic-caught, so the session's ordering slot is not held for the duration):
   `erase_principal(&EraseDeps{..}, user, EraseActor::SelfErase(user))`. Success: INFO (counts only) and outcome `erased`. Failure or a
   panic: ERROR log, `kubeclaw_self_erase_total{outcome="failed"}`; the account stays disabled and part-erased until the operator runs
   `kubeclaw-admin user erase <username>` (idempotent). A restart between the reply and the erase has the same remedy (risk 425).
6. Later messages from the identity are refused (errata E14: the identity rows are deleted, so the sender is anonymous and gets `turn_error` "not permitted: this identity has no access on this channel", not `identity_invalid`). (corrected by E17)

### 8.5 The shared erase function (`crates/coordinator/src/principal_erase.rs`)

```rust
pub struct EraseDeps { pub pool: PgPool, pub turns: Arc<TurnControl>, pub jobs: Option<Arc<dyn JobRunner>>,
                       pub secret_writer: Arc<dyn SecretWriter>, pub busy_wait: Duration }
pub enum EraseActor { Admin(PrincipalId), SelfErase(PrincipalId) }   // via() -> "admin" | "self"
pub async fn erase_principal(deps: &EraseDeps, target: PrincipalId, actor: EraseActor) -> Result<EraseReport, EraseError>
```

`EraseDeps` is built from `AdminState` by the admin route and from `TurnDeps` plus the secret writer and `DEFAULT_BUSY_WAIT` by the
channel service (`ChannelServiceImpl::with_self_erase(SelfErase { writer, enabled })`, wired in `server/serve.rs` beside
`with_secret_chat`; `enabled` = `KUBECLAW_SELF_ERASE`). Body, moved verbatim from `erase_user_route`: `cancel_principal(target,
Canceller::Admin(a) | Principal(u))`, running tasks via `task::admin_cancel_task` generalised to the actor (store `cancel_task_as`;
`admin_cancel_task` stays a wrapper; the task audit text names the actor), owned conversations (`acquire_slot` + `erase_by_id_as(..,
EraseBy::Admin(a) | SelfErase(u))`), services and stray keys, `erase_principal_rows(pool, user, actor_id, via)`, post-commit announcements and
PVC deletes, the audit fallback row with the actor's `via`. `EraseError`: `ConversationBusy`, `NotDisabled`, `NotFound`, `Protected`,
`Internal`. The function does NOT disable and does NOT check guards: `erase_user_route` keeps 404, self, anonymous/non-human, dominance and
the disabled-first 409 and maps `EraseError` to the codes it returns today (`409 conversation_busy`, `409 user_not_disabled`, ...); its
JSON response is unchanged. `EraseBy` becomes `pub` with `Channel`, `Admin(uuid)`, `SelfErase(uuid)` (audit principal the user, `via`
`'self'`) and `Retention { days }`; `erase_by_id` stays as the Admin wrapper.

## 9. Part D: post-restore sweep hold

### 9.1 Marker

`restore.sh`, inside the transaction, after `pg_restore` succeeded and before the migrations check, additionally feeds: the
`CREATE TABLE IF NOT EXISTS` statement between the two marker comments (the dump of a coordinator older than `0094` has no such table) and
`INSERT INTO kubeclaw_restore (restored_at, dump) VALUES (clock_timestamp(), :'dump')`, with `psql -v dump="$file"` (psql quotes the
value; no shell interpolation into SQL). A restore of a dump that already holds marker rows keeps them; the new row has the greatest id
(the sequence is part of the dump), so the hold is ON. Old `released_at` values and dump timestamps are never trusted. Repeated restores
add rows; one release covers the newest. The restore role already drops and recreates `public`, so it can create and insert (the bundled
Postgres's role is a superuser; a non-superuser target role is untested, as for the rest of the script). A restore by any other means
(manual `pg_restore`, provider point-in-time recovery) writes no marker and holds nothing; INSTALL gives the one-line manual insert.

### 9.2 The orphan predicate (`task/volume_sweep.rs`)

`pub(crate) async fn orphans(pool, jobs) -> anyhow::Result<Vec<ManagedPvc>>`: list PVCs (`K8S_CALL` timeout), THEN read `all_ids` and
`class_claims`, then filter: has a volume id, not deleting, not owned, id not in `ids`, name not in `claims`, name ==
`volume_pvc_name(id)`, `created` at least `ORPHAN_AGE` old. Sweep step (d), the list route and the release guard all call it. `ManagedPvc`
gains `class: Option<String>` (label `kubeclaw.io/volume-class`) and `size: Option<String>` (the request); `managed_pvc_of`, the fake runner
and their tests follow.

### 9.3 Hold read and sweep

`store::volume::restore_hold(pool) -> Result<Option<RestoreHold {id, restored_at, dump}>>`: the newest row by id with `released_at IS NULL`
(none = not held). Sweep step (d), before listing: a read error -> held (fail closed, WARN); held -> skip the step, set the gauge to 1, and
log WARN at most every 10 minutes (`orphan PVC deletion is held after a restore; list candidates with 'kubeclaw-admin volume orphans list'`);
not held -> gauge 0, step runs as today. The gauge is set only when this process may touch PVCs (`volume_available()`), else 0.

### 9.4 Routes

`GET /admin/volumes/orphans`, `Access::read("admin:volumes")`: `200 {"held": bool, "restored_at": ts|null, "dump": str|null, "orphans":
[{"name","volume_id","class","size","created_at","age_seconds"}]}` (oldest first, not paginated). `409 volumes_unavailable` when the runner
cannot touch PVCs (RBAC component missing, no runner), `503 kubernetes_unavailable` on a listing error or timeout.
`POST /admin/volumes/orphans/release`, `Access::admin("admin:volumes")`, body `{"expected_orphans": N}` (non-negative integer; `AdminJson`).
Order: auth and grant, body, `409 no_hold` (nothing is held), `409 volumes_unavailable`, the orphan listing (`503 kubernetes_unavailable`
on error: the hold is NOT released), `409 orphans_changed` (`{"current": n}`) when the count differs, then
`volume::release_restore_hold(pool, actor)` (`UPDATE ... WHERE id = (SELECT max(id)) AND released_at IS NULL`, sets `released_at` and
`released_by`; zero rows -> `409 no_hold`), one audit row (principal = caller, verb `admin`, resource `volume-orphans:release`, `via` `'admin'`,
reason `restore hold released: expected_orphans=N`), gauge 0. `200 {"released": true, "orphans": N}`. The count guard compares the number,
not the set: a different set of the same size passes, and an orphan that ages past the grace after release is deleted by the next sweep
(risk 427). The class name `orphans` is reserved (`PUT /admin/volumes/orphans` -> `400 invalid_volume`; the static route wins over
`/admin/volumes/:name`). CLI: `kubeclaw-admin volume orphans list` and `kubeclaw-admin volume orphans release --expected-orphans N`.

## 10. Configuration

| Variable | Default | Range | Meaning |
|---|---|---|---|
| `KUBECLAW_RETENTION_CONVERSATION_DAYS` | `0` (keep) | `0` or `1..=3650` (`parse_retention_days`, like the other `KUBECLAW_RETENTION_*_DAYS`) | Deployment default idle age after which conversations are erased; overridden per channel instance |
| `KUBECLAW_SELF_ERASE` | `false` | `true`/`false` (`parse_true_false`) | Enables `/forget-me` |

Both are fields of `CoordinatorConfig` (known-variable list, `Debug`, test fixture), documented in the INSTALL env reference.
`RetentionSettings` gains `conversation_days`; `AdminState` gains the same value for the preview (`with_conversation_retention_days`).

## 11. Metrics

| Metric | Labels | Meaning |
|---|---|---|
| `kubeclaw_retention_deleted_total` | `class="conversation"` (new value; series at 0 from start) | conversations erased by retention |
| `kubeclaw_self_erase_total` | `outcome` = `requested`, `refused`, `erased`, `failed` | self-erasure flow (series at 0 from start) |
| `kubeclaw_volume_orphan_sweep_held` | none (gauge) | 1 while sweep step (d) is held after a restore; alert when 1 for long |

Content-free: no user, conversation or text labels.

## 12. Audit rows written

All rows are `authz_audit`; `user:<uuid>` carries the UUID only, never the username.

| Event | principal | verb | resource | via |
|---|---|---|---|---|
| retention erases a conversation | NULL | admin | `conversation:<uuid>` | `retention` |
| hold changes | admin | admin | `conversation:<uuid>` | `admin` |
| instance retention days change | admin | admin | `channel_instance:<id>:conversation_retention` | `admin` |
| audit export starts | caller | read | `audit:export` | `admin` |
| self-erase requested, confirmed, refused | the user | admin | `user:<uuid>` | `self` |
| self-erase erases (principal rows, owned conversations, fallback) | the user | admin | `user:<uuid>`, `conversation:<uuid>` | `self` |
| restore hold released | caller | admin | `volume-orphans:release` | `admin` |

The admin erase keeps `via` `'admin'`; its rows are unchanged.

## 13. Docs to update (T5)

- `docs/INSTALL.md`: "Retention" (intro paragraph, the table row for conversations, "What is never pruned", "How the retention loop works":
  the conversation step, caps, hold, preview and per-instance override, the always-active limit and the shared-conversation consequence);
  "Erasing a person" (self-erasure: enabling, the command, texts, eligibility, the adapter_attested caveat, failure and the operator
  re-run); a new "Audit export" subsection (route, cutoff, `after_id` incremental pulls, caveat) near "Reading the exchange audit"; "Backup
  and restore": the warning and step 4 rewritten around the hold (marker, `volume orphans list|release`, alert on the gauge, other restore
  methods insert the marker by hand), "After a restore: other state" (resurrected erasures: re-run them, the export lists the erase
  events); env reference rows, Metrics rows, an Upgrading note for `0094`. Every new `kubeclaw-admin` path and flag literally.
- `docs/ADMIN-API.md`: the five routes, `until`, `retention_hold`, `conversation_retention_days`, the error codes (`export_limit`,
  `no_hold`, `orphans_changed`, `volumes_unavailable`, `kubernetes_unavailable`), the new audit `via` values.
- `docs/channel-adapter-guide.md`: manifest field row `conversation_retention_days`; section 14 gains a paragraph: the coordinator also
  consumes `/forget-me` and the confirmation `ERASE ME` before the model (DIRECT only, same stripping rules, nothing to redact).
- `docs/scenario-gaps.md` (row -> `present`, limits), `docs/PROJECT-STATE.md` (entry; risk 33 reworded; risks 421-428), `CHANGELOG.md`
  (prominent: migration, two variables, behaviour of the restore hold), `docs/DOC-TESTS.md` (the new pin file), `restore.sh` header comment.
- Risk 33 rewording: "Partially mitigated: conversations idle longer than the policy (`KUBECLAW_RETENTION_CONVERSATION_DAYS`, per-instance
  override) are erased with the whole conversation; an always-active conversation is never aged (no message-level pruning; an operator can
  delete it); open, held and busy conversations are skipped. Stays open."

## 14. Tests

**Store** (`crates/store/tests`, DB): idle selection (message vs `created_at` fallback, override beats default, 0 = keep, NULL = default,
hold skipped, keyset order, a recent message keeps it); `erase_by_id_as` with Retention (audit row fields; `Ok(None)` when held or
active since selection), SelfErase (audit principal and `via` `'self'`); `has_open_work` for each cause; `idle_counts`; the pending table
(upsert refresh, single-use consume, expiry, prune, erased with the principal, cascade); audit export batch SQL (ascending, filters,
`after_id`, `until`, cutoff excludes rows younger than 5 s and keeps the prefix property; plan test that the batch uses the primary key);
`restore_hold` and `release_restore_hold` (newest-id rule, old released rows, repeated restores, none = not held); `erase_principal_rows`
with `via` `'self'`; the DDL parity test (`kubeclaw_restore` statement text of `restore.sh` equals the migration's after whitespace
normalisation); migration test (columns, defaults, constraint).

**Coordinator integration** (`crates/coordinator/tests`, DB, fake runner): retention erases an idle conversation with the full erase
semantics (tasks scrubbed, schedules cancelled, blobs, warm pod and PVC deletes, roster notify) and the metric; skips busy (a running
turn is NOT cancelled), held, open-approval, running-task conversations; shutdown stops the pass; batch and cap; preview counts equal the
pass for the same state, with `days`, with `channel_instance`, auth and 400/404; hold route (audit row on change only, list and item
fields, 404); export streams all rows ascending, filters, `after_id`, `until`, caps (429 per principal and total), auth, one audit row,
cutoff, grant revoked mid-stream, no connection held between batches (pool of 1); `/forget-me` flow: every refusal row of 8.2 (flag off,
group, anonymous, service, weak without sender, admin grant), request text verbatim, confirmation consumed, expiry (text then goes to
the model), duplicate delivery, `ERASE ME` without a pending row is ordinary text, reply sent before the erase (route captured), the user
disabled, owned conversations, services and secrets erased, `on_principal_erased` enqueued, audit rows with `via` `'self'`, a second
`/forget-me` after the erase is refused as disabled, failure injection -> `failed` metric and the admin erase finishes it; the admin
erase route unchanged (existing `admin_user_erase.rs` green) and sharing `erase_principal`; sweep hold: orphan kept while held, deleted
after release, steps (a)-(c) still run while held, a hold-read error holds, a Kubernetes listing failure does not release the hold (503,
hold still on), `orphans_changed` 409, `no_hold` 409, list equals what the sweep deletes (same predicate, same grace), gauge; channel
instance PUT with `conversation_retention_days`; env parsing and docs pins (`docs_admin_api`, `docs_derived`, `docs_env_reference`).

**Script** (`scripts/tests/postgres_backup_test.sh`, job `backup-scripts`): a restore writes one marker row (`released_at` NULL, `dump` =
the file name); a dump older than `0094` (the migration-85 dump) gets the table created by `restore.sh`; a dump holding marker rows
(one released) keeps them and the hold is on (greatest id unreleased); the existing exactness comparisons exclude `kubeclaw_restore`.

**e2e** (cluster): self-erase through the device vehicle (`adapter_attested`, a fresh user with a linked ACI, `KUBECLAW_SELF_ERASE=true`
added to the e2e overlay): `/forget-me`, the request text, `ERASE ME`, the final reply, later messages refused, the user's owned
conversation gone, the admin CLI shows the tombstone; audit export through `kubeclaw-admin audit export` (a known row appears, ascending,
`--after-id` resumes, the export's own audit row exists); sweep hold on the real managed-volumes cluster: the test inserts a marker row
through `kubectl exec ... psql` (as `postgres_backup.rs` does), asserts `volume orphans list` shows `held: true`, release with a wrong
`--expected-orphans` -> 409, with the right one -> released. The 10-minute orphan grace cannot be shortened on a real cluster (and a
test-only knob is not added), so deletion-while-held and deletion-after-release are covered by the integration tests with the fake
runner; the e2e covers the control plane and the marker against the real database. Retention on the cluster is optional (integration
covers it). Full e2e tier at the end (a migration changed).

## 15. Residual risks (PROJECT-STATE 421-428; risk 33 reworded, open)

421. Conversation retention never ages an always-active conversation (no message-level pruning); an idle shared or group conversation is
deleted for every member; retention ignores ownership.
422. The hold is a manual per-conversation flag: no automatic hold, no hold for user erase, `DeleteConversation` or manual erase.
423. Audit export: a transaction that commits an older id later than the export passed it (longer than the 5 s margin) can be missed;
`created_at` is the transaction start; ids removed by audit retention between pulls are gone.
424. Self-erasure on `none` and `adapter_attested` channels trusts the adapter-asserted identity linked to an account: a compromised
adapter can erase any non-admin human it can impersonate. Opt-in (`KUBECLAW_SELF_ERASE`), off by default.
425. A self-erase that fails or is interrupted after the confirmation leaves the account disabled and partly erased until an operator
re-runs `user erase`; the user was told it is being erased.
426. Restoring an older dump resurrects erased users, deleted conversations and retention-removed data; re-run erasures after a restore.
427. The post-restore hold is released by an operator: left on, orphan PVCs accumulate (alert on the gauge); the release guard compares a
count, not a set, and an orphan that ages past the grace after the release is deleted.
428. A restore that does not use `restore.sh` writes no marker and holds nothing; the retention preview is an upper bound and a
conversation with a perpetually open approval never ages.

## 16. Supersedes

Nothing in earlier specs is replaced. RET's "conversation data is never pruned" gains the policy of Part A; the INSTALL backup warning
about the orphan sweep (restore step 4) is replaced by the hold.

## 17. Errata (post-implementation review, 2026-12-01)

Each entry is a behaviour change from the text above, made on branch `feat/data-governance` after the first review.

**E1. Principal erase reaches the principal's direct conversations (A3).** `owned_conversation_ids` returned only `owner_principal = target`,
which is set only for `oidc_jwt` non-group conversations, so on `adapter_attested` and `none` channels (the device and Signal vehicles) the
"your direct conversations (every message in them)" promise of the request prompt was not kept. The shared `erase_principal` (admin erase
and self-erase alike) now erases the set `store::conversation::erasable_conversation_ids(pool, principal, also)`: every conversation with
`owner_principal = principal`, plus every conversation recorded as DIRECT (`conversation.kind = 1`; monotone, a conversation ever seen as a
group is 2 and unknown `NULL` reads as group) that has at least one user message whose `native_identity` is one of the principal's
`identity` subjects for provider `channel:<the conversation's instance>` and NO user message from any other non-empty `native_identity`.
For self-erase `also` adds the conversation the request was made in (`EraseDeps.request_conversation`) unless it is a group or another sender
spoke in it. Why this signal: `conversation_member` rows are written only for groups (`replace_roster` requires `kind = 2`), `turn` rows are
pruned after 30 days (`turn_days`), and `owner_principal` is empty here; `message.native_identity` is written on every inbound user row and
lives and dies with the conversation. Known limit: the identity rows are removed by the transactional rest of the erase (corrected by E17), after the
conversations; a re-run after that point finds no direct conversation by sender (the first run erased them). Admin erase now also erases
such conversations: the admin user-erase text changes ("Which conversations" in ADMIN-API; INSTALL "Erasing a person").

**E2. `/forget-me` only in direct conversations; database errors never reach the model (D7, B1).** `/forget-me`, `/forget-me@<bot>` and
`ERASE ME` are intercepted only when the conversation is direct; in a group they are ordinary messages (they reach the model, write no audit
row and count nothing). A failed `user_active_status` lookup no longer reads as "not active": `/forget-me` returns the `SelfEraseRequest`
admit (the handler's own reads then answer `identity_unavailable` on a database failure); `ERASE ME` whose pending-row read fails is refused
with `identity_unavailable` instead of falling through to the model. The not-direct refusal text stays as a defensive check.

**E3. Self-erase failure is audited (D4).** A self-erase that fails to disable the account, returns an error or panics writes one audit row
with reason `self-erase failed` (`via` `self`, verdict `deny`, the user as principal) besides the ERROR log and the `failed` counter. Recovery:
`kubeclaw-admin user erase <username>`.

**E4. Retention days are decided under the row lock (C1).** `EraseBy::Retention` carries the deployment default (`default_days`), not the days.
Inside `erase_core`, after the conversation is locked, the effective days are `COALESCE(channel_instance.conversation_retention_days,
default_days)`; a value of 0 or less returns `Ok(None)` (kept); the idleness re-check and the audit reason (`idle > N days`) use that value. The
coordinator's per-pass `instance_days` cache is gone.

**E5. Candidate query bound (D2).** `idle_candidates` runs under `SET LOCAL statement_timeout = 60000`; a timeout is an error of that pass.
Each pass erases at most 500 conversations (10 batches of 50), so a large first backlog drains over several passes.

**E6. Audit export prefix is best effort (D1).** The cutoff is computed from the smallest id whose transaction-start `created_at` falls in
the last 5 seconds. A transaction that inserted an audit row and commits more than 5 seconds later can be skipped by an incremental pull that
passed its id. Documented in ADMIN-API and INSTALL; risk 423.

**E7. Export aborts a stalled client and a disabled caller (C2, C3).** Batches are produced by a task into a channel of capacity 1; a send
that waits 60 seconds (`SEND_TIMEOUT`, test hook `AdminState::with_audit_export_limits`) aborts the export: the permit is freed and the
response ends with an error, never a clean end. Before each batch the caller must also be active (`user_active_status == Some(true)`) besides
holding the grant; otherwise the body is aborted.

**E8. `after_id` accepts 0 and the start row is capped (D8).** `after_id=0` means from the start; negative and non-numeric values are still
`400 invalid_after_id`. Each filter copied into the `audit export started` row is control-scrubbed and cut to 200 characters.

**E9. Release guard (D3).** `release_restore_hold(pool, actor, marker_id)` updates only the marker id the route read, and only while it is the
newest and unreleased (`409 hold_changed` when a newer marker replaced it, `409 no_hold` when released meanwhile). `GET /admin/volumes/orphans`
adds `names_sha256` (hex SHA-256 of the sorted names joined by newlines); `POST .../release` takes the optional `expected_names_sha256`, checked
(case-insensitively) after the count with `409 orphans_changed`; the CLI has `--expected-names-sha256`.

**E10. The held gauge follows the table (D5).** The sweep reads the restore hold and sets `kubeclaw_volume_orphan_sweep_held` whether or not
the process can touch PVCs (it used to reset the gauge to 0 when `volume_available()` was false); a failed read still counts as held.

**E11. Test-only fixes (A1, A2, D6).** The e2e disable audit row has `via` NULL (the status route passes none); the export start row's `via`
is `admin`. A refused self-erase is an error reply with empty text; e2e asserts `error_code` / `error_message`. The sweep-hold e2e skips with a
message when the newest restore marker is already an unreleased hold.

**E12. Re-check under the slot (F2).** `principal_erase` re-checks each conversation after it holds its slot
(`conversation::still_erasable(pool, principal, id, also)`, the same rule as the list) and skips it with a warning when it dropped out
(another sender wrote in it, or it flipped to a group, while the erase waited for the slot).

**E13. Erasable list driven from the identities, migration 0095 (F1).** `erasable_conversation_ids` finds candidates from the principal's
`channel:<instance>` identities through the new partial index `message_user_sender_idx ON message (native_identity) WHERE role = 'user' AND
native_identity IS NOT NULL` (migration `0095`, plain `CREATE INDEX`: migrations run in a transaction) and applies the "no other non-empty
sender" exclusion only to them; the query runs with `SET LOCAL statement_timeout = '60s'`. Results are unchanged. Migration `0094` is
untouched (it is already applied on clusters; a changed checksum would crash-loop the coordinator).

**E14. Later messages after a self-erase (e2e).** The identity rows are deleted, so a later message resolves to the anonymous principal, (corrected by E17)
which has no access on the channel: the reply is `turn_error` "not permitted: this identity has no access on this channel", not
`identity_invalid`. The e2e accepts either refusal code and requires no model reply. INSTALL and 8.x step 6 say so.

**E15. A panicking export producer (F6).** A drop guard in the audit export producer sets the abort flag when the task panics, so the body
ends with an error instead of a clean (truncated) end; covered by a test hook (`with_audit_export_panic_before_batch`).

**E16. Messages without a sender (F3, documented).** A user message without a recorded sender neither includes nor excludes a conversation,
so a direct conversation where another person wrote without a recorded sender could be erased with the target's (rare; adapters that set the
sender avoid it). Stated in ADMIN-API and INSTALL.

**E17. The identity rows are kept (docs/specs/2026-12-02-v2-governance-docs-tests.md G1, G2).** E14, 8.4 step 6 and the "known limit"
sentence above said the erase deletes the identity rows. It does not: `erase_principal_rows` never touches `identity`, and the tombstone needs
the rows to refuse re-provisioning. A later message from the channel identity resolves to the disabled account and is refused with
`turn_error` "not permitted: this identity has no access on this channel" on `none`, `adapter_attested`, `matrix_event` and `signed_webhook`
channels, and with `identity_invalid` on `oidc_jwt`. The `/forget-me` prompt now says it keeps the link between the channel identity and the
disabled account. Also: both erases now set the model's tool-call rationale to `NULL` on the user's `authz_audit` and `approval_request` rows
(principal erase) and on the conversation's approval rows and run- and approval-turn-keyed audit rows (conversation erase), counted as
`rationale_scrubbed`; the disabled-principal deny row no longer carries a rationale.
