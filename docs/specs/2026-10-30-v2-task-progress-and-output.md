# v2 background task progress notes and final-output spill (`background.reporting`)

Status: approved (auto-develop; design coherence review passed, revisions R0-R6 merged, controller spec-time notes applied).
Cycle 4 of the second scenario-gap programme (`docs/scenario-gaps.md`, cross-cutting gap 5, part **5a**). Date 2026-10-30.
Base: `v2` @ `9479f898` (drafted against `ab2faf76`; reconciled with gaps 1, 2 and 3, see the last section). Part 5b (task join) is
a separate follow-on cycle with its own spec; nothing here depends on it.

## 1. Problem

Scenario 8 (an nmap scan of an IP range) runs as a background tool Job for hours and produces a large XML report;
scenario 3 (web search with subagents) runs several background tasks. Today:

- A tool Job has no way to say where it is. `kubeclaw/list_tasks` shows `progress: null` for every Job because the only
  progress route, `POST /v1/tasks/:external_id/progress`, needs a capability SERVICE token and refuses Job delegations
  (pinned by e2e `progress_is_refused_for_a_tool_job_task`).
- A Job's result is its container log, one JSON value, read with a cap of `BACKGROUND_LOG_LIMIT_BYTES` = 8 MiB
  (`crates/coordinator/src/jobs/k8s.rs:108`, under the kubelet's 10 MiB log rotation). A longer log fails the task with
  `tool output too large` (`TOOL_OUTPUT_TOO_LARGE`). The log cannot carry more, so a spill needs a second channel.
- No workload can create a `blob` row; the only upload path is the channel adapter's `/v1/blobs`.
- A Job reaches only the broker and DNS. It reaches the workload gateway through the broker's `kubeclaw-gateway`
  passthrough catalog entry (`http://broker/kubeclaw-gateway`, `GATEWAY_CATALOG_ID`), which buffers request bodies up to
  `PROXY_MAX_BODY_BYTES` = 8 MiB (`crates/broker/src/proxy.rs:203`).

The gap is restated. It is no longer "progress/partial results, output spill, join". It is: **progress notes plus
final-output spill. Partial-result streaming is not built, and the join is cycle 5b.** The wording in `docs/scenario-gaps.md`
(cross-cutting #5 and the scenario 8 bullet) is updated to say so (section 6), and the non-goals above pin it.

## 2. Goals and non-goals

Goals:
- A manifest flag `background.reporting: true` that gives a background tool Job a task-mode delegation and the gateway URL
  even when it declares no `uses.*`.
- `POST /v1/tasks/self/progress`: one short note, shown by `kubeclaw/list_tasks` (same limits as capability progress).
- Chunked output upload `POST /v1/tasks/self/output?offset=` and `POST /v1/tasks/self/output/finish`, up to
  `KUBECLAW_TASK_OUTPUT_MAX_BYTES` (default 32 MiB, `1..=64` MiB), stored as one `text/plain` blob of the task's channel
  instance.
- At delivery: a 16 000-character preview for the model, the full file bound to the conversation (so it has an
  `att_<12 hex>` handle) and sent to the user as an attachment.
- One precedence rule for log result versus uploaded output; cleanup of staged chunks; erasure; reference vehicle,
  conformance, docs, tests at three levels.

Non-goals:
- **Partial-result streaming.** A Job cannot publish a partial result; the output is final, once, at the end.
- **Task join / `task_group` / `kubeclaw/join_tasks`** (cycle 5b). Delivery stays one follow-up per task.
- Spill for foreground Jobs or capability tasks (capabilities can already return resource blocks up to 16 MiB); non-text
  outputs; a second output per task; resumable upload across tasks.
- Raising `BACKGROUND_LOG_LIMIT_BYTES`, changing `PROXY_MAX_BODY_BYTES`, or any broker change.
- A new quota kind, a new principal-wide staging cap, or metrics (the task routes have none today).
- Putting the output through `kubeclaw.on_tool_result` guards (accepted limit, section 8). A guard that withholds or replaces the
  Job's result does suppress the output (D15); a guard never inspects it.
- A `Features` flag or any proto change: the file reaches the user as an ordinary `AttachmentRef` on the follow-up's End, gated by
  the existing `Features.attachments`. (`Features` uses 1-10; this spec adds nothing, 11 stays free.)

## 3. Decisions

| # | Decision |
|---|---|
| D1 | A Job-side route keyed by the delegation's `task_id` claim, `POST /v1/tasks/self/progress`; a Job can touch only its own task. |
| D2 | Opt-in manifest flag `background.reporting: true`; one flag enables progress and output. No flag, no new token or reachability. |
| D3 | The spill is an upload through the gateway (not a larger log cap, not a shared volume). |
| D4 | Chunked upload: chunks of at most 4 MiB because the broker proxy body cap is 8 MiB; no broker change. |
| D5 | The upload is `text/plain; charset=utf-8`, valid UTF-8 as a whole; one finished output per task. |
| D6 | Own cap `KUBECLAW_TASK_OUTPUT_MAX_BYTES`, default 32 MiB, `1..=64` MiB, independent of the large attachment tier. |
| D7 | Storage: `task_output_chunk` while staging; one `blob` row plus `task.output_sha256/output_size` once finished. |
| D8 | Result precedence is the single rule in 4.6; the output is attached in every terminal case that reaches delivery. |
| D9 | The model sees the header and at most 16 000 characters of the output; the user gets the whole file; later tools get the handle. |
| D10 | The blob is bound to the conversation by reference in the SAME transaction as `inject_result`, even when the channel strips attachments. |
| D11 | Cleanup is a status sweep, not a delete inside each terminal transition (complete, inline timeout, sweeper timeout, user and admin cancel, tool/capability removal, disabled principal, principal erase, conversation delete trigger). |
| D12 | The self routes have their own admission function, not `admit_caller` / `admit_session`. |
| D13 | The reference tool `tool-slow` gets a `report` mode with a 503 retry loop. |
| D14 | Join (5b) is out of this spec. |
| D15 | A guard verdict other than pass on the Job's result (withheld or replaced) suppresses the output: no preview, no attachment ref, no binding. The columns are still cleared by the flip. |
| D16 | `on_task_complete` sees the stored result text (`OUTPUT_RESULT_TEXT` when the output took precedence), never the spilled file and never the preview. |
| D17 | A follow-up for a failed or timed-out task keeps gap 2's typed `tool_failures`; the output rides the same End as an attachment ref, labelled as a failed run. |

(spec decision) marks below are choices the approved design left open.

## 4. The interface

### 4.1 Declaration and delegation

Tool manifest (`crates/proto/schemas/manifest-tool.schema.json`): `background` gains an optional boolean
`reporting` (default false); `additionalProperties: false` and `required: ["deadline_seconds"]` are unchanged, so
`reporting` is only expressible on a background tool.

```json
"background": {"deadline_seconds": 3600, "reporting": true}
```

Store: `registry::BackgroundDecl { deadline_seconds: u32, #[serde(default, skip_serializing_if = "std::ops::Not::not")] reporting: bool }`
(it stays `Copy` and `deny_unknown_fields`; `skip_serializing_if` keeps today's JSON for a non-reporting tool); column
`tool_manifest.background_reporting BOOLEAN NOT NULL DEFAULT false` (section 4.5). The upsert in
`crates/store/src/registry.rs` gains the column (a 17th bind is fine). **The select lists cannot simply gain a column:** both tuple
row types that read `tool_manifest` are already at sqlx's 16-tuple limit (`ToolRow`/`TOOL_COLUMNS` in `crates/store/src/registry.rs`,
`ToolManifestSqlRow` in `crates/coordinator/src/turn/tools.rs`; `run_as_uid`/`run_as_gid` were folded to make room). The pair
`background_deadline_seconds` + `background_reporting` is therefore folded into ONE value, the same way `run_as` is:
`CASE WHEN background_deadline_seconds IS NULL THEN NULL ELSE jsonb_build_object('deadline_seconds', background_deadline_seconds,
'reporting', background_reporting) END`, parsed by a small `background_from_db` (warn and ignore on an out-of-range deadline, as
`tool_from_row` does today). `jobs::ToolManifestRow` keeps `background_deadline_seconds: Option<i32>` and gains
`#[serde(default)] background_reporting: bool` (every struct literal of it, about twenty in tests, gains the field; the compiler
finds them). The admin registration path (`admin/registry_routes.rs`) and `task::cancel_removed_tools` (which tests only
`background_deadline_seconds IS NOT NULL`) are unchanged: narrowing `reporting` never cancels a running task (4.2 step 5).
`background_warnings` (`admin/validation.rs`) is unchanged.

Runner (`crates/coordinator/src/task/background.rs::start`, `crates/coordinator/src/turn/delegation.rs`,
`crates/coordinator/src/jobs/k8s.rs`):
- `job_task_delegation` (`turn/delegation.rs:42`, called from `start_inner` at `task/background.rs:558`) gains a `reporting: bool`
  argument and mints the task-mode delegation when `!uses.is_empty() || reporting`; its three test call sites (`delegation.rs`
  ~155-203) take the new argument. Claims are unchanged: `sub` = principal, `via = tool:<name>`, `mode = task`,
  `task_id`, channel instance, conversation ref, depth 1, `epoch = Some(0)`; ttl = effective deadline + 60 s.
- The k8s runner (`jobs/k8s.rs`) already mounts the delegation (Secret `kubeclaw-bg-token-<task>`, key `delegation`, file
  `/var/run/kubeclaw/delegation`) whenever one was minted (`delegation_mounted`). It sets `KUBECLAW_DELEGATION_TOKEN`
  (secretKeyRef; the condition at ~791) when `uses.embeddings || uses.chat || uses.attachments || background.reporting`, and sets
  `KUBECLAW_GATEWAY_URL` (the `kubeclaw-gateway` entry's `ANTHROPIC_BASE_URL`, i.e. the passthrough base; the loop at ~1411-1423)
  when `uses.attachments || background.reporting`. Both names are already in `RESERVED_DELEGATION_ENVS` (`jobs/mod.rs:20`). The
  run-time collision check (~1403) is unconditional, and the registration-time check (`reserved_env_collisions`,
  `admin/registry_routes.rs:266`) covers EVERY tool, so a `reporting` tool needs no new collision rule.
- `gateway_operation_base_url` (`jobs/k8s.rs:543`) takes the full declared label instead of a `uses_key` and formats its own
  missing-entry text (tests at ~5737-5767 pass the labels). For `reporting` the error text is its own: `tool declares background.reporting but the catalog has no 'kubeclaw-gateway'
  entry` (and `the 'kubeclaw-gateway' catalog entry has no ANTHROPIC_BASE_URL base_url_envs key` unchanged). Existing
  callers pass `uses.embeddings`, `uses.chat`, `uses.attachments`; their texts are unchanged. A tool that declares both
  `uses.attachments` and `reporting` gets one `KUBECLAW_GATEWAY_URL` (the map insert is idempotent) and the `uses.attachments`
  text wins when the entry is missing (it is checked first). The `GATEWAY_URL_ENV` doc comment stops saying "for a
  `uses.attachments` tool".
- A reporting-only tool has an **empty `uses`**. The gateway therefore refuses its token everywhere except the self routes
  and whatever `uses.*` it also declares: `/v1/attachments/*`, `/mcp`, `/v1/messages`, `/v1/embeddings`,
  `/v1/chat/completions` check the live `uses` (`not_declared`); `/v1/tasks/:external_id/*` require a service token
  (`wrong_kind`).

### 4.2 Self-route admission (`admit_self`)

A new function in `crates/coordinator/src/gateway/tasks.rs`, separate from `check_kind_and_via` / `admit_caller` (those are
capability-service-only, require `mode == service` and `uses.tasks`) and from `admit_session` (whose task-mode branch answers a
missing or ended row with an audited `401 task_ended`, not the empty `404` the Job needs). It reuses `authenticate`, `refuse`,
`task_id_of`, `task_claims_consistent` and `task::running_task` from `gateway/mod.rs` and the store. Pipeline, in order, for all
three routes:

1. In-flight permit (`state.permits`; none free is `429 concurrency_cap`), then `authenticate` (bad token `401`).
2. Token shape: `mode == task`, `via` is `tool:<name>` with a non-empty name, `depth == 1`, `task_id` is a UUID. Else
   `403 wrong_kind` (mode), `403 via_unknown` (via), `401 invalid_token` (task_id). Refusals after a verified `sub` write
   the deny row with `refuse(...)` under resource `task:<task_id>` (the token's own, signed task).
3. Principal exists and is active (`task::principal_is_active`); else `403 principal_disabled`.
4. Live row: `task::running_task(task_id)` (status `running` AND `deadline_at > now()`), `source == "job"`, and
   `task_claims_consistent` (`gateway/mod.rs:663`: the row's principal equals the token's `sub`, the row's channel instance
   equals the token's, and for `depth == 1` the token's `via` equals `via_label("job", capability)`), so a token's `task_id`
   can only ever address the row of its own principal, instance and tool. A missing, ended, non-job or inconsistent row is an **empty `404`** (no body, no audit
   row; the Job should stop reporting).
5. Live manifest `registry::get_tool(name)`: absent is `403 via_unknown`; `background.reporting` not true is
   `403 not_declared` (deny row). Narrowing the manifest while a task runs therefore stops its reporting on the next call
   (the spec 2026-10-07 D7 rule: the declaration is re-read, a re-registration does not cancel the task).
6. The route's own work. Only after 1-5 is any body read.

No policy grant is needed (as for attachments, A14): declaring `reporting` is the opt-in. No quota. No nested-call budget
(these routes are not workload-to-workload calls).

### 4.3 Routes

The gateway router (`gateway/mod.rs:1025`, `router(state)`) registers the three routes with the static segment `self`:
`POST /v1/tasks/self/progress`, `POST /v1/tasks/self/output`, `POST /v1/tasks/self/output/finish`, each with
`.fallback(method_not_allowed)`, and the router doc comment lists them. The router sets no `DefaultBodyLimit`: handlers take the
raw `Body` and read it with `read_capped_body_with(state, headers, body, cap)` (`gateway/wire.rs:157`), so the route body limit
IS the explicit cap of each handler (chunk route: 4 MiB + 1024, see below); no layer needs raising.

**Overlap with the capability routes (verified at plan time).** `/v1/tasks/:external_id/{complete,delegation,progress}` already exist,
and `self` satisfies `valid_external_id`. axum 0.7.9 / matchit 0.7.3 give a static segment priority over `:external_id` AND
backtrack from it (verified with a scratch crate on the repo's `Cargo.lock`, and again in the plan's pre-flight scan):
`/v1/tasks/self/progress`, `/self/output` and `/self/output/finish` reach the self handlers, while `/v1/tasks/self/complete`,
`/self/delegation`, `/v1/tasks/SELF/progress` and `/v1/tasks/selfie/progress` still reach the `:external_id` (capability) handlers.
The router builds without a conflict panic. The earlier draft of this section said matchit does not backtrack, so a capability
task whose external id is `self` would also lose `complete` and `delegation`; that premise was wrong. `self` is still a reserved
external id, but the reservation protects `progress` only: a capability task named `self` could never report progress, because
`/v1/tasks/self/progress` is routed to the self handler. `parse_task_meta` therefore returns the new `MetaError::ReservedId` for `self`
(ASCII case-insensitive), alongside the existing `job:` prefix refusal, and the task is born cancelled like any refused creation.
The `/v1/task-self/...` fallback is moot and not used. The router test builds `gateway::router(state)` with the three new routes
beside the three `:external_id` routes (a route conflict panics at build; `router` takes a `GatewayState`, so the test uses the existing
`GatewayState::try_new` test construction in `gateway/mod.rs` tests), and an integration test sends requests through the built router
asserting that `/v1/tasks/<id>/complete`, `/delegation`, `/progress`, `/self/complete`, `/self/delegation`, `/SELF/progress` and
`/selfie/progress` reach the capability handlers while `/v1/tasks/self/progress|output|output/finish` reach the self handlers.
Why: removes an ambiguity the design did not cover without moving the approved paths.

**Common errors** (gateway Anthropic-shape body, `Reason`): `401 invalid_token`, `400
invalid_request_error`, `403` as in 4.2, `413 request_too_large`, `408 request_timeout` (slowloris, `body_read_timeout`),
`429 concurrency_cap`, `500` internal. Two new `Reason` variants carry the output-specific refusals: `OutputTooLarge` (413,
`request_too_large` type, code `output_too_large`) and `OutputBusy` (503, `api_error` type, code `output_busy`, with
`Retry-After: 5`). Each new variant needs a row in `Reason::parts`, `Reason::openai_type` and the exhaustive table test in
`gateway/error.rs` (which has no wildcard and counts 40 reasons today), and the `Retry-After` header rendering must include
`OutputBusy`. The conflicts below that carry a machine-readable field (`409` with `size`, `400 empty_output` /
`output_not_utf8`) use a plain JSON body, not the Anthropic shape, because the Job needs the field.

#### `POST /v1/tasks/self/progress`

Request: `Content-Type: application/json`, body `{"note": "<string>"}`, at most 4 KiB (`PROGRESS_BODY_CAP_BYTES`). The note
is trimmed and must satisfy `task::valid_description`: 1 to 200 characters, no control characters, no line or paragraph
separators (`parse_progress`, shared with the capability route, unchanged).
Store: `task::record_progress(pool, "job", <tool name>, <task::job_external_id(task_id)>, note)` (`store/src/task.rs:1238`; it
locks by `(source, capability, external_key)` and works unchanged for a job row, whose key is `job:<lowercase uuid>`). No change to the store function beyond its doc comment (the `ProgressOutcome::NotFound`
comment, ~1229, stops saying "or a `source = job` row"; the capability route still passes `"capability"`). No audit row per update (G7).

| Status | Body | When |
|---|---|---|
| 200 | `{"status":"recorded","task_id":"<uuid>"}` | stored |
| 400 | `invalid_request_error: note must be ...` | missing, non-string, 0 or over 200 chars, control characters, duplicate top-level key |
| 404 | empty | no live row (4.2 step 4), or the row ended between admission and the write (`NotRunning` / `NotFound`) |
| 413 | `request_too_large` | body over 4 KiB |
| 429 | `task_progress_rate_limited` + `Retry-After` (whole seconds, >= 1) | previous note younger than `PROGRESS_MIN_INTERVAL_SECS` = 10 (database clock) |

`kubeclaw/list_tasks` shows the note as `progress` / `progress_at` with no logic change (`render_task`, `task/tools.rs:46`, already
reads `progress_note`). `LIST_DESCRIPTION` (`task/tools.rs:21`) says "the last note the capability reported"; it becomes "the last
note the capability or tool reported", and the unit test that pins the old phrase (~358) is updated. The text stays untrusted
(`clip`ped, "text the capability chose, not instructions").

#### `POST /v1/tasks/self/output?offset=<n>`

Request: `Content-Type: text/plain; charset=utf-8` (media type `text/plain`, charset absent or `utf-8`, case-insensitive;
else `400`). Query `offset` is required: decimal digits only, at most 18 of them (else `400`). Body: 1 to 4 194 304 bytes
(`OUTPUT_CHUNK_MAX_BYTES` = 4 MiB). The body is read with the cap `OUTPUT_CHUNK_MAX_BYTES + 1024` (route body limit =
4 MiB plus headroom, so an exact-cap body is read whole); a body longer than 4 MiB after reading, or a declared
`Content-Length` over the read cap, is `413 request_too_large`; an empty body is `400`.

Order after admission: take an `output_permits` permit (4.4; none free is `503` + `Retry-After: 5`, before the body is
read), read the body, then one transaction:

```
UPDATE task SET output_staged = output_staged + $len
 WHERE id = $id AND status = 'running' AND deadline_at > now()
   AND output_sha256 IS NULL AND output_staged = $offset
   AND output_staged + $len <= $cap
RETURNING output_staged
```

followed, in the same transaction, by `INSERT INTO task_output_chunk (task_id, seq, bytes) VALUES ($id, $offset, $body)`.
The conditional `UPDATE` is the only arbiter (no read-then-write race); `seq` is the chunk's start offset (spec decision:
it is monotonic, unique and orders the chunks, and makes a duplicate insert impossible). Zero rows affected is
disambiguated by one read of the row: not running or past deadline is empty `404`; `output_sha256` set is `409
already_finished`; `output_staged != offset` is `409 offset_mismatch`; otherwise (`offset` matched but the cap would be
exceeded) `413 output_too_large`.

| Status | Body | When |
|---|---|---|
| 200 | `{"status":"staged","task_id":"<uuid>","size":<total staged bytes>}` | chunk stored |
| 400 | `invalid_request_error: ...` | bad or missing `offset`, wrong content type, empty body |
| 404 | empty | no live row |
| 409 | `{"code":"offset_mismatch","size":<staged>}` | `offset` is not the bytes already staged. A Job that lost a response resumes by sending the chunk at `size` |
| 409 | `{"code":"already_finished"}` | the output was already finished |
| 413 | `request_too_large` | body over 4 MiB |
| 413 | `output_too_large: the task's output would exceed the operator limit` (`Reason::OutputTooLarge`) | `size + len > KUBECLAW_TASK_OUTPUT_MAX_BYTES` (nothing stored) |
| 503 | `output_busy: ...` (`Reason::OutputBusy`) + `Retry-After: 5` | both `output_permits` taken |

Chunks need not end on a UTF-8 boundary; UTF-8 is checked once, at finish.

#### `POST /v1/tasks/self/output/finish`

Request: no body expected; any body up to 1 KiB is read and ignored (a larger one is `413`). Take an `output_permits`
permit first (`503` + `Retry-After: 5` when none is free), then one transaction:

1. Lock the task row `FOR UPDATE`; not running or past deadline is empty `404`; `output_sha256` set is `409 already_finished`
   (the write below is also guarded by `WHERE output_sha256 IS NULL`).
2. `output_staged = 0` is `400 empty_output`.
3. Read the chunks `ORDER BY seq`, check that `seq` values are contiguous and sum to `output_staged` (else `500`), assemble
   in memory (at most the cap), validate UTF-8. Invalid is `400 output_not_utf8`.
4. On `empty_output` or `output_not_utf8`: delete the chunks and set `output_staged = 0` in the same transaction before
   answering, so the Job can start again from offset 0 (spec decision: otherwise the task's staging is stuck for good).
5. Success: `sha256` of the bytes; `INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes) VALUES (<task's
   channel instance>, $sha, 'text/plain', octet_length($bytes), $bytes) ON CONFLICT (channel_instance_id, sha256) DO UPDATE
   SET created_at = now()` (same dedupe as `attachment::insert_blob`); set `task.output_sha256`, `task.output_size`,
   `output_staged = 0`; delete the chunks; write one `authz_audit` allow row (resource `task:<id>`, via `tool:<name>`,
   reason `task output finished: <n> bytes`); commit.

| Status | Body | When |
|---|---|---|
| 200 | `{"status":"finished","task_id":"<uuid>","size":<bytes>,"sha256":"<64 hex>"}` | stored |
| 400 | `{"code":"empty_output"}` / `{"code":"output_not_utf8"}` | steps 2-3 |
| 404 | empty | no live row |
| 409 | `{"code":"already_finished"}` | a second finish (a Job whose first response was lost treats this as success) |
| 503 | `output_busy` + `Retry-After: 5` | both permits taken |

The handle is not returned to the Job: it only exists once the blob is bound to a message at delivery (4.7).

### 4.4 Limits and environment

| Name | Value | Notes |
|---|---|---|
| `OUTPUT_CHUNK_MAX_BYTES` | 4 194 304 | one chunk; half the broker's `PROXY_MAX_BODY_BYTES` (8 MiB) |
| route read cap | `OUTPUT_CHUNK_MAX_BYTES + 1024` | chunk route only |
| `KUBECLAW_TASK_OUTPUT_MAX_BYTES` | default 33 554 432 (32 MiB); accepted 1 048 576 ..= 67 108 864 | strict digits, no suffix; out of range or non-numeric refuses startup with the variable name in the message. Lives in `BackgroundConfig` (`task_output_max_bytes: u64`) beside `scratch_max_mib`, read by `parse_bounded_seconds` like the other strict-digits knobs; added to `config.rs` `ALL_VARS` test list (~705); the `BackgroundConfig` struct literal in the config tests (~1586) gains the field. The gateway needs the value too: `GatewayState` gains `task_output_max_bytes` set by a `with_task_output_max_bytes` builder, wired where the binary builds the gateway state (`bin/kubeclaw-coordinator.rs:905`) from `config.background` |
| `OUTPUT_PERMITS` | 2 | `GatewayState.output_permits: Arc<Semaphore>` (beside `permits` and `completion_permits`, with a test hook like `with_completion_permits`); held by a chunk write (from before the body read to commit) and by a finish (assembly). `try_acquire`, never queued; exhausted is `503` + `Retry-After: 5` |
| progress | 1..200 chars, one per 10 s, 4 KiB body | unchanged capability limits |
| model preview | 16 000 characters (`MODEL_RESULT_MAX_CHARS`) | 4.7 |
| `read_attachment` | refuses an item over 5 MiB (`attachment_too_large_to_read`) | unchanged; a tool reads the file through `GET /v1/attachments/:handle` with `uses.attachments` |

The `blob.size` CHECK (64 MiB, migration 0059) is the hard ceiling the 64 MiB maximum respects.

**Worst cases (documented in INSTALL).** Staged bytes in Postgres are bounded per task by the cap and globally by
`KUBECLAW_BACKGROUND_JOBS_MAX` (default 32, `1..=1000`) times the cap: 32 jobs x 32 MiB = 1 GiB at defaults (a per-user bound
is `MAX_RUNNING_TASKS_PER_PRINCIPAL` = 20 running tasks x cap). This is the stated global bound; no separate global staged-bytes
counter is built (below). Finished outputs awaiting delivery are `blob` rows of the same sizes. Memory: at most 2 chunk
bodies of 4 MiB (the permits) and at most 2 finish assemblies, each holding the chunks plus the assembled copy (two to
three times the cap, so up to 192 MiB at the default cap, 384 MiB at 64 MiB). A finish may transiently hold a third copy while the driver encodes the `INSERT` parameter; the figure is documented as "two to
three times the cap". There is no extra global staged cap (spec decision: the permit bounds memory, the job cap bounds disk, and a third
knob has no use case yet).

### 4.5 Table and migration

One migration, `crates/store/migrations/0061_task_progress_output.sql` (the latest on disk is `0060_hook_notice.sql`; the
implementer re-checks the number at merge time and renames nothing else). Content:

```sql
ALTER TABLE tool_manifest
    ADD COLUMN background_reporting BOOLEAN NOT NULL DEFAULT false,
    ADD CONSTRAINT tool_manifest_reporting_needs_background
        CHECK (NOT background_reporting OR background_deadline_seconds IS NOT NULL);

ALTER TABLE task
    ADD COLUMN output_staged BIGINT NOT NULL DEFAULT 0
        CHECK (output_staged >= 0 AND output_staged <= 67108864),
    ADD COLUMN output_sha256 TEXT CHECK (output_sha256 ~ '^[0-9a-f]{64}$'),
    ADD COLUMN output_size BIGINT CHECK (output_size > 0 AND output_size <= 67108864),
    ADD CONSTRAINT task_output_shape CHECK ((output_sha256 IS NULL) = (output_size IS NULL)),
    ADD CONSTRAINT task_output_job_only
        CHECK (source = 'job' OR (output_staged = 0 AND output_sha256 IS NULL));

CREATE TABLE task_output_chunk (
    task_id UUID   NOT NULL REFERENCES task (id) ON DELETE CASCADE,
    seq     BIGINT NOT NULL CHECK (seq >= 0),
    bytes   BYTEA  NOT NULL CHECK (octet_length(bytes) BETWEEN 1 AND 4194304),
    PRIMARY KEY (task_id, seq)
);

-- the status sweep (4.6): only rows with staging or a pending output are in it
CREATE INDEX task_output_cleanup_idx ON task (ended_at)
    WHERE output_staged > 0 OR output_sha256 IS NOT NULL;
-- the orphan-sweep exemption (4.8) and the delivery lookup
CREATE INDEX task_output_sha256_idx ON task (output_sha256, channel_instance_id)
    WHERE output_sha256 IS NOT NULL;
```

Locking note in the header (as for 0053): the new `task` columns are metadata-only (a constant default); each ADD
CONSTRAINT takes a brief ACCESS EXCLUSIVE lock and scans `task` once. `crates/store/tests/migrations.rs` gains the
new column and table assertions (and the `tool_manifest` CHECK: `reporting` without a deadline is refused); `TaskRow` and `COLS` do NOT change (spec decision: the output columns are read by two
small functions, `task::load_output` and the finish/chunk statements, so the ~30 `TaskRow` literals in tests stay valid).

### 4.6 Lifecycle, cleanup and result precedence

**Lifecycle.** `running` (staging allowed) -> terminal. Staging and finish are refused (empty `404`) once the row is not
`running`. A finished output stays on the row until delivery clears it.

**Cleanup is a status sweep (spec decision, and a requirement of this design: the terminal transitions are `complete_task` (both
the result and its inline deadline timeout), `timeout_overdue`, `cancel_owned_task`, `admin_cancel_task`,
`cancel_removed_capabilities`, `cancel_removed_tools`, `cancel_disabled_principal_jobs`, the principal-erase cancel, and the
`conversation_cancels_tasks` SQL trigger; each would need the same chunk delete, and a transition added later would silently
leak. One sweep covers all of them and the trigger).** `task::sweep_task_output(pool, limit)` runs in
`task/sweep.rs::sweep` as a new step after `cancel_disabled_principal_jobs` and before `notify_capabilities`, batched with
`SWEEP_BATCH` (100), `FOR UPDATE SKIP LOCKED`, driven by `task_output_cleanup_idx`:
- rows with `output_staged > 0 AND status <> 'running'`: delete their `task_output_chunk` rows, set `output_staged = 0`;
- rows with `output_sha256 IS NOT NULL AND status = 'cancelled'`: set `output_sha256 = NULL, output_size = NULL` (the blob is
  left to the orphan sweep).
`SweepReport` (`Default, PartialEq, Eq`; fields `timed_out`, `capability_removed`, `tool_removed`, `principal_disabled`, `notified`)
gains `output_chunks_dropped: u64` and `outputs_cleared: u64` (the tick logs only a non-default report).
The sweep never touches a `running` row, so an in-flight upload is untouched; the row lock serialises it with a concurrent
chunk write (which needs `status = 'running'`). Staged chunks of an ended task are therefore held for at most one tick (5 s)
plus any backlog. Rows that reach `undeliverable` or `refused` are cleared inside `end_delivery` (`store/src/task.rs:1080`, the one function behind
`mark_undeliverable` / `mark_refused`), in the same statement that ends delivery (`output_sha256 = NULL, output_size = NULL,
output_staged = 0`; any chunks were already dropped because those rows are terminal and swept).

**Result precedence (one rule, spec decision on its implementation).** The task's status and result come from the Job
exactly as today, with ONE change:

> If the log result is `JobResult::Error { exit_code: 0, .. }` (the log was too large, was not one JSON value, or was not
> valid UTF-8, and the process exited 0) AND the row has a finished output, the task COMPLETES (`completed`,
> `is_error = false`) with the single text block `the tool's result is in its attached output`
> (`background_text::OUTPUT_RESULT_TEXT`). In every other case the status and result are the Job's. A finished output is
> attached at delivery in every case that reaches delivery; when the task is `failed` or `timed_out` the attachment is
> labelled as a failed run.

Implementation:
- `jobs/k8s.rs::log_read_to_result`: the two "too large" arms keep the process's real `exit_code` instead of the fixed
  placeholder `1` (otherwise exit 0 and "too large" cannot be told apart). Effect on existing behaviour: a NON-zero exit
  with an over-cap log now reads `tool exited <real code>: tool output too large`; exit 0 with an over-cap log previously
  read `tool exited 1: ...` and now reads `tool exited 0: tool output too large` when there is no output. Tests at
  `k8s.rs` ~6715-6745 are updated, and the helper test at ~5032 keeps passing because gap 2 classifies a platform failure by its
  fixed TAIL text (`from_job_error_tail`), never by the exit code (`tool_unavailable` stays). `tests/background_jobs_runner.rs`
  (~275) feeds a fake `JobResult::Error { exit_code: 1, .. }` and is unaffected. (Design versus code: the design assumed the exit
  code was available; the two "too large" arms used the placeholder `1`.)
- `task::complete_task` (`store/src/task.rs:558`) becomes a thin wrapper over a shared core with a `prefer_output: bool`; `finish_with` in
  `task/background.rs` passes `matches!(result, JobResult::Error { exit_code: 0, .. })`. Inside the locked transaction, when
  `prefer_output` and `output_sha256 IS NOT NULL`, the stored content is the `OUTPUT_RESULT_TEXT` block and `is_error` is
  false; the preview, outbox event text (`result_text_of`) and audit use that content. The gateway `complete` route and every
  other caller keep `prefer_output = false`. The result text the `on_task_complete` outbox row snapshots
  (`result_text_of`, `store/src/task_event_outbox.rs`) is therefore `OUTPUT_RESULT_TEXT` in this case (D16, section 9).
- The sweeper's `timed_out` path (`timeout_overdue`, and the inline timeout inside `complete_task`) is unchanged: the row
  keeps its finished output (neither statement touches the output columns), and `build_injection`'s fixed timeout text
  (`JOB_TIMEOUT_RESULT_TEXT`, `core_text`, never guarded) is delivered with the output attached under the failed-run label.
  Unfinished chunks are discarded by the sweep. The supervisor's other failure paths (`Decision::Fail`: pod lost, could not be
  run; a `start_background` `Err`, which gap 2 maps to the per-call `the tool could not be run`) all build
  `failed_result(...)` with `exit_code: 1`, so `prefer_output` is false and the task is `failed`; a finished output, if any,
  is attached as a failed run.
- A `cancelled` row never delivers, so its output is cleared (above) and never attached.
- A non-zero exit with a finished output stays `failed` (stderr tail) with the output attached as a failed run. Gap 2's typed
  failure is unchanged by the output: the follow-up End still carries `tool_error` (failed job) or `tool_timed_out`
  (`build_injection`, `task/delivery.rs:71`), and the output is an attachment ref on the same End (D17).

### 4.7 Delivery: model preview, user attachment, binding

Note: a joined group delivers all members' outputs in one follow-up per `2026-10-30-v2-task-join.md` section 4.7.

Everything below runs in the existing follow-up path (`task/delivery.rs`: `run_followup` at 423, `build_injection` at 71,
`finish_injection` at 123; `turn/mod.rs` `run_turn_body` around the `inject_result` call at ~2229).

1. `run_followup` calls the new `task::load_output(pool, id) -> Option<{sha256, size}>` (the queue read stays metadata only;
   `TaskRow`/`COLS` are untouched).
   When present it reads the first 64 000 bytes of the blob (`attachment::fetch_blob_prefix(pool, instance, sha, 64000)`,
   a `substring(bytes from 1 for 64000)` select, so a 64 MiB blob is never loaded), cuts a trailing partial UTF-8 character,
   and keeps the first 16 000 characters. A missing blob logs a warning and delivers without output.
2. `build_injection(row)` stays pure; the preview is attached afterwards. `TaskInjection` (`turn/mod.rs:3422`, which already
   carries `core_text` and gap 2's `failure`) gains `output: Option<OutputPreview { sha256, size, handle, text, chars, failed }>`.
   The handle is `attachment_handle::handle_for(sha256)` (`att_` + 12 hex).
3. `finish_injection` builds the model text as: the task header, a newline, the output block, a newline, then the existing
   truncated result text. The output block is outside the 16 000-character result budget (like the header, spec decision:
   a long normal result must not push the handle out of the text):
   - completed: `output attached as <handle> (<size> bytes, text/plain); first <k> characters follow:` + newline + preview;
   - failed or timed out: `output from a failed run attached as <handle> (<size> bytes, text/plain); first <k> characters follow:` + newline + preview
     (spec decision on the exact failed wording).
   `<k>` is the actual preview length in characters. When the whole output fits, the text still says `first <k>` (one fixed
   form). The model therefore sees at most 16 000 characters of the output plus the header lines; it never sees the file (the
   tool author guide says so, section 6).
   **Guard verdict (D15).** `finish_injection(inj, images_enabled, verdict)` gets the `on_tool_result` verdict computed in
   `run_turn_body` before the flip (a timed-out task is `core_text` and skips the guard, so its verdict is pass). For a withheld
   or replaced verdict the output block is not written, no ref is queued and the binding below is skipped, but the flip still
   compares and clears the output columns. `FinishedInjection` gains `output: Option<OutputFlip { sha256, bind }>` for the flip.
4. The attachment name is `output.txt` (completed) or `output-failed.txt` (failed, timed out). The mime is `text/plain`
   (the stored row's mime if a deduped blob stored another, mapped to `application/octet-stream` outside `ALLOWED_MIME`,
   the same rule as `store_outbound_attachments`).
5. **Binding.** `store::task::inject_result` (`store/src/task.rs:1117`, today `(pool, id, conversation, assistant_content,
   tool_content)`) gains `output: Option<OutputFlip<'_>>` (`sha256` the preview was built from, and `bind`, false under D15). Its flip
   statement is extended: `UPDATE task SET delivery_status = 'delivered', delivered_at = now(), result_content = NULL,
   output_sha256 = NULL, output_size = NULL WHERE id = $1 AND delivery_status = 'pending' AND conversation_id = $2 AND
   output_sha256 IS NOT DISTINCT FROM $3 RETURNING id, channel_instance_id`. After the synthetic assistant and tool message
   rows are inserted, when `output` is `Some` and `bind`, `attachment::bind_attachments(&mut tx, assistant_id,
   channel_instance_id, &[sha])` (`store/src/attachment.rs:189`) binds the blob to the synthetic ASSISTANT message of the pair (`ord` 0), in the SAME transaction. A mismatch of
   the expected sha (output finished or erased between the read and the flip) is `AlreadyHandled`: the turn fails with the
   existing generic error, the row stays `pending` and is deferred, and the retry reads fresh state. `BlobGone` rolls the
   whole transaction back (cannot happen: the orphan sweep exempts the blob, 4.8, and erasure clears the columns, which fails
   the comparison first). The design's `bind_outbound_existing` is not needed: `bind_attachments` already takes a
   transaction, locks the blob `FOR UPDATE` and inserts the binding (design versus code).
   The binding is unconditional with respect to the channel: it happens in the same transaction as the flip even when the
   channel does not advertise `Features.attachments` (the sink's `apply_features` later turns the ref into a "not shown" note), so
   the handle resolves (`GET /v1/attachments/:handle`, `kubeclaw/list_attachments`, `kubeclaw/read_attachment` for items up to 5 MiB)
   for every later turn of the conversation.
6. **Sending to the user.** `FinishedInjection.rich` is a `TurnRichState` (`turn/rich.rs:104`, seeded into the turn at
   `turn/mod.rs:2248` and read back at ~2427); it gains a `bound: Vec<AttachmentRef>` list (by reference: `uri =
   blob:sha256:<sha>`, `name`, `mime`, `size`, `sha256`) and `into_parts` returns it (its callers adapt), consumed by
   `finish_turn` (`turn/mod.rs:264`), which puts them first in `OutboundRich.attachments`. They consume one of
   `MAX_TURN_ATTACHMENTS` (10) slots, so `add_delivery`'s slot check counts `bound.len()` too, and none of
   `MAX_TURN_ATTACHMENT_BYTES` (10 MiB, which bounds bytes held in memory; a bound ref holds none). The store-failure branch of
   `finish_turn` (which today returns `attachments: Vec::new()`) keeps the bound refs, since they need no store call. Existing
   `apply_features` gating (`channel/sink.rs:554`) stays: for a session without `Features.attachments` the ref is dropped and
   the user sees the text, the "attachment not shown" note and the handle in the model's prose only. The ref survives the
   `OutboundRich { tool_failures: trail.failures(), ..out.rich }` merge at `turn/mod.rs:3027`, so it rides the same End as gap
   2's failures. Where the End is the error branch (~3040, `..Default::default()`) or a covered turn's reply guard replaced or
   withheld the reply (staged rich content is dropped), the ref is not sent; the blob stays bound and the handle works. If the
   send fails the task is still `delivered`, as for any End.
7. The adapter fetches the file with the existing `GET <blob base>/v1/blobs/<sha256>`. A blob over 5 MiB takes one of
   `MAX_LARGE_READS` (4) permits and gets `503` with `too many concurrent large downloads` when they are taken; the
   adapter guide says to retry (section 6).

The `kubeclaw.on_tool_result` guard still runs on the raw Job result only (4.6 text), before `inject_result`; hook notices
(gap 3) read from that guard's result are unaffected.

### 4.8 Orphan sweep exemption

`attachment::sweep_orphaned_blobs` (1 hour grace, run opportunistically from the blob upload handler, `blob.rs:477`) gains
`AND NOT EXISTS (SELECT 1 FROM task t WHERE t.output_sha256 = b.sha256 AND t.channel_instance_id =
b.channel_instance_id AND t.delivery_status IN ('none','pending'))`, served by `task_output_sha256_idx`. A finished output
therefore survives while the task runs and until delivery. After delivery the blob is bound to a message and follows the
message lifecycle (deleted with the conversation). A cancelled task's columns are cleared by the status sweep within a tick,
after which its blob is reclaimed by the next orphan sweep after the grace.

### 4.9 Erasure

- `store::conversation::erase` (conversation deletion, `crates/store/src/conversation.rs` task scrub) and
  `principal_erase` (`crates/store/src/principal_erase.rs`) extend their task scrub: `output_sha256 = NULL, output_size =
  NULL, output_staged = 0`, and `DELETE FROM task_output_chunk WHERE task_id IN (<the same task set>)` in the same
  transaction (the task rows are scrubbed in place, never deleted, so `ON DELETE CASCADE` does not fire). The scrub
  predicate in `principal_erase` (`WHERE ... AND (description <> '[erased]' OR ...)`) gains `OR output_sha256 IS NOT NULL OR
  output_staged > 0`. Clearing the columns also lifts the orphan-sweep exemption. The blob of a still-undelivered output is NOT in the set the
  conversation erase deletes in its transaction (that set is built from `message_attachment`), and `principal_erase` deletes no
  blobs at all, so such a blob is reclaimed by the next `sweep_orphaned_blobs` after the 1 hour grace (accepted limit, section 8).
  The `hook_notice` and `task_event_outbox` scrubs added by gaps 3 and the task-complete hook sit beside these statements and
  do not overlap.
- The `running` tasks these paths cancel are cancelled before the scrub in the same transaction; the Job loses its row and
  gets empty `404`s.
- An already-delivered output is a bound blob and is handled by the existing message/blob erase.

### 4.10 Audit and metrics

- Audit: one allow row per finished output (4.3); deny rows for refusals after a verified `sub` (4.2); no row per progress
  note or chunk. Task terminal transitions are audited as today.
- Logs: `warn` for a missing blob at delivery, for a chunk-sum mismatch at finish (`500`), and for a failed sweep.
- Metrics: none (the task and gateway routes have no counters today; none are added).

### 4.11 Behaviour table

| Situation | Result |
|---|---|
| Tool without `reporting` calls a self route | `403 not_declared` + deny audit row; no token exists if it also declares no `uses.*` (no delegation env: the call cannot be made) |
| Capability or foreground-turn token calls a self route | `403 wrong_kind` |
| Job posts progress twice within 10 s | second is `429` with `Retry-After` |
| Job uploads 9 MiB in three chunks, finishes, prints 20 MiB of log | exit 0 + over-cap log + output: `completed`, result text `the tool's result is in its attached output`, output delivered |
| Same, but the Job exits 3 | `failed` (`tool exited 3: ...`), output delivered with the failed-run label |
| Deadline passes after finish | `timed_out`, fixed timeout text, output delivered with the failed-run label |
| Cancelled after finish | nothing delivered; columns cleared by the sweep; blob reclaimed later |
| Job never calls finish | staged chunks dropped after the task ends; result from the log as today |
| Channel lacks `Features.attachments` | the sink replaces the ref with its "attachments not shown" note; the model-visible text still names the handle; blob still bound and resolvable |
| `on_tool_result` guard withholds or replaces the Job's result | no preview, no ref, no binding (D15); columns cleared by the flip; the blob is reclaimed by the orphan sweep |
| Failed or timed-out task with a finished output | `failed` / `timed_out` as the Job decided, gap 2's `tool_error` / `tool_timed_out` on the End, and the output attached as `output-failed.txt` |
| `on_task_complete` hook with `include_result` on a spilled completion | sees `the tool's result is in its attached output`, not the file |
| Job calls a self route after cancel, completion or deadline | empty `404`; the Job should stop |
| Gateway output permits exhausted | `503` + `Retry-After: 5`; the reference tool retries (12 attempts) |

## 5. Reference vehicle and conformance

`reference/tool-slow` (a stand-in for a third-party tool; it depends on nothing of kubeclaw's) gains `arguments.report`:

```json
{"seconds": 1, "report": {"note": "scanned 3 of 12", "output_bytes": 9437184, "print_oversize": false}}
```

- `note` (optional): one `POST $KUBECLAW_GATEWAY_URL/v1/tasks/self/progress` with header `x-kubeclaw-delegation`; on `429`
  sleeps the `Retry-After` and retries once.
- `output_bytes` (optional, capped at 64 MiB): generates deterministic UTF-8 text (numbered lines) and uploads it in chunks of
  4 MiB to `/v1/tasks/self/output?offset=<n>`, then `POST .../output/finish`.
- **503 retry loop** (D13, a requirement, not an option): every chunk and the finish retry on `503`, sleeping `Retry-After`
  (default 5 s if absent), at most 12 attempts per request, then the tool reports the failure (a third-party tool author copies
  this loop; the tool author guide quotes it); `409 offset_mismatch` makes it resume from the
  returned `size`; `409 already_finished` on finish counts as success.
- `print_oversize: true` prints a JSON value over 8 MiB to the log (exercises precedence, 4.6); otherwise it prints the usual
  small JSON.
- The printed JSON gains `report: {progress_status, chunks, finish_status, retries_503, resumed}`.
The e2e tool `slow` (the registration of `tool-slow:e2e`) is switched to reporting the way `e2e/tests/background_jobs.rs:270-276`
already switches it to background: `UPDATE tool_manifest SET background_deadline_seconds = N` followed by `SET background_reporting
= true` (in that order: the `tool_manifest_reporting_needs_background` CHECK). A reporting-only tool has no `uses`. The
`tool-slow:e2e` image is rebuilt by the harness as for other reference changes (`reference/tool-slow/src/main.rs` already reads
`KUBECLAW_GATEWAY_URL` and `KUBECLAW_DELEGATION_TOKEN` for `fetch_attachment`, so `report` reuses the same `Env`).

Conformance: the capability conformance kit (`conformance/`) covers capabilities, not tool Jobs; no new check. The manifest
schema count/shape tests are updated (4.1). If a tool-manifest conformance sample exists for `background`, it gains a
`reporting: true` example; otherwise none is added.

## 6. Docs

- `docs/tool-author-guide.md`: line 61 and line 362 (`progress: null` / "Jobs have no reporting channel"), line 192 (8 MiB log cap:
  add "or spill through the output route"), line 518 (nmap example: replace "no progress channel" / "fails with `tool output too
  large`" with the reporting recipe and the 4 MiB chunk / 503 retry rules); a new subsection under `background` documenting:
  the flag, the three routes with their shapes and status codes, the env names `KUBECLAW_GATEWAY_URL` /
  `KUBECLAW_DELEGATION_TOKEN`, the 32 MiB default cap, UTF-8-only, `text/plain`, the precedence rule, and **what the model
  sees: the header plus a preview of the first 16 000 characters, never the file; the user gets the full file as an
  attachment, and a later tool with `uses.attachments` can fetch it by handle (`read_attachment` refuses items over
  5 MiB)**. It also says that a guard which withholds the result suppresses the output, and that `on_task_complete` sees only
  the result text.
- `docs/capability-author-guide.md` line 855 ("There is no progress for tool Jobs: a Job has no reporting channel."): replace with a
  pointer to the tool author guide (capability progress is unchanged).
- `docs/channel-adapter-guide.md` (blob section; the `503` row is at line 413): add that a `GET /v1/blobs/:sha` fetch may return
  `503` and **should be retried with backoff**, noting that a delivered task output can be up to 64 MiB and a task output above 5 MiB (size strictly greater than
  `MAX_ATTACHMENT_BYTES`) takes a
  large-download permit; the `503` row already lists the cause.
- `docs/INSTALL.md`: an env row for `KUBECLAW_TASK_OUTPUT_MAX_BYTES` in the "Operating background tool Jobs (G5c)" configuration table
  (line 2578 on; the variable list there says "Three coordinator variables" and becomes four) and beside `KUBECLAW_BACKGROUND_JOBS_MAX`
  in the main env table (line 1984), the worst-case storage and memory sentence from 4.4, and the note that a reporting Job
  needs the `kubeclaw-gateway` catalog entry.
- `docs/ADMIN-API.md`: the tool registration shape gains `background.reporting`; no task-shape change.
- `docs/specs/`: amend the non-goal/out-of-scope pointers in `2026-10-06-v2-background-tasks.md` (section 16 "Out of scope", the
  "partial results" line ~778), `2026-10-07-v2-background-tool-jobs.md` (non-goals line ~45, D8 line ~65),
  `2026-10-24-v2-tool-grants-and-task-progress.md` (non-goals line ~49, G6 line ~64) and `2026-10-28-v2-attachment-handles.md`
  (uploads non-goal ~39 and ~297) with "see `2026-10-30-v2-task-progress-and-output.md`". The pin tests quote some of these lines (below).
- `docs/scenario-gaps.md`: cross-cutting gap 5 (line 56, now titled "Background work: progress, output spill, join") is restated as
  "progress notes + final-output spill delivered; partial-result streaming is not built; the join is cycle 5b" with a `delivered:`
  paragraph in the style of gaps 2 and 3 (spec, plan, and the deviation: a gateway self route and chunked upload instead of
  "partial results"), and the scenario 8 bullet at line 195 ("No Job progress; 8 MiB output ceiling") is updated; the scenario 3 join
  bullet (line 108) stays (5b).
- `docs/PROJECT-STATE.md`, `CHANGELOG.md` `[0.1.0]` (the tag is unpublished, so entries go there).
- Code strings: `LIST_DESCRIPTION` in `task/tools.rs` (4.3), the `background` description in the manifest schema.

## 7. Testing

Tests at all three levels; changed behaviour updates existing tests.

**Unit**
- Router: `gateway::router(state)` builds with the three self routes beside the three `:external_id` routes, a capability
  `complete` / `delegation` / `progress` request still reaches its handler, and `/v1/tasks/self/progress` reaches the self handler
  (4.3, the matchit requirement).
- Self admission matrix (`admit_self`): wrong mode, `capability:` via, depth 2, bad `task_id`, disabled principal, ended /
  non-job / foreign-principal / foreign-instance row (empty 404), manifest absent (`via_unknown`), `reporting` false
  (`not_declared`), reporting true admitted.
- `parse_progress` reuse: bounds 1/200/201 chars, control characters, duplicate key; self progress stores with source `job`.
- Chunk route parsing: missing / non-digit / 19-digit `offset`, content-type variants, empty body, 4 MiB accepted, 4 MiB + 1
  rejected, read cap boundary.
- Config: `KUBECLAW_TASK_OUTPUT_MAX_BYTES` default, 1 048 576 and 67 108 864 accepted, 1 048 575 / 67 108 865 / `32MiB` /
  empty refused with the variable name.
- Permit exhaustion returns 503 with `Retry-After: 5` before the body is read (both chunk and finish).
- `log_read_to_result` keeps the real exit code in the too-large arms (updates the ~6683-6725 tests); `finish_with` passes
  `prefer_output` only for `Error{exit_code:0}`.
- `finish_injection` text: completed vs failed headers, `first <k>` equals actual length, output block outside the result
  budget, a 3-byte-character preview cut at 16 000 characters never splits a character, bound ref present with the right
  name.
- `job_task_delegation` mints for empty `uses` + `reporting`, not for empty `uses` alone; runner env contains
  `KUBECLAW_GATEWAY_URL` + `KUBECLAW_DELEGATION_TOKEN` for a reporting-only tool and not for a plain one; the missing-catalog
  error text names `background.reporting`.
- Registry rows: both 16-tuple readers (`ToolRow`, `ToolManifestSqlRow`) still compile and round-trip `background_reporting` through
  the folded value; an out-of-range deadline still ignores the declaration; `BackgroundDecl` without `reporting` serialises as today.
- `Reason::OutputTooLarge` / `OutputBusy` rows in the exhaustive `gateway/error.rs` table (status, type, code, `Retry-After` only
  on `OutputBusy`).
- `parse_task_meta` rejects `self` / `SELF`; near misses (`selfie`, `self-1`) stay legal; `gateway::router()` builds and a
  capability `complete` route still resolves.
- Manifest schema: `reporting` accepted with `deadline_seconds`, rejected alone or as a string; `BackgroundDecl` round trip.

**Integration (coordinator, real Postgres, fake runner)**
- Progress from a Job delegation is stored and visible in `kubeclaw/list_tasks`; rate limit; 404 after cancel.
- Chunk protocol: in-order chunks, `offset_mismatch` carries the staged size, a lost-response retry resumes, two concurrent
  chunks at the same offset (one wins, one 409), over-cap is 413 with nothing stored, a 9 MiB output assembles to the
  expected sha256 and the blob exists in the task's channel instance, `already_finished` on a second finish, `empty_output`
  and `output_not_utf8` reset staging.
- Cleanup: chunks of a completed, cancelled and timed-out task are dropped by the sweep; a RUNNING task's chunks are not;
  `idx` is used (EXPLAIN on the sweep query shows `task_output_cleanup_idx`); an `undeliverable` row clears its columns in
  `end_delivery`; the orphan sweep does not delete a pending output and does delete a cleared one past the grace.
- Gap 2/3 interplay: a failed task with an output yields an End with `tool_failures = [tool_error]` AND the attachment ref; a
  timed-out one `[tool_timed_out]` and the ref; a withheld / replaced guard verdict yields no preview, no ref and no
  `message_attachment` row but clears the columns (D15); the `task_event_outbox` snapshot for a precedence completion is
  `OUTPUT_RESULT_TEXT` and an `include_result` `on_task_complete` hook receives that text; a `Decision::Fail` / `start_background`
  `Err` task with a finished output is `failed` and attaches it; a notice-carrying `on_tool_result` guard on the same follow-up
  still queues its notice.
- Precedence: exit 0 + over-cap log + output completes with `OUTPUT_RESULT_TEXT`; exit 0 + valid JSON keeps the JSON and
  attaches the output; exit 3 stays failed with the failed label; timeout via the sweeper attaches the output;
  `complete_task` from the gateway route is unaffected (`prefer_output = false`).
- Delivery: the follow-up's synthetic result contains the header and a preview of exactly 16 000 characters of a 20 MiB
  output; `message_attachment` binds the blob to the synthetic assistant message in the same transaction as the flip
  (assert both or neither, including a forced failure after the flip); the binding exists when the test channel has no
  `Features.attachments` and the ref is stripped; the handle then resolves through `attachment_handle::resolve`; a sha
  mismatch between read and flip returns `AlreadyHandled` and leaves the row `pending`.
- Erasure: conversation delete and principal erase clear `output_*`, delete chunks, and lift the orphan exemption.
- Store: migration shape (columns, CHECKs, indexes, chunk FK cascade), `inject_result` signature change in existing tests.

**e2e (`e2e/tests/task_progress_output.rs`, real cluster, `ensure_control_plane()`; cluster cost: a `tool-slow:e2e` Job)**
- `a_reporting_job_posts_progress_that_list_tasks_shows`: tool-slow `report.note`, `kubeclaw/list_tasks` through a real turn
  shows the note.
- `a_job_output_over_the_log_cap_is_delivered_as_an_attachment`: 9 MiB+ output through the real broker passthrough in 4 MiB
  chunks, `print_oversize` log, completed task, the http test adapter receives one `text/plain` attachment ref, fetches it
  from `/v1/blobs/<sha>` and the sha256 matches; the follow-up text carries the 16 000-character preview.
- `the_output_handle_is_readable_by_a_later_tool`: the bound handle is fetched by a later `uses.attachments` call.
- `a_busy_gateway_gets_a_503_that_the_reference_tool_retries`: with the permits held (a test hook or concurrent uploads),
  tool-slow retries on 503 and still completes (the reference tool's retry loop is exercised end to end).
- `progress_is_refused_for_a_tool_job_task` (existing, `e2e/tests/background_jobs.rs:404`) keeps its meaning for the
  capability route and gains a self-route case: a tool Job that holds a delegation for another reason (`uses.attachments`) but
  has NO `reporting` gets `403 not_declared` on `/v1/tasks/self/progress` (a tool with neither has no token to try); `a_jobs_own_delegation_cannot_complete_tasks...` is unchanged.
- Docs pin `e2e/tests/docs_task_progress_output.rs`: asserts the new guide sections (flag, route paths, chunk size, 503 retry
  sentence in the adapter guide, the model-preview sentence in the tool author guide, the INSTALL env row) and the removed
  "Jobs have no reporting channel" wording. Existing pins that quote edited lines and MUST change in the same commit:
  `docs_tool_grants_task_progress.rs` (~50 "There is no progress for tool Jobs", ~96 "`progress: null`" / "Jobs have no reporting
  channel", ~122 the two spec pointer sentences) and `docs_egress_profiles.rs` (~67 and ~88 "no progress channel", "`tool output
  too large`" in the tool author guide section 11 and INSTALL). `docs_attachment_handles.rs` and `docs_small_interface_items.rs`
  are checked and updated if they quote the amended attachment-handles non-goal lines.
- The existing `progress_is_refused_for_a_tool_job_task` (~404) asserts the Job-key 404 and `"progress":null`; its second half
  (the `progress:null` listing) still holds for a tool that never reports, and its comment "a Job has no reporting channel" is
  reworded to "a capability token has no route to a Job's progress".
- `reference/tool-slow` unit tests (wiremock): progress with 429 then 200; chunking at 4 MiB boundaries; **503 then 200 on a
  chunk and on finish is retried and succeeds; 12 consecutive 503s report failure**; `offset_mismatch` resume;
  `already_finished` on finish is success.
- Gate: new and changed e2e files are mapped in `e2e/gate/affected.map` (the `crates/coordinator/src/gateway/*`,
  `crates/coordinator/src/task/*`, `crates/coordinator/src/turn/*`, `crates/store/src/*` and `reference/tool-slow/*` rules gain
  `task_progress_output`; check the `jobs/*` and `config.rs` rules too), `e2e/gate/baseline-durations.txt` gets the measured times of
  `task_progress_output` and `docs_task_progress_output`, and `e2e/gate/no-cluster.txt` lists `docs_task_progress_output`; the
  migration glob already selects `@full`. (The draft named `e2e/gate.sh` for the baselines; they live in the `gate/` files.)

## 8. Accepted limits and follow-ups

- **No partial results.** Progress is one 200-character note; there is no streaming of partial output to the channel.
- **Guards do not see the output.** `kubeclaw.on_tool_result` guards run on the raw Job result, not on the output preview or
  the file. A policy capability that must inspect or redact tool output cannot, for spilled output, until a follow-up passes the
  preview through the guard. The one thing a guard can do is suppress the whole output by withholding or replacing the result
  (D15). Operators who need inspection should not enable `reporting` for the tool. The same holds for `on_task_complete` (D16).
- **Chunk bytes live in Postgres.** Worst case `KUBECLAW_BACKGROUND_JOBS_MAX` x cap staged (1 GiB at defaults), plus finished
  outputs awaiting delivery; there is no global staged cap (4.4).
- **Finish memory** is two to three times the cap per finish (the chunks or the assembled copy plus the sqlx bind copy), two permits, so up to 192 MiB at the default
  cap and 384 MiB at 64 MiB; documented in INSTALL (4.4).
- **Orphan reclaim is opportunistic.** `sweep_orphaned_blobs` runs only when a channel adapter uploads a blob; the blob of a
  cancelled, erased, guard-suppressed or never-delivered task output is reclaimed on the next upload after the 1 hour grace
  (existing behaviour, risk R5 of the attachments spec). On an install whose adapters never upload, such blobs persist; accepted.
- **Delivery failures lose the file for the user, not for the conversation.** If the follow-up turn fails after the flip, ends in
  the error branch, has its reply replaced or withheld by a reply guard, or the send fails, the row is `delivered` and the blob is
  bound (handle works) but the channel never got the ref.
- **Text only, one output per task.** Binary output (a pcap) is not supported.
- **Reserved external id.** A capability task already stored with external id `self` loses its `complete` / `delegation`
  routes after upgrade (none known; creation of new ones is refused).
- **Exit-code message change.** An over-cap log now reports the real exit code (4.6).
- **5b (join)** is a separate cycle: `task_group`, `kubeclaw/join_tasks`, one follow-up for N tasks. It reuses nothing from
  this spec except that its group delivery will inject each member's output block the same way.

## 9. Reconciliation with gaps 1, 2 and 3

Base moved from `ab2faf76` to `9479f898` (gap 1 merge `a1706946`, gap 2 merge `bba700e8`, gap 3 merge `9479f898`). Each item
below is a change made to the draft or a confirmation that it needed none.

Code references refreshed (the merges inserted code ahead of them): `BACKGROUND_LOG_LIMIT_BYTES` `k8s.rs:107` -> 108; the
`log_read_to_result` tests ~6683-6725 -> ~6715-6745 (plus a helper test at ~5032 that classifies the too-large tail);
`gateway_operation_base_url` named at `k8s.rs:543`, its callers' loop at ~1411-1423, the token-env condition at ~791;
`capability-author-guide.md` ~854 -> 855; `INSTALL.md` env table ~1983 -> 1984 and the Operating section 2566-2580 -> 2578-2600;
`SweepReport` has a fifth field (`notified`) and the sweeper has a fifth step (`notify_capabilities`), so the new step goes
between the fourth and the fifth; the baselines the draft put in `e2e/gate.sh` live in `e2e/gate/baseline-durations.txt` and
`e2e/gate/no-cluster.txt`. Migration number fixed at 0061 (0060 is gap 3's `hook_notice`). No `Features` field is added (gap 2
took 10; 11 is free and unused).

Behaviour reconciled:
- **Gap 1 (`on_tool_call` argument guard).** No interaction. The self routes are gateway routes, not tool calls: nothing a Job
  posts passes `on_tool_call`, and the call that started the Job was guarded as today. Output is not an argument.
- **Gap 2 (typed failures).** (a) `build_injection` already sets `failure` for a failed job (`tool_error`) and a timed-out task
  (`tool_timed_out`); the follow-up End carries it AND the output ref (D17), the two ride different fields of `OutboundRich`.
  (b) Classification of a Job result is by the fixed tail text, so keeping the real exit code in `log_read_to_result` does not move
  `tool_unavailable`. (c) A task that completes through the precedence rule has no failure on its End: its Job log was unusable
  but its output is the result. (d) Background `JobRunner` `Err` paths (`start_background`, `Decision::Fail`) are already per-task
  `failed` results with exit code 1 (never `prefer_output`); gap 2's per-call `tool_unavailable` for the FOREGROUND runner is
  unrelated to spill, which is background-only. (e) A tool's `Features.tool_events` gating is by the sink and applies to the
  follow-up End as before.
- **Gap 3 (hook notices).** (a) `on_task_complete` notices go through `task/events.rs` `deliver_one`, which builds its payload from
  the outbox row's `result_text` snapshot taken in `complete_task`'s transaction; with the precedence rule that snapshot is
  `OUTPUT_RESULT_TEXT` (D16). The spilled file is never given to a hook. (b) `on_tool_result` notices on a follow-up are read in
  `run_turn_body` before `finish_injection`; a withheld verdict that suppresses the output (D15) does not suppress the notice
  (the guard's own result is untouched). (c) Erasure: gap 3 added a `hook_notice` delete and the outbox snapshot null before the
  task scrub; the new `output_*` scrub extends the same `UPDATE task` statements and does not reorder them. (d) A notice End
  carries empty `tool_failures` and no attachments, so it never competes with the output ref.
- **Draft corrections found against code.** The two tuple readers of `tool_manifest` are at sqlx's 16-column limit, so a plain
  extra column does not compile: fold (4.1). `finish_turn`'s store-failure branch drops attachments and the covered-reply drop
  would drop the ref: stated (4.7, section 8). `LIST_DESCRIPTION` has no "Jobs report no progress" wording: the real edit is
  "the capability" -> "the capability or tool" (4.3). The erase transaction does NOT reclaim an undelivered output blob (it only
  deletes blobs it found through `message_attachment`): corrected (4.9). A guard-withheld result must not leak the output through
  the attachment: D15, which also needs the flip to take an expected-sha plus a bind flag. `Reason` needs two new variants and the
  exhaustive table test (4.3). The gateway needs the cap and the permits in `GatewayState` (4.4).

Requirements carried to the plan (stated here so they cannot be dropped):
1. Confirm matchit/axum routing of `/v1/tasks/self/...` against `/v1/tasks/:external_id/...` with the router build test (4.3).
2. `log_read_to_result` keeps the real exit code in both "too large" arms (4.6).
3. Chunk cleanup is the status sweep, covering every terminal transition including the SQL trigger (4.6).
4. A finish holds two to three times the cap in memory; documented, bounded by two permits (4.4).
5. Orphan blob reclaim happens only on a later adapter upload; accepted and documented (section 8).
6. The reference tool's 503 retry loop and its tests (5, 7), and the adapter guide's "a `GET /v1/blobs/:sha` may return 503; retry"
   sentence (6).
7. The `message_attachment` binding is in the same transaction as the `inject_result` flip even when the channel strips
   attachments (4.7).
