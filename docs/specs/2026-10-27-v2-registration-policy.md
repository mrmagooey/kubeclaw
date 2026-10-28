# v2 registration policy: closing, gating and approving self-registration

Date 2026-10-27. Branch `feat/registration-policy` off v2 @ 4e56c5ec. Cycle 1 of 4 in the scenario-gaps programme (from the
2026-10-27 audit of the "admin blocks new users" and "organisation's users log in to a web RAG interface" scenarios).

## 1. Problem

Only OIDC creates principals. `store::identity::resolve_or_provision_oidc` (`crates/store/src/identity.rs:127`) inserts a `"user"`
row with status `'active'` (`:197`) for any never-seen `(issuer, subject)` whose token verifies. It has two callers: the channel
path `verify_and_resolve_oidc_principal` (`crates/coordinator/src/channel/mod.rs`) and the admin OIDC login
`OidcAuthenticator::authenticate` (`crates/coordinator/src/auth/mod.rs:104`). Native channels (`none`, `adapter_attested`,
`matrix_event`, `signed_webhook`) never provision: an unknown sender is the seeded anonymous principal, refused without a quota
bucket.

So an administrator cannot:
- stop new users arriving (any valid token from the configured issuer mints an account);
- hold new users for approval (`"user".status` is `CHECK IN ('active','disabled')`, `0001_identity.sql:10`);
- restrict self-registration to their organisation's groups or email domains;
- find new users (`"user"` has no creation time; only `status_changed_at`, which moves on every disable/enable);
- see who was turned away (refusals only reach `tracing`).

## 2. Goals and non-goals

Goals:
- A live, database-persisted registration policy: mode `open` (default, today's behaviour) | `closed` | `approval`.
- An optional self-registration gate on IdP groups and verified email domains.
- A `pending` user status, an approve action, and a cap on pending rows.
- `created_at` on users; admin listing filters by status and creation time.
- Every refused or held OIDC sign-in, and every user status change, is audited.

Non-goals:
- Per-channel-instance or per-issuer policies (R5).
- Continuous authorisation by group: the gate applies only at self-registration (R6).
- A configurable groups claim (R7).
- Bulk disable; approval notifications (cycle 3 builds notifications); first_seen/last_seen.
- Any change to native channels or the anonymous principal (already closed by default; documented).
- Any change to what the wire reveals (R14).

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| R1 | **One choke point.** `resolve_or_provision_oidc` reads the policy and returns `ProvisionOutcome::{Resolved(PrincipalId), Refused(RefusalReason)}`. Both callers map `Refused` to their existing generic failure. | A future caller cannot forget the policy. |
| R2 | **Only never-seen subjects are evaluated.** An existing `(provider, subject)` resolves exactly as today; its status then decides. | It is a *registration* policy. Gating every login would duplicate disable and risk admin lockout. Existing-user logins pay no extra query. |
| R3 | **Modes.** `open`: provision `active`. `closed`: refuse, write no row. `approval`: provision `pending`. Default `open`. | Backward compatible; covers "block new users" (closed) and the organisation variant (approval). |
| R4 | **The gate is a separate axis, evaluated before the mode in every mode (including `open`).** Lists `allowed_groups` and `allowed_email_domains`, both default empty. AND across lists, OR within a list: a non-empty `allowed_groups` requires at least one listed group in the verified token's `groups` claim; a non-empty `allowed_email_domains` requires a verified email whose domain is listed. A mismatch refuses, writing no row. | AND is what an admin setting both means and fails narrow, not wide. |
| R5 | **Install-wide, single row.** Applies to every issuer, including per-instance OIDC overrides. Per-instance policy is a non-goal. | YAGNI; per-instance overrides already pin an organisation's issuer. Additive later. |
| R6 | **The gate is not continuous authorisation.** Someone removed from the IdP group keeps an existing account; admins disable it (or use lifecycle hooks). INSTALL says so plainly. | Follows from R2. |
| R7 | **Groups come from the `groups` claim only**, as group bindings already do. Matching is exact and case-sensitive. IdPs that emit group IDs (Entra) must list IDs. | Not configurable today anywhere; changing that is a separate concern. |
| R8 | **Email domain requires `email_verified == true`** (parse the claim; absent = false). The domain is the part after the last `@`, compared case-insensitively against lowercased ASCII list entries. Audit reasons distinguish `email_unverified` from `domain_mismatch`. INSTALL warns that an IdP omitting `email_verified` refuses everyone once domains are set (use groups). | An unverified email is attacker-influenced at many IdPs. |
| R9 | **Pending is a status value.** The CHECK widens to `('active','disabled','pending')`. | Every "can act" site tests `status = 'active'` positively, so pending fails closed (R11). |
| R10 | **Pending cap.** `pending_max` (default 1000, `1..=100000`). In `approval` mode the count and insert run under `pg_advisory_xact_lock(<fixed key>)` in the provisioning transaction; at the cap the subject is refused (`pending_cap`). Rejected (disabled) rows do not count. | Bounds rows under open IdP sign-ups. |
| R11 | **Status consumers are classified.** The implementer re-greps every consumer of `"user".status` (positive `= 'active'` sites: `channel/mod.rs` OIDC check, `turn/mod.rs` run_turn check, `store/api_key.rs`, `store/link_code.rs`, `identity_link.rs`, `secrets/chat.rs`, `store/task.rs`, `store/conversation.rs`, `auth/local.rs`, `admin/conversation_routes.rs`, `rbac.rs` last-admin count; others: `lifecycle.rs`, `principal_claims.rs`, `secrets/service_spec.rs`, `admin/service_token_routes.rs`, `secrets/user_services.rs`, `schedule/lifecycle.rs`, `admin/validation.rs`, `task/create.rs`, `gateway/mod.rs`, `gateway/exchange.rs`, `store/schedule.rs`, `store/principal_erase.rs`, `store/service.rs`, `store/rbac.rs`, `store/identity.rs`) and records each as fail-closed-for-pending or changed. Any `!= 'disabled'`-style test that means "can act" becomes `= 'active'`. `principal_erase.rs:66` (erase requires disabled) stays: a pending user must be disabled before erase, and the error says so. | A new status value is a fail-open risk wherever code tests the negative. |
| R12 | **Approve.** `POST /admin/users/:u/approve`: pending → active, only from pending (409 `user_not_pending` otherwise). Same grant and dominance guard as enable. Writes no grants; groups reconcile on the first approved login. Fires `on_principal_enabled`. `enable` on a pending user → 409 `user_pending`. An admin may not create an API key for a pending user (409 `user_pending`). | An explicit, audited act; enable keeps its meaning. |
| R13 | **Reject is `disable` on a pending user.** It does NOT fire `on_principal_disabled` (consumers never saw the user enabled). A later `enable` of such a user is allowed and fires `on_principal_enabled`. | Symmetric hook semantics: consumers see enable before any disable. |
| R14 | **The wire stays generic.** Closed, gate, cap, pending and disabled all surface as `identity_invalid` on the channel path and the generic 401 on admin login. The existing invariant "the wire never reveals account status" is kept. The channel adapter guide tells adapters to render `identity_invalid` as "sign-in refused - contact your administrator". | Detail lives in the audit (R15). |
| R15 | **Audit.** One `authz_audit` row (`insert_identity_audit`) per refused or held OIDC sign-in: principal NULL for refusals (the user id for an existing pending/disabled user and for a newly provisioned pending row), resource `registration:<provider>`, verdict `deny` (`allow` with reason `registration_pending` for a provisioned pending row), reason one of `registration_closed`, `group_mismatch`, `domain_mismatch`, `email_unverified`, `pending_cap`, `registration_pending`, `user_pending`, `user_disabled`, followed by `;user=oidc:<iss>:<sub>` (the pseudonymous subject the identity table would hold; never the email), `via` = `channel:<instance>` or `admin_login`. An in-memory limiter allows one row per subject per 60 s (per process; the coordinator is single-replica; documented as approximate). Every user status change (approve, enable, disable, reject) also writes a row: resource `user:<username>`, the acting admin as principal, reason `approve`/`enable`/`disable` (a reject is a disable of a pending user, recorded as `disable;from=pending`). | Admins see who was turned away and who let them in, flood-safe. |
| R16 | **`created_at`.** `"user".created_at TIMESTAMPTZ NULL`, then `SET DEFAULT now()`: pre-upgrade rows stay NULL (unknown), new rows get the time. No backfill. `created_after` filters exclude NULL rows (documented). | Honest; for OIDC users created_at is first sign-in. |
| R17 | **Listing.** `UserSummary` gains `created_at` and `status_changed_at` (RFC 3339 or null). `GET /admin/users?status=active\|disabled\|pending&created_after=<rfc3339>`; CLI `users list --status <s> --created-after <t>` and `users approve <name>`. The CLI prints status as a string; an old CLI prints `pending` verbatim (documented). | The admin can find and act on new and pending users. |
| R18 | **Policy storage and API.** Table `registration_policy` (single row, `id = 1` CHECK): `mode`, `allowed_groups TEXT[]`, `allowed_email_domains TEXT[]`, `pending_max INT`, `updated_at`, `updated_by UUID NULL`; seeded `(1, 'open', '{}', '{}', 1000)`. `GET /admin/registration` (read `admin:registration`), `PUT /admin/registration` (admin `admin:registration`), full-document replace, audited (resource `admin:registration`, reason a compact summary of the new policy). CLI `registration get` and `registration set --mode <m> [--allowed-group G]... [--allowed-email-domain D]... [--pending-max N]` (`set` sends the full document; unspecified lists are empty). | Live, no restart. |
| R19 | **PUT validation.** `mode` in the three values; lists trimmed, deduplicated, at most 64 entries each, each 1..=253 bytes; domains lowercased, ASCII only, no `@`, no leading/trailing `.`; groups non-empty after trim; `pending_max` in range. Violations are 422 with `field`. | Normalised data makes R4/R8 matching simple. |
| R20 | **The policy is read only on the never-seen branch,** inside the provisioning transaction. | No cost or cache coherence for existing users. |
| R21 | **Races.** Concurrent first deliveries of the same subject resolve to the same row (pending or active) via the existing race-loser path; a refused subject writes nothing. | Existing mechanism. |
| R22 | **Lockout.** The PUT caller is an authenticated active admin and keeps access through their existing identity or a local account; INSTALL recommends a local break-glass admin before closing registration. No code guard. | Closing registration never touches existing accounts (R2). |
| R23 | **Native channels unchanged; documented.** Strangers on native channels are the anonymous principal, refused unless an operator provisions an anonymous or channel quota bucket. INSTALL's registration section says this. | Already supported. |

## 4. Interfaces

### 4.1 Migration 0056

```sql
ALTER TABLE "user" DROP CONSTRAINT <existing status check>;   -- name looked up, not guessed
ALTER TABLE "user" ADD CONSTRAINT user_status_check CHECK (status IN ('active','disabled','pending'));
ALTER TABLE "user" ADD COLUMN created_at TIMESTAMPTZ NULL;
ALTER TABLE "user" ALTER COLUMN created_at SET DEFAULT now();
CREATE TABLE registration_policy (
  id INT PRIMARY KEY CHECK (id = 1),
  mode TEXT NOT NULL CHECK (mode IN ('open','closed','approval')),
  allowed_groups TEXT[] NOT NULL DEFAULT '{}',
  allowed_email_domains TEXT[] NOT NULL DEFAULT '{}',
  pending_max INT NOT NULL CHECK (pending_max BETWEEN 1 AND 100000),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_by UUID NULL
);
INSERT INTO registration_policy (id, mode, pending_max) VALUES (1, 'open', 1000);
```

### 4.2 Store

- `VerifiedOidcIdentity` gains `groups: Vec<String>` and `email_verified: bool`.
- `pub fn evaluate_registration(policy: &RegistrationPolicy, id: &VerifiedOidcIdentity) -> RegistrationDecision::{Active, Pending, Refuse(RefusalReason)}` — pure; the gate (R4, R8) before the mode (R3).
- `resolve_or_provision_oidc(pool, id) -> anyhow::Result<ProvisionOutcome>`; `ProvisionOutcome::{Resolved(PrincipalId, ProvisionedAs::{Existing, NewActive, NewPending}), Refused(RefusalReason)}`.
- `registration_policy::get(pool)`, `registration_policy::put(pool, &policy, actor)`.
- User list query with optional status and created_after filters.

### 4.3 Coordinator

- `OidcClaims` parses `email_verified` (bool; absent or non-bool = false).
- Channel path and admin login: `Refused(r)` → generic failure + audit (R15); `Resolved(_, NewPending)` and existing non-active → generic failure + audit.
- Admin routes per R12, R17, R18; CLI per R17, R18.

### 4.4 Docs

`docs/ADMIN-API.md` (registration routes, approve, list filters, new fields, 409 codes); `docs/INSTALL.md` (new "Controlling registration" section: modes, gate semantics, R6, R7, R8 warning, R16, R22, R23); `docs/channel-adapter-guide.md` (R14 rendering); `CHANGELOG.md` `[0.1.0]`; `docs/PROJECT-STATE.md` note and risks.

## 5. Testing

- **Unit:** `evaluate_registration` full matrix (3 modes × groups empty/match/mismatch × domains empty/match/mismatch/unverified/missing email); `email_verified` parsing; PUT normalisation and validation; limiter.
- **Integration (pg fixture):** closed refuses with no row and one audit row; approval provisions pending + audit; open unchanged; gate refusals in each mode; pending cap under concurrent provisioning; race resolves to one row; admin routes — approve (from pending only), enable-on-pending 409, reject (disable pending, no `on_principal_disabled`), enable-after-reject fires enabled, api-key for pending 409, list filters, PUT/GET registration with validation, dominance guard, audit rows for every status change. A pending user is driven through every can-act surface (turn, gateway delegation and service token, API key, local and OIDC admin login, link code, schedules and tasks, secrets chat) and refused at each.
- **E2E (dex OIDC in the e2e cluster, through `kubeclaw-admin`):** `registration set --mode closed` → a never-seen dex user's turn is refused `identity_invalid` and `audit` shows `registration_closed`; an existing user still works. `--mode approval` → refused, `users list --status pending` shows them, `users approve` → the next turn succeeds. A group gate refuses a user outside the group (`group_mismatch`). The test restores `open` in teardown.
