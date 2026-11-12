# KubeClaw v2 — Registry, cycle 1: manifest registration

**Date:** 2026-09-24. **Branch:** `feat/v2-registry` (from `v2` @ `ed63ee7`).
**Authority:** architecture spec `2026-09-12-v2-architecture-design.md` §6.4 and §11. This design passed an independent coherence review in two rounds: round 1 rejected it, and round 2 approved it with three plan-level notes, all folded in below.

## 1. Why

While designing M2e, one of its rules turned out to depend on registry rows, and verification showed that **no registry table has a production write path**. `tool_manifest`, `capability_manifest`, `channel_manifest` and `channel_instance` are written only by tests and the `seed-e2e-fixture` subcommand, which is documented as "must never be pointed at a real database". Told this was probably its own milestone, the user said: *"Park this work and Work on the registry."* (M2e piece A is parked on `feat/v2-m2e-signal` @ `3c41d42`.)

Architecture §11 names what was promised: the manifest JSON Schemas' *"real consumer is the admin API that registers manifests, which ships in M2."* Milestones M2a–M2d all merged without it.

## 2. The milestone, and where this cycle sits

**Nothing registered is usable in production today, and cycle 1 alone does not change that.** The only production role is the bootstrap `admin` (`crates/store/src/seed.rs:61-80`), whose single permission is `('admin', 'admin:*')`. The only other production role writer is per-schedule roles. There is no general role, permission or binding administration, and no local-user creation beyond the bootstrap admin (OIDC users JIT-provision with zero grants). So no production principal holds `invoke` on anything. On top of that, every turn needs a `channel_instance`, and each one needs a ceiling role.

The **minimum usable set** is therefore: manifests + channel instances + roles + permissions + bindings, plus a way to create the user who is bound. Neither half is usable alone. So:

- **The registry is one milestone delivered in two design/plan cycles, sequentially on `feat/v2-registry`, and merged to `v2` only when both are done.**
  - **Cycle 1 (this spec):** manifest registration — tool, capability and channel manifests, i.e. the *types*.
  - **Cycle 2 (next spec):** authorization administration — channel instances with ceilings, roles, permissions, bindings and local-user creation, i.e. *who may use what*.
  - **Deferred:** declarative / GitOps registration, until a Helm chart exists.
- **The milestone's definition of done** is an e2e that runs the whole production-shaped flow through `kubeclaw-admin` with **no fixture at all**:
  1. register a channel type, and an instance with a *narrow* ceiling role;
  2. register a tool;
  3. create a role granting `invoke` on the tool;
  4. create and bind a user;
  5. send a message;
  6. see the tool dispatched.

  A runnable digest-pinned tool for that flow needs a real repo digest (for example the minikube registry addon); that is cycle 2's problem.
- **Cycle 1 is never to be described as usable.** It is the foundation grants and ceilings will point at, it unblocks M2e's rule that reads `channel_manifest.credential_mode`, it closes accepted risk 17, and it gives the schemas their promised consumer.

`channel_instance` belongs to cycle 2 rather than here: it requires a `ceiling_role_id`, and in production the only role is `admin`, whose `admin:*` as a channel *ceiling* would be the widest possible ceiling.

## 3. Decisions

| # | Decision |
|---|---|
| R1 | Registration is **admin REST routes plus `kubeclaw-admin` verbs** — what §11 promised — inheriting authn, authz and audit from the existing admin surface (M2d part 1's identity linking is the precedent). A declarative apply is GitOps-shaped and can later be a thin client over this. |
| R2 | **`PUT` upserts by name, with `GET` and `DELETE`.** Manifests are desired state: an image bump is routine, and create-only would force delete-then-create with a window where turns see the tool absent. `PUT` carries the same grant as a create. **Stated consequence:** widening an existing tool's `credentials` has exactly the blast radius of registering a new tool with them — both need `admin:tools`, and both reach every principal granted the tool. That is the intended meaning of §6.4's "`admin:tools` should be granted narrowly". To keep an update a *reviewed* action, an update logs the **old and new credential sets** whenever they differ. |
| R3 | **Validation at the boundary:** the manifest is validated against its JSON Schema, and then against semantic checks the schema cannot express:<br>• the reserved `kubeclaw/` name prefix is refused;<br>• every id in `credentials` must exist in the broker catalog the coordinator loaded at startup — this fails closed, catches typos, and is the hook M2e will need;<br>• a capability's `hooks` are limited to the known `kubeclaw/on_*` names.<br>**Catalog drift:** the catalog is a ConfigMap loaded once, so at startup the coordinator warns, naming every registered manifest that references a credential id absent from the loaded catalog. It does not refuse to start, because a catalog edit must not brick the coordinator. The degraded behaviour: the tool stays visible and its broker call is refused, and no secret is exposed. |
| R4 | **Migration 0018 tightens the three image CHECKs** to the schema's pattern `^[^\s]+@sha256:[a-f0-9]{64}$`, **keeping the existing constraint names** (`tool_manifest_image_check`, `capability_manifest_image_check`, `channel_manifest_image_check`). The names matter: `relax_tool_image_check_for_local_images` (`e2e/tests/support/mod.rs:207-215`) drops and re-adds `tool_manifest_image_check` **by name**, to admit locally built `:e2e` images in the throwaway e2e database only. This closes accepted risk 17 fully. Companion edits:<br>• `tool_manifest_requires_a_real_digest_and_rejects_every_floating_tag` (`crates/store/tests/migrations.rs:689`) keeps its purpose, rejecting floating tags, but its positive control's `@sha256:abc123` becomes a real 64-hex digest;<br>• **every short fake digest across the test suites is swept**. There are roughly twenty, of 3, 6 or 62 hex characters, across `crates/store/tests`, `crates/coordinator/tests` and `e2e/tests`, and the plan must enumerate them file by file. |
| R5 | **Per-kind grants:** `admin:tools`, `admin:capabilities`, `admin:channels`. Their blast radii differ, and §6.4 asks for `admin:tools` to be granted narrowly. Reads use the same grant, since capability endpoints are infrastructure detail. The bootstrap admin's `admin:*` covers all three. |
| R6 | **No cache.** Registry reads are already per turn and uncached (`turn/tools.rs:150,208`, `:285`; `hooks.rs:75`), so a registration is live on the next turn with no restart. |
| R7 | **Deleting a still-referenced `channel_manifest` returns `409 in use`** (`channel_instance.type` is an FK to it) and never cascades. Tools and capabilities are referenced only by allow-only grant strings, so deleting them is safe: a dangling grant grants nothing. |
| R8 | **Audit:** every admin call already writes an `authz_audit` row via the policy engine. Each change additionally emits a structured log line: actor, kind, name, operation, image digest. |
| R9 | **The writes live in a new `kubeclaw_store::registry` module**, called by the admin handlers, matching `identity.rs` and `capability.rs`. The existing reads stay where they are. `AdminState` gains access to the loaded catalog. |
| R10 | **CLI:** `kubeclaw-admin registry {put,get,list,delete} {tool,capability,channel}`; `put` takes a manifest file. |
| R11 | **Cycle 1's e2e proves the turn path consumes an API-registered row**, not that the tool runs:<br>• register a tool through `kubeclaw-admin` with a well-formed digest-pinned image;<br>• grant it with the fixture's existing `--grant-tool <name>` flag — this is already independent of `--register-tool`, so no fixture change is needed;<br>• drive a turn that calls it;<br>• assert that **the dispatched Job's image equals the registered image**.<br>The job runner creates the Job, pinned to that image, before any pull attempt, and `JobCleanupGuard::drop` reaps it unconditionally on timeout, so a short `timeout_seconds` bounds the test. **The API must never accept an `:e2e` image**: the e2e-only relaxation must not leak into it. |

Schema/table alignment: the reviewer verified that the tool, capability and channel schemas match their tables column for column. Migration 0014 had already reconciled the one historical drift (`verified_identity` → `verification`).

**Out of scope for cycle 1:** channel instances, roles, permissions, bindings and user creation (cycle 2); declarative/GitOps registration; any cache; the broker catalog, which is operator JSON rather than a registry table.

## 4. Components

- **`crates/store/migrations/0018_*.sql`** — tightens the three CHECKs, keeping their names.
- **`kubeclaw_store::registry`** — `put`, `get`, `list` and `delete` for each of the three kinds, each a single statement. `delete_channel_manifest` maps the FK violation to a typed `InUse` error.
- **`crates/coordinator/src/admin/`** — the routes `PUT|GET|DELETE /admin/registry/{tools,capabilities,channels}/{name}` and `GET /admin/registry/{kind}`. Each handler: per-kind grant check, schema validation, semantic checks, write, log line. `AdminState` gains the catalog.
- **Coordinator startup** — the catalog-drift warning, run after both the pool and the catalog are available.
- **`kubeclaw-admin`** — the `registry` subcommand group.
- **Tests, e2e and docs** — as below.

## 5. Testing

Every negative test has a positive control that differs only in the property under test, and every security property names the one-line mutation that must make its test fail.

- **Unit:**
  - each semantic rule: the reserved prefix; an unknown credential id; an unknown hook name;
  - schema rejection of a floating tag and of a short digest;
  - the old/new credential-set log on update.
- **Integration (testcontainers Postgres):**
  - a `put`/`get`/`list`/`delete` round trip per kind;
  - `put` replaces an existing row;
  - deleting a referenced channel manifest returns `409`, and the row survives;
  - each per-kind grant gates its own kind and not the others, and `admin:*` gates all three;
  - migration 0018 rejects a short digest and a floating tag, and accepts a real one.
- **e2e:** per R11.

## 6. Accepted risks

1. **Cycle 1 alone is not usable in production.** This is stated rather than hidden, and addressed by not merging to `v2` until cycle 2 is done.
2. **`PUT` can widen an existing tool's credentials** with the same grant that registers one; this is mitigated by the old/new credential-set log.
3. **Catalog drift:** a registered manifest can reference a credential id that a later catalog edit removes. The coordinator warns at startup, and the tool's broker call is refused.
4. **The e2e database still relaxes the tool image check for locally built `:e2e` images.** This is unchanged, and confined to the throwaway e2e database.

## 7. Docs

PROJECT-STATE gets:
- the registry milestone and its two cycles;
- **accepted risk 17 closed**;
- the explicit statement that registered things are unusable in production until cycle 2 lands;
- **M2e piece A recorded as parked** on `feat/v2-m2e-signal` @ `3c41d42`, to resume after the registry.
