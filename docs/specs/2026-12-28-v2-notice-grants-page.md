# v2 notice grants page: a user lists and turns off their capability notices from the approval UI

Status: design. Paths are relative to the repository root unless a section says it is about the approval UI repository. It adds three admin listener routes (`GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability`, `DELETE /v1/notice-grants`), one field on the store's `Grant`, one argument on the store's `revoke`, and a "Notices" tab in the approval UI. It touches `crates/store/src/notice_grant.rs`, `crates/coordinator/src/capability_notice.rs` (one call site), the new `crates/coordinator/src/admin/notice_grant_routes.rs` (with `mod.rs`, `openapi/declared.rs` and `openapi/components_admin.rs`), and the docs. It adds no migration, no table, no environment variable, no metric, no RBAC rule, no network rule, no chart value, no wire message and no API key scope. It follows `docs/specs/2026-12-27-v2-capability-notices.md`, whose "What is not built" section named this page and these routes, and it is built the way `docs/specs/2026-12-27-v2-task-listing.md` built the Tasks tab.

## 1. Context and request

A user switches a capability's notices on with `/notices on <capability>` and can list or turn them off with `/notices` and `/notices off`. Chat works from any conversation, but a person who lives in the approval UI cannot see what they have switched on, where the notices go, or when the grant ends, without opening a chat. The work is:

- **Core:** three owner-only routes on the admin listener for the signed-in user's own grants: list, revoke one, revoke all.
- **Approval UI:** a "Notices" tab: a table of the active grants with a per-row "Turn off" and a "Turn all off".

Granting stays in chat (the three locks of the capability notices spec depend on a message only the user can send). The page lists and revokes; it never creates or renews a grant.

## 2. Facts verified in the tree

- **The store.** `notice_grant::list_active` (`crates/store/src/notice_grant.rs:171`) returns the principal's rows with `expires_at > now()` ordered by `capability`; its `Grant` (`:14`) has `capability`, `channel_instance`, `conversation_ref`, `expires_at` and no `created_at`. `NOTICE_GRANT_DAYS` is 90 (`:10`). There is at most one row per `(principal, capability)`. A grant or a renewal sets `created_at = now()` (the upsert in `grant`), so `created_at` is the time of the latest grant or renewal, not the first.
- **Revoke.** `revoke` (`:132`) deletes the principal's row for one capability or, with `None`, all of them, and writes one `notice_revoked` audit row per row that was ACTIVE, in the same transaction, with `via` hard-coded to `Some("self")`. Expired rows are deleted without an audit row. It returns the active names, sorted. It never touches `hook_notice`: queued direct rows stay and the worker deletes them because its grant check, `notice_grant::matches` (`:211`, called from `crates/coordinator/src/hook_notice.rs:48`), no longer finds a row.
- **The chat command.** `Command::Off` and `Command::OffAll` call `revoke` and answer the same text whether or not a row existed (`crates/coordinator/src/capability_notice.rs:333` and `:339`; the anonymous principal is skipped at both). The capability name is lower-cased and must pass `agent_names::valid_capability_name` (`slug`, `:97`; the function is at `crates/coordinator/src/agent_names.rs:18`). The word `all` passes that test, so `/notices off all` is parsed as a separate form before it can be read as a name.
- **Owner routes and their credentials.** `/v1/approvals*` is registered `Access::Authenticated` with a handler-enforced rule (`crates/coordinator/src/admin/approval_api.rs:37`, `:44`): `approver_for` (`:62`) refuses an API key without the `approvals` flag with `403 approvals_key_required` and the anonymous principal with `401`; a session passes. A key without a scope, and a tool-scoped key, are handled before the handler: `tool_key_may_reach` (`crates/coordinator/src/admin/access.rs:230`) lets a tool-scoped key reach only `/v1/tool-calls*` and three discovery reads. `GET /v1/usage` (`crates/coordinator/src/admin/delegated_api.rs:36`, `:48`) takes a session or any non-tool key, has no anonymous check and writes nothing. `/v1/api-keys/:id` `DELETE` (`crates/coordinator/src/admin/api_key_routes.rs:192`) answers `204` and is the precedent for an owner delete. In `get_route` (`approval_api.rs:381`) the owner rule runs before the path is parsed.
- **Keys.** The only key flags are `approvals` and a tool scope (`docs/ADMIN-API.md`, convention 11: "a `scopes` model is not built"). The `approvals` flag is set only by the key's own user.
- **The audit `via` of API-originated rows.** `docs/ADMIN-API.md` (audit table, `via` row) lists `api` as the value for a decision on `/v1/approvals`; the approval waits tests assert `Some("api")`. Chat rows carry `self`.
- **Conventions.** A collection GET answers `{items, next_cursor}` and accepts `limit` and `cursor` (convention 6); every error is `{code, message, field?}`; an unknown query parameter is `400 unknown_parameter`; timestamps are RFC 3339 UTC with millisecond precision; an unauthenticated request is `401` whatever its path or query. `invalid_capability` (`400`) already exists (`crates/coordinator/src/admin/codes.rs:279`, used by `task_routes.rs:64` with `field: capability`). `Page::from_all` (`crates/coordinator/src/admin/pagination.rs:117`) pages a list that is already in memory.
- **Pins.** `crates/coordinator/tests/docs_openapi.rs` requires `docs/openapi.json` to equal the generated document; the error-code table, `docs_admin_api`-style pins and `admin_access_table.rs` walk the route table. `e2e/tests/docs_capability_notices.rs:643` (`openapi_and_admin_api_have_no_notices_route_and_the_specs_say_so`) asserts that `docs/openapi.json` and `docs/ADMIN-API.md` do not contain `notice_grant` or `/notices`; the new text must not use those spellings (route paths use the hyphen), and the test is amended for the routes that now exist.
- **Risks.** The highest accepted risk in `docs/PROJECT-STATE.md` is 608; the next free number is 609.
- **The approval UI repository.** The Tasks tab is `crates/kc-approval-ui/src/tasks.rs` (BFF, mounted in `http.rs`), `crates/kc-approval-ui/ui/tasks.js` (page), `index.html` (the `tab-tasks` button, hidden until probed), `app.js` (`decideTasks`, which reads `can_read_tasks` from `/api/me`, because the tab depends on the `admin:tasks` grant), the fake's `crates/kca-fake/src/tasks.rs`, `e2e/tests/tasks.spec.js` (it fails a test on any CSP violation, console error or dialog), `README.md` ("Requires", the tab list) and `docs/browser-api.md`. `require_same_origin_post` (`checks.rs:15`) guards every method except GET, HEAD and OPTIONS, so a `DELETE` needs the same `Origin` check as a `POST`. `Upstream::delete` exists (`upstream.rs:373`).

## 3. Requirements

Core:

- **NG1.** `GET /v1/notice-grants` answers `200 {"items": [...], "next_cursor": null}` with the caller's ACTIVE grants (`expires_at > now()` on the database clock), each `{capability, channel_instance, conversation_ref, created_at, expires_at}`, in capability-name order. An expired row is absent. A user with no grant gets `{"items": [], "next_cursor": null}`.
- **NG2.** The list never contains another user's grant. A user's list, and a revoke by that user, never reads, deletes or audits a row of any other principal.
- **NG3.** `DELETE /v1/notice-grants/:capability` answers `204` with no body whether or not an active row existed, and removes the caller's row for that capability, including an expired one.
- **NG4.** `DELETE /v1/notice-grants` answers `204` with no body whether or not any row existed, and removes every row of the caller.
- **NG5.** The capability name of the single delete is lower-cased and must pass `valid_capability_name`, as in chat; otherwise `400 invalid_capability` with `field: capability`. No row is touched on a `400`. `all` is refused the same way (spec decision).
- **NG6.** Every route needs a credential and answers `401` without one, even when its path is malformed. A session passes. An API key passes only with the `approvals` flag; any other non-tool key is `403 approvals_key_required`; a tool-scoped key is refused by the access middleware as for every route outside `/v1/tool-calls*`. The anonymous principal is `401` on all three routes (spec decision on which route family: section 4.1).
- **NG7.** A revoke through the API writes one `notice_revoked` audit row per ACTIVE row it deleted, resource `notice-grant:<capability>`, verdict `allow`, `via` `api`, in the transaction of the delete. An expired row, a missing row and a request that deletes nothing write no audit row. A chat revoke still writes `via` `self`.
- **NG8.** A revoke through the API stops sends exactly as the chat `off`: the next `POST /v1/notices` for that user and capability is the empty `404`, and a queued direct row for the pair is deleted by the worker without being sent. Queued rows are not touched by the route.
- **NG9.** No route changes anything else: a revoke leaves other capabilities' grants, the capability's hook notices and every other user untouched; the list and the deletes make no other write.
- **NG10.** The three routes are declared in the OpenAPI document with their schemas, in the access table as authenticated with a stated handler rule, and in `docs/ADMIN-API.md`; every answer, including `401`, `403`, `405` and `400`, has the standard error body.
- **NG11.** There is no `POST` or `PUT` on `/v1/notice-grants*`: both are `405` with `Allow`. The API cannot create, renew or move a grant.

Approval UI:

- **NG12.** The BFF serves `GET /api/notice-grants`, `DELETE /api/notice-grants/:capability` and `DELETE /api/notice-grants`, with the user's own session, forwarding to the three core routes. Core's answers pass the usual error whitelist; a `204` stays `204`.
- **NG13.** The `:capability` of the BFF route is validated with core's rule before anything is sent; an invalid one is the BFF's own `400 invalid_capability` with `field`. The upstream path is built from the validated lower-case text.
- **NG14.** The BFF applies the same-origin check to both deletes, as for every state-changing method, and forwards no query string and no body.
- **NG15.** The Notices tab shows a table of the active grants: capability, channel instance and conversation reference (shown as given, no lookup), granted date, expiry date; a "Turn off" button per row that asks for confirmation in the page; a "Turn all off" button, also confirmed. Confirmed, it calls the delete and then reloads the list.
- **NG16.** With no grant the page shows an empty state that explains `/notices on <capability>` in a direct chat and that the capability must be one the operator installed for the user.
- **NG17.** Every server string is untrusted text: built with `textContent`, passed through the sanitiser, clamped, never turned into a link or an image.
- **NG18.** A failed delete leaves the row in place and shows the error text; a `401` ends the session as on the other tabs; an older core (`404` or `405` on the list) shows "This coordinator does not serve notice grants. Upgrade kubeclaw-core." and no table.
- **NG19.** The fake coordinator serves the three routes with core's rules (owner isolation, `204` either way, the `400`, the key rule), and the Playwright tests cover list, empty state, turn off one, turn all off, the failed delete, the older core and the untrusted text.

Docs and tests:

- **NG20.** The docs of section 6 say the routes exist and chat is no longer the only way to list or turn off; no doc claims the API can grant.
- **NG21.** The tests of section 7 exist at the three levels, with a control for each guard.

## 4. Design

### 4.1 Routes and authentication

New module `crates/coordinator/src/admin/notice_grant_routes.rs`, merged in `admin/mod.rs` beside `approval_api::routes()`, declared in `openapi/declared.rs`; the schema `NoticeGrant` is added to `openapi/components_admin.rs`. The three routes are registered `Access::Authenticated { handler_enforced: Some("session or approvals key; own notice grants only") }`.

Authentication is that of `/v1/approvals` (spec decision), not `/v1/usage`. Reasons: (1) these routes change what a user has consented to receive, and `/v1/usage` is a read that any non-tool key may do, whereas `/v1/approvals` already confines a user's consent-like decisions to a session or a key the user made for that purpose; (2) `/v1/approvals` is the existing owner route family that refuses the anonymous principal, which D1 requires, and `/v1/usage` does not; (3) the UI uses a session, so nothing it does depends on the choice. No new scope: the key model is `approvals` plus tool scope, and a key that may read and decide the owner's approvals may equally list and turn off the owner's notices (spec decision: reuse the `approvals` flag; a notices flag is not added). The refusal for any other key is the existing `403 approvals_key_required`; the message names this API (spec decision: `this API key cannot use the notice grants API; create one with "approvals": true`), and the error-code row in `docs/ADMIN-API.md` and `crates/coordinator/src/admin/codes.rs` gains the three routes without a new code.

The handler runs, in this order: the owner rule (key flag, then the anonymous principal as `401`), then the path check, then the store call. This is the order `get_route` has. An unauthenticated request is `401` before anything else.

### 4.2 `GET /v1/notice-grants`

No query parameters other than `limit` and `cursor` (an unknown one is `400 unknown_parameter`). `limit` and `cursor` are accepted as on every list so that the page envelope is the conventional one (spec decision: the list is the standard `{items, next_cursor}` page, not a bare array and not a report). It is built with `Page::from_all` over the store list with the capability name as the keyset, so it pages correctly if an operator ever has more capabilities than the default limit; for normal use it is one page and `next_cursor` is `null`.

```
200 {"items": [{"capability": "scanner",
                "channel_instance": "signal-main",
                "conversation_ref": "+15550100",
                "created_at": "2026-12-01T10:00:00.000Z",
                "expires_at": "2027-03-01T10:00:00.000Z"}],
     "next_cursor": null}
```

Every key is always present. `created_at` is the time of the latest grant or renewal; `expires_at` is 90 days after it. `conversation_ref` is the adapter's reference as stored, not a name (it can be a phone number); only its owner and an approvals key of the owner can read it, and it is the user's own data. Store change: `Grant` gains `created_at: DateTime<Utc>` and `list_active` selects it; the chat list ignores it.

### 4.3 `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants`

No query parameters (`NoParams`), no body. Both call `notice_grant::revoke(pool, principal, capability_or_none, "api")`. `revoke` gains a `via: &str` argument (spec decision: a parameter, not a second function); the chat command passes `"self"` and keeps its behaviour and texts. The reply is `204` in every case where authentication and path pass. An unknown capability, a capability with no grant and an expired grant are all `204`, as the chat reply is the same with and without a row, so the route reveals nothing about which capabilities exist or which the user granted.

`:capability` is lower-cased, then checked with `valid_capability_name`. A failure is:

```
400 {"code": "invalid_capability", "message": "`capability` is not a capability name", "field": "capability"}
```

The word `all` is refused with that code (spec decision): chat reads `off all` as "every grant", but a keyword in a path-parameter position is against the path convention, and "revoke all" has its own route. The message for `all` is the same.

Errors a client can see: `401` (no credential, expired session, anonymous principal), `403 approvals_key_required`, `403 key_scope` (tool-scoped key), `400 invalid_capability`, `400 unknown_parameter`, `405` on any other method, `500 internal_error`. There is no `404` and no `409`.

### 4.4 Audit and queued notices

The audit rows are those of `revoke` with `via` `api` (NG7): principal the user, verb `invoke`, resource `notice-grant:<capability>`, verdict `allow`, reason `notice_revoked`. The audit table's `via` text in `docs/ADMIN-API.md` gains "a notice revoke" under `api`. Queued direct rows are left for the worker, exactly as chat does (accepted risk 607 already states that one delivery already past the worker's grant check can follow a revoke); the route takes no lock and does not touch `hook_notice`.

### 4.5 What does not change

The chat command and its fixed texts, the gateway route `POST /v1/notices`, the worker, the grant table, expiry (90 days, silent), erasure, the metric `kubeclaw_capability_notices_total`, `kubeclaw-admin` (no CLI command is added: an operator who needs to remove a user's grant erases the user or removes the capability's flag, as before; spec decision).

## 5. The approval UI (the approval UI repository)

### 5.1 Visibility and routes

No grant decides this tab: every signed-in user has their own grants, and core answers for the caller only. So `GET /api/me` gains no flag (spec decision; the Tasks tab needed `can_read_tasks` because `admin:tasks` is a grant, and there is no equivalent here). The tab button `tab-notices` is shown for every signed-in user. Whether the coordinator is new enough is learned from the first list: a `404` or `405` shows the upgrade text of NG18 instead of the table.

BFF, new `crates/kc-approval-ui/src/notice_grants.rs` mounted in `http.rs` under the ordinary body limit: `GET /api/notice-grants` (no query is forwarded), `DELETE /api/notice-grants/:capability` and `DELETE /api/notice-grants`, each through `proxied` with the user's session token. The capability segment is checked with the same rule as the Tasks BFF's `valid_capability` (lower-cased first, at most 61 bytes) and the `all` refusal is left to core. The `204` of a delete passes through as `204` with an empty body (the existing `proxied` insists on a JSON body for success, so the delete handler is its own small case; spec decision). The BFF logs no body and no capability name beyond what the access log already records.

### 5.2 The page

`ui/notices.js` (`KCANotices`, the same shape as the Tasks and Tools pages: `init`, `show`, `hide`, a generation counter that drops a late answer), `index.html` (the tab button and a `notices-view` panel), `app.js` (registers the tab and the `#notices` fragment; a link to it from a signed-out state survives sign-in as `#tasks` does), `style.css`.

- **Table.** Columns: Capability, Where notices arrive (`<channel_instance> / <conversation_ref>`, both as given, in two lines), Granted, Expires, and the action. Dates show the local date and time with the UTC value in the tooltip; an expiry within 7 days carries a "soon" marker. Rows are in the capability order core returns. `data-testid` values: `notice-row`, `notice-turn-off`, `notice-turn-all-off`, `notice-confirm`, `notice-cancel`, `notices-empty`.
- **Turn off.** Pressing "Turn off" replaces that row's button by "Turn off notices from `<capability>`?" with Confirm and Cancel (in the page, no `window.confirm`, because the e2e suite fails a test on a dialog). Confirm calls `DELETE /api/notice-grants/<capability>`, disables the buttons while it runs, and on `204` reloads the list. "Turn all off" is shown only with at least one row and asks "Turn off every notice?" the same way, then calls `DELETE /api/notice-grants`. After either, the page says "Notices turned off. A message already on its way can still arrive." (accepted risk 607).
- **Empty state.** "No capability can message you. To turn notices on, send `/notices on <capability>` to the assistant in a direct chat. Notices are always opt-in: you can turn them off here or with `/notices off`." The command is shown as text, in a code element.
- **Errors.** A failed delete keeps the row and shows core's `message` in an alert region; a `401` ends the session; a `404` or `405` on the list shows the upgrade text; any other list failure shows "Could not load notices." with a Retry button.
- **No polling.** The list is read when the tab is shown and after each delete, plus a Refresh button. Grants change only by the user's own chat or this page (spec decision: no timer, so the tab adds no load to the admin listener, which has no concurrency pool).
- **Untrusted text.** `channel_instance` and `conversation_ref` are written by an adapter and `capability` by an operator: every node is built with `createElement` and `textContent`, every string goes through `sanitize.js` and is clamped (128 characters for each of the three), "Show more" is not offered (a longer string is cut with an ellipsis), and no link, image or `title` of server text is built except the UTC date tooltip.

### 5.3 The fake coordinator

`crates/kca-fake/src/notice_grants.rs`: the three routes with the real rules: per-user rows kept in the fake's state, active filter by `expires_at`, capability-name order, the page envelope, `204` either way, `400 invalid_capability` (including `all`), `401` without a session, `403 approvals_key_required` for a key without the flag, and a `405` for other methods. Control routes: `/control/notice_grants_seed` (`{user, grants: [...]}`, with `expires_at` in the past allowed), `/control/notice_grants_stats` (the calls seen, to prove a cancelled confirmation sends nothing) and `/control/notice_grants_fail` (answer the next delete with a given status, for the failure case); `/control/set_features` is not needed. A contract test in `crates/kca-fake/tests/` pins the fake to the shapes of section 4.

## 6. Docs to change

Core:

- `docs/ADMIN-API.md`: a section "### User notice grants" after "User approvals" with the three routes, the access class, the fields, the `204`-either-way rule, the `400`, the audit `via` `api`, and that granting is chat only; the access-kinds paragraph (the authenticated routes list) names `/v1/notice-grants*`; the `approvals_key_required` row and the `approvals` key text name the new routes; the audit `via` row says a notice revoke is `api`. The wording avoids the spelling `notice_grant` and `/notices` (the existing pin).
- `docs/openapi.json`: regenerated (`cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored`).
- `docs/capability-author-guide.md` (section 5o-2, "The consent model" and "A `404` means ask the user"): the sentences that tell the user the only controls are the chat commands gain "or the Notices tab of the approval UI"; the author is told that a revoke from either place gives the same empty `404`.
- `docs/INSTALL.md` ("Capability notices": "The command", "Revocation timing" and the audit reasons): the list and the turn off are also `GET` and `DELETE /v1/notice-grants`, the approval UI tab, the `via` of the audit row (`self` from chat, `api` from the routes), and that the API cannot grant.
- `docs/specs/2026-12-27-v2-capability-notices.md`, section 10: the first bullet is amended to say the page and the API are now built (`docs/specs/2026-12-28-v2-notice-grants-page.md`); its sentence that the admin routes and the OpenAPI document are untouched is replaced by a pointer to this spec. Section 8 of that spec says "No admin route ... in OpenAPI or ADMIN-API" for the original change; it stays as the record of that change, and the pin that quotes it keeps its text.
- `CHANGELOG.md` `[Unreleased]`, `### API`: "`GET /v1/notice-grants`, `DELETE /v1/notice-grants/:capability` and `DELETE /v1/notice-grants` let a user list and turn off their own capability notices (a session or an `approvals` key)."
- `docs/PROJECT-STATE.md`: a status row, a "Current numbers" bullet (no migration, no variable, three admin routes, no metric, no risk), and the known-limits line that said the grants have no page or API. `docs/DOC-TESTS.md`, `e2e/gate/no-cluster.txt` and `e2e/gate/baseline-durations.txt` (`docs_notice_grants`), `e2e/gate/affected.map` (the store `notice_grant`, the new admin module and the notices cluster file select the cluster case).

Approval UI repository: `README.md` (the tab list gains Notices, and "Requires" names the core release that serves the routes), `docs/features.md` ("Notices tab"), `docs/browser-api.md` (the three routes, the codes, `204`, that `/api/me` has no new flag), `docs/security.md` (the untrusted-text row), `docs/testing.md`, `CHANGELOG.md`, and a short design note under `docs/specs/`.

### 6.1 Accepted risks

None (spec decision). Nothing new is exposed: the list returns the user's own rows, which chat already lists to the same user; a revoke only reduces what a capability may do; the routes reveal nothing about other users or about which capabilities exist (the deletes are `204` either way); and the one new reader of a grant is an `approvals` key of the same user, which can already read and decide that user's approvals. Risk 607 already covers a delivery that follows a revoke. If review finds a real new exposure, the entry takes 609.

## 7. Tests

Each guard has a control. Requirement ids appear only in this spec and in the docs test, never in a test name.

### 7.1 Unit

- `crates/coordinator/src/admin/notice_grant_routes.rs`: `capability_check_table` (a lower-case name, an upper-case name folded, `all` and `ALL` refused, empty, 62 bytes, a leading underscore, a double underscore, a slash-free percent-encoded form), `owner_rule_table` (session; key with and without the flag; anonymous principal), `item_has_exactly_the_five_keys`, `page_is_one_page_with_a_null_cursor`, `declarations_cover_the_three_routes`.
- `crates/store/src/notice_grant.rs`: `grant_carries_created_at` (a pure mapping test) and `via_is_written_as_given`.
- `crates/coordinator/src/capability_notice.rs`: the existing command tests stay green; `off_still_writes_self` is added at the integration level.
- Approval UI: `e2e/unit/notices-format.test.js` (the date, the soon marker, the clamp and sanitiser on the three strings, the capability check) under `node --test`, and Rust tests in `notice_grants.rs` for the capability rule and for the `204` pass-through.

### 7.2 Integration (real Postgres)

- `crates/store/tests/notice_grant.rs` (extended): `list_active_returns_created_at_and_renewal_moves_it`; `revoke_writes_the_given_via_once_per_active_row`; `revoke_of_an_expired_or_missing_row_writes_no_audit_row`; control: another user's and another capability's rows are untouched.
- `crates/coordinator/tests/notice_grants_api.rs` (new, the real admin router and a real policy engine): `list_is_the_callers_active_grants_in_name_order` (an expired row absent; the five keys; the timestamp format); `owner_isolation` (A and B each with grants: A's list shows only A's; A's `DELETE /v1/notice-grants/<cap>` of a capability only B holds is `204` and B's row and B's audit rows are unchanged; A's `DELETE /v1/notice-grants` leaves B's rows); `delete_one_is_204_with_and_without_a_row_and_for_an_expired_row`; `delete_all_is_204_with_and_without_rows`; `delete_validates_the_name` (the table of 4.3 with `all`, `400 invalid_capability` and `field`, rows unchanged); `credentials` (no credential is `401` even with a bad path and a bad query; session ok; approvals key ok; plain key `403 approvals_key_required` on all three; tool-scoped key `403 key_scope`; the anonymous principal `401`; an expired session and a disabled user `401`); `unknown_parameter_and_other_methods` (`400 unknown_parameter`; `POST`, `PUT` and `PATCH` are `405` with `Allow`, and nothing is created); `audit_rows_have_via_api` (one row per active row, resource, reason, none for an expired or missing row, and the chat `off` through the channel service still writes `self`); `error_bodies_are_the_standard_envelope`.
- `crates/coordinator/tests/notice_grants_worker.rs` (new, fake sink and policy as in `capability_notices_worker.rs`): `an_api_revoke_stops_a_queued_notice` (a granted user with a queued direct row and a control row of another user; the API delete; one worker pass sends the control row only and deletes the revoked user's row; a later chat `on` does not revive it) and `an_api_revoke_makes_the_route_answer_the_empty_404`.
- `crates/coordinator/tests/openapi.rs` and `admin_access_table.rs`: the three routes are in the table with the stated access and in the document with their schemas; `docs_openapi.rs` stays green after regeneration.

### 7.3 Cluster e2e (the e2e profile; compile-checked where written, run on the cluster only)

- `e2e/tests/capability_notices.rs` (extended): `api_revoke_stops_sends` (echo registered with `uses.notices: true`; the user grants with `/notices on echo`; `GET /v1/notice-grants` with the user's session lists it with the HTTP test adapter's instance and conversation; a send is `queued`; `DELETE /v1/notice-grants/echo` is `204`; the next send is the empty `404`; a notice queued while the adapter was stopped is not delivered on reconnect; an `authz_audit` row `notice_revoked` with `via` `api` exists; a second delete is `204`) and `another_users_session_cannot_see_or_revoke_the_grant`.
- `e2e/tests/docs_notice_grants.rs` (new, no cluster, listed in `e2e/gate/no-cluster.txt`): the ADMIN-API section and its fields, the access paragraph, the OpenAPI paths, the INSTALL and author guide sentences, the amended capability notices spec line, the CHANGELOG entry, the PROJECT-STATE row and bullet, the statement that no new risk was added (the highest risk is still the one read from the file unless this spec's risk entry exists), the words and identifiers public docs avoid over the new text, and no requirement id in a shipped document. `docs_capability_notices.rs`'s `openapi_and_admin_api_have_no_notices_route_and_the_specs_say_so` is edited in step: the `/v1/notices` absence stays, the `notice_grant` and `/notices` absences stay (the new text uses the hyphenated path), and the quoted text of the original spec's section 8 stays, since that section is kept as the record of the original change.

### 7.4 The approval UI's own suites

- `crates/kca-fake/tests/notice_grants.rs`: the fake's contract: every rule of 5.3 over real HTTP.
- `crates/kc-approval-ui/tests/notice_grants.rs`: the BFF against the fake: list passthrough, the `204`, the capability check without an upstream call, the same-origin check on both deletes (no `Origin` and a foreign `Origin` are refused and nothing is sent), no query or body forwarded, the error whitelist, `401` ends the session, an old core's `404` and `405` pass through, and that bodies and capability names are not logged.
- `e2e/tests/notices.spec.js` (Playwright against the fake; added to the `fake` project in `playwright.config.js`; CSP, console, page errors and dialogs asserted empty after each test): `the tab lists active grants in order and hides expired ones`; `the empty state names the command`; `turn off asks first and cancel sends nothing`; `turn off one removes that row and leaves the others`; `turn all off`; `a failed delete keeps the row and shows the error`; `an older core shows the upgrade text`; `server text is inert` (markup and bidirectional characters in the three strings render as text and no element or link is created); `another user's grants never appear` (two users on one stack); `a 401 ends the session`.
- `deploy/e2e-cluster/smoke.sh`: one line that `GET /api/notice-grants` answers `200` with an `items` array for the signed-in smoke user.

## 8. Compatibility

Additive: three routes, one field on an internal store struct, one argument on an internal function. Within `/v1` after the 0.1.0 tag additions only are allowed, and these are. An older UI keeps working with a newer core; a newer UI with an older core shows the upgrade text, and the UI's "Requires" line names the release that serves the routes. The `via` value `api` already exists. The audit rows written by chat are unchanged.

## 9. What is not built

- Granting, renewing or moving a grant through the API or the page. The grant needs a message only the user can send; a page that could grant would make "a model or a web page asked the user to click" the second way in.
- A hook or a message to a capability when a grant is revoked, and a message to the user when a grant expires (both still not built, as in the capability notices spec).
- Showing a conversation or channel instance by name, or checking that the destination still exists. The page shows the stored references as given.
- Cancelling queued notices from the page, or listing them: a revoke makes the worker drop them.
- A per-capability description, an icon, or the capability's recent sends.
- A CLI command in `kubeclaw-admin` and an operator view of other users' grants.
- Pagination controls in the UI (the list is one page in practice and the page reads the first one).
- A new API key scope, a `/api/me` flag, polling or a stream for grants, and a new accepted risk.
