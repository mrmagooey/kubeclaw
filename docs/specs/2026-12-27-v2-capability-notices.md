# v2 capability notices: a capability tells a user something, after that user switched it on

Status: design. Paths are relative to the repository root. It adds one manifest flag (`uses.notices`), one table (`notice_grant`, migration `0130`), one chat command (`/notices`), one capability gateway route (`POST /v1/notices`), a `Notices` client in the capability SDK, one metric (`kubeclaw_capability_notices_total`) and a test-only tool in `reference/capability-echo`. It touches `crates/store/src/` (`registry.rs`, the new `notice_grant.rs`, `hook_notice.rs`, `audit.rs` callers, `principal_erase.rs`, `conversation.rs`), `crates/proto/schemas/manifest-capability.schema.json`, `crates/coordinator/src/` (the new `capability_notice.rs`, `channel/inbound_prep.rs`, `channel/mod.rs`, `hook_notice.rs`, `server/wiring.rs`, `metrics.rs`, and under `gateway/` the new `notices.rs` with `tasks.rs`, `error.rs`, `metrics.rs`, `mod.rs`, `forward_step.rs`), `crates/capability-sdk/`, `reference/capability-echo/` and the docs. It adds no environment variable, no RBAC rule, no network rule, no chart value, no proto message and no `QuotaKind`. It adds no admin route and no `/v1/notices` entry to `docs/ADMIN-API.md` or `docs/openapi.json`: no admin listener route changes, and `docs/openapi.json` gains only the `notices` property of the manifest schema it embeds. It extends `docs/specs/2026-10-30-v2-hook-notices.md`: the delivery path, the wire format, the sanitiser, the hourly budget and the audit rows are the ones that spec built; this change adds a second way into the same outbox and the consent that makes it acceptable.

## 1. Context and request

A capability can tell a user something today only from inside a hook (`on_tool_result`, `on_turn_post`, `on_task_complete`), and the text goes to the conversation the hook ran for. A capability that works on its own clock, from a schedule, a webhook or a watch, has no turn and no task, so it has no hook to speak through and no way to reach the user. The request was to address that: a direct capability-to-user route.

An earlier proposal for this (a subscription created by a tool result) was declined because the model could create the standing authority: a prompt-injected model would have granted it. A standing grant also needs consent, revocation, erasure, retention, a quota and an HA story. This design answers each:

- **Three locks, all required for the whole life of a grant.** The operator opts the capability in (`uses.notices` in its manifest). The user is in the capability's scope (the same `invoke capability:<name>` right the capability's hooks need). The user has granted it themselves, with a chat command that is consumed before the model, so no model, tool result, hook or capability can create a grant.
- **The grant names a place.** It records the conversation the user typed the command in. The capability names only the user; core delivers to that conversation. Capabilities hold no conversation ids and there is still no routing from a user to "any channel".
- **It is bounded.** A grant lasts 90 days and is renewed by repeating the command. The hourly budget of hook notices (20 per user and capability) is shared. Text is sanitised, capped at 500 characters, prefixed with the capability name and never shown to the model.
- **It is reversible from anywhere.** `/notices off` works in any conversation on any channel. Erasure of the user, of the conversation, and deletion of the capability remove grants.

The work: the flag, the table, the command, the route, the worker checks, erasure, the metric, the SDK client, the echo vehicle, the docs and the tests. Not part of this change: section 10.

## 2. Facts verified in the tree

- **Hook notices.** The table `hook_notice` (`crates/store/migrations/0060_hook_notice.sql`) has no foreign keys and no check on its `hook` column, so a new source can write its own label; `dedupe_key` is `UNIQUE` across the whole table. `NOTICE_HOURLY_LIMIT = 20` (`crates/store/src/hook_notice.rs:11`). `enqueue` (`:62`) takes `pg_advisory_xact_lock(hashtextextended('hook_notice:<principal>:<capability>', 0))` per distinct pair, then `enqueue_one` (`:85`) answers in this order: dedupe key already present (`Duplicate`, no audit, not counted), then `count(*)` of the pair's rows in the last hour whatever their `hook` (`RateLimited` with a `notice_rate_limited` audit row), then `INSERT ... ON CONFLICT (dedupe_key) DO NOTHING` with a `notice_queued` audit row in the same transaction. The count does not look at `hook`, so any source shares the budget.
- **The worker.** `run_hook_notice_pass` (`crates/coordinator/src/hook_notice.rs:35`) prunes (24 hours from `created_at`), selects the instances with a live session and takes at most 50 due rows oldest first. `deliver_one` (`:54`) opens a transaction, `claim`s one row with `FOR UPDATE SKIP LOCKED` (`crates/store/src/hook_notice.rs:204`), deletes it when the channel instance, the conversation or the principal's activity is gone (`:61`), leaves it when the instance went offline, and otherwise sends `bind_turn`, `send_start`, `send_end(wire_text(capability, text))` and sets `sent_at` (the row stays for the budget). The wire text is `<capability>: <text>`. `claim` and `DUE_COLS` (`:168`) do not select `hook`. The worker runs on every replica and is already in the loop lists of `crates/coordinator/src/supervise.rs` (`("hook_notice", LoopClass::SkipLocked)`, `:91`), so plugging into it adds no loop.
- **The sanitiser.** `sanitize_user_message(raw, max_chars)` (`crates/coordinator/src/turn/hooks.rs:451`) drops control and format characters, normalises to NFC, collapses whitespace, trims and truncates; `NOTICE_MAX_CHARS = 500` (`:476`).
- **Audit.** `insert_notice_audit` (`crates/store/src/audit.rs:714`) writes resource `notice:<capability>`, verb `invoke`, verdict `allow` only for the reason `notice_queued` and `deny` for any other reason, `via = channel:<instance>`, on the caller's connection and never the text. `insert_audit` (`:208`) takes any executor, so it can run inside a transaction.
- **Chat commands.** They are intercepted in `crates/coordinator/src/channel/inbound_prep.rs` on the verified effective text, before any gate, queue or model: link code (weak channels), `/secret`, then `/forget-me` and `ERASE ME` (`:177`), then `/approve` and `/deny` (`:231`). The `Admit` enum is at `crates/coordinator/src/channel/mod.rs:1220` and the self-erase handler arm at `:2022` (`record_seen` first, so a duplicate delivery gets the duplicate answer; then the reply as an `Ack` or an `Error` with a code). `/forget-me` accepts only the whole trimmed message, case-insensitively, with an optional `@<botname>` of at most 64 characters of `[A-Za-z0-9_]` (`crates/coordinator/src/self_erase.rs:81`), longer input is never scanned (`MAX_COMMAND_BYTES`, `:40`), a disabled or erased user is not intercepted, and a failed status read never falls through to the model. Its eligibility requires a human, not the anonymous principal, and on a `none` or `adapter_attested` channel a linked identity (`weak_sender`, set only when the identity resolved and its fingerprint matched, `channel/mod.rs:1054`). Its metric is a `CounterVec` rendered from `crates/coordinator/src/metrics.rs:29`.
- **The gateway task routes.** `POST /v1/tasks/:external_id/progress` (`crates/coordinator/src/gateway/tasks.rs:430`) runs `take_pre_auth`, `authenticate`, `take_route(Pool::Other, ..)`, `check_kind_and_via` (`:178`: service mode, `via` = `capability:<name>`, depth 1, `sub` that capability's own service principal), a bounded body read (`read_capped_body_with`, `gateway/wire.rs:411`; the progress cap is 4 KiB, `tasks.rs:35`), the parse (invalid JSON, non-object, duplicate top-level keys through `has_duplicate_top_level_key`, `wire.rs:374`) and `admit_caller` (`:222`: the live manifest and `uses.tasks`, else `403 not_declared`). `check_kind_and_via` and `admit_caller` audit every refusal under the bucket `task-probe:<capability>` and `admit_caller` tests `uses.tasks` only. An unknown or foreign task is the empty `404`. The gateway answers refusals through `Reason` (`gateway/error.rs`): `InvalidRequest(&'static str)` renders `400 invalid_request_error: <text>` (`:277`), and a rate-limit reason carries `Retry-After` (`TaskProgressRateLimited`, `:391`).
- **Routing, metrics and the forward step.** `router` (`gateway/mod.rs`, `GET /v1/tasks` at `:1648`) registers each route with a `method_not_allowed` fallback. The metrics `route` label set is the array `ROUTES` of 11 names (`gateway/metrics.rs:26`) and `route_label` maps paths to it (`:255`). `gateway/forward_step.rs` forwards only the six turn-mode routes; its test lists `/v1/tasks` among the paths it leaves alone.
- **Manifest flags.** `Uses` (`crates/store/src/registry.rs:35`) is `deny_unknown_fields`; an older binary reading a manifest with a newer key treats the whole `uses` as declaring nothing (the comment at `:30`). `tasks` (`:54`) is a boolean with `skip_serializing_if = "is_false"` and is ignored by `is_empty` (`:203`) because it is not a gateway target. The capability manifest schema lists the booleans (`crates/proto/schemas/manifest-capability.schema.json:122-129`); the tool manifest schema does not list `tasks`.
- **Policy.** `DecisionContext::evaluate(verb, resource)` (`crates/policy/src/context.rs:80`) is the decision `authorize` audits; `PolicyEngine::decision_context(principal, channel)` (`crates/policy/src/engine.rs:152`) loads it with no audit row. A disabled, erased or unknown principal gives `Outcome::UserInactive` and `principal_active: false`. Only `authorize` writes `authz_audit`. A channel instance that does not exist yields an empty ceiling, which denies. The coordinator has the engine as `Arc<dyn PolicyEngine + Send + Sync>` (`server/wiring.rs:170`, built before `spawn_notice_workers` is called at `:813`).
- **Names.** Capability names are lower-case slugs `^[a-z0-9]+(_[a-z0-9]+)*$` of at most 61 characters (`crates/coordinator/src/agent_names.rs:18`, the schema `name` pattern and `maxLength`), so a name has no colon and no space.
- **Erasure.** `erase_principal_rows` (`crates/store/src/principal_erase.rs:91`) deletes the principal's `hook_notice` rows (`:216`) and reports `hook_notices_removed`; `erase_core` (`crates/store/src/conversation.rs:1913`) deletes a conversation's `hook_notice` rows (`:2151`) and reports `hook_notices`. Neither count is exposed by an admin route (no coordinator code and neither `docs/ADMIN-API.md` nor `docs/openapi.json` mention them). `delete_capability` (`crates/store/src/registry.rs:1376`) deletes the manifest in one transaction and is called by `delete_capability_route` (`crates/coordinator/src/admin/registry_routes.rs:982`), which first retires the service principal. Nothing keyed by capability name is cleaned there today.
- **The SDK.** `GatewayError` is `#[non_exhaustive]` (`crates/capability-sdk/src/gateway.rs:36`); `Tasks` (`:417`) sends the service token in `x-kubeclaw-delegation`, maps an empty-bodied `404` to `NotFound` through `tasks_error` (`:432`) and leaves `TaskDelegation` and `AgentRuns` alone. The shared `refusal_capped` (`:187`) takes a per-call cap on the reported `Retry-After` (60 s for the existing routes, 3600 s for `Notices`) and maps a `429` to `RateLimited {code, retry_after}`.
- **The echo reference.** `reference/capability-echo/src/main.rs` has test-only tools listed only with `KUBECLAW_ECHO_TEST_TOOLS=1` (`:804`), one of which, `start_scoped_run` (`:1414`), reads the capability's own service token from `KUBECLAW_ECHO_SERVICE_TOKEN` and calls the gateway.
- **Docs and pins.** The highest accepted risk is 604 (`docs/PROJECT-STATE.md:2769`), pinned in `e2e/tests/docs_governance.rs` (the loop `481..=604` and `assert_eq!(highest_risk(&raw), 604, ..)`) and in `e2e/tests/docs_runtime_safety.rs` (the same number). The highest migration is `0129_cap_notify_next_at.sql`. A release that carries a migration is a `stop` release (`docs/INSTALL.md`, "Releases: stop or roll"). `docs/capability-author-guide.md` section 5o-1 is the hook-notice section; `e2e/tests/docs_hook_notices.rs` pins the sentence "there is no principal-to-channel routing" in the guide, and the guide's accepted limit begins "Same conversation only".

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| CN1 | Defaults | One migration (`0130`), no environment variable, RBAC rule, network rule, chart value, proto message or `QuotaKind`. No admin listener route changes, so `docs/ADMIN-API.md` is unchanged and `docs/openapi.json` gains only the `notices` boolean of the manifest schema it embeds (no `/v1/notices` in either). Hook notices behave as before (their rows, texts, audit reasons and limits do not change). |
| CN2 | Manifest | A capability manifest may declare `uses.notices: true`. It is omitted from the stored JSON when false, ignored by `Uses::is_empty` (declaring it alone mints no delegation), accepted by the capability manifest schema and refused by the tool manifest schema. |
| CN3 | Table | `notice_grant` holds at most one row per `(principal, capability)`, with the destination `channel_instance` and `conversation_ref`, `created_at` and `expires_at`; no foreign key. A row whose `expires_at` has passed behaves as absent everywhere. Revoking deletes the row. |
| CN4 | Command | `/notices`, `/notices on <capability>`, `/notices off <capability>` and `/notices off all` are consumed before any gate, queue or model, on the verified effective text, and are never a turn, never in history and never logged as text. The grammar is that of section 4.2. |
| CN5 | Direct only | `on` and the list work only in a direct conversation; in a group they get the fixed refusals of section 4.3 and change nothing. `off` and `off all` work in any conversation on any channel. |
| CN6 | Identity | `on` and the list need a human principal that is not anonymous and, on a `none` or `adapter_attested` channel, a linked identity; otherwise the fixed refusal. `off` is always allowed. A disabled or erased user's command is not intercepted. A failed database read never lets the command through to the model. |
| CN7 | Grant checks | `on <capability>` refuses with one fixed text, and writes nothing, unless the capability is registered, its live manifest declares `uses.notices`, and the user's `invoke capability:<name>` is allowed for the current conversation's channel instance. The three failures are not distinguished. The name `all` can never be granted. |
| CN8 | Grant effect | A successful `on` upserts the row for the pair with this conversation as destination and `expires_at` 90 days from now, and says which of three things happened: new, renewed in the same conversation, or moved (the previous destination replaced, the clock restarted). One audit row, in the same transaction. |
| CN9 | Revoke | `off <capability>` and `off all` delete the user's matching rows wherever their destinations are, and give the same reply whether or not a row existed. One audit row per row actually deleted, in the same transaction. |
| CN10 | List | `/notices` in a direct conversation lists the user's active grants by capability name with their expiry date and whether they point at this conversation; at most 20 lines; expired rows are not shown. |
| CN11 | Texts | Every reply of the command is one of the fixed texts of section 4.3 (the capability name and the date are the only variables). The tests compare each text with the source constant. |
| CN12 | Route | `POST /v1/notices` on the capability gateway accepts only the capability's own service token (service mode, depth 1, `via` `capability:<name>`, `sub` its own service principal), takes the `Pool::Other` permit and answers a missing or bad token as the task routes do. |
| CN13 | Body | The body is a JSON object of at most 4 KiB with a unique-key check: `principal` (a UUID string, required), `text` (a string, required) and `dedupe_key` (optional, 1 to 128 printable ASCII characters). Unknown keys are ignored. The exact `400` texts and their order are those of section 4.5. |
| CN14 | Order | The checks run in the order of section 4.5: authentication and the service-token checks, `403 not_declared` without `uses.notices`, the body (`413`, `400`), then one transaction: grant, destination, scope, duplicate, hourly budget, insert. No step after the first refusal runs. |
| CN15 | Indistinguishable | An absent, expired, moved-away or revoked grant, an unknown or disabled or erased user, a missing destination, and a user no longer in scope all answer one empty `404`. A `202 duplicate` and a `429` are answered only after the grant checks passed. |
| CN16 | Dedupe | The dedupe key of a queued row is `direct:<capability>:<principal>:<key>` with the principal as a lower-case hyphenated UUID and `<key>` the caller's `dedupe_key`, or a random UUID when none was given. A repeated key for the same capability and user answers `202 duplicate` and writes no row, no audit row and no count; the same key for another user or capability is independent. |
| CN17 | Text | The text is sanitised with the hook-notice sanitiser at 500 characters; nothing left after sanitising is `400 invalid_text`. The wire text is `<capability>: <text>`; the notice is never shown to the model, never stored in history and not reviewed by `on_turn_reply`. |
| CN18 | Budget | A queued direct row counts toward the one hourly budget of 20 per user and capability that hook notices use, and the budget is checked under the same advisory lock. The 21st in the hour is `429 rate_limited` with `Retry-After` and one `notice_rate_limited` audit row. |
| CN19 | Worker | For a row with `hook = 'direct'` the worker, after claiming it, deletes it unless all of these hold: an unexpired grant for the pair with the same destination; the destination instance and conversation exist; the user is active; the capability is registered and declares `uses.notices`; and the scope evaluation of CN20 allows. Any other row is handled as today. A database error in a check leaves the row. A later grant never revives a deleted row. |
| CN20 | Scope | "In scope" is `invoke` on `capability:<name>` for the user at the grant's destination channel instance (the user's grants, the instance's bound roles and the trust ceiling), evaluated with the non-auditing `DecisionContext::evaluate`, both when the route decides and when the worker decides. It writes no `authz_audit` row. |
| CN21 | Revoke timing | A revoke or an expiry applies to every send that begins after its commit, to rows already queued (the worker deletes them) and to the next worker pass. One delivery already past the worker's grant check may still go out. |
| CN22 | Principal erase | Erasing a principal deletes their grants and reports the count in `PrincipalEraseCounts`. Their queued `direct` rows already go with the existing `hook_notice` delete. |
| CN23 | Conversation erase | Erasing a conversation deletes the grants whose destination it is and reports the count in `EraseCounts`; other grants of the same users stay. |
| CN24 | Capability delete | Deleting a capability deletes its grants in the same transaction. A new capability under the same name starts with none. |
| CN25 | Opt-out | Removing `uses.notices` from a manifest keeps its grants, makes the route answer `403 not_declared` and makes the worker delete queued `direct` rows. Declaring it again does not revive deleted rows; grants made before are active again until they expire. |
| CN26 | Metric | `kubeclaw_capability_notices_total{outcome}` counts each route answer once with `outcome` one of `queued`, `duplicate`, `rate_limited`, `not_granted`, `invalid`, `not_declared`, all present at 0 from start. It has no user, capability or text label. |
| CN27 | Audit | A queued send writes `notice_queued`, a budget refusal `notice_rate_limited` (existing, resource `notice:<capability>`); a grant writes `notice_granted` and a revoke `notice_revoked` (resource `notice-grant:<capability>`, verb `invoke` (a user action, never `admin`), verdict `allow`, `via` `self`). Refused sends, duplicates, expiry, erasure and capability delete write no per-grant row. No audit row carries text. |
| CN28 | SDK | `kubeclaw_capability_sdk::gateway::Notices::send` returns `NoticeStatus::{Queued, Duplicate}` or a typed error; the empty `404` is the new `GatewayError::NotGranted`. Additive, feature `gateway`, no new dependency. |
| CN29 | Vehicle | `reference/capability-echo` has a test-only tool `send_notice` that sends one notice through `Notices::send` with the pod's service token, so the cluster tests drive the route end to end. |
| CN30 | HA | All state is in Postgres. The command and the route can be served by any replica; the worker runs on every replica with `SKIP LOCKED`; no cache of grants exists. |
| CN31 | Docs and risks | Section 8: the author guide, INSTALL, the channel adapter guide, CHANGELOG, PROJECT-STATE with risks 605 to 608, scenario-gaps, DOC-TESTS and the gate files. Requirement ids appear only in this spec and in the docs test, never in a shipped document. |
| CN32 | Tests | Section 9: each guard has a control; unit, Postgres integration and cluster e2e; a docs test pins the texts, the numbers and the words public docs avoid. |
| CN33 | Out of scope | Section 10. |

Coverage of the design: the flag and the table (CN2, CN3); the command (CN4 to CN11); the route (CN12 to CN18); delivery and consent over time (CN19 to CN21); removal paths (CN22 to CN25); observability (CN26, CN27); clients and docs (CN28 to CN33).

## 4. Design

### 4.1 The manifest flag and the table

`Uses` gains `notices: bool` with `#[serde(default, skip_serializing_if = "is_false")]`, documented like `tasks` as not a gateway target, and `is_empty` does not count it. `manifest-capability.schema.json` lists `"notices": { "type": "boolean" }` next to `tasks`; `manifest-tool.schema.json` does not. The author guide's "Declare `uses`" list gains the entry (section 8). Operators review `uses` at registration; declaring `notices` asks to be allowed to message users who agree.

Migration `crates/store/migrations/0130_notice_grant.sql`:

```sql
CREATE TABLE notice_grant (
    principal        UUID        NOT NULL,
    capability       TEXT        NOT NULL,
    channel_instance TEXT        NOT NULL,
    conversation_ref TEXT        NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (principal, capability),
    CONSTRAINT notice_grant_expiry CHECK (expires_at > created_at)
);
CREATE INDEX notice_grant_conv_idx ON notice_grant (channel_instance, conversation_ref);
CREATE INDEX notice_grant_expiry_idx ON notice_grant (expires_at);
```

The primary key is the "one active row per pair": a re-grant replaces the row. No foreign keys, like `hook_notice`: the principal, the capability and the destination are re-checked at use, and erasure is explicit. `created_at` is when the current grant (or its latest renewal or move) was made. Every read treats a row as active only when `expires_at > now()` on the database clock; the worker pass also deletes expired rows (`DELETE ... WHERE expires_at <= now()`) so a stale destination is not kept (spec decision: no grace period, because an expired row is equivalent to no row everywhere). The table is added to the store crate as `notice_grant.rs` (all SQL there; the coordinator holds none). `NOTICE_GRANT_DAYS = 90` is a documented constant, not configurable.

### 4.2 The command

A new `Admit::Notices(NoticesAttempt)` arm sits next to `SelfEraseRequest`. It is parsed in `inbound_prep.rs` after the `/forget-me` block and before `/approve`, on the verified effective text (the signed-webhook body text for that scheme), only when `control == Control::None`, and carries no text: the parsed form, the principal, `weak`, `weak_sender`, whether the conversation is direct and the idempotency key. The handler follows the self-erase arm: `record_seen` first, then one `Ack` or `Error` reply.

Grammar (`crates/coordinator/src/capability_notice.rs`, `parse_command`), on the whole trimmed message:

```
/notices[@<bot>]                       list
/notices[@<bot>] on <capability>       turn on
/notices[@<bot>] off <capability>      turn one off
/notices[@<bot>] off all               turn all off
```

- The command word and the words `on`, `off`, `all` are ASCII case-insensitive. Arguments are separated by runs of ASCII whitespace.
- The optional `@<bot>` suffix on the command word is accepted with the rule `/forget-me` uses: 1 to 64 characters of `[A-Za-z0-9_]`; it is not compared with any bot name, because core does not know the adapter's bot name (spec decision, the same as `/forget-me@<bot>`).
- `<capability>` is ASCII-lower-cased, then must pass `valid_capability_name` (a slug of at most 61 characters; spec decision: folding case because phone keyboards capitalise the first letter). The word `all` is reserved: `on all` is refused as an unknown name and `off all` is the revoke-everything form, so a capability named `all` can never hold a grant (spec decision).
- Anything after `/notices` that is not one of the four forms (a missing name, an extra word, a name that is not a slug) is consumed and answered with the usage text. A message longer than 160 bytes (the longest valid form is 8 + 1 + 64 + 1 + 3 + 1 + 61 = 139 bytes) is never scanned and is ordinary text (spec decision, the `MAX_COMMAND_BYTES` idea of `/forget-me`).
- Like `/forget-me`, a user that is disabled or erased is not intercepted (the message takes the ordinary path and is refused as any message of theirs), and a failed `user_active_status` read is never treated as "not active": the reply is `identity_unavailable`.

Handling, in this order (the first failing check decides, each refusal is a fixed text and an `Error` reply with the code `notices_refused`, spec decision; nothing is written by a refusal):

1. **off / off all**: no check except the parse. Delete the rows (below), reply. A principal that cannot hold grants (anonymous) deletes nothing and gets the same reply.
2. **list**: not direct, then the group refusal; then the identity rule (human, not anonymous, linked identity on a weak channel), else the identity refusal; then list.
3. **on**: not direct; the identity rule; then, for the name: registered (`registry::get_capability`), `uses.notices` true in that live manifest, and the scope evaluation of CN20 for the current conversation's channel instance (`decision_context` then `evaluate(Invoke, "capability:<name>")`, allowed and `principal_active`). Any failure is the one name refusal.

`on` runs in one transaction: lock the row `FOR UPDATE`, classify (none or expired: new; unexpired with the same instance and ref: renewed; unexpired with another destination: moved), upsert with `created_at = now()`, `expires_at = now() + 90 days` and the current instance and ref, write one `notice_granted` audit row (`insert_audit(.., "admin", "notice-grant:<capability>", "allow", "notice_granted", Some("self"))`), commit, and take the date from the returned `expires_at`. `off <capability>` runs `DELETE ... WHERE principal = $1 AND capability = $2 RETURNING capability` and writes one `notice_revoked` row per returned row in the same transaction; `off all` deletes every row of the principal the same way (and the rows already expired are deleted too, with no audit row).

Queued `direct` rows whose grant is revoked, moved or expired are not touched by the command; the worker deletes them (4.6). A user who turns notices off and on again therefore starts with no queued rows.

### 4.3 The fixed texts

These are user-visible and are the exact strings of the constants (`{cap}` is the validated lower-case name, `{date}` is the UTC expiry date as `YYYY-MM-DD`, `{n}` a decimal count). Replies are plain text; the list uses line feeds.

| Constant | Text |
|---|---|
| `ON_NEW` | `Notices from {cap} are on. It may now send you short messages in this conversation without you writing first, and may start at once. This lasts until {date} (UTC). Send /notices on {cap} again to renew it, or /notices off {cap} to stop.` |
| `ON_RENEWED` | `Notices from {cap} were already on in this conversation. They now last until {date} (UTC). Send /notices off {cap} to stop.` |
| `ON_MOVED` | `Notices from {cap} now go to this conversation, and the one you chose before is replaced. The time starts again and ends on {date} (UTC). Send /notices off {cap} to stop.` |
| `OFF_ONE` | `Notices from {cap} are off.` |
| `OFF_ALL` | `All notices are off.` |
| `LIST_HEAD` | `Notices you have turned on:` |
| `LIST_LINE` (here) | `{cap}: until {date} (UTC), sent here` |
| `LIST_LINE` (elsewhere) | `{cap}: until {date} (UTC), sent to another conversation` |
| `LIST_MORE` | `...and {n} more. Send /notices off all to turn every notice off.` |
| `LIST_NONE` | `You have no notices turned on. Send /notices on <capability> to turn one on.` |
| `USAGE` | `Send /notices to see your notices, /notices on <capability> to turn one on, /notices off <capability> to turn one off, or /notices off all to turn them all off.` |
| `REFUSED_ON_NOT_DIRECT` | `Turn notices on in a direct conversation with me.` |
| `REFUSED_LIST_NOT_DIRECT` | `Ask me in a direct conversation.` |
| `REFUSED_UNVERIFIED` | `Your identity on this channel is not verified well enough to use notices here. Ask an operator.` |
| `REFUSED_NAME` | `Notices from that name cannot be turned on. Check the name, or ask an operator.` |

`OFF_ONE` and `OFF_ALL` are sent whether or not a row existed and name only what the user typed, so a reply discloses nothing about the user's other grants; the list is the only reply that shows grants and it answers only in a direct conversation. The list shows grants in capability-name order and at most 20 lines, then `LIST_MORE` with the remaining count. `ON_*` and `OFF_ONE` echo the name the user typed after case folding; it is a validated slug, so it carries no markup. An unavailable database is the generic `identity_unavailable` reply. There is no refusal text for an unknown, an un-opted-in or an out-of-scope capability beyond `REFUSED_NAME`, so the reply does not reveal which capabilities are installed.

### 4.4 `POST /v1/notices`: authentication and limits

A new handler `gateway/notices.rs` follows `progress_run`. `check_kind_and_via` and `admit_caller` gain two parameters so the task routes keep their behaviour (they pass `task-probe` and the `uses.tasks` test) and this route passes the bucket `notice-probe` and the `uses.notices` test (spec decision: refusals before the store are audited under `notice-probe:<capability>`, not under the task bucket). Answers, in order:

- `401` for a missing, bad or revoked token.
- `429 concurrency_cap` when the `Pool::Other` permits are taken (the permit is taken as soon as the token verifies, before the checks below, as for the task routes).
- `403` for a wrong-kind token, a disabled service principal or an unregistered capability: the existing reasons of the shared checks (`wrong_kind`, `via_unknown`, `principal_disabled`).
- `403 not_declared` when the live manifest does not declare `uses.notices`. It is the first answer that depends on the manifest and says nothing about any user.

A turn token, a task delegation or a child token is `403 wrong_kind`: only the capability's own service token reaches this route, because a schedule, a webhook or a watch has no turn or task and the service token is what a capability holds then. The route name for the metrics is `notices` (`ROUTES` becomes 12 names, `route_label` maps `/v1/notices`), and `/v1/notices` is added to the paths `forward_step` leaves alone: a service-mode call is served by any replica.

### 4.5 `POST /v1/notices`: the body and the order of checks

The body is read with `read_capped_body_with` at 4 KiB (`NOTICE_BODY_CAP_BYTES = 4096`, spec decision: the text is cut to 500 characters, the principal is 36, the key at most 128, and the progress route uses the same cap), after `admit_caller`:

```
{"principal": "<uuid>", "text": "<string>", "dedupe_key": "<string, optional>"}
```

Refusals, in order, the first fault wins:

| Fault | Status and text |
|---|---|
| body over 4 KiB, or the read stalls | `413` or the body-read timeout, the existing `Reason`s |
| not valid JSON | `400 invalid_request_error: body is not valid JSON` |
| not a JSON object | `400 invalid_request_error: body must be a JSON object` |
| a repeated top-level key (case-folded too) | `400 invalid_request_error: duplicate keys in the request body` |
| `principal` missing or not a UUID string | `400 invalid_request_error: principal must be a UUID string` |
| `text` missing or not a string | `400 invalid_request_error: text must be a string` |
| `dedupe_key` present and not 1 to 128 printable ASCII characters (`0x21` to `0x7e`) | `400 invalid_request_error: dedupe_key must be 1 to 128 printable ASCII characters` |
| `text` empty after sanitising | `400 invalid_text: text is empty after cleaning` |

Unknown keys are ignored (the progress route does the same, and it keeps the route additive). `invalid_text` is a new `Reason` rendered as `400` with the error type `invalid_request_error` and a message that starts with the code.

Then one transaction (`begin` ... `commit`), where each step either continues or ends the request, and a step that ends it by refusal rolls back unless it says otherwise. The reads of steps 3 to 5 use other pooled connections while the transaction is open, as the worker's `deliver_one` already does.

1. **Grant.** `SELECT channel_instance, conversation_ref FROM notice_grant WHERE principal = $1 AND capability = $2 AND expires_at > now()`. No row: empty `404` (outcome `not_granted`).
2. **Destination.** The channel instance exists and the conversation `(instance, ref)` exists. Otherwise the empty `404`.
3. **Scope.** `decision_context(principal, Some(destination instance))` then `evaluate(Invoke, "capability:<name>")`; allowed and `principal_active`, else the empty `404`. This also covers "the user is active". A database error here is `500`, not `404` (the capability is told to retry; nothing is written).
4. **Lock.** `pg_advisory_xact_lock(hashtextextended('hook_notice:<principal>:<capability>', 0))`, the same key hook notices use, so a hook enqueue and a direct enqueue for one pair serialise.
5. **Duplicate.** The dedupe key exists: `202 {"status":"duplicate"}`; nothing written, nothing counted.
6. **Budget.** The pair has 20 rows in the last hour (any `hook`): write the `notice_rate_limited` audit row, commit, answer `429` with `Retry-After` set to the whole seconds until the oldest counted row leaves the hour (at least 1; spec decision) and the text `rate_limited: at most 20 notices per user per capability per hour; see retry-after`, error type `rate_limit_error`.
7. **Insert.** Insert the `hook_notice` row (`hook = 'direct'`, `turn_id` NULL, `channel_instance` and `conversation_ref` from the grant, the sanitised text) and the `notice_queued` audit row, commit, answer `202 {"status":"queued"}`.

Steps 5 to 7 are the existing `enqueue_one`, reused through a new `hook_notice::enqueue_direct(conn, &NewNotice)` that takes the lock and calls it on the transaction's connection. A `202` has `Cache-Control: no-store`. A `202` means queued, not delivered: the worker still drops a row whose destination, grant or scope went away after the answer. The `404` has an empty body; it writes no audit row and no probe row (a misbehaving capability must not be able to fill the audit table; refused sends are counted by the metric only). The scope check and the destination check come before the duplicate and budget answers on purpose: a `202 duplicate` or a `429` can be seen only by a capability that holds a live grant, so nothing a capability sees tells it anything about a user who has not granted it.

Every answer increments the metric of 4.9 exactly once, after the transaction ends.

### 4.6 The dedupe key

`direct:<capability>:<principal>:<key>`. The capability name is a slug, the principal is rendered by the route from the parsed UUID in lower-case hyphenated form (so a differently cased input maps to the same key), and `<key>` is the caller's `dedupe_key` or a random UUID. The key is globally unique in `hook_notice`, so the principal belongs in it: without it one key fanned out to many users would answer `duplicate` for all but the first. A caller's key can contain colons without ambiguity because the three leading parts have fixed shapes. Rows are pruned 24 hours after creation, so a key is remembered for at most 24 hours (spec decision, stated in the author guide: use a key that names the event, and do not rely on it longer than a day). The prefix `direct:` cannot collide with `turn:` or `event:`.

### 4.7 The worker

`spawn_hook_notice_worker` gains the policy engine (`Arc<dyn PolicyEngine + Send + Sync>`, passed from `spawn_notice_workers`), `run_hook_notice_pass` and `deliver_one` take it, and `claim` and `DUE_COLS` select `hook` (a `hook` field on `DueNotice`). The pass also calls `notice_grant::prune_expired` after the notice prune. In `deliver_one`, after `claim` and before the existing drop rule, a row with `hook = 'direct'` goes through `direct_still_allowed`:

1. the grant: an unexpired `notice_grant` row for `(principal, capability)` whose `channel_instance` and `conversation_ref` equal the row's;
2. the scope: `decision_context(principal, Some(row.channel_instance))` then `evaluate(Invoke, "capability:<name>")` is allowed (this is also the check that the user is active, and it is the same function the route used);
3. the destination: the existing check that the channel instance and the conversation exist;
4. the user is active (`principal_is_active`, the existing check);
5. the capability is registered and its live manifest declares `uses.notices`.

The checks are required; their order only decides which of them the log names. Any definite failure deletes the row inside the claim transaction and commits, exactly as the existing drop rule does, so a later grant never revives a queued row; a row for a moved grant (new destination) is deleted the same way. A database error in a check is not a failure: the row stays and the pass moves on (it is retried, or pruned at 24 hours). The grant check is not part of the claim query: a row that fails would then never be claimed and never deleted. Everything after the checks is the existing path: `session_here`, `bind_turn`, `send_start`, `send_end` with the wire text `<capability>: <text>` and `OutboundRich::default()`, `mark_sent`. No adapter change is needed, no `Features` flag and no new loop.

A revoke that commits while a row is between its grant check and its `send_end` does not stop that one delivery (no lock is held on the grant). That is the documented in-flight notice (CN21, risk 607).

### 4.8 Erasure and removal

- **Principal.** `erase_principal_rows` calls `notice_grant::delete_for_principal(&mut tx, user)` and adds `notice_grants_removed` to `PrincipalEraseCounts`. The user's queued `direct` rows are `hook_notice` rows of the principal and already go with `hook_notices_removed`.
- **Conversation.** `erase_core` calls `notice_grant::delete_for_conversation(&mut *tx, instance, ref)` next to the `hook_notice` delete and adds `notice_grants` to `EraseCounts`. A grant is removed with its destination; the same user's grants to other conversations stay.
- **Capability delete.** `delete_capability` deletes `notice_grant` rows of that name in its transaction (it does so whether or not the manifest row existed). Queued `direct` rows for it are deleted by the worker on its next pass (no grant). Re-registering the name starts with none.
- **`uses.notices` removed.** Nothing is deleted. The route answers `403 not_declared` and the worker deletes queued `direct` rows. Grants stay and are honoured again if the flag is restored before they expire; the user's consent belongs to that installed capability and an operator toggle should stop it without erasing it.
- **Channel instance deleted.** Grants whose destination instance is gone stay until they expire or the user turns them off; they never match a send (step 2) and the list still shows them as "sent to another conversation". Accepted (risk 607).
- **Restore.** A restored dump resurrects grants like any other row (the INSTALL "After a restore" statement covers it).

### 4.9 The metric and the audit reasons

`kubeclaw_capability_notices_total{outcome}` is a `CounterVec` in `crates/coordinator/src/gateway/notices.rs`, rendered from `crates/coordinator/src/metrics.rs` next to the self-erase counter, with the six series present at 0 from start (spec decision on the name and the label values: the name follows `kubeclaw_capability_cancel_notices_total`, a different feature). Outcome per answer: `queued` (`202 queued`), `duplicate` (`202 duplicate`), `rate_limited` (`429`), `not_granted` (the empty `404`, whatever the cause), `invalid` (any `400`, `413` or body-read timeout), `not_declared` (the `403` of the flag). Refusals of the shared token checks (`401`, other `403`) are counted by the existing `kubeclaw_gateway_requests_total{route="notices"}` and are not repeated. There is no counter for the chat command: its audit rows are the record.

Audit reasons: existing `notice_queued` (allow) and `notice_rate_limited` (deny) for sends, written by `insert_notice_audit` with `via = channel:<destination instance>`; new `notice_granted` and `notice_revoked` for grants, `invoke` verb, `notice-grant:<capability>` resource, `allow`, `via` `self`. A not-granted send is counted and not audited, so the audit table stays bounded against a misbehaving capability.

### 4.10 The SDK client

In `crates/capability-sdk/src/gateway.rs` (feature `gateway`):

```rust
pub struct Notices { /* http, gateway_url, service_token */ }
impl Notices {
    pub fn new(http: reqwest::Client, gateway_url: impl Into<String>, service_token: impl Into<String>) -> Self;
    pub fn set_service_token(&self, service_token: impl Into<String>);
    pub async fn send(&self, notice: &Notice) -> Result<NoticeStatus, GatewayError>;
}
#[non_exhaustive] pub struct Notice { pub principal: String, pub text: String, pub dedupe_key: Option<String> }
impl Notice { pub fn new(principal: impl Into<String>, text: impl Into<String>) -> Self;
              pub fn with_dedupe_key(self, key: impl Into<String>) -> Self }
#[non_exhaustive] pub enum NoticeStatus { Queued, Duplicate }
```

The service token goes in `x-kubeclaw-delegation`, marked sensitive, as `Tasks` does. `principal` is a `String` so the crate takes no new dependency (spec decision). Errors: the empty-bodied `404` is the new variant `GatewayError::NotGranted` ("no active grant for this user, or the user is gone: indistinguishable on purpose; ask the user whether they still want notices"), produced only by `Notices`; `429` stays `RateLimited {code: "rate_limited", retry_after}`; `403 not_declared`, `400 invalid_text` and `400 invalid_request_error` stay `Refused {status, code, message}`; a `202` whose `status` is not `queued` or `duplicate` is a malformed response. No retry, no queue, no caching. `Tasks`, `TaskDelegation` and `AgentRuns` map errors exactly as before (a test pins it). The crate README, the feature table in `lib.rs` and the CHANGELOG SDK entry gain the client.

### 4.11 The reference vehicle

`reference/capability-echo` gains a test-only tool `send_notice` (listed only with `KUBECLAW_ECHO_TEST_TOOLS=1`, like `start_scoped_run`), with arguments `principal`, `text` and optional `dedupe_key`. It builds a `Notices` client from the gateway URL and the pod's `KUBECLAW_ECHO_SERVICE_TOKEN`, calls `send` and returns `queued` or `duplicate` as text, or an `isError` result naming the typed error (`not_granted`, `rate_limited <seconds>`, or `<status> <code>`). The echo crate's SDK dependency gains the `gateway` feature. The cluster tests register echo with `uses.notices: true`, mint its service token with the CLI and read the delivered text from the HTTP test adapter's `/unsolicited` inbox. The wire text there is `echo: <text>`.

## 5. HA notes

- The grant table, the outbox and the budget are in Postgres; no process holds a grant. The command, the route and the worker can run on any replica in any mix.
- The route's transaction and the hook-notice enqueue take the same advisory lock key, so two replicas cannot both pass the budget count.
- The worker claims with `FOR UPDATE SKIP LOCKED` as before; two replicas never send one row. The grant check and the scope evaluation run on the replica that claimed the row.
- Migration `0130` makes this a `stop` release in active mode (scale to 0, apply, scale up); in single mode there is nothing extra. An older coordinator reads a manifest that carries `uses.notices` as declaring nothing for that capability, so upgrade every replica before registering a manifest with the flag. During a rolling upgrade an older replica answers `404 not_found: unknown path` to `POST /v1/notices` (it has a body, so the SDK reports a refusal, not `NotGranted`) and does not know `/notices` (the text goes to the model as an ordinary message), so finish the upgrade before telling users about the command.
- No new loop: `supervise.rs` is unchanged, and its list pins stay green.

## 6. Compatibility

- **Gateway.** A new route; nothing existing changes. The task routes keep their behaviour through the two new parameters of the shared checks.
- **Manifests.** `uses.notices` is additive; manifests that do not declare it serialise byte-identically.
- **Chat.** A message that begins `/notices` and fits the 160-byte bound is now consumed instead of reaching the model. A user who typed it as ordinary text gets the usage reply.
- **SDK.** Additive; `GatewayError` is `#[non_exhaustive]`, so a `match` already needs a wildcard.
- **Hook notices.** Unchanged for rows with `hook` other than `direct`. The worker's signature gains the policy engine.
- **Schema.** One new table; no existing column changes.

## 7. Checks made while writing this spec

- **The grant cannot be made by anything but the user.** The only writer of `notice_grant` is the `/notices on` handler, reached through `Admit::Notices`, which is built from the verified inbound text before any model, hook or tool runs. No builtin tool, hook result, gateway route or admin route writes it, so a prompt-injected model has no way to create one. The model can only ask the user to type the command (risk 606).
- **The capability learns nothing about users without a grant.** Every refusal after the manifest check is one empty `404` with no audit row, and `202`, `202 duplicate` and `429` need a live grant, an existing destination and a user in scope.
- **The scope lock is live.** Both the route and the worker evaluate `invoke capability:<name>` at the destination instance, so removing the user's role, disabling the user, narrowing the channel's ceiling or lowering its trust stops notices without touching the grant.
- **No audit noise.** The non-auditing evaluation means a refused send writes nothing; only queued sends, budget refusals, grants and revokes write rows.
- **The 404 is not a revoke signal.** It covers expiry, revoke, a deleted destination and a user out of scope. The author guide tells capabilities to ask the user whether they still want notices on a `404`, not to assume a revoke.
- **No core text under a capability's name.** Expiry is silent: the user is not sent a "your notices ended" line, because that would be core-authored text under no capability prefix or, worse, under one. The expiry date is in the confirmation and in the list, and a capability sees its sends answer `404`.
- **Group safety.** `on` and the list refuse in a group, so no grant points at a conversation with other members through the command. A direct conversation that later gains members is a channel concern the existing conversation kind already covers.

## 8. Docs to change

- `docs/capability-author-guide.md`: the "Declare `uses`" list gains `notices`; a new section next to 5o-1 ("Notices from your own clock": the consent model, the route, the body, the answers and the exact `400` texts, the dedupe key and its 24 hour window, the 404-means-ask rule, the sanitising and the shared hourly budget, the SDK `Notices::send`, that expiry is silent, that a capability named `all` cannot be granted); 5j "What KubeClaw does not do for you" and the 5o-1 "Accepted limits" gain a sentence that a direct notice reaches only the conversation the user chose. The existing sentences stay (`docs_hook_notices.rs` pins "there is no principal-to-channel routing") and gain the exception after them; the manifest reference (5r) lists `uses.notices`.
- `docs/INSTALL.md`: an "Upgrading to capability notices (migration 0130)" subsection (a `stop` release, upgrade every replica before registering the flag, rollback is the pre-upgrade dump); a "Capability notices" subsection beside "Hook notices" (the opt-in, the three locks, the command and the texts, the 90 day expiry, the shared budget, the audit reasons, the worker checks, revocation timing, erasure); the "Erasing a person" list and the conversation erase text name the grants; the metrics table row for `kubeclaw_capability_notices_total{outcome}`.
- `docs/channel-adapter-guide.md`: the command list in section 14 gains `/notices` (whole message, direct for `on` and the list, keep it unmodified and show the reply); the unsolicited-End paragraph says a capability's text can now arrive from a user's grant.
- `CHANGELOG.md` `[Unreleased]`: the `stop` marker, Added entries for the flag, the command, the route and the SDK client, and the migration.
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (one migration, no variable, one route, one command, one metric), the narrowed "No principal-to-channel routing" statements, and risks 605 to 608 (8.1 below). `docs/scenario-gaps.md`: the cross-cutting gap on hooks reaching the user notes the direct route. `docs/DOC-TESTS.md` and the gate files: `docs_capability_notices` in `e2e/gate/no-cluster.txt` and `baseline-durations.txt`, the cluster file in `affected.map` (the gateway, the channel, the store and the echo rules select it).
- Pins that move: `e2e/tests/docs_governance.rs` (the loop to `608`, the highest-risk assertion and the feature comment) and `e2e/tests/docs_runtime_safety.rs` (the same number), edited together.
- No admin route and no `/v1/notices` in OpenAPI or ADMIN-API: `docs/ADMIN-API.md` is not touched, and `docs/openapi.json` gains only the manifest property `notices` (the generated document embeds the manifest schema, so it is regenerated). `docs_admin_api.rs` and `docs_openapi.rs` stay green; `docs_capability_notices.rs` asserts that `docs/openapi.json` does not mention `/v1/notices`.

### 8.1 Accepted risks

Four entries, numbered from the next free number at implementation (605 at the time of writing; read `docs/PROJECT-STATE.md` before editing and renumber on a rebase). Exact headings:

| # | Change |
|---|---|
| 605 | **Capability-written notices are unreviewed and the model never sees them (capability notices).** A direct notice is text the capability chose, at a time it chose, with no turn that triggered it. It does not pass through `on_turn_reply` or any guard (the carve-out of hook notices extends to this source), and the model never sees it, so it cannot launder an instruction into context but a user can be phished or spammed by it, and a reply the user types to it reaches a model that has no context for it. The controls are the three locks, the `<capability>: ` prefix, the 500 character cap, the 20 per hour budget, the 90 day expiry and `/notices off`. |
| 606 | **A user can be talked into turning notices on (capability notices).** The grant is a chat command only the user can send, but a model, a tool result or another person can ask the user to send it, as they can for `/secret`. The reply states what was granted, where, until when and how to stop. A grant needs the operator's opt-in and the user's scope, so the exposure is limited to capabilities the operator installed for that user. |
| 607 | **A revoke or an expiry does not stop everything at once (capability notices).** One delivery already past the worker's grant check can follow a revoke (no lock is held on the grant). Expiry is silent: the user gets no message and the capability learns only from a `404` that is also what a revoke and a deleted destination look like. A grant whose destination channel instance was deleted stays until it expires or the user turns it off. Grants are in the database and come back with a restored dump. |
| 608 | **A capability learns who granted it, and direct and hook notices share one budget (capability notices).** A capability that knows a user's principal id (it receives it in identity tokens) can find out whether that user granted it by sending: `202` or `429` means yes, the empty `404` means no, expired, revoked or out of scope. That is the consent signal itself and no other user data is returned. A capability's direct sends consume the same 20 per hour that its hook notices use, so a flood of one starves the other for that user. |

## 9. Tests

Each guard has a control. Requirement ids appear only in this spec and in the docs test, never in a test name.

### 9.1 Unit

- `crates/coordinator/src/capability_notice.rs`: `parse_command_table` (the four forms; case of the command and the words; `@bot` of 1 and of 64 characters and of 65; tabs and runs of spaces; a name with an upper-case letter folded; `on all`, `on`, `off`, an extra word, a name that is not a slug; a 161 byte message is ordinary text; `/notices@` alone); `texts_are_the_fixed_strings` (every constant of 4.3 equals the documented string, with the placeholders); `expiry_date_is_utc_and_ten_characters`; `list_is_capped_at_twenty_lines_with_the_remainder_count`; `classify_grant_new_renewed_moved_and_expired`.
- `crates/coordinator/src/gateway/notices.rs`: `body_parse_table` (every fault of 4.5 with its exact text, the first-fault order, duplicate and case-folded duplicate keys, unknown keys ignored, `dedupe_key` of 0, 1, 128 and 129 characters and with a space, the principal as upper-case UUID); `dedupe_key_has_the_documented_shape` (a given key, a random one, differently cased principals map to one key, keys with colons); `outcome_labels_are_the_six_documented`; `retry_after_is_whole_seconds_between_one_and_3600`.
- `crates/coordinator/src/gateway/metrics.rs` and `mod.rs`: `route_label("/v1/notices") == Some("notices")`, `ROUTES` has 12 entries, and `every_route_records_one_request_outcome` lists `("notices", "POST", "/v1/notices")`; `forward_step.rs` lists `/v1/notices` among the unforwarded paths.
- `crates/store/src/notice_grant.rs`: `constants_are_the_documented_values` (`NOTICE_GRANT_DAYS == 90`). `crates/store/src/hook_notice.rs`: `direct_dedupe_key_builder`. `crates/store/src/registry.rs` and `crates/store/tests/uses_from_db.rs`: `uses_notices_round_trips_is_omitted_when_false_and_is_ignored_by_is_empty`. `crates/proto/tests/schemas.rs`: the capability schema accepts `uses.notices`, the tool schema refuses it.
- `crates/capability-sdk/src/gateway.rs` (local test server): `send_maps_queued_and_duplicate`; `send_maps_the_empty_404_to_not_granted` (and a 404 with a body stays `Refused`); `send_maps_429_to_rate_limited_with_retry_after`; `send_keeps_invalid_text_and_not_declared_as_refused`; `send_sends_the_token_in_the_header_and_never_in_an_error`; `tasks_and_agent_runs_error_mapping_is_unchanged`.
- `reference/capability-echo/src/main.rs`: `send_notice_is_listed_only_with_test_tools`; `send_notice_needs_the_service_token_and_string_arguments`.
- `crates/coordinator/src/hook_notice.rs`: `direct_check_order_is_documented_and_database_errors_leave_the_row` (a fake policy that errors).

### 9.2 Integration (real Postgres)

- `crates/store/tests/notice_grant.rs` (new): `one_row_per_pair_and_a_regrant_replaces_it`; `classification_is_new_renewed_or_moved`; `expiry_makes_a_row_absent_everywhere_and_the_prune_deletes_it`; `revoke_deletes_and_returns_the_names`; `list_is_active_rows_in_name_order`; `delete_for_conversation_leaves_other_destinations`; `delete_for_principal`; `capability_delete_removes_the_capabilitys_grants_in_its_transaction`; control: another capability's and another user's grants are untouched in each case.
- `crates/store/tests/migrations_capability_notices.rs` (new): the table, the primary key, the expiry check and the two indexes exist; the migration is `0130`.
- `crates/store/tests/hook_notice.rs` (extended): `direct_rows_share_the_hourly_budget_with_hook_rows` (19 hook rows plus one direct allowed, the next refused with one `notice_rate_limited` row); `concurrent_hook_and_direct_enqueues_cannot_exceed_twenty`; `the_same_key_for_two_users_is_two_rows`; `a_direct_row_is_erased_with_the_principal_and_with_its_conversation`.
- `crates/store/tests/principal_erase.rs` and `conversation_erase.rs` (extended): `principal_erase_removes_notice_grants_and_reports_the_count`; `conversation_erase_removes_only_grants_to_that_conversation`; both idempotent on a second run.
- `crates/coordinator/tests/capability_notices_command.rs` (new, the channel service with a fake sink and a real policy engine): `on_in_a_direct_conversation_grants_and_replies_with_the_fixed_text`; `on_again_in_the_same_conversation_renews`; `on_in_another_conversation_moves_and_says_so`; `on_is_refused_in_a_group_the_list_is_refused_in_a_group_and_off_works_there`; `on_is_refused_for_an_unknown_name_a_capability_without_the_flag_and_a_user_out_of_scope_with_one_text` (three cases, same text, no row); `on_all_is_refused`; `weak_channels_need_a_linked_identity_for_on_and_list_and_never_for_off`; `off_and_off_all_reply_the_same_with_and_without_a_row`; `off_works_from_a_conversation_other_than_the_destination`; `list_shows_expiry_and_here_or_elsewhere_and_hides_expired`; `a_disabled_user_is_not_intercepted_and_a_failed_status_read_is_identity_unavailable`; `the_command_is_never_a_turn_never_in_history`; `a_duplicate_delivery_is_answered_once`; `audit_rows_are_written_in_the_transaction_with_via_self`; control: an `on` refused by any check leaves no row and no audit row.
- `crates/coordinator/tests/capability_notices_route.rs` (new, the real gateway router, service token minted for the capability): `queued_notice_is_a_hook_notice_row_with_the_documented_key_and_audit_row`; `refusal_order` (a table: no token, wrong-kind token, no `uses.notices` is `403` even with a malformed body, then each `400` text, then a granted user); `every_no_grant_cause_is_one_empty_404` (never granted, expired, revoked, moved to a deleted instance, conversation erased, user disabled, user erased, role removed, channel ceiling lowered; byte-identical answers, no audit row, `not_granted` counted); `a_duplicate_and_a_429_are_answered_only_with_a_grant` (without a grant the same requests are the empty `404`); `duplicate_key_is_a_202_with_no_row_audit_or_count`; `the_21st_notice_in_the_hour_is_429_with_retry_after_and_one_audit_row` (with a mix of hook and direct rows); `the_scope_check_writes_no_authz_audit_row`; `text_is_sanitised_and_cut_to_500` and `empty_after_sanitising_is_invalid_text`; `an_oversized_body_is_413`; `a_turn_token_and_a_task_delegation_are_wrong_kind`; `the_route_cap_answers_429_concurrency_cap`; `two_gateway_states_on_one_database_agree` (a grant made through one replica is honoured by a send through the other).
- `crates/coordinator/tests/capability_notices_worker.rs` (new, fake sink and policy): `a_direct_row_with_a_live_grant_is_sent_as_an_unsolicited_end_with_the_wire_text`; one case per check that deletes the row (revoked, expired, moved, destination instance gone, conversation gone, user disabled, flag removed, capability deleted, scope lost), each with a control row of another user sent in the same pass; `a_later_grant_does_not_revive_a_deleted_row`; `a_policy_error_leaves_the_row_and_a_later_pass_sends_it`; `an_offline_instance_waits_and_expired_grants_are_pruned`; `hook_rows_are_unaffected_and_are_not_given_the_direct_checks`; `the_text_is_in_no_model_request_and_no_message_row`.
- `crates/coordinator/tests/gateway_pipeline.rs`: the route table and the shared checks still behave for the task routes with their new parameters.
- Unchanged and green: `docs_admin_api.rs`, `docs_openapi.rs`, `docs_derived.rs` (it now sees the schema property `notices` in the author guide).

### 9.3 Cluster e2e (the e2e profile; compile-checked where written, run on the cluster only)

- `e2e/tests/capability_notices.rs` (new; echo registered with `uses.notices: true`, its service token minted by the CLI, the HTTP test adapter): `grant_then_send_delivers_to_the_granted_conversation` (the user sends `/notices on echo` in a direct conversation and sees the `ON_NEW` text; echo's `send_notice` is answered `queued`; `/unsolicited` shows `echo: <text>` after one worker tick; no model message and no `message` row contains the text; an `authz_audit` row `notice:echo` / `notice_queued` and one `notice-grant:echo` / `notice_granted` exist); `without_a_grant_the_send_is_not_granted`; `off_stops_sends_and_deletes_queued_rows` (a notice queued while the adapter is stopped is gone after `/notices off echo`, and nothing arrives on reconnect); `a_group_conversation_refuses_on`; `a_user_without_the_capability_role_cannot_grant`; `losing_the_role_after_granting_stops_sends` (the role binding removed through the admin API, then the send is `not_granted`); `the_21st_send_is_rate_limited`; `a_second_conversation_moves_the_destination`; `user_erase_and_conversation_delete_remove_grants`; `capability_delete_removes_grants_and_a_new_registration_starts_empty`. Every test calls `ensure_control_plane()` and runs with `--test-threads=1`, and waits for the worker with the overlay's test tick, never a fixed number of seconds.
- `e2e/tests/docs_capability_notices.rs` (no cluster, in `e2e/gate/no-cluster.txt`): the author guide section and its `Declare uses` entry, the INSTALL subsections, the metric row and the migration subsection with the `stop` rule, the channel adapter guide command, the CHANGELOG entries, risks 605 to 608 by their exact headings with the numbers read from the file, the status row and the "Current numbers" bullet, the fixed texts of 4.3 and the `400` texts of 4.5 compared with the source constants, the words and identifiers public docs avoid over the new text, and no requirement id in a shipped document.
- `e2e/gate/affected.map` maps the gateway, channel, store and echo sources to `capability_notices`.

## 10. What is not built

- A web page and an API for grants (a "Notices" tab in the approval UI, `GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability`). Chat covers list and revoke from any conversation, and erasure covers the rest; the admin routes, the OpenAPI document and the UI repository are untouched. A page can follow with a user-scoped route.
- Hooks that tell a capability a grant was made or revoked. A capability learns from the answer to a send; a grant and revoke hook can be added later.
- Group grants and notices to a group conversation. The grant is one user, one direct conversation.
- A configurable expiry, a per-capability or per-user budget, and a separate budget for direct sends. The 90 days and the shared 20 per hour are fixed constants.
- A message when a grant expires, and a reminder before it does.
- Routing a notice to a channel other than the one the user chose. The destination is the conversation of the latest `/notices on`; there is still no principal-to-channel routing.
- Notices from a task delegation, a turn token or any credential other than the capability's own service token.
- A counter for the chat command, a counter of grants, and a page or CLI for operators to list grants. An operator who needs to remove one deletes the capability's flag (stops the sends) or erases the user or conversation.
- A capability named `all` holding a grant (the word is reserved in the command).
- A guard or review pass over notice text.
