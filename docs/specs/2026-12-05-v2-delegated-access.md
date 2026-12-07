# Delegated access: one user seeing and deciding another user's data

> **Superseded in part (API programme, cycle E):** the delegated streams are `GET /v1/delegated/approval-events` and `GET /v1/delegated/activity/events` on the shared stream protocol (`docs/ADMIN-API.md` "Streams"): ids and resume (replay judged by the grants of the moment), `reset {reason}` + `snapshot` after a lag without closing, `session_expired` before a close. D13 (the grant is re-read before each event) and O6 (one read audit row at open) are unchanged.

Date: 2026-12-05. Status: in progress (branch `feat/delegated-access`). Related: `2026-11-20-v2-structured-approvals.md`
(approvals, D17, "no delegated approver" is lifted by this spec), `2026-11-27-v2-activity.md` (levels),
`2026-12-02-v2-agent-run-api.md`, `2026-12-05-v2-tool-call-api.md`, `2026-11-29-v2-central-admin-authz.md`.

## 1. Problem

A user who is not an operator sees nothing of another user. Every operator read grant (`admin:approvals`, `admin:turns`,
`admin:usage`, `admin:agent_runs`, `admin:audit`) covers all users or none, and no operator can approve another user's tool call or
see its arguments. A team lead, the owner of an integration, or an auditor therefore has to be made a full operator, and still cannot
approve. "Own data only" is enforced in handlers and store queries, not in the policy engine (`AuthzRequest` has no target principal).

## 2. Decisions

| # | Decision |
|---|---|
| D1 | A **grant** is a row of `access_grant`: delegate user, target user, scopes, reason, granted_by, created_at, optional expires_at, revoked_at. Both sides are named users. Groups are not delegates or targets. The policy engine, roles, bindings and the grant loader are not touched; an empty table changes no behaviour. |
| D2 | Scopes are a fixed list: `approvals_read`, `approvals_decide` (implies `approvals_read`), `activity`, `runs_read`, `usage_read`, `audit_read`. An "auditor" is `activity` + `usage_read` + `audit_read`. |
| D3 | **One helper** (`crate::delegation`) answers every delegated read and decision: `visible(caller, scope) -> targets` and `can(caller, scope, owner) -> Option<grant>`. A grant is active when it is not revoked, not expired, the delegate is enabled and not an integration user, the target is not erased, and both are human users other than the anonymous principal (RBAC review F8). No handler looks at `access_grant` directly. |
| D4 | Delegated data is served only under **`/v1/delegated/*`** on the admin listener. The existing `/v1/*` routes stay owner-only, unchanged. Every delegated object carries `user` (`{id, username, integration}`). An id outside the caller's visible set answers the same 404 as a missing id; lists never reveal counts of what is hidden. |
| D5 | Delegated routes accept a **login session only**, never an API key (`403 session_required`), so a key handed to a tool cannot read a team. |
| D6 | **Content rule.** Tool-call arguments and tool results are shown to a delegate in exactly one place: the approval object of a pending approval that this delegate can decide (D9). Everywhere else a delegate sees what the matching operator grant shows today, minus arguments and results: `approvals_read` gives the operator approval object (tool, reasons, rationale, conversation ref, API key; no arguments; built field by field from an allow-list, RBAC review F12), and the reasons can carry a guard capability's free-text message, which may quote the arguments, and an agent start's source names its attachments; `activity` gives the **status** level only, never detail; `runs_read` gives the run object with task text and result preview, except that for direct tool-call runs the arguments and the result are withheld (tool name and state only); `audit_read` gives the target's `authz_audit` rows (which hold no arguments) including rationale. Accepted: rationale, run task text and run result previews are model or user text and can quote content. |
| D7 | Only operators create grants: `admin admin:access_grants` (new canonical resource), **and** per scope the install-wide equivalent: `approvals_read` needs `read admin:approvals`; `approvals_decide` needs `admin admin:approvals`; `activity` needs `read admin:turns`; `runs_read` needs `read admin:agent_runs`; `usage_read` needs `read admin:usage`; `audit_read` needs `read admin:audit`. The `approvals_decide` mapping is deliberate: no operator can approve or see arguments, so the strongest approvals right stands in. |
| D8 | The grantor may not be the delegate, and delegate and target differ. Every create and revoke writes one `authz_audit` row (principal = the operator, resource `admin:access_grants`, reason naming delegate, target, scopes and grant id). Accepted risk: two operators can grant each other; the audit row and D9 bound it. |
| D9 | **Deciding.** `approvals_decide` lets a delegate approve or deny (one scope, both actions) a pending approval of the target, foreground or parked, **only if the delegate's own effective grants (user and groups, no channel ceiling: the decision is taken on the admin listener, as an owner's API decision is) cover `invoke` on EVERY resource the owner's call needed: tool or capability tool or sandbox, the agent profile of an agent start, every credential and every volume class (recorded on the approval at gate time, migration 0106; an approval without the record is not delegate-decidable; programme O3, 2026-12-06)**. Without the tool grant the approval is read-only for that delegate: no arguments, `403 tool_grant_required` on decide. The decision is bound to `arguments_sha256` exactly as an owner's. First decider wins; the loser gets `409 not_pending`. |
| D10 | A delegate decision is recorded as such: `Surface::Delegate(delegate)`, audit `via` `delegate:<uuid>`, resolution `delegate` (migration widens the CHECK), the grant id stored on the approval record. The audit principal stays the owner. The owner's resolved frame and the model-facing text say that an approver decided. The first delivery of an approval's arguments to a given delegate writes one audit row (resource `approval:<id>`, via `delegate:<uuid>`). |
| D11 | **Integration users**: `"user".integration BOOLEAN NOT NULL DEFAULT false`, set by an operator (`admin admin:users`). Effects: the label on delegated objects and in the UI, and an integration user can never be a delegate (grant creation refuses; an existing grant goes inactive when the flag is set). It does not restrict who can be a target. |
| D12 | Expiry is optional. `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS` (unset by default: no maximum). When set, a grant without expiry gets now + max, and a longer one is refused (`400 expiry_too_long`). |
| D13 | One active grant per (delegate, target) (partial unique index). Changing scopes is revoke plus create; rows are kept as history. Each request reads the grant afresh; SSE streams re-check before each event and at each keepalive. `principal_erase` deletes grants on both sides. |
| D14 | **Who can see me**: `GET /v1/access-grants` (session or API key of the user) lists the grants in which the caller is the target, active and past: delegate username, scopes, reason, created at, expires, revoked at, active flag. No consent step and no notification. |
| D15 | **Own usage**: `GET /v1/usage` returns the caller's own rollup (by model and day) in the same shape as `/v1/delegated/usage?user=`. No per-call ledger on either. |
| D16 | No chains: a grant covers the target's own data, never what the target can see through grants. Mutual pairs are allowed. |

## 3. Routes

Operator (admin listener):

- `GET /admin/access-grants?delegate=&target=&active=&grantor_qualifies=&limit=&cursor=` (`read admin:access_grants`; `{items, next_cursor}`, keyset paging)
- `POST /admin/access-grants` `{delegate, target, scopes, reason, expires_at?}` (D7, D8, D12) -> 201 grant; each refusal has its own code (`409 grant_exists`, `same_user`, `scope_not_held`, ...)
- `DELETE /admin/access-grants/:id` (`admin admin:access_grants`) -> revokes; `204`, also when already revoked
- `PUT /admin/users/:username/integration` `{integration: bool}` (`admin admin:users`)
- CLI: `kubeclaw-admin access-grant create|list|revoke`, `kubeclaw-admin user set-integration`

User:

- `GET /v1/access-grants` (D14), `GET /v1/usage?from_date=&to_date=` (D15; a report: `by_model`, `by_day`)
- `GET /v1/delegated/users[?limit=&cursor=]` -> the targets the caller holds an active grant on, with scopes and expiry
- `GET /v1/delegated/usage?user=&from_date=&to_date=` (`usage_read`)
- `GET /v1/delegated/approvals?user=&status=&limit=&cursor=`, `GET /v1/delegated/approvals/:id`, `GET /v1/delegated/approvals/events` (`approvals_read`); each object has `can_decide`, and `arguments` + `arguments_sha256` only when `can_decide`
- `POST /v1/delegated/approvals/:id/decision` (`approvals_decide`, D9)
- `GET /v1/delegated/activity/turns` (list; mirrors the owner's `/v1/activity/turns`) and `GET /v1/delegated/activity/events` (`activity`, status level)
- `GET /v1/delegated/runs?user=&limit=&cursor=`, `GET /v1/delegated/runs/:id` (`runs_read`; agent runs and direct tool calls in ONE collection, each with `kind` and `terminal`)
- `GET /v1/delegated/audit?user=&verdict=&resource=&since=&until=&limit=&cursor=` (`audit_read`; the operator audit route's paging: `cursor` is a keyset on the row id, so there is no `before`)

`user=` is a username; omitted on list routes it means all visible targets for that scope.

## 4. Build order

1. `access_grant`, the integration flag, the helper, operator routes and CLI, `GET /v1/access-grants`, `delegated/users`, usage (own and delegated).
2. Delegated reads: approvals (list, get, events), activity, runs.
3. Deciding (D9, D10).
4. Audit history.
5. kc-approval-ui: a "People I act for" page (targets, their pending approvals with approve/deny where `can_decide`, read-only otherwise) and a "Who can see me" panel.

## 5. Not built

Groups as delegate or target and group usage; conversation transcripts; activity detail for delegates; cancel, delete or start of a
run by a delegate; notification or consent of the target; tenant-scoped operators (this is not a step toward them); a four-eyes rule.

## 6. Tests

The owner-only tests stay unmodified. Each delegated surface gets mirrored cases: a foreign id with a grant, with an expired grant,
with a revoked grant, with the wrong scope, with a grant on another target, with an API key, and with an integration delegate.
Unit (helper, scope parsing, content projection), integration (Postgres: store and route tests), e2e (cluster: grant, read, decide;
Playwright for the UI).

## 7. Notes from review (cycle 3)

- **No downgrade.** Migration `0103` widens the `resolution` CHECK with `delegate`; an older binary cannot read such rows. It is recorded here and not in the migration's header because `sqlx::migrate!` checksums applied migrations: editing `0103_approval_delegate.sql` would break databases that already ran it.
- **Revocation windows.** The grant half of D9 is re-read inside a parked decision's UPDATE (atomic) and, on the foreground path, by one `EXISTS` immediately before the in-memory hand-off; a revoke in the sub-round-trip gap after that check is not seen. The tool-grant half (the delegate's own `invoke`) is a policy lookup and not atomic with the write on either path.
- **Who sees `decided_by`.** The owner and operators always; a delegate only when it is themself. The stored `resolved` notice says "by an approver" with no name (it may sit in a shared conversation and outlives the delegate's erasure).
- **Delivery row first.** Every delegate decision writes the argument-delivery audit row (once per pair) before deciding; a decision whose row cannot be written is refused.
- **What an auditor sees of approvers.** A delegate with `audit_read` sees, on the target's audit rows, `via` `delegate:<uuid>` and the grant id in the `reason` of decision and argument-read rows, so an auditor learns WHICH approver decided or read. Intended: it is the audit trail. `approvals_read` views hide `decided_by` of other delegates. `via` `delegate:<uuid>` (a bare id) stays in `authz_audit` after the delegate is erased, as `admin:<uuid>` does today.

## 8. Notes from the RBAC review (2026-12-06)

Triage and dispositions: `docs/reviews/2026-12-06-rbac-review-triage.md`. Changed by fixes: the user-target escalation guards count a
user's in-force grants as delegate (`delegation::operator_right` per scope), so impersonating a delegate needs the rights that grant
stands for (F1); the integration route is guarded, its audit row is transactional, and clearing the flag of a user with in-force grants
as delegate needs `admin admin:access_grants` (F7); the anonymous principal and service principals are never delegate or target (F8);
"who can see me" is paged, newest first, and clients group client-side (F9); the delegated approval object is an explicit allow-list (F12); the decision route
writes nothing before its grant check (F13); expiry uses the database clock (N5).

Open owner decisions (recommended defaults in the triage):
- **D7 vs one operator with two accounts (F2).** `admin:access_grants` + `admin admin:approvals` + `admin:users` + `admin:roles` is, in
  practice, the right to approve as anyone through a second account. Documented as a caveat; no four-eyes rule.
- **D9 "holds the tool's grant" vs "could make this call" (F6).** Decided 2026-12-06 (O3): the delegate needs every grant the call needed; the gate records the list on the approval. The list holds the `invoke` resources the call's own gate and dispatch authorize, read-attachment included for an agent start with attachments (a test with a recording policy engine, `tests/required_resources_drift.rs`, keeps the list and the authorizations equal). It deliberately excludes (a) the tool's or capability's `uses` (service delegation): the tool calls the gateway later, and every such request is authorized then against the owner's grants, not at the owner's call; (b) a guard capability's `capability:<name>` scope grant: it decides whether a guard applies to the owner, so it can only restrict the call and is no privilege the approval releases.
- **Grant lifetime and standing (F10).** No default expiry (standing decision). Decided 2026-12-06 (O4): a grant is inactive while its target is
  disabled; it does not depend on the grantor's later rights, but the operator list flags `grantor_qualifies` (filterable).
- **Delegated reads are audited** (decided 2026-12-06, O6; amends D6 and D10): every delegated GET writes one `authz_audit` row per covered target (resource `delegated:<surface>`, `via` `delegate:<uuid>`, the grant id in the reason) before it returns data, and fails if it cannot; a stream is one request. Argument delivery and decisions write their rows as before.

