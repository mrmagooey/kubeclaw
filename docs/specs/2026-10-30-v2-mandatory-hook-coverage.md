# v2 mandatory hook coverage: `hook_config.<guard>.scope: granted | all`

Status: approved design (auto-develop; coherence review passed after three rounds). Cycle 5 of the second scenario-gap
programme (`docs/scenario-gaps.md`, cross-cutting gap 6; scenario 5). Date 2026-10-30. Base: `v2` @ `3f4ac549`.
File and line references below are to that tree.

Reconciled 2026-11-07 against `v2` @ `3f4ac549`, after gaps 1 (`on_tool_call` guard, `4ab57c78`), 2 (typed failures,
`22265bbb`), 3 (hook notices, `3852c67b`, `docs/specs/2026-10-30-v2-hook-notices.md`), 5a (task progress and output,
`595bf441`, migration 0061) and 5b (task join, `3f4ac549`, migration 0062) merged. Changes, none touching the design's
decisions: (1) the permission is `admin:roles` (verb `admin`), not the draft's `admin:bindings`: no such grant exists, and
`POST|DELETE /admin/bindings` are guarded by `admin:roles` (`binding_routes.rs:49`); the draft's phrase "the same call
`create_binding_route` makes" already named that grant, so every `admin:bindings` of the draft (and of the approved decisions) reads `admin:roles` below; (2) all
file and line references re-verified, the gap-1 branch lines replaced by the merged ones, and the pointer filename fixed
(`2026-10-30-v2-mandatory-hook-coverage.md`); (3) the validation `HookKind` is the store enum (`hook_names.rs`), which
has no `is_guard`, so one is added there (D2); (4) `service_delegation` is specified with its exact helpers, epoch rule
and precedents (§4.4); (5) §4.3 lists every `capability_manifest` write path found by grep, with file and line, and the
e2e direct-SQL writers; (6) the anonymous-principal mint is traced in code and stays a required test (§4.4a, §8.2);
(7) identity-claim disclosure to an `all` guard is limited by the existing unverified-channel suppression (D4 of the
claims code), so the PUT warning is worded accordingly; (8) new §4.11 on the interactions with gaps 1, 2, 3, 5a and 5b
(including the task-join builtin); (9) two more documented holes (the 5a output preview is not shown to the result
guard; coordinator core texts); (10) the /mcp runner needs an environment/subject abstraction, specified in §4.7;
(11) the keyring loader is cited; (12) service-mode `/mcp` is named as the remaining hole in the docs wording; (13) the
docs list names the exact pinned sentences and `e2e/tests/docs_guard_hooks.rs` pins that this feature must edit; (14) all
e2e fixtures go through the admin PUT; (15) migration: none (§7).

## 1. Problem

Every guard hook runs only for principals that hold `invoke capability:<name>` under the channel ceiling (one rule:
`authorize_capability` (`tools.rs:319`) -> `authorize_capability_for` (`tools.rs:401`) in `crates/coordinator/src/turn/tools.rs`,
evaluated in `run_phase` (`hooks.rs:1563`, the `allowed` match at `:1650`) and `reply_hooks_in_scope` (`hooks.rs:1394`) in
`crates/coordinator/src/turn/hooks.rs`). An admin who wants "every chat output is safety reviewed"
(scenario 5) must bind the guard to everyone; a new role, a new group, a channel ceiling without `capability:<name>`, or
the anonymous principal (which holds no grants and cannot be bound: `POST /admin/bindings` to it returns 409, test
`binding_to_anonymous_returns_409_through_the_route`, `crates/coordinator/tests/admin_bindings.rs:727`) is silently unreviewed, with no warning and nothing in any audit
trail. The same hole exists for the argument guard (gap 1) and for the approval-adjacent controls (gap 6 as written).

Two hand-offs land here:
- Gap 1 left calls through the workload gateway `/mcp` (capability to capability, no turn) unguarded and handed "gateway
  coverage for all guards" to this cycle.
- Gap 3 (hook notices, `docs/specs/2026-10-30-v2-hook-notices.md` D14 and §4.9) recorded a deliberate carve-out: notices are capability-authored, sanitised, attributed text and do
  not pass through `on_turn_reply`; gap 6 must honour it and must not add a hook pass over them.

## 2. Goals and non-goals

Goals:
- A per-hook registry setting `hook_config.<hook>.scope` with values `granted` (default, today's behaviour, byte-for-byte)
  and `all` (the guard runs for every principal), allowed on the four guard hooks `kubeclaw.on_turn_pre`,
  `kubeclaw.on_tool_result`, `kubeclaw.on_turn_reply` and `kubeclaw.on_tool_call`.
- `all` covers every principal on every channel instance, including the anonymous principal and unverified-channel senders,
  for every turn kind, regardless of the channel ceiling.
- Setting, keeping, changing or removing an `all` hook (and replacing or deleting a capability that has one) requires
  `admin:roles` as well as `admin:capabilities`, so a capabilities-only admin cannot reach every user's text.
- An `all` guard never acts as the user: it is called with the identity token of the guarded principal and, if it declares
  `uses`, a service-mode delegation as `svc:<capability>`.
- `on_tool_call` also runs on `/mcp` capability tool calls made on behalf of an end user (user-mode delegations).
- The remaining holes in "mandatory" are documented plainly.

Non-goals:
- A coverage report endpoint (a mandatory scope removes the failure mode instead of reporting it).
- Mandatory scope for observers (`on_turn_post`, `on_attachment`, `on_task_complete`); lifecycle hooks are already
  unscoped (principal-free lifecycle token, `store::lifecycle_outbox::enqueue_in_tx`).
- `on_turn_pre`, `on_tool_result` and `on_turn_reply` on `/mcp` (no model turn exists there).
- Guarding service-mode `/mcp` calls (a capability acting as itself).
- Changing the per-tool default: a principal holding only `capability:<n>/<tool>` stays outside a `granted` hook.
- Approval (`requires_approval` / `approval_tools`): it already applies to every principal regardless of grants and is
  unchanged.
- Reviewing capability notices with `on_turn_reply` (gap 3 carve-out, §4.6).
- Any new reference-vehicle behaviour (§5).

## 3. Decisions

| # | Decision |
|---|---|
| D1 | Mechanism: per-hook `hook_config.<hook>.scope` = `"granted"` (default) or `"all"`. No coverage report. |
| D2 | Allowed only on the four guards: `on_turn_pre`, `on_tool_result`, `on_turn_reply`, `on_tool_call`. The coordinator's `turn::hooks::HookKind::is_guard` (`hooks.rs:66`) is on a six-kind enum that the validator cannot use; the validator and the store use `kubeclaw_store::hook_names::HookKind` (nine kinds), which gains `is_guard()` with the same four kinds, and the coordinator's `is_guard` delegates to it (one definition). |
| D3 | `all` covers every principal, every channel instance (ceiling ignored), every turn kind, anonymous and unverified-channel senders included. |
| D4 | `all` guards never call `authorize` for scope: no `capability:<guard>` authz audit row for them. Guard outcomes audit as today. |
| D5 | An `all` guard gets the identity token of the guarded principal (claims per its `identity_claims` declaration) and, only if `uses` is non-empty, a service-mode delegation as `svc:<capability>` from a new `service_delegation` helper. Never a user-mode delegation, never user credentials. |
| D6 | PUT refuses a manifest that declares non-empty `user_credentials` together with any `all` guard hook: 400, code `mandatory_guard_user_credentials`. |
| D7 | `admin:roles` (verb `admin`) is required on a PUT that sets `all` anywhere, on any PUT that replaces a capability that currently has an `all` hook (any field), and on DELETE of such a capability. Operator-trusted paths (seed fixture, direct SQL) have no admin principal and are documented. |
| D8 | An existing `all` hook stays in force if the admin who set it later loses `admin:roles`. |
| D9 | `/mcp`: `on_tool_call` runs on capability tool calls under user-mode (turn, task) delegations with `turn_kind: "gateway"`; service-mode calls are unguarded (documented hole). The calling capability's own guard is skipped. **Amended 2026-12-08 (tool-exec C8): service-mode calls are guarded as `svc:<capability>`; see the amendment under 4.10.** |
| D10 | On `/mcp` a `granted` guard gets the end user's identity token and a child user-mode delegation (same mode, depth + 1, the gateway's existing child-delegation minting); an `all` guard gets D5's service delegation. |
| D11 | Per-tool grants are unchanged under `granted` (D7 of the design): documented; operators needing coverage use `all`. |
| D12 | The keyring is required in production (`KUBECLAW_KEYRING_PATH`, §4.8); `Option<KeyRing>` is a test affordance, and with `None` `run_phase` and `reply_hooks_in_scope` return no hooks at all. No fail-closed rule, startup unchanged. |
| D13 | Gap 3 carve-out: an `all` `on_turn_reply` guard does not review notices; documented next to the option. |
| D14 | Scope for `on_turn_reply` is resolved once in `reply_hooks_in_scope` when the plan is taken; the reply `run_phase` does not re-evaluate it. |
| D15 | Anonymous-principal mint is a required, blocker-level test (§8.2). |

## 4. The interface

### 4.1 Config key and validation

`hook_config["kubeclaw.on_turn_pre" | ...]` accepts one new optional member:

```json
{"kubeclaw.on_turn_reply": {"scope": "all", "on_error": "closed", "include_text": true}}
```

- Store: `kubeclaw_store::hook_config::HookConfig` (`crates/store/src/hook_config.rs`, `deny_unknown_fields`) gains
  `scope: Option<String>` (`skip_serializing_if = "Option::is_none"`, so a manifest without it serialises unchanged). A new
  `HookScope { Granted, All }` and `scope_for(&map, kind) -> HookScope` follow the existing `on_error_for` (`:254`) /
  `include_text_for` (`:244`) pattern; `hook_config_from_db` (the lenient reader, one `match` arm per member) gains a `scope`
  arm; `CapabilityRow` gains `hook_scope(kind)` next to `hook_on_error` (`crates/store/src/capability.rs:53`). A pure
  `mandatory_guard_hooks(hooks: &[String], config) -> Vec<HookKind>` (declared guard kinds whose `scope_for` is `All`) lives in
  `hook_config.rs` and is the one definition the validator, the PUT/DELETE permission check, the warnings and the runtime share
  (the PUT and the stored `CapabilityManifest` carry `hooks` and `hook_config` at `registry.rs:287`, so no `CapabilityRow` is needed).
- (spec decision) A stored value other than exactly `"all"` reads as `granted` and warns once. Why: every lenient reader
  there fails to the narrower disclosure (a non-boolean `include_text` reads as off), and stored values only come from the
  validated PUT or from seeding.
- (spec decision) "Effective all" is `scope_for(...) == All` for a kind that is a guard AND is declared in `hooks`. Why: a
  `scope` on an undeclared hook is already refused at PUT (`hook_config configures ..., which hooks does not declare`), so
  the runtime and the admin checks use one definition and an undeclared stored entry has no effect.
- Manifest schema `crates/proto/schemas/manifest-capability.schema.json` (`hook_config` at `:30`, value object `additionalProperties: false`): the value object gains
  `"scope": {"type": "string", "enum": ["granted", "all"], "description": "..."}`. Schema tests in
  `crates/proto/tests/schemas.rs` and `crates/proto/src/schema.rs` pin it.
- `admin::validation::hook_config_errors` (`crates/coordinator/src/admin/validation.rs:735`; its unit test is `hook_config_errors_enforce_the_per_kind_rules`, `:1253`; the checks are per member, so `on_tool_call` "accepting only `budget_secs` and `on_error`" falls out of the other members' own rules and `scope` needs only its own check):
  - `scope` on any hook other than the four guards: `hook_config scope is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {hook}` (dotted names via `HookKind::dotted`, same shape as the existing `on_error` message).
  - value not `"granted"` / `"all"`: `hook_config scope must be "granted" or "all"`.
  - Both are 400 through the existing `validate_capability_manifest` path.
- `user_credentials` conflict (D6): after validation, if `manifest.user_credentials` is non-empty and any declared guard hook
  is effective `all`, the PUT returns `AdminError::bad_request("mandatory_guard_user_credentials", "capability {name} declares user_credentials and a mandatory (scope all) guard hook; a mandatory guard never receives user credentials")` with `field: "user_credentials"`.
  (spec decision) The conflict is checked against ANY `all` guard, not only `on_turn_pre`. Why: user credentials are minted
  only for `on_turn_pre` today, but a rule that depended on which hook later gains credentials would be a trap; the simple
  rule matches the design wording.
- PUT warnings (appended to the existing list; each hook name dotted):
  - for every effective `all` hook: `hook {hook} is mandatory for all principals, including anonymous and unverified-channel senders`
  - when additionally the manifest declares `identity_claims`: `identity_claims disclose the declared username/email/groups of all principals on verified channels to capability {name} (hook {hook} has scope all)`
  - (spec decision) when additionally `uses` is non-empty: `hook {hook} is mandatory and capability {name} declares uses: its own gateway calls run as svc:{name}, which must exist and be active or the guard fails per its on_error`. Why: a missing or disabled service principal turns every covered turn into a guard failure (§4.5), and this is the one moment the operator can see it; it costs no extra read.
  - The `all` warnings are emitted on every PUT of a manifest that has an `all` hook (not only on change), because they
    describe a standing condition; they are informational and never block.
  - The warnings are assembled next to `identity_claims_warnings`, `endpoint_warnings` and `on_tool_call_warnings` in `put_capability_route` (`registry_routes.rs:727-729`).
- GET `/admin/registry/capabilities/:name` already returns `hook_config`, so `scope` is visible without a change.

### 4.2 Permission rules

Constant `GRANT_ROLES = "admin:roles"`, verb `Verb::Admin`, checked with the admin module's `require_admin_grant`
(the same call `binding_routes::create_binding_route` makes). `admin:capabilities` is still required first.

A request needs `admin:roles` when ANY of:
1. the PUT's new manifest has an effective `all` guard hook (sets or keeps `all`);
2. the PUT replaces a stored capability that currently has an effective `all` guard hook, whatever field changes (image,
   endpoint, `identity_claims`, `include_text`, `hooks`, `hook_config`, `uses`, ...), including a change `all` -> `granted`
   or dropping the hook;
3. DELETE of a stored capability that currently has an effective `all` guard hook.

Refusal: `403`, `AdminError::forbidden_because("escalation_refused", "changing a capability with a mandatory (scope all) guard hook requires the `admin admin:roles` permission")`, and `escalation::log_refusal(actor, "capability", &name, "set_mandatory_scope" | "replace_mandatory_scope" | "delete_mandatory_scope", &NotDominated { missing_grant: "admin admin:roles" })` (`crates/coordinator/src/admin/escalation.rs`; the same
shape `guard_workload_change` uses in `registry_routes.rs`).

(spec decision) Ordering in `put_capability_route` (`registry_routes.rs:644`): after name and schema validation and the `manifest.name == URL name`
check (`:674`, so malformed input is a 400, not a 403 probe), after `guard_workload_change` (defined `:599`, called `:687`), before the
`old_hooks` read and `put_capability_with_principal` (`:700`).
The stored manifest is read with `registry::get_capability`; unlike the informational `old_hooks` read, a failure of this
read is a 500 (fail closed). Why: it decides an authorization.

(spec decision) In `delete_capability_route` (`registry_routes.rs:844`) the check runs after `require_admin_grant(admin:capabilities)` and before
`retire_service_principal` (`:861`). Why: retirement is a side effect that must not happen on a refused delete.

Existing `all` hooks stay in force if the setter later loses `admin:roles` (D8): nothing re-evaluates past writes.
The role/binding escalation guards (`admin/escalation.rs`) are untouched.

Naming: the grant is `admin:roles` because that is the resource `POST|DELETE /admin/bindings` (`binding_routes.rs:49`, checks at `:189`,
`:310`) and `PUT|DELETE /admin/roles/:name` require; whoever may bind a guard to everyone is who may make a guard apply to everyone. No new
resource name is introduced (the admin resource list in `ADMIN-API.md` is unchanged).

### 4.3 Every write path to `capability_manifest`

Grepped across the whole worktree (`crates`, `deploy`, `scripts`, `reference`, `conformance`, `e2e`, migrations) for
`INSERT INTO` / `UPDATE` / `DELETE FROM capability_manifest` at `3f4ac549`. The table is created by `0003_registry.sql` and
extended by `0018`, `0025`, `0026`, `0031`, `0046`, `0048` (`hook_config`), `0052`; no migration contains a data
`UPDATE`/`INSERT` on it. There is no separate "install", "bootstrap", "enable" or "rotate" writer for capabilities: those
words name other tables (see "do not touch the manifest" below). Production writers:

| Path | Code | Treatment |
|---|---|---|
| PUT `/admin/registry/capabilities/:name` (also `kubeclaw-admin registry put capability`, which calls this route) | `registry_routes::put_capability_route` (`registry_routes.rs:644`, store call `:700`) -> `store::registry::put_capability_with_principal` (`registry.rs:654`; `INSERT ... ON CONFLICT (name) DO UPDATE` at `:702`) | Validation §4.1 and permission rules §4.2 (1) and (2). |
| DELETE `/admin/registry/capabilities/:name` (also `kubeclaw-admin registry delete capability`) | `registry_routes::delete_capability_route` (`:844`, store call `:872`) -> `store::registry::delete_capability` (`registry.rs:955`; `DELETE` at `:956`) | Permission rule §4.2 (3). |
| `kubeclaw-coordinator seed-e2e-fixture` (`--register-capability`) | `bin/kubeclaw-coordinator.rs` seed (`INSERT ... ON CONFLICT (name) DO UPDATE` at `:1966`, gated by `seed_fixture_allowed`, `:66`) | Operator-trusted, test-only, no admin principal; no check. It sets `hook_config = '{}'` on conflict, so a re-seed CLEARS any `all` scope, and it cannot express `scope`. Documented; e2e fixtures that need `all` go through the admin PUT, as `register` in `e2e/tests/guard_hooks.rs:167` does. |
| `store::registry::put_capability` (non-`_with_principal` wrapper) | `registry.rs:645`; callers outside tests: none (`turn/tools.rs:1355` is `#[cfg(test)]`) | Library function; the route is the only production caller. No check at this layer by design (it has no principal); the plan adds a code comment pointing at §4.2 so a future caller routes through the admin route. |

Test-only writers (not production paths, listed so the scan below can allow them): in-crate `#[cfg(test)]` code in
`crates/coordinator/src/gateway/mod.rs` (`:1617` insert, `:1652` delete), `crates/coordinator/tests/*` and
`crates/store/tests/*` fixtures, and direct `psql` in e2e fixtures (`e2e/tests/task_complete_hook.rs:50,75,81`,
`e2e/tests/small_interface_items.rs:84,90,110,162`: restore or reset `echo`'s `hooks`/`hook_config`/`uses`; they never set
`scope`). Cascade: `capability_health` `ON DELETE CASCADE` (`0032`), a derived table, nothing to guard.

Paths that look like writes but do not touch the manifest, and so need no check: `kubeclaw-admin capability service-token
mint|rotate` (`service_token_routes.rs:112`, `:164`; they create or bump the `"user"` row `svc:<cap>`: `create_service_principal`,
`rotate_service_token_epoch`) and `user enable|disable svc:<cap>`; `retire_service_principal` (called by the delete route); the
registry PUT for tools and channels (`tool_manifest`, `channel_manifest`); the OCI registry service. Rotation, retirement and
disabling DO change whether an `all` guard's service delegation can be minted (§4.4, §4.8). Direct SQL by a database
operator is out of band and out of scope; docs say the manifest table is operator-trusted.

The plan must add one test per row that the table marks as checked (§8) and a grep-style guard test (a source scan in the
docs-test style) that fails if a new `INSERT INTO capability_manifest` / `UPDATE capability_manifest` /
`DELETE FROM capability_manifest` appears under `crates/*/src`, `deploy`, `scripts`, `reference` or `conformance` outside
`crates/store/src/registry.rs`, `crates/coordinator/src/bin/kubeclaw-coordinator.rs` and `crates/coordinator/src/gateway/mod.rs`
(its `#[cfg(test)]` module). Test directories (`crates/*/tests`, `e2e`) are fixtures and excluded.

### 4.4 Identity and delegation for `all` calls

`run_phase` (`hooks.rs:1563`, the loop that authorizes, mints and dials) is the single place a row is prepared. For a row whose
`hook_scope(kind)` is `All` (read off the loaded row; for `on_turn_reply`, off the planned snapshot row):
- No `authorize_capability` call and no `GuardAuthz` entry (D4). The row is in scope unconditionally.
- Identity token: unchanged, `mint_workload_identity` (`principal_claims.rs:182`, called at `hooks.rs:1712`) for the GUARDED principal
  (`ctx.principal`) with `ClaimsContext::Channel(&ctx.channel_instance)` and the row's `identity_claims` declaration.
  `channel_verified` and `channel_trust` therefore stay truthful (an unverified channel's sender is still labelled so), and the
  existing disclosure rule (`principal_claims.rs:59`, D4 there: username/email/groups are disclosed only when the channel is
  verified or the context is service) still applies: an `all` guard receives declared claims for verified-channel senders only.
- Delegation: `service_delegation(...)` instead of `turn_delegation(...)` (`delegation.rs:10`, called at `hooks.rs:1740`); a new
  helper next to `turn_delegation` in `crates/coordinator/src/turn/delegation.rs`:

  ```text
  service_delegation(pool, keyring, capability, uses) -> anyhow::Result<Option<String>>
    uses.is_empty()                         -> Ok(None)            (no gateway access, as turn_delegation)
    id    = kubeclaw_store::identity::service_principal_id(pool, capability)   (identity.rs:1485; Ok(None) or an
                                                                               invalid-name error -> Err "no service principal")
    state = kubeclaw_store::task::service_principal_state(pool, capability)    (task.rs:799; (status, token_epoch); None -> Err)
    status != "active"                      -> Err
    keyring.mint_delegation(DelegationClaims {
        sub: id.to_string(), via: "capability:<capability>", mode: DelegationMode::Service,
        turn_id: None, channel_instance: None, conversation_ref: None, task_id: None,
        depth: 1, epoch: Some(token_epoch) },
      ttl = crate::capability::delegation_ttl())            (capability/mod.rs:155: call timeout 30 s + 5 s)
  ```

  This is exactly the shape `check_delegation_shape` (`crates/broker/src/token.rs:452`, service arm) requires of a service token
  (epoch present; no turn fields; no `task_id`), the same shape `admin/service_token_routes.rs::mint` (`:50`) builds, and the epoch
  rule the gateway enforces at admission (`gateway/mod.rs::admit_session` `:705`, `DelegationMode::Service` arm `:814`: kind
  `service`, status `active`, `claims.epoch >= token_epoch`). Precedents: the gateway's child-delegation helper
  `gateway/mcp.rs::mint_child` (`:82`: same sub/mode/context, depth + 1, lifetime ending with the parent's `exp`), and the task-mode
  child rule at `token.rs:502-506` (the epoch is the capability's SERVICE principal's `token_epoch` at mint, which is why a rotation
  revokes outstanding tokens and why `service_delegation` reads it fresh at every mint and carries it in the token); the task-mode
  admission read of the same state is `gateway/mod.rs:785` (`service_principal_state`).
  (spec decision) The id comes from `identity::service_principal_id` and status/epoch from `task::service_principal_state`
  (two reads), because `service_principal_state` returns `(status, token_epoch)` only. Why: both functions exist and are
  tested (`crates/store/tests/task.rs:1208`); a new store function is not needed for a call that is made once per guarded phase. The token's
  lifetime is one call, so the read-read gap is immaterial (an epoch rotated in the gap is caught at the gateway).
- A missing or disabled service principal, or a mint error, is a pre-call row problem: it goes through `skip_row` (`hooks.rs:1533`)
  with the row's own `on_error` (closed guard -> `NotCalled` failure, i.e. the turn/call/reply is refused per the hook's closed text;
  open -> warn and skip). The error text names the capability and the hook, never a token. A `svc:<capability>` principal exists
  only for a manifest that declares `workload` (created by the PUT) or after `kubeclaw-admin capability service-token mint`
  (`service_token_routes.rs:112`, `create_service_principal`); a capability that declares `uses` and `scope: all` without either gets
  no delegation and the §4.1 warning says so. The gateway also re-authorizes `svc:<capability>` against every target it calls, so a
  guard that uses `llm` needs `llm:messages` (and so on) bound to its service principal.
- User credentials: the `on_turn_pre` `capability_user_credentials` branch (`hooks.rs:1762`) is skipped for an `all` row. (spec decision)
  PUT already refuses `user_credentials` with `all` (D6); the runtime skip is defence in depth for a stored row that
  predates or bypasses validation (seeding).
- `granted` rows are unchanged: `turn_delegation` (turn mode, `via capability:<name>`), user credentials as today.

An `all` guard's gateway calls are therefore the service identity's: its LLM spend and `uses.capabilities` calls are
authorized and quota-charged against `svc:<capability>`, exactly like any other service-mode work, and the guarded user's
grants are neither used nor needed.

#### 4.4a The anonymous principal (blocker-level requirement)

`ANONYMOUS_PRINCIPAL` (`00000000-0000-0000-0000-000000000001`) holds no grants and cannot be bound, so it is exactly the principal
`all` exists for; the guard must receive a working identity token for it. Traced in code at `3f4ac549`:
- It is a real, active `user` row (`0010_anonymous_principal.sql`: username `anonymous`, status `active`, no email, no `kind`
  restriction).
- `mint_workload_identity` has no grant or kind check. With an empty declaration nothing about the principal is read (the token
  carries only the principal id, channel and the `channel_verified`/`channel_trust` labels). With a non-empty declaration it calls
  `load_principal_attributes` (`store/src/identity.rs:1566`) and requires `Ok(Some(a))` with `a.is_active()` (`:1559`): satisfied by the
  anonymous row, which has no groups and no email (`email` serialises as an explicit null when declared).
- The `PrincipalUnavailable` refusal therefore arises only if an operator has DISABLED the anonymous user, in which case a turn for it is
  refused before any hook runs.
- Because anonymous senders normally arrive on unverified channels, the D4 suppression (`principal_claims.rs:59`) leaves their token
  with no username/email/groups anyway.

By reading, the mint works. It remains a required test, not an assumption (§8.2), and the cycle does not complete with it red or missing.

### 4.5 Per-guard behaviour

Scope is resolved in `run_phase` (for `on_turn_pre`, `on_tool_result`, `on_tool_call`; `hooks.rs`, the `allowed` match
before minting, `:1650-1666`) and in `reply_hooks_in_scope` (for `on_turn_reply`, `hooks.rs:1394-1425`). A shared pure
helper `row_in_scope(scope, authorized: impl AsyncFnOnce() -> Result<bool>)` is not required; the plan may inline it as
long as the unit matrix in §8.1 holds. `on_task_complete` (`task/events.rs:229`) and `on_attachment`/`on_turn_post` keep
the grant rule unchanged.

| Hook | Behaviour for an `all` row |
|---|---|
| `on_turn_pre` | Runs for every principal on every turn kind (inbound, scheduled and task-result follow-ups, single or group; one call per turn, `turn/mod.rs:2365`). `include_text` is honoured as configured. Deny/failure semantics per the guard-hooks spec. |
| `on_tool_result` | Runs for every tool result of every principal. The `GuardAuthz` memo is bypassed for `all` rows (no authorize, so no `capability:<guard>` allow/deny row). `include_content` as configured. |
| `on_tool_call` | Runs for every admitted tool call of every principal (gap 1 §4.2 order unchanged), and additionally on `/mcp` (§4.7). |
| `on_turn_reply` | `reply_hooks_in_scope` includes the row without authorizing; the plan snapshot is the only place scope is decided; the reply `run_phase` branch (`allowed = true`) reads scope off the snapshotted row only to choose the delegation type and does NOT re-evaluate it. Because the plan is non-empty for every principal, EVERY turn is a covered turn: no `OutboundChunk` streams, no model text is stored until the verdict, latency is model time plus the largest hook budget. Documented in INSTALL and the author guide (operators enabling `all` on a reply guard remove streaming for all users). |

Coverage statement for `on_turn_reply` (D13): an `all` reply guard reviews every MODEL reply, including scheduled and task
follow-up turns. It does NOT review: capability notices (gap 3 carve-out: capability-authored, attributed, sanitised,
length-capped text delivered outside the model reply; "all-scope `on_turn_reply`" does not cover them and nothing adds a
hook pass over them), coordinator-authored fixed text (command responses, refusals, approval prompts), or hook-side
traffic.

### 4.6 Gap 3 carve-out, recorded

Text for the author guide, INSTALL and ADMIN-API (same sentence in all three, pinned by a docs test): "A mandatory
(`scope: "all"`) `kubeclaw.on_turn_reply` guard reviews every model reply. It does not review capability notices
(`kubeclaw/notice`): those are capability-authored, sanitised and attributed text that does not pass through
`on_turn_reply`."

### 4.7 The gateway `/mcp` path

Location: `gateway/mcp.rs::tools_call` (`:418`), after `admit_target_gated` (`:511`; defined `gateway/mod.rs:880`) succeeds (authorization, approval gate and
`tool_invocation` quota consumed, as on the turn path, gap 1 D15) and before `callee_identity` (`:522`) is minted. A refused or
unauthorized call is never shown to a guard.

Eligibility: the delegation's mode is `Turn` or `Task` (an end user is the principal; `channel_instance` and
`conversation_ref` are present). `DelegationMode::Service` calls (`admit_session`'s service arm, `gateway/mod.rs:814`) were not guarded (D9): the principal is `svc:<caller>`,
there is no end user, channel or turn, and the calling capability's authority is governed by its own grants. *Amended 2026-12-08 (C8, see 4.10): they are guarded as `svc:<caller>` with no channel and the audit id `service:<caller>`.*

Rows: every capability row declaring `on_tool_call`, in name order, except the caller's own: a row is skipped when
`claims.via == format!("capability:{}", row.name)` (a guard never guards its own calls; applies to both scopes). The
callee (`y`) may itself be a guard; its guard runs on a call made by another capability. Gateway depth (max 3) bounds
chains; the guard is dialled directly (`CapabilityClient::call_tool_with_meta`), never through `/mcp`, so a guard call does
not recurse.

Scope per row:
- `all`: in scope always (D3), service delegation (D5/§4.4).
- `granted`: in scope iff `authorize_capability_for(state.policy, claims.sub, claims.channel_instance, row.name)` (`tools.rs:401`) allows
  (`invoke capability:<guard>` for the end user under THAT conversation's channel ceiling). A fresh `GuardAuthz` per `/mcp`
  call: one `capability:<guard>` authz row per guarded call (there is no per-turn memo on `/mcp`).

Tokens: identity token = `mint_workload_identity` for `claims.sub` with `ClaimsContext::Channel(claims.channel_instance)`
and the guard's declaration. Delegation: `granted` -> the child user-mode delegation via the gateway's existing minting
(`mint_child` (`mcp.rs:82`) pattern: same sub/mode/turn or task context, `via capability:<guard>`, `depth = claims.depth + 1`,
lifetime ending with the parent token's `exp`); a child-depth overflow or a mint error is a row failure through
`skip_row`. `all` -> `service_delegation`.

Payload: gap 1's (§4.3 there) with `source: "capability"`, `capability: y`, `raw_tool: raw`, `tool` = the name the caller
sent (`<y>__<raw>`), `arguments` = the JSON-RPC `params.arguments`, and `turn_kind: "gateway"`. The schema
`crates/proto/schemas/hook-on-tool-call-args.schema.json` `turn_kind` enum gains `"gateway"`; the `kubeclaw/tool_use_id`
`_meta` is omitted (the JSON-RPC request has none).

Verdicts and combination: identical to gap 1 (`combine_tool_call`: deny > closed failure > one rewrite > two rewrites
refused > pass; `on_error` default `closed`; `budget_secs`):
- deny / closed failure / ambiguous: the call is not dialled; the response is a JSON-RPC result carrying
  `is_error_result(text)` (`mcp.rs:119`, `isError: true`) with the same fixed texts as the turn path (`tool call refused by {cap}[: {msg}]`,
  `tool call refused: guard {cap} unavailable`, `tool call refused: guards disagree`). The calling capability sees a tool
  error, not a JSON-RPC protocol error.
- rewrite: the call is dialled with the rewritten arguments and the result's content gets the leading text block
  `arguments were modified by guard {cap}` (`prepend_modified_note`).
  (spec decision) A rewrite on `/mcp` is accepted when it is a JSON object whose canonical serialisation is <= 65 536 bytes;
  it was NOT re-validated against the callee's input schema. Why: the gateway then held no tool schema and never validated
  `/mcp` arguments for the original call either. *Amended 2026-12-08: stale. Since tool-execution hardening N1 the gateway validates the original arguments against the callee's listed schema, and `after_charge` re-runs `check_arguments` after a rewrite (`gateway/mcp.rs`); an invalid rewrite is refused and never dialled.*
- Open failures only warn.

Audit: `guard:<cap>` rows with gap 1's reasons (`call_denied`, `call_rewritten`, `call_guard_failed`, `call_ambiguous`)
through the same `write_guard_audits` (`hooks.rs:923`); `principal` = the end user; (spec decision) `turn_id` = the delegation's `turn_id`,
or `task:<task_id>` for a task-mode delegation, and `via` = `gateway:{claims.via}` (for example
`gateway:capability:summarise`). Why: `authz_audit.turn_id` is text and `insert_guard_audit` needs a value; the `via`
distinguishes gateway rows from `channel:<ci>` rows without a schema change.

Implementation constraint: `run_phase` (`hooks.rs:1563`), `write_guard_audits` (`:923`, which calls
`kubeclaw_store::audit::insert_guard_audit(pool, principal, capability, reason, turn_id, via)`) and the `Planned` dial machinery
take `&TurnDeps` and `&TurnContext`; the gateway has `GatewayState` (`gateway/mod.rs:389`: `pool`, `policy`, `keyring`,
`capabilities`, `health`, `config.identity_token_max_bytes`) and no turn. (spec decision) The runner is parameterised over two
small borrowed values, and `TurnDeps`/`TurnContext` and `GatewayState`/claims each construct them; the guard-running code is
not duplicated:
- `GuardEnv<'a>`: `pool`, `policy`, `keyring: &KeyRing`, `capabilities: &dyn CapabilityClient`, `health`, identity-token `ttl`
  (`deps.capability_token_ttl` on the turn path, `delegation_ttl()` on `/mcp`, as `callee_identity` uses today) and
  `identity_token_max_bytes`.
- `GuardSubject<'a>`: `principal`, `channel_instance`, `conversation_ref`, the audit id (turn id, or `task:<id>`), the audit `via`
  (`channel:<ci>` or `gateway:<claims.via>`), the `turn_kind` string, and a `granted_delegation` callback (turn path:
  `turn_delegation`; `/mcp`: the `mint_child` pattern) so the `granted` branch is the only place that differs.
The turn-only parts of `run_phase` (the `Payload::TurnPre`/`TurnPost`/`Attachments` variants, `capability_user_credentials`,
`ctx.origin.direct`) stay behind the turn entry points; the `/mcp` entry point supports `Payload::ToolCall` only. Why: a copy would
drift from the turn path's verdict/skip/audit semantics, which D9 requires to be identical.

`tools/list` is never guarded.

### 4.8 Failure handling

- Guard dial failures, timeouts, `isError`, bad verdicts: unchanged per hook (`on_error`, `budget_secs`), same on `/mcp`.
- Service delegation unavailable (no `svc:<cap>` principal, disabled, mint error): `skip_row` -> row failure per `on_error`.
  For a `closed` guard this refuses every covered turn / tool call / reply until the principal is active. This is the
  intended fail-closed posture of a mandatory control, and §4.1 warns at PUT.
- Identity mint failure for an `all` row (principal unavailable with declared claims, token too large): `skip_row`, as today.
- Policy or manifest-load infrastructure errors: `Err` from the phase, failing the turn as today. Because `all` rows skip
  `authorize`, they add no new infrastructure-error source.
- No keyring: `TurnDeps.keyring` is `None` only in tests (D12): `run_phase` (`hooks.rs:1572`) and `reply_hooks_in_scope`
  (`hooks.rs:1399`) return no hooks at all, as today, `all` rows included (they cannot be minted for). In production the keyring is
  required: `crates/coordinator/src/config.rs:375-376` (`KUBECLAW_KEYRING_PATH must be set`) and the loader
  `KeyRing::load(&config.keyring_path)` (`broker/src/token.rs:742`) at `bin/kubeclaw-coordinator.rs:531`, passed on as
  `keyring: Some(keyring.clone())` in `TurnDeps` (`:885`) and to `GatewayState::try_new` (`gateway/mod.rs:422`, which refuses to start
  without one: "the workload gateway requires a signing KeyRing"). The coordinator therefore cannot
  run in production without a keyring, so no startup log or refusal is added for `all` guards.
- Admin refusals: §4.1, §4.2.

### 4.9 Audit

- Guard outcome rows are unchanged (`guard:<cap>`, reasons per hook).
- `all` rows write no `capability:<guard>` allow/deny authz row (D4). Scope is configuration, not a per-principal decision.
- Admin writes: a successful PUT of a manifest with an `all` hook logs `info`
  `admin registry hook scope all set` (fields `admin`, `kind = "capability"`, `name`, `hook`) when a hook newly becomes
  `all`, in the style of `admin registry hook on_tool_call widened`. A refused write logs the escalation warning (§4.2).
- `/mcp` rows: §4.7.

### 4.10 Documented remaining holes

> **Amendment 2026-12-08 (tool-execution hardening C8, `docs/specs/2026-12-07-v2-tool-execution-hardening.md`).** Hole 1 below is closed for `on_tool_call`: a service-mode `/mcp tools/call` is shown to the guards. Subject principal `svc:<capability>`, no channel, conversation `""`, audit id `service:<capability>`, `via` `gateway:capability:<capability>`. `all` guards always judge it; `granted` guards judge it when `svc:<capability>` holds `invoke capability:<guard>` through a role binding. Identity tokens use the service context (empty channel, no `channel_verified`). Verdicts as on the turn path; an `ask` is refused (`approval_required`). The loop bound is a signed `guard_hops` claim on every guard hook delegation, `MAX_GUARD_HOPS` = 2 (`guard_chain_too_deep`) and `guard_hops_required` for a guard's own-token service call. `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the old skip. Still open: the self-skip, `on_tool_result` on nested results and `/v1/messages`, and a loop through a cooperating non-guard callee that ignores its handed delegation and calls `/mcp` with its own service token (a fresh chain, bounded only by quotas, permits and `budget_secs`; PROJECT-STATE risk 499).

These ship as an explicit "What mandatory does not cover" list in the author guide, INSTALL and the ADMIN-API `hook_config`
text:
1. **Service-mode `/mcp` is the remaining hole in "mandatory".** Service-mode `/mcp` calls (a capability acting as itself) are not
   guarded by any hook, including `all` guards. Mandatory coverage does not extend to a capability acting as its own service identity,
   so an `all` `on_tool_call` guard does not make every capability tool call reviewed: the docs say so in those words wherever they
   promise coverage.
2. On `/mcp` only `on_tool_call` runs; `on_turn_pre`, `on_tool_result` and `on_turn_reply` have no meaning without a model
   turn. A capability's own model calls through `/v1/messages`, and results returned to a capability, are outside guards.
3. A guard never guards its own `/mcp` calls; a hook's own outgoing traffic is unguarded.
4. Capability notices are not reviewed by `on_turn_reply` (gap 3 carve-out, §4.6); neither is coordinator-authored fixed text,
   including the core texts of a timed-out or failed background task, which skip `on_tool_result` as they do today (`core_text`).
5. `on_attachment`, `on_turn_post` and `on_task_complete` are not mandatory-capable and stay grant-scoped
   (lifecycle hooks are already unscoped).
6. `granted` hooks keep today's rules: no grant, a ceiling lacking `capability:<n>`, or only `capability:<n>/<tool>` means no
   guard. `all` is the fix; there is no coverage report.
7. An `all` hook set by an admin who later loses `admin:roles` stays in force; removing it needs `admin:roles`.
8. A re-seed with `seed-e2e-fixture`, or direct database edits, can clear or set `scope`; those are operator-trusted paths.
9. A closed `all` guard whose capability is down, unregistered at runtime, or whose service principal is disabled refuses
   every covered operation; this is the point, and also an availability risk.
10. An `all` reply guard turns streaming off for every user.
11. An `all` `on_tool_result` guard reviews a background task's RESULT text, not the output file attached to its follow-up (gap 5a):
    the guard's verdict only decides whether the output is attached (a withheld or replaced result suppresses it); the preview itself
    (up to the member cap) reaches the model unreviewed. The final reply is still reviewed by an `all` `on_turn_reply` guard.

### 4.11 Interactions with the merged gaps

**Gap 1 (`on_tool_call`, `4ab57c78`).** `admit_tool_call` (`turn/mod.rs:818`) runs `hooks::run_tool_call_hooks` (`hooks.rs:1175`, call
site `turn/mod.rs:950`) after the quota (D15 there), the visibility and re-authorization checks and the argument schema check, before the
egress gate and the approval prompt; an `all` `on_tool_call` guard runs at the same point with the same payload, the same
`combine_tool_call` (`hooks.rs:839`) and the same audit reasons, and only the scope test and the delegation type differ. Gap 1's D6
("`/mcp` gateway calls are not guarded") is superseded for user-mode calls by §4.7 (a pointer is added to that spec, §6).

**Gap 2 (typed tool failures, `22265bbb`).** A refused tool call, for any guard outcome (deny, closed failure, ambiguous), is the
existing `PreDispatchRefusal` with `FailureCode::NotPermitted` (`turn/mod.rs:951-955`; wire code `not_permitted`, text "this tool call is not
permitted", `failure.rs`); an `all` guard changes nothing about that mapping. That includes the one new refusal cause here: a closed `all`
guard whose service principal is missing or disabled (§4.4) refuses the call as `not_permitted` too (the typed code does not distinguish
"refused" from "guard unavailable"; the model-visible text does, as today). `on_tool_result` and `on_turn_pre`/`on_turn_reply` verdicts
record no typed failure of their own (a withheld result keeps the dispatch's failure code, if any), so an `all` scope adds none. On
`/mcp` there is no turn and no End, hence no typed failure: the caller gets the `isError` result of §4.7 only.

**Gap 3 (hook notices, `3852c67b`).** (1) The carve-out (D13, §4.6) is honoured: `notices_from` (`hooks.rs:408`) reads notices only
for `on_tool_result` and `on_turn_post`, so an `all` `on_turn_reply` (or `on_turn_pre`, `on_tool_call`) guard can neither emit nor review
a notice, and no hook pass is added over notices. (2) An `all` `on_tool_result` guard CAN emit a notice, and now for every principal: it
goes through the unchanged buffer (`trail.add_notices`, at most one per (hook, capability) per turn) to the guarded principal's own
conversation, so gap 3's D15 ("a hook only runs for principals in its scope") holds with `all` as the scope. (3) A notice from a hook
runs after the End and is never reviewed by any guard, `all` included: documented with the carve-out sentence.

**Gaps 5a and 5b (task progress and output, task join).** A background task's result is delivered in a follow-up turn
(`TurnKind::TaskResult`, `ctx.principal` = the task owner, `ctx.channel_instance` = the task's channel), and the result guard is
`run_tool_result_hooks` with `ToolResultSource::Task` at `turn/mod.rs:2255` (`inj.core_text` results skip it, as today).
- The scope rule applies unchanged there: an `all` `on_tool_result` guard runs on every member's raw result for every principal and
  ignores the channel ceiling, which is exactly the case where a ceiling or a lost grant would otherwise leave a late result unreviewed.
  `GuardAuthz` (shared by the injection pass and the later tool-result guards of the same turn) is bypassed for `all` rows, so the
  deny/allow `capability:<guard>` row of a `granted` guard stays a once-per-turn row and an `all` guard writes none.
- Group follow-ups (5b): the guard runs once per member, sequentially in creation order, each with
  `max_response_bytes = context::response_budget_bytes(deps.context_window_tokens, n)` (`context.rs:304`; n = 1 for a single task). That
  budget is the byte cap on a REPLACE text from the guard (it bounds `combine_tool_result`'s replacement), so it is split across the
  n members; the guard's TIME budget (`budget_secs`) is per member call, so a group of n members adds up to n x the largest guard
  budget (n <= 20, budget <= 30 s) to the follow-up turn. The per-member verdict is per member (one withheld member does not suppress
  the others), a guard `Err` (infrastructure only) fails the turn before anything persists and the rows stay pending (redelivery is
  re-guarded), and `all` adds no authorization error source to that path. A closed `all` guard whose service principal is missing
  refuses (withholds) every member's result, not the turn.
- 5a output: the guard sees the member's raw result, not the spilled output blob; a non-Pass verdict suppresses the output
  (hole 11 in §4.10).
- `on_turn_pre` and `on_turn_reply` `all` guards cover the follow-up turn itself (once per turn, not per member): the follow-up is a
  covered turn for a reply guard, so its reply is held and reviewed like any other.

**Task join (`kubeclaw/join_tasks`, `3f4ac549`).** `join_tasks` is a builtin (`task/tools.rs:181`), so an `all` `on_tool_call` guard
sees its calls with `source: "builtin"`, `tool: "kubeclaw/join_tasks"` and the model's `arguments` (`task_ids`, `wait_seconds`) UNVALIDATED:
`admit_tool_call` skips the schema check for builtins (`turn/mod.rs`: builtins validate their own arguments in `call`), so the guard must
not assume a well-formed object. A deny refuses the call (no group is formed; each task then delivers on its own, and each result still
passes `on_tool_result`); a `rewrite` verdict for a builtin is a guard failure (`rewrite_ok`, gap 1 §4.4) handled per `on_error`. The
guard cannot veto delivery of results, only their grouping. No new scope rule: join creates no new reachable content.

## 5. Reference vehicle and conformance

No new reference-vehicle behaviour. `reference/capability-echo` already implements all four guards and their trigger strings
(`guard-deny`, `guard-call-*`, ...); scope is registry configuration, so the existing triggers exercise `all` and `granted`
identically. `reference/capability-summarise` already exposes `summarise_via_echo` (capability to capability through `/mcp`
with `uses.capabilities: ["echo"]`), the vehicle for the `/mcp` e2e. The conformance kit (`conformance/capability`) needs no
new check: C17's hook payload samples are unchanged, and a unit test confirms the `on_tool_call` sample still validates
against the schema once `turn_kind` gains `"gateway"` (`docs_capability_conformance.rs` unchanged). (spec decision) No echo
trigger is added to prove a guard received a service delegation; that is asserted in an in-process integration test where
the fake capability records the token. Why: scope is not a capability-visible property, and a vehicle feature for it would
be adapter-only polish.

## 6. Docs to update

Every sentence below is located at `3f4ac549`; wording pinned by a docs test is kept as a substring unless the row says the pin is
edited (modified behaviour needs the existing tests updated).

- `docs/INSTALL.md`: `### Guard hooks` (`:1021`) and `### Reply hooks` (`:1034`). "Scope and binding" at `:1025` and `:1039`: keep the
  pinned substrings (`A guard runs only for principals that hold \`invoke capability:<name>\``, `bind a guard capability to every principal`;
  `e2e/tests/docs_guard_hooks.rs::install_guide_has_the_guard_note`, `:86-100`) and add the `scope: "all"` alternative, the `admin:roles`
  requirement, the identity/delegation rule, the streaming consequence, a short admin recipe "Review every reply" (PUT an `on_turn_reply`
  guard with `scope: all`, `on_error: closed`, latency, fail-closed impact), and the §4.10 holes, led by "service-mode `/mcp` is not
  guarded". The "Authorization rows" bullet (`:1030`) gains "an `all` guard writes no `capability:<name>` row". The Argument guard bullet
  (`:1027`: "mandatory coverage is a later item") is rewritten; the sentence at `:855` (per-tool grants and hooks) keeps its pinned wording
  (`docs_tool_grants_task_progress.rs`) and gains a following sentence "A hook with `scope: all` is not affected by grants."
- `docs/capability-author-guide.md`: 5n-1 "Scope" (`:1808-1809`, "Operators must bind guards to every principal ... no startup warning" ->
  mention `scope: all`), 5n-2, 5n-3 ("Limits you should know", `:1911`: the gap-1 sentences "The workload gateway is not guarded by
  `on_tool_call`" and "a turn-path-only control" are REPLACED by the `/mcp` coverage rules: user-mode guarded, service-mode not,
  `turn_kind: "gateway"`, rewrite limits, caller's own guard skipped; "When it runs" at `:1901` likewise); a new subsection "Mandatory
  scope" (what an `all` guard receives: the guarded principal's identity token, a service delegation if `uses`, never user credentials;
  the anonymous principal; the notice carve-out sentence of §4.6); the loose sentence at `:1425` ("guard and lifecycle hooks and the
  gateway route are decided at capability level only", pinned by `docs_tool_grants_task_progress.rs:30` and the `NARROWING_WARNING`
  constant at `:18`) keeps its wording and gains a following sentence "A hook with `scope: all` is not decided by grants at all." Lifecycle
  hooks are already unscoped (code: `lifecycle_outbox::enqueue_in_tx`); the sentence is left loose and not corrected here.
- `docs/ADMIN-API.md` `hook_config` row (`:400`): `scope` member, the four hooks (and amend "`on_tool_call` accepts only `budget_secs` and
  `on_error`" to add `scope`), the `403 escalation_refused` / `400 mandatory_guard_user_credentials` outcomes, the PUT warnings, the
  `admin:roles` rule for set / replace / delete, and the §4.10 list.
- `docs/capability-server-guide.md` (hooks section 6, `:76`): one line that guards may be configured `scope: all` and what the server then
  receives (the guarded principal's identity token; a service delegation as `svc:<name>` if it declares `uses`; no user credentials).
- Gap-3 carve-out sentence of §4.6: the author guide, INSTALL and ADMIN-API carry it; it complements (does not replace) the pinned notice
  sentences in `docs_hook_notices.rs:40` and `:105-106`.
- Pointers (additions only, nothing pinned is removed): `docs/specs/2026-10-30-v2-tool-call-guard.md` §2 non-goal and D6: "delivered for
  user-mode calls by `2026-10-30-v2-mandatory-hook-coverage.md` §4.7" (the phrases "on_tool_call cannot notify" and "A notice also bypasses
  `on_turn_reply` by design, which gap 6 must honour" stay: `docs_hook_notices.rs:106`); `docs/specs/2026-10-22-v2-guard-hooks.md` and
  `docs/specs/2026-10-23-v2-hook-extensions.md` scope sentences: pointer to this spec (the addendum phrases pinned at
  `docs_hook_notices.rs:105` stay); `docs/specs/2026-10-30-v2-hook-notices.md` §4.9: pointer.
- `e2e/tests/docs_guard_hooks.rs`: the pins that stop being true are edited in the same change: `author_guide_documents_the_tool_call_guard`
  (`:139-140`, "The workload gateway is not guarded by `on_tool_call`" and "a turn-path-only control") and
  `server_admin_install_and_changelog_document_the_tool_call_guard` (`:174`, INSTALL "turn-path-only") are replaced by the new
  wording (service-mode `/mcp` is not guarded; user-mode is).
- `docs/scenario-gaps.md` gap 6 (`:59`) and scenario 5 (`:22` "Guard coverage depends on grants; cannot be made mandatory", `:140`
  "Coverage depends on grants") marked delivered (the coverage-report option recorded as not built); `docs/PROJECT-STATE.md` (the
  gap-1 bullet "It is a turn-path-only control ... handed to gap 6" is updated); `CHANGELOG.md` `[0.1.0]` (additive field
  `hook_config.<guard>.scope`, no behaviour change by default).
- `crates/proto/schemas/manifest-capability.schema.json` description text for `scope`; `hook-on-tool-call-args.schema.json` `turn_kind`
  enum (`:11`) gains `"gateway"` (the on_turn_pre/on_tool_result/on_turn_reply args schemas are unchanged: they never run on `/mcp`).
- `e2e/gate/affected.map`: new/changed e2e files mapped to the paths in §8.3.
- New docs pin file `e2e/tests/docs_mandatory_hook_scope.rs` (§8.3).

## 7. Registry and runtime summary (for the plan writer)

Files expected to change: `crates/store/src/hook_config.rs`, `crates/store/src/hook_names.rs` (`is_guard`), `crates/store/src/capability.rs`,
`crates/store/src/registry.rs` (the code comment on `put_capability` only);
`crates/proto/schemas/manifest-capability.schema.json`, `hook-on-tool-call-args.schema.json` (+ schema tests);
`crates/coordinator/src/admin/validation.rs`, `admin/registry_routes.rs`;
`crates/coordinator/src/turn/hooks.rs`, `turn/delegation.rs`, (`turn/mod.rs` only if signatures change);
`crates/coordinator/src/gateway/mcp.rs` (+ the shared runner's environment types, §4.7).

**Migration: none.** `hook_config` is the existing JSONB column `capability_manifest.hook_config` (`0048_capability_hook_config.sql`);
an absent `scope` reads as `granted` and the new member is simply a new key inside the stored object, so existing rows are valid and
need no backfill. The latest migration is `0062_task_group.sql`; if a migration were ever needed it would be `0063`, and none is. No
change to `PolicyEngine`, the broker token format, or the wire protos. (Rollback note: an older binary reading a row with `scope` logs
"unknown member; ignored" and treats the hook as `granted`, i.e. fails to the narrower coverage; this is why the lenient reader, not a
migration, carries the rule.)

## 8. Testing

Per the repository rule, unit, integration and e2e levels all apply.

### 8.1 Unit

- store `hook_config.rs`: `scope_reads_all_only_for_the_exact_string_and_defaults_to_granted`;
  `scope_round_trips_and_is_omitted_when_unset` (an old manifest serialises byte-identically);
  `a_malformed_stored_scope_reads_as_granted`.
- `validation.rs`: `hook_config_errors_scope_is_allowed_only_on_the_four_guards` (on_attachment, on_turn_post,
  on_task_complete, lifecycle hooks refuse; exact message); `hook_config_errors_scope_values`;
  `effective_all_hooks_ignore_undeclared_and_non_guard_entries`; `mandatory_guard_user_credentials_conflict_message_and_code`;
  `mandatory_scope_warnings_exact_text` (the three strings of §4.1, none for `granted`); store `hook_names.rs`:
  `is_guard_is_the_four_guard_kinds_and_the_coordinator_kind_agrees` (both `HookKind::is_guard` agree for every kind).
- `delegation.rs`: `service_delegation_has_the_service_shape` (mode `service`, `sub` = service principal id, `via
  capability:<c>`, epoch = `token_epoch`, no turn/channel/task fields, ttl = `delegation_ttl()`, verifies against
  `check_delegation_shape`); `service_delegation_is_none_without_uses`; `service_delegation_errs_for_a_missing_or_disabled_principal`;
  `a_service_delegation_minted_before_a_rotation_carries_the_old_epoch`; `service_delegation_errs_for_an_invalid_capability_name`.
- `hooks.rs`: `scope_matrix` over {granted, all} x {grant, no grant, ceiling lacks it, per-tool-only, anonymous} x
  {pre, result, call, reply}: `granted` follows the grant rule, `all` is always in scope and never calls the policy engine
  (a recording engine asserts zero calls); `an_all_row_skips_user_credentials`; `a_missing_service_principal_is_a_closed_row_failure_for_a_closed_guard_and_a_skip_for_an_open_one`;
  `the_reply_phase_reads_scope_off_the_snapshot_and_does_not_reauthorize`.
- `mcp.rs`: `the_callers_own_guard_is_skipped`; `service_mode_delegations_are_not_guarded`; the pure rewrite check
  (`object` and <= 65 536 canonical bytes); the audit id/`via` helper (`task:<id>`, `gateway:capability:<c>`).
- proto: manifest schema accepts `scope` `"granted"`/`"all"` and rejects `"All"`, `"everyone"`, non-strings; the
  tool-call args schema accepts `turn_kind: "gateway"`.

### 8.2 Integration (coordinator, in-process fake capability, real Postgres)

In `crates/coordinator/tests/guard_hooks_turn.rs`, `tool_call_guard_turn.rs`, `capability_hooks.rs`, `principal_claims.rs`,
`admin_registry.rs`, `capability_mcp.rs` / `gateway_pipeline.rs`, `task_join.rs` and `task_events.rs` (all exist at `3f4ac549`):

- **BLOCKER:** `an_all_scope_guard_with_declared_identity_claims_mints_for_the_anonymous_principal`
  (`principal_claims.rs`): `mint_workload_identity` with `ANONYMOUS_PRINCIPAL` and a declaration of username, email and
  groups succeeds on a verified channel (token verifies; `username` = `anonymous`, `email` null, `groups` empty) and on an unverified
  channel (token verifies; no username/email/groups, `channel_verified` false: the D4 suppression), and a disabled anonymous user
  yields `PrincipalUnavailable` (anonymous is an active `user` row, migration `0010_anonymous_principal.sql`, username `anonymous`;
  §4.4a traces the code). Companion turn-level test
  `an_all_scope_guard_covers_the_anonymous_principal_through_a_real_turn` (`guard_hooks_turn.rs`): the anonymous principal
  (no grants, cannot be bound) is denied by an `all` `on_turn_pre` guard and a `granted` guard does not run for it. If the
  mint test fails, the mint is fixed to treat the anonymous principal as active with no attributes before anything else
  merges; the cycle does not complete with this test red or missing.
- `an_ungranted_principal_is_guarded_by_an_all_scope_guard_and_the_guard_gets_no_user_delegation` (per hook: pre, result,
  call, reply): the fake records the delegation token: absent when `uses` is empty; when `uses` is set it decodes to
  mode `service`, `sub` = `svc:<c>`'s id, epoch current, never the user.
- `a_channel_ceiling_without_the_grant_still_gets_the_all_scope_guard`.
- `a_per_tool_only_principal_is_guarded_under_all_and_not_under_granted` (flips `a_per_tool_principal_does_not_run_the_capabilitys_hooks` into a pair; the original stays).
- `the_all_scope_guard_writes_no_capability_authz_row_and_the_granted_one_does`.
- `an_all_reply_guard_covers_scheduled_and_task_result_turns_and_not_notices` (a notice from a hook is delivered with no
  `on_turn_reply` call).
- `the_reply_plan_is_snapshotted_so_a_mid_turn_scope_change_changes_nothing`.
- `a_disabled_or_missing_service_principal_fails_a_closed_all_guard_and_skips_an_open_one`; and
  `rotating_the_service_token_epoch_does_not_break_the_next_call` (new mint each call).
- `an_all_guard_with_user_credentials_in_a_seeded_row_is_called_without_them`.
- `admin_registry.rs`: `put_all_scope_without_admin_roles_is_403_escalation_refused`;
  `put_all_scope_with_admin_roles_succeeds_and_warns`; `replacing_a_capability_that_has_an_all_hook_needs_admin_roles_for_any_field`
  (image, endpoint, `include_text`, `hooks`, `hook_config`, `identity_claims` each); `changing_all_to_granted_needs_admin_roles`;
  `deleting_a_capability_with_an_all_hook_needs_admin_roles_and_does_not_retire_the_service_principal_when_refused`;
  `a_granted_capability_is_unchanged_for_a_capabilities_only_admin`; `scope_with_user_credentials_is_400_mandatory_guard_user_credentials`;
  `scope_on_a_non_guard_hook_is_400`; `an_existing_all_hook_stays_in_force_after_the_setter_loses_admin_roles`;
  `put_response_and_get_show_scope`; a source-scan test that `INSERT/UPDATE/DELETE ... capability_manifest` appears only in
  the §4.3 files.
- `/mcp` (`capability_mcp.rs` / `gateway_pipeline.rs`): `an_mcp_call_under_a_turn_delegation_is_denied_by_an_on_tool_call_guard`
  (not dialled; `isError` result with the fixed text; `guard:<cap>` row with `call_denied`, `turn_id` = the turn,
  `via gateway:capability:<caller>`); `..._rewritten` (callee receives new arguments; result starts with the note);
  `..._under_a_task_delegation_is_guarded` (audit `turn_id` `task:<id>`); `a_service_mode_mcp_call_is_not_guarded`;
  `the_callers_own_guard_does_not_guard_its_own_mcp_call`; `a_granted_guard_is_skipped_for_a_user_without_the_grant_on_mcp_and_an_all_guard_is_not`;
  `a_granted_mcp_guard_gets_a_child_user_delegation_at_depth_plus_one`; `an_mcp_guard_failure_follows_on_error`;
  `a_refused_mcp_call_is_never_shown_to_a_guard` (unauthorized or approval-gated call).
- Interactions (§4.11): in `tool_call_guard_turn.rs` `a_closed_all_guard_with_a_missing_service_principal_refuses_the_call_as_not_permitted`
  (the End's `tool_failures` carries `not_permitted`, gap 2) and `an_all_on_tool_call_guard_sees_join_tasks_as_a_builtin_with_unvalidated_arguments_and_cannot_rewrite_it`
  (a deny leaves the tasks ungrouped; a rewrite verdict is a guard failure) in `task_join.rs`; in `task_join.rs`
  `an_all_on_tool_result_guard_runs_once_per_group_member_with_the_split_budget_and_without_a_grant` (a recording fake: n calls, each
  `max_response_bytes` = `response_budget_bytes(window, n)`-bounded replace, no `capability:<guard>` authz row, one member withheld does not
  suppress the others) and `an_all_on_tool_result_guard_covers_a_single_task_followup_under_a_ceiling_without_the_grant`;
  in `hook_extensions_turn.rs` or `capability_hooks.rs` `an_all_on_tool_result_guard_notice_reaches_the_guarded_principal_and_an_all_reply_guard_notice_is_ignored`
  (gap 3); in `task_events.rs` `on_task_complete_stays_grant_scoped_when_a_guard_of_the_same_capability_is_all` (the scope applies per hook, not per capability).

### 8.3 End to end (`e2e/tests`, real cluster; every fixture is registered through the admin PUT)

- `guard_hooks.rs`: `an_all_scope_guard_denies_a_principal_without_the_grant` (the paired flip of
  `a_principal_without_the_grant_is_not_guarded`; both stay); `an_all_scope_reply_guard_withholds_for_everyone`
  (scenario 5: user with no capability grants gets `reply withheld by echo`, audit row `reply_denied`);
  `a_capabilities_only_admin_cannot_set_scope_all_and_a_roles_admin_can` (403 `escalation_refused` via the real role
  and binding CLI to build the two admins).
- A new `mandatory_hook_scope.rs` (not `capability_composition.rs`: its helpers register capabilities with `seed-e2e-fixture
  --capability-uses`, which resets `hook_config` to `{}` and cannot express `scope`): `an_on_tool_call_guard_guards_a_capability_to_capability_mcp_call`.
  The test PUTs `echo` (hooks `kubeclaw.on_tool_call` and its tool, `hook_config.scope: all`, mirroring `register` at `guard_hooks.rs:167`)
  and `summarise` (`uses: {"llm": true, "capabilities": ["echo"]}`, registered after echo because `refuse_unregistered_uses` requires it)
  through the admin PUT, then drives a real turn calling `summarise__summarise_via_echo`; the guard denies by trigger string; echo's tool is
  never dialled; `guard:echo` audit row with `via gateway:capability:summarise`. Also `an_all_scope_guard_with_uses_gets_a_service_delegation`
  (needs the `svc:echo` principal: `capability service-token mint echo` first, and `llm:messages`-style grants on it if the guard calls the gateway).
- Docs pins: `e2e/tests/docs_mandatory_hook_scope.rs` (sentences of §4.6 and §4.10 present in the author guide, INSTALL and
  ADMIN-API; the pinned legacy substrings still present).
- `e2e/gate/affected.map` maps the files above to their source paths. The e2e tests call `ensure_control_plane()`.

Mutation checks (atomic mutate / test / restore): make `all` fall through to `authorize` (the ungranted-principal tests
must fail); drop the `admin:roles` check on replace (the replace test must fail); mint a user-mode delegation for `all`
(the recorded-token test must fail); run guards on service-mode `/mcp` (the service-mode test must fail).

## 9. Accepted limits and follow-ups

- Service-mode `/mcp` was an unguarded path (§4.10 item 1). Closed 2026-12-08 by tool-execution hardening C8 (see the amendment under 4.10).
- Between the `admin:roles` check and the write there is a read-then-write window (two concurrent PUTs). A
  capabilities-only admin racing a roles admin can overwrite an `all` hook with a manifest lacking it (never the
  reverse). Accepted: the existing registry PUT has the same shape (`guard_workload_change`); an in-transaction check is a
  follow-up if it ever matters.
- An `all` guard that needs conversation-scoped gateway routes (for example attachments) gets only what a service-mode
  delegation gets; the plan verifies the gateway's behaviour and the docs say `uses` is for the guard's own service work.
- `/mcp` rewrites are not schema re-validated (§4.7); the callee remains responsible for its input.
- The `all` `on_turn_reply` guard removes streaming for every user; a per-channel or per-principal opt-out is not offered.
- No coverage report or `all_principals` alias; if a report is wanted later it is a read-only admin route over
  `effective_grants`, not part of this feature.
- Existing `all` hooks are not re-checked when the setter's grants change (D8).
