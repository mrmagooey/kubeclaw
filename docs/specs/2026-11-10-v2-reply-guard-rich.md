# Reply guard review of rich output (`hook_config.include_rich`, `_meta["kubeclaw/drop_rich"]`)

**Date:** 2026-11-10. **Base:** `v2` after the capability-tools merge (`b5465788`). **Scenarios:** `docs/scenarios.md` (reply guards).
Closes `docs/scenario-gaps.md` item 5 (medium): "Rich output (attachments, links) is not reviewed; `reply` is `""` for rich-only
replies. Shape: opt-in `include_rich`." Extends `docs/specs/2026-10-23-v2-hook-extensions.md` sections 3.3-3.4 (the `on_turn_reply`
contract).

## 1. Problem

`finish_covered_turn` (`turn/mod.rs`) sends an `on_turn_reply` guard `{turn_kind, reply}` (plus the opt-in `text`). On a pass the turn
delivers every staged attachment and consulted link unreviewed; on a replace or a withhold it drops all of them. The rich output of
a turn is:

- staged attachments: user-audience image, audio and document blocks from tool results, held as bytes in `TurnRichState`
  (at most 10 items and 10 MiB per turn), not yet stored;
- bound attachments: a finished background task's `output.txt` / `output-failed.txt`, already stored as a blob, carried by reference;
- consulted links: tool `resource_link` blocks and `on_turn_pre` / `on_attachment` hook links (at most 20, http(s) only).

A guard therefore cannot stop an image or a link a tool produced, a rich-only reply reaches it as `reply: ""`, and a guard that only
wants to remove the attachments has no verdict short of replacing the text. `on_tool_result` with `include_content` shows a guard the raw
blocks per call, but not the hook-supplied links, not a background task's output file and not the whole reply. The product supplies the
interface; the classifier lives in the capability.

## 2. Decisions

| # | Decision |
|---|---|
| D1 | Opt-in per row: `hook_config["kubeclaw.on_turn_reply"].include_rich` (boolean, default `false`), also under the slash spelling. Only an exact `true` opts in; a stored non-boolean reads as `false`. Refused on any other hook |
| D2 | An opted-in row's arguments gain `rich: {attachments: [...], links: [...]}`. `rich` is absent when the turn has no attachment and no link; when present it always carries both arrays (either may be empty) |
| D3 | An attachment item is `{source, name?, mimeType, size, sha256, data?, data_omitted?}` (field names mirror `on_attachment`); a link item is `{uri, title?}`. Order is the reviewed set's order: bound refs, then staged deliveries, then links. There is no `index` |
| D4 | `data` is the standard base64 of the item's exact bytes. An item whose bytes do not fit the row's budget (D5) carries `data_omitted: true` and no `data`. `data` and `data_omitted` never both appear |
| D5 | The inline budget is computed per row, after that row's base payload (`turn_kind`, `reply`, optional `text`) is serialised, so the payload can never trip the 8 MiB inline ceiling. Items are walked in order; a whole item that fits is inlined, any other is omitted and the walk continues. Never a partial item |
| D6 | Bound refs are checked against the budgets by their stored `size` BEFORE any read; only items that could be inlined by some row are fetched, once per turn, shared by every row. A read error, a missing blob or a size mismatch is a Failure for every opted-in row, judged by that row's `on_error` |
| D7 | Verdicts `deny`, `replace` and the withheld outcomes are unchanged and drop all rich output; a plain pass keeps all of it |
| D8 | One new flag, `_meta["kubeclaw/drop_rich"]: true`, on an otherwise passing response: the text is delivered unchanged and every staged attachment and link is dropped. Accepted from any `on_turn_reply` row (opted in or not), since it only narrows output. Only the exact JSON `true` counts |
| D9 | Precedence: deny > closed Failure > replace (and ambiguous / withheld) > drop_rich > pass. The flag is honoured only on a row that `judge` classifies as Pass; it is ignored on a deny, a replace and any Failure, a fail-open Failure included. It takes effect only when the turn has rich output |
| D10 | A drop leaves persistence as a Pass (held rows restored, stored content unchanged). Staged deliveries are never stored or bound; bound task refs stay bound to the conversation (they were stored before the turn) and are only left off the End |
| D11 | If a drop applies and the delivered text is empty (a rich-only reply) the user receives the fixed text `<cap>: attachments and links withheld`, `<cap>` being the first dropping row in name order; storage stays a Pass. A non-empty text is delivered unchanged. `on_turn_post` sees the delivered text |
| D12 | Audit: GuardReason `reply_rich_dropped`, written as `guard:<cap>` with verdict `allow`, one row per dropping row, only when the drop took effect (the verdict is a drop). No bytes, names, URIs or text are ever written |
| D13 | Rows without `include_rich` receive byte-identical payloads to today. The rich view is built once per turn, only when the turn has rich output and some planned row opted in |
| D14 | The guard sees a superset: everything staged, before the sink gates attachments and links by the channel's declared features (those are per-instance runtime state the turn does not hold) |
| D15 | `tool_failures` are not part of `rich` (coordinator-authored fixed text, never tool text) |
| D16 | PUT warnings: a declared `on_turn_reply` without `include_rich` warns (texts in section 3); a mandatory (`scope: "all"`) one warns more strongly. Turning `include_rich` on is logged at info |
| D17 | Uncovered paths keep their documented carve-outs (notices, coordinator-authored fixed text, capability-internal replies, endings other than a completed turn) |
| D18 | The wire schema `hook-on-turn-reply-args.schema.json` gains the optional `rich` object, closed at every level; the manifest schema gains `include_rich`. The conformance sample (no `rich`) stays valid. No migration |
| D19 | The `capability-echo` reference vehicle gets two reply triggers over `rich`; the e2e tests use it |

## 3. Configuration, validation and warnings

`hook_config` member `include_rich`: boolean, `kubeclaw.on_turn_reply` / `kubeclaw/on_turn_reply` only, default `false`.
`HookConfig.include_rich: Option<bool>`; `include_rich_for(config, kind)` is true only for `OnTurnReply` with an exact `true`;
`CapabilityRow::hook_include_rich(kind)` snapshots it with the reply plan's rows.

PUT refusals (400, from `hook_config_errors`, one per offending hook, in the style of `include_content`):

- `hook_config include_rich is only allowed on kubeclaw.on_turn_reply, not {hook}` (`{hook}` is the dotted name of the offending hook).
- A non-boolean value is refused by the manifest schema (`"include_rich": {"type": "boolean"}`), status 400, like every other boolean member.

PUT warnings (200, `warnings[]`, emitted on every PUT of a manifest that declares `kubeclaw.on_turn_reply` (either spelling) and does not
set `include_rich` to `true`; exactly one of the two, appended after the mandatory-scope warnings):

- scope `granted` (default): `on_turn_reply without include_rich: attachments and links in replies are delivered without this guard's review`
- scope `all`: `mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review`

Info log on a PUT that newly turns it on (a new capability, or an old entry that had it off or absent; respelling, an identical re-put
and narrowing are not events), one line per hook: `admin registry hook include_rich widened` with `admin`, `kind`, `name`, `hook`.

## 4. The `rich` payload

```json
{"turn_kind": "inbound", "reply": "...", "text": "...",
 "rich": {
   "attachments": [{"source": "task", "name": "output.txt", "mimeType": "text/plain", "size": 20, "sha256": "<64 lowercase hex>", "data": "<base64>"},
                   {"source": "tool", "mimeType": "image/png", "size": 70, "sha256": "<64 lowercase hex>", "data_omitted": true}],
   "links": [{"uri": "https://example.com/source", "title": "Example source"}]}}
```

| Field | Type | Presence |
|---|---|---|
| `rich` | object | opted-in rows only, and only when the turn has at least one attachment or link |
| `rich.attachments` | array, at most 10 | always present inside `rich`, possibly empty |
| `rich.links` | array, at most 20 | always present inside `rich`, possibly empty |
| `attachments[].source` | `"tool"` or `"task"` | always. `tool`: a user-audience block a tool result produced this turn. `task`: a finished background task's output file |
| `attachments[].name` | string, 1-200 characters | when the item has a sanitised name (`output.txt` / `output-failed.txt` for a task file; the resource name for a tool item); omitted otherwise |
| `attachments[].mimeType` | string | always (canonical MIME) |
| `attachments[].size` | integer >= 0 | always (bytes) |
| `attachments[].sha256` | string `^[0-9a-f]{64}$` | always, lowercase hex (duplicates were already removed by the turn) |
| `attachments[].data` | string, standard base64 of the exact bytes | when the item fits the row's budget (section 5) |
| `attachments[].data_omitted` | `true` | when the item's bytes are omitted (`data` is then absent); `data` and `data_omitted` never both appear |
| `links[].uri` | string, 1-2048 | always (validated http(s)) |
| `links[].title` | string, 1-200 | when the link has a title |

Order: bound refs (`source: "task"`), then staged deliveries (`source: "tool"`), then links in consulted order (hook links first, as on the
End). It is the reviewed set's order, not the End's position: a store failure can drop deliveries from the End. `source: "task"` is defined only
as above; no claim is made about what a guard saw earlier through `on_tool_result`.

## 5. Budget and reads

Constants (`turn/reply_rich.rs`): `REPLY_RICH_RAW_BUDGET_BYTES = 4 MiB`, `REPLY_RICH_ENVELOPE_MARGIN_BYTES = 65536`; the ceiling is
`MAX_INLINE_CONTENT_BYTES` (8 MiB).

Per row (rows share at most two distinct base lengths: with and without `text`):

1. `base_len` = length of the serialised base payload (`turn_kind`, `reply`, optional `text`, no `rich`).
2. `skeleton_len = base_len + 8 + len(serialised rich with metadata and links and every data absent)` (8 is `,"rich":`).
3. `remaining = MAX_INLINE_CONTENT_BYTES - skeleton_len - 65536` (saturating at 0).
4. `raw_budget = min(4 MiB, remaining * 3 / 4)`.
5. Walk the items in order with `left = raw_budget`: an item whose bytes are loaded and whose length is `<= left` gets `data` and `left -= length`; any other item gets `data_omitted: true` and the walk continues, so a large item does not stop later small ones.
6. Metadata and links are always included. They are bounded (10 attachments, 20 links of at most 2048 + 200 characters) and are subtracted explicitly in step 2; the 64 KiB margin only covers what the skeleton leaves out (the `"data"` keys, the `data_omitted` flags, base64 rounding).

Because base64 inflates by 4/3, the walk keeps the payload under the ceiling by construction, unless the reply itself is within the skeleton size of the ceiling (then the budget saturates at 0, the metadata is still attached and the row can pass the ceiling; accepted, practically unreachable under the model output cap); a ~7.9 MiB reply leaves a budget under 40 KiB.

Reads: a bound ref's `size` is its stored size. The distinct row budgets are computed first; for each, the walk of step 5 runs over the sizes
(deliveries are already in memory); the union of the bound items any walk would inline is fetched with
`kubeclaw_store::attachment::fetch_blob_bytes(pool, ctx.channel_instance, sha256)`, once per turn, shared by every row. At most two walks, each
at most 4 MiB, so at most 8 MiB is read per turn. A bound item no row could inline is never read. A read error, a missing blob (`None`) or a
fetched length different from the ref's `size` makes `rich` unavailable: each opted-in row is then skipped like a pre-call failure (a closed
row is a Failure record, a fail-open row contributes nothing and the original reply is delivered), and no row is called with a partial view.

## 6. The `drop_rich` verdict

`_meta["kubeclaw/drop_rich"]: true` on a response that `judge` classifies as Pass (no verdict, `isError` false, within budget). Rules:

- Accepted from any planned `on_turn_reply` row, opted in or not. A non-boolean, or `false`, is ignored.
- Honoured only when the combined verdict would otherwise be Pass (deny, closed Failure, a replace or ambiguity outrank it) and the turn has rich
  output (an attachment, a bound ref or a link). Otherwise it is ignored and writes no audit row.
- Effect: the text is delivered as it is, with no attachments and no links (`OutboundRich::default()`); the held rows are restored and the
  stored content is unchanged (a Pass). Staged deliveries are never stored; a bound task ref stays bound to the conversation.
- Delivered text: the model text when non-empty; when it is empty (a rich-only reply) the fixed text `<cap>: attachments and links withheld`,
  `<cap>` the first dropping row in name order. `on_turn_post` sees the delivered text.
- Audit: one `authz_audit` row per dropping row, resource `guard:<cap>`, verb `invoke`, verdict `allow`, reason `reply_rich_dropped`, `turn_id`
  and `via` as for every guard row.
- The tool-result and tool-call phases never see this flag (it is read only on the reply path).

## 7. Schema

`crates/proto/schemas/hook-on-turn-reply-args.schema.json` keeps `additionalProperties: false` and gains this member under `properties`
(its `description` also names `include_rich` and `rich`):

```json
    "rich": {
      "type": "object",
      "additionalProperties": false,
      "required": ["attachments", "links"],
      "properties": {
        "attachments": {
          "type": "array", "maxItems": 10,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["source", "mimeType", "size", "sha256"],
            "properties": {
              "source": { "enum": ["tool", "task"] },
              "name": { "type": "string", "minLength": 1, "maxLength": 200 },
              "mimeType": { "type": "string", "minLength": 1 },
              "size": { "type": "integer", "minimum": 0 },
              "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
              "data": { "type": "string" },
              "data_omitted": { "const": true }
            },
            "not": { "required": ["data", "data_omitted"] }
          }
        },
        "links": {
          "type": "array", "maxItems": 20,
          "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["uri"],
            "properties": {
              "uri": { "type": "string", "minLength": 1, "maxLength": 2048 },
              "title": { "type": "string", "minLength": 1, "maxLength": 200 }
            }
          }
        }
      }
    }
```

`manifest-capability.schema.json` `hook_config` entries gain `"include_rich": {"type": "boolean", "description": "on_turn_reply only: send the turn's attachments and links to the hook, with the bytes of each item that fits the payload budget. Checked at PUT by hook_config_errors."}`.

## 8. Reference vehicle (`reference/capability-echo`)

`kubeclaw/on_turn_reply` (both spellings) evaluates its existing text triggers first, unchanged, then two triggers over `arguments.rich`
(present only when the row was registered with `include_rich`):

- a link whose `uri` is exactly `https://example.com/source` (the `rich` tool's `link` kind): `_meta["kubeclaw/drop_rich"] = true`, no verdict;
- an attachment whose `data` is exactly the vehicle's own PNG (`E2E_PNG_B64`, the `rich` tool's `user_png` kind): `deny` with the message
  `the echo guard declined this attachment`.

The link rule is checked first, so a turn carrying both drops rich rather than denying. Neither fires without `include_rich`.

## 9. Documentation

- `docs/capability-author-guide.md` 5n-2: the `include_rich` member, the `rich` payload table, the budget and `data_omitted`, `drop_rich` and
  its precedence, the delivered text, the audit reason, the accepted limits; the History paragraph no longer says that staged attachments and
  links are dropped because "the hook judged text only" (they are dropped on deny, replace and withhold; kept on pass; dropped on `drop_rich`).
  5n-4: a mandatory reply guard without `include_rich` leaves attachments and links unreviewed; the recipe uses `include_rich`.
- `docs/capability-server-guide.md` (~lines 88, 97, 109): the `on_turn_reply` table row (the `rich` argument and `drop_rich`), the `hook_config` member list (`include_rich`) and the arguments paragraph (rich-only replies now carry `rich`).
- `docs/INSTALL.md`: the "Recipe: review every reply" bullet (~line 1036) gets `"include_rich": true` in its `hook_config`; the reply-hooks
  section (~1042) and the include_text paragraph (~1020) say that a guard without it leaves attachments and links unreviewed by design.
- `docs/ADMIN-API.md`: the `hook_config` row lists `include_rich`, its refusal text, the two warnings and the widening log.
- `docs/scenario-gaps.md` item 5: "(medium) Rich output ... not reviewed" becomes delivered (strike-through with a pointer to this spec).
- `CHANGELOG.md` `[0.1.0]`; `docs/PROJECT-STATE.md` new section "From the reply-guard rich review" with the accepted limits and follow-ups below.

## 10. Accepted limits and follow-ups

Accepted limits:

- An opted-in guard cannot see the bytes of an item the budget omitted; a strict guard denies or uses `drop_rich` (handles are a follow-up).
- The budget is per row: a row with a large `reply` or `text` sees fewer bytes than a row without them.
- Staged deliveries cost memory the turn already holds; reading bound blobs adds at most 8 MiB per turn (two walks of at most 4 MiB).
- A guard cannot drop one item and keep the others (all or nothing).
- On a rich-only drop the user sees the fixed text while the stored assistant row stays what the model produced.
- Each opted-in row base64-encodes its inlined items (CPU and memory per row, like `include_content`), and up to 10 bound blobs are read sequentially before the guards run (latency only).
- A fail-open guard whose bound blob could not be read lets the original reply and its rich output through, per its `on_error`.
- The guard sees a superset of what a channel delivers (sink gating by features happens after the guard).
- Bytes are what the tool produced; a guard classifies them, core does not (no scanner is built in).
- `tool_failures`, notices and coordinator-authored fixed text are not part of `rich`.

Follow-ups, none built: handles for over-budget items (a fetch route plus grants, and pre-verdict storage of staged blobs); a per-item drop
verdict; chunk-level review; an ordered rewrite pipeline.

## 11. Tests

- **Unit (store):** `include_rich_is_on_only_for_an_explicit_true_on_the_reply_hook`, `include_rich_serde_round_trips_and_refuses_a_non_boolean`
  (`hook_config.rs`).
- **Unit (proto):** `on_turn_reply_args_rich_is_optional_closed_and_exact`, `manifest_accepts_include_rich_and_refuses_a_non_boolean`
  (`crates/proto/tests/schemas.rs`).
- **Unit (coordinator `admin/validation.rs`):** `include_rich_is_only_allowed_on_on_turn_reply_with_the_exact_text`,
  `widened_include_rich_only_when_newly_on`, `reply_rich_warnings_distinguish_mandatory_from_plain_and_stay_silent_when_opted_in`.
- **Unit (coordinator `turn/reply_rich.rs`):** `the_view_is_ordered_bound_then_tool_then_links_and_omits_absent_names`,
  `a_budget_of_exactly_four_mib_fits_and_one_byte_more_is_omitted`, `a_large_item_is_omitted_and_the_walk_continues_to_later_small_ones`,
  `the_budget_shrinks_with_the_base_payload_and_a_7_9_mib_reply_omits_every_item_within_the_ceiling`, `the_flags_and_data_keys_of_a_full_view_stay_inside_the_margin`, `the_shrinking_budget_inlines_an_item_that_fits_omits_one_byte_more_and_the_payload_never_passes_the_ceiling`, `a_reply_within_the_skeleton_of_the_ceiling_saturates_the_budget_and_the_row_can_pass_it`,
  `an_unloaded_bound_item_is_omitted_even_with_budget`, `fitting_selects_only_bound_items_a_walk_would_inline`, `a_text_only_view_is_empty`;
  `has_output_is_true_for_a_delivery_a_link_or_a_bound_ref_and_false_for_nothing` (`TurnRichState::has_output`, `rich.rs`).
- **Unit (coordinator `turn/hooks.rs`):** `drop_rich_is_honoured_only_on_a_passing_row_and_ranks_below_replace`,
  `drop_rich_is_ignored_without_rich_output_and_needs_the_exact_true`, `two_droppers_write_two_rows_and_name_the_first`,
  `reply_rich_dropped_text_is_the_fixed_form`, the `GuardReason` string.
- **Unit (reference):** `on_turn_reply_rich_triggers_in_both_spellings` (`reference/capability-echo/src/main.rs`).
- **Integration (store, Postgres):** `guard_audit_writes_one_row_per_reason_with_the_right_verdict_and_prefix` (15 reasons, `reply_rich_dropped`
  is `allow`), `capability_hook_config_round_trips_is_change_detected_as_jsonb_and_reads_leniently` (extended for `include_rich`).
- **Integration (coordinator, Postgres + fakes):**
  - `hook_extensions_turn.rs`: `an_include_rich_guard_receives_the_image_and_the_link_and_a_pass_delivers_both`,
    `deny_and_replace_drop_rich_output_for_an_include_rich_guard`, `a_guard_without_include_rich_gets_todays_payload_and_text_only_turns_get_no_rich`,
    `two_rows_only_the_opted_in_one_receives_rich`, `every_built_rich_payload_validates_against_the_args_schema`,
    `drop_rich_delivers_the_text_without_rich_keeps_history_and_audits_allow`, `drop_rich_from_a_row_that_did_not_opt_in_still_drops`,
    `drop_rich_on_a_rich_only_reply_delivers_the_fixed_text`, `drop_rich_ranks_below_replace_and_closed_failure_and_two_droppers_name_the_first`,
    `an_over_budget_reply_omits_every_item_and_the_row_payload_stays_under_the_ceiling`, `unavailable_rich_fails_a_closed_row_and_skips_an_open_row`.
  - `small_items_turn.rs`: `an_include_rich_guard_sees_an_on_turn_pre_hook_link`.
  - `task_output_delivery.rs`: `an_include_rich_guard_on_a_task_result_turn_receives_the_output_bytes`,
    `an_over_budget_task_output_is_omitted_and_the_guard_still_passes`, `a_bound_output_that_cannot_be_read_fails_a_closed_reply_guard_and_an_open_one_passes` (real turn path through `finish_covered_turn`; the size-mismatch form, a missing blob being unreachable through a task turn), `drop_rich_on_a_task_result_turn_leaves_the_output_bound_but_off_the_end`.
  - `reply_guard_rich_blobs.rs`: `an_oversize_bound_ref_is_never_read`, `a_missing_bound_blob_is_an_error`, `a_stored_bound_blob_is_loaded_once_and_inlined`,
    `a_size_mismatch_is_an_error`.
  - `admin_registry.rs`: `capability_include_rich_is_validated_warns_and_logs_the_widening`; `put_all_scope_with_admin_roles_succeeds_warns_and_logs_once`
    updated for the extra warning.
- **e2e (cluster, `hook_extensions.rs`, real capability-echo, fake-llm `CALL_TOOLS`):**
  `an_include_rich_guard_sees_the_link_and_drop_rich_delivers_the_text_without_rich`,
  `an_include_rich_guard_sees_the_image_bytes_and_denies_while_a_guard_without_include_rich_delivers_it`.
- **e2e (no cluster):** `docs_reply_guard_rich.rs`.
- Levels: unit, integration and e2e all apply; there is no UI or CLI surface beyond the admin API.
