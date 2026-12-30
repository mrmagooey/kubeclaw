# v2 hook scope `own_runs`: tool hooks for a capability's own runs only

Status: approved design, not built. Date 2026-12-29. Base: `main`. Paths are relative to the repository root. It adds one `hook_config.scope` value (`own_runs`), a fail-closed reading of an unknown stored scope, one unit of guard-subject state, and changes to the capability author guide, the admin API document, PROJECT-STATE, CHANGELOG and the manifest schema. It adds no migration, no environment variable, no metric, no RBAC rule, no chart value and no wire message. It builds on `docs/specs/2026-10-30-v2-mandatory-hook-coverage.md` (the `scope` setting and the `admin:roles` rule) and `docs/specs/2026-12-26-v2-guard-coverage.md` (the matrix and recipes for an agent engine). It is written to merge after `docs/specs/2026-12-29-v2-nested-result-guards.md`; section 6 says what that changes here.

Numbers that depend on what merges before this change are marked "verify next free number at rebase": the new risk (provisionally 614), and the highest-risk pins. There is no migration in this change; if one appears it is also "verify next free number at rebase".

## 1. Context and request

An agent engine (a capability that starts runs under its task and verifies what those runs did) needs the tool calls and tool results of its own runs. Today `hook_config.scope` on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result` is `granted` or `all`. An engine that needs the output of runs it started must take `granted`; with `include_content` it then receives the arguments and raw results of its users' unrelated conversations as well, on every channel whose ceiling allows it. The input member `agent_started_via` lets it discard what is not its own, but only after receiving it.

The request: a scope value `own_runs` for those two hooks. The hook is called only for inner calls of a run this capability started (`ctx.started_via == "capability:<name>"`). The existing grant and channel-ceiling check still applies. A stored scope that is not understood must no longer widen to `granted`. There are no current deployments, so no stop release and no rollout handling are designed.

## 2. Facts the design rests on (verified in the tree)

- **Where a row is selected.** `crates/coordinator/src/turn/hooks.rs`, `run_phase_in(env, subject, kind, source)` is the one place a hook row is chosen for a phase, for the turn and for `/mcp`. Per row, in order: the declared spelling, `subject.skips(name)`, the row's payload, the scope read (`row.hook_scope(kind.hook())`), `row_in_scope` (for `Granted` the authorisation, memoised per turn by `GuardAuthz`; for `All` nothing), the size ceiling, the identity and delegation mint, then the dial. A row that is not in scope is skipped silently (`continue`), with no record.
- **What a subject knows.** `GuardSubject` carries the guarded principal, channel, hops, audit keys, `agent_run` and `turn: Option<(deps, ctx, scope)>`. The turn path builds it in `run_phase_skipping` from the `TurnContext`; `/mcp` builds it in `gateway/mcp.rs`; `run_gateway_tool_call_hooks` copies it for the second (rewrite) pass. It does not carry `started_via`; `TurnContext.started_via` (`Option<Arc<str>>`) is `Some("capability:<name>")` only for the inner calls of a run a capability started, and `None` for ordinary, scheduled and task-follow-up turns, model-started runs and `POST /v1/tool-calls`. The tool hook arguments already carry `agent_started_via` and `kubeclaw/agent_run_id` for those runs.
- **The stored scope.** `crates/store/src/hook_config.rs`: `HookScope` is `Granted | All`; `scope_for` is `All` only for a guard kind whose entry says exactly `all`; the lenient reader `hook_config_from_db` drops any other value with a warning, and every reader then sees `granted`. `mandatory_guard_hooks` (the hooks with effective scope `All`) drives the `admin:roles` check in `admin/registry_routes.rs` (PUT: old or new has one; DELETE: old has one), the PUT warnings and the `admin registry hook scope all set` log line.
- **PUT validation.** `admin/validation.rs` `hook_config_errors` refuses `scope` on a non-guard hook with one fixed sentence and a value other than `granted` or `all` with `hook_config scope must be "granted" or "all"`; the manifest schema (`crates/proto/schemas/manifest-capability.schema.json`) lists the enum `["granted", "all"]`.
- **A closed guard that cannot be called.** `skip_row` turns a pre-call problem of a closed guard row into a `NotCalled` record that `judge` and `combine_*` read as a failure: `on_tool_call` is refused with `tool call refused: guard <cap> unavailable`, `on_tool_result` is withheld with `tool result withheld: guard <cap> unavailable`, `on_turn_pre` refuses the turn, `on_turn_reply` withholds the reply.
- **Nested `/mcp` calls.** The `/mcp` subject has no `TurnContext` and no run owner in the sense above; its calls are made by a capability's own pod, not by a run the coordinator drives.

## 3. Requirements

| # | Area | Requirement |
|---|---|---|
| OR1 | Value | `hook_config.scope` accepts a third value, `own_runs`. The manifest schema enum, the author guide table row and the ADMIN-API text list it. |
| OR2 | Where allowed | `own_runs` is allowed only on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result`, in either spelling. On any other hook, including the other two guards (`on_turn_pre`, `on_turn_reply`) and every non-guard hook, a PUT or registration is refused with the fixed text of section 5.1, in the style of the existing `hook_config scope is only allowed on ...` refusal. `granted` and `all` keep their rules everywhere they have them today. |
| OR3 | Selection | A row whose effective scope is `own_runs` is selected for a call only when the call is an inner call of a run this capability started: `subject.started_via` is `capability:<row name>` exactly (a different capability's name, a model-started run, an ordinary turn, a scheduled turn, a task follow-up turn, `POST /v1/tool-calls` and every nested `/mcp` call never match). The test is on the row's own name, not on "any capability". |
| OR4 | Order | The test of OR3 is the first thing `run_phase_in` does with a row after the spelling and `skips` checks: before the payload is built, before authorisation, before the size check, before any token mint, before any dial. A row that does not match is skipped silently: no record, no authorisation row in `authz_audit`, no `GuardAuthz` entry, no request, no audit, no failure. In particular an `own_runs` hook never produces a `NotCalled` record for a call that is not its own. |
| OR5 | Grant and ceiling | A row that matches OR3 is then handled as a `granted` row: authorised once per turn through `authorize_capability_for_subject` (the guarded principal holds `invoke capability:<name>` under the channel ceiling, with the run's lineage), with a user-mode delegation for a capability that declares `uses`. A principal without the grant, or a channel whose ceiling lacks the capability, gets no hook, exactly as for `granted`. `own_runs` never widens what `granted` reaches. |
| OR6 | Coverage | For an own run, both hooks are called for every kind of inner call the run makes that is guarded today: sandbox calls (`kubeclaw/sandbox_exec`), registry calls (including built-in `kubeclaw/*` tools that are guarded), capability calls (including an in-line background tool inside the run), each with `kubeclaw/agent_run_id` set to the run's id and `agent_started_via` and `turn_kind: "agent_run"` in the arguments as today. A run nested below an own run (a subagent the run's model starts) is covered or not exactly as `TurnContext.started_via` is set for it; the plan pins what the tree does (section 5.2). |
| OR7 | Not covered | No hook request is made, for an `own_runs` row, for: an ordinary inbound turn; a scheduled turn; a task follow-up turn; a run started by the model (foreground or background); a run another capability started; `POST /v1/tool-calls`; and any nested `/mcp` call, whatever its mode (user, task, service) and whichever hook phase (the call phase and the result phase of the nested-result work). The own-guard rule (a capability's guard never guards its own `/mcp` calls) is unchanged and is not needed for these. |
| OR8 | Rewrites | A second pass after a guard rewrote the arguments (`rejudge`) selects rows by the same rule: the subject of the second pass keeps `started_via`. An `own_runs` guard that rewrote a call is skipped on the second pass like any rewriter. |
| OR9 | Admin permission | Setting or keeping `own_runs` needs no `admin:roles`; the existing `admin:capabilities` is enough. `own_runs` is not a mandatory hook: it is not in `mandatory_guard_hooks`, adds none of the mandatory PUT warnings, none of the `admin registry hook scope all set` log lines, and does not make a `user_credentials` manifest invalid. Replacing a hook whose stored scope was `all` (to `own_runs`, to `granted` or to nothing), and replacing or deleting a capability that has one, still needs `admin:roles` (the rule reads the OLD stored manifest, as today). A stored unreadable scope on a guard (OR11) counts as possibly `all` for this rule: the same `admin:roles` is required to replace or delete it. |
| OR10 | Narrowing is not an event | Changing `all` to `own_runs` is a narrowing; it is not logged as newly mandatory. Changing `own_runs` to `all` is newly mandatory: roles, warnings and the log line as today. |
| OR11 | Unknown scope | A stored `scope` on a guard hook that the reader does not understand (not `granted`, not `all`, `own_runs` on a hook other than the two tool hooks, any other string, a non-string) no longer reads as `granted`. The reader keeps a readable value and reads any other (an unknown string, a non-string) as the empty string, so the stored value is never kept; `scope_for` returns a new `HookScope::Unknown` for it. A stored guard `hook_config` entry that is not an object reads the same way: it becomes an unreadable entry, the representation of which is `{"scope": ""}` with every other member absent (the unreadable entry), so `scope_for` returns `Unknown` for it. A whole stored `hook_config` that is not an object reads as one unreadable entry for every guard hook the capability declares (keyed by the declared spelling) and as empty for every other hook. A non-guard hook keeps today's rule: its scope is ignored (it is refused at PUT and inert when seeded), and a malformed non-guard entry is dropped. |
| OR12 | What closed means | A row whose scope is `Unknown` is in scope for every principal and every call of its phase and is never authorised or dialled: it yields a `NotCalled` record with `on_error` forced to `closed`, whatever the row's own `on_error` says. The result is the guard's closed failure: the tool call is refused (`tool call refused: guard <cap> unavailable`), the tool result is withheld (`tool result withheld: guard <cap> unavailable`), the turn is refused at `on_turn_pre`, the reply is withheld at `on_turn_reply` (the reply plan includes the row, then fails it). One `error` log line per phase evaluation names the capability and the hook (never the stored value). The unavailable text and the audit reasons are the existing ones; no new `Reason`. |
| OR13 | Why closed | See section 5.3: a guard whose scope cannot be read cannot be told apart from an `all` guard with a typo. Reading it as `granted` or as `own_runs` narrows a mandatory guard silently; not calling it hides the loss. Failing closed makes the fault visible at the first call and costs availability only for a row that cannot come from a PUT (PUT refuses every such value; only a seeded or hand-edited row can hold one). |
| OR14 | Payload | The guard input and output are unchanged: no new member, no new `turn_kind`. The `agent_started_via` and `kubeclaw/agent_run_id` members stay as documented. An `own_runs` guard still sees `include_content` rules as for `granted`. |
| OR15 | Admin reads | `GET /admin/registry/capabilities/<name>` and the list answer the manifest as stored: `hook_config` shows `own_runs`; a stored scope that cannot be read (an unknown string or a non-string) is shown as the empty string, never as stored; the unreadable entry of OR11 (a malformed guard entry, or a whole malformed `hook_config` for each declared guard hook) is shown as `{"scope": ""}`. |
| OR16 | Docs | Section 7. |
| OR17 | Tests | Section 8. |
| OR18 | Hygiene | Requirement ids `OR1` to `OR18` appear only in this spec and in `e2e/tests/docs_hook_scope_own_runs.rs`. No local path, branch name, commit id, review id or banned word appears in committed text. |

## 4. Behaviour by call path

`own_runs` row of capability `C`, grant held and ceiling allowing `C`, unless a row says otherwise. "Called" means a hook request to `C`.

| Call path | Called? | Why |
|---|---|---|
| Inner call of a run `C` started, sandbox exec | yes, both hooks | OR3, OR6 |
| Same, registry or built-in tool | yes | OR6 |
| Same, capability tool (also an in-line background tool) | yes | OR6 |
| Same, with the principal lacking `invoke capability:C` or the channel ceiling lacking it | no | OR5 (nothing dialled, no `capability:C` authz allow) |
| Inner call of a run another capability `D` started | no | `started_via` is `capability:D` |
| Inner call of a model-started run (foreground or background) | no | `started_via` is none |
| Ordinary inbound turn, scheduled turn, task follow-up turn | no | `started_via` is none |
| `POST /v1/tool-calls` | no | `started_via` is none |
| Nested `/mcp` call, user, task or service mode, call phase or result phase | no | the `/mcp` subject has no `started_via` (OR7) |
| The call that starts the run (`POST /v1/agent-runs`, made by `C` itself) | no | it is not an inner call; it is a gateway call by `C` |
| A turn or reply guard row (`on_turn_pre`, `on_turn_reply`) with `own_runs` | not applicable | refused at PUT; a seeded one fails closed (OR11, OR12) |
| Any hook row with scope `Unknown` | never dialled; closed failure for every call of its phase | OR12 |

A guard registered `own_runs` for an engine can therefore verify evidence from its own runs without receiving a byte of any other conversation.

## 5. Design

### 5.1 PUT and the refusal texts

`hook_config_errors` keeps its structure. In the `scope` branch:

- a hook that is not a guard kind: the existing sentence (unchanged);
- a guard kind that is not `on_tool_call` or `on_tool_result`, with `own_runs`: `hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not <dotted hook>`;
- a value other than `granted`, `all` and `own_runs`: `hook_config scope must be "granted", "all" or "own_runs"` (replaces `hook_config scope must be "granted" or "all"`; the manifest schema enum is also widened, so a value outside the three is refused by the schema first with its own message, which is unchanged in form; the enum also lists `""`, which the admin GET shows for an unreadable stored scope, so a PUT of `""` passes the schema and is refused here with the value message; the schema description says so).

Either spelling of the hook is accepted (`entry_for` and `canonical` already read both). The unchanged `all` text (`hook_config scope is only allowed on ...`) lists the four guards and stays; the `own_runs` sentence is separate because it names two hooks.

### 5.2 Selection

`GuardSubject` gains `started_via: Option<&'a str>`: the turn path fills it from `ctx.started_via`; `/mcp` fills `None`; the copy for the second pass keeps it. In `run_phase_in`, after `skips` and before the payload is built:

```
let scope = row.hook_scope(kind.hook());          // moved up; used again below unchanged
if scope == HookScope::OwnRuns && !subject.runs_started_by(&row.name) { continue; }
if scope == HookScope::Unknown { records.push(unreadable_scope_record(...)); continue; }
```

`runs_started_by(name)` is `started_via.and_then(|v| v.strip_prefix("capability:")) == Some(name)`. For a row that matches, the later code treats `OwnRuns` as `Granted` (`row_in_scope` asks the authorisation; `is_all` is false; the delegation is the user-mode one). `row_in_scope` maps `OwnRuns` to the granted check and `Unknown` to `true` (so the reply plan keeps the row and the phase then fails it).

Nested runs: `TurnContext.started_via` is set where a capability starts a run. Whether a subagent that the model of such a run starts inherits it is decided by the tree; the plan's first task reads it and the unit test pins the observed answer. This spec does not change that propagation.

### 5.3 The fail-closed rule

Options considered for an unreadable scope on a guard:

1. Read as `granted` (today). Rejected by the request: it silently widens an `own_runs` hook written by a newer writer to all granted users (the over-share the request names) and silently narrows an `all` typo.
2. Skip the row (not called). A guard that is not called weakens safety with no trace: a mandatory guard with a typo would stop guarding anyone, and the operator would see nothing.
3. Read as the narrowest scope (`own_runs`). Narrower than the intent for an `all` typo and a silent loss of coverage for the same reason as 2.
4. Treat the guard as failed closed (chosen). The guard exists to refuse; when it cannot decide who it is for, the safe answer is the one a guard that is down gives: the call or result is held back and the operator sees the fixed `unavailable` text and the log line. The blast radius is bounded to rows that cannot come from a PUT.

A non-guard hook with an unknown scope keeps being ignored (the member has no meaning there).

### 5.4 Admin permission

`mandatory_guard_hooks` is unchanged and still means effective `all`. A new store function (`roles_guarded_hooks`) returns the guard hooks whose effective scope is `All` or `Unknown`; `registry_routes.rs` uses it for the old manifest of a PUT and a DELETE and, for the new manifest of a PUT, keeps using `mandatory_guard_hooks` (`own_runs` needs no roles; a new `Unknown` cannot be PUT). The refusal text of `require_roles_for_mandatory_scope` is unchanged.

### 5.5 Reader

`hook_config_from_db` keeps a `scope` of `granted`, `all` or `own_runs` as stored and reads any other value (an unknown string, a non-string) as `""`, with a warning for any value that is not `granted`, `all` or `own_runs` (it no longer says "read as granted"). `scope_for` is the one reader of meaning: for a guard kind, `None` and `granted` are `Granted`, `all` is `All`, `own_runs` is `OwnRuns` on the two tool hooks and `Unknown` on the other two guards, anything else `Unknown`; for a non-guard kind `Granted`.

## 6. Interaction with nested-result guards

`docs/specs/2026-12-29-v2-nested-result-guards.md` makes every `on_tool_result` guard in scope judge nested `/mcp` results through `run_phase_in` with a gateway subject. Under `own_runs` those results get no hook (OR7): the nested result phase builds its subject through the same helper as the call phase, which gives `started_via: None`, so `runs_started_by` is false and the row is skipped before any payload, authorisation or budget is considered. This change therefore has to be checked after the nested-result work is in the tree: its result phase must not select rows by another route (a precomputed list of rows, a separate budget helper, `max_gateway_guard_budget`). The stretch of the request deadline for the result phase is computed from the rows a result "may be shown to"; an `own_runs` row is never shown a nested result, so it must not lengthen the stretch (the budget helper selects with the same filter, or with `OwnRuns` rows excluded). The nested-result docs (matrix rows for nested calls, recipes) say `on_tool_result` = `yes` for nested results; they gain "except for a guard whose scope is `own_runs`". The merge order is this change last; nothing here is needed by it.

## 7. Docs to change

- `docs/capability-author-guide.md`: 5n-4 gains a section "`own_runs`" (what it is, the two hooks, who may set it, that `own_runs` needs no `admin:roles`, the fixed refusal on other hooks, what an unknown stored value does), the "Who may set it" paragraph says an `own_runs` hook is not mandatory; the `scope` row of the `hook_config` table lists the third value; 5n-1 and 5n-3 each get one sentence pointing to 5n-4. "Guarding an agent engine": the "What an engine does not get" paragraph, the matrix (a column note or a row: "Inner calls of a capability-started background run" is covered by an `own_runs` guard; nested `/mcp` calls are not) and a new recipe "Verify the evidence of your own runs" (register `kubeclaw.on_tool_result` with `include_content` and `scope: "own_runs"`; the input members it receives; that `agent_run_id` is in the call context; that no other conversation reaches it; that a guard that must judge every conversation uses `granted` or `all`).
- `docs/ADMIN-API.md`: the registry manifest section that lists `hook_config` members and the `403 escalation_refused` text: `scope` values, which one needs `admin:roles`.
- `crates/proto/schemas/manifest-capability.schema.json`: the `scope` enum and description.
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration; one scope value; the highest risk marked verify at rebase), one new accepted risk (provisionally 614, verify next free number at rebase): an unreadable stored scope withholds every call and result of its guard phase until the row is replaced, and an `own_runs` guard sees only its own runs so it cannot be the engine's defence for nested calls; and the existing risk on mandatory scope gains a line that `own_runs` is not mandatory.
- `CHANGELOG.md` `[Unreleased]`: Added (`own_runs`), Changed (an unreadable stored scope fails closed instead of reading as `granted`). No operator rollout section.
- `docs/DOC-TESTS.md`: a line for `docs_hook_scope_own_runs.rs`. `e2e/gate/no-cluster.txt` and `e2e/gate/baseline-durations.txt`: the new stem.

Pins that move with the text, each edited in the docs task: the quoted `hook_config scope must be "granted" or "all"` sentence (`docs_mandatory_hook_scope.rs` and the validation unit test), the `scope` table row (`docs_derived.rs` walks the schema properties), and any docs test that quotes a sentence this change rewrites in the matrix or recipes (found by grep, listed in the plan).

## 8. Tests

### 8.1 Unit (no database)

- `crates/store/src/hook_config.rs`: `scope_for` over every (kind, value) cell (granted, all, own_runs, unknown string, non-string, absent) for all hook kinds; the reader keeps strings and maps a non-string to `""` (which the schema admits for read-back only; a PUT of `""` is refused by `hook_config_errors`); `roles_guarded_hooks` versus `mandatory_guard_hooks`.
- `crates/coordinator/src/admin/validation.rs`: `own_runs` accepted on both tool hooks in both spellings; refused with the fixed text on `on_turn_pre`, `on_turn_reply` and on non-guard hooks; the value message; `all` rules unchanged.
- `crates/coordinator/src/turn/hooks.rs`: `runs_started_by` table (match, other capability, none, a name that is a prefix of another, `capability:` with an empty name); `row_in_scope` for the new values; `run_phase_in` with a fake capability client: an `own_runs` row gets no request, no `authz_audit` row and no record for each non-own call of section 4, and one request, one authorisation and the right `agent_run_id` for an own call; an `Unknown` row yields a `NotCalled` closed record without a request even when its `on_error` is `open`; the second pass keeps `started_via`.

### 8.2 Integration (real Postgres)

`crates/coordinator/tests/hook_scope_own_runs.rs`: a capability-started background run with a sandbox call, a registry call and a capability call: both hooks are called for each with the run id; a model-started run, an ordinary turn, a scheduled turn and another capability's run call nothing; a nested `/mcp` call (user, task and service mode; call and, once the nested-result work is in, result phase) calls nothing; no grant and a ceiling without the capability call nothing; PUT refuses `own_runs` on the other hooks and succeeds for a principal without `admin:roles`; replacing an `all` hook needs `admin:roles` and `own_runs` to `all` needs it too; a seeded unknown scope withholds a tool result and refuses a tool call under `on_error: open` as well as `closed`, and the unreadable row blocks a DELETE without `admin:roles`.

### 8.3 Cluster e2e (compile-checked by the builder, run by the controller)

In `e2e/tests/mandatory_hook_scope.rs` (or the engine run test's file; the plan decides by what has the capability-started run helper): one case where an `own_runs` `on_tool_result` guard with `include_content` is called for a capability-started run's sandbox call and registry call and records the run id, and is not called for the same user's ordinary turn that uses the same tools; one case where the same guard is not called for a nested `/mcp` call by a capability; a control with a `granted` guard that is called for all of them. Counts are read from the guard's own request log and from `authz_audit`.

### 8.4 Docs tests

`e2e/tests/docs_hook_scope_own_runs.rs`: the guide sections and recipe, the table row, the ADMIN-API text, the schema enum, the risk heading and the status row, the changelog lines, the DOC-TESTS and gate lines, the banned words over the new text, and that the `OR` ids appear nowhere else.

## 9. Out of scope and residuals

- A transcript API; any change to `granted` or `all`; guards for `on_turn_pre` or `on_turn_reply` limited to own runs; a per-run scope other than "started by this capability"; covering nested `/mcp` calls with `own_runs` (a separate capability can still use `granted` or `all`).
- An engine that wants the nested results of its own pod still needs a `granted` or `all` guard; `own_runs` is deliberately silent there.

## 10. Rollout

One release, no migration. There are no current deployments, so no stop release, no stored-form handling for an older coordinator and no operator notice beyond the CHANGELOG lines.
