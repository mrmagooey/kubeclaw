# API consistency, RBAC follow-ups and caller features (programme)

Date: 2026-12-06. Status: in progress. Inputs: `docs/reviews/2026-12-06-api-review.md` (findings C-nn, D-nn, F-nn),
`docs/reviews/2026-12-06-rbac-review.md` and its triage (findings F1-F14 there are written here as R-F1...), and the owner's answers of
2026-12-06. Related: `2026-12-05-v2-delegated-access.md`, `2026-12-05-v2-tool-call-api.md`, `2026-12-02-v2-agent-run-api.md`,
`2026-11-27-v2-activity.md`, `2026-11-20-v2-structured-approvals.md`.

## 1. Problem

The admin listener grew route by route. Errors, lists, filters, timestamps, verbs and the two SSE streams each have several
dialects; unknown input is rejected on some routes and ignored on others; user self-service sits outside `/v1`; a client cannot ask
who it is or what it may do; 17 of 24 sampled routes disagree with the reference. Nothing is tagged yet, so this is the cheap moment.
The RBAC review also left six decisions with the owner.

## 2. Owner decisions (2026-12-06)

| # | Decision |
|---|---|
| O1 | One operator holding user, role, approvals and access-grant rights can approve through a second account: accepted, no alert, no four-eyes rule. It is documented in `docs/INSTALL.md` ("Delegated access") and in section 8 of the delegated-access spec; nothing more is built. |
| O2 | A password reset keeps API keys. New operator action: `DELETE /admin/users/:name/api-keys` revokes all API keys of a user (`admin admin:users`, the same escalation guard as creating a key for that user), `204`, repeatable; CLI `kubeclaw-admin api-key revoke-all --username U`. |
| O3 | A delegate may decide an approval only if they hold **every** grant the call needed (tool, agent profile, credential, volume). The resources are recorded on the approval at gate time (`approval_request.required_resources TEXT[]`, null on rows written before the migration, and on the in-memory entry); an approval without the record is not delegate-decidable (`can_decide: false`, `403 tool_grant_required`). No backfill. |
| O4 | An access grant is inactive while its target is disabled. A grant whose creator no longer holds the rights to create it stays active and is flagged in the operator list (`grantor_qualifies: false` on `GET /admin/access-grants` items, computed at read time, and filterable). |
| O5 | Tool-scoped keys keep reading all of their user's direct tool calls. |
| O6 | Every delegated read writes an audit row (one per request; opening a stream is one request): principal the target, verb `read`, resource `delegated:<surface>`, via `delegate:<uuid>`, the grant id in the reason. A list over several targets writes one row per target. The row is written before the data is returned; if it cannot be written the read fails. |
| O7 | The unmerged delegated routes are brought to the conventions before they are merged: conventions 2 to 9 in full in cycle A. The one exception is convention 10: the delegated streams keep the protocol of the approvals and activity streams they mirror until cycle E changes all streams together, because the shared protocol is built once. |
| O8 | Before 0.1.0, on main: one error envelope and strict input; one timestamp format and one filter vocabulary; one SSE protocol and `DELETE` never meaning cancel. Breaking changes are accepted; no aliases are kept (nothing is released). |
| O9 | Build: caller discovery; tool and agent-profile listing for callers; effective permissions for operators; an OpenAPI description checked by a test. |
| O10 | An API key of any kind (plain, approvals, tool-scoped) gets the full view of runs **that key** started (`agent_run.api_key_id` is the key): status events and the pending approval including arguments. A key without the approvals flag never decides (D17 of the approvals spec stands). Runs started by another key or in a session are unchanged. |
| O11 | Users can change their own password (current password required; all their sessions end, this one included, and the client logs in again: the per-user `password_changed_at` stamp is the existing mechanism and the operator's reset already uses it) and read their own audit rows. |
| O12 | Only `/v1` is promised stable. `/admin` may change between minor versions and says so. Login, logout, whoami and a user's own API keys move under `/v1`. |
| O13 | The pending branches are merged after cycle A. `main` is untagged throughout this programme, so routes may change between cycles; every client in this workspace is updated in the cycle that changes its route. |
| O14 | Both review reports are committed under `docs/reviews/` (done with this spec). |

## 3. Conventions (normative; each is pinned by a test over the route table where it can be)

1. **Prefixes.** `/admin/*` needs an `admin:<resource>` grant. `/v1/*` serves the caller's own data, or data delegated to the caller, and never needs an `admin:*` grant. Nothing user-facing lives outside `/v1`. Probes are the only unprefixed routes.
2. **Paths.** Plural kebab-case nouns; path parameters are `:id` (server UUID) or `:name` (operator-chosen); no keyword in an id position.
3. **Verbs.** `PUT /x/:name` is an idempotent full replace (`201` created, `200` replaced). `POST /x` creates with a server id (`201`). `POST /x/:id/<action>` is a state transition and returns the resource (`200`, or `202` when it completes later). `DELETE` removes or revokes, answers `204`, and repeating it is `204` (one stated exception: a repeated `DELETE /v1/session` is `401`, because the credential that would authenticate it is gone). Cancel is always `POST .../cancel`.
4. **Errors.** Every non-2xx of every route, including 404, 405, 408 and extractor failures, is `{"code", "message", "field"?, ...}` as JSON. The bodiless `401` of a failed login is the one deliberate exception (it must not distinguish causes) and is pinned as such. Codes are stable snake_case, one status per code; every 400 has a specific code and a `field` when it concerns one input. Every 429 and retryable 503 carries `Retry-After`. `message` never carries a request value (a name or key is named only in `field`, bounded and with safe characters). A route that takes no body refuses one (`400 unexpected_body`). **Malformed ids:** a malformed id on an operator route, or on a route whose ids the caller owns outright, is `400 invalid_id`; on a route where the existence of another user's object must not be revealed (`/v1/approvals/:id`, `/v1/delegated/**/:id`, and the runs APIs `/v1/agent-runs/:id`, `/v1/tool-calls/:id`) it is the same `404 not_found` as a missing id. The registry (`admin/codes.rs`) is enforced in every build: a code that is unregistered or has another status is logged at error and answered `500 internal_error`.
5. **Strict input.** Unknown query parameters and unknown JSON fields are `400 unknown_parameter` / `400 unknown_field` (with `field`) on every route.
6. **Lists.** Every collection GET answers `{"items": [...], "next_cursor": string|null}` and accepts `limit` (1..500, default 100) and `cursor`. A report or snapshot is not a collection and does not use `items`. No list truncates silently. One stated exception: a filter computed at read time (`grantor_qualifies` on `/admin/access-grants`) scans a bounded number of batches per request, so its page may be shorter than `limit`, even empty, with a `next_cursor` positioned at the last row scanned; the client follows `next_cursor` until it is null.
7. **Filters.** `user=<username>` (unknown: `404`, field `user`), `channel_instance=<id>`, `status=`, `since=`/`until=` (RFC 3339, half-open). Calendar ranges are `from_date`/`to_date`.
8. **Objects.** A user reference is `{"id", "username", "integration"}` under `user` (or a role name such as `delegate`, `decided_by`). A resource's own id is `id`; its lifecycle is `status`; its creation time is `created_at`. Every key of a view is always present (`null` or `[]` when empty). The same resource has the same keys on every route, except that a restricted view omits the keys it withholds (the reference lists them per view); a view never renames or retypes a key. Runs carry `kind` and `terminal`. A derived boolean that a client would otherwise have to recompute (`active` on an access grant: in force now, by the rule of the delegated-access spec) is an allowed key next to `status`; it is read-only and never a filter's only spelling.
9. **Time.** Timestamps are RFC 3339 UTC with `Z` and millisecond precision, from one helper. Durations are integer seconds with the suffix `_secs`. Sizes are `_bytes`.
10. **Streams.** SSE; every data event has `id:`; `Last-Event-ID` resumes, or yields `reset {"reason"}` followed by `snapshot`; the stream stays open after `reset`; `session_expired {}` precedes a server-initiated close; `: keepalive` every 15 s; a cap answers `429 too_many_streams` with `Retry-After`. One event vocabulary across the approvals, activity and run streams.
11. **Credentials.** `Authorization: Bearer` only; the listener sets and reads no cookie (a browser UI keeps the token in its own backend). A route that needs an interactive login answers `403 session_required`; a tool-scoped key outside its routes answers `403 key_scope`. `GET /v1/session` describes the caller (a tool-scoped key gets a restricted view: `permissions` and `is_operator` are omitted). (The key model stays `approvals` + `tools`; a `scopes` model is not built.)
12. **Evolution.** From the 0.1.0 tag on, within `/v1`: additions only; clients ignore unknown fields and enum values; a removal needs one release of deprecation, listed under "API" in the CHANGELOG. Before the tag (this programme) routes change without aliases. The reference is an OpenAPI document assembled from the existing `route_table()` (paths, methods, access class) plus request and response schemas declared next to each handler. Two tests keep it honest: every route in the table has schemas, and the route tests send their real requests and responses through a validator against those schemas, so a handler that drifts from its declared shape fails its own tests.

## 4. Cycles

Each cycle: plan, build with tests at unit, integration and e2e level, spec review, code review, fixes, then merge to `main` and push
(owner authorization of 2026-12-06). A cycle that changes a route updates every client of that route in the same cycle:
`kubeclaw-admin`, the e2e suite, `kc-approval-ui`, `kc-http-channel`, the Signal adapter, the OpenClaw client.

| Cycle | Content |
|---|---|
| A | **Delegated routes and RBAC decisions**, on `fix/rbac-review`. Conventions 2 to 9 on every unmerged route (strict input, the error envelope and codes, `user`/`status`/`since`/`until`, timestamps, `created_at`, lists), which includes: C-02 one user reference; C-18 real paging on `/admin/access-grants`, `/v1/access-grants`, `/v1/delegated/users`; C-09 repeat revoke is 204; C-06/C-07 `/v1/delegated/activity/turns`, `GET /v1/access-grants` replaces `/mine`, `created_at`; C-15 specific codes; D-12. O3 (all grants, recorded on the approval), O4, O2 (revoke all keys), O6. UI updated. Then `feat/delegated-access` and `fix/rbac-review` (core) and the UI branch are merged and pushed. |
| B | **Errors and strict input** (conventions 4, 5): C-14, C-12, C-16, C-15, C-23 with a table-driven test over every route of the existing `route_table()` (the table `admin_access_table.rs` already pins). |
| C | **Prefixes, session and self-service** (1, 11, O11, O12): `POST /v1/session` (login), `DELETE /v1/session` (logout), `GET /v1/session` (identity, credential kind, expiry, the caller's effective permissions, features, version), `/v1/api-keys`, `POST /v1/password` (an action: current and new password), `GET /v1/audit`; old paths removed. The effective-permission computation built here is reused by cycle F. |
| D | **Verbs, objects, time, filters, lists** (2, 3, 6, 7, 8, 9): C-08 cancel routes and operator run cancel, C-05, C-25, C-24, C-03, C-18 for remaining lists. |
| E | **Streams and own-run view** (10, O10): one SSE protocol for approvals, activity, their delegated forms, and the new run events stream; the pending approval readable by the key that started the run. |
| F | **Caller and operator features** (O9): `GET /v1/tools`, `GET /v1/agent-profiles`; `/admin/users/:name/effective-permissions`, `/admin/users/:name/watchers`, `POST /admin/authz/check`. |
| G | **Reference** (12): the OpenAPI document and its two tests; the compatibility statement; the D-nn doc mismatches (the reference must match the code for the schema tests to pass). CLI commands for new and moved routes are added in the cycle that adds the route; a general renaming of CLI verbs is not part of this programme. |

## 5. Not built

A `scopes` key model (C-22); a renaming of CLI verbs (A10); ETag/If-Match (F-07); `/v1/limits` (F-12); webhooks (F-05); HTTP access to conversation messages; a
four-eyes rule; narrowing tool-scoped keys.

Not covered by convention 4 in cycle B (other listeners, not the admin listener): the blob listener's plain-text `408` for a stalled upload (and its other plain-text refusals), and the gateway listener's `/healthz` and `/readyz` (constant `ok`, `database unavailable`). They answer probes and uploads of a different protocol; converting them is a separate change. `GET /healthz` on the admin listener and on the blob listener answers `503 not_healthy` as the envelope plus its probe keys.
