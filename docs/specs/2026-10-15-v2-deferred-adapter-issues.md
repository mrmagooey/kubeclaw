# KubeClaw v2 — the deferred adapter issues (forgejo #51 #52 #54 #59 #60 #64 #67)

STATUS: APPROVED — decided via auto-develop (decision log D1–D43); coherence review rounds 1 and 2 rejected (the
owner check was bypassable and non-atomic, the CANCEL owner check would have been an oracle, the erase removed the block it
required, session routing left Presence and mid-turn failover open, a RESTRICT foreign key broke the seed and ~15 cleanups),
round 3 approved with wording fixes (all folded in below), 2026-10-15.
Base: `v2` @ `9852c296`. Branch `feat/deferred-adapter-issues`.

Binding authority: `docs/channel-adapter-guide.md` (§7 routing, §8a `oidc_jwt`, §10 cancel, §14 redaction, §15 `History` and
deletion, §17 compatibility), `docs/specs/2026-10-14-v2-conversation-deletion.md` (the erase path this spec reuses),
`docs/specs/2026-10-05-v2-turn-control.md` (D8, amended by S3), `docs/specs/2026-10-06-v2-background-tasks.md` (task rows are
permanent, risk 185), `docs/specs/2026-09-27-v2-attachments.md`.

## 1. Context and request

The second round of forgejo issues (#51–#90) was fixed or documented on `v2` @ `32f6621a`; seven were deferred because each
needs a design decision, a wire change or a schema change (PROJECT-STATE §4 deferred list, header line 13). The request was
*"use auto-develop to deliver those in the order outlined"*:

1. **#51 + #52.** Conversations are keyed only on `(channel_instance_id, conversation_ref)`, so a second verified user who names
   another user's ref reads and extends that history (risk 280). #52's remainder: erase everything held for one principal, and let
   an operator erase and find a single conversation.
2. **#54, doc line.** The guide does not say web adapters are limited to one replica.
3. **#60.** `oidc_jwt` refuses CANCEL (`cancel_not_supported`); the issue asks for it to be honoured after verification.
4. **#59.** The reserved `Presence` (typing) frame is never sent.
5. **#64 + #67.** Attachment filenames; and telling an adapter that the stored copy of a consumed `/secret` message must go.
6. **#54, routing.** Replies go to the most recently attached session, not the session that sent the Inbound.

The sub-projects are delivered **in that order, each merged and pushed after its own gate**, so the user's order is also the
delivery order: S1 (#51 + #52), S2 (#54 doc), S3 (#60), S4 (#59), S5 (#64 + #67), S6 (#54 routing). One spec, one plan, six
sequential merges.

### 1.1 Cross-cutting decisions (binding)

| # | Decision |
|---|---|
| D1 | One spec with six parts, one plan, sequential implementation in the user's order, each part merged to `v2` and pushed to forgejo after its own gate. |
| D2 | All proto changes are additive (guide §17): `Presence.turn_id = 3`, `Features.presence = 8`, `AttachmentRef.name = 5`, `OutboundStart.inbound_consumed_secret = 7`, `OutboundEnd.inbound_consumed_secret = 7`. No renumbering, no removal. Behaviour changes are listed under CHANGELOG "Changed", not only "Added". |
| D3 | Every new refusal is a coded `OutboundStart` + `OutboundEnd` through the existing sink; admin routes use `AdminError` with field names. |
| D4 | The reference adapters are **test vehicles** (PROJECT-STATE risk 280, "foundations not features"): `channel-web` `POST /cancel`, the `channel-http` typing SSE event, and the `channel-http` stored-copy delete on a consumed secret. They are minimal, labelled in code and guide, and exist only so the e2e suite can observe coordinator behaviour. Production adapters are third-party. |
| D5 | Tests at three levels per sub-project (unit, integration, e2e through the cluster with `support::ensure_control_plane()`); where a level does not apply the plan says so. |

## 2. Delivery order and dependencies

```text
S1 #51+#52  ownership + erase  (migration 0045, admin plane)   -> S5 reuses its admission ordering (the owner check precedes /secret handling)
S2 #54 doc  guide §7 + INSTALL (text only)                      -> rewritten by S6
S3 #60      oidc_jwt CANCEL                                     -> uses S1's "owner check skipped for CANCEL" rule
S4 #59      Presence                                            -> S6 pins Presence to the originating session
S5 #64+#67  filename, inbound_consumed_secret                   -> S6 routes the flagged frames like any other
S6 #54      session pin                                         -> last, touches registry and sink
```

---

# Part S1 — conversations bound to a principal, and erasure (#51, #52)

## S1.1 Problem

- A conversation has no principal. `conversation` (migration 0005) is `id`, `channel_instance_id`, `conversation_ref`,
  `created_at`, unique on `(channel_instance_id, conversation_ref)`; the migration comment says the absence is by design.
  `message` has no principal either; the only per-sender trace is the adapter-asserted `message.native_identity` (migration 0043).
- `run_accepted` (`crates/coordinator/src/channel/mod.rs:1816`, call at `:1826`) calls
  `store::conversation::load_or_create_conversation` (`crates/store/src/conversation.rs:90`): `INSERT … ON CONFLICT DO NOTHING
  RETURNING id`, else `SELECT`. The turn's principal (`TurnContext.principal`) is used for RBAC and quota only.
  `History` (`channel/history.rs`) is scoped to the instance.
- For `oidc_jwt` (the web-chat case) the coordinator verifies the end user but never compares the user to the conversation:
  `verify_and_resolve_oidc_principal` (`channel/mod.rs:1926`) does not look at `conversation_ref`. A second verified user who
  names user A's ref reads A's history (via the model) and extends it. The reference `channel-web` documents that it does no
  ownership check (risk 280, "the coordinator-side owner binding is #51").
- Shared rooms (Matrix, IRC) are deliberately "everyone in the room" (risk 34) and send `conversation_kind` UNSPECIFIED; a rule
  that bound every conversation would refuse every second speaker.
- #52 remainder. Nothing deletes anything about a principal, and nothing lets an operator find or erase a single conversation:
  there is no `DELETE FROM "user"` path in the admin plane (the only one is the seed in
  `crates/coordinator/src/bin/kubeclaw-coordinator.rs:1602`), no `admin:conversations` grant, no conversation route
  (`admin/mod.rs` `router_routes`; `/admin/turns` lists and cancels turns only). INSTALL "Retention" and guide §15 say operator and
  principal erasure are not provided.

## S1.2 Task 0 — trace before any code (gate)

The erase list below is only as complete as the trace behind it. Task 0 runs **before any S1 code** and its result is recorded in
this section, whichever way it comes out (the spec is amended and the amendment is part of the S1 merge):

1. **Workspace volumes.** Find whether any per-principal data is kept on a volume or in a table keyed by principal (the tool
   workspace, `workspace_frame.rs`, `turn/workspace.rs`, migration 0003 `needs_workspace`). Result goes into the erased list or the
   retained list.
2. **Gateway delegation tokens (migration 0025).** Find what a delegation token stores (principal, expiry, secret material) and
   whether a disabled principal's live tokens keep working. Anything found is revoked by the erase or listed as retained.
3. **Admin sessions.** Round-2 review found sessions are `status_changed_at`-gated (stateless); Task 0 confirms that no
   per-principal session row exists. Embeddings (migration 0028) are `quota_bucket` only and cascade with the principal.
4. **Disabled-principal refusal on every scheme.** Verify, with a test per scheme, that a disabled linked principal is refused on
   `none`, `adapter_attested`, `matrix_event`, `signed_webhook` and `oidc_jwt` (for `oidc_jwt` it is refused:
   `channel/mod.rs:1973-1985`, "resolved principal is disabled"; the other four are verified in Task 0). The erase depends on it,
   because a new turn racing the erase would defeat it. **If any scheme lets a disabled linked principal through, S1 adds that
   refusal (a pre-existing gap fixed here, with tests) and the gap and fix are recorded below. If every scheme already refuses,
   that is recorded below too.**

**Task 0 result.** (Recorded by S1.0.) **Workspace volumes** - no per-principal data is kept: `needs_workspace` is a manifest flag;
the workspace is a per-Job `emptyDir` volume (`jobs/k8s.rs`) fed by `workspace_frame.rs` / `turn/workspace.rs` from the turn's own
attachments, with no table or persistent volume keyed by principal, so nothing is added to the erased list and the retained list
needs no workspace entry. **Delegation tokens** - signed and stateless (`keyring.mint_delegation`, claims `sub`/`via`/`mode`/
`turn_id`/`task_id`/`epoch`, no secret material); `token_epoch` exists only for SERVICE principals (migration 0025) and is not
consulted for human principals. Gateway admission (`gateway/mod.rs` `admit_session`) refuses a disabled principal for job-task
tokens (`principal_is_active`) and service tokens (status + epoch); a turn-mode token is admitted only while its turn is live
(`live_turns.is_live`) and the turn itself is refused at admission once the principal is disabled (below), so a disabled human's
token survives at most the in-flight turn's lifetime. No `token_epoch` bump is needed in the erase (S1.6 step 4 stays as written)
and no S1.4 item 10 entry is added for tokens; the in-flight-turn window is documented as retained-until-turn-end. **Admin
sessions** - confirmed stateless and `status_changed_at`-gated (`admin/mod.rs` ~799-814); no per-principal session row. Embeddings
(migration 0028) are `quota_bucket`-keyed only. **Disabled-principal refusal per scheme** (each pinned by a test with an
active-user control turn first, so the refusal is not vacuous) - none: pass, adapter_attested: pass, matrix_event: pass,
signed_webhook: pass, oidc_jwt: pass (`identity_invalid`). Mutation-verified, the refusal points are: `none`, `adapter_attested`,
`matrix_event` and `signed_webhook` rely **solely** on `run_turn_body`'s status check (`turn/mod.rs:1117-1122`, S3-T4; these
schemes resolve a disabled linked user to its principal and nothing earlier checks status), so disabling that one check makes all
four tests fail; `oidc_jwt` is refused earlier at admission (`channel/mod.rs:1979-1985`, wire code `identity_invalid`) and again
by the same `run_turn_body` check (with only the early check removed the turn is still refused, as `turn_error`; with both removed
it runs). There is no single universal chokepoint beyond `run_turn_body`, and no scheme-specific check upstream of it other than
oidc_jwt's. Every scheme already refuses, so **S1.10 is skipped**. The docs' erased and retained lists (S1.8) are
finalised from this result; they are never written as "everything".

## S1.3 Decisions

| # | Decision | Why |
|---|---|---|
| D6 | **Owner column.** Migration `0045_conversation_owner.sql` adds `conversation.owner_principal UUID NULL REFERENCES "user" ON DELETE CASCADE`, plus an index `conversation_owner_idx ON conversation (owner_principal) WHERE owner_principal IS NOT NULL` for the admin listing and the user erase. | The smallest change that closes #51. A participants table is the shared-room model (risk 34) and needs no list; a per-conversation adapter-declared policy moves the trust decision back to the adapter, which is what the issue complains about. |
| D7 | **Who gets an owner.** The owner is **set only when an `oidc_jwt` Inbound whose `conversation_kind` is not `GROUP` creates the conversation.** Every other creation (`none`, `adapter_attested`, `matrix_event`, `signed_webhook`, `GROUP`) leaves it NULL = shared, exactly as today. | Rooms are shared by nature; `none`/`adapter_attested` principals are adapter-asserted so binding adds little; `oidc_jwt` is the web-chat case #51 describes. A per-channel-type manifest knob is more surface than any reported need. |
| D8 | **Enforcement.** The check is made **whenever `owner_principal` is non-NULL**, whatever the Inbound's kind or scheme: any Inbound whose resolved principal differs from the owner is refused `conversation_not_owned` (Start + End, no turn, no message stored). A `GROUP` Inbound on an owned ref is refused; so is a `none` or `matrix_event` principal on an oidc-owned ref (an instance has one scheme, so that only arises after a scheme change or a bug; failing closed is correct, one test). The message text is the same whatever the reason and does not say who owns it. | A kind-keyed check would let a `GROUP` Inbound bypass it. Silently forking a conversation per user would make a ref mean different things per user and confuse `History` and `DeleteConversation`. The refusal reveals only that the ref is taken, which an adapter-chosen ref already implies. |
| D9 | **Atomicity.** New store function `kubeclaw_store::conversation::claim_or_load(pool, instance, ref, principal: Uuid, claim: bool) -> anyhow::Result<Claimed>` with `Claimed = Owned(ConversationRow) \| NotOwned`. One transaction: `INSERT … ON CONFLICT DO NOTHING RETURNING` with `owner_principal = principal` when `claim`, else NULL; if no row came back, `SELECT … FOR SHARE`; then compare. **It sets the owner only on insert and never writes the owner of an existing row.** `principal` is the Inbound's resolved principal and `claim` is true only for an `oidc_jwt`, non-`GROUP` Inbound; `claim = false` never claims, but a non-NULL owner that differs from `principal` still yields `NotOwned` (controller ruling G1: one `Option<Uuid>` could not carry both facts). Admission does a read-only fast-path check; `run_accepted` (replacing the `load_or_create_conversation` call at `:1826`) calls `claim_or_load` and on `NotOwned` ends the turn with `conversation_not_owned` before any message is stored. | The admission check and creation are separate steps; two principals racing a new ref would both pass admission and the loser would run on the winner's conversation. Enforcing in the store call makes exactly one of them the owner. |
| D10 | **Order in admission.** The owner check runs immediately after `verify_inbound` (`channel/mod.rs:1114`) and **before** `dedupe_key` (`:1129`), `record_seen`, LINK/YES interception, `/secret` interception, `dm_only` and any Redact. A refused message is **not** recorded as seen (a later legitimate retry with the same key is not a duplicate), carries no `inbound_consumed_secret` (S5) and triggers no Redact. | Otherwise a non-owner's `/secret` or LINK code on someone else's ref would be consumed or redacted, or burn an idempotency key. |
| D11 | **CANCEL is exempt.** The owner check is **skipped for `control == CANCEL`**. A CANCEL whose sender is not the owner answers `nothing_to_cancel`, exactly as a stranger's cancel does today: the existing `TurnControl::cancel_for_owner` (`turn/control.rs:554`) only cancels turns the sender owns. The CANCEL path uses the non-creating `load_conversation` (`conversation.rs:127`), never `claim_or_load`. | The guide promises a cancel by a non-owner is indistinguishable from "nothing to cancel"; `conversation_not_owned` on CANCEL would be an oracle for "this ref is owned and has a turn". A CANCEL must also never create a conversation. |
| D12 | **Legacy conversations.** Conversations that exist at upgrade have a NULL owner and **stay shared**; the first `oidc_jwt` turn on one does **not** claim it. Ownership protects conversations created after the upgrade, and the docs and risk text say so plainly. The operator remedy is `GET /admin/conversations?owner=none` (CLI `conversation ls --unowned`) and `PUT /admin/conversations/:id/owner` (CLI `conversation set-owner`) to bind a legacy conversation. | No principal was ever stored, so a backfill would guess from adapter-asserted text; refusing until claimed breaks live chats at upgrade; claim-on-first-use would let an attacker claim a victim's legacy conversation. |
| D13 | **Behaviour-breaking default.** An `oidc_jwt` adapter that hosts rooms and sends `conversation_kind` UNSPECIFIED now gets 1:1 ownership on its new conversations. It must send `GROUP` for rooms. Listed under CHANGELOG "Changed", guide §8a and an upgrade note. All reference adapters send 0; `channel-web` is 1:1, so it binds. | Opt-in would leave the issue's reporter unprotected by default. |
| D14 | **`History` and `DeleteConversation` stay adapter-scoped** (authenticated by the channel credential; no end user is in those calls). The adapter's duty to check its own users on them is documented in guide §8a; neither rpc gains an owner field. | The coordinator only knows the end user on Inbound. |
| D15 | **Foreign key is `ON DELETE CASCADE`.** Deleting a user row deletes the conversations they own, matching every other per-user table (`schedule`, `task`, `quota_bucket`, `identity`, …). Their messages, summaries and attachment links go with them, `task.conversation_id` becomes NULL through the existing FK and trigger, and orphaned blobs are reclaimed by the existing unreferenced-blob sweep. The supported erase path never deletes the user row (D17), so the cascade only fires on a manual, test or seed delete (`kubeclaw-coordinator seed-e2e-fixture` deletes the user before the channel instance; `RESTRICT` would break it and ~15 test and e2e cleanups). INSTALL says that **a manual user-row delete bypasses the erase path of #50**: no turn-slot or in-flight turn cancel, and the blobs are reclaimed by the sweep rather than in the same transaction. | Consistency with the existing per-user tables, and no seed or test reordering. |
| D16 | **`set-owner` semantics.** `PUT /admin/conversations/:id/owner {"username"}` sets an owner **only on a NULL-owner conversation** (409 `conversation_already_owned` otherwise); 404 for an unknown conversation or user; refuses ANONYMOUS and service principals, and any conversation whose channel instance's verification is not `oidc_jwt` (422 `owner_not_allowed`, field `id`; ownership must never bind where it would lock out every sender in a room); needs `admin:conversations` Admin; audited with the old (NULL) and new owner. No transfer between owners. | The legacy remedy only; transfer is unreported scope. |
| D17 | **Principal erase keeps the account as a disabled tombstone.** `POST /admin/users/:username/erase` erases data, not the account. The user row stays (status `disabled`; `email` and `password_hash` cleared) and the `identity` rows stay, so a re-login resolves to the disabled tombstone and is refused rather than re-provisioned (`resolve_or_provision_oidc` would otherwise re-provision a deleted `oidc_jwt` user and silently remove the block). Account deletion itself is out of scope and has no supported route; deleting the tombstone row by hand allows re-provisioning and cascades per D15. | The issue asked for data erasure; deleting the row would remove the block the disable-first rule exists to create. |
| D18 | **Preconditions and refusals.** The target must already be `disabled` (409 `user_not_disabled`); the route refuses self-erase, the ANONYMOUS principal and service principals, and targets that dominate the actor (the A10 guard `escalation::not_dominated`, 403 `escalation_refused`, as `set_user_status_route` does in `admin/user_routes.rs:198`); 404 for an unknown user. Needs `admin:users` Admin. | Erasure is a deliberate two-step action (disable, then erase), and disabling stops new turns racing it. |
| D19 | **Shared-room content.** `message.native_identity` values that equal one of the user's `identity.subject` values for that channel are set NULL. The messages themselves stay (room content belongs to the room, risk 34; no principal link exists). `authz_audit` rows stay (they hold a UUID; the security record outlives the user). | The native-identity label is the one per-person trace in a shared transcript that can be removed safely; deleting audit rows would destroy the evidence an erasure needs. |
| D20 | **Operator conversation routes.** `GET /admin/conversations` (filters `instance`, `owner=<username>\|none`, `ref`; keyset paging) and `DELETE /admin/conversations/:id`, which reuses `conversation::erase` behind the same slot-acquire loop as `DeleteConversation`. New grant resource `admin:conversations` (Read for list, Admin for delete and set-owner). | Operators need to find a conversation by user before erasing it; reusing the #50 erase keeps one erase implementation. |
| D21 | **Cancelling the target's work.** New `TurnControl::cancel_principal(principal, Canceller::Admin(actor)) -> Vec<String>` cancels the running **and queued** turns of that principal on every slot. It is in-memory and complete because the coordinator is a single replica (risk 169). The erase also cancels the principal's running tasks. | Disabling does not stop in-flight work; erase must not race it. |
| D44 | **Originated turns never create a conversation.** Schedule fires and task deliveries load their conversation with the non-creating `load_conversation` (`schedule/mod.rs:485`) or the task row's `conversation_id`; they must never recreate an erased owned ref as a shared conversation. `run_accepted` is the only production caller that creates a conversation, through `claim_or_load`; a guard test pins that no other production code calls `load_or_create_conversation` (controller ruling G4). | An erased ref must not reappear NULL-owner. |

## S1.4 Behaviour and wire

**Refusal.** Code `conversation_not_owned`, message `this conversation belongs to another user` (fixed text, never the owner).
Added to the guide §3 error-code list. The set is open (risk 279), so no proto change.

**Admission order for an Inbound** (final, `prepare` in `channel/mod.rs:1085`):

```text
control decode -> limit_refusal -> cancel_covered (pre-verify; S3) -> verify_inbound
  -> [owner fast-path check; skipped for CANCEL]            <- new
  -> dedupe_key / record_seen -> LINK/YES -> /secret -> dm_only -> CANCEL admit | message admit
run_accepted -> claim_or_load (atomic; authoritative)        <- replaces load_or_create_conversation
```

**Migration** `crates/store/migrations/0045_conversation_owner.sql`: the column and index of D6. No data change: every existing
row is NULL (legacy, shared).

**Admin API** (`docs/ADMIN-API.md` gains a "Conversations" section; routes in a new `admin/conversation_routes.rs` mirroring
`user_routes.rs`; pagination via `admin/pagination.rs` `Page<T>`/`PageQuery`, cursor over `(created_at, id)`):

| Route | Grant | Body / result |
|---|---|---|
| `GET /admin/conversations?instance=&owner=<username>\|none&ref=&limit=&cursor=` | `admin:conversations` Read | `Page<{id, instance, ref, owner (username or null), created_at}>`; `owner=none` lists NULL-owner conversations; unknown `owner` username → empty page. The `ref` is returned because the operator needs it to find a conversation; it is admin-only. |
| `DELETE /admin/conversations/:id` | `admin:conversations` Admin | `204`; 404 unknown id; 409 `conversation_busy` if the slot cannot be taken in 10 s. Erases through `conversation::erase_by_id` (the #50 transaction, looked up by id), canceller `Admin(actor)`. |
| `PUT /admin/conversations/:id/owner` | `admin:conversations` Admin | body `{"username": "…"}`; `204`; 409 `conversation_already_owned`; 404; 422 `owner_not_allowed` for ANONYMOUS, a service principal or any non-active user (disabled, erased tombstone), or (field `id`) a conversation whose channel instance does not verify with `oidc_jwt`. |
| `POST /admin/users/:username/erase` | `admin:users` Admin | `200 {conversations_erased, native_identity_scrubbed, schedules_removed, tasks_scrubbed, services_removed, secrets_removed, role_bindings_removed}`; 409 `user_not_disabled`; 409 on self; 403 `escalation_refused`; 404. |

`check_admin_resource` (`admin/grants.rs:30`) accepts `admin:conversations`; migration 0039 named the existing grants, and the
new resource needs no migration because grants are validated in code.

**Principal erase procedure** (`POST /admin/users/:username/erase`, idempotent: re-running on a disabled tombstone finishes
whatever is left):

1. Preconditions (D18).
2. `TurnControl::cancel_principal` (D21) and cancel the principal's `running` tasks (`cancelled_by` `system:principal_erased`).
3. For each conversation with `owner_principal = user`: the #50 erase transaction, behind the slot-acquire loop, canceller
   `Admin(actor)`. Each is its own transaction; a failure leaves the rest to a re-run.
4. Delete the principal's schedules, API keys (`admin_api_key`), link codes, quota buckets, group memberships (explicit, because
   the user row is kept and the foreign-key cascades do not fire), and `role_binding` rows (`subject_kind = 'user'`; no FK).
5. Scrub task content (`description`, `result_preview`, `result_content`, `conversation_ref`) exactly as the #50 erase does;
   **task rows are kept** (permanent, risk 185: `(capability, external_id)` uniqueness must outlive the task).
6. Delete the principal's per-user `service` and `secret_meta` rows (no FK) and the secret **values** in the backend through the
   existing lifecycle functions (`secrets/lifecycle.rs`, `user_services.rs`).
7. Null `message.native_identity` per D19.
8. Clear `email` and `password_hash`; keep `status = 'disabled'`.
9. One `authz_audit` row: verb `admin`, resource `user:<uuid>`, reason with counts, `via` the admin's channel; never the username's
   personal data beyond the UUID.
10. Any item from Task 0 (workspace data, delegation tokens) is appended here.

**CLI** (`crates/coordinator/src/bin/kubeclaw-admin.rs`, thin HTTP client): `conversation ls [--instance] [--owner USER]
[--unowned] [--ref] [--limit]`, `conversation rm <id>`, `conversation set-owner <id> <username>`, `user erase <username>`.
`--unowned` is `owner=none`. Errors via `rbac_error_message`.

## S1.5 What is erased and what is retained (closed lists)

**Erased by `user erase`:** every conversation the user owns (transcript, summaries, attachment links, blobs nobody else
references, conversation-derived text on tasks and schedules, surviving copies of the ref — the #50 inventory); the user's
schedules; the content of the user's tasks (rows kept as shells); API keys; link codes; quota buckets; group memberships; role
bindings; per-user services, secret metadata and secret values; `email` and `password_hash`; `message.native_identity` labels
that match the user's linked identities; plus whatever Task 0 adds.

**Retained, by design, and stated as such in INSTALL and PROJECT-STATE:** `authz_audit` rows (a UUID; the security record);
messages in **shared-room** conversations (room content, risk 34); messages in **NULL-owner** conversations of the user
(legacy conversations and non-`oidc_jwt` schemes — only the `native_identity` label is scrubbed there; the operator can erase or
bind them with `conversation ls --unowned`); the `identity` rows and the username (they are what keeps the erased person from
being re-provisioned on next sign-in); task shells; anything Task 0 lists. There is no supported purge of the tombstone.
Never described as "everything".

## S1.6 Error handling

- Every owner refusal is a coded Start + End (D3); no message is stored and the idempotency key is not consumed (D10).
- `claim_or_load` store errors → the existing `internal` turn error; no partial row.
- Erase operations are transactional per conversation; the user erase is resumable (step order is safe to repeat).
- Admin routes: 404 unknown conversation/user, 409 `user_not_disabled` / `conversation_already_owned` / `conversation_busy`,
  403 `escalation_refused`, 422 for refused targets; the `AdminError` field is `username` or `id`.

## S1.7 Tests

- **Unit.** `claim_or_load` decision (insert sets owner only for `Some`; existing row never rewritten; mismatch → `NotOwned`;
  `None` claimant vs an owner → `NotOwned`); `cancel_principal` (running + queued across keys, others untouched); `Canceller`
  audit text; admission order (refused message is not `record_seen`'d; CANCEL exempt); admin filters and cursor.
- **Store integration** (`kubeclaw_test_support::fresh_db_with`): migration 0045 shape; race of two principals on one new ref →
  exactly one owns it, the loser gets `NotOwned`, none of the loser's messages stored; legacy NULL-owner row stays shared and is not
  claimed; cascade (deleting an owner user row deletes the conversation, messages, summaries; `task.conversation_id` NULL; blob
  swept); `set_owner` only on NULL; the erase-by-id path; user erase on a populated principal (each item of the erased list gone,
  each retained item present, tombstone `disabled`, audit row, idempotent re-run).
- **Coordinator integration** (`crates/coordinator/tests`): `oidc_jwt` second principal on an owned ref → `conversation_not_owned`;
  `GROUP` and `none`/`matrix` principals on an owned ref → refused (the scheme-change case, one test); non-owner `/secret` on an
  owned ref → `conversation_not_owned`, secret not stored, no Redact, no flag, owner's retry with the same key proceeds; non-owner
  CANCEL with a running turn → `nothing_to_cancel` and the turn is unaffected; CANCEL never creates a conversation; a disabled
  principal is refused on every scheme (Task 0 item 4); admin list/delete/set-owner including the grant checks.
- **End to end** (`e2e/tests`, `ensure_control_plane()`, `--test-threads=1`): a second oidc principal is simulated by rebinding the owner through Postgres (Dex issues one identity; the two-user cases are integration-level) — refusal;
  `conversation ls --unowned`, `set-owner`, `conversation rm`; disable → `user erase` → re-login refused, owned conversation
  gone, `History` NOT_FOUND. `seed-e2e-fixture` re-run for a user that owns a conversation succeeds (D15).
- **Docs gates.** Guide §3/§8a/§15, INSTALL, ADMIN-API and PROJECT-STATE below.

## S1.8 Docs

- **Guide §8a** (`## 8a. oidc_jwt channels`, line 404): new "Conversation ownership" paragraph — the rule (D7, D8), `GROUP` for rooms
  (D13), legacy shared conversations (D12), `History`/`DeleteConversation` duty (D14). §3 error-code list gains
  `conversation_not_owned`. §15 (Retention paragraph, "Deleting a conversation"): operator and principal erasure now exist; point
  at INSTALL.
- **INSTALL "Retention"** (line 1188): rewrite — remove "operator-initiated erasure … is not provided; neither is principal-level
  erasure"; document the four routes and the CLI, the closed erased/retained lists (S1.5), the tombstone, the legacy-conversation
  remedy, and the CASCADE note (D15: a manual user-row delete bypasses the #50 erase path — no slot/turn cancel, blobs reclaimed
  by the sweep).
- **ADMIN-API.md**: "Conversations" section (routes above), `user erase` under Users, the `admin:conversations` grant.
- **PROJECT-STATE**: risk **280** narrowed (the coordinator now enforces ownership for `oidc_jwt` conversations created after
  the upgrade; `channel-web` itself remains a vehicle); header line 13 and the §4 deferred list drop #51/#52; new risks **281**
  (legacy NULL-owner conversations stay shared; ownership is for new conversations only), **282** (shared-room content and
  NULL-owner messages survive a principal erase; only the `native_identity` label is scrubbed), **283** (audit rows, identity rows,
  the username and task shells are retained; no supported tombstone purge; manual user delete cascades and bypasses the erase
  path), **284** (`cancel_principal` and the slot loop are in-memory, single-replica, risk 169; and whatever Task 0 finds).
- **CHANGELOG** `[Unreleased]`: **Added** — `conversation_not_owned` refusal code, admin routes, `admin:conversations` grant,
  CLI. **Changed** — an `oidc_jwt` adapter that sends `conversation_kind` UNSPECIFIED for rooms now gets owned conversations and
  must send `GROUP`.

## S1.9 Residual risks

Legacy conversations unprotected (D12); tombstone personal data retained (D17); room content retained (D19); a user-row delete
by hand cascades without the erase path (D15); `native_identity` is adapter-asserted, so the scrub matches by equality with linked
subjects only; `claim_or_load` takes a row lock per Inbound (cost: one indexed statement, replacing the existing one).

---

# Part S2 — the #54 doc line

## S2.1 Problem

Guide §7 "Multiple sessions and routing" (`docs/channel-adapter-guide.md:374`) says replies go to the most recently attached
session, and nothing tells adapter authors the consequence: a stateful adapter (for example one holding browser SSE
connections) with several replicas receives every reply on one replica. INSTALL has no statement about adapter replicas (its
`replicas: 1` at `docs/INSTALL.md:907` is only an example Deployment). `reference/channel-web` documents single-replica only in
its own module docs. Routing is per instance in `channel/registry.rs` (`route` at `:548` sends through `state.sender`, the most
recent attach; `promote` at `:210`; `attach` at `:252`).

## S2.2 Decisions

| # | Decision | Why |
|---|---|---|
| D22 | Guide §7 and INSTALL's adapter-deployment text **describe the routing rule and its consequence**: replies go to one session per instance (the latest); a stateful adapter must run one replica, or fan replies out itself (the session that receives a frame republishes it to the replica holding the user's connection); rolling updates move in-flight replies to the newest session. Not just "run one replica". | Accurate today, and S6 rewrites the same paragraph, so S2 must be correct for the release that ships between them. |

No code, no wire change, no tests beyond the docs gate (a grep test already guards guide anchors; the plan adds the new text to
it if one exists). Unit, integration and e2e levels do not apply to a text-only change; stated here rather than skipped.

---

# Part S3 — CANCEL on `oidc_jwt` (#60)

## S3.1 Problem

`cancel_covered` (`channel/mod.rs:1032`) is an exhaustive match that is true only for `none` and `adapter_attested`; `prepare`
refuses every other scheme **before** `verify_inbound` (`:1111`, `cancel_not_supported`, "from the scheme alone … so the refusal
is identical for every caller and cannot be used to probe turns"). The recorded rationale (turn-control spec D8, §7; risk 170;
guide §10 table) is that a captured signed message must not be replayable as a cancel with `control` flipped. For `oidc_jwt`
that rationale does not hold: the ID token proves identity only and is presented fresh on **every** Inbound (no per-session
binding, verified at `auth/oidc.rs` with a 60 s leeway), so a captured token can already send arbitrary messages until it expires.
A replayed CANCEL can only cancel that same principal's own running or queued turn (`cancel_for_owner`, `turn/control.rs:554`),
which is strictly weaker, and a fresh idempotency key is already required per cancel.

## S3.2 Decisions

| # | Decision | Why |
|---|---|---|
| D23 | **Only `oidc_jwt` honours CANCEL.** `matrix_event` and `signed_webhook` keep refusing with `cancel_not_supported`; their per-scheme bindings (a `cancel_pointer` guard, a Matrix command event) stay as written in the turn-control spec §7 and §11. | The issue is about oidc; the other payloads bind specific events and no need was reported. |
| D24 | **Admission.** `cancel_covered(scheme)` stays a **pre-verify** refusal for the schemes that still refuse (they cannot probe turns). For `oidc_jwt` it returns true, so an oidc CANCEL runs the **full** `verify_inbound` (expired → `identity_expired`, invalid → `identity_invalid`, disabled account → `identity_invalid`) and only then the cancel admission (`Admit::Cancel`, `:1198`) with the verified principal as `Owner`. `dm_only` and the idempotency record (`record_seen` before applying, replay → `nothing_to_cancel`) apply as for any CANCEL. The owner-binding check of S1 is skipped for CANCEL (D11). | Keeps the no-oracle property for refused schemes and gives oidc the same verification as a message. |
| D25 | **Recorded decision amended, dated.** Turn-control spec D8 and §7 (the `oidc_jwt` row of the per-scheme table, line 344) gain an "Amended 2026-10-15 (deferred adapter issues S3)" note; risk 170 is narrowed ("CANCEL is refused on `matrix_event` and `signed_webhook`; honoured on `oidc_jwt` after full verification, owner-scoped"). | The original rationale is wrong for a scheme whose token can already send messages. |
| D26 | **Vehicle.** `reference/channel-web` gains a minimal `POST /cancel` (fresh idempotency key, same code shape as `channel-http`'s `/cancel` at `reference/channel-http/src/main.rs:174`) **so the e2e suite can drive the path**. Labelled a test vehicle (D4). | The only oidc reference adapter has no cancel endpoint. |

## S3.3 Tests

- **Unit.** `cancel_covered` table (`none`, `adapter_attested`, `oidc_jwt` true; `matrix_event`, `signed_webhook` false — the loop
  at `mod.rs:2698-2719` changes accordingly); an oidc CANCEL with an expired/invalid/disabled identity is refused with the same
  codes as a message; the refused schemes still refuse before any verifier call.
- **Integration** (in-process gRPC): oidc CANCEL by the owner of a running turn cancels it; by another principal →
  `nothing_to_cancel`, turn unaffected; replay of the same key → `nothing_to_cancel`; a CANCEL on an owned conversation by a
  non-owner never returns `conversation_not_owned` and never creates a conversation (S1, D11); `matrix_event` and `signed_webhook`
  CANCEL still `cancel_not_supported`.
- **End to end:** an oidc turn through `channel-web`, `POST /cancel` → the turn ends `turn_cancelled`.

## S3.4 Docs

Guide checklist (lines 49-51 "Do not offer cancel on a verified channel"), §8 intro (`:394`), §8a (`:451` "No cancel"), §10 "Where
it works" table (`:626-631`) and advice (`:636-641`) rewritten; turn-control spec D8/§7 amendment; PROJECT-STATE row for G5a and
risk 170; INSTALL "Operating turn control (G5a)". CHANGELOG **Changed**: `oidc_jwt` CANCEL is now honoured (was
`cancel_not_supported`).

## S3.5 Residual risks

A captured, unexpired ID token can cancel the victim's own running turn (and could already send messages); window is `exp` plus
60 s. No `jti` replay cache exists (unchanged).

---

# Part S4 — Presence (#59)

## S4.1 Problem

`Presence { conversation_ref = 1; typing = 2 }` (`channel.proto:254`) is marked RESERVED and never sent; nothing in
`crates/coordinator` emits it, and the guide (`:104-105`, `:177-181`) says ignoring it is correct. Adapters cannot show a typing
indicator while a turn is queued behind a long LLM call or a slow tool. A fuller status frame (tool names, phases) is the later
half of the issue and is **not** part of this spec.

## S4.2 Decisions

| # | Decision | Why |
|---|---|---|
| D27 | **Semantics.** `typing = true` when the turn starts running, refreshed every **5 s** while it runs, and `typing = false` once when the turn ends, **before** `OutboundEnd`. `Presence` gains `string turn_id = 3` (additive). A status frame (progress, tool names) is deferred: it needs the sensitivity rules. | Platform typing indicators expire after about 5–10 s; an explicit false lets SSE UIs clear the indicator before End arrives. |
| D28 | **Gating and delivery.** Sent only when the adapter declared the new **`Features.presence = 8`**; **live-only, never buffered** (modelled on `route_redact`, `registry.rs:528`, and gated like `redaction_declared`, `sink.rs:100`): a stale typing frame replayed after reconnect would be wrong. A new default-no-op `OutboundSink::send_presence` (in `turn/mod.rs` next to `send_start` `:82`/`send_end` `:92`) means test sinks need no change. | No stream of frames to adapters that ignore them; matches how `redaction` is gated. |
| D29 | **No leaked refresher; `typing=false` on every exit.** The refresh runs as a task owned by a **drop guard** in `run_turn_body` (`turn/mod.rs:1071`); every exit — complete, error, cancel, abort, panic — stops it and sends `typing=false` once (live, best effort). | Otherwise a cancelled or failed turn leaves a stuck indicator, or the refresh outlives the turn. |
| D30 | **Failover caveat for adapters.** A `typing=false` can be lost (failover, disconnect). The guide tells adapters to **expire a typing indicator locally** (suggested: about 10 s without a refresh). Under S6, `Presence` follows the turn's pinned session. | Stale typing on a new replica after failover. |

## S4.3 Wire and behaviour

```proto
message Features { …; bool redaction = 7; bool presence = 8; }   // additive; echoed in Registered.effective_features
message Presence { string conversation_ref = 1; bool typing = 2; string turn_id = 3; }   // comment no longer "RESERVED"
```

A turn queued behind another gets no `typing=true` until it runs (Start is emitted at accept time and "is not a running signal",
guide `:150`). A turn that never runs (denied, refused) emits no Presence. `typing=false` is sent before `OutboundEnd` and before
a cancel's End.

**Vehicle:** `reference/channel-http` surfaces the frame as an SSE `typing` event (`{"conversation","typing":bool}`) and declares
`presence`, **solely so e2e can observe it** (D4). The other reference adapters keep ignoring it through their wildcard arms and
declare nothing.

## S4.4 Tests

- **Unit.** Gating (undeclared → nothing sent); refresh cadence (paused-clock test: true at start, refresh at 5 s, 10 s);
  `typing=false` exactly once on each exit path (complete, error, cancel, abort, panic) and the refresher is stopped; frame never
  buffered or replayed; proto roundtrip for `Presence.turn_id` and `Features.presence`.
- **Integration.** In-process session with `presence` declared receives true → false → End in order; undeclared receives none;
  a queued turn emits nothing until it runs.
- **End to end:** a `channel-http` stream shows the `typing` event before the reply and `typing:false` before End.

## S4.5 Docs

Guide: §2 Features list, §3 frames (Presence no longer reserved), `:104-105` and `:177-181` rewritten, the local-expiry advice;
PROJECT-STATE (reserved-frame mentions). CHANGELOG **Added**: `Presence.turn_id`, `Features.presence`, the Presence semantics.

## S4.6 Residual risks

Lost `typing=false` (D30); a typing frame is not an assurance the turn will succeed.

---

# Part S5 — attachment filenames and secret-consumption signal (#64, #67)

One proto revision (all additive, D2).

## S5.1 Problem — #64

`AttachmentRef` has `uri=1, mime=2, size=3, sha256=4` (`channel.proto:68`); no filename travels in either direction. Blobs are
content-addressed and shared (`blob` PK `(channel_instance_id, sha256)`, migration 0021), so a name cannot live on the blob.
`POST /v1/blobs` (`crates/coordinator/src/blob.rs`, `MAX_ATTACHMENT_BYTES` at `:24`) reads no name. The message JSON block
`{"type":"kubeclaw_attachment","sha256","mime","size"}` (`turn/mod.rs:1271`) already carries per-reference metadata and is what
`History` reads (`channel/history.rs:69` `attachments_of`). The model sees `[attachment: <mime>, <size> bytes]` *(amended by docs/specs/2026-10-28-v2-attachment-handles.md: now `[attachment att_...: ...]`)*
(`turn/context.rs:496`, `turn/rich.rs:37-40`). Outbound `AttachmentRef`s are built at `turn/mod.rs:200` without a name; MCP
blocks carry `resource.uri` and `resource_link.name` (`turn/rich.rs`, `link_title` at `:398`).

## S5.2 Problem — #67

`Redact` is live-only and never buffered (`registry.rs:526-546`; replaying it after a reconnect could delete a re-sent legitimate
message), and the adapter-to-coordinator side has no ack, so an adapter that restarts or was disconnected never learns that the
stored copy of a consumed `/secret` message must go. The consumption is known **before** `OutboundStart`: the `Admit::Secret`
branch (`channel/mod.rs:1546`) decides it ahead of the reply; `Start` already echoes the Inbound's `idempotency_key` and
`native_message_id` (`StartMeta::reply`, `sink.rs`), and both Start and End are buffered and replayed (`MAX_PENDING_PER_INSTANCE =
256`, keyed `(turn_id, start|end)`).

## S5.3 Decisions

| # | Decision | Why |
|---|---|---|
| D31 | **Name storage.** Optional `AttachmentRef.name = 5`, stored as an optional `"name"` key in the `kubeclaw_attachment` block of the message JSON (no migration); read by `History`'s `attachments_of`, by the model placeholder, and by the outbound builder. | `blob` is shared (a name there would be wrong); the message block already holds per-reference mime/size; a `message_attachment` column adds a migration for no gain. |
| D32 | **One sanitiser, inbound and outbound.** The coordinator sanitises a name on Inbound and on every tool-produced outbound name: take the last path segment (split on `/` and `\`), drop control and format characters (bidi, zero-width; the `is_format_char` family used by `link_title`), normalise to NFC, trim, cap at 200 chars, empty after cleaning → **no name**. The guide still tells adapters to sanitise again before using a name on disk. Tests include `../../etc/passwd`, `C:\x\y.txt`, bidi/zero-width, control characters and a 500-char name. | Defence in depth; the outbound name is tool-controlled and must be treated identically. |
| D33 | **Model view.** `[attachment: <name>, <mime>, <size> bytes]` when a name exists, unchanged otherwise. *(Amended by docs/specs/2026-10-28-v2-attachment-handles.md: the label now carries a handle, `[attachment att_...: <name>, <mime>, <size> bytes]`.)* | The model can refer to the file by name. |
| D34 | **Outbound names.** Set from the MCP content block when a tool produces a file (`resource.uri` basename, `resource_link.name`), then sanitised (D32). | Outbound files are where adapters most need a name (download links); the data is already parsed. |
| D35 | **Secret-consumption signal.** New `bool inbound_consumed_secret = 7` on **`OutboundStart` and `OutboundEnd`**, set for the reply to a consumed `/secret` Inbound. Both are buffered and replayed, and the End copy covers a Start that fell out of the 256-frame buffer. `Redact` is unchanged (live, best effort, platform-side deletion). | A Redact ack or buffered Redact reintroduces the replay hazard the registry comment warns about; Start/End are already buffered, keyed and correlated to the Inbound by idempotency key. The End carries no idempotency key, so an adapter (restarted, or multi-replica) that only sees the End can identify the stored message by conversation and arrival order only, and deletes by that (controller ruling G2). |
| D36 | **What sets the flag.** Every `/secret` Inbound the coordinator intercepts: the stored-copy of that message holds the attempted secret whether the store succeeded, was refused (`secret_refused`) or the install is unconfigured. A refused message (S1 `conversation_not_owned`) carries no flag. (Amended 2026-10-15, final review: duplicates of a /secret message are flagged too: interception is decided before dedupe, and an adapter that retried after a lost reply has re-stored the text.) The owner check precedes the `/secret` interception (S1 D10), so a non-owner's `/secret` is never intercepted and never flagged. | The flag means "the adapter's stored copy holds a secret attempt; delete it". |
| D37 | **Vehicle.** `reference/channel-http` deletes its stored copy of the Inbound when it sees the flag on Start or End (it keeps an in-process reply cache, guide `:264`), **so the e2e suite can observe it** (D4). | The adapter-side half of the contract needs one implementation to test against. |

## S5.4 Wire

```proto
message AttachmentRef { string uri = 1; string mime = 2; uint64 size = 3; string sha256 = 4; string name = 5; }  // optional; sanitised; may be empty
message OutboundStart { …; bool queued = 6; bool inbound_consumed_secret = 7; }
message OutboundEnd   { …; string conversation_ref = 6; bool inbound_consumed_secret = 7; }
```

The Inbound's `name` is advisory: the coordinator re-reads size/mime from the stored blob row as today (`turn/mod.rs:1157-1185`)
and never trusts the wire name. Every literal that constructs `AttachmentRef` with all four fields must add the fifth:
`turn/mod.rs:200`, `channel/history.rs:78`, `channel/sink.rs` tests (`:515`), the conformance harness `rich_extras_for`, and the
reference adapters (compile fixes; the plan enumerates them). `HistoryMessage.attachments` carries the name.

## S5.5 Tests

- **Unit.** Sanitiser table (D32 cases); JSON block roundtrip with and without `name`; `attachments_of` reads `name`; placeholder
  text; flag set on every intercepted `/secret` (consumed, `secret_refused`, unconfigured) and not on a duplicate delivery or an owner refusal; proto roundtrips and unknown-field
  tolerance.
- **Integration.** Inbound with a hostile name is stored sanitised and `History` shows it; an outbound tool file gets a sanitised
  name through `OutboundEnd`; a consumed `/secret` yields `inbound_consumed_secret` on Start and on End, replayed after
  reconnect, and the End carries it when the Start was evicted from the buffer; non-owner `/secret` (S1) carries no flag.
- **End to end:** upload with a name → `/history` shows it; `/secret` through `channel-http` → the stored copy is gone (also after
  an adapter restart with replayed frames).

## S5.6 Docs

Guide §4/§5 (names, "attachment refs carry no trusted name" becomes "names are sanitised by the coordinator; sanitise again"),
§14 (the flag), §15 History. CHANGELOG **Added**: `AttachmentRef.name`, `inbound_consumed_secret` on Start and End.

## S5.7 Residual risks

Platforms may keep the secret message regardless (risk 251, unchanged); the flag is lost if both Start and End fell out of the
256-frame buffer or the coordinator restarted (in-memory, risk 169); a sanitised name can still be misleading to the user
(adapters decide display).

---

# Part S6 — replies to the originating session (#54)

## S6.1 Problem

Routing is per instance: `registry.rs` `route` (`:548`) always sends through `state.sender`, the most recently attached session;
`attach` (`:252`) makes a new session current while earlier ones stay live and keep handling Inbounds; `promote` (`:210`)
picks the most recent survivor on end. An `Inbound` arrives on a session's own stream, but `Origin` carries only `instance_id`,
`verified_hash` (shared by all replicas with the same credential) and `secret_chat`, and `bind_turn` (`sink.rs:133`) records
`turn_id → instance_id` only. So a reply to a question asked on replica A is delivered to replica B if B attached later — the case
#54 reports, and the reason S2 had to document a one-replica limit.

## S6.2 Decisions

| # | Decision | Why |
|---|---|---|
| D38 | **Coordinator-side pin, no wire change, no feature flag.** `attach` mints an internal session id in `LiveSession`; `Origin` carries it into `handle_inbound`; `bind_turn` stores `turn_id → (instance, session)`; routing sends a solicited turn's frames to that session while it is live, else falls back to today's rule. | The Inbound already arrives on the session's own stream, so the coordinator knows the session; nothing for adapters to implement. |
| D39 | **Frames covered.** Every frame of a solicited turn — `OutboundStart`, `OutboundChunk`, `Presence` (S4), `OutboundEnd`, the S5 flagged frames — and the `Redact` of the Inbound's own message target the pinned session (the stored copy is held by the session the Inbound came in on). `Redact` stays live-only and falls back to the current session if the pinned one is gone (controller ruling G5). | Typing frames on the wrong replica are the very case #54 is about; a Redact on the wrong replica cannot reach the copy. |
| D40 | **Pinned session ends mid-turn.** `Start` and `End` (buffered) go to the **current** session under today's rule; `Chunk` and `Presence` (live-only) for the rest of that turn are dropped. `End` still carries the full text and `conversation_ref`, so the new replica can deliver it; the guide says a multi-replica adapter must accept an `End` whose `Start` it never saw. | Buffered replay already tolerates this; chunks are live-only by design. |
| D41 | **Pinned session live but its channel full.** `Start`/`End` go to the per-instance pending buffer **tagged with the target session** and drain to that session if it is live, else to the current one. `Chunk`/`Presence` are dropped as today. | One per-instance deque, no per-session queue; a pinned frame for a dead session falls back on drain. |
| D42 | **Duplicate delivery and unsolicited turns.** A duplicate-delivery reply goes to the session the **duplicate** arrived on. Unsolicited turns (schedules, task deliveries, background follow-ups: `StartMeta::unsolicited`) have no originating session and keep the current-session rule. | |
| D43 | **Unconditional.** For a single-session adapter nothing changes. The only adapter that could rely on "latest session gets everything" is one that fails over by attaching a new session while the old one stays live; the old session still gets its replies, which is correct, and the fallback in D40 covers a pinned session that ends. | A feature flag would negotiate nothing a single-session adapter can observe. |

## S6.3 Behaviour

`InstanceState` (`registry.rs`) keeps `sessions: Vec<LiveSession{id, token, hash, sender, features}>`; `route_start`, `route_chunk`,
`route_end`, `route_presence` take an optional target session id (None = current). Feature gating is taken at send time (risk 148) on the pinned session for pinned frames, else on the current session (controller ruling A1). The id is never put on the wire.

## S6.4 Tests

- **Unit** (registry): pin to a live non-current session; fallback when the pinned session is gone or cancelled/revoked; chunk
  and presence dropped after the pin dies; full-channel buffering tagged to the session and drained to it, else to current; the
  unsolicited rule; buffer order preserved.
- **Integration:** two in-process sessions on one instance; an Inbound sent on the older session gets its Start/Chunk/Presence/End
  on that session; the pinned session closes mid-turn and the End arrives on the survivor; duplicate delivery replies on the
  duplicate's session.
- **End to end:** two `channel-http` processes on one instance (same credential): each gets its own replies. (If the harness
  cannot start two processes of one adapter, the plan adds that helper; it is not skipped.)

## S6.5 Docs

Guide §7 rewritten (multi-replica adapters supported for solicited replies; unsolicited go to the current session; the `End`
without `Start` rule; the pinned-session failover rule; features from the pinned session), replacing the S2 text; INSTALL
adapter-deployment text; PROJECT-STATE gains a new risk (**285**: pin is in-memory, lost on coordinator restart,
single-replica coordinator, risk 169). CHANGELOG **Changed**: replies are routed to the session that sent the Inbound.

## S6.6 Residual risks

Chunks/Presence are lost across a mid-turn failover; the in-memory pin dies with the coordinator process; unsolicited turns
still land on one replica.

---

# Cross-part

## Error mapping (new codes)

| Condition | Where | Code / status |
|---|---|---|
| Different principal on an owned ref | Inbound refusal | `conversation_not_owned` |
| Non-owner CANCEL | Inbound | `nothing_to_cancel` (not an error) |
| `oidc_jwt` CANCEL with bad token | Inbound refusal | `identity_expired` / `identity_invalid` |
| `matrix_event` / `signed_webhook` CANCEL | Inbound refusal | `cancel_not_supported` (unchanged) |
| Erase target not disabled | Admin | 409 `user_not_disabled` |
| Set owner on an owned conversation | Admin | 409 `conversation_already_owned` |
| Conversation slot not obtainable in 10 s | Admin | 409 `conversation_busy` |
| Set owner to ANONYMOUS, a service principal or any non-active user (disabled, erased tombstone), or on a non-`oidc_jwt` channel instance | Admin | 422 `owner_not_allowed` |

## Migration

`0045_conversation_owner.sql` only (S1). S2–S6 have no schema change.

## Residuals

Collected under each part. The new PROJECT-STATE risks start at **281** (S1: 281–284, S6: 285); risks **170** (S3) and **280**
(S1) are narrowed in place.
