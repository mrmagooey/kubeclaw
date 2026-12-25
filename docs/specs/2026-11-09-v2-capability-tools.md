# Capability tool-surface control (`tools`: allow-list, pins, description overrides)

Amended by `docs/specs/2026-12-24-v2-security-fixes.md` (schemas): a schema outside the bounded subset behaves like one that does not compile (accepted, not validated), and an input schema over 64 KiB is listed and not validated, while an output schema over 64 KiB is still dropped at listing.

**Date:** 2026-11-09. **Base:** `v2` after the capability-upstream merge. **Scenarios:** `docs/scenarios.md` #10 (an admin
registers a new MCP server). Closes `docs/scenario-gaps.md` #10 (no tool-surface change control).

## 1. Problem

A capability's tool list is consumed live. `turn/tools.rs` `visible_capability_tools` lists every turn and the gateway `/mcp`
`tools/list` lists per request; `admit_capability_tools` drops only reserved hook names, names the model API rejects and
duplicates. Descriptions and input schemas go to the model verbatim, so a server (or a compromised one) that adds a tool or
rewrites a description or schema changes what the model is told and can call, with no admin decision and no record: the only
trace is a WARN log. The gateway `tools/call` (`gateway/mcp.rs`) calls by name without listing at all.

## 2. Decisions

| # | Decision |
|---|---|
| D1 | One optional manifest object `tools: {allow, pins, descriptions}`, `additionalProperties: false`; PUT replaces the whole manifest, so absent `tools` means no policy. Normalisation before storing and comparing: empty `pins` and `descriptions` maps are dropped; if `tools` then has no keys it is absent (so `tools: {}` and `{pins: {}}` equal absent); `allow: []` is kept (allow nothing) |
| D2 | `allow`: array of <=256 unique names `^[A-Za-z0-9_-]{1,64}$` (no `*`: absent means every tool). Present means only those tools; `[]` allows nothing |
| D3 | `pins`: object, <=256 keys of the same name pattern, value `^[0-9a-f]{64}$`: the `tool_digest` of the server's listing of that tool. A mismatch drops that tool only (fail closed) |
| D4 | `descriptions`: object, <=256 keys of the same name pattern, value 1-2048 characters; replaces the model-visible description, applied after the pin check (the pin hashes the server's original) |
| D5 | `pins` and `descriptions` names must appear in `allow` when `allow` is present; with only `pins` set, new unpinned tools are admitted (the knobs are orthogonal; docs tell operators to set `allow` to freeze the surface) |
| D6 | The policy is applied in `admit_capability_tools(capability, policy: Option<&ToolPolicy>, tools) -> Admitted { kept, dropped }` (`ToolPolicy`, `Admitted` and the function live in `crates/coordinator/src/capability/tool_policy.rs`; `turn/tools.rs` imports them from there and its old definition is removed; all existing callers and tests move to the new signature), the one seam shared by the turn, the gateway `tools/list` and the prober, so every path sees the same result. Cross-capability `collision` drops stay with the caller as today (both dropped) and are not recorded |
| D7 | `tool_digest = hex(sha256("kubeclaw.tool.v1\n" + canonical))` over `{name, description, inputSchema}` only (exactly what `McpTool` carries to the model); a missing description is `""`, a missing `inputSchema` is `{}`. A later hashed field means `v2` and a documented migration |
| D8 | Admission order (fixed): reserved hook name, invalid model name, duplicate (first kept), `allow`, pin, description override |
| D9 | The recorded surface is written only by the health prober (`capability/probe.rs`, probe identity, user-independent). Turns and the gateway never write it. It is the admin view; it is never used for enforcement |
| D10 | Surface storage: `capability_health.tool_surface JSONB` (`{partial, tools}`) replaced wholesale by an `IS DISTINCT FROM` UPDATE (replica-safe change detection), with `tool_surface_changed_at` set only on change |
| D11 | Drift audit `capability.tool_drift`, written by the prober only when the UPDATE changed the row and a pinned tool's new entry is `pin_mismatch` with a sha256 different from that tool's previously stored one |
| D12 | Enforcement happens at listing time on every listing (turn per-user listing, gateway `tools/list`, prober). Pins and `allow` do not affect health: a successful listing is healthy whatever was dropped |
| D13 | *(Superseded 2026-12-07 by docs/specs/2026-12-07-v2-tool-execution-hardening.md C2-3: every call lists its tool, unpinned tools through a 10 s cache, and a pinned tool's refusal comes before the charge.)* Gateway `tools/call`: stateless `allow` check; for a pinned tool only, a call-time listing with the caller's token through `admit_capability_tools`, refused `tool_pin_unverified` unless the tool is in `kept`. Unpinned tools pay nothing. The turn needs no call-time check (it calls only tools it listed under the policy that turn) |
| D14 | `CapabilityClient::list_tools_report_at(&McpTarget, token) -> anyhow::Result<ListReport { tools, complete }>`, whose trait default dispatches a Direct target through the existing `list_tools(endpoint, token)` (other targets through `list_tools_at`) with `complete: true`, so existing fakes that implement only `list_tools` keep working unchanged; `HttpMcpClient` overrides it (`complete: false` when a later page failed, the `LIST_TOOLS_DEADLINE` (4 s) stopped it, or the 1000-tool cap did). `list_tools_at` keeps its signature |
| D15 | A damaged stored `tools` reads as allow nothing (fail closed, as `upstream_from_db`) |
| D16 | Any manifest change, now including `tools`, resets health to `unknown` and clears `tool_surface`; a re-apply of an identical (after the D1 normalisation) manifest does not |
| D17 | The policy applies identically to `upstream` capabilities (2a) and to every other capability |
| D18 | Stored descriptions are data: truncated to 2048 characters, never sent to the model from the surface, control characters stripped by the CLI |
| D19 | Not built: a deny-list, per-user grant drops in the admin view, capping server description size, hashing annotations or `outputSchema` |

## 3. Manifest and storage

- `crates/proto/schemas/manifest-capability.schema.json`: `"tools": {"type": "object", "additionalProperties": false,
  "properties": {"allow": {"type": "array", "maxItems": 256, "uniqueItems": true, "items": {"type": "string", "pattern":
  "^[A-Za-z0-9_-]{1,64}$"}}, "pins": {"type": "object", "maxProperties": 256, "propertyNames": {"pattern":
  "^[A-Za-z0-9_-]{1,64}$"}, "additionalProperties": {"type": "string", "pattern": "^[0-9a-f]{64}$"}}, "descriptions":
  {"type": "object", "maxProperties": 256, "propertyNames": {"pattern": "^[A-Za-z0-9_-]{1,64}$"}, "additionalProperties":
  {"type": "string", "minLength": 1, "maxLength": 2048}}}}`.
- Migration `0067_capability_tools.sql` (number confirmed at plan time after 2a's `0066_capability_upstream.sql`; extend the
  `capability_manifest_writers` guard test if it lists writers): `ALTER TABLE capability_manifest ADD COLUMN tools JSONB NULL;
  ALTER TABLE capability_health ADD COLUMN tool_surface JSONB NULL, ADD COLUMN tool_surface_changed_at TIMESTAMPTZ NULL;`.
- Store: `ToolPolicy { allow: Option<Vec<String>>, pins: BTreeMap<String, String>, descriptions: BTreeMap<String, String> }` on
  `CapabilityManifest` and `CapabilityRow` as `tools: Option<ToolPolicy>`; `tools_from_db` maps a damaged value to
  `allow: Some(vec![])`. `put_capability`'s `changed` tuple, the INSERT and the ON CONFLICT list include `tools`. The health
  upsert (`capability/health.rs`) never writes or clobbers `tool_surface`. DELETE cascades.

## 4. Admin PUT validation (`validate_capability_manifest`)

With `tools` present (after the D1 normalisation), in this order, each a 400 with `error: "invalid_manifest"`:
1. Wire-schema violations (unknown member, wrong type, bad name pattern, bad pin value, description length) are refused by the
   schema validation exactly as for other members.
   Duplicate `allow` entries are refused here by `uniqueItems`; there is no separate duplicate check.
2. `tools.pins names <name>, which tools.allow does not list` (first offender in name order).
3. `tools.descriptions names <name>, which tools.allow does not list` (first offender in name order).

Warnings (200, `warnings[]`), computed against the stored surface read BEFORE the put, skipped when the surface is absent or
`partial`. A surface entry of any status (including `dropped`, e.g. `reserved_name`) counts as "contained":
- `tools.allow names <name>, which the last listing does not contain`
- `tools.pins.<name> names a tool the last listing does not contain` (no surface entry has that name)
- `tools.descriptions.<name> names a tool the last listing does not contain`
- `tools.pins.<name> does not match the last listing (<sha256>)` (only when an entry of that name exists and its digest differs; mutually exclusive with the previous pin warning)

A PUT clears the surface (D16), so a second PUT before the next probe sees no surface and emits none of these warnings (accepted limit; tested).

Always (no surface needed): `approval_tools item <name> names a tool that tools.allow excludes` and `parallel_tools item <name>
names a tool that tools.allow excludes` for each named item (not `*`) when `allow` is present and lacks it.
`changed` includes `tools`. GET/PUT echo `tools`.

## 5. Admission (`crates/coordinator/src/capability/tool_policy.rs`)

`tool_digest(tool: &McpTool) -> String` builds `{"name", "description", "inputSchema"}` and canonicalises it with its own
canonicalizer (not `turn/approval.rs` `canonical_args`): object keys sorted recursively, array order kept, compact separators,
strings and numbers serialised by serde_json's default (no extra escaping). Digest = lowercase hex of
`sha256("kubeclaw.tool.v1\n" + canonical)`. A comment states that changing the canonicalizer or the prefix breaks every pin.

Test vector (pinned in unit tests and printed in `docs/capability-author-guide.md`):
tool `{"name":"echo","description":"Echo the text back.","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}`
canonical `{"description":"Echo the text back.","inputSchema":{"properties":{"text":{"type":"string"}},"required":["text"],"type":"object"},"name":"echo"}`
digest `a5aef6b946c4ada7c105d6e333d355c06583cc04a6810a6d64563949d4406a93`.

`admit_capability_tools` returns `kept` (`(qualified name, tool)` with the description override applied) and `dropped`
(`{name, sha256, reason}`), applying D8 in order. Drop reasons: `reserved_name` (a `kubeclaw/` or `kubeclaw.` name, never
governed by `allow`, whose pattern excludes `/` and `.`), `invalid_name`, `duplicate`, `not_allowed`, `pin_mismatch`. A
duplicate is dropped before policy, so a later same-name entry cannot be admitted by a pin match. Per-user grant filtering
runs after, unchanged.

## 6. Recorded surface (prober)

`probe_one` lists with `list_tools_report_at` under its existing timeout, computes each entry against the manifest row it
loaded that tick, and builds `{partial: !complete, tools: [{name, sha256, status: "admitted"|"dropped", reason, description}]}`
sorted by name then sha256 (a listing-order change is not a change); `description` is the server's, truncated to 2048
characters. A timeout or error (page 1) leaves the stored surface unchanged. The write is
`UPDATE capability_health SET tool_surface = $1, tool_surface_changed_at = now() WHERE name = $2 AND tool_surface IS DISTINCT
FROM $1`, issued as a single statement of the form `WITH prior AS (SELECT tool_surface FROM capability_health WHERE name = $2) UPDATE
capability_health SET ... WHERE name = $2 AND tool_surface IS DISTINCT FROM $1 RETURNING (SELECT tool_surface FROM prior)`, so the
prober gets the prior surface atomically with the change (design R4); no row returned means no change. It is issued only if `health.epoch(name)` still equals the epoch read before dialling (rechecked immediately before the
UPDATE, as `health.record` does); an UPDATE matching no health row writes nothing and the next probe retries.

Drift audit `capability.tool_drift`: one row per affected pinned tool, emitted only per D11. "The tool's previously stored sha256" means
the prior surface's first non-`duplicate` entry of that name (and the new entry compared is likewise the first non-`duplicate` one).
The row is written with `kubeclaw_store::audit::insert_system_audit` (the helper for system-originated events: `principal` NULL, verb
`admin`, verdict `allow`, as the lifecycle worker and `channel_delivery_failed` rows do), `resource = "capability:<name>"`, `via` None,
`reason = "capability.tool_drift tool=<name> expected=<pin> seen=<sha256>"` (the tool name through `scrub_audit_text`), because
`authz_audit` has no detail column. Two identical probes produce zero row changes and zero audits.

Staleness: the surface is as fresh as the last successful probe (30 s plus jitter); `checked_at` is advisory (it is the health
`last_ok_at`, so it may be non-null while the surface is null or older). After a failed probe the surface keeps its old value. After a
PUT or a new capability the surface is empty until the first probe that finds a health row; the surface reflects the new policy
after the next probe (at most one probe interval; if the first UPDATE matches no health row, the following probe).

## 7. Gateway `tools/call` (`gateway/mcp.rs`)

> Note (2026-12-07): superseded by docs/specs/2026-12-07-v2-tool-execution-hardening.md C2-3 (every call lists its tool; the listing, the argument check and the pin refusal come before the charge).

1. After the manifest read and before `admit_target_gated`: if `allow` is present and lacks the raw tool name, refuse with the
   new `Reason::ToolNotAllowed` (wire code `tool_not_allowed`, HTTP 403, `permission_error`, message "the capability does not expose
   this tool"). It is audited exactly like the other gateway refusals: through `gateway::refuse`, which calls
   `kubeclaw_store::audit::write_gateway_refusal` (an `authz_audit` row, verb `invoke`, verdict `deny`, reason = the code, `via` from
   the verified token, resource = the capability's audit resource; an audit-write failure becomes `Internal`). No quota is consumed.
2. After `admit_target_gated` (policy authorize, approval gate, `tool_invocation` quota — the quota is consumed inside it,
   `mcp.rs` line ~583) and before the guards and the dial: for a tool named in `pins` only, list the capability through the resolved target (`target_for` + `list_tools_report_at`) with the identity and token the gateway's
   `tools/list` path uses for that target (`identity_for` feeding `list_tools_at`; for broker and upstream targets that is whatever
   `list_tools_at` already does, including an empty token). It cannot use `callee_identity`, which is minted after the guards. The
   listing is bounded by `LIST_TOOLS_DEADLINE`, and run `admit_capability_tools` with the same policy. Proceed only if
   the tool is in `kept`; otherwise, or on a listing error or timeout, refuse with the new `Reason::ToolPinUnverified`
   (`tool_pin_unverified`, 403, `permission_error`). No new deadline plumbing: the 4 s listing bound sits inside the existing outer `MCP_REQUEST_DEADLINE` (35 s) wrapper around the
   handler, so a listing overrun is always `tool_pin_unverified` (it fires before the outer deadline), never a raw `GatewayTimeout`.
   Quota is consumed before verification (`admit_target_gated` takes the `tool_invocation` unit before the `tools/call` handler
   reaches this step, and the listing needs the authorize and approval steps first), so a `tool_pin_unverified` refusal still costs
   one unit although the call was never dialled — accepted. The call-time listing records no
   health outcome (an unreachable capability is refused earlier). Cost: one extra list round trip per pinned-tool call.

## 8. Admin endpoint and CLI

`GET /admin/registry/capabilities/:name/tools`, grant `admin:capabilities` (read). 404 `not_found` for an unknown capability;
for a known one without a surface the body is `{"checked_at": null, "changed_at": null, "partial": false, "tools": []}`:

```json
{"checked_at": "2026-11-09T10:00:30Z", "changed_at": "2026-11-09T09:12:00Z", "partial": false,
 "tools": [{"name": "echo", "sha256": "<64 hex>", "status": "admitted", "reason": null, "description": "Echo the text back."},
           {"name": "sleep", "sha256": "<64 hex>", "status": "dropped", "reason": "not_allowed", "description": "..."}]}
```

`checked_at` is the health row's `last_ok_at` and is advisory (it may be non-null while the surface is null or older); `changed_at` is `tool_surface_changed_at`; `status` is `admitted` or `dropped`
and `reason` is null when admitted. `kubeclaw-admin registry tools <name>` (a new `RegistryAction`, capability-only, with the
usual `--token`) prints the table with C0/C1 control characters, bidi controls and ANSI escapes in names and descriptions
replaced by `?`, and the full sha256 so it can be pasted into `pins`. Cross-capability `collision` drops are not recorded, so they do not
appear; `reserved_name` entries (a hook-named tool) DO appear, as `dropped`/`reserved_name` (previously a silent drop). For same-name
entries the first is judged normally and later ones are `duplicate`; the reserved and invalid checks precede the duplicate check.

## 9. Documentation

- `docs/capability-author-guide.md`: section "Controlling a server's tool surface (`tools`)": the three members, the digest
  definition and the test vector, the workflow (register, read the endpoint, pin, set `allow`), admission order, that pins and
  `allow` are enforced at listing time, the pinned-tool call-time listing cost, and that the admin view is the probe identity's
  listing (a per-user server may differ).
- `docs/ADMIN-API.md`: field row (PUT replaces the manifest; `{}` equals absent), the refusals, the warnings, the new endpoint (noting
  that collisions are not shown and `reserved_name` entries are); gateway refusals `tool_not_allowed` and `tool_pin_unverified`. `docs/INSTALL.md`: none beyond the CLI line if admin commands are listed.
  `CHANGELOG.md` `[0.1.0]`; `docs/PROJECT-STATE.md`; `docs/scenario-gaps.md` #10 marked done; code-map row.
- Accepted limits: the admin view is the probe identity's listing; replicas racing within one probe interval may each emit a
  drift audit; pins hash name, description and `inputSchema` only; per-user grant drops are not shown; server description size
  is not capped; a tools-only PUT resets health (an `unreachable` capability is dialled again until the probe re-trips it); a
  pinned-tool gateway call refused `tool_pin_unverified` still spent its quota unit (quota precedes verification); the surface reflects a PUT only after the next probe (at most one probe interval); a second PUT before that probe gets no surface warnings.
- Follow-ups: deny-list, description size cap, per-user listing views, hashing more fields (`v2`).

## 10. Tests

- **Unit:** `tool_digest` canonical form and the pinned vector, key-order and listing-order independence, missing description
  and schema defaults, escaping; admission matrix for every reason and the D8 order (including duplicate-before-pin, override
  after pin, hooks never governed by `allow`); schema accepts/refuses each shape; PUT validation matrix and each warning,
  `{}` and `{pins: {}}` equal absent while `allow: []` is kept; existing callers and tests moved to the new `admit_capability_tools` signature; mutually exclusive pin warnings; a second PUT before the next probe emits no surface warnings; `tools_from_db` damaged value allows nothing; `ListReport` completeness (later-page failure, deadline,
  1000-tool cap) and the trait default (a fake implementing only `list_tools` still works for Direct targets); surface build sorted by name; the CLI sanitiser.
- **Integration (Postgres + fakes):** turn listing with a fake capability: `allow` hides tools, a pin mismatch drops the tool,
  an override reaches the model tool list; gateway `tools/list` identical; gateway `tools/call` refuses a non-allowed tool
  (`tool_not_allowed`, one deny `authz_audit` row) without consuming quota, a pinned tool with a drifted listing, a failed or timed-out listing (`tool_pin_unverified`, quota
  consumed), and passes an unchanged pinned tool and an unpinned tool (no extra list call); prober: two identical probes cause
  zero row changes and zero audits, a change updates `changed_at`, one `capability.tool_drift` per new mismatching sha256, a
  failed probe leaves the surface, a partial listing sets `partial`, a stale epoch writes nothing, an UPDATE with no health
  row writes nothing; a tools-only PUT clears the surface and resets health, an identical (after normalisation) re-apply does not; the drift audit row (`insert_system_audit`, resource `capability:<name>`) is asserted; the health upsert
  never clobbers `tool_surface`; endpoint 200/404/grant; PUT warnings from the pre-put surface.
- **e2e (capability-echo, `e2e/manifests/capability-echo.yaml`; `reference/capability-echo` lists `echo`, `rich`, `chat`, `embed`,
  `fetch_attachment`, `sleep` plus the hooks; it has no `whoami`, so `rich` is the excluded tool):** after every PUT, poll the admin
  tools endpoint (bounded, 90 s) until `changed_at`/the surface is non-null, never a fixed sleep (this also absorbs the T5 health-row
  race). Register with `tools.allow = ["echo"]`: the surface shows `rich` as `not_allowed`, and the model-visible list has `echo` and not
  `rich`, asserted through the gateway `tools/list` (`mcp_post` pattern in `e2e/tests/capability_composition.rs`). fake-llm's
  `GET /debug/calls` records only `{path, headers}`, not the tools array, so the turn-side tool list is pinned at integration level
  (coordinator test through `admit_capability_tools`), not in e2e. Wrong pin on `echo`: dropped, the endpoint shows
  `pin_mismatch` with the real sha256, and a re-PUT with that sha256 admits it. A description override on `echo` is the description
  seen. `kubeclaw-admin registry tools capability-echo` prints the table.
