# `on_turn_post` arguments and opt-in turn text

Status: approved (auto-develop; coherence review passed 2026-10-21). Branch `feat/turn-post-text` off v2 @ e2ae25ac.

## 1. Problem

`kubeclaw.on_turn_post` is called with `{}`. No capability can learn what was said in a turn, so a
skills capability cannot run a curator that learns from conversations (the v1 skill-harvest
pattern). `on_turn_pre` can opt in to the user's text (`include_text`, shipped @ e2ae25ac), but
nothing ever sees the model's reply.

## 2. Goals and non-goals

Goals:
- `on_turn_post` always receives `{"turn_kind", "outcome"}`.
- A capability that opts in with `hook_config: {"kubeclaw.on_turn_post": {"include_text": true}}`
  also receives the turn's user `text` and the final assistant `reply`.

Non-goals: tool calls and tool results; assistant text from intermediate tool rounds; partial text of
an interrupted turn; any skills logic in core; transcript-read APIs.

## 3. Shape

Schema `crates/proto/schemas/hook-on-turn-post-args.schema.json` (`SchemaKind::HookOnTurnPostArgs`),
`additionalProperties: false`:

```json
{"turn_kind": "inbound" | "scheduled" | "task_result",
 "outcome": "completed" | "refused" | "failed" | "cancelled",
 "text": "...", "reply": "..."}
```

`turn_kind` and `outcome` are required; `text` and `reply` are optional strings.

- `turn_kind`: `ctx.kind` (`TurnKind::as_str`), same values as `on_turn_pre`.
- `outcome`: the string `run_turn_inner` already computes for `log_finished`
  (`turn/mod.rs` ~2092): `Finished(Ok)` → completed, refusal → refused, other error → failed,
  cancelled → cancelled, timed out → failed. **Capture it (and the reply text) before the later
  `let outcome = match ending { … send_end … }` shadows the name and consumes `ending`.**
- `text` (opt-in only): exactly what `on_turn_pre` would get as `text` for this turn — the inbound
  text (`""` for an attachment-only message) or the schedule payload; absent for a task-result turn
  or a turn with no user text. Computed from the same source (`user_message`, `None` for
  `TurnKind::TaskResult`); clone it in `run_turn_inner` before it moves into `run_turn_body`.
- `reply` (opt-in only): present **iff** `outcome == "completed"`, and then equal to `out.text`, the
  text passed to `send_end`. It is `""` for a completion that carried only rich content. Absent for
  refused, failed and cancelled turns (so `""` and absent are distinguishable).

## 4. Opt-in

- Key is per hook: `kubeclaw.on_turn_post.include_text` (either spelling of the hook key, as for
  `budget_secs`). It is independent of `kubeclaw.on_turn_pre.include_text`; a capability may set
  either, both or neither.
- `hook_config_errors` (`admin/validation.rs`) now accepts `include_text` on `on_turn_pre` and
  `on_turn_post` and refuses it elsewhere with "hook_config include_text is only allowed on
  kubeclaw.on_turn_pre and kubeclaw.on_turn_post, not {hook}". The manifest JSON schema's
  description updates to match.
- `crates/store/src/hook_config.rs::include_text_for` returns true for an explicit `true` on
  `OnTurnPre` or `OnTurnPost` (per kind; the entry for the asked kind only). A non-boolean still
  reads false with a WARN.
- Widening: `widened_include_text` becomes per hook kind (or returns the list of kinds that
  widened); the existing INFO log "admin registry hook include_text widened" gains a `hook` field
  and is emitted once per widened hook. Turning on both in one PUT logs twice.
- Payload is built per capability row (new `hooks::Payload::TurnPost { args, text, reply }`, a
  `turn_post_row_payload(args, text, reply, include_text)` builder). A row without the opt-in gets
  `turn_kind` and `outcome` only.

## 5. Behaviour unchanged

- Called after `send_end`, on every ending, result discarded, fail-open, budget rules as today.
- Size: the existing 8 MiB inline ceiling applies to the whole per-row payload. Over it, that
  capability's call is skipped entirely (logged at WARN with the capability name), exactly as for
  `on_turn_pre`; no field-level truncation.
- Authorization, ordering, tokens, delegation: unchanged.

## 6. Compatibility

- Existing capabilities have no `on_turn_post.include_text`, so they never receive text or reply.
- Every `on_turn_post` capability now receives two keys instead of `{}`. A hook server whose
  `inputSchema` forbids extra properties will error; the hook is fail-open so nothing user-visible
  changes, but the WARN repeats per turn. CHANGELOG upgrade note.

## 7. Privacy wording (docs)

`reply` is model-authored and may quote or summarise tool output, attachments' transcripts or
injected context; the guarantee is "no tool calls or tool results are sent", not "no tool content
can appear". INSTALL's note on what capabilities can see and the server guide say so. A capability
storing `text`/`reply` should handle `on_principal_erased` (author guide pointer).

## 8. Reference and test support

- `capability-echo`:
  - declares `kubeclaw/on_turn_post`; on that call it records `arguments` in memory keyed by the
    verified token's `conversation_ref` (bounded map, e.g. last 256 conversations) and returns empty
    content.
  - `on_turn_pre` keeps its existing blocks byte-identical and appends a further block
    `last on_turn_post args: <compact json>` when a record exists for this conversation.
- Conformance kit: `--hook` accepts `kubeclaw.on_turn_post` / `kubeclaw/on_turn_post`; C17 sends
  `sample_turn_post_arguments()` (schema-pinned, includes `text` and `reply`). Check count stays 17.

## 9. Tests

Unit:
- `turn_post_row_payload`: each outcome; `reply` present only for completed, `""` kept; text
  present/absent per opt-in and per kind; drift pin validating the real payload against
  `HookOnTurnPostArgs`.
- outcome mapping as a pure function if extracted (all five endings).
- `hook_config_errors`: `include_text` allowed on pre and post (both spellings), refused on
  on_attachment and lifecycle hooks with the new message. `include_text_for` per kind (pre on/post
  off and vice versa). Widening per hook.
- echo: post records and is reported in the next pre for the same conversation only; absent
  otherwise. Conformance `parse_hook` and sample schema pin.

Integration (`crates/coordinator/tests/capability_hooks.rs`, Postgres fixture):
- completed turn: opted-in capability receives `turn_kind`, `outcome: completed`, `text`, `reply`
  equal to the delivered text; an un-opted capability in the same turn receives only the two base
  keys.
- task-result turn: no `text`, `reply` present.
- failed turn (fake provider error) → `outcome: failed`, no `reply`; cancelled turn → `cancelled`.
- oversize (> 8 MiB user text, `TurnContext` built directly) → the post call is skipped, turn ok.
- admin PUT: include_text on post accepted, on on_attachment 400 with the new message.

e2e (`e2e/tests/turn_post_text.rs`, real cluster, admin PUT):
- echo registered with `on_turn_pre` + `on_turn_post`, no post opt-in: send turn 1; then send turns
  until the reply shows `last on_turn_post args:` (poll, bounded ~30 s — on_turn_post runs after
  send_end); assert it has `turn_kind`/`outcome` and **no** `text`/`reply`.
- re-PUT with `kubeclaw.on_turn_post.include_text: true`: after a turn, the next turn's report shows
  `text` equal to that turn's message and `reply` equal to its reply.
- Restore echo's original manifest afterwards (snapshot first; as `RestoreEcho` does).
- docs-gate test pins the doc claims in §10.

The full e2e gate runs on the branch before merge, split in two chunks (2 h Bash cap).

## 10. Docs

- `docs/capability-server-guide.md` §6: table row arguments for `on_turn_post`; `hook_config`
  line; prose paragraph on post args, `reply` semantics and the privacy wording.
- `docs/capability-author-guide.md`: hook_config reference; a short "Learning from turns" note
  (post args, `outcome`, erase handling).
- `docs/INSTALL.md`: what capabilities can see, now including `reply` with opt-in.
- Conformance docs for `--hook`.
- `CHANGELOG.md` [0.1.0]: Added; upgrade note (base args replace `{}`).
