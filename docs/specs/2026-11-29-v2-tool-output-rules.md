# v2 tool output defences: a foreground size cap and operator-managed output rules

Status: draft r1 (auto-develop; design decided and approved before this spec was written; this document makes it precise and
records the details it left open in section 16, "Spec choices"). One cycle. No merge in this cycle: it stops at the merge
decision.

## 1. Request

User, verbatim: "Implement defensive checks on tool output with auto-develop".

Context found while scoping it: an ordinary (foreground) tool Job's output has no byte cap; the only way to vet tool output
is an operator-written `on_tool_result` guard capability; and task-result paths (capability completion, background Jobs,
background subagent runs) can bypass a guard or never meet one for the stored copy. The approved design has two parts:

1. a configurable size cap on the log a foreground tool Job may produce;
2. operator-managed, DLP-style output rules (redact or withhold matching text) applied by core, not by a guard, at every
   place a tool result reaches the model or is stored.

## 2. Today (facts)

- **Foreground Job logs.** `K8sJobRunner::fetch_output` (`jobs/k8s.rs`) reads the pod log with `LogParams::default()` and
  `.unwrap_or_default()`: no byte limit, and a failed read (404, 5xx, a log that is not UTF-8) becomes an empty string that
  `interpret_pod_exit` then treats as the tool's output. It serves the plain wrapper Job, the exec-template Job and the
  sandbox Job (all go through `run_inner` -> `run_and_collect`).
- **Background Job logs.** `collect_background` reads the log with `limit_bytes = BACKGROUND_LOG_LIMIT_BYTES + 1` (8 MiB, kept
  under the kubelet default `containerLogMaxSize` of 10 MiB) and maps the read through `log_read_to_result(exit_code, reason,
  read)`: past the limit, or a `FromUtf8` error whose raw bytes exceed it, is `JobResult::Error` with `TOOL_OUTPUT_TOO_LARGE`
  ("tool output too large"); other `FromUtf8` is `TOOL_OUTPUT_NOT_UTF8`; a 404 is `TOOL_COULD_NOT_BE_RUN`; any other error is an
  `Err` (the supervisor retries). `turn/failure.rs` types `TOOL_OUTPUT_TOO_LARGE` as `tool_unavailable`.
- **Other caps stay as they are:** the exec executor keeps 1 MiB head plus tail; a warm sandbox call returns at most its
  `output_max_bytes` plus 64 KiB; a capability or MCP tool response is capped at 1 MiB; a decoded result above 16 MiB is
  rejected.
- **Foreground result path.** `finish_call` (`turn/mod.rs`) takes the dispatched result, prepends the rewrite note
  (`prepend_modified_note`), runs the `on_tool_result` guards over the RAW result (`run_tool_result_hooks`), then
  `hooks::apply_verdict` (`Pass`, `Replaced(text)`, `Withheld(fixed text)`; `Withheld` and a replaced error keep `isError`
  true). A foreground subagent run then stores `agent::guarded_preview_text(&result)` with
  `agent_run::set_result_preview` (~3057). `post_call` later normalises rich content (`rich::normalize_tool_content`), persists
  the `tool` row and publishes `tool.finished` (activity hub) and the channel tool event from the same result.
- **Task result writers.** Four coordinator sites write a task's result: `gateway/tasks.rs` (capability completion,
  `task::complete_task`), `task/background.rs` `finish_reporting` (`complete_task_preferring_output`, with the optional
  fixed `OUTPUT_RESULT_TEXT` replacement), `task/agent.rs` `complete_attempt` (`complete_task_in_tx`, inside the run-finish
  transaction) and `complete_task_once` (`complete_task`, the recovery and sweep path with fixed core texts). The store derives
  the stored preview (`preview_of`), the stored content and the outbox event text from the `content` it is handed, so
  filtering the content before the call filters all three.
- **Agent-run previews.** `agent_run.result_preview` is written by `turn/agent/launcher.rs` (~206, a capability-started
  run's report text) and by two sites in `turn/mod.rs` (~3057 foreground run after the guard verdict; ~4194 delivered run
  after `finish_member`).
- **Delivery.** `task/delivery.rs` builds the follow-up injection from the stored row (`inj.raw`), runs `on_tool_result`
  guards over it (unless `core_text`), and for a Job with a spilled output file reads the first 16 000 characters of the file
  as `inj.output` for the model. The spilled file is never shown to a guard.
- **Admin conventions.** Grants `admin:<resource>` (read for GET, admin for writes), listed in `admin/grants.rs`; routes in
  `admin/mod.rs`; field errors via `AdminError::bad_request(code, msg).with_field(f)`; an admin write is audited with
  `audit::insert_audit(.., verb "admin", resource, "allow", reason, via "admin")`; the sandbox registry
  (`admin/sandbox_routes.rs`) is the closest model (PUT 201/200 with `warnings`). `kubeclaw-admin` has one subcommand group
  per resource.
- **Activity.** `tool.finished` is published from `post_call`, `settle` and `close_open` through `ActivityTap::tool_finished`;
  its `result_text` detail is the guard-vetted normalised result. `TurnControl` owns the activity hub (`activity()`).
- **Risks.** The next free `PROJECT-STATE.md` section 4 number is 398; `e2e/tests/install_render.rs` pins "398. **" as
  unused. Highest migration is 0087; the next is 0088. `regex` and `aho-corasick` are already in `Cargo.lock` (transitively)
  but not direct dependencies of the coordinator.

## 3. Goals and non-goals

Goals:

- G1. A foreground tool Job whose log exceeds a configurable cap fails with "tool output too large" instead of being read
  whole; a failed log read is no longer silently treated as empty output.
- G2. An operator can define rules that remove or withhold text matching a literal or regex in the output of chosen tools,
  with the effect applied by core at every foreground and task-result path, before a result reaches the model, the
  conversation store, the channel tool events, the activity hub or an agent-run preview.
- G3. The effect is visible to operators (metrics without rule names, audit rows, activity and admin task `filtered` flag) and not to the model
  (the model sees a fixed marker, never the rule).

Non-goals (each is also a recorded residual, section 15):

- N1. Prompt-injection detection or any semantic judgement of tool output.
- N2. Scanning files, images, audio, documents, attachments, blob (binary) resources or any other non-text block (text `resource`
  blocks and a `resource_link`'s `uri`, `title` and `name` ARE scanned, section 7.3); scanning a task's
  spilled output file itself or its attachment bytes. (The bounded text preview of a spilled file that delivery gives the
  model IS filtered, section 8.5.)
- N3. Detecting credentials the broker injected into a tool call and the tool echoed back (needs the broker; a later cycle).
- N4. Displaying the new flag in kc-approval-ui (a later cycle, in that repository).
- N5. Changing capability notices (`kubeclaw/notice`), service-mode `/mcp` calls, gateway downloads, model replies or the
  existing guard contract.
- N6. Retroactive filtering of results already stored, and re-scanning stored task result text at delivery (delivery filters
  only the two texts it creates itself, section 8.5).
- N7. Raising or removing the other size caps listed in section 2.

## 4. Decision log

Approved before this spec (binding):

| # | Decision |
|---|---|
| D1 | Foreground wrapper, exec-template and sandbox Job logs are read with `limit_bytes = cap + 1` through `log_read_to_result` (its UTF-8 cut handling and error mapping included; `fetch_output`'s `unwrap_or_default` swallow goes). Past the cap: "tool output too large" (`tool_unavailable`). `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`, default 8388608, bounds 65536..=67108864, invalid fails startup. Release note: behaviour change. |
| D2 | Stored rows `tool_output_rule` (migration 0088): `name` (unique, `^[a-z0-9_-]{1,64}$`), matcher `{kind: literal\|regex, value <= 1 KiB}`, `action` `redact\|withhold`, `tools` (required: non-empty list of tool names as the model sees them, or exactly `["*"]`), optional public `label` (<= 40 chars `[A-Za-z0-9 _-]`), `rich` `keep\|drop` (default `keep`), `enabled`, timestamps; at most 100 rules. |
| D3 | `regex` crate with `size_limit` 1 MiB and `dfa_size_limit` 2 MiB (invalid or over-limit is a 400 at save); one detection pass (`RegexSet` for patterns, `aho-corasick` for literals), replacement only for hit rules; runs in `spawn_blocking`; per-result budget `KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS` (default 2000, 100..=10000); overrun withholds (fail closed) and counts. Only text blocks and the plain-text form of a result are matched; redact leaves non-text blocks; withhold drops everything; `rich: drop` removes the result's non-text blocks whenever that rule matched. |
| D4 | Redact replaces each match with `[redacted]` or `[redacted: <label>]`; withhold replaces the whole result with a fixed text that never names the rule. Real rule names appear only in audit rows and the authenticated admin API, never in metrics. Amended 2026-11-29 (ruling P1): `/metrics` is an unauthenticated listener, so no metric carries a rule name. |
| D5 | One engine `output_rules::apply`. (a) `finish_call`: applied to the raw result BEFORE `on_tool_result` guards (guards never see redacted spans); a guard `replace` text is filtered again before `apply_verdict`. (b) One coordinator wrapper `task::store_result` used by EVERY task-result writer (gateway capability completion, background job completion, agent task finish), and by the launcher's agent-run preview; the two `turn/mod.rs` `set_result_preview` sites derive from already-filtered content, and an "already-filtered" variant of the wrapper is the only other permitted caller. A source-scan test asserts the store's `complete_task*` and `set_result_preview` are called only from the wrapper. |
| D6 | Tool name per writer: capability completion `cap__tool` of the task's tool; job completion the tool name on the task row; agent task the agent tool name. A result from a tool named in no rule is unfiltered unless a rule uses `["*"]`. |
| D7 | Text filtered at store time is not re-scanned at delivery (a filtered marker is carried); counters count distinct filter passes; rule changes are not retroactive. |
| D8 | A compiled rule snapshot, rebuilt on every admin write and refreshed from the database every 5 s; rules take effect on the next tool call. |
| D9 | `GET /admin/tool-output-rules`, `GET\|PUT\|DELETE /admin/tool-output-rules/:name`; grant `admin:tool_output_rules`; field-specific 400s (`code` `invalid_rule`, `field`); PUT 201/200; writes audited; `kubeclaw-admin tool-output-rule ls\|get\|put --file\|delete`. |
| D10 | `filtered: none\|redacted\|withheld`, set by the coordinator, carried on the executed result into activity `tool.finished` and the admin task view; channel tool events show only the filtered text; `kubeclaw_tool_output_rule_hits_total{action}` (no rule label) and `kubeclaw_tool_output_scan_overruns_total` on `/metrics`; per-rule hits are read through the authenticated admin `GET` (per replica, since start). Amended 2026-11-29 (ruling P1). |
| D11 | Tests as in section 14. |
| D12 | No merge in this cycle. |

Details this spec chose: section 16.

## 5. The size cap (D1)

### 5.1 Configuration

`config.rs` parses `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` into `CoordinatorConfig.tool_output_max_bytes: usize` (default
`8388608`; allowed `65536..=67108864`; anything else, including an unparsable value, fails startup with the knob's name in
the message, like the other bounded knobs). The value is handed to `K8sJobRunner` at construction (a field, not a global).
It is documented as a ceiling on the log bytes the coordinator will read, not a guarantee: the kubelet rotates a container log
at its `containerLogMaxSize` (default 10 MiB), so with a cap above that size a log larger than the kubelet keeps is cut by the
kubelet before the coordinator can see it exceed the cap; operators who raise the cap must raise the kubelet setting too
(risk 402).

The background path keeps the constant `BACKGROUND_LOG_LIMIT_BYTES` (section 16, S1).

### 5.2 Reading and mapping

`log_read_to_result` gains a `limit: usize` parameter in place of the constant; `collect_background` passes
`BACKGROUND_LOG_LIMIT_BYTES`; every comparison and the `FromUtf8` raw-byte comparison use `limit`. Its behaviour for the
background caller is unchanged (the existing boundary tests keep passing with the constant passed explicitly).

`fetch_output` becomes `read_output(pods, pod_name) -> Result<String, kube::Error>` with `LogParams { container:
TOOL_CONTAINER_NAME, limit_bytes: Some(cap + 1) }`. The container is named explicitly (the pod can carry more than one
container; `fetch_container_log` already does so for init containers). `run_and_collect` replaces
`interpret_pod_exit(exit, &fetch_output(..))` with `foreground_result(exit, read, cap)`:

- `PodExit::Exited { exit_code, reason }` -> `log_read_to_result(exit_code, reason, read, cap)`. A 404 therefore is "tool could
  not be run"; too large and not-UTF-8 are the fixed platform texts; any other read error is an `Err`.
- `PodExit::Evicted { exit_code, message }` -> as `interpret_pod_exit` for an eviction (the eviction message is the answer);
  the stderr tail is taken from the read when it is `Ok` and within the cap, and is empty otherwise. An eviction is never
  reported as "too large" and a failed read never hides it.
- The `Err` of a read is converted at the call site with `tool_job_failed(job_name, tool, inv, error)`, as the neighbouring
  `wait_for_exit_code` failure is, so a transient apiserver error fails that tool call and not the turn.

The stale comment at the call site ("`fetch_output` already swallows its own log-fetch failure ...") is deleted.
`fetch_container_log` (init container diagnostics) is unchanged: it is a diagnostic tail and keeps its swallow.

The wrapper (`JobResult` from the tool's JSON), exec-template and sandbox Jobs all reach this one call, so all three get the
cap. A result that is "too large" is a `JobResult::Error { exit_code, stderr_tail: TOOL_OUTPUT_TOO_LARGE }`, which
`turn/failure.rs` already types `tool_unavailable`; no new failure code.

## 6. Rule model and storage

### 6.1 Migration `0088_tool_output_rule.sql`

```sql
CREATE TABLE tool_output_rule (
    name          TEXT PRIMARY KEY CHECK (name ~ '^[a-z0-9_-]{1,64}$'),
    matcher_kind  TEXT NOT NULL CHECK (matcher_kind IN ('literal', 'regex')),
    matcher_value TEXT NOT NULL CHECK (octet_length(matcher_value) BETWEEN 1 AND 1024),
    action        TEXT NOT NULL CHECK (action IN ('redact', 'withhold')),
    tools         TEXT[] NOT NULL CHECK (cardinality(tools) BETWEEN 1 AND 64),
    label         TEXT NULL CHECK (label ~ '^[A-Za-z0-9 _-]{1,40}$'),
    rich          TEXT NOT NULL DEFAULT 'keep' CHECK (rich IN ('keep', 'drop')),
    enabled       BOOLEAN NOT NULL DEFAULT true,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE task
    ADD COLUMN result_filtered TEXT NOT NULL DEFAULT 'none'
    CHECK (result_filtered IN ('none', 'redacted', 'withheld'));
```

`task.result_filtered` is the marker D7 asks for: the outcome of the store-time filter pass, shown in the admin task view. A
row stored before this migration, or by a pass that found nothing, reads `none`.

The 100-rule limit is enforced in the store's upsert transaction (`pg_advisory_xact_lock` on a fixed key, then a count; the
count includes disabled rules); the CHECKs are the second line for direct edits.

### 6.2 Store module `crates/store/src/tool_output_rule.rs`

`ToolOutputRule { name, matcher: Matcher { kind, value }, action, tools: Vec<String>, label: Option<String>, rich, enabled,
created_at, updated_at }`; `list`, `get`, `put` (returns `Created | Updated`, `Err(TooMany)` at 100), `delete`, and
`fingerprint` (the snapshot refresh compares it, section 7.5). `crates/store/src/task.rs`: `ResultFiltered { None, Redacted,
Withheld }`; `complete_task`, `complete_task_preferring_output` and `complete_task_in_tx` gain a trailing `filtered:
ResultFiltered` argument written in the same `UPDATE` that stores the content; `TaskRow.result_filtered` is read in `COLS`;
a read-only `tool_of(pool, source, capability, external_id) -> Option<Option<String>>` returns the row's `origin_tool`
(outer `None`: no such row). Every existing caller (tests included) passes `ResultFiltered::None`, except the wrapper.

### 6.3 Validation (shared by PUT and by snapshot build)

`output_rules::validate(&RuleInput) -> Result<ValidRule, FieldError>`; the admin route maps `FieldError` to `400
{"code":"invalid_rule","field":"<path>","message":...}`:

- `name`: the pattern above; must equal the path `:name` (`field: name`).
- `matcher.kind`: `literal` or `regex` (`field: matcher.kind`). `matcher.value`: non-empty, at most 1024 bytes
  (`matcher.value`). A `regex` value must compile with `RegexBuilder::new(v).size_limit(1 MiB).dfa_size_limit(2 MiB)` as a
  `regex::Regex` over `&str` (so `(?-u)` byte classes that can match invalid UTF-8 fail to compile) and must not match the
  empty string (`Regex::is_match("")` is false; an empty-matching rule would redact everywhere); errors name the cause in
  `message` (never echo the value back beyond the regex crate's own message, which quotes the offending fragment).
- `action`: `redact` or `withhold` (`action`).
- `tools`: a JSON array of 1..=64 strings; either exactly `["*"]` or entries that are each a tool name as the model sees it:
  1..=128 characters from `[A-Za-z0-9_./:-]` (builtin names such as `kubeclaw/run_agent`, registry tools by name,
  capability tools as `<capability>__<tool>`); `*` only alone; duplicates collapse; wildcards other than the lone `*` are
  refused (`tools`, or `tools[<i>]`).
- `label`: absent/null or `^[A-Za-z0-9 _-]{1,40}$` (`label`). It is shown to the model, the channel and any viewer of the
  result; it is not a secret.
- `rich`: `keep` (default) or `drop` (`rich`); `enabled` a boolean, default true.
- Unknown body fields are refused (`field` names the field), like the sandbox manifest.
- Set-level: the whole candidate rule set (the stored enabled rules with this one applied) must build into a snapshot
  (section 7.1); failure is `400 invalid_rule`, `field: matcher.value`, message "the rule set is too large to compile".
  A 101st rule is `409 too_many_rules`.

## 7. The engine

New module `crates/coordinator/src/output_rules/` (`mod.rs` public surface and the handle; `engine.rs` compile and scan;
`apply.rs` result shaping; `snapshot.rs` store refresh; `metrics.rs`). Dependencies added to
`crates/coordinator/Cargo.toml`: `regex` and `aho-corasick` (versions already in `Cargo.lock`).

### 7.1 Snapshot

`Snapshot { generation: u64, rules: Vec<CompiledRule> (name order), regex_set: Option<RegexSet>, regexes: Vec<Regex>,
literals: Option<AhoCorasick>, ids: ... }`. Built from the enabled rules only:

- Each regex rule compiles once as a `Regex` (for spans) with the section 6.3 limits; the `RegexSet` is built from the same
  patterns with `size_limit` = min(number of regex rules x 1 MiB, 64 MiB) and `dfa_size_limit` = min(number x 2 MiB, 64 MiB)
  (the per-rule limits do not make the sum fit in one set's limit).
- Literals go into one `AhoCorasick` (`MatchKind::Standard`, byte-exact, case-sensitive; operators who want case folding
  use a `(?i)` regex).
- `CompiledRule { name, action, label (marker text precomputed), rich, tools: Tools::All | Tools::Named(HashSet<String>),
  source: Regex(idx) | Literal(idx) }`.
- A rule that fails to compile when a snapshot is built from the database (a direct edit; the API cannot store one) is
  replaced by a synthetic `withhold` rule for the same `tools` that matches every non-empty text (fail closed), logged at
  error and counted `kubeclaw_tool_output_rule_build_errors_total`. A snapshot with such a rule is still installed.

The handle `OutputRules` (`Arc`, held in `TurnControl`, reached as `turn_control.output_rules()` beside `activity()`, and
passed to the gateway state the way the activity hub is) holds `RwLock<Arc<Snapshot>>`. Readers clone the `Arc` and release
the lock before scanning.

### 7.2 Applicability

For a tool name `T` (or none) the applicable rules are those with `Tools::All` plus those whose set contains `T`. A tool
name of `None` (a capability task whose `origin_tool` is NULL) has only the `*` rules. No applicable rule: no scan, outcome
`none`, zero cost beyond one hash lookup. Matching is exact string equality.

### 7.3 Scan

Input is a `Scannable`: an MCP result object `{content: [...], isError}`, a bare content block array (task rows), or a plain
string (agent-run previews). Text units are, in order, each block of `type: "text"` with a string `text`, or the string
itself. Every other block (image, audio, resource, resource link, anything unknown) is a non-text block and is never scanned.
Units are scanned separately: a match never spans two blocks (risk 400).

Per call, in `tokio::task::spawn_blocking`:

1. Detection, per text unit: `RegexSet::matches(unit)` gives the hit regex rules; `AhoCorasick::find_overlapping_iter(unit)`
   gives the hit literal rules. Hits whose rule is not applicable are dropped. This is the only pass over the whole text for
   rules that do not hit. Zero hits in every unit: outcome `none`, the input is returned untouched (no copy).
2. For each unit with hits: the spans of every hit rule are collected over the original text (`Regex::find_iter` for a hit
   regex rule; `find_overlapping_iter` of the literal automaton restricted to hit literal ids). Spans are sorted by start
   (then longer first, then rule name) and merged when overlapping or touching. Each merged region is replaced by one marker;
   the marker's label is that of the rule of the region's first span. Replacement is positional on the original text, so a
   marker's text can never be re-matched by another rule and the result never depends on rule order beyond the tie-break.
3. Outcome: `withhold` if any hit applicable rule has `action = withhold`; else `redact`. `rich: drop` applies when any hit
   applicable rule has it, whatever the action.

The spans are on `&str`, so every boundary falls on a character boundary (regex over `&str` guarantees it; a valid UTF-8
needle found in valid UTF-8 can only start on a boundary).

### 7.4 Result shaping

- **No hit:** unchanged, `Filtered::None`.
- **Redact:** each text unit with hits is replaced; every non-text block is kept unless `rich: drop` matched, in which case
  all non-text blocks are removed. `isError` is unchanged.
- **Withhold:** the result becomes `{"content": [{"type":"text","text": WITHHELD}], "isError": true}` with `WITHHELD =
  "tool output withheld"` (a constant; it names no rule, tool or count). Every other block is dropped.
- A text unit that becomes only markers stays (an empty text block is never produced).
- **Growth bound:** if the redacted text of a unit would exceed `max(2 x its input length, 64 KiB)`, the result is withheld and
  counted as an overrun (a pattern that matches single characters cannot inflate a result: touching spans already merge, this
  bounds the alternating case).

The output is `Applied { value, filtered: Filtered, hit_rules: Vec<(name, action)>, dropped_rich: bool }`.

### 7.5 Budget, concurrency, refresh

- Budget: `KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS`, default 2000, allowed 100..=10000, invalid fails startup. It covers the
  whole `apply` for one result (all units), including waiting for a scan slot. The scan checks an `AtomicBool` cancel flag
  and the deadline between units and between rule replacements; the awaiting side wraps the join handle in
  `tokio::time::timeout(budget)`, and on expiry sets the flag, returns the withhold outcome and increments
  `kubeclaw_tool_output_scan_overruns_total`. The blocking thread stops at its next checkpoint; the `regex` engine is linear
  time, so a single checkpoint interval is bounded.
- A process-wide `Semaphore` of `max(2, available_parallelism / 2)` scan slots limits concurrent scans so a burst cannot
  occupy the blocking pool; a slot is acquired inside the budget.
- Refresh: `OutputRules::spawn_refresher` (started with the other background tasks) reloads all rows every 5 s and installs a
  new snapshot only when the rows' fingerprint changed; a failed read keeps the current snapshot, increments the label-free
  `kubeclaw_tool_output_rule_refresh_failures_total` and logs a warning (an error from the third consecutive failure). Every
  admin PUT/DELETE, after commit, reloads from the database and installs at once (not from the request body). At startup the
  first snapshot is built before the listeners open; a failed read fails startup. Another coordinator replica is at most 5 s
  behind (risk 404).

## 8. Where rules apply (D5, D6)

### 8.1 Foreground: `finish_call`

Order, in `finish_call` (`turn/mod.rs`):

1. The dispatch result is destructured.
2. **Output rules** (new): `apply(result, Some(call.name))`. The filtered value replaces `result`; `filtered` and the rich-drop
   effect are kept on the call.
3. The rewrite note is prepended (coordinator text; a rule can neither match nor remove it).
4. `on_tool_result` guards run over the result as it now is: they never see redacted spans or a withheld original.
5. After `run_tool_result_hooks`, a `ToolResultVerdict::Replaced(text)` has `text` run through `apply` again (same tool) before
   `apply_verdict`; the outcome is the stronger of the two passes (`withheld` > `redacted` > `none`). A `Withheld` guard text
   is a coordinator or guard-name text and is not scanned (it contains no tool output).
6. `apply_verdict`, then the `set_result_preview` for a foreground subagent run uses the result after steps 2-6 (it is derived
   from already-filtered content: the call at ~3057 uses the prefiltered variant, section 8.3).

`Executed` gains `filtered: Filtered`. Effects of a rule outcome on the existing flags: `passed` (which gates the staged
deliveries of a foreground run and `withheld_read`) is false when the guard did not pass, when the rules withheld, or when
`rich: drop` removed non-text blocks; a rule `redact` with `rich: keep` leaves `passed` true (the non-text blocks were not
scanned and were kept). `withheld_read` follows `!passed` as before, so a withheld or rich-dropped `read_attachment` result
also drops its staged bytes. The metric outcome label `withheld` is true when the guard or the rules withheld.

Typed failures are unchanged: a rule never changes `failure` (as a guard verdict never does).

This covers every foreground path with one call: builtins, registry tools (wrapper, exec, sandbox, warm sandbox),
capability tools, MCP-style capability responses, the agent tools (`kubeclaw/run_agent` result) and inner calls of a subagent
run (`finish_call` is the same function for inner calls, with the inner call's tool name).

### 8.2 Task results: the wrapper `task::store_result`

New `crates/coordinator/src/task/store_result.rs`, the only module of the coordinator that calls the store's
`complete_task`, `complete_task_preferring_output`, `complete_task_in_tx` or `agent_run::set_result_preview` (besides the
prefiltered variants, section 8.3, defined in the same module). Surface:

```rust
/// The one scan of a task result: shapes `content`/`is_error`, returns what to store and the marker.
pub async fn prepare(rules: &OutputRules, w: &Writer<'_>, content: &Value, is_error: bool)
    -> anyhow::Result<Prepared>;                       // Prepared { content, is_error, filtered, hits }
pub async fn complete(pool: &PgPool, w: &Writer<'_>, p: Prepared, output_replacement: Option<&Value>)
    -> anyhow::Result<CompleteOutcome>;
pub async fn complete_in_tx(tx: &mut Transaction<'_, Postgres>, w: &Writer<'_>, p: Prepared)
    -> anyhow::Result<(CompleteOutcome, bool)>;
pub async fn set_preview(rules: &OutputRules, pool: &PgPool, tool: Option<&str>, run: Uuid,
    owner: Option<(Uuid, i32)>, text: &str) -> anyhow::Result<bool>;   // prepares and writes
```

`Writer { source, capability, external_id, tool: Option<String> }` where the tool name is resolved per D6:

| Writer (file) | `source` | Tool name used for rule selection |
|---|---|---|
| Capability completion (`gateway/tasks.rs`) | `capability` | `<capability>__<origin_tool>`, `origin_tool` read with `store::task::tool_of` just before `prepare`; `None` (only `*` rules) when it is NULL |
| Job completion (`task/background.rs` `finish_reporting`) | `job` | the row's `capability` column, which holds the tool's name for a job (the caller already has the row) |
| Agent task finish (`task/agent.rs` `complete_attempt`) | `agent` | `kubeclaw/start_agent` (`START_AGENT_TOOL`, the tool that starts every background run) |
| Capability-started run preview (`turn/agent/launcher.rs`) | n/a | see 8.4 |

`prepare` runs `apply` over `content` (a block array) with the tool name. On `withhold` it yields
`[{"type":"text","text": WITHHELD}]` with `is_error = true` (and `complete` then ignores a supplied `output_replacement`,
which would reintroduce text); on `redact` it yields the filtered array; `complete*` pass `Prepared.filtered` as the store's
`ResultFiltered`, written in the same statement as the content, preview and outbox text. An `output_replacement` (the fixed
`OUTPUT_RESULT_TEXT` of a Job whose log was unusable) is core text and is never scanned. The hit audit rows (section 9.3) are
written by `complete*` after the store returns `Completed`, never inside a transaction.

`prepare` is separate from `complete_in_tx` so that the scan (up to the budget) never runs inside the agent-finish
transaction: `complete_attempt` calls `prepare` once before it opens its transaction (the retry loop `complete_run` reuses the
same `Prepared`, so a retry never rescans or double counts) and passes it to `complete_in_tx`, which does not scan. This keeps
the scan out of the row locks and out of the lease arithmetic the module already const-asserts.

### 8.3 The prefiltered variants

The already-filtered form is `Prepared::prefiltered(content, is_error)` (no scan, `ResultFiltered::None`) and
`set_preview_prefiltered(pool, run, owner, text)`; both are `pub(crate)` in `task/store_result.rs` and are the only other way
to reach the store's writers. They exist for exactly these callers, and the source-scan test (section 14) pins the list:

- `complete_task_once` in `task/agent.rs` and the two fixed-text completions in the agent sweep (`task/agent.rs` ~188, ~200):
  the content is a fixed core text that holds no tool output (`ResultFiltered::None`).
- `turn/mod.rs` ~3057 (a foreground subagent run's preview after the guard verdict): derived from the `result` that
  `finish_call` already filtered (8.1), so a second scan would double count.
- `turn/mod.rs` ~4194 (a delivered subagent's preview after `finish_member`): derived from the delivered content, which the
  agent task writer filtered when it was stored (8.2); delivery runs no rules (N6).

### 8.4 The launcher preview

`turn/agent/launcher.rs` ~206 stores the report text of a capability-started run. It goes through the scanning
`set_preview` with the tool name `kubeclaw/run_agent` (the run's tool; a capability-started run has no model-visible tool, so
the agent tool constant stands for "an agent run"). The `AgentRunResult` the run returns to the calling capability (its
content blocks) is the capability's own data and is not filtered (it never reaches a model through this path; if the
capability returns it to a model it is a capability tool result and passes `finish_call`).

### 8.5 Delivery

Delivery (`task/delivery.rs`, `turn/mod.rs` ~4170) never re-scans the stored result text: it reads what the writers already
filtered (D7; `task.result_filtered` records that). It runs rules on exactly two texts that it creates itself, both bounded
text that reaches the model:

1. **The spill preview.** The first 16 000 characters of a Job's spilled output file (`load_output_preview`, `inj.output`)
   are passed through `apply` as a plain string when the delivery text is built, with the task's rule tool name (S11:
   `TaskInjection` gains `rule_tool: Option<String>`, computed by the same function the wrapper uses; for a Job it is the
   row's `capability`). The file itself and its attachment bytes are never scanned (N2): only the characters the model is
   about to read are. A `withhold` outcome replaces the preview with `WITHHELD`; a `redact` outcome keeps the filtered text.
   For a group member the filter runs where the member's preview is loaded (one member at a time), before the member cap
   clips it.
2. **A guard `Replaced` text.** After `run_tool_result_hooks` at delivery, a `Replaced(text)` verdict has `text` run through
   `apply` (same `rule_tool`) before `finish_member` applies it, exactly as `finish_call` does (8.1 step 5); `Withheld` and
   `core_text` results are not scanned.

Each is a distinct filter pass: counted, audited (9.3) and, for the activity hub, there is no `tool.finished` at delivery, so
no flag is published. A rule scoped to tool `X` filters `X`'s preview and guard replacement and not `Y`'s. Because the
prefiltered agent-run preview at ~4194 derives from the delivered content, it is derived from the result of these passes too.
Rule changes do not touch stored rows (risk 399).

## 9. Visibility (D10)

### 9.1 The flag

`filtered` is `none`, `redacted` or `withheld`. Computed by the engine, carried:

- on `Executed` (8.1) into `post_call`, which passes it to `ActivityTap::tool_finished` (new parameter);
- as `task.result_filtered` (6.1) for task results, shown by `GET /admin/tasks/:id` and the admin task list as
  `result_filtered` (grant `admin:tasks`, as the rest of the view).

The model never sees or sets it: nothing in the tool result, the tool schema or the system prompt mentions it, and a tool
cannot write it (it is computed from the result, not read from it).

### 9.2 Activity

`tool.finished` gains `filtered` (`none|redacted|withheld`) as a STATUS field (present at both levels, projected like `ok` and
`code`: it carries no content, rule or count). Its `[detail]` `result_text` is already the post-guard normalised result, so it
now shows the redacted text. Channel tool events (`ToolActivity`) and the model request show only the filtered text and carry
no flag. `docs/ADMIN-API.md` "Activity" documents the field; a client that does not know it ignores it.

### 9.3 Metrics and audit

- `kubeclaw_tool_output_rule_hits_total{action}`: one increment per (rule, filter pass) in which the rule hit, however
  many matches it had, and only for a rule applicable to the tool. A pass is one `apply` call: `finish_call` step 2, step 5,
  one task-writer call, one launcher preview. Prefiltered calls and the delivery of stored result text count nothing; the two delivery passes (8.5) count.
- `kubeclaw_tool_output_scan_overruns_total`: one per overrun or growth-bound withhold.
- `kubeclaw_tool_output_rule_build_errors_total` (7.1).
- `kubeclaw_tool_output_rule_refresh_failures_total` (7.5): one per failed refresh, no labels.
- Amended 2026-11-29 (ruling P1): `/metrics` is the opt-in, unauthenticated metrics listener, so no metric carries a rule name; the hit counter is labelled by `action` only. Rule names appear only in audit rows and the authenticated admin API, where each rule's `hits` counts matches per replica since process start.
- Audit: one `authz_audit` row per (filter pass, hit rule): principal = the turn's or task's principal, verb `invoke`,
  resource `tool_output_rule:<name>`, verdict `allow` for `redact` and `deny` for `withhold`, `via` `tool_output_rules`,
  `reason` `<action>: <tool or "-"> (<turn:<id> | task:<id>>)`, `agent_run_id` set inside a subagent run. Rows are best effort
  (a failed insert is logged and never changes the result), written after the result is decided, and never contain the matcher
  value or any matched text. An overrun writes one row with resource `tool_output_rule:-`, verdict `deny`, reason `scan
  overrun: <tool>`.

## 10. Admin API and CLI (D9)

All on the admin listener, same JSON error shape, same 30 s request timeout.

- `GET /admin/tool-output-rules` (grant `admin:tool_output_rules`, read): a page by name (`limit`, `cursor`).
- `GET /admin/tool-output-rules/:name` (read): the rule or `404 not_found`.
- `PUT /admin/tool-output-rules/:name` (admin): body `{name, matcher: {kind, value}, action, tools, label?, rich?, enabled?}`;
  `name` must equal `:name`. `201` created, `200` updated; the body is the stored rule `{name, matcher, action, tools,
  label, rich, enabled, created_at, updated_at}` plus `warnings` (always present). Warnings: a `tools` entry that names no
  known tool (a name with `__` whose capability is not registered, or a name with neither `__` nor `/` that is not a
  registered registry tool; builtin names are not checked); a `withhold` rule with `rich` set (`rich` has no effect on
  `withhold`); an `enabled: false` rule is accepted silently. Validation is section 6.3.
- `DELETE /admin/tool-output-rules/:name` (admin): `204` or `404`.
- The matcher value is returned as stored to a reader of the grant (a literal rule may itself be a secret: risk 403).
- Grant: `admin:tool_output_rules` is added to the canonical resource list in `admin/grants.rs` (so a role may hold it; `admin:*`
  covers it); no other grant implies it.
- Audit: a PUT writes one `authz_audit` row, verb `admin`, resource `tool_output_rule:<name>`, verdict `allow`, via `admin`,
  reason `created` or `updated: <comma list of changed field names>` (never values); a DELETE writes `deleted`. A failed audit
  write is logged and does not undo the write (as `channel_instance_routes::audit_output`).
- Every successful write installs a fresh snapshot (7.5) before answering.

`kubeclaw-admin tool-output-rule` (`bin/kubeclaw-admin.rs`): `ls`, `get <name>`, `put --file <path>` (the file's own `name` is
what is PUT to, as `volume put`), `delete <name>`; warnings print to stderr, as for sandboxes.

## 11. Configuration summary

| Variable | Default | Allowed | Meaning |
|---|---|---|---|
| `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` | `8388608` | `65536..=67108864` | Log bytes a foreground tool Job may produce; past it: "tool output too large". |
| `KUBECLAW_TOOL_OUTPUT_SCAN_BUDGET_MS` | `2000` | `100..=10000` | Time one result may take in the output-rule scan; overrun withholds. |

Both parse in `config.rs`; invalid values fail startup. There is no switch to turn the rule engine off (an empty rule table
costs one atomic load per result); the cap is the only knob that changes existing behaviour. The INSTALL variable table lists both; the `deploy/` coordinator env needs no change (defaults apply).

## 12. Failure handling

- Scan overrun, growth bound, a semaphore wait past the budget: withhold (fail closed), counted and audited.
- A rule that cannot compile from a direct database edit: synthetic withhold for its tools (7.1).
- A failed snapshot refresh: the previous snapshot stays; a failed first build fails startup.
- A failed `tool_of` read or audit insert in the wrapper: `tool_of` failure fails the completion attempt the way a failed
  store call does (the caller's existing retry or 500 applies; nothing is stored unfiltered); an audit failure is logged.
- A panic inside the blocking scan is a join error: treated as an overrun (withhold, counted).
- An oversized foreground log: `tool_unavailable` with the fixed text; the Job's pod is already finished, nothing to clean.

## 13. Security notes

- Rules are defence in depth for accidental disclosure shapes (keys, tokens, identifiers), not a sandbox: a tool that
  encodes, splits, pads or paraphrases a secret defeats a literal or regex rule. Matching is per text block, case-sensitive
  unless the regex says otherwise, with no normalisation (risk 400).
- A rule's matcher value can itself be a secret (a literal). It is stored in plaintext, shown to readers of
  `admin:tool_output_rules`, never logged, never written to an audit row or a metric label, and never echoed in a 400
  beyond the regex crate's message about its own syntax (risk 403).
- The marker and label are the only rule-derived text the model, channel and viewers see. `label` is operator-chosen,
  charset-restricted and public.
- Catastrophic backtracking is excluded by the engine (linear-time automata); a pathological but legal rule set can still make
  scans slow, which the budget turns into withheld results (an availability cost, risk 404).
- The `filtered` flag leaks the fact that something matched to anyone who sees `tool.finished` (the owner, admins and
  members at status level). It names no rule and no content.
- Ordering means guards never see what rules removed. An operator who needs a guard to decide on the secret itself (for
  example to alert) cannot; they should use a withhold rule plus the audit rows (risk 400).

## 14. Tests

Unit (`output_rules/*`):

- literal and regex hits; case sensitivity; `(?i)`; a literal containing regex metacharacters is literal;
- overlapping, touching and nested spans merge to one marker; the label of the first span (start, longer, name) is used;
  markers are never re-matched; replacement is independent of rule order;
- UTF-8: matches adjacent to multi-byte characters, a regex that can match a single multi-byte character, and a result that is all
  multi-byte text; every output is valid UTF-8;
- label validation (charset, 40 chars, 41 rejected), name pattern, value 1024 bytes ok and 1025 rejected, empty value
  rejected, `tools` rules (`*` alone, `*` with others, empty, 65 entries, bad characters), unknown field;
- regex limits: an over-limit pattern (large counted repetition) and an invalid pattern are `invalid_rule` with
  `field: matcher.value`; an empty-matching pattern (`a*`) is rejected; a `(?-u)` pattern matching invalid UTF-8 is rejected;
- single pass: a counting wrapper shows each text unit is scanned once by the set and the automaton, and `find_iter` runs only
  for hit rules; no-hit input is returned without a copy;
- budget: with a 100 ms budget and a deliberately slow scan hook (a test-only checkpoint delay) the outcome is withhold, the
  overrun counter increments and the cancel flag stops the blocking work; growth bound (a rule matching every other
  character) withholds and counts;
- shaping: non-text blocks kept on redact, removed with `rich: drop`, all dropped on withhold; `isError` kept on redact and
  forced true on withhold; the withhold text names nothing;
- applicability: a rule scoped to `X` does not hit `Y`; `*` hits all; `None` tool name only `*`;
- foreground log cap (`jobs/k8s.rs`): `log_read_to_result` with a custom limit: exactly `limit` bytes ok, `limit + 1` too
  large, a `FromUtf8` error with raw bytes above the limit is too large, within the limit is not-UTF-8, 404 is could-not-be-run,
  5xx is `Err`; a multi-byte character straddling the cut at `limit + 1`; the foreground mapping of an eviction with a failed
  or oversized read keeps the eviction message; `collect_background` keeps the constant (the existing boundary tests pass the
  constant);
- config: `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` and `..._SCAN_BUDGET_MS` default, both bounds, one below and one above, non-numeric.

Store (`crates/store/tests`): rule CRUD, name and value CHECKs, the 100-rule limit under concurrent puts, `fingerprint`
changes on update, `task.result_filtered` written with the completion in one statement, `tool_of`.

Integration (cargo, in-process with the fake runner and fake LLM: `crates/coordinator/tests/tool_output_rules_turn.rs`,
`tool_output_rules_tasks.rs`, `tool_output_rules_admin.rs`, `tool_output_rules_source_scan.rs`):

- rules run before guards: a recording `on_tool_result` guard sees `[redacted]` and never the secret; a guard `replace` whose
  text contains a matching string is filtered again before the model sees it; a rule withhold is shown to the guard as the
  fixed text;
- the filtered text is what reaches the model request, the stored `tool` row (and so the next iteration's history), the
  channel tool event, the activity hub (`result_text` and `tool.finished.filtered`) and the foreground agent-run preview
  (`agent_run.result_preview`); the flag is `redacted` or `withheld` accordingly and `none` for a clean result;
- every task writer is filtered: capability completion over the gateway, job completion (including a spill replacement left
  alone), background agent finish (inside the transaction) and the sweep's fixed-text completions (prefiltered, unchanged), and
  the launcher preview; the stored `result_content`, `result_preview`, outbox `result_text` and `task.result_filtered` all
  carry the filtered text and flag;
- source scan (`tool_output_rules_source_scan.rs`): every `.rs` file under `crates/coordinator/src` other than
  `task/store_result.rs` contains none of `complete_task(`, `complete_task_preferring_output(`, `complete_task_in_tx(`,
  `set_result_preview(`, outside comments; and `prefiltered(` and `set_preview_prefiltered(` appear only in an explicit allow-list of files and counts
  (the callers of 8.3). Adding a writer fails this test until it uses the wrapper;
- selector: a rule scoped to tool `X` filters `X`'s task result and the foreground result of `X`, and does not filter `Y`'s;
  `["*"]` filters both; a capability task row with NULL `origin_tool` is filtered only by `*`;
- `rich: keep` leaves an image block on redact; `rich: drop` removes it (and the staged media is discarded, `passed` false);
  withhold drops it whatever `rich` is;
- delivery (8.5): a Job whose spilled output file contains a matching string gives the model a follow-up turn whose preview
  holds the marker and never the string (the stored file bytes are unchanged and `read`-able by the operator); a withhold
  rule over the preview gives `WITHHELD`; the same for a group member's preview; a delivery-time `on_tool_result` guard whose
  `replace` text contains a matching string is filtered before the model sees it, and its pass is counted and audited; a rule
  scoped to `X` filters `X`'s preview and guard replacement and not `Y`'s; a spilled-file preview with no hit costs one scan
  and nothing else;
- double filtering: delivery of an already filtered task result runs no scan of its stored text and increments no counter; a hit increments
  `kubeclaw_tool_output_rule_hits_total` once per pass (one result with five matches of one rule counts once; a result hit
  by a rule at `finish_call` and again in a replaced guard text counts two passes);
- snapshot: a rule PUT through the admin route applies to the very next tool call in the same process; a rule inserted
  directly in the database applies within 6 s (refresh test with a short test-only interval); a deleted rule stops applying;
  a direct-edit uncompilable rule withholds its tools; a failed refresh keeps the old snapshot;
- admin: grant enforcement for every route and verb (read-only holder can GET not PUT; no grant 403; `admin:*` works); PUT 201
  then 200; every field error in 6.3 returns `invalid_rule` with the right `field`; `too_many_rules` at the 101st; audit rows
  for PUT and DELETE (no values) and for hits (names, no values); `GET /admin/tasks/:id` shows `result_filtered`; `/metrics`
  shows the counters (hit counter labelled by action only, no rule names) and is absent from the user listener; CLI round trip (`admin_cli.rs`: put, ls,
  get, delete, warnings on stderr);
- performance (`#[cfg(not(debug_assertions))]`, run with `cargo test --release`): 100 enabled rules (50 regex of typical key
  shapes, 50 literals) over an 8 MiB text with scattered hits completes inside the default 2000 ms budget on the gate host,
  and the same input with 5 000 ms slowed scan hook overruns;
- cap path with the fake runner: a result of `cap + 1` bytes is `tool_unavailable` "tool output too large" on the wrapper,
  exec and sandbox paths.

e2e (minikube `kubeclaw-e2e` profile, Cilium; `e2e/tests/tool_output_rules.rs`):

- an admin PUT of a regex rule scoped to `tool-http-get`; a real `tool-http-get` call whose upstream fixture (a small static
  responder added to the e2e manifests and allowed by the test's egress profile) returns a secret-shaped string: the channel
  reply and the model's view contain `[redacted: <label>]`, never the string; the activity stream (detail level) shows
  `tool.finished` with `filtered: "redacted"` and the redacted `result_text`; deleting the rule makes the next call
  unfiltered;
- a real container tool that prints `cap + 1` bytes (8 MiB plus one, below the kubelet rotation size) on the foreground path
  returns "tool output too large" (`tool_unavailable`);
- admin API and `kubeclaw-admin tool-output-rule` round trip against the cluster, including the grant check and the audit
  row.

Gate: `e2e/gate/affected.map` entries for `crates/coordinator/src/output_rules/*`, `crates/coordinator/src/task/store_result.rs`,
`crates/store/src/tool_output_rule.rs`, `crates/coordinator/src/admin/tool_output_rule_routes.rs` (select
`tool_output_rules` plus `admin_cli`), `crates/coordinator/src/jobs/k8s.rs` (additionally `tool_output_rules`);
`e2e/gate/no-cluster.txt` gains `docs_tool_output_rules`; baseline durations updated for the new e2e file;
`install_render` moves its unused-risk pin from "398. **" to "405. **" and its message's range list gains "398-404 in
docs_tool_output_rules.rs".

## 15. Docs, risks, release note

Docs:

- `docs/ADMIN-API.md`: a "Tool output rules" section (routes, body, errors, warnings, audit), `admin:tool_output_rules` added
  to the canonical grants sentence in "Authorization: grants and verbs", the `result_filtered` task field, the `filtered`
  field in "Activity", `invalid_rule` and `too_many_rules` in the error table.
- `docs/INSTALL.md`: a section "Tool output defences" next to the guards section (what the cap and the rules do, ordering with
  guards: rules first, guards see redacted text, the 8 MiB default and the kubelet `containerLogMaxSize` interaction, the
  non-goals), the two variables in the variable table, the cap noted next to the existing 8 MiB background statement (line
  ~2459 gains "foreground Job logs have their own cap"), and the guards section's "What mandatory does not cover" gains a
  sentence that rules are applied by core and are not guards.
- `docs/tool-author-guide.md` and `docs/capability-author-guide.md`: one paragraph each (a tool may see its output filtered; a
  Job's log has a cap; the withhold text).
- `CHANGELOG.md` `[Unreleased]`: added (rules, API, CLI, metrics, variables) and **behaviour change**: a foreground tool
  whose log exceeds `KUBECLAW_TOOL_OUTPUT_MAX_BYTES` (default 8 MiB) now fails with "tool output too large" where it
  previously returned the whole output; a failed log read now fails the call instead of reading as empty output.
- `docs/PROJECT-STATE.md`: current numbers and "what is built" entries for the engine, wrapper and cap; the risks below.
- `e2e/tests/docs_tool_output_rules.rs` pins the docs sentences and risks 398-404.

Risks (`PROJECT-STATE.md` section 4, a new subsection "From tool output defences, `docs/specs/2026-11-29-v2-tool-output-rules.md`"):

- 398. **Files and binary content are not scanned.** Text resource blocks (a `resource` with `text`) are scanned like text blocks, and so are a `resource_link`'s `uri`, `title` and `name`; images, audio, documents, blob (binary) resources, attachments and a task's spilled output file are never matched; `rich: drop` can remove a rule-matched result's non-text blocks but a result with only non-text blocks never matches. The spilled file itself and its attachment bytes are never scanned; only the up-to-16 000-character preview that delivery gives the model is filtered, so the model can still be given the rest of the file through a tool that reads it. A capability task whose row has no `origin_tool` is filtered only by `*` rules. A secret split across two text blocks is not matched.
- 399. **Rules are not retroactive.** A rule applies to results produced after the snapshot refresh (at most 5 s after a write on another replica); stored results, conversation history, delivered task results and activity buffers keep what they held.
- 400. **Guards never see redacted spans, and matching is literal.** `on_tool_result` guards see the result after the rules; a guard `replace` text is filtered again before it is applied, at `finish_call` and at delivery. A match never spans two text blocks, nothing is normalised or decoded, and a tool that encodes, splits or paraphrases a secret defeats a rule.
- 401. **Capability notices, service-mode `/mcp` calls, gateway downloads and model replies are unchanged.** Rules apply to tool results that reach a model or a task row; they are not applied to capability-authored notices (including a capability's `progress_note` text, which is not filtered), to `/mcp` service-mode responses, to blobs downloaded through the gateway or to the model's own replies (use `on_turn_reply` guards). Amended 2026-12-08 (tool-exec C6): a nested `/mcp tools/call` result (every delegation mode, service mode included) is now filtered by the rules flagged `apply_to_nested`; rules without the flag still do not touch it. The rest of this residual stands.
- 402. **The foreground cap is a coordinator-side ceiling under the kubelet's.** A cap above the kubelet `containerLogMaxSize` (default 10 MiB) cannot be enforced for logs the kubelet already rotated; the background path keeps its own fixed 8 MiB cap and does not follow `KUBECLAW_TOOL_OUTPUT_MAX_BYTES`; tools whose output legitimately exceeded the cap now fail.
- 403. **Matcher values are stored and shown in plaintext.** A literal rule may be a secret; any reader of `admin:tool_output_rules` (and `admin:*`) and the database sees it. Audit rows carry rule names, never matcher values or matched text; metrics carry no rule names (the hit counter is labelled by action only, and per-rule hits are read through the authenticated admin API); logs carry no matcher values.
- 404. **Fail-closed means availability cost.** A scan overrun, an expansion past the growth bound or an uncompilable stored rule withholds results; a slow rule set can withhold large results until fixed; replicas converge within 5 s of a write.

## 16. Spec choices

Where the approved decisions left a detail open (each is the option closest to the existing code):

- S1. **Background cap does not follow the variable.** `BACKGROUND_LOG_LIMIT_BYTES` stays a fixed 8 MiB: its comment ties it
  to the kubelet's 10 MiB rotation, background results land in a task row bounded by the 16 MiB decoded limit, and the
  cap's bounds (up to 64 MiB) would break both; lowering the foreground cap must not silently shrink a background tool's
  reporting.
- S2. **Eviction beats a failed read.** An evicted pod reports the eviction whatever the log read did (5.2); the read error
  mapping applies to exited pods.
- S3. **A transient log-read error fails the tool call, not the turn** (`tool_job_failed`, as the wait-for-exit failure does).
- S4. **Marker and rule persistence.** The D7 marker is a new `task.result_filtered` column in migration 0088, written in the
  completion statement; it is shown in the admin task view; delivery does not re-scan stored result text, which it knows was filtered at store time.
- S5. **Rules run before the rewrite note** is prepended, so coordinator text is never filtered; guards then see the note
  and the filtered result.
- S6. **Merged spans.** Overlapping or touching matches become one marker; the first span's rule supplies the label; markers
  are placed positionally on the original text. An empty-matching regex is refused at save.
- S7. **Withhold text and shape.** `tool output withheld`, `isError` true (as `apply_verdict`'s `Withheld`); for a task
  result the row is stored with `is_error = true` (status `failed`) and any `OUTPUT_RESULT_TEXT` replacement is ignored.
- S8. **`passed` and rich.** A rule `redact` with `rich: keep` leaves the result "passed" for delivery forwarding and staged
  media; withhold or an effective `rich: drop` clears it. The metric outcome `withheld` includes rule withholds.
- S9. **Delivery runs rules only on the two texts it creates.** The spill preview (<= 16 000 characters) and a delivery-time
  guard `Replaced` text are filtered with the task's tool name (S11); stored task result text is never re-scanned, which the
  double-filter marker (D7/S4, `task.result_filtered`) and the delivery code's reading of the already-filtered content
  guarantee. The spilled file and its bytes stay unscanned (N2).
- S10. **Scan runs outside the agent-finish transaction.** `complete_attempt` filters once before opening its transaction and
  hands the filtered content to `complete_in_tx`, so a scan never holds row locks and a retry never rescans.
- S11. **Agent and launcher tool names.** A background agent task is selected as `kubeclaw/start_agent`; a capability-started
  run's preview as `kubeclaw/run_agent`; a foreground run's result as the call's own tool name. A capability task with NULL
  `origin_tool` has no name, so only `*` rules apply.
- S12. **The launcher's `AgentRunResult` content** returned to the calling capability is not filtered (capability data).
- S13. **`tools` syntax.** Exact names only (charset above, <= 128 chars, <= 64 entries) or the lone `*`; unknown names are
  accepted with a `warnings` entry, because capability tools register independently of rules.
- S14. **`filtered` is a status-level activity field**, not detail-only: it carries no content, rule or count.
- S15. **Counters and audit.** One hit per (rule, pass); audit rows per (pass, hit rule) with verdict `allow` for redact and
  `deny` for withhold; an overrun writes one row against `tool_output_rule:-`. Growth-bound withholds count as overruns.
- S16. **Concurrency and growth bounds.** A process-wide scan semaphore of `max(2, parallelism / 2)` slots (waiting counts
  against the budget) and a per-unit output bound of `max(2 x input, 64 KiB)`.
- S17. **Uncompilable stored rule and refresh failure.** A synthetic withhold for the rule's tools; a failed refresh keeps the
  previous snapshot; a failed first build fails startup.
- S18. **Rule-set limit.** 100 rules counted including disabled ones; the 101st is `409 too_many_rules`; the combined
  `RegexSet` limits scale with the number of regex rules (capped at 64 MiB).
- S19. **No kill switch** for the engine beyond deleting or disabling rules.
- S20. **e2e cap test** prints 8 MiB + 1 byte on the default cap, below the kubelet rotation size, rather than changing the
  shared coordinator's cap.

## 17. Errata

(none yet)
