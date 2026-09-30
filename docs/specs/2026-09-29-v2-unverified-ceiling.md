# KubeClaw v2 — Restricted ceiling for unverified channels

STATUS: PROPOSED (2026-09-29)

Base: `v2` @ `bea2f136`. Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` §4.2, §4.5, §9 risk 2.

Research: `.superpowers/sdd/gap-closure/d4-ceiling-design-input.md`.

## 1. Why

Arch §4.5 promises that "policy caps unverified channel instances to a restricted ceiling", and §9 risk 2 is accepted on that promise. The 2026-09-27 gap audit found nothing enforces it. `authorize()` (crates/policy/src/sql.rs) never reads `channel_manifest.verification`. Four admin write paths can therefore widen a `verification: 'none'` channel's ceiling unchecked:
- binding a role to the instance;
- widening a role that is already bound;
- downgrading a channel type's verification;
- (inert today) changing an instance's type.

An operator who holds `admin:*` can bind `tool:*` to an IRC channel whose sender identity is only server-asserted (PROJECT-STATE risk 68). No spec defines what "restricted" contains, so this is new design.

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| U1 | **A per-install role named `unverified-ceiling` is the restricted ceiling.** For a channel instance whose manifest has `verification = 'none'`, the effective channel ceiling is `ceiling(channel_instance) ∩ permissions(unverified-ceiling)`. Verified schemes (`oidc_jwt`, `matrix_event`) are unaffected. | "Policy caps" means a policy object, and roles are the policy object operators already administer: they can list, edit and audit them with existing verbs. It is tunable per install without a new DSL. The research compared a fixed allow-list (unworkable: which tools are safe is install-specific) and a warn-and-override flag (an audit trail rather than a guarantee). |
| U2 | **Enforced in `authorize()`** (cost: one channel-manifest verification lookup plus one unverified-ceiling permission load per channel-scoped call; the implementer may fold both into the existing ceiling query), at the point where the channel ceiling is loaded (`sql.rs` `load_channel_ceiling` or immediately after), before `PermissionSet::effective`. | A single chokepoint closes all four write paths at once, including a verification downgrade and any write path added later. This matches the codebase's existing chokepoint philosophy (S3-T4's disabled-principal gate). The cost is one extra indexed read per channel-scoped authorize(). |
| U3 | **Seeded empty.** A migration creates the role with no permissions, so fail closed: out of the box an unverified channel's ceiling is empty, and its users get the not-permitted refusal. The operator deliberately widens `unverified-ceiling` with the existing role verbs. | Fail closed is the project's rule. No production install exists yet (the install path landed on 2026-09-28). `docs/INSTALL.md` gains a step that explains the role. |
| U4 | **The role is protected and is a cap only, never a grantor:** `DELETE /admin/roles/unverified-ceiling` is refused with 409, and renaming is impossible, since roles are keyed by name. **Binding `unverified-ceiling` to any subject (user, group or channel_instance) is refused with 409**, in the same place and style as the existing protected-role bind check (`rbac.rs` `is_protected_role_name` ~896). Unlike `admin`, it gets no exemption, because binding it would turn the cap into a grant or a ceiling contribution. Editing it goes through the existing `PUT /admin/roles/:name` with its dominance guard unchanged. **Implementation note:** today one predicate (`is_protected_role_name`) refuses both PUT and DELETE for `admin`, while bind is allowed for `admin`. This role needs the mirror image: PUT allowed, DELETE refused, bind refused with no exemption. So the predicate must be split per operation. Do not just add the name to the existing list, because that would also block PUT. If the role row is somehow missing, `authorize()` treats the restricted set as empty (fail closed), never as unrestricted. | Deleting the role would otherwise reopen the gap. Missing-means-empty keeps the property even if the data is damaged. |
| U5 | **Write-time signal, non-blocking:** `POST /admin/bindings` targeting a `verification: 'none'` channel instance whose role is not dominated by `unverified-ceiling` still succeeds (the binding is valid data). The response adds a `warnings` field naming the capped permissions, and the CLI prints them. | U2 is the guarantee. This only makes the silent narrowing legible to the operator at the moment they act. It deliberately does not block, so there's one enforcement point with no second policy to keep consistent. |
| U6 | **The deny reason is distinct** (sql.rs gains a third deny-reason branch alongside the two that exist). When the unverified cap is what removed a grant, the `authz_audit` reason says "channel is unverified; unverified-ceiling does not permit <X>", distinct from the ordinary ceiling reason. | Operators answering "why couldn't Bob use the tool?" (arch §4.3, `kubeclaw-admin audit authz`) need to see this cause. |
| U7 | **No superuser bypass.** `authorize()`/`PermissionSet::effective` already give `admin:*` no invoke power (A11 is a dominance-only carve-out), so the cap applies to every principal, anonymous included. Anonymous stays at zero grants anyway. | Impersonating a privileged user is exactly the risk an unverified channel carries. |
| U8 | **e2e compatibility.** (a) `seed-e2e-fixture` (it hardcodes `verification='none'`) also grants the fixture's permissions to `unverified-ceiling`, idempotently with ON CONFLICT DO NOTHING. (b) **Every e2e test that registers a `verification: 'none'` channel outside the fixture** must widen `unverified-ceiling` through the real admin API or CLI as an explicit, commented operator step. `e2e/tests/registry_authz_dod.rs` (A21) is known to do this; the implementer greps for others. For the registry DoD, adding the widening demonstrates the new operator step, rather than hiding it. (c) **Accumulation:** `unverified-ceiling` is global and the e2e database is long-lived, so widenings accumulate across tests and runs. That's harmless for the fixed fixture tool names, but the D4 test's own negative must never be defeated by it. So the D4 test uses a pid-unique tool name that no other test widens, and removes its own widening in cleanup. | Most e2e suites run on unverified channels. Every widening is explicit, and the negative control stays independent of test order. |
| U9 | **Added 2026-09-30, post-merge-gate (gate-4 fix, `.superpowers/sdd/gap-closure/gate4-debug-report.md`): a schedule's own fire-time self-check is exempt from the cap.** `fire_one`'s fire-time re-authorization (`crates/coordinator/src/schedule/mod.rs`) checks `invoke` on the schedule's own resource, `schedule:<uuid>` — granted once, by `grant_schedule_invoke`, to exactly the creating principal and creating `channel_instance`, at the moment the schedule is created. `authorize()` (`crates/policy/src/sql.rs`) skips the U1 cap for a call **only** when both hold: (a) the requested resource is a literal `schedule:<uuid>` (`is_schedule_self_resource`, a real `Uuid::parse_str`, never `schedule:*` or any other non-UUID shape), and (b) the **raw, uncapped** channel ceiling holds an **exact**, non-wildcard grant for that precise resource string (`has_exact_grant`, plain string equality — a `schedule:*` grant, syntactically valid under `rbac::valid_resource_string` but never written by `grant_schedule_invoke`, never satisfies this and stays fully capped). Nothing else about U1/U2 changes: schedule **creation** still authorizes `tool:kubeclaw/schedule_turn` (a different resource kind, unaffected), and every tool/capability call inside a fired turn still goes through the ordinary `authorize_tool`/`authorize_capability` chokepoint (`crates/coordinator/src/turn/tools.rs`, also unaffected) — only this one meta-gate, "may this already-vetted schedule still fire," is exempt, never "may it do anything once fired." | A schedule's id is a UUID chosen at creation time, so it can never be pre-named in `unverified-ceiling` — U8(b)'s "widen it explicitly" operator step is structurally impossible for a resource that doesn't exist until the instant before it's needed. Without this exemption, U1/U2 as originally specified denied every scheduled/originated turn on every unverified channel unconditionally (confirmed live via an `authz_audit` deny row), since `unverified-ceiling` is seeded empty (U3) and no operator action can ever populate it with a UUID that doesn't exist yet. Creation-time authorization (still fully capped, per U1/U2 unchanged) is what actually vets the principal/channel; the fire-time check only re-confirms nothing has been revoked since, so exempting it grants no new capability. |

## 3. Tests

- **Unit** (crates/policy):
  - The effective set with a wide ceiling and an unverified context is ⊆ `unverified-ceiling`.
  - A verified context is unaffected (positive control).
  - An empty restricted set gives an empty effective set.
  - An `admin:*` holder is still capped (U7).
  - The distinct deny reason (U6).
- **Integration** (real Postgres), each with a positive control:
  - `authorize()` on an unverified instance with `tool:*` bound and `unverified-ceiling` holding only `tool:a`: `tool:a` is allowed, `tool:b` is denied with the U6 reason.
  - The same binding on an `oidc_jwt` instance allows `tool:b`.
  - A verification downgrade `oidc_jwt`→`none` via the registry PUT caps the next authorize().
  - Widening `unverified-ceiling` via `PUT /admin/roles` takes effect.
  - `DELETE` of `unverified-ceiling` returns 409.
  - Binding it to a user, group or channel_instance returns 409 (positive control: an ordinary role binds fine).
  - A missing role row fails closed.
  - The `POST /admin/bindings` warnings field is present for an unverified target and absent for a verified one.
- **E2E**:
  - A dedicated test registers its own unverified channel-http instance through the admin API (not the fixture widening). It binds a role granting two tools, puts only one of them in `unverified-ceiling`, and checks that only that tool is visible to the model; the other is invisible or refused.
  - Positive control: after widening `unverified-ceiling` via `kubeclaw-admin`, the second tool becomes usable.
  - Uses the fixture's linked identity `e2e-user`, unique names per run, idempotent cleanup, exact reply assertions.
- **Mutation checks** (atomic, with restore):
  - remove the cap → the unverified negative must fail;
  - make a missing role mean unrestricted → the fail-closed test must fail.

## 4. Accepted risks

- **R1.** A bound role wider than `unverified-ceiling` sits in the database looking wider than it acts. This is mitigated by the U5 warnings and the U6 audit reason.
- **R2.** One install-wide cap for every unverified channel type. Per-type caps are future work if needed.
- **R3.** Existing installs get empty ceilings on unverified channels when they upgrade. This is intended (fail closed) and documented in INSTALL.md and the migration comment.

## 5. Docs

- Arch §4.5: an "Amended 2026-09-29" note defining the restricted ceiling as U1–U3.
- PROJECT-STATE: record the milestone, update risk 68's text, add R1–R3.
- INSTALL.md: a step for `unverified-ceiling`.
