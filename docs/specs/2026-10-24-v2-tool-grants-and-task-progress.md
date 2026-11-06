# v2 per-tool grants for capability tools, and a task progress note

Status: approved decisions G1-G8 (rulings recorded in section 3); design for implementation.
Date 2026-10-24. Branch `feat/tool-grants-task-progress` off v2 @ 8a2be6fe.

## 1. Problem

Two interface gaps remain from the "foundations, not features" audit. Both are about what the platform lets an operator or a
capability express, not about any content.

**Per-tool grants.** A capability tool is authorized by its capability only. A user holds `invoke capability:<name>` or does not, and
every tool the capability lists follows (`crates/coordinator/src/turn/tools.rs:249-260`; the author guide says so at
`docs/capability-author-guide.md:1357`: "You cannot give some users `query` and not `execute` with a KubeClaw role"). The workaround is
to split one capability into several, or to refuse inside the capability from the identity token. Registry tools (Jobs) already get
per-tool grants (`tool:<name>`); capability tools cannot.

**Task progress.** A capability task is invisible between "started" and "finished". `kubeclaw/list_tasks` shows `status`, `delivery`
and three timestamps (`crates/coordinator/src/task/tools.rs:34-47`) and nothing else, so a user asking "how far along is the scan?"
gets "running". The capability has the only knowledge of progress and no route to report it: the gateway task routes are `complete`
and `delegation` only (`crates/coordinator/src/gateway/mod.rs:1014-1021`). Progress was an explicit non-goal when tasks shipped
(`docs/specs/2026-10-06-v2-background-tasks.md:778`, section 16, "progress updates and partial results") and again for tool Jobs
(`docs/specs/2026-10-07-v2-background-tool-jobs.md:45` and `:1287`), where the reason is that a Job pod has no coordinator reporting
channel ("Job pods stay T3: broker plus DNS egress only", `:47-48`).

This spec adds two interfaces and nothing else: a finer grant shape the policy engine already almost supports, and one bounded text
slot a capability can write and the model can read. It is a foundation. Core ships no progress semantics (no percentages, no stages, no
partial results) and no catalogue of tool groups.

## 2. Goals and non-goals

Goals:

- A grant `capability:<c>/<tool>` that lets a principal see and call exactly that tool of capability `<c>`.
- Hierarchical matching for the `capability` kind only: `capability:<c>` and `capability:*` keep meaning "every tool of `<c>`", and cover
  `capability:<c>/<tool>` in matching, intersection and dominance.
- One gate: the turn loop evaluates the per-tool resource on every call, so a capability-level grant and a per-tool grant are decided by
  the same code.
- Audit volume for the existing capability-level case unchanged at listing time.
- `POST /v1/tasks/:external_id/progress {"note": "..."}` on the workload gateway: a capability reports one short free-text note on a
  running capability task.
- `kubeclaw/list_tasks` renders `progress` and `progress_at`.

Non-goals:

- A per-tool wildcard (`capability:c/*`) or any glob inside a tool name. The capability-level grant is the "all tools" grant.
- Per-tool grants for guard hooks, lifecycle hooks, credential exchange or the gateway `/mcp` route (G2). They stay capability-level.
- Per-tool grants for capability tools whose raw name falls outside the safe resource charset (G5).
- Hierarchy for any other kind. `tool:*` and `tool:kubeclaw/x` behave exactly as today.
- Progress for tool Jobs (`source = job`): no reporting channel (G6). A Job's `progress` and `progress_at` always render `null`. (superseded for tools declaring `background.reporting`: `2026-10-30-v2-task-progress-and-output.md`)
- Structured progress (percent, stage, partial results), a progress history, progress events pushed to the channel, or a progress note
  in the admin API's task views.
- A progress note that wakes the model or the user. It is read when the model calls `kubeclaw/list_tasks`, and only then.
- Any change to the identity-token claims or to `tools/list` (G3, section 4.4).

## 3. Decisions

| # | Decision |
|---|---|
| G1 | **Grant shape.** Hierarchical matching for the `capability` kind only. The pattern `capability:<c>` covers `capability:<c>/<tool>`; `capability:*` covers both `capability:<c>` and `capability:<c>/<tool>`. `matches_pattern`, `intersect` (returns the more specific of the two) and dominance (`first_uncovered`, which calls `matches_pattern`) all follow it. Every other kind is unchanged. A capability name cannot contain `/` (names are `^[a-z0-9_]+$`, `crates/coordinator/src/admin/validation.rs:15`), so no existing resource changes meaning. Property tests: `intersect` is symmetric and never widens. |
| G2 | **Where applied: the turn loop.** The model's tool list is filtered per tool; each tool-call re-authorization ALWAYS evaluates `capability:<c>/<tool>` (a capability-level grant covers it through the hierarchy). Guard-hook gating and the gateway `/mcp` route stay capability-level: a principal holding only per-tool grants does not have the capability's hooks applied on their behalf and cannot reach it through the gateway. Documented. |
| G3 | **D7 is not needed.** The question was whether `tools/list` needs identity claims to filter per user. It does not: listing already runs per user per turn and the filter is grant-based. D7 (`docs/specs/2026-10-04-v2-principal-claims.md:40`) concerns claims in identity tokens, not authorization. Section 4.4 has the evidence. |
| G4 | **Audit volume.** Listing first checks `capability:<c>` (one row, as today). Only if that is denied AND the principal's raw grants name some `capability:<c>/...` or cover `capability:<c>` (a channel ceiling or trust cap may have removed the latter) are per-tool checks made. The pre-check is only an optimisation; the per-tool check is the authority. |
| G5 | **Charset.** A per-tool grant can name only tools whose raw name matches the existing safe resource charset. Other tools need the capability-level grant. Documented. Resource validation (`valid_resource_string`) is unchanged. |
| G6 | **Writer.** Capability tasks only, via `POST /v1/tasks/:external_id/progress {"note": "..."}`, behind the same authentication pipeline as `complete`. Tool Jobs are not covered. (superseded for tools declaring `background.reporting`: `2026-10-30-v2-task-progress-and-output.md`) |
| G7 | **Rules.** 1..200 characters, no control characters (the task description rule); running tasks only (409 otherwise); latest wins; at most one update per task per 10 s (429); body cap 4 KiB; no audit row per update (an unknown id reuses the probe audit path of `complete`); migration adds `progress_note` and `progress_at`; the note is kept after the task ends. |
| G8 | **Model visibility.** `list_tasks` shows `progress` and `progress_at` for any status. The text is clipped and untrusted, with the same treatment as `description`. |
| G9 | **Ruling:** a tool whose raw name is outside the safe charset has no per-tool resource, so its call re-authorization evaluates `capability:<c>`. A principal with only per-tool grants therefore never sees such a tool (section 4.3). |
| G10 | **Ruling:** the per-tool resource uses the RAW tool name, the name the capability lists, not the qualified `cap__tool` the model sees. |
| G11 | **Ruling:** the note is trimmed before validation, as the task description is (`crates/coordinator/src/task/meta.rs:63-69`), and stored trimmed. |
| G12 | **Ruling:** success is `200 {"status":"recorded","task_id":"<uuid>"}`. Not 202: nothing is queued, the write is done. |
| G13 | **Ruling:** the 429 for a too-frequent update is a new `Reason`, `TaskProgressRateLimited`, carrying `Retry-After` in whole seconds (at least 1), the pattern of `ExchangeRateLimited` (`gateway/error.rs:203-207`, `:326-331`). |
| G14 | **Ruling:** an update past the task's deadline, but before the sweeper has marked it `timed_out`, is a 409 and does not itself transition the row (the sweeper owns that; `complete_task` transitions because it must discard a result). |
| G15 | **Ruling:** principal erasure and conversation erasure null `progress_note` and `progress_at` with the other task content (section 4.8). A capability-written note can carry user data. |
| G16 | **Ruling:** the admin API's task views are unchanged. |
| G17 | **Ruling:** task-result delivery is a third turn-loop-adjacent re-authorization and follows the single gate: migration 0053 adds `origin_tool` (named like `origin_turn_id`); delivery evaluates `capability:<c>/<origin_tool>` when it is set, else `capability:<c>`. |
| G18 | **Ruling:** no admin-time warning when a role or binding grants `capability:<c>/<tool>` for a capability that declares guard hooks (scope: interfaces only). It is an accepted risk (section 6) and the operator guide carries the warning sentence. |
| G19 | **Ruling:** the `valid_progress_note` alias is kept out: the store and the gateway call `valid_description` directly; the byte-identical CHECK regex plus a shared-table test pins agreement. |
| G20 | **Ruling:** the invariants are tested by a deterministic exhaustive loop over a named alphabet; no new dependency (`proptest` is not in the workspace). |
| G21 | **Ruling:** the body cap is `<= 4096` bytes accepted, `> 4096` rejected with 413. |
| G22 | **Ruling:** `PerTool` mode uses raw `effective_grants`; a ceiling-aware variant is not added (the cost is one extra dial; see 4.3). |

## 4. Design

### 4.1 Resource grammar (`crates/policy/src/resource.rs`)

Unchanged storage and validation. `valid_resource_string` (`crates/store/src/rbac.rs:499`) already admits one `/` in a name
(`safe_name_charset`, `rbac.rs:476-486`; the test at `crates/store/tests/rbac_roles.rs:48,73-76` pins `tool:kubeclaw/read_message` valid and
`tool:/y`, `tool:x/`, `tool:x//y` invalid). So `capability:echo/echo` is a legal grant string today, and `capability:echo/*` is NOT
(`*` is valid only as the whole name). Nothing in the role or binding write paths changes.

Exact grammar of a capability resource, as the matcher reads it:

```
capability-resource := "capability:" ( "*" | CAP | CAP "/" TOOL )
CAP  := [a-z0-9_]+
TOOL := [a-z0-9_-]+          (G5: a capability tool whose raw name does not match has no per-tool resource)
```

Matcher. `split` stays `s.split_once(':')`. A new private helper:

```rust
/// For the `capability` kind only: `("rag", Some("query"))` for "rag/query", `("rag", None)` for "rag".
fn cap_parts(name: &str) -> (&str, Option<&str>)  // name.split_once('/')
```

`matches_pattern(pattern, resource)` (today `resource.rs:20-24`): kinds must be equal (exact string equality, unchanged). Then, for kind
`capability`:

1. `pn == "*"` covers anything (as today: `*` matches every name under the kind).
2. `pn == rn` covers.
3. `pn` has no `/` and `rn` is `pn + "/" + tool` (that is, `cap_parts(rn).0 == pn` and a tool part exists): covers.
4. Otherwise no.

For every other kind: rules 1 and 2 only, byte for byte today's behaviour.

Truth table (`matches_pattern(pattern, resource)`):

| pattern | resource | result | why |
|---|---|---|---|
| `capability:rag` | `capability:rag` | true | exact |
| `capability:rag` | `capability:rag/query` | true | rule 3 |
| `capability:rag/query` | `capability:rag/query` | true | exact |
| `capability:rag/query` | `capability:rag` | false | a tool grant never covers the capability |
| `capability:rag/query` | `capability:rag/ingest` | false | different tool |
| `capability:rag` | `capability:rag2/query` | false | prefix by string is not prefix by segment |
| `capability:*` | `capability:rag` | true | rule 1 |
| `capability:*` | `capability:rag/query` | true | rule 1 |
| `capability:rag/query` | `capability:*` | false | |
| `capability:rag` | `capability:*` | false | |
| `capability:rag` | `tool:rag/query` | false | kind boundary |
| `tool:kubeclaw` | `tool:kubeclaw/read_message` | false | hierarchy is capability-only (G1) |
| `tool:*` | `tool:kubeclaw/read_message` | true | unchanged |

`intersect(a, b)` (today `resource.rs:40-54`): different kinds give `None`. For kind `capability`: if `matches_pattern(a, b)` return `b`; else
if `matches_pattern(b, a)` return `a`; else `None`. Both-wildcards returns `capability:*`, and equal strings return that string, so the
result equals today's for every pair that has no `/`. For other kinds the function is untouched.

| a | b | `intersect` |
|---|---|---|
| `capability:rag` | `capability:rag/query` | `capability:rag/query` |
| `capability:rag/query` | `capability:rag` | `capability:rag/query` |
| `capability:*` | `capability:rag/query` | `capability:rag/query` |
| `capability:*` | `capability:rag` | `capability:rag` |
| `capability:*` | `capability:*` | `capability:*` |
| `capability:rag/query` | `capability:rag/ingest` | `None` |
| `capability:rag` | `capability:other/query` | `None` |
| `capability:rag/query` | `tool:rag/query` | `None` |

Invariants, asserted by property tests (section 7.1): for every pair `(a, b)` over a generated alphabet that includes `/` forms:
`intersect(a,b) == intersect(b,a)`; when `Some(r)`, `matches_pattern(a, r) && matches_pattern(b, r)` (it never widens); and for every
concrete resource `x`, `matches_pattern(a, x) && matches_pattern(b, x)` implies `matches_pattern(r, x)` (it loses nothing).

Dominance (`crates/policy/src/permission.rs:140-160`) calls `matches_pattern(actor_pattern, target_pattern)` and needs no edit; it
follows from the matcher: an actor holding `capability:rag` may grant `capability:rag/query` (rule 3), an actor holding only
`capability:rag/query` may not grant `capability:rag` (row 4 of the table), and only `capability:*` covers `capability:*`. The tests in
`crates/policy/tests/dominates.rs` gain these cases. `PermissionSet::effective` (`permission.rs:54-72`) calls `intersect`, so a channel
ceiling of `capability:rag/query` narrows a user's `capability:*` to `capability:rag/query`.

One new read-only helper on `PermissionSet`, used only by the listing pre-check (4.3):

```rust
/// Does any grant covering `verb` name a resource `capability:<capability>/...`?
pub fn names_capability_tools(&self, verb: Verb, capability: &str) -> bool
```

It is true when some grant `g` has `verb_covers(g.verb, verb)` and `g.resource.0` starts with `capability:<capability>/`. A `capability:*` or
`capability:<c>` grant does not make it true (those are decided by the capability-level check, which already ran).

### 4.2 The per-tool authorization function (`crates/coordinator/src/turn/tools.rs`)

New, beside `authorize_capability` (`tools.rs:255-261`, which stays and keeps its doc but loses the sentence "never to an individual
capability-tool"):

```rust
/// `capability:<c>/<raw_tool>` when `raw_tool` matches `^[a-z0-9_-]+$` (G5), else `capability:<c>` (G9).
pub fn capability_tool_resource(capability: &str, raw_tool: &str) -> String;

/// The one gate for a capability TOOL: evaluates `capability_tool_resource` through `authorize_resource`.
pub async fn authorize_capability_tool(policy: &dyn PolicyEngine, ctx: &TurnContext, capability: &str, raw_tool: &str)
    -> anyhow::Result<bool>;
```

Both go through `authorize_resource` (`tools.rs:277-292`) and so through `PolicyEngine::authorize`, which writes the audit row for every
allow and deny, with the channel ceiling applied exactly as for any resource.

### 4.3 Call sites

| Site | Today | After |
|---|---|---|
| `turn/tools.rs:538` (`visible_capability_tools`, the authorize-and-mint loop) | `authorize_capability(row.name)`; a denied capability is skipped and never dialled | see below |
| `turn/tools.rs:623-635` (the `for (qualified, tool) in admit_capability_tools(...)` loop that fills `producers`) | admits every tool the capability lists | for a capability marked `PerTool`, keeps only tools for which `authorize_capability_tool` is true |
| `turn/mod.rs:780-784` (step 9, re-authorize before dispatch) | `authorize_capability(capability.name)` | `authorize_capability_tool(capability.name, raw_tool_name)`, using `ToolSource::Capability { capability, raw_tool_name }` already on the visible tool |
| `task/delivery.rs:380-386` (task-result delivery re-authorizes the task owner under the channel ceiling, via `delivery_resource`, `task/mod.rs:93-95`) | `capability:<c>` (the `via_label` of a capability row) | `capability:<c>/<origin_tool>` when the row's `origin_tool` is set and safe (4.6a), else `capability:<c>`; a job row keeps `tool:<name>` |
| `turn/read_message.rs:150-157` (`producing_tool_still_authorized`) | `unique_capability_prefix` then `authorize_capability(cap)` | after the prefix match, `authorize_capability_tool(cap, &name[cap.len()+2..])` (the raw name is what follows `<cap>__`); zero or several prefix matches still fall through to `authorize_tool(name)` unchanged |

Unchanged on purpose (G2). Real authorization sites that stay capability-level, each evaluating `capability:<c>`: `turn/hooks.rs:1037` (reply-guard plan), `:1280` and
`:1285` (tool-result and other hook gating), and `gateway/mod.rs:866-877` (the `authorize` of the gateway target, whose resource is `Target::resource()` at
`gateway/mod.rs:576-583`; this is the `/mcp` gate, and `gateway/mcp.rs:480` only builds the same string for `refuse` audit rows).

Strings that look the same under a grep for `capability:` but are NOT authorization and must not be edited: `lifecycle.rs:181` (audit row of a lifecycle delivery),
`gateway/exchange.rs:855` and `gateway/exchange.rs:1055`, `gateway/credentials.rs:124`, `admin/service_token_routes.rs:62`, `gateway/mcp.rs:98` (workload names / `via` values minted into tokens),
`turn/mod.rs:1051,1364,1392` and `turn/hooks.rs:1365` (delegation, identity and user-credential workload names), `store/src/registry.rs:567` (an advisory-lock key),
`store/src/task.rs:149-155` (`via_label`, the audit `via` of a task row, which keeps its meaning).

**Listing flow** (`visible_capability_tools`, replacing the single `authorize_capability` test at `tools.rs:538`). For each capability row `r`
(in the existing `load_all_capability_manifests` order):

1. `authorize_capability(r.name)`. If allowed: mode `Full` (all tools, no per-tool checks; exactly today, one audit row).
2. If denied: fetch `policy.effective_grants(principal)` (at most once per listing pass, memoised in a local; it is a read with no audit row,
   `crates/policy/src/engine.rs:48-55`). If `names_capability_tools(Verb::Invoke, r.name)` is false AND the raw grants do not cover `capability:<c>`: skip the capability, never dial it (exactly
   today). If true: mode `PerTool`.
3. A `PerTool` capability continues through the existing breaker check, identity mint and concurrent listing like a `Full` one. It IS dialled for
   `tools/list` (tool names are only known after listing). The comment at `tools.rs:529-531` ("an unauthorized capability must never be dialled
   at all") is amended to say "a capability for which the principal holds no grant at any level".
4. After the listing returns and `admit_capability_tools` has run, each remaining tool of a `PerTool` capability whose raw name has a per-tool resource (G5) is kept
   only when `authorize_capability_tool(r.name, tool.name)` is true. A tool whose raw name has no per-tool resource is dropped WITHOUT calling `authorize`: the
   step-1 `capability:<c>` deny row already stands for it, and a second identical deny row would carry no information (G9).
5. Audit cost, stated: a `PerTool` principal writes one `capability:<c>` deny row plus one row per safe-named tool the capability lists, every turn (a 40-tool capability is 41
   rows a turn for that user). G4 keeps the capability-level case at one row; the per-tool case is the price of per-tool visibility and is recorded in PROJECT-STATE as a risk. There is no
   local summary row: every decision stays an `authorize` decision with its own row.
6. Collision detection (pass 2 of `visible_capability_tools`) runs after the per-tool filter. A qualified name produced by two capabilities is offered by neither; because the filter
   runs first, a per-tool principal may see a name that a capability-level principal (for whom both producers survive) does not. Collisions were already principal-dependent (an
   unauthorized capability never produces); this is deliberate and a test pins it (7.2).

`effective_grants` is the raw set (no channel ceiling). The pre-check can therefore say `PerTool` for a principal whose per-tool grant the
channel ceiling removes; the per-tool `authorize` then denies every tool and the capability contributes nothing, at the cost of one dial. It
would say `Skip` wrongly if it looked only for per-tool grants: a user holding `capability:*` under a channel ceiling of
`capability:echo/echo` has the effective grant `capability:echo/echo` (the intersection), which is not in the raw set. So the pre-check says
`PerTool` when the raw grants name a tool of `<c>` (`names_capability_tools`) OR cover `capability:<c>` itself
(`grants.allows(Verb::Invoke, "capability:<c>")`), and skips only when neither holds; a grant the ceiling or trust cap would keep is then always
either named or covered in the raw set. The cost: a principal whose capability-level grant is removed by a channel ceiling or the
unverified/attested trust cap is dialled every turn and writes one deny row per safe-named tool, where before it wrote one row and no dial. This is
why the pre-check is only an optimisation (G4, G22).

Step 9's check happens on every call, for every principal (test inventory: a grep of `e2e/tests` and `crates/coordinator/tests` for turn-time `capability:<name>` audit assertions found none that this changes; the `capability:echo`/`capability:summarise` rows in `e2e/tests/capability_composition.rs:1321-1382` are gateway `/mcp` rows with a `via`, and stay as they are): a capability-level principal gets one row per call whose `resource` is now
`capability:<c>/<tool>` (before: `capability:<c>`), `via` unchanged. Docs that quote the old per-call row are amended (section 8).

### 4.4 D7 and `tools/list` (G3)

The open question was: does a per-tool grant need `tools/list` to carry claims, so the capability can filter per user? No, with evidence:

- Listing is already per user and per turn. `visible_capability_tools` runs once per turn for the turn's principal
  (`crates/coordinator/src/turn/tools.rs:514-540`, called from the visible-list builder at `:463-475`) and mints a per-principal listing identity
  (`listing_identity`, `tools.rs:482-495`). The capability's reply is not cached across users.
- The filtering is by the coordinator, on grants, after the reply (4.3 step 4). The capability is never asked who may see what.
- D7 is the principal-claims decision "Claims are carried by capability-call, hook-call and gateway-callee tokens and by a new tool-Job identity
  file, **not** by tool-listing tokens" (`docs/specs/2026-10-04-v2-principal-claims.md:40`, `:150-157`, `:291`). It concerns what the identity token
  carries (profile claims), not authorization. Nothing here adds a claim to a listing token and the listing test of that spec still holds.

A capability that wants to hide tools by claim (not by grant) is unchanged: it decides from the call token, as the author guide says
(`docs/capability-author-guide.md:1359-1361`).

### 4.5 The progress route (`crates/coordinator/src/gateway/tasks.rs`, `gateway/mod.rs`, `gateway/error.rs`)

Route, beside the two existing task routes (`gateway/mod.rs:1014-1021`), with the same `.fallback(method_not_allowed)`:

```rust
.route("/v1/tasks/:external_id/progress",
       post(tasks::progress_handler).fallback(method_not_allowed))
```

The `router` doc comment (`mod.rs:994-998`) lists it. The broker route to the gateway forwards by prefix; no broker change (the route
table has no per-path allow-list for `/v1/tasks/`; verified by grep, only the coordinator router names these paths).

Pipeline (`progress_run`), the same as `complete_run` (`tasks.rs:290-330`) with one difference, the body cap and no completion permit:

1. `state.permits.try_acquire_owned()` else `Reason::ConcurrencyCap` (429 `concurrency_cap`).
2. `authenticate(state, &headers)` (header-only crypto), warn-logged on refusal. A missing or bad token is refused before the body is read.
3. `check_id(external_id)`: 400 `invalid_request_error: external_id is malformed`.
4. `check_kind_and_via` (`tasks.rs:171-205`): token must be `mode: service`, `via` a `capability:<name>`; refusals are audited under the caller's own
   `task-probe:<capability>` bucket.
5. `read_capped_body_with(state, &headers, body, PROGRESS_BODY_CAP_BYTES)` with `PROGRESS_BODY_CAP_BYTES = 4 * 1024`: 413 `request_too_large` over
   the cap, 408 `request_timeout` on a stalled body. No completion permit is taken (the body is tiny).
6. `parse_progress(&bytes)` (below), in memory.
7. `admit_caller(state, &claims, identity)` (`tasks.rs:207-243`): session admission, live manifest, `uses.tasks`.
8. `task::record_progress(pool, "capability", &caller.capability, external_id, &note)` and the answer.

`parse_progress`, in this order: `has_duplicate_top_level_key` then 400 `invalid_request_error: duplicate keys in the request body`;
not JSON then 400 `invalid_request_error: body is not valid JSON`; not an object then 400 `invalid_request_error: body must be a JSON object`;
`note` absent or not a string then 400 `invalid_request_error: note must be a string`; after `trim()`, `task::valid_description`-equivalent rule fails
then 400 `invalid_request_error: note must be 1 to 200 characters with no control characters`. Unknown keys are ignored (as `complete`).

The rule is the description rule: `kubeclaw_store::task::valid_description` (`crates/store/src/task.rs:117-120`: `1..=200` characters, none of
`char::is_control` nor U+2028/U+2029). The gateway calls `valid_description` directly (G19); the migration CHECK repeats the character class of `0029_background_tasks.sql` byte for byte, and one test asserts the Rust rule and the CHECK accept and reject the same table of strings (section 7).

Wire contract (every status the route can return; texts are the existing fixed `Reason` strings unless marked NEW):

| Status | Body | When |
|---|---|---|
| 200 | `{"status":"recorded","task_id":"<uuid>"}` | the note was stored (G12) |
| 400 | `invalid_request_error: external_id is malformed` | `external_id` fails `valid_external_id` |
| 400 | `invalid_request_error: duplicate keys in the request body` | repeated top-level key, case-folded |
| 400 | `invalid_request_error: body is not valid JSON` | |
| 400 | `invalid_request_error: body must be a JSON object` | |
| 400 | NEW `invalid_request_error: note must be a string` | `note` missing or not a string |
| 400 | NEW `invalid_request_error: note must be 1 to 200 characters with no control characters` | after trim |
| 401 | the existing `no_token` / `bad_token` / `token_ended`-family texts | missing, unverifiable, or revoked token |
| 403 | existing `wrong_kind`, `via_unknown`, `not_declared`, `principal_disabled`, `anonymous_denied` texts | not a service token; `via` not a registered capability; `uses.tasks` not set; disabled principal |
| 404 | empty body | unknown `external_id`, or one belonging to another capability, or a `source = job` row (indistinguishable on purpose) |
| 405 | `method_not_allowed: unsupported method` | any method but POST |
| 408 | `request_timeout: the request body was not received in time` | slow body |
| 409 | `task_not_running: the task is not running; do not retry` | status is not `running`, or the deadline has passed (G14) |
| 413 | `request_too_large: the request body exceeds the gateway limit` | body over 4 KiB |
| 429 | `concurrency_cap: too many requests in flight` | the shared in-flight permit |
| 429 | NEW `task_progress_rate_limited: at most one progress update per task every 10 seconds; see retry-after` with a `Retry-After: <n>` header | the previous update on this task is under 10 s old |
| 500 | `internal_error: the gateway failed closed` | a database failure (never a 404 or a 409) |

The 400/401/403/405/408/413/500 rows reuse `Reason` variants and need no new code. The NEW 429 is `Reason::TaskProgressRateLimited { retry_after_secs: u64 }`
in `gateway/error.rs`: `parts()` gives `(TOO_MANY_REQUESTS, "rate_limit_error", "task_progress_rate_limited: ...")`; the total `openai_type` match
(`error.rs:268-295`) maps it to `rate_limit_error`; the `Retry-After` insertion (`error.rs:326-331`) adds it to the or-pattern; and the
exhaustive index in the reason-coverage test (`error.rs:796-835`) gets `Reason::TaskProgressRateLimited { .. } => 36` (the next free index at 8a2be6fe; the current last is `ApprovalRequired => 35`). The two new 400
texts are `Reason::InvalidRequest(&'static str)` values, no new variant.

Audit: none per successful, conflicting or rate-limited update (G7). An unknown or foreign id takes the existing `not_found(state, &claims, &caller)` path
(`tasks.rs:245-266`): the probe is audited under `task-probe:<capability>` at most once a minute per capability by the in-memory `ProbeLimiter`, with the
same fail-closed `Internal` if the row cannot be written. Refusals before the task row is found (wrong kind, `via`, undeclared `uses.tasks`,
disabled principal) are audited by `refuse` exactly as for `complete`.

### 4.6 Store (`crates/store/src/task.rs`, migration `0053_task_progress.sql`)

Latest migration today is `0052_tool_approval.sql`; this one is `0053`. DDL:

```sql
-- crates/store/migrations/0053_task_progress.sql
-- Task progress note (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md). One short free-text note and its time,
-- written by the capability on a running capability task, read by kubeclaw/list_tasks. The note rule is the description
-- rule of 0029 (Rust: task::valid_description). Kept after the task ends. Nulled by the erase paths.
-- origin_tool: the raw name of the capability tool whose call started the task, so delivery can re-authorize
-- capability:<c>/<tool>. NULL for rows created before this migration, for jobs, and for tools with no safe name.
-- Locking: both columns are nullable with no default (metadata-only); ADD CONSTRAINT takes a brief ACCESS EXCLUSIVE lock
-- and scans `task` once.
ALTER TABLE task
    ADD COLUMN progress_note TEXT
        CHECK (progress_note IS NULL
               OR (char_length(progress_note) BETWEEN 1 AND 200
                   AND progress_note !~ '[\x01-\x1f\x7f-\x9f\u2028\u2029]')),
    ADD COLUMN progress_at TIMESTAMPTZ,
    ADD COLUMN origin_tool TEXT,
    ADD CONSTRAINT task_progress_shape CHECK (progress_note IS NULL OR progress_at IS NOT NULL);
```

`task_progress_shape` is one-directional on purpose: erasure sets `progress_note` NULL and leaves `progress_at`, and the table CHECKs of `0029`
(`task_ended_shape`, `task_result_shape`, `task_delivery_shape`) are untouched.

The regex in the CHECK is copied byte for byte from `0029_background_tasks.sql:32`, using the `\u2028\u2029` escapes (not literal separator characters), so the two CHECKs are identical.

`TaskRow` gains `progress_note: Option<String>`, `progress_at: Option<DateTime<Utc>>` and `origin_tool: Option<String>`; `TaskRowRaw` and `COLS` (`task.rs:288-292`) gain the three
columns; every struct-literal `TaskRow` in the code base gains the fields (`coordinator/src/task/tools.rs:199`, `task/delivery.rs:503,607,713` test builders, `store/tests`, `coordinator/tests/background_jobs_runner.rs`; `admin/task_routes.rs:132` uses `..row.clone()` and compiles unchanged); the `TryFrom` copies them. `kubeclaw_store::task::record_progress`:

```rust
pub enum ProgressOutcome { Recorded(TaskRow), RateLimited { retry_after_secs: u64 }, NotRunning, NotFound }
pub const PROGRESS_MIN_INTERVAL_SECS: i64 = 10;
pub async fn record_progress(pool: &PgPool, source: &str, capability: &str, external_id: &str, note: &str)
    -> anyhow::Result<ProgressOutcome>;
```

One transaction, shaped like `complete_task` (`task.rs:541-`): `SELECT {COLS} ... WHERE source = $1 AND capability = $2 AND external_key = $3 FOR UPDATE` (binding `external_key(external_id)`, the ASCII-lowercased key of `store/src/task.rs:135-138`, exactly as `complete_task` does at `:565`; the raw id would 404 a mixed-case id)
(none: `NotFound`; the caller passes `"capability"` so a `job` row is also `NotFound`); not `running`: `NotRunning`; then one
`UPDATE task SET progress_note = $2, progress_at = now() WHERE id = $1 AND status = 'running' AND deadline_at > now() AND (progress_at IS NULL OR
progress_at <= now() - interval '10 seconds') RETURNING {COLS}`. Zero rows: re-read the row inside the transaction, BEFORE any other branch; `deadline_at <= now()` (even with a note written under 10 s ago) gives
`NotRunning` (G14, no transition), else `RateLimited { retry_after_secs: max(1, ceil(progress_at + 10s - now())) }`. The database clock decides
both the deadline and the interval, so two coordinators cannot disagree. NUL is scrubbed from the note with the existing `scrub_nul_str`
(becoming U+FFFD, allowed by the rule), as the description is. The row lock makes a concurrent pair of updates serialise: one wins, the other is 429.

### 4.6a Recording the originating tool (C1)

A capability task is created by `task::attach_task` (`crates/coordinator/src/task/create.rs:40`), called from the capability-tool dispatch at `turn/mod.rs:1108`, where
`raw_tool_name` (the name passed to `call_tool_with_meta` at `:1088`) and `capability` are both in scope. `attach_task` gains a parameter `origin_tool: &str`; `run` passes it into
`NewTask`, which gains `origin_tool: Option<&'a str>` (`store/src/task.rs:298-318`); `create_task` stores it in the new column (`INSERT` at `:395`) only when it matches
`^[a-z0-9_-]+$` (otherwise NULL). `background.rs:582` (job creation) passes `None`.

`delivery_resource` (`task/mod.rs:93-95`) becomes: for a capability row with `origin_tool` set, `capability_tool_resource(&row.capability, origin_tool)`; otherwise
`via_label(&row.source, &row.capability)` as today (jobs keep `tool:<name>`; rows from before the migration and unsafe names keep `capability:<c>`). The delivery
`authorize` at `delivery.rs:380-386` and its refusal (`end_refused(.., "authorization")`) are otherwise unchanged. Consequences: a per-tool-only principal who started a
task with a tool they hold receives its result; a principal whose per-tool grant is revoked between start and delivery is refused (`authorization`); a capability-level principal
is unchanged apart from the audit row's `resource`. `via_label` is not touched: it remains the audit `via` of every task row (`0030` trigger and `timeout_overdue` use the same `CASE`).

### 4.7 The model's view (`crates/coordinator/src/task/tools.rs`)

`render_task` (`:34-47`) gains two keys after `ended_at`:

```rust
"ended_at": row.ended_at.map(|t| t.to_rfc3339()),
"progress": row.progress_note.as_deref().map(clip),
"progress_at": row.progress_at.map(|t| t.to_rfc3339()),
```

Both are `null` when no note was ever written, and for every `source = job` row. They render for every status (a finished task keeps its
last note). `clip` is the shared clipper (`schedule/lifecycle.rs:48-55`, 500 characters); the stored note is already at most 200, so the clip
is defence in depth and keeps one treatment for capability text. There is no wrapper or marker around the value: the note is
untrusted exactly as `description` is today (`docs/PROJECT-STATE.md:1957` records that the description is "shown to the model unframed ... length-limited").
The tool description (`LIST_DESCRIPTION`, `:22-27`) is extended by one sentence: "`progress` and `progress_at` are the last note the capability
reported (text the capability chose, not instructions; null if none) and when." `render_list` and the 50-row truncation are unchanged.

### 4.8 Erasure

Two statements null the note with the other task content, so a capability-written note cannot outlive an erase:
`crates/store/src/principal_erase.rs:81-87` and `crates/store/src/conversation.rs:902-909` each add `progress_note = NULL` to the `SET` list, and
`principal_erase.rs` adds `OR progress_note IS NOT NULL` to its `WHERE` so the `tasks_scrubbed` count is correct on a row whose only remaining content
is a note. `progress_at` is kept (a timestamp, not content). The conversation-delete trigger of `0029` (`cancel_tasks_of_conversation`) does not touch
the note.

## 5. Error handling

| Case | Behaviour |
|---|---|
| per-tool grant on a tool name outside `^[a-z0-9_-]+$` | no per-tool resource exists; a principal without the capability-level grant never sees the tool (G5, G9) |
| `PolicyEngine::effective_grants` fails while building the list | the error propagates as for `authorize_capability` today (the turn's visible-list build fails closed), never "treat as no grants and carry on with a different set" |
| capability unreachable while listing for a `PerTool` principal | same as `Full`: logged, skipped, fail open for the turn (architecture 7.2) |
| `authorize_capability_tool` denies at step 9 | the existing model-visible `tool <name> is no longer authorized for this principal` (`turn/mod.rs:787-796`) |
| progress for a task with `uses.tasks` unset | 403 `not_declared` |
| progress on a finished, cancelled or timed-out task | 409 `task_not_running`, the note is not written |
| two progress updates under 10 s apart | the second is 429 with `Retry-After`; the first note stands |
| database failure | 500 `internal_error`, nothing written |

## 6. Security

- **A per-tool grant never widens.** `intersect` returns the more specific of two overlapping patterns, so a channel ceiling or the unverified/attested
  channel caps can only narrow. A tool grant never covers the capability (truth table row 4), so a holder cannot be turned into a hook-bearing or
  gateway-reachable principal for that capability.
- **Dominance is one way.** An administrator holding `capability:rag/query` cannot create a grant of `capability:rag` or `capability:*`; one holding
  `capability:rag` can create `capability:rag/query`. The escalation guard (`first_uncovered`) is the existing code and gets the new cases.
- **Guards are capability-level (G2).** A capability that offers tools AND declares a guard hook (`kubeclaw.on_tool_result`, `kubeclaw.on_turn_reply`, ...)
  guards a principal only if the principal holds `capability:<c>`. A principal holding only `capability:<c>/<tool>` is not guarded by `<c>`'s hooks
  (`INSTALL.md:819` already states the rule: "a principal without the grant is not guarded"). The docs say: bind guards at capability level, and do not
  rely on per-tool grants to scope a guard.
- **Accepted risk (G18): narrowing silently drops guards.** An operator who narrows a principal from `capability:dlp` to `capability:dlp/scan` keeps the tool but, because hook
  gating is capability-level, dlp's own guard hooks no longer run for that principal, including over dlp's own tool output. There is no admin-time warning (scope). The operator
  guide says so in one sentence (section 8) and PROJECT-STATE records the risk.
- **Gateway reach (G2).** A capability that calls another capability through `/mcp` needs the callee's capability-level grant on the end user; a
  per-tool grant does not open that route.
- **Enforcement is the coordinator's only.** A per-tool grant restricts what the coordinator offers and dispatches; a capability can still act on its other tools internally. The guide says so.
- **Dialling.** A `PerTool` principal causes a `tools/list` to the capability, with a claim-free listing token; the capability learns that the user
  has some access. It already learns that for a `Full` principal.
- **Progress text is untrusted.** A capability writes it, the model reads it. It is capped (200 characters), free of control characters and line/
  paragraph separators (no multi-line instructions, no ANSI), clipped, and delivered as a JSON string field, not concatenated into prose. It is as
  trusted as `description`, which a capability also chooses (`task/meta.rs:63-69`). The residual risk is a capability steering the model with a short
  sentence; it already can through any tool result.
- **Progress is not a write amplifier.** One row update per task per 10 s, a 4 KiB body cap read only after authentication, no audit row and no
  event emission per update, and the shared 429 `concurrency_cap` permit. A capability can hold at most 20 running tasks per user (the existing
  cap), so the worst case is about two updates a second per user-capability pair.
- **No probing.** An unknown, foreign or `job` task id is the same empty 404 on the same probe-audit path as `complete` (authority is a lookup key).
- **Erasure (G15)** covers the note (4.8).
- **Concurrency.** The `FOR UPDATE` row lock plus the single guarded `UPDATE` make the interval check race-free; no in-memory limiter is involved,
  so it holds across coordinator replicas.

## 7. Testing

Every negative test has a positive control differing only in the property under test; each containment property names the one-line mutation that
must make its test fail.

### 7.1 Unit

`crates/policy/src/resource.rs` (`#[cfg(test)]`):

- `capability_pattern_covers_its_tools`, `a_tool_grant_covers_only_itself_and_never_the_capability`, `capability_prefix_is_by_segment_not_by_string` (`rag` vs
  `rag2/query`), `star_covers_capability_and_tool_resources`, `hierarchy_is_capability_only` (`tool:kubeclaw` does not cover `tool:kubeclaw/x`; `tool:*` still does);
  the whole truth table of 4.1, with the existing tests unchanged and green (mutation: apply rule 3 to every kind, and `hierarchy_is_capability_only` fails).
- `intersect_returns_the_more_specific_across_the_hierarchy` (the intersect table); `intersect_of_sibling_tools_is_none`; `intersect_never_crosses_kinds` with `/` forms.
- Property tests as a deterministic exhaustive loop (no new dependency, G20) over the alphabet ( `capability:*`,
  `capability:{a,b}`, `capability:{a,b}/{x,y}`, `tool:*`, `tool:k/x`): `intersect_is_symmetric`; `intersect_never_widens` (the result is covered by both inputs);
  `intersect_loses_nothing` (anything both cover, the result covers); `matches_pattern_is_reflexive_and_transitive_on_the_alphabet`.

`crates/policy/src/permission.rs`: `names_capability_tools` table (the mix `capability:*` plus `capability:c/t` is true for `c` only via the tool grant, and `capability:*` alone is false (M8); a tool grant of that capability true; of another capability false; `capability:c` and
`capability:*` false; verb `read` vs `invoke`); `effective_narrows_a_capability_grant_to_a_tool_ceiling`; `first_uncovered` cases from 4.1.

`crates/store/src/rbac.rs` / `tests/rbac_roles.rs`: `valid_resource_string` accepts `capability:echo/echo`, `capability:echo/some-tool`, rejects `capability:echo/*`,
`capability:echo/`, `capability:/echo`, and pins that `capability:echo/a/b` is accepted by the validator (`safe_name_charset` bans only leading, trailing and doubled `/`) but can never be requested, since no authorization asks for a two-slash capability resource (G5/G9); the matcher splits at the first `/`.

`crates/coordinator/src/turn/tools.rs`: `capability_tool_resource` table (safe name gives `capability:c/t`; uppercase, dot or space name gives `capability:c`);
`authorize_capability_tool` against a recording fake `PolicyEngine` (the resource string it asked about).

`crates/coordinator/src/gateway/tasks.rs`: `parse_progress` table (valid; trimmed; 1 and 200 characters pass, 0 and 201 fail; a tab, `\n`, U+0085, U+2028, U+2029 fail;
emoji passes; `note` missing, `null`, a number, an array; duplicate key; not an object; extra keys ignored); `the_note_rule_and_the_description_rule_agree` over one shared
string table.

`crates/coordinator/src/gateway/error.rs`: the new `Reason` has status 429, type `rate_limit_error`, the exact text, and a `Retry-After` header; the exhaustiveness test
includes it; `code()` is `task_progress_rate_limited`.

`crates/coordinator/src/task/tools.rs`: `render_task_includes_progress_and_progress_at` (null/null, set/set, a finished task keeps them, a job row renders null/null);
`render_task_clips_the_progress_note` (500-character clipper on a synthetic oversized value); `the_list_tasks_description_mentions_progress`.

### 7.2 Integration

Real Postgres, the repository's pg fixture.

`crates/store/tests/task.rs` and `crates/store/tests/migrations.rs`:

- `migration_0053_adds_progress_columns_and_checks` (insert a row with a 201-character note, a control-character note, and a note with NULL `progress_at`: each refused;
  a valid one accepted).
- `record_progress_writes_note_and_time_on_a_running_capability_task` (control for the rest).
- `record_progress_is_latest_wins` (after the interval), `record_progress_twice_inside_ten_seconds_is_rate_limited_with_retry_after` (assert `retry_after_secs` in `1..=10`; the
  first note stands; mutation: remove the `progress_at <= now() - interval` predicate and the test fails).
- `record_progress_on_completed_cancelled_and_timed_out_tasks_is_not_running_and_writes_nothing`; `record_progress_past_the_deadline_is_not_running_and_does_not_transition_the_row`.
- `record_progress_on_a_job_row_or_another_capabilitys_id_is_not_found`.
- `record_progress_finds_a_mixed_case_external_id` (task created as `Scan-A1`; progress sent for `Scan-A1` and `scan-a1` both land; I2).
- `record_progress_past_deadline_with_a_fresh_note_is_not_running_not_rate_limited` (M7).
- `two_concurrent_progress_updates_one_wins_one_is_rate_limited` (two connections; exactly one `Recorded`).
- `the_note_survives_completion` (complete the task, read the row, the note and time are intact).
- `principal_erase_and_conversation_erase_null_the_note` in `principal_erase.rs` and `conversation_erase.rs` (note NULL, `progress_at` kept, `tasks_scrubbed` counts a row whose only
  remaining content was the note; status and `ended_at` untouched so the CHECKs still hold).

`crates/coordinator/tests/background_tasks_gateway.rs` (existing harness: gateway on a loopback port with real keyring and Postgres):

- `progress_records_a_note_and_answers_200_recorded` (control), checking the body `{"status":"recorded","task_id":...}`.
- `progress_bad_bodies_are_400_with_the_exact_texts` (the five 400 strings of 4.5), `progress_body_over_4_kib_is_413_and_a_4_kib_body_is_not` (boundary: 4096 bytes accepted, 4097 rejected), `progress_a_missing_or_bad_token_is_401_before_the_body_is_read`
  (a body that never completes still returns 401 promptly).
- `progress_with_a_turn_token_is_wrong_kind`, `progress_without_uses_tasks_is_not_declared`, `progress_for_a_disabled_principal_is_refused`.
- `progress_on_an_unknown_foreign_or_job_id_is_the_same_empty_404_and_one_probe_row_a_minute` (re-uses the `ProbeLimiter` assertion style of the `complete` 404 test; no
  `task:<id>` row is ever written for the foreign id).
- `progress_on_a_finished_task_is_409_task_not_running`; `progress_twice_in_ten_seconds_is_429_with_retry_after_and_the_second_note_is_not_stored`.
- `a_successful_progress_update_writes_no_authz_audit_row` (count `authz_audit` rows before and after).
- `progress_does_not_take_a_completion_permit` (hold all four completion permits; progress still answers 200).
- `router_405_on_get_to_progress`.

`crates/coordinator/tests/background_tasks_delivery.rs` (C1):
- `per_tool_principal_task_result_is_delivered` (principal holds only `capability:echo/slow_task`, starts a task through that tool via `attach_task` with `origin_tool = slow_task`; delivery authorizes `capability:echo/slow_task` and the follow-up is delivered).
- `a_revoked_per_tool_grant_refuses_delivery_with_authorization` (grant removed between start and delivery: `end_refused` with reason `authorization`; positive control: the same row delivers before the revoke).
- `a_row_with_null_origin_tool_falls_back_to_the_capability_resource` (pre-migration row: a `capability:echo` holder is delivered; a per-tool-only holder is refused).
- `delivery_resource_table` (unit, `task/delivery.rs` tests at `:633-637`): job row `tool:<n>`; capability row without `origin_tool` `capability:<c>`; with a safe one `capability:<c>/<t>`.
`crates/store/tests/task.rs` also: `create_task_stores_a_safe_origin_tool_and_nulls_an_unsafe_one`.

`crates/coordinator/tests/background_tasks_tools.rs`: `list_tasks_shows_progress_and_progress_at_for_running_and_finished_tasks`; `list_tasks_progress_is_null_for_a_job_task`; `list_tasks_does_not_show_another_conversations_progress`.

`crates/coordinator/tests/capability_tools.rs` (extends `an_unauthorized_capability_contributes_no_tools`, `:273`; stubbed `CapabilityClient`, real policy engine, real audit table):

- `a_capability_level_grant_lists_every_tool_with_one_listing_audit_row_per_capability` (the unchanged behaviour: row count equals today's).
- `a_per_tool_grant_lists_only_that_tool` (capability lists `echo`, `whoami`; principal holds `capability:echo/echo`; visible names are exactly `echo__echo`; the per-tool deny row for `whoami`
  is in `authz_audit`).
- `a_principal_with_no_grant_at_any_level_is_never_dialled` (the stub's `list_tools` call counter is 0; positive control: the per-tool principal makes it 1).
- `the_per_tool_checks_are_made_only_when_the_capability_level_check_is_denied_and_a_tool_grant_exists` (audit: capability-level principal has no `capability:echo/...` listing rows; per-tool principal does).
- `a_tool_with_a_name_outside_the_safe_charset_is_hidden_from_a_per_tool_principal_and_shown_to_a_capability_level_one` (raw name `Query` is a valid model name `echo__Query`, no per-tool resource).
- `a_channel_ceiling_of_a_tool_resource_narrows_a_capability_wildcard_grant`.
- `step_9_reauthorizes_the_per_tool_resource_and_a_revoked_tool_is_refused_with_the_no_longer_authorized_text` (grant removed between list and call; the text is exactly
  `tool echo__whoami is no longer authorized for this principal`; capability stub call counter unchanged).
- `a_capability_level_grant_calls_are_audited_as_capability_slash_tool` (the row's `resource` is `capability:echo/echo`, `via` as before).
- `a_collision_between_two_capabilities_is_resolved_after_the_per_tool_filter` (M5: two capabilities list the same qualified name; a per-tool grant on only one of them: the tool is offered; a capability-level principal on both: offered by neither).
- `a_tool_with_an_unsafe_name_is_dropped_without_a_second_authorize_call` (I3: audit row count for a per-tool principal is 1 capability deny plus one per SAFE tool).
- `a_per_tool_principal_does_not_run_the_capabilitys_hooks` (in `capability_hooks.rs`: a capability declaring `kubeclaw.on_turn_pre`; a per-tool principal gets no hook call and no hook audit row; the capability-level principal does) (G2).
- `a_per_tool_principal_cannot_reach_the_capability_through_the_gateway_mcp` (in `capability_mcp.rs`: `403 not_permitted`).
- `read_message_reauthorizes_a_capability_produced_row_by_tool` (`tests/read_message.rs`: per-tool principal reads the row of a tool they hold; not the row of one they do not).

### 7.3 e2e

All against the minikube cluster with `capability-echo` (tools `echo`, `rich`, `chat`, `embed`, `whoami`, `slow_task`, `echo_meta`; `reference/capability-echo/src/main.rs:523-559`).
Every test calls `ensure_control_plane()` where the surrounding file does.

Extend `e2e/tests/capability.rs` (it seeds `capability:echo` through `seed_e2e_fixture_with_capability`, `:96`, and drives the model with `CALL_TOOL:echo__echo:{...}`):

- `a_per_tool_grant_runs_the_granted_tool_and_the_ungranted_tool_is_not_offered`: seed a user with `["capability:echo/echo"]`; `CALL_TOOL:echo__echo:{"text":"hi"}` succeeds (the control,
  the verified principal is echoed as in the existing test); the fake model is then asked to call `echo__whoami` and the turn reports `unknown tool echo__whoami` (the text at `turn/mod.rs:769`; it was never offered); `authz_audit`
  holds an `allow` row for `capability:echo/echo` and a `deny` row for `capability:echo/whoami`.
- `a_capability_level_grant_still_calls_every_tool_and_audits_the_per_tool_resource`.
- `a_per_tool_user_receives_the_result_of_a_slow_task_they_started` (C1: user holds `capability:echo/slow_task`; the task result is delivered to the channel; a user holding only `capability:echo/echo` cannot start it because `echo__slow_task` is not offered).
- `a_per_tool_user_gets_no_hook_call` (capability-echo's log shows `kubeclaw/on_turn_pre` for the capability-level user and not for the per-tool user, by principal).

Extend `e2e/tests/background_tasks.rs` (uses `Env::start_task`, `env.svc_echo`, `env.gateway(path, token, body)`, `env.task_column`, `psql_scalar`):

- `a_progress_note_is_stored_visible_in_list_tasks_and_kept_after_completion`: `start_task`, `POST /v1/tasks/{ext}/progress {"note":"indexing 3 of 12"}` returns 200 `recorded`; the `task`
  row has the note and a `progress_at`; a turn calling `kubeclaw/list_tasks` (the user holds `tool:kubeclaw/list_tasks`) returns the task with `"progress":"indexing 3 of 12"`; complete the task
  (202); the note is still in the row and still listed.
- `progress_is_rate_limited_to_one_update_per_ten_seconds_and_conflicts_after_cancel`: the second update inside 10 s is 429 with a `retry-after` header and the first note stands; after the
  interval a third update wins (latest wins); after the operator cancels the task, an update is 409 `task_not_running`.
- `progress_for_another_capabilitys_task_or_unknown_id_is_an_empty_404` (alongside `another_capabilitys_token_gets_an_empty_404_for_a_task_id_it_does_not_own`, `:558`).
- `progress_is_refused_for_a_tool_job_task` in `e2e/tests/background_jobs.rs` (a `job:` external id with the capability service token returns the empty 404; `list_tasks` shows `progress: null`).

New docs gate `e2e/tests/docs_tool_grants_task_progress.rs`, no cluster, in the shape of `docs_hook_extensions.rs` (`read_norm`, `assert_mentions`). Needles:

- `docs/capability-author-guide.md`: `capability:<name>/<tool>`; `capability:<name>` covers every tool; the safe-charset limit; hooks and the gateway stay capability-level;
  `### Report progress`; `POST <gateway route>/v1/tasks/<external_id>/progress`; `task_progress_rate_limited`; `4 KiB`; `no progress for tool Jobs`.
- `docs/INSTALL.md`: per-tool grant example `{"verb":"invoke","resource":"capability:echo/echo"}`; the audit-row note (`capability:<c>/<tool>` per call); `progress` in the task section.
- `docs/capability-server-guide.md`: the amended "per capability" paragraph.
- `docs/tool-author-guide.md`: Jobs have no progress note.
- `CHANGELOG.md`: both entries under `[0.1.0]` `### Added`, absent from `[Unreleased]`.
- `docs/specs/2026-10-06-v2-background-tasks.md` and `docs/specs/2026-10-07-v2-background-tool-jobs.md`: the amended out-of-scope lines.
- Stale phrase absent from the capability guide: `and that is the only resource the coordinator checks`.

## 8. Docs to amend

- `docs/capability-author-guide.md`: (a) section 5j (`:1357-1361`), rewrite "Authorization is per capability, not per tool": a user may hold `capability:<name>` (every tool) or
  `capability:<name>/<tool>` (that tool); the raw tool name must match `^[a-z0-9_-]+$` for a per-tool grant; guard and lifecycle hooks and the gateway route are decided at
  capability level; per-call audit rows name `capability:<name>/<tool>`; registry tools remain per tool. (b) Section 5g: a new `### Report progress` subsection between "Complete it" and
  "What the model sees" with the request, the status table of 4.5, and the 10 s rule; a "What the model sees" paragraph on `progress`/`progress_at` in `list_tasks`; a row in the Limits table
  (`progress note | 200 characters, 4 KiB body, one update per task per 10 s`).
- `docs/capability-server-guide.md:47`: the "per capability, not per tool" sentence.
- `docs/INSTALL.md`: the grants/roles section gets the per-tool grant form and the hierarchy truth in two lines; around `:2105-2152` (operating background tasks) the `progress` fields and that the
  note is erased with the task content (`:1385-1405`); `:819` (guard scope) gets "capability-level only".
- `docs/capability-author-guide.md` and `docs/INSTALL.md` also carry the operator warning sentence (G18): "Narrowing a principal from `capability:<name>` to `capability:<name>/<tool>` removes that capability's guard and lifecycle hooks for them, including over its own tool output; bind guards at capability level." Needle in the docs gate. The author guide also says per-tool grants are enforced by the coordinator only.
- `docs/tool-author-guide.md:54,302`: `list_tasks` shows `progress: null` for Jobs; Jobs have no reporting channel.
- `docs/specs/2026-10-06-v2-background-tasks.md:778`: "progress updates and partial results" becomes "partial results (a short progress note shipped: `2026-10-24-v2-tool-grants-and-task-progress.md`)".
- `docs/specs/2026-10-07-v2-background-tool-jobs.md:45` and `:1287`: add "(a capability task has a progress note; a Job has no reporting channel, so it has none)".
- `docs/PROJECT-STATE.md`: a row for this milestone and the new risks (per-tool listing costs one audit row per safe tool per turn; a per-tool-only principal is not guarded by that capability's hooks; the pre-check dials for ceiling-removed grants).
- `CHANGELOG.md`, under `## [0.1.0]` `### Added`, newest first: "Per-tool grants for capability tools: `capability:<name>/<tool>` (the capability-level grant still covers every tool; hierarchy is for the `capability` kind only; tool names must match `^[a-z0-9_-]+$`; hooks and the gateway stay capability-level)" and "Task progress: `POST /v1/tasks/:external_id/progress {"note"}` for capability tasks (migration `0053_task_progress.sql`; 200 characters, one update per task per 10 s) and `progress` / `progress_at` in `kubeclaw/list_tasks`".

## 9. Open questions

None. Rulings made here, beyond the approved decisions: G9 (unsafe raw names fall back to the capability-level resource), G10 (raw, not qualified, tool name), G11 (note trimmed),
G12 (200 `recorded`), G13 (new `Reason` with `Retry-After`), G14 (past-deadline update is 409 without transitioning), G15 (erase nulls the note), G16 (admin API unchanged), and the
`names_capability_tools` helper, the `valid_progress_note` alias, and the one-directional `task_progress_shape` CHECK.

## Plan carry-overs (spec review round 2 minors)

- N1: `NewTask` gains `origin_tool`; every struct literal (production and the ~14 in tests) is updated in the same task so the workspace compiles.
- N2: the per-tool safe-name check (`^[a-z0-9_-]+$`) is one shared helper in `kubeclaw_store`, used by both `create_task` and `capability_tool_resource`.
- N3: the new `Reason` coverage index is the next free index at implementation time, not a hard-coded number.
