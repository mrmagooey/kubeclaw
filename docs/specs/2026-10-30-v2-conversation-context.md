# v2 conversation context for capabilities: `conversation_kind` claim and `MessageRetracted`

Amended by `docs/specs/2026-12-24-v2-security-fixes.md` (history rendering): user rows carry a sender label when a turn's history shows more than one sender, or someone other than the owner speaks in an owned conversation, and hook context is framed and placed before the turn's user message.

Status: approved (auto-develop; design coherence review passed in round 4). Cycle 6 of the second scenario-gap
programme (`docs/scenario-gaps.md`, cross-cutting gap 7). Date 2026-10-30. Base: `v2` (approved; rebased 2026-11-07 after gaps 1-6; amendments in section 19). This is the authoritative spec; it merges the
design's R1-R9 revisions and R6'' (later text supersedes earlier).

## 1. Problem

Scenario 2 (memory): a capability that recalls private facts has no way to tell a direct conversation from a shared room.
`Inbound.conversation_kind` (UNSPECIFIED/DIRECT/GROUP) is collapsed to `TurnOrigin.direct: bool` in memory
(`channel/mod.rs` `origin_for_conversation_kind`, `secrets/resolve.rs` `TurnOrigin`, field `direct: bool`) and is never stored, so it is in no
identity token and in no hook argument. Scheduled turns and task follow-ups (single and group) get `TurnOrigin::not_direct()`
(`schedule/mod.rs`, `task/delivery.rs`) because the kind is unknown there.

Scenario 7 (Signal): a deleted or disappearing message stays in the transcript, the model context, `History`, summaries
and the blob store; the only removal is deleting the whole conversation (`DeleteConversation`). The `message` table does
not even record the adapter's `Inbound.native_message_id` (proto field 13, "never used for dedupe or routing"), so a
single row cannot be found. `Redact` exists only coordinator to adapter.

## 2. Goals and non-goals

Goals:
- An opt-in identity-token claim `conversation_kind` (`"direct"` / `"group"`), declared in `identity_claims`, delivered on
  every token the one mint function produces (tool calls, tool Jobs, hooks, task events, gateway callees).
- A persisted, monotonic `conversation.kind`.
- An adapter frame `MessageRetracted{conversation_ref, native_message_id}` that tombstones the stored user row in place:
  context, `History`, `read_message`, summaries and attachment bytes.
- Retractions that arrive before their message is stored (queued, in a pre-persist hook, mid-turn) are honoured.
- Reference vehicle (`reference/channel-device`), a passive conformance check, docs, tests at all three levels.

Non-goals (recorded in section 17):
- Edits (an adapter sends retract + new message), reactions, a capability retraction hook, retracting or redacting
  assistant replies and tool rows, Matrix inbound `m.room.redaction` translation, a sender check on retraction.
- Putting `conversation_kind` in hook argument schemas (the claim is the only carrier).
- Cancelling processing already accepted (section 7.4).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | Carrier is an opt-in identity-token claim `conversation_kind`; hook args and tool args are unchanged. |
| D2 | Opt-in: `identity_claims.conversation_kind: true` in capability and tool manifests. |
| D3 | `conversation.kind smallint null` (1 DIRECT, 2 GROUP), monotonic: GROUP absorbs; written once per admitted Inbound by one atomic statement. |
| D4 | Claim value `"direct"` only when the stored kind is 1; `"group"` for 2, NULL, no conversation row, and service mode (empty `conversation_ref`). |
| D5 | Disclosed on any channel regardless of verification (it describes the conversation, not the principal); documented as adapter-asserted. |
| D6 | `ChannelMsg.message_retracted = 6`; `Features.retractions = 11` (gap 2 holds `tool_events = 10`); echoed in `Registered.effective_features`; frame is processed whether or not declared. |
| D7 | `message.native_message_id text null`, `message.retracted_at timestamptz null`, index on `(conversation_id, native_message_id)`. |
| D8 | Tombstone in place: content becomes the empty JSON string, `retracted_at` set, attachment bindings and unreferenced blobs deleted. Placeholder `[message retracted by the sender]` is rendered at read time. |
| D9 | `pending_retraction` holds retractions whose message is not stored yet for 24 h. |
| D10 | Advisory lock on `hash(instance, ref)` serialises `retract_message` and `persist_user_row`; `conversation.retraction_epoch` is bumped by every tombstone; every summary covering the row is deleted. |
| D11 | Compaction becomes multi-pass (cap 8) with a front-chunk cap of `W/2`; `insert_summary_if_newer` is epoch-checked inside its `FOR UPDATE` transaction. |
| D12 | Session loop: reserve a gate slot, then spawn the handler; never inline, never blocking. |
| D13 | Authorization is scoped to the session's instance + `conversation_ref` + `native_message_id`; no sender check. |
| D14 | Audit reasons `message_retracted`, `retraction_pending`, `retraction_ignored`; never content. |
| D15 | Signal-grade privacy is best effort (section 17); assistant replies, tool rows and capability-held copies are not altered. |

## 4. Claim and persistence

### 4.1 Manifest declaration

`IdentityClaimsDecl` (`crates/store/src/registry.rs`, `#[serde(deny_unknown_fields)]`) gains
`#[serde(default)] pub conversation_kind: bool`. Both manifest schemas (`crates/proto/schemas/manifest-capability.schema.json`,
`manifest-tool.schema.json`, `identity_claims` object) gain the boolean property `conversation_kind`.
`IdentityClaimsDecl::is_empty()` also requires `!conversation_kind` (so `tool_job_identity`'s `filter(!is_empty)` in
`turn/mod.rs` correctly mints for a kind-only declaration). A new method `reads_principal_attributes()` is
`username || email || groups_form() != None`; `mint_workload_identity` uses it (not `is_empty()`) to decide whether to load
principal attributes, so a kind-only declaration never reads, and never fails on, the principal row
(spec decision: a conversation fact needs no principal lookup, and an inactive principal must not block a kind-only mint).
`principal_claims.rs`' `req.decl.filter(|d| !d.is_empty())` therefore becomes two predicates: the mint still proceeds when
`!is_empty()`, but the principal-row load is gated on `reads_principal_attributes()`. The one other `is_empty()` consumer,
`mandatory_scope_warnings` in `crates/coordinator/src/admin/validation.rs` (gap 6; emits "identity_claims disclose the
declared username/email/groups of all principals ... (hook X has scope all)"), switches to `reads_principal_attributes()` so
a kind-only declaration never triggers the username/email/groups text; a separate conversation_kind warning line is
optional. `identity_claims_errors` (`..` pattern) and the coordinator binary's serde deserialisation compile unchanged.
The admin widening log (the `include_content` style used for hook declarations) is not extended: the claim discloses no
user data.

### 4.2 Token

`crates/broker/src/token.rs`: `PrincipalClaims`, the wire struct `IdentityTokenClaims` and the verified view
`IdentityClaims` gain `conversation_kind: Option<String>` (wire: `#[serde(default, skip_serializing_if = "Option::is_none")]`;
absent = not declared). `IdentityClaims` is `#[non_exhaustive]`; the copy points to update are the verify view, the probe
mint and the wire mint in the same file. `PrincipalClaims::names()` (order `channel_verified`, `channel_trust`, `username`,
`email`, `groups`) lists `conversation_kind` last. Old verifiers ignore the
claim; the pinned guide vector (no such claim) still verifies and reproduces. The only emitted values are `"direct"` and
`"group"`.

### 4.3 Mint

`mint_workload_identity` (`crates/coordinator/src/principal_claims.rs`) keeps its `WorkloadIdentityRequest` unchanged
(spec decision: it already carries the channel instance and `conversation_ref`, and reads the database on every call, so no
call site changes). The claim-bearing mints, all passing a Channel context (or Service for service-mode delegations), are:
`turn/mod.rs` `capability_call_identity` and `tool_job_identity`; `turn/hooks.rs` `run_phase` (the shared hook mint, now
`GuardEnv`/`GuardSubject`; covers every hook kind, `all`-scope guards and the `/mcp` `on_tool_call` guard, with
`subject.conversation_ref` from the delegation; a gap-6 `all` guard's identity token is still a Channel-context token of the
guarded principal); `task/events.rs` (`on_task_complete`); `gateway/mcp.rs` `callee_identity` (`ClaimsContext::Service` for
service-mode delegations, including gap-6 `svc:<cap>` delegations, so `"group"`, D4). Mints that stay claim-free and must not
be read into "every token": `turn/tools.rs` `listing_identity`, `gateway/mcp.rs` `identity_for` (tools/list) and
`task/sweep.rs` `notify_one` (capability task-ended notice). `turn/delegation.rs` mints delegations, not identity tokens: no
claim work there. `task/events.rs` mints with `conversation_ref: ""`, so `on_task_complete` always reads `"group"` (accepted,
section 17; no `WorkloadIdentityRequest` change). When `decl.conversation_kind` is true it reads
`SELECT kind FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2` for
`ClaimsContext::Channel(id)` with a non-empty ref, and sets `claims.conversation_kind = Some("direct")` only for kind 1,
else `Some("group")`. `ClaimsContext::Service` or an empty ref gives `"group"`. A lookup error is
`ClaimsMintError::Internal` (no token; never a fallback to `"direct"`). `principal_claims()` stays pure and is not given
the kind (the kind is set by the mint after it returns, like `channel_trust`). The claim is set before `within_token_budget`.

### 4.4 Persisted kind

Migration (next free number; see section 18):

```sql
ALTER TABLE conversation ADD COLUMN kind smallint NULL CHECK (kind IN (1, 2));
```

Written in `run_accepted` (`channel/mod.rs`; not `handle_inbound`, which only admits) right after `claim_or_load`
(`store/src/conversation.rs`) returns `Claimed::Owned(row)` (the admitted-message path; Inbounds refused by `dm_only`,
`/secret`, ownership or an inactive principal never write it; an `on_turn_pre` guard refuses inside `run_turn`, AFTER this write, so a guard-refused first message still records the kind: the kind describes the conversation, not the message, and only moves toward group). `Accepted` (built in the admission path) gains
`conversation_kind: i32` (the raw proto value) and `native_message_id: String`. One statement:

```sql
UPDATE conversation
   SET kind = CASE WHEN $2 = 1 AND kind IS DISTINCT FROM 2 THEN 1 ELSE 2 END
 WHERE id = $1
```

(`$2` = raw proto value; UNSPECIFIED, GROUP and unknown values all take the GROUP branch.) A conversation once seen as
group or unspecified stays group. Rows that predate the migration are NULL (reads as `"group"`; no backfill; a NULL row
becomes direct on its next DIRECT Inbound). Note the deliberate difference from `oidc_jwt` ownership, where UNSPECIFIED is
treated as not-GROUP: the claim follows the `dm_only` / `/secret` fail-closed rule.
New store fn: `kubeclaw_store::conversation::record_kind(pool, conv, raw_kind) -> anyhow::Result<()>`;
`ConversationRow` is unchanged. The write is not on the turn's critical failure path: an error is logged and the turn
proceeds (a missing write only makes the claim more conservative or stale, never `direct` by mistake) (spec decision:
fail-safe direction, no new turn-failure mode).

## 5. Proto changes (additive)

`crates/proto/proto/kubeclaw/channel/v1/channel.proto`:

```proto
// ADAPTER-ASSERTED. The sender (or a disappearing-message timer) removed a message the adapter relayed. NOT a message: never
// creates a turn. Scoped to the session's instance. Empty or over-long (>256 bytes) `native_message_id` is ignored.
message MessageRetracted {
  string conversation_ref = 1;
  string native_message_id = 2;   // the Inbound.native_message_id of the message to retract, verbatim
}
```

- `ChannelMsg.payload` oneof: `MessageRetracted message_retracted = 6;` (tags 1-5 are taken; 6 is the next free tag).
- `Features`: `bool retractions = 11;` The adapter may send `MessageRetracted`. Gap 2 is merged and holds
  `Features.tool_events = 10` and `OutboundEnd.tool_failures = 8`; `ChannelMsg` tags 1-5 are taken, so 6 and 11 are the
  next free numbers.
- `Inbound.native_message_id` (field 13): its comment in `channel.proto` is rewritten from "Used only so the coordinator can
  ask the adapter to redact a consumed /secret message; never used for dedupe or routing" to add "and as the target of
  MessageRetracted". The `OutboundStart`/`Ack` `native_message_id` fields are separate; no change.
- Old coordinators read an unknown payload into `_ => {}` and discard it; old adapters never send it. The roundtrip tests
  (`crates/proto/tests/channel_roundtrip.rs`) gain the cases in section 10.
- `Registered.effective_features` already echoes the adapter's declared `Features`; no code change beyond the field.

## 6. Storage

Migration (next free number, same file as 4.4 or its own; the plan decides):

```sql
ALTER TABLE message ADD COLUMN native_message_id text NULL;
ALTER TABLE message ADD COLUMN retracted_at timestamptz NULL;
CREATE INDEX message_native_message_idx ON message (conversation_id, native_message_id)
    WHERE native_message_id IS NOT NULL;
ALTER TABLE conversation ADD COLUMN retraction_epoch integer NOT NULL DEFAULT 0;
CREATE TABLE pending_retraction (
    channel_instance_id text NOT NULL REFERENCES channel_instance(id) ON DELETE CASCADE,
    conversation_ref    text NOT NULL,
    native_message_id   text NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_instance_id, conversation_ref, native_message_id)
);
CREATE INDEX pending_retraction_created_idx ON pending_retraction (created_at);
```

- `native_message_id` is written for user rows only, from the Inbound, via a new `TurnContext.native_message_id:
  Option<String>` field (`None` for scheduled turns and task follow-ups). It is stored only when it is non-empty valid
  UTF-8 of at most 256 bytes (a sibling of `storable_native_identity` in `channel/mod.rs`, `storable_native_message_id`);
  otherwise the column is NULL, the message is still stored and the turn proceeds (an unbounded adapter-supplied value must
  not exceed the btree row limit of the new index and the `pending_retraction` primary key and fail the turn). A
  retraction whose id is empty or over 256 bytes is `Ignored` (7.2 step 2). `TurnContext` literals the plan must update
  (production): `channel/mod.rs` (inbound, in `run_accepted`), `schedule/mod.rs`, `task/delivery.rs` (task follow-up) and
  `task/delivery.rs` (GROUP follow-up, gap 5b); scheduled and task turns pass `native_message_id: None`. Test and fixture
  literals: `turn/delegation.rs`, `turn/mod.rs` and `turn/tools.rs` unit tests, `tests/{capability_hooks,read_message,
  delegation_delivery,anonymous,turn_loop}.rs` and `user_services.rs`.
- `store::conversation::append_message_from` and `append_user_message_with_attachments` already end with `native_identity:
  Option<&str>` (migration 0043, `message.native_identity`; also `TurnContext.native_identity`). The new
  `native_message_id: Option<&str>` sits beside it (the plan uses a small params struct). Callers: `turn/mod.rs` (two
  user-row sites) and `append_message`. Non-user rows (`inject_result`, `inject_group_results`, assistant and tool rows in
  `turn/mod.rs`) never pass it. When `native_message_id` is `Some`, the append runs in one transaction that takes the
  advisory lock (section 8), consumes a matching pending row, inserts the row and tombstones it if matched (section 7.3).
- `conversation_summary`'s "append-only" doc comment is updated: summaries may be deleted by a retraction.
- `LoadedContext` gains `retraction_epoch: i32` (section 10.1). `turn/held.rs` `summary_source` builds `LoadedContext` with a
  full struct literal (and its test another; the third is in `store/src/conversation.rs`); it must copy
  `retraction_epoch: ctxw.retraction_epoch`, or every covered-turn compaction would be discarded (epoch 0) or accept stale.
- `StoredMessage` is unchanged; the placeholder is applied by the store readers (section 7.5).

## 7. Retraction semantics

### 7.1 Authorization and scope

A retraction is scoped to `(session's channel_instance, conversation_ref, native_message_id)`. There is no sender check:
the adapter can already erase the whole conversation (`DeleteConversation`), per-message retraction grants no new power,
and disappearing-message timers retract everyone's messages, so a sender match would be wrong. A retraction naming another
instance's conversation finds nothing (the lookup is by the session's instance) and creates only a harmless pending row
under the session's own instance.

### 7.2 Effect on a stored row

`store::conversation::retract_message(pool, instance, conversation_ref, native_message_id) -> RetractOutcome`
(`Tombstoned{conversation, message_id, summaries_deleted, blobs_deleted}`, `Pending`, `Ignored`). One transaction:

1. `pg_advisory_xact_lock` on the key of section 8.
2. Empty or over-256-byte `native_message_id` (or empty `conversation_ref`): audit `retraction_ignored`, store nothing, return `Ignored`.
3. Find the conversation by `(instance, ref)`. If a conversation exists, find the target: the most recent
   (highest `id`) `role = 'user'` row of that conversation with this `native_message_id` and `retracted_at IS NULL`
   (adapter id reuse: the newest non-retracted wins).
4. A conversation whose only matching user rows are already retracted: audit `retraction_ignored`, no pending row, return `Ignored` (A27).
   Not found (no conversation, or no matching row): insert `pending_retraction` (`ON CONFLICT ... DO UPDATE SET created_at = now()`, so a resent retraction refreshes the 24 h window), audit
   `retraction_pending`, return `Pending`.
5. Found: `SELECT id FROM conversation WHERE id = $1 FOR UPDATE`; if that returns no row (a concurrent `erase_core` or
   admin delete, which does not take the `conversation_messages` advisory lock, removed it after step 3's lookup) the
   retraction is `Ignored` (audit `retraction_ignored`, resource `channel_instance:<instance>`) and no message is ever
   updated by id outside the lock. Otherwise the shared tombstone routine (section 7.3 step
   list is the same routine): set `content = '""'::jsonb`, `retracted_at = now()`; `retraction_epoch = retraction_epoch + 1`
   (every tombstone, covered or not); delete every `conversation_summary` row with `covers_through_message_id >= id`
   (section 9); collect the row's `message_attachment` shas, delete the bindings, lock the candidate blobs sorted, delete
   those no longer referenced (`erase_core`'s pattern in `store/src/conversation.rs`: lock candidates `ORDER BY sha256 FOR
   UPDATE`, then in a new statement `DELETE FROM blob b WHERE b.channel_instance_id = $1 AND b.sha256 = ANY($2) AND NOT
   EXISTS (message_attachment ...) AND crate::attachment::NOT_HELD_BY_TASK_OUTPUT`; the last predicate (`pub(crate)` in
   `store/src/attachment.rs`, gap 5a) keeps a blob whose bytes a pending background-task output still holds, since
   `task.output_sha256` has no FK to `blob`); audit
   `message_retracted`; commit.

The row is never deleted (keeps tool pairing, token anchors and the FKs from `conversation_summary`). `prompt_tokens`
anchors on assistant rows are untouched, so context estimates are slightly high until the next turn re-measures (safe
direction).

### 7.3 Retraction before the message is stored

A retraction never cancels processing already accepted. A message already in pre-persist hooks or the model call, or
waiting behind a running turn, is processed normally and its reply may use the content (section 17). What is guaranteed is
removal of the STORED content:

- `persist_user_row` (`turn/mod.rs`) passes `ctx.native_message_id`. When it is `Some` (valid per section 6), the append
  runs in one transaction in this order: advisory lock (section 8); FIRST `DELETE FROM pending_retraction WHERE
  channel_instance_id = $1 AND conversation_ref = $2 AND native_message_id = $3 AND created_at > now() - interval '24
  hours' RETURNING 1`; if a row was deleted (matched), take `SELECT 1 FROM conversation WHERE id = $1 FOR UPDATE` BEFORE any
  blob lock or attachment binding; then insert the user row, bind attachments (`bind_attachments` locks blob rows), and run
  the tombstone routine of 7.2 step 5 on the new row (delete the bindings, and the unreferenced blobs under the same
  `NOT_HELD_BY_TASK_OUTPUT` rule), and audit `message_retracted`. If not matched, it is a plain insert that never takes a
  conversation lock stronger than the FK's KEY SHARE. This ordering matters: taking the conversation `FOR UPDATE` after
  the row insert and blob binding would upgrade KEY SHARE while holding blob locks and could deadlock with
  `inject_result`/`inject_group_results` (conversation `FOR SHARE`, then `bind_attachments` on the same content-addressed
  blob). The caller still gets the row id back (the in-flight turn continues).
- A pending row is consumed by exactly one match. Empty ids (retraction or Inbound) never match and never create pending
  rows. A retraction for a never-stored message (refused Inbound, consumed `/secret`) just expires.
- Pending rows live 24 h (longer than any queue or hook delay a turn can see; turn limits are minutes). The sweep tick
  (`task/sweep.rs` `sweep`) purges older rows: `store::conversation::purge_pending_retractions(pool) -> u64`;
  `sweep` is `task/sweep.rs`; `SweepReport` (derives `Default`) gains `pending_retractions_purged: u64`. The 24 h predicate in the consume query makes an unswept
  expired row inert.
- `erase_core` deletes `pending_retraction` rows by `(instance, ref)` for `EraseTarget::Ref`, after the task_group delete
  and before `DELETE FROM conversation` (position is not order-sensitive). `erase_core` currently returns `Ok(None)` and
  rolls back when the conversation row is absent; the pending delete must run and COMMIT in that branch too (then return
  `Ok(None)`), so a ref with no conversation row still has its pending rows removed. `EraseCounts` may gain
  `pending_retractions: u64` (counts only). Principal erasure (`principal_erase.rs`) never deletes conversations and
  `pending_retraction` holds no principal data, so principal erasure leaves `pending_retraction` alone.

### 7.4 What is not altered

Assistant replies, `tool_use`/`tool_result` rows that quoted the content, a turn already processing, and
capability-held copies are not altered (D15, section 17). Rows that are never retraction targets and are not touched: gap 5b
group injection (one assistant row with N `tool_use` blocks plus N tool rows; roles assistant/tool, `native_message_id` NULL;
still the pairing unit `render`/`safe_cuts` keep whole), gap 5a output-bound assistant rows (blob bound to the synthetic
assistant row), and gap 3 hook notices (not message rows: the `hook_notice` table, deleted by `erase_core`). The `role = 'user'`
filter of 7.2 already excludes them.

### 7.5 What the model, History and tools see

- `store::conversation::load_context` selects `retracted_at`; a user row with `retracted_at IS NOT NULL` is returned with
  content = the JSON string `[message retracted by the sender]` (a const in the store crate, `RETRACTED_PLACEHOLDER`).
  `load_message` (serves `read_message`, `turn/read_message.rs`) does the same. Handle resolution (`attachment_handle.rs`,
  `attachment.rs`) goes through `message_attachment JOIN message`, so deleting the bindings already makes a retracted
  attachment unfetchable by handle; no extra change.
- `history_page` adds `AND retracted_at IS NULL` (its `id < before` cursor is unaffected; the existing filter in `channel/history.rs` `to_response` would also
  drop the empty row; the explicit predicate does not rely on it).
- A retracted row with no attachments left renders as plain text in `context::render`; no render change.

### 7.6 Audit

`authz_audit` row via the `erase_core` pattern: `principal` NULL, `via = 'channel:<instance>'`, `verdict = 'allow'`,
`reason` one of `message_retracted`, `retraction_pending`, `retraction_ignored`. **Spec decision (code constraint):** the
design said verb `retract`, but `authz_audit.verb` has `CHECK (verb IN ('invoke','read','admin'))` (migrations 0002/0004), so
the verb is `admin` (as `erase_core` does) and the resource is `conversation:<conversation uuid>` when a conversation row
exists, else `channel_instance:<instance>` (never the ref or the native id, matching `erase_core`'s "never the ref").
Never content.

## 8. Locking and epoch

- Advisory key: `pg_advisory_xact_lock(hashtextextended($1, 0))` with `$1 = format!("conversation_messages:{}:{}:{}",
  instance.len(), instance, conversation_ref)` (spec decision: the length prefix keeps `(a, b:c)` and `(a:b, c)` distinct;
  the same `hashtextextended` idiom as `erase_core`). It is keyed on `(instance, ref)` because it must exist before the
  conversation row does (a retraction can precede the first stored message).
- Taken by: `retract_message` always; `persist_user_row`'s append only when `native_message_id` is non-empty (spec
  decision: rows without an id cannot match a retraction and need not pay for the lock).
- **Lock order, everywhere: advisory(`conversation_messages:...`) -> conversation row -> `task_group` -> `task` -> message ->
  blob rows (sorted).** Retraction and persist touch only the subsequence advisory -> conversation -> message ->
  `conversation_summary` -> blob, which is prefix-consistent with it. `inject_result` and `inject_group_results` take the
  conversation row `FOR SHARE` and never the advisory lock; that is safe because they hold nothing the advisory holder
  needs before reaching the conversation row, and the matched-pending persist path (7.3) takes the conversation lock before
  any blob lock, matching their conversation -> blobs order. `erase_core` takes a DIFFERENT advisory key
  (`channel_instance:{instance}`), then the conversation `FOR UPDATE`, then `task_group`, then tasks; `principal_erase`
  locks conversations `ORDER BY id FOR UPDATE`, then `task_group`, then `task`. No path takes both advisory keys and
  retract/persist never take `channel_instance:`, so there is no cycle. Optional hardening (making `erase_core` also take
  `conversation_messages:...` after its `channel_instance:` lock) is NOT adopted: no cycle exists, and the worst case, a
  `pending_retraction` row inserted by a concurrent retraction that outlives an erase, is bounded to 24 h and inert unless a
  re-created conversation reuses the same native id. `insert_summary_if_newer` takes only the conversation row, so it never
  takes the advisory lock after a row lock.
- `conversation.retraction_epoch` is incremented by every tombstone. `load_context` (`store/src/conversation.rs`) reads the epoch FIRST (before the
  message query) into `LoadedContext.retraction_epoch: i32` (spec decision: reading it first can only make the epoch older
  than the rows, which makes a racing summary discard itself, never accept stale content).
- `insert_summary_if_newer` gains `expected_epoch: i32`. Inside its existing `SELECT ... FOR UPDATE` transaction, after the
  lock: `SELECT retraction_epoch`; if it differs from `expected_epoch` the function returns `Ok(false)` without inserting.
  The retraction's epoch bump and summary deletion hold the same row lock, so after the lock either the epoch has moved
  (discard) or the retraction has not yet bumped it (and will delete the summary when it commits).

## 9. Summary invalidation

Within the tombstone transaction (7.2 step 5), after the epoch bump: `DELETE FROM conversation_summary WHERE
conversation_id = $1 AND covers_through_message_id >= $row_id`. Because `load_context` loads the latest summary
(`ORDER BY covers_through_message_id DESC LIMIT 1`) plus rows after `covers_through`, after deletion it loads the surviving
older summary (or none) plus all later rows, now containing the tombstone. The FKs from `conversation_summary` to
`message(id)` are not violated (the message row is kept). A row not covered by any summary deletes nothing but still bumps
the epoch. Older summaries (covering less than the row) are untouched.

The cost is one or more extra compaction calls on the next turn that is over threshold; section 10 makes that terminate.

## 10. Compaction algorithm changes

### 10.1 `build_prompt` (`crates/coordinator/src/turn/mod.rs`)

Today: `for pass in 0..2`, at most one `compact`, then `IRREDUCIBLE_ERROR`. New: `const MAX_COMPACTION_PASSES: u32 = 8`.
Loop: render + estimate; if `e <= context::threshold(window)` return; if `passes == MAX_COMPACTION_PASSES` bail with
`context::IRREDUCIBLE_ERROR` (the existing text, unchanged); otherwise `compact(...)`, `passes += 1`, then on EVERY pass:
reload `ctxw = load_context(...)` (new summary, new epoch; `held::summary_source` carries the epoch through, section 6) and `held::restore_held(&mut ctxw.messages, held_rows)`; each
pass calls `compact` with a freshly computed `held::summary_source(ctxw, held_rows)`. A pass that `compact` loses
(`insert_summary_if_newer` returned false: epoch moved, or another turn compacted at least as far) still counts against the
cap. The doc comment on `build_prompt` ("At most one compaction attempt per call") is rewritten.

### 10.2 Front-chunk cap in `compact`

`cut = min(choose_cut(...), front_cut(...))` where the new `context::front_cut(messages, rendered, window, prev_summary_tokens)
-> Option<usize>`:
- `cuts = safe_cuts(messages)`; if empty, `compact` returns the existing `IRREDUCIBLE_ERROR` (no safe cut at all).
- Input budget `B = window/2 - tokens(frame_summary(prev summary)) - tokens(SUMMARIZE_INSTRUCTION)` (previous summary and
  framing are counted; `tokens_of` is the existing estimator).
- `front_cut` = the largest safe cut `i` with `sum(tokens_of(rendered[..i])) <= B`.
- If no safe cut fits (the first safe cut already exceeds `B`), `front_cut` = the first safe cut (progress is mandatory).
- `choose_cut` is unchanged (the W/4 tail rule); `min` of the two means the summariser input never exceeds
  `max(W/2, first safe cut)` and the kept tail never shrinks below what `choose_cut` allows.

Everything else in `compact` is unchanged: `covers_through = ctxw.messages[cut - 1].id`; `retained` is the union of the
previous summary's set and the ids render elided among `[..cut]`; `estimate` is the trigger estimate passed in.
`insert_summary_if_newer` is called with `ctxw.retraction_epoch` (the epoch read by the `load_context` that produced the
`ctxw` this pass summarised from).

### 10.3 Convergence argument

Facts in the current code: `render` caps each user message and each tool-result group at `W/8` tokens
(`render_budget_chars`); assistant rows are uncapped but each is at most the output limit, which `parse_max_output_tokens`
bounds at `min(128000, W/4)`; `SUMMARY_MAX_TOKENS` is 2048; `MIN_CONTEXT_WINDOW_TOKENS` is 64000, so `W/8 >= 8000`.
1. A safe cut never splits a tool pair, so the smallest unit between two safe cuts is a user row (`<= W/8`), an assistant
   text row (`<= W/4`), or an assistant `tool_use` row plus its result group (`<= W/4 + W/8 = 3W/8`).
2. Hence the first safe cut's chunk is `<= 3W/8`, and with the previous summary (`<= 2048`) and framing it is `<= W/2`
   for every allowed window; the "fall back to the first safe cut" branch is defensive and is never taken at supported
   settings. The summariser input is bounded by `W/2` on every pass, so a pass cannot exceed the summariser's own window
   however long the unsummarised history is (the original wedge: one pass after summary deletion tried to fold the whole
   transcript).
3. Progress: every successful pass sets `covers_through` at least one safe cut past the previous summary (`cut >= 1`
   relative to the reloaded `ctxw.messages`, whose index 0 is the first unsummarised row), and `insert_summary_if_newer`
   requires a strictly larger `covers_through`.
4. Each pass folds either the largest prefix `<= B` or a prefix that stopped because the next unit would not fit; the
   latter means it folded `> B - 3W/8 >= W/8 - 2048 - framing` tokens (more than 5000 at the minimum window). So the
   unsummarised length falls by at least that per pass until the prompt is under `threshold(W) = 3W/4` (or `choose_cut`
   leaves only the `W/4` tail).
5. A conversation whose latest summary was deleted needs about `N / (W/2)` passes for `N` unsummarised tokens. Up to 8 run
   in one turn. If the cap is hit, the turn ends with the existing `IRREDUCIBLE_ERROR`, but every successful pass
   persisted its summary, so the next turn resumes from where this one stopped: the sequence converges across turns and
   cannot wedge. Gap 5b/5a rows do not change the bound: group results are budgeted `render_budget / n` each, so a group's tool rows still total `<= W/8`, and its assistant row carries `N <= 20` (`GROUP_MAX_TASKS`) small `tool_use` blocks. Only an unbroken stream of retractions (each discarding the in-flight pass via the epoch) can keep
   losing passes; that is accepted (section 17).

Tests that currently expect the irreducible error after one compaction must be audited and updated (known candidates, verified to exist at the base:
`a_prompt_that_cannot_be_reduced_fails_without_calling_the_llm` and `a_racing_turns_stale_anchor_over_estimates_and_does_not_loop`
in `crates/coordinator/tests/context_window.rs`, and the IRREDUCIBLE regression around line 821 of
`crates/coordinator/tests/attachments_turn.rs`). Their intent (a truly irreducible prompt fails without calling the LLM
beyond the cap; a stale anchor does not loop) is kept; only the pass count changes.

## 11. Session loop

`crates/coordinator/src/channel/mod.rs`, in the `match msg.payload` of the read loop (next to `IdentityEvent`):

```rust
Some(ChannelPayload::MessageRetracted(r)) => {
    let slot = gate.reserve();
    tokio::spawn(handle_retraction(deps.clone(), instance_id.clone(), r, slot));
}
```

(Reserve-then-spawn, exactly like `Inbound`: the read loop never blocks and no inline timeout is used. This replaces the
design's first idea of inline handling.) `handle_retraction` calls `slot.wait_turn().await` first, so it never overtakes the
Inbound it retracts (an earlier Inbound's slot is dropped when its sequenced admission section ends), then calls
`store::conversation::retract_message`, then drops the slot. It emits nothing on the wire and creates no turn, no dedupe
row (`inbound_seen`) and no `OutboundStart`. It is not registered with `inflight` (spec decision: it never sends on the
session, so the half-close drain has nothing to wait for; the detached task finishes on its own). Store errors are logged
and dropped (the adapter may resend). Gate order only guarantees the Inbound passed admission, not that its row is stored:
that gap is exactly what `pending_retraction` closes.

## 12. What capabilities and hooks see

- A capability or tool whose manifest declares `identity_claims.conversation_kind: true` receives the claim on every
  identity token: tool calls, tool Jobs (`/var/run/kubeclaw/identity`), every hook kind (including `all`-scope guards), and
  gateway callee tokens. `on_task_complete` reads `"group"` always (its mint carries no `conversation_ref`, section 4.3 and
  17), as do service-mode mints. Scheduled and task-result turns of a group conversation correctly read `"group"`. The
  claim-free mints of section 4.3 carry nothing.
- `"group"` means "not known to be a direct conversation". On `none` / `adapter_attested` channels the claim is exactly as
  honest as the adapter; with a verified scheme it is still adapter-asserted.
- A capability never learns of a retraction: copies it already holds (on_attachment, on_turn_pre, on_turn_post
  `include_text`, tool args) are not propagated. A retraction hook is a recorded follow-up.
- Hook argument schemas (`crates/proto/schemas/hook-*-args.schema.json`) and conformance C17 sample payloads do not change.

## 13. Erasure

- `DeleteConversation` / `erase_core`: `conversation.kind`, `retraction_epoch` and `message` columns go with the row;
  `pending_retraction` rows for `(instance, ref)` are deleted explicitly (7.3).
- Principal erasure (`principal_erase.rs`) leaves `pending_retraction` alone (it never deletes conversations and the table
  holds no principal data).
- Channel-instance delete cascades `pending_retraction` (FK).

## 14. Reference vehicle and conformance

- `reference/channel-device` (`src/main.rs`): `POST /retract` with `{conversation_ref, native_message_id}` builds a
  `ChannelMsg{message_retracted}` and sends it on the session (like `/identity-event`); Register declares
  `Features.retractions = true` (`register()` builds a full `Features` literal without `..Default::default()`, so the field is
  added explicitly). `InboundRequest` (`main.rs`) carries no native message id and `build_inbound` hard-codes
  `native_message_id: String::new()`, so it gains `#[serde(default)] native_message_id: String` passed through to
  `Inbound.native_message_id`. Other full `Features` literals that gain the field: coordinator tests `secret_chat.rs`,
  `channel_service.rs`, `session_pin.rs`, `admin_channel_instances.rs`, `conversation_ownership.rs`, the `sink.rs` literal,
  and `proto/tests/channel_roundtrip.rs` (several; most others use `..features()` or `..Default::default()`).
- `conformance/channel` (`src/lib.rs`): one passive, optional check `retraction_is_well_formed` (named like
  `NATIVE_IDENTITY_STABLE`): warn when the adapter sends `MessageRetracted` with an empty `native_message_id`, or without
  having declared `Features.retractions`. Never fails an adapter that does not retract. The harness read loop in `conformance/channel/src/lib.rs` currently does `let Some(ChannelPayload::Inbound(inb)) = msg.payload
  else { continue }`; it gains a new arm for `MessageRetracted` feeding evidence, mirroring `G7Evidence`/`g7_verdicts` (passive
  advisories `NATIVE_IDENTITY_STABLE`, `CONVERSATION_KIND_SET`; "warn, never fail") and `TOOL_EVENTS_NEGOTIATION` (decided only
  if declared). The stub bin (`src/bin/nonconforming_identity_stub.rs`), the tests in `conformance/channel/tests/` and the
  checks table in `docs/channel-adapter-guide.md` section 9 are updated.
- `reference/capability-echo` (`src/main.rs` `claims_json`) enumerates claims one by one: it gains `conversation_kind` (and
  its unit tests), or the e2e `a_capability_declaring_conversation_kind_...` cannot observe the claim. No other
  `reference/capability-*` change (the claim needs no new hook args).

## 15. Docs to update

- `docs/capability-author-guide.md`: claims table in "Identity token claims on the wire" (~line 447; new `conversation_kind` row, values,
  adapter-asserted caveat); section 5c declaration + "What you receive" (Rust field list incl. `conversation_kind`); section
  5j "What KubeClaw does not do for you" (retraction is not propagated to capability-held copies; no retraction hook).
- `docs/channel-adapter-guide.md`: Features table in section 2 (beside the `tool_events` row; `retractions = 11`); section 3
  wire (new frame, semantics, empty or over-256-byte id ignored, no ack, no dedupe, 24 h pending; the new 6a "Tool failures"
  section is unrelated); section 9 conformance table (new check); section 13 (conversation_kind now also reaches capabilities; a lying adapter
  weakens the claim; monotonic GROUP); section 14 (Redact/`/secret` vs retraction); section 15 (History/Delete: retracted rows: placeholder in
  context, absent from History, attachments deleted; best-effort limits of section 16); security checklist.
- `docs/scenario-gaps.md`: cross-cutting #7 (~line 63, and ~line 94) and the gap table row for scenario 7 marked done with the best-effort scope.
- `docs/INSTALL.md` (the `dm_only` paragraph, ~line 899: the claim), `docs/PROJECT-STATE.md` (state + follow-ups below),
  `CHANGELOG.md` (fold into `[0.1.0]` while the tag does not exist).
- Specs and plans: this file at `docs/specs/2026-10-30-v2-conversation-context.md`; the plan under `docs/plans/`.
- New docs-pin test file `e2e/tests/docs_conversation_context.rs` (the `docs_*.rs` pattern) pinning the strings above.

## 16. Testing

Unit (no cluster, fakes):
- `broker`: `identity_token_conversation_kind_roundtrips_and_is_absent_when_not_declared`; `names_lists_conversation_kind_after_groups`; the guide-vector test still passes unchanged; guide claims-table pin includes the new row.
- `store` `identity_claims_decl`: `conversation_kind_parses_and_denies_unknown_keys_still`; `is_empty_requires_no_conversation_kind`; `reads_principal_attributes_ignores_conversation_kind`; schema test in `proto/tests/schemas.rs` accepts the property in both manifest schemas.
- `principal_claims` table: `kind_claim_is_direct_only_for_stored_direct` over {1, 2, NULL, no row, service mode, empty ref}; `kind_only_declaration_does_not_load_the_principal`; `kind_is_disclosed_on_an_unverified_channel`; `on_task_complete_reads_group_even_for_a_direct_conversation` (with a line in capability-author-guide 5c); `kind_only_declaration_does_not_trigger_the_username_email_groups_warning` (`admin/validation.rs`); a kind-only declaration still mints in `tool_job_identity`.
- `channel/mod.rs`: `retraction_frame_reserves_a_gate_slot_and_never_blocks_the_read_loop`; `storable_native_message_id` accepts a valid id and returns None for empty, over-256-byte or non-UTF-8 input; `summary_source_keeps_the_epoch` (`turn/held.rs`); `an_unknown_payload_6_is_ignored_by_an_old_shape` is covered in proto roundtrip.
- `proto/tests/channel_roundtrip.rs`: `message_retracted_survives_a_roundtrip_inside_a_channel_msg`; `features_retractions_defaults_to_false_and_survives_a_roundtrip` (field 11); `an_old_decoder_ignores_payload_6`; a test pinning that `Features.retractions` is 11 and `ChannelMsg.message_retracted` is 6.
- `context.rs`: `front_cut_respects_half_the_window_including_the_previous_summary`; `front_cut_falls_back_to_the_first_safe_cut_when_it_exceeds_the_budget`; `front_cut_is_none_without_a_safe_cut`; `compact_cut_is_min_of_choose_cut_and_front_cut`.

Integration (real Postgres via `kubeclaw_test_support`, FakeLlm):
- `store/tests/conversation.rs`: `record_kind_is_monotonic_group_absorbs_and_unspecified_counts_as_group`; `retract_message_tombstones_in_place_and_keeps_the_row`; `retract_message_deletes_bindings_and_only_unreferenced_blobs` (a blob shared with another message stays); `retract_message_deletes_every_covering_summary_and_bumps_the_epoch`; `retract_of_an_uncovered_row_bumps_the_epoch_and_deletes_no_summary`; `retract_picks_the_newest_non_retracted_row_when_an_id_is_reused`; `retract_with_an_empty_id_is_ignored_and_audited`; `retract_before_the_message_records_a_pending_row_and_persist_consumes_it_once`; `an_expired_pending_row_is_inert_and_purged_by_the_sweep`; `retract_from_another_instance_has_no_effect_on_this_instance`; `insert_summary_if_newer_discards_when_the_epoch_moved`; `load_context_and_load_message_render_the_placeholder`; `history_page_omits_retracted_rows`; `erase_removes_pending_retractions_even_without_a_conversation_row` (the pending delete commits in the `Ok(None)` branch); `principal_erase_leaves_pending_retraction_alone`; `retract_keeps_a_blob_a_pending_task_output_still_holds`; `retract_racing_a_conversation_erase_is_ignored_not_an_error`; `an_oversize_native_message_id_inbound_is_stored_null_and_the_turn_runs`; `a_retraction_with_an_empty_or_oversize_id_is_ignored_and_audited_retraction_ignored`; audit rows carry verb `admin`, the three reasons, and never the ref or content.
- `store` concurrency: `concurrent_retract_and_persist_never_leave_the_content_stored` (the two interleavings on one lock key); `concurrent_summary_insert_and_retraction_never_leave_a_covering_summary` (lock order, no deadlock); `persist_matching_pending_vs_inject_group_results_on_a_shared_blob_does_not_deadlock`.
- `coordinator/tests/context_window.rs`: `after_summary_deletion_a_long_conversation_converges_over_multiple_passes` (every summariser request is `<= W/2`, covers_through strictly increases, no wedge); `a_conversation_that_exhausts_eight_passes_errors_and_the_next_turn_resumes`; `a_pass_lost_to_a_retraction_is_discarded_and_counts_against_the_cap`; the updated irreducible tests (10.3).
- `coordinator/tests/identity_claims_delivery.rs`: `a_memory_style_capability_sees_direct_in_a_dm_and_group_in_a_group`; `a_scheduled_turn_of_a_group_conversation_reads_group`; `a_hook_a_tool_job_and_a_gateway_callee_all_carry_the_claim_when_declared`; `an_undeclared_capability_receives_no_conversation_kind`.
- `coordinator/tests/channel_service.rs` (or a new `message_retraction.rs`): `a_retracted_persisted_message_is_a_placeholder_in_the_next_prompt_and_absent_from_history`; `a_retracted_attachment_message_loses_its_blob`; `a_retraction_before_persist_tombstones_the_row_as_it_is_stored` (held behind a slow `on_turn_pre`); `a_retraction_never_overtakes_the_inbound_it_retracts` (gate ordering); `a_retraction_creates_no_turn_no_dedupe_row_and_no_outbound`; `a_group_inbound_after_a_direct_one_flips_the_stored_kind_to_group_for_good`.
- `reference/channel-device` and `conformance/channel` unit tests: `retract_endpoint_builds_a_message_retracted_frame`; `inbound_request_passes_native_message_id_through`; `register_declares_retractions`; the conformance harness arm for `MessageRetracted` feeds the evidence; `retraction_is_well_formed_warns_on_an_empty_id_and_on_an_undeclared_feature`.

End-to-end (`e2e/tests`, cluster; call `ensure_control_plane()`; device adapter, fake-llm echo):
- `e2e/tests/conversation_context.rs`: `device_adapter_message_then_retraction_hides_it_from_history_and_the_model_sees_the_placeholder`; `a_capability_declaring_conversation_kind_receives_direct_in_a_dm_and_group_in_a_group` (capability-echo reflects the claim); `a_retracted_message_with_an_attachment_cannot_be_fetched_by_handle_afterwards`; `a_retraction_for_another_instances_conversation_changes_nothing`.
- `e2e/tests/docs_conversation_context.rs`: the section 15 doc pins.
- The new e2e files are wired into the gate: rules in `e2e/gate/affected.map` (extend the `crates/store/src/*`,
  `crates/coordinator/src/turn/*`, `crates/coordinator/src/channel/*` and `reference/channel-device/*` lines),
  measured `<secs> <stem> <n>` lines in `e2e/gate/baseline-durations.txt`, `docs_conversation_context` in
  `e2e/gate/no-cluster.txt`, and `e2e/tests/gate_selection.rs`, which pins the no-cluster list, is updated.
- Per the repo rule, the full coordinator unit + integration run, the feature's e2e and the mapped smoke set run at the end of the cycle; the changed shared foundations (proto, migrations, broker token) mean the whole workspace runs.

## 17. Accepted limits and follow-ups

Accepted:
- **Signal-grade privacy is best effort (R8').** Guaranteed: the retracted message's own stored row leaves model context
  (placeholder), `History`, `read_message`, summaries (deletion + epoch), and its attachments' bytes are deleted.
  NOT guaranteed: the platform's assistant replies, `tool_use`/`tool_result` rows that quoted it (later summaries are
  built from those rows), capability-held copies, content a turn already processing used or is using (its reply may reflect
  it), and the per-turn attachment registry of such a turn. Stated in channel-adapter-guide section 15, capability-author-
  guide 5j and scenario-gaps #7.
- No sender check (adapters can already delete the conversation).
- `on_task_complete` (and any mint with an empty `conversation_ref`) carries `"group"`, the safe value, even for a direct
  conversation; the event is principal-level and `WorkloadIdentityRequest` is not changed.
- Pre-migration conversations read `"group"` until a DIRECT Inbound; a conversation once group stays group.
- Context estimates stay slightly high after a tombstone until the next turn re-measures.
- A continuous stream of retractions can keep discarding in-flight compaction passes; each tombstone is cheap and the loop
  is bounded by 8 passes per turn, so a turn may end with the irreducible error until the stream pauses.
- A retraction arriving more than 24 h before its message is stored is lost.

Follow-ups (recorded in `docs/PROJECT-STATE.md`, none built here):
1. `on_message_retracted` notification hook (capability-held copies).
2. Tombstoning or redacting derived assistant and tool rows (needs tool-pairing-preserving redaction).
3. Edits as a first-class event; Matrix inbound `m.room.redaction` translation; a Signal adapter (unbuilt).
4. Optional `native_message_id` on `HistoryMessage` (proto field 7) so adapters can reconcile their own view.

## 18. Migrations

One file, `0063_conversation_context.sql` (the latest at the base is `0062_task_group.sql`; 0060 is `hook_notice`, 0061
`task_progress_output`). Content: sections 4.4 and 6 (the `conversation.kind` column, the `message` columns and index,
`conversation.retraction_epoch`, `pending_retraction` and its index). The column and table definitions above are final.

## 19. Rebase amendments (2026-11-07)

Applied after gaps 1-6 merged, from the staleness audit. Later text in this document already reflects them.

| # | section | change | evidence |
|---|---|---|---|
| A1 | 7.3, 8 | Matched-pending persist: consume pending first, then conversation `FOR UPDATE` before any blob lock or binding; fixes a lock-upgrade deadlock | `inject_result` (`task.rs`), `inject_group_results` (`task_group.rs`), `bind_attachments` (`attachment.rs`) |
| A2 | 8 | Full lock order stated; `erase_core` advisory hardening not adopted (no cycle) | `conversation.rs` `erase_core`, `principal_erase.rs` |
| A3 | 7.2 | Blob delete adds `NOT_HELD_BY_TASK_OUTPUT` | `attachment.rs` predicate, `erase_core` |
| A4 | 7.2 | Conversation vanished before `FOR UPDATE`: `Ignored` | `erase_core` skips the advisory lock |
| A5 | 7.3, 13 | `erase_core` pending delete commits in the `Ok(None)` branch; principal erasure leaves pending alone | `conversation.rs` early return, `principal_erase.rs` |
| A6 | 4.3, 12, 17 | `on_task_complete` reads `"group"` (accepted) | `task/events.rs` mints with empty ref |
| A7 | 4.1, 16 | `is_empty` / `reads_principal_attributes` split; validation warning uses the latter | `principal_claims.rs`, `admin/validation.rs` |
| A8 | 5, 6, 7.2, 16 | `native_message_id` stored only if non-empty UTF-8 <= 256 bytes else NULL; bad retraction id ignored | `storable_native_identity`, index row limit |
| A9 | 6, 10.1, 16 | `summary_source` copies `retraction_epoch` | `turn/held.rs` struct literal |
| A10 | 1 | `TurnOrigin::not_direct()` | `schedule/mod.rs`, `task/delivery.rs` |
| A11 | 4.4 | Write site is `run_accepted`; `Accepted` fields | `channel/mod.rs` |
| A12 | 3 (D6), 5, 18 | Proto numbers 6 and 11 and migration 0063 are facts | `channel.proto`, migrations dir |
| A13 | 5 | `Inbound.native_message_id` comment rewrite | `channel.proto` |
| A14 | 6 | `native_identity` already exists beside the new argument | `conversation.rs` appenders |
| A15 | 6 | `TurnContext` literal sites listed | `channel/mod.rs`, `schedule`, `task/delivery.rs`, tests |
| A16 | 4.3 | Mint call sites and claim-free mints listed | `turn/`, `gateway/mcp.rs`, `task/sweep.rs` |
| A17 | 4.2 | Broker copy points, `names()` order, `non_exhaustive` | `broker/src/token.rs` |
| A18 | 14 | channel-device native id field, `register()` literal, other `Features` literals | `reference/channel-device/src/main.rs` |
| A19 | 14 | Conformance harness new arm, precedents | `conformance/channel/src/lib.rs` |
| A20 | 14 | capability-echo `claims_json` gains the claim | `reference/capability-echo/src/main.rs` |
| A21 | 15, 16 | Gate files and doc section anchors | `e2e/gate/*`, `gate_selection.rs`, guides |
| A22 | 7.3 | `sweep` and `SweepReport` locations | `task/sweep.rs` |
| A23 | 7.5, 10.1 | Reader locations; handle resolution needs no change | `conversation.rs`, `attachment_handle.rs` |
| A24 | 7.4, 10.3 | Group, output-bound and notice rows never targets; convergence bound unchanged | `task_group.rs`, `hook_notice` |
| A25 | 16 | Existing named tests verified; new tests from A1, A3, A4, A7, A8, A9 and erase-vs-retract added | `context_window.rs`, `attachments_turn.rs` |
| A26 | 4.4 | Kind recorded at `run_accepted`, before guards; a guard-refused first message still records it (controller sign-off) | plan ruling 5 |
| A27 | 7.2 | A retraction whose only matching user rows are already retracted is Ignored, with no pending row (a resend must not arm a future id reuse) | final review |

> **Amended 2026-11-08** (`docs/specs/2026-11-08-v2-retained-attachment-text.md`): text an `on_attachment` hook returns in `_meta["kubeclaw/retain"]`, for a capability whose `hook_config.retain` is true, IS now stored with the attachment (`message_attachment.retained`, migration `0065`) and returned by `kubeclaw/read_attachment`; where this document says hook-derived text is not kept, that now holds for injected text only.
