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
| O1 | One operator holding user, role, approvals and access-grant rights can approve through a second account: accepted, documented, no alert, no four-eyes rule. |
| O2 | A password reset keeps API keys. New operator action: revoke all API keys of a user. |
| O3 | A delegate may decide an approval only if they hold **every** grant the call needed (tool, agent profile, credential, volume). The resources are recorded on the approval at gate time; an approval without the record is not delegate-decidable. |
| O4 | An access grant is inactive while its target is disabled. A grant whose creator no longer holds the rights to create it stays active and is flagged in the operator list. |
| O5 | Tool-scoped keys keep reading all of their user's direct tool calls. |
| O6 | Every delegated read writes an audit row (one per request; opening a stream is one request). |
| O7 | The unmerged delegated routes are brought to the conventions before they are merged. |
| O8 | Before 0.1.0, on main: one error envelope and strict input; one timestamp format and one filter vocabulary; one SSE protocol and `DELETE` never meaning cancel. Breaking changes are accepted; no aliases are kept (nothing is released). |
| O9 | Build: caller discovery; tool and agent-profile listing for callers; effective permissions for operators; an OpenAPI description checked by a test. |
| O10 | A plain API key gets the full view of runs **it** started: status events and the pending approval including arguments. It never decides (D17 of the approvals spec stands). |
| O11 | Users can change their own password (current password required; their other sessions end) and read their own audit rows. |
| O12 | Only `/v1` is promised stable. `/admin` may change between minor versions and says so. Login, logout, whoami and a user's own API keys move under `/v1`. |

## 3. Conventions (normative; each is pinned by a test over the route table where it can be)

1. **Prefixes.** `/admin/*` needs an `admin:<resource>` grant. `/v1/*` serves the caller's own data, or data delegated to the caller, and never needs an `admin:*` grant. Nothing user-facing lives outside `/v1`. Probes are the only unprefixed routes.
2. **Paths.** Plural kebab-case nouns; path parameters are `:id` (server UUID) or `:name` (operator-chosen); no keyword in an id position.
3. **Verbs.** `PUT /x/:name` is an idempotent full replace (`201` created, `200` replaced). `POST /x` creates with a server id (`201`). `POST /x/:id/<action>` is a state transition and returns the resource (`200`, or `202` when it completes later). `DELETE` removes or revokes, answers `204`, and repeating it is `204`. Cancel is always `POST .../cancel`.
4. **Errors.** Every non-2xx of every route, including 404, 405, 408 and extractor failures, is `{"code", "message", "field"?, ...}` as JSON. The bodiless `401` of a failed login is the only exception. Codes are stable snake_case, one status per code; every 400 has a specific code and a `field` when it concerns one input. Every 429 and retryable 503 carries `Retry-After`.
5. **Strict input.** Unknown query parameters and unknown JSON fields are `400 unknown_parameter` / `400 unknown_field` (with `field`) on every route.
6. **Lists.** Every collection GET answers `{"items": [...], "next_cursor": string|null}` and accepts `limit` (1..500, default 100) and `cursor`. A report or snapshot is not a collection and does not use `items`. No list truncates silently.
7. **Filters.** `user=<username>` (unknown: `404`, field `user`), `channel_instance=<id>`, `status=`, `since=`/`until=` (RFC 3339, half-open). Calendar ranges are `from_date`/`to_date`.
8. **Objects.** A user reference is `{"id", "username", "integration"}` under `user` (or a role name such as `delegate`, `decided_by`). A resource's own id is `id`; its lifecycle is `status`; its creation time is `created_at`. Every documented key is always present (`null` or `[]` when empty). The same resource has the same keys on every route; a restricted view removes keys and never renames or retypes them. Runs carry `kind` and `terminal`.
9. **Time.** Timestamps are RFC 3339 UTC with `Z` and millisecond precision, from one helper. Durations are integer seconds with the suffix `_secs`. Sizes are `_bytes`.
10. **Streams.** SSE; every data event has `id:`; `Last-Event-ID` resumes, or yields `reset {"reason"}` followed by `snapshot`; the stream stays open after `reset`; `session_expired {}` precedes a server-initiated close; `: keepalive` every 15 s; a cap answers `429 too_many_streams` with `Retry-After`. One event vocabulary across the approvals, activity and run streams.
11. **Credentials.** `Authorization: Bearer` only. A route that needs an interactive login answers `403 session_required`; a tool-scoped key outside its routes answers `403 key_scope`. `GET /v1/session` describes the caller. (The key model stays `approvals` + `tools`; a `scopes` model is not built.)
12. **Evolution.** Within `/v1`: additions only; clients ignore unknown fields and enum values. A removal needs one release of deprecation, listed under "API" in the CHANGELOG. The OpenAPI document generated from the route table is the reference and a test checks routes against it.

## 4. Cycles

Each cycle: plan, build with tests at unit, integration and e2e level, spec review, code review, fixes, then merge to `main` and push
(owner authorization of 2026-12-06). A cycle that changes a route updates every client of that route in the same cycle:
`kubeclaw-admin`, the e2e suite, `kc-approval-ui`, `kc-http-channel`, the Signal adapter, the OpenClaw client.

| Cycle | Content |
|---|---|
| A | **Delegated routes and RBAC decisions**, on `fix/rbac-review`. C-02 one user reference; C-18 real paging on `/admin/access-grants`, `/v1/access-grants`, `/v1/delegated/users`; C-09 repeat revoke is 204; C-06/C-07 `/v1/delegated/activity/turns`, `GET /v1/access-grants` replaces `/mine`, `created_at`; C-15 specific codes; D-12. O3 (all grants, recorded on the approval), O4, O2 (revoke all keys), O6. UI updated. Then `feat/delegated-access` and `fix/rbac-review` (core) and the UI branch are merged and pushed. |
| B | **Errors and strict input** (conventions 4, 5): C-14, C-12, C-16, C-15, C-23 with a table-driven test over every route. |
| C | **Prefixes, session and self-service** (1, 11, O11, O12): `/v1/session` (login, logout, describe: identity, credential kind, expiry, permissions, features, version), `/v1/api-keys`, `PUT /v1/session/password`, `GET /v1/audit`; old paths removed. |
| D | **Verbs, objects, time, filters, lists** (2, 3, 6, 7, 8, 9): C-08 cancel routes and operator run cancel, C-05, C-25, C-24, C-03, C-18 for remaining lists. |
| E | **Streams and own-run view** (10, O10): one SSE protocol for approvals, activity and their delegated forms; run events and the pending approval for the key that started the run. |
| F | **Caller and operator features** (O9): `GET /v1/tools`, `GET /v1/agent-profiles`; `/admin/users/:name/effective-permissions`, `/admin/users/:name/watchers`, `POST /admin/authz/check`. |
| G | **Reference** (12): OpenAPI generated from the route table with a test; the compatibility statement; every D-nn mismatch; CLI vocabulary (one verb set, commands for the user routes). |

## 5. Not built

A `scopes` key model (C-22); ETag/If-Match (F-07); `/v1/limits` (F-12); webhooks (F-05); HTTP access to conversation messages; a
four-eyes rule; narrowing tool-scoped keys.
