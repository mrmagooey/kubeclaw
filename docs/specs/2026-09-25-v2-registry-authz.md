# KubeClaw v2 — Registry, cycle 2: authorization administration

**Date:** 2026-09-25. **Branch:** `feat/v2-registry` (continuing on `sdd/registry`).
**Authority:** architecture spec `2026-09-12-v2-architecture-design.md` §4 and §6.4, plus cycle 1's spec `2026-09-24-v2-registry-manifests.md` §2. This design passed an independent coherence review in three rounds.

- Round 1: rejected. Blocking finding: an `admin:users` holder could escalate to `admin:*` through `set-password` or identity `link`, since resetting a superuser's password or linking your own identity to them lets you act as them. Fixed by the target-user dominance guard (A10, formerly C19). Also fixed in round 1: the channel-instance delete-with-schedule check, the architecture §6.4 "Amended" paragraph, the admin-lockout group-binding ambiguity, and the ordering of the registry-addon spike ahead of e2e work.
- Round 2: rejected. Blocking finding: pure same-verb subsumption deadlocks the bootstrap admin — it holds only `(admin, admin:*)`, verbs are independent and kinds never cross, so no dominance check could ever let it mint the first `invoke` grant, making the milestone's definition of done unreachable. Fixed by the superuser carve-out (A11, formerly C20): a named `SUPERUSER` constant that dominates every verb and kind by containment. A15 (formerly C21) records the accepted risks this carve-out and the dominance model leave open.
- Round 3: **approved (coherent: true)**. Folded in the refusal to bind a superuser-equivalent role to a group (A12, formerly C22) and tightened the A11 wording from set equality to containment.

## 1. Why

Cycle 1 closed accepted risk 17 and gave the manifest schemas their promised consumer, but its own spec is explicit: **"nothing registered is usable in production today, and cycle 1 alone does not change that."** Verification for this cycle confirmed the gap is still open:

- There is no production writer for `channel_instance`, roles, permissions, bindings or non-admin local users. The only production writers are bootstrap `seed` (one admin user, role `admin` with `admin:*`), per-schedule roles, and OIDC JIT provisioning (zero grants). Everything else — `channel_instance`, general roles, permissions, bindings, local groups, non-admin local users — is written only by `seed-e2e-fixture`, which is gated behind `KUBECLAW_ALLOW_SEED_FIXTURE=1` and documented as never to be pointed at a real database.
- `channel_instance.ceiling_role_id` is dead: nothing reads it, the only non-test writer always writes NULL, and the policy engine's ceiling is actually computed from `role_binding` rows with `subject_kind='channel_instance'`. A column that reads as authoritative but is never consulted is the same "declared rule enforces nothing" defect this project has hit before.
- There is no production channel-credential minting path. `channel_instance.credential_ref` is a plaintext bearer secret compared with `constant_time_eq`; the only minter is the fixture, concatenating two random UUIDs.

So no production principal can hold `invoke` on anything, and no channel instance can exist with a real, enforced ceiling. Cycle 2 closes both gaps.

## 2. The milestone, and where this cycle sits

**The milestone's definition of done** (cycle 1 spec §2, verbatim): an e2e that runs the whole production-shaped flow through `kubeclaw-admin` with **no fixture at all**:

1. register a channel type, and an instance with a *narrow* ceiling role;
2. register a tool;
3. create a role granting `invoke` on the tool;
4. create and bind a user;
5. send a message;
6. see the tool dispatched.

Cycle 1 delivered the manifest half of this (a channel type in step 1, and step 2). This cycle delivers the rest: channel instances with real, bound ceilings; roles and permissions; bindings; local-user creation; and a runnable, digest-pinned tool for the flow to dispatch (a registry-addon image, since the e2e-only `:e2e` check relaxation must not carry the definition of done). With this cycle merged, the registry milestone is complete and the combined work — never cycle 1 alone — is merged to `v2`.

## 3. Decisions

| # | Decision |
|---|---|
| A1 | **A channel's ceiling is expressed as roles bound to the instance**, via `role_binding(subject_kind='channel_instance', subject_id=<instance id>)` — the mechanism the policy engine already reads. Migration 0019 **drops the dead `channel_instance.ceiling_role_id` column**, and updates the fixture and the 9 test files that insert it. Reading `ceiling_role_id`, or writing both mechanisms, was rejected: either would change the policy engine for no gain, and a column nobody enforces invites an operator to set it and believe a channel is capped. |
| A2 | **`manifest-channel-instance.schema.json` is rewritten** to `{id, type, config}`: `id`/`type` match `^[a-z0-9-]+$`, `config` is an object. `PUT` bodies are validated against it, compiled with external `$ref` resolution disabled (as cycle 1); `type` must exist in the body, else **400**. The stale schema's `credential_ref` (a k8s Secret-ref object) and `ceiling_role` (a name string) fields, which had zero callers and contradicted A1, are dropped. |
| A3 | **`credential_ref` is stored as a SHA-256 hex digest**, compared in constant time. Migration 0019 adds `CHECK (credential_ref ~ '^[a-f0-9]{64}$')` when not null; existing plaintext rows fail this check, so the migration **nulls** any non-conforming `credential_ref` (fails closed — that adapter must be re-credentialed via rotate), logged with a named-row notice per migration 0018's precedent. The fixture is updated to store the hash. A 256-bit random secret needs no slow hash (no argon2), so this is a small change to `verify_channel_credential`. |
| A4 | **Channel-instance lifecycle:** `PUT /admin/channel-instances/{id}` upserts `{type, config}`. A credential is minted **only on create** (201) and returned exactly once, in that response body; an update (200) never returns or changes it. `POST /admin/channel-instances/{id}/credential` rotates the credential: returns the new one once, and the old one is invalid immediately. `GET`/`LIST` never return a credential. `DELETE` removes the instance and, in the same transaction, every `role_binding` whose subject is that instance — there is no FK on `role_binding.subject_id`, so this must be explicit, or a reused id would inherit a stale ceiling. `DELETE` returns **409** while any schedule references the instance, via an explicit `SELECT EXISTS(1 FROM schedule WHERE channel_instance_id=$1)` pre-check inside the delete transaction (migration 0008 dropped the `schedule`→`channel_instance` FK, so there is no FK violation to map — the check must be written). Changing `type` on update returns **409** (identities and schedules are keyed to the instance). |
| A5 | **Roles and permissions:** `PUT /admin/roles/{name}` `{permissions:[{verb,resource}]}` replaces the role's permission set atomically; `GET`/`LIST`/`DELETE` (delete cascades that role's bindings). Resource strings are validated as `kind:name` or `kind:*` with kind and name in a safe charset; `verb` must be `invoke`/`read`/`admin`. An update logs the old/new permission diff. |
| A6 | **Protected roles:** `PUT`/`DELETE` of role `admin` is refused (**409**), and any `schedule-invoke-*` name is refused for `PUT`/`DELETE`/bind (system-managed by schedule lifecycle code). |
| A7 | **Bindings:** `POST /admin/bindings` `{role, subject_kind, subject}`. The subject is a username, a group name, or a channel-instance id; user and channel-instance subjects are validated to exist (**404** otherwise), and a **group is upserted by name** so a binding to an IdP group that has not logged in yet still works. `DELETE` takes the same triple; `LIST` filters by role or subject. Binding the same triple twice returns **409**. |
| A8 | **Admin grant names, per kind:** `admin:users` (existing, users and passwords), `admin:roles` (roles, permissions and bindings), `admin:channel_instances` (instances and credential rotation), matching cycle 1's per-kind rule. Charset `[a-z0-9_]`. |
| A9 | **Privilege-escalation guard (role writes):** creating or changing a role's permissions, or binding a role to any subject kind (including a channel instance, since binding widens a ceiling), requires the actor to hold every one of that role's permissions — checked via the shared `dominates(actor, target)` helper (A11), which applies the superuser carve-out and same-verb, same-kind subsumption (wildcards do not cross verbs or kinds). Otherwise **403**, naming the missing permission. Without this guard, any `admin:roles` holder could mint `admin:*` for themselves, making delegation meaningless; this is the standard Kubernetes RBAC escalation rule, reusing `PermissionSet` matching with `channel=None`. |
| A10 | **Target-user escalation guard:** `set-password` and identity `link`/`unlink` (the existing `/admin/identities` routes, now guarded too) require the actor's effective grants (channel=None) to **dominate** the target user's effective grants, via `dominates(actor, target)`: every `(verb, resource-pattern)` the target holds — directly or via group membership — must be covered by some actor grant of the same verb whose pattern subsumes it (`tool:*` subsumes `tool:x` and `tool:*`; `tool:x` does not subsume `tool:*`). Otherwise **403**, naming an uncovered permission. User create needs no guard (a new user has zero grants). Without this guard, `admin:users` is transitively `admin:*`: reset the bootstrap admin's password, or link your own channel identity to the admin user, then act as them; password-set is new in cycle 2, and link was already exposed but becomes a real path once user creation exists. |
| A11 | **The superuser carve-out.** `dominates(actor, target)` is true whenever the actor's effective grants **contain** the literal grant `(Verb::Admin, "admin:*")` — the bootstrap admin's own permission — regardless of what the target holds; this is containment of that one grant, not set equality against the target's set. This literal grant is a named constant, `SUPERUSER = (Verb::Admin, "admin:*")`, in the policy crate, documented as the one privilege that dominates every verb and kind. Absent that carve-out, `dominates` falls back to same-verb, same-kind subsumption (A9/A10). A superuser target (one whose effective grants also contain `SUPERUSER`) can therefore be dominated only by another superuser. The carve-out applies **only** to these administration guards (A9, A10, A12); `authorize()` and the turn path are unchanged, so holding `admin:*` still grants no `invoke` on any tool. Pure same-verb subsumption without this carve-out was rejected: it deadlocks the bootstrap admin, which holds only `(admin, admin:*)` — verbs are independent and kinds never cross, so no dominance check could ever mint the first `invoke` grant, making the definition of done unreachable. A separate "grant" meta-permission was also rejected, since it adds a privilege concept the architecture doesn't have. |
| A12 | **Refuse binding a superuser-equivalent role to a group.** Binding any role whose permission set contains the literal `SUPERUSER` grant to `subject_kind='group'` is refused (**409**); the superuser is reachable only through direct user bindings. OIDC group sync changes membership outside admin control, so a group-bound superuser role would make the IdP's group list equivalent to root — the same distrust A14 applies. Fail closed; this can be opened deliberately later. |
| A13 | **Binding roles to `anonymous` is refused (409)** in cycle 2. `anonymous` is every unlinked channel user, so granting it would be a broad public grant. Fail closed; this can be opened deliberately later. |
| A14 | **Admin lockout guard:** refuse deleting a binding that would leave role `admin` with zero **direct** `subject_kind='user'` bindings. Group bindings do not count toward this guard, because group membership changes outside admin control (OIDC sync can empty a group at the next login) — counting only direct user bindings is the conservative reading. Cheap; losing the last admin binding has no in-product recovery. |
| A15 | **Link-then-grow: accepted, not re-checked.** Dominance (A10) is checked when a link or password is set, not re-checked afterward. If a sufficiently privileged admin later widens the target's grants, whoever controls the linked channel identity or knows the password gains them too — that is the meaning of "this identity/login *is* that user." Every widening is itself guarded (A9) and audited. The same accepted risk covers `admin:channel_instances` rotating an instance's credential to run its own adapter and impersonate that channel's users, bounded by the instance's ceiling, the same shape as architecture §9 risk 2. Re-checking on every grant change was rejected: it means tracking who linked what, far heavier and not asked for. |
| A16 | **Local users:** `POST /admin/users {username, password?}` — 201, or **409** if the username exists. No password means the user cannot log in locally but is still reachable via linked identities (a channel-only user). `POST /admin/users/{username}/password` sets or resets it; passwords need at least 12 characters and are argon2 (reusing `seed`'s hashing). The CLI reads passwords only via `--password-stdin`. **No disable or delete** in cycle 2: `user.status` is enforced only for schedules today, so a disable verb would enforce nothing unless every auth path changed; removing bindings already revokes access. Username charset matches identity's. |
| A17 | **Store layer:** a new `kubeclaw_store::rbac` module (users, roles with permissions, bindings, the escalation/dominance check helper, and the lockout guard), plus a channel-instance section added to `kubeclaw_store::registry` (instance CRUD, credential mint/rotate). Each write is transactional, with per-name advisory locks as in cycle 1. Password hashing moves to a shared store function used by both `seed` and the API. |
| A18 | **CLI:** `kubeclaw-admin user {create,set-password}`, `role {put,get,list,delete}`, `binding {create,delete,list}`, `channel-instance {put,get,list,delete,rotate-credential}`. Secrets arrive via stdin; a minted credential is printed once to stdout, or written to `--credential-out <file>` with mode 0600. Thin client, same posture as cycle 1. |
| A19 | **Audit:** every route goes through `require_admin_grant`, which writes the `authz_audit` row. Each change additionally emits a structured log line (actor, kind, name, operation, plus role-permission diffs and binding triples). Credentials are never logged. |
| A20 | **The runnable digest-pinned tool for the definition-of-done e2e.** Enable the minikube `registry` addon in `cluster-up.sh`, and also live on the existing cluster (addon enable needs no recreate): push `tool-http-get` from the node's docker daemon to `localhost:5000`, read its RepoDigest, register `localhost:5000/tool-http-get@sha256:<digest>`. **The plan must start with a spike** proving kubelet pulls `localhost:5000/...@sha256:` via the addon's registry-proxy; if the spike fails, fall back to a local `registry:2` container on the minikube bridge. This gives the definition-of-done e2e a real repo digest with no relaxation, proving the full production path, and keeps the `:e2e` relaxation confined to the suites that already use it. |
| A21 | **The definition-of-done e2e.** One test, admin CLI only, no fixture. It registers the channel type (channel-http image digest), `PUT`s instance `http-dod`, and captures the minted credential. It registers tool `dod_probe` (registry-addon digest, credential `echo-passthrough`) and a second tool `dod_other`. Two roles: `dod-user` grants `invoke tool:*` and `credential:echo-passthrough`; `dod-ceiling` grants `invoke tool:dod_probe` and `credential:echo-passthrough` (narrow). It creates user `alice`, binds `dod-user`→alice and `dod-ceiling`→instance, and links identity `channel:http-dod`/`alice-native`→alice. It starts channel-http with the minted credential, sends `CALL_TOOL:dod_probe`, and asserts the Job ran to **success** and the reply carries the tool result. **Ceiling negative control:** `CALL_TOOL:dod_other` in the same conversation is not dispatched (invisible under the ceiling) even though alice's own role allows `tool:*`. **Grant negative control:** an unlinked sender (anonymous) gets no Job. This proves every step of the milestone's definition of done, plus the ceiling actually narrowing access — the property this milestone exists to make administrable. |
| A22 | **Out of scope for cycle 2:** user disable/delete (see A16); local group membership management (groups come from OIDC sync or bindings only, never administered directly); quota administration; GitOps/declarative apply; hashing or migrating existing fixture secrets beyond what A3 needs; M2e. None of these is required by the milestone's definition of done. |

## 4. Components

- **`crates/store/migrations/0019_*.sql`** — drops `channel_instance.ceiling_role_id` (A1); adds `CHECK (credential_ref ~ '^[a-f0-9]{64}$')` on `channel_instance.credential_ref` when not null, nulling any non-conforming existing value with a named-row notice (A3, per 0018's precedent).
- **`kubeclaw_store::rbac`** — users, roles with permissions, bindings, the `dominates` escalation-check helper, and the admin-lockout guard (A17). Password hashing moves here as a shared function used by both `seed` and the admin API.
- **`kubeclaw_store::registry`** — channel-instance additions: CRUD, credential mint/rotate (`OsRng`, 32 bytes, hex), delete-with-bindings (A4, A17).
- **`crates/policy`** — a named `SUPERUSER = (Verb::Admin, "admin:*")` constant, and the `dominates(actor, target)` helper (built on `resource::intersect`) implementing the superuser carve-out plus same-verb, same-kind subsumption (A11). Shared by the escalation guard (A9), the target-user guard (A10), and the group-bind refusal (A12).
- **`crates/coordinator/src/admin/`** — routes for channel instances (A4), roles (A5/A6), bindings (A7), users (A16), and the now-guarded `/admin/identities` link/unlink (A10). Each handler: per-kind grant check, schema/resource-string validation, dominance/protection/lockout checks where applicable, write, log line (A19).
- **`crates/coordinator` channel auth** — `verify_channel_credential` changed to hash the incoming credential and compare SHA-256 digests in constant time, instead of comparing plaintext (A3).
- **proto / manifest schema** — `manifest-channel-instance.schema.json` rewritten to `{id, type, config}` (A2).
- **`kubeclaw-admin`** — new subcommand groups per A18.
- **Fixture (`seed-e2e-fixture`)** — stops writing `ceiling_role_id`; stores the hashed credential instead of plaintext (A1, A3).
- **e2e** — the minikube `registry` addon wired into `cluster-up.sh` (A20, spike-first); the definition-of-done suite (A21); existing suites continue to run through the fixture unchanged.
- **Docs** — PROJECT-STATE updated for the milestone's completion; the milestone definition of done recorded as met; new accepted risks (§6); an "Amended" paragraph added to architecture §6.4, which still lists `ceiling_role_id` in the `channel_instance` schema — the amendment states the ceiling is the set of roles bound to the instance via `role_binding`, not the dropped column.

## 5. Testing

Every negative test has a positive control that differs only in the property under test, and every security property names the one-line mutation that must make its test fail.

- **Unit:**
  - resource-string validation (`kind:name` / `kind:*`, charset, invalid verb);
  - `dominates`: the superuser carve-out (`admin:*` dominates `invoke tool:x`; `admin:roles` does not dominate an unrelated grant; a superuser target is dominated only by a superuser); subsumption (wildcard vs. concrete, cross-kind never crosses); group-derived target grants are included;
  - the escalation check (actor holds / does not hold / holds via wildcard);
  - credential hash compare;
  - protected-name rules (`admin` role, `schedule-invoke-*`).
- **Integration (testcontainers Postgres):**
  - a per-route **cross-kind 403 test for every route** — e.g. `admin:channel_instances` alone does not authorize a role-binding route, and vice versa for each pair of kinds;
  - credential returned once on create and verifiable; rotate invalidates the old credential;
  - deleting an instance removes its ceiling bindings in the same transaction; delete returns 409 while a schedule references the instance;
  - the escalation guard's 403 **plus a positive control** where the actor does hold the required permissions;
  - the target-user dominance guard's 403 plus a positive control (a superuser resetting a non-superuser's password);
  - the lockout guard refusing the last direct-user `admin` binding, with group bindings excluded from the count;
  - anonymous-binding refusal;
  - group-bind refusal for a superuser-equivalent role;
  - the `admin` role immutable to `PUT`/`DELETE`;
  - a migration 0019 test: nulls a plaintext (non-hex-64) `credential_ref` row, keeps a properly hashed one.
  - Named one-line mutations that must fail each test above:
    - **A9** (escalation guard): delete the `dominates` check on role PUT/bind.
    - **A10** (target-user escalation guard): delete the `dominates` check on `set-password`/identity link-unlink.
    - **A11** (superuser carve-out): replace the `SUPERUSER` containment check with pure same-verb subsumption, and confirm the bootstrap-admin positive control now fails (it can no longer mint its first `invoke` grant).
    - **A12** (no superuser via group): allow binding a `SUPERUSER`-containing role to `subject_kind='group'`.
    - **A13** (anonymous refusal): remove the `subject_id != 'anonymous'` check on bind.
    - **A14** (lockout): count group bindings toward the admin-lockout guard.
    - **A6** (protected roles): drop the `role.name == 'admin'` guard on PUT/DELETE.
    - the credential hash compare (A3): change `constant_time_eq` to `==` on the raw bytes.
    - the migration 0019 nulling (A3): change the migration to leave non-conforming `credential_ref` rows untouched instead of nulling them.
- **e2e:** A21 (the definition-of-done suite), plus the full existing e2e suite regression to confirm fixture-driven flows are unaffected.

## 6. Accepted risks

1. **Link-then-grow (A15).** Dominance (A10) is checked only at the moment a link or password is set. If a sufficiently privileged admin later widens the target's grants, whoever controls the linked channel identity or knows the password gains them too. Every widening is itself guarded (A9) and audited.
2. **Credential rotation as impersonation surface (A15).** `admin:channel_instances` rotating an instance's credential lets the rotator run its own adapter and impersonate that channel's users; bounded by the instance's ceiling, the same shape as architecture §9 risk 2.
3. **No user disable or delete (A16, A22).** `user.status` is enforced only for schedules today, so a disable verb would enforce nothing on local login, OIDC, or channel resolution unless those paths also changed, which this cycle does not do. Removing bindings is the available revocation mechanism.

## 7. Out of scope

User disable/delete (see §6 risk 3 and A16); local group membership management (groups arrive only via OIDC sync or as binding subjects, never administered directly); quota administration; GitOps/declarative apply; hashing or migrating existing fixture secrets beyond what A3 requires; M2e. None of these is required by the milestone's definition of done.

## 8. Docs

PROJECT-STATE gets:
- the registry milestone recorded complete, both cycles done, merged to `v2`;
- the milestone's definition of done recorded as met, with a pointer to the A21 e2e;
- the new accepted risks (§6 above);
- architecture §6.4 gains an "Amended" paragraph: `channel_instance`'s schema still lists `ceiling_role_id` (architecture:399), but the column is dropped by migration 0019 — the ceiling is the set of roles bound to the instance via `role_binding(subject_kind='channel_instance')`.
