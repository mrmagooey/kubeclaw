# KubeClaw admin REST API reference

The coordinator serves its operator API on port 9002 (`KUBECLAW_ADMIN_BIND`). `kubeclaw-admin` is a thin client over
it. This page lists every route: method, path, the grant and verb it needs, the request and response, and the errors.
The blob listener (port 9001) is documented last because it takes channel credentials, not admin sessions.
The routes are declared in one access table (`kubeclaw_coordinator::admin::route_table()`), and `crates/coordinator/tests/docs_admin_api.rs`
reads it: every route in the table needs a heading of the exact form `### METHOD /path` on this page, every such heading must be a route in the table (or a listed route of another listener), and the section of each grant-gated route must name its `admin:<resource>` grant (or its group's intro must).

**Compatibility:** from the 0.1.0 tag only `/v1/*` is stable; `/admin/*` may change between minor versions. What a client may rely on, what "additive" means and how deprecation works: [API compatibility](API-COMPATIBILITY.md). The machine-readable reference is [`openapi.json`](openapi.json) (also `GET /v1/openapi.json`).

Paths use the router's own `:param` spelling. Percent-encode every path segment; a subject such as the Matrix id
`@alice:example.org`, or one containing `/`, must be encoded.

## Conventions

### The twelve conventions

The API follows twelve conventions (the programme spec `docs/specs/2026-12-06-v2-api-consistency.md` section 3 is the normative text; each is pinned by a test over the route table where it can be). The sections below give the detail of each. Recorded exceptions are stated where they apply.

1. **Prefixes.** `/admin/*` needs an `admin:<resource>` grant. `/v1/*` serves the caller's own data, or data delegated to the caller, and never needs an `admin:*` grant. Nothing user-facing lives outside `/v1`. Probes are the only unprefixed routes.
2. **Paths.** Plural kebab-case nouns; a path parameter is a server-assigned id or an operator-chosen name, named after what it identifies (`:id`, `:turn_id`, `:name`, `:username`, ...); no keyword sits in a parameter position: under one prefix a position holds static segments or one parameter, never both (pinned over the route table by `no_static_path_segment_has_a_sibling_parameter_segment`). There are no recorded exceptions: `/admin/volumes/orphans` became `/admin/volume-orphans` and `POST /admin/identities/clear-relink` became `POST /admin/identity-relinks/clear` in cycle G; a volume class may be named `orphans`. Singletons and uncountable nouns are singular (`/v1/session`, `/v1/password`, `/v1/audit`, `/v1/usage`, `/admin/quota`, `/admin/registration`, `/admin/retention`, `/admin/authz`, `activity`).
3. **Verbs.** `PUT /x/:name` is an idempotent full replace (`201` created, `200` replaced). `POST /x` creates with a server id (`201`). `POST /x/:id/<action>` is a state transition and returns the resource (`200`, or `202` when it completes later). `DELETE` removes or revokes, answers `204`, and repeating it is `204` (one stated exception: a repeated `DELETE /v1/session` is `401`, because the credential that would authenticate it is gone). Cancel is always `POST .../cancel`. A `DELETE` of something that does not exist answers `204` as well (a hard-deleted row cannot be told from one that never existed); resources that keep their rows (API keys, access grants) answer `404` for an id that never existed. Every `DELETE` of an absent target is logged at `info` (method, route template, the name or id through `strict::echoable`) so a typo is visible to operators; it writes no audit row. Action routes that return a report, not the resource: `POST /admin/users/:username/erase` (and the other `.../erase` routes), `POST /admin/volume-orphans/release`, `POST /admin/identity-relinks/clear` and the dry run `POST /admin/authz/check` (`200`, writes nothing). `POST /admin/secrets` is a named upsert (the name is in the body). A cancel of an ended turn is `404`, because turns are live objects and an ended one is no longer readable. `DELETE /admin/volumes/:name/instances` answers `204` while the erasure completes asynchronously: the count is visible by listing the instances with `status=erasing`. An operator's cancel of a foreground agent run is `409 foreground_run` (the run belongs to its turn: `POST /admin/turns/:turn_id/cancel`).
4. **Errors.** Every non-2xx of every route, including 404, 405, 408 and extractor failures, is `{"code", "message", "field"?, ...}` as JSON. The bodiless `401` of a failed login is the one deliberate exception (it must not distinguish causes) and is pinned as such. Codes are stable snake_case, one status per code; every 400 has a specific code and a `field` when it concerns one input. Every 429 and retryable 503 carries `Retry-After`. `message` never carries a request value (a name or key is named only in `field`, bounded and with safe characters). A route that takes no body refuses one (`400 unexpected_body`). **Malformed ids:** a malformed id on an operator route, or on a route whose ids the caller owns outright, is `400 invalid_id`; on a route where the existence of another user's object must not be revealed (`/v1/approvals/:id`, `/v1/delegated/**/:id`, and the runs APIs `/v1/agent-runs/:id`, `/v1/tool-calls/:id`) it is the same `404 not_found` as a missing id. The registry (`admin/codes.rs`) is enforced in every build: a code that is unregistered or has another status is logged at error and answered `500 internal_error`.
5. **Strict input.** Unknown query parameters and unknown JSON fields are `400 unknown_parameter` / `400 unknown_field` (with `field`) on every route.
6. **Lists.** Every collection GET answers `{"items": [...], "next_cursor": string|null}` and accepts `limit` (1..500, default 100) and `cursor`. A report or snapshot is not a collection and does not use `items`. No list truncates silently. One stated exception: a filter computed at read time (`grantor_qualifies` on `/admin/access-grants`) scans a bounded number of batches per request, so its page may be shorter than `limit`, even empty, with a `next_cursor` positioned at the last row scanned; the client follows `next_cursor` until it is null.
7. **Filters.** `user=<username>` (unknown: `404`, field `user`; one leniency kept, as built: `subject.user` of a usage budget also accepts a user id), `channel_instance=<id>`, `status=`, `since=`/`until=` (RFC 3339, half-open). Calendar ranges are `from_date`/`to_date`.
8. **Objects.** A user reference is `{"id", "username", "integration"}` under `user` (or a role name such as `delegate`, `decided_by`). A resource's own id is `id`; its lifecycle is `status`; its creation time is `created_at`. Every key of a view is always present (`null` or `[]` when empty; selector documents echoed back, `SubjectWire` and `QuotaSubjectWire`, and the error envelope are exempt: they are documents the caller sends, not views; so are the registry documents, as built: the manifests of tools, capabilities and channel types, whose PUT answers what the GET answers and adds `warnings` only when there are some, the sandbox manifest, whose unset optional members are absent, and a volume class, whose unset `size_mib`, `storage_class`, `idle_days`, `claim` and `retain_seconds` are absent; and these stated exceptions: the activity event frames, whose `run_id`, `detail_dropped`, `arguments_json`, `rationale` and `result_text` appear only on the events that have them, and the approval sub-documents, `ApprovalDetail.arguments` (only a view that shows arguments has it) and the `ApprovalSource` and `ApprovalReason` variants (each carries the keys of its own kind)). The same resource has the same keys on every route, except that a restricted view omits the keys it withholds (the reference lists them per view; a restricted view is a different projection, never a skipped key). Operators never see the arguments or the output of a direct tool call: the operator views of such a run (`/admin/agent-runs*`, `/admin/tasks*`) name the `tool` and withhold the task text, the result, the attachments and the task description (enforced in `admin/agent_routes.rs` and `admin/task_routes.rs`); a view never renames or retypes a key. Runs carry `kind` and `terminal`. A derived boolean that a client would otherwise have to recompute (`active` on an access grant: in force now, by the rule of the delegated-access spec) is an allowed key next to `status`; it is read-only and never a filter's only spelling.
9. **Time.** Timestamps are RFC 3339 UTC with `Z` and millisecond precision, from one helper. Durations are integer seconds with the suffix `_secs`. Sizes are `_bytes`. Exceptions: the registry manifest documents (tool, capability, sandbox) keep their published field names (`timeout_seconds`, `deadline_seconds`, `work_mib`, `max_seconds`, `idle_seconds`); `size_mib` and `*_days` are operator-chosen units and keep their names; the model-facing `start_agent` argument is `deadline_seconds` while the API field is `deadline_secs`. `since` is inclusive and `until` exclusive, compared at the stored (microsecond) precision while responses show milliseconds, so a client paging by time uses cursors, never displayed timestamps.
10. **Streams.** SSE; every data event has `id:`; `Last-Event-ID` resumes, or yields `reset {"reason"}` followed by `snapshot`; the stream stays open after `reset`; `session_expired {}` precedes a server-initiated close; `: keepalive` every 15 s; a cap answers `429 too_many_streams` with `Retry-After`. One event vocabulary across the approvals, activity and run streams.
11. **Credentials.** `Authorization: Bearer` only; the listener sets and reads no cookie (a browser UI keeps the token in its own backend). A route that needs an interactive login answers `403 session_required`; a tool-scoped key outside its routes answers `403 key_scope`. `GET /v1/session` describes the caller (a tool-scoped key gets a restricted view: `permissions` and `is_operator` are omitted). (The key model stays `approvals` + `tools`; a `scopes` model is not built.)
12. **Evolution.** From the 0.1.0 tag on, within `/v1`: additions only; clients ignore unknown fields and enum values; a removal needs one release of deprecation, listed under "API" in the CHANGELOG. Before the tag (this programme) routes change without aliases. The statement is `docs/API-COMPATIBILITY.md` (built in cycle G). The reference is an OpenAPI document assembled from the existing `route_table()` (paths, methods, access class) plus request and response schemas declared next to each handler. Two tests keep it honest: every route in the table has schemas, and the route tests send their real requests and responses through a validator against those schemas, so a handler that drifts from its declared shape fails its own tests.

### Authentication

Log in with `POST /v1/session`, then send the returned token on every request as `Authorization: Bearer <token>`. `GET /v1/session` says who the
token (or key) is, until when it lives, what it may do and what this server supports.

### Prefixes: `/admin` and `/v1`

- **`/admin/*` is the operator surface.** Every `/admin/*` route needs an `admin:<resource>` grant. It may change between minor versions (changes are
  listed under "API" in the CHANGELOG).
- **`/v1/*` is the caller's own surface.** It serves the caller's own data, or data delegated to the caller, and never needs an `admin:*` grant
  (login, logout, `GET /v1/session`, the caller's own keys, password and audit, approvals, activity, runs, tool calls, usage, access grants, delegated
  reads). Only `/v1` is promised stable.
- Nothing user-facing lives outside `/v1`. The only unprefixed routes are the probes: `/healthz` on this listener (outside the access table), and `/readyz` and `/metrics` on other listeners ([Probes and metrics](#probes-and-metrics)).

`tests/admin_access_table.rs` pins the rule over the route table: every route is under `/admin/` or `/v1/` or is a listed probe, every `/admin/*`
route's access class is a grant on an `admin:*` resource, and no `/v1/*` route's access class is a grant. There is no exception today.

- **Session bearer token.** Obtained from `POST /v1/session` with a local username and password, or an OIDC `id_token`.
  A session lasts **one hour** from login (3600 s, fixed, not extended by use). Sessions are stored in the database
  (a digest of the token, never the token): a coordinator restart does not end them, and an expired or unknown token is a `401`. Log in again.
- **API keys.** Non-interactive clients use a long-lived, revocable API key instead of a session: send
  `Authorization: Bearer kcak_...`. A key authenticates as its owning user with exactly that user's grants, and stops
  working when it is revoked, expires, or its owner is disabled (all answered with the same `401`). Keys are created
  and managed by their user with the `/v1/api-keys` routes, and by an operator for any user with the `/admin/users/:username/api-keys` routes (see [API keys](#api-keys)); the plaintext is shown
  once, at creation. A key cannot create keys, and `DELETE /v1/session` does not apply to it. A key created with `"approvals": true` can also read and decide the owner's own tool-call approvals (see [User approvals](#user-approvals)) and list and turn off the owner's own capability notices (see [User notice grants](#user-notice-grants)). `kubeclaw-admin` takes a
  key with `--api-key` or `KUBECLAW_ADMIN_API_KEY`.
- A disabled user's sessions stop working at once, and re-enabling the user does not revive a session issued before.

### Authorization: grants and verbs

Each admin route has one of three access kinds (Public, Authenticated, Grant), declared in the access table and enforced before the handler runs:

- **Public**: `POST /v1/session` (login) only (and `GET /healthz`, which sits outside the admin checks). No credential.
- **Authenticated**: any valid credential, no grant. `DELETE /v1/session`, `GET /v1/session` and `GET /v1/audit` need nothing more. The handler-enforced routes add a rule the handler applies itself, after the credential is checked. `/v1/api-keys*` is the caller's own keys (creating needs a session); `POST /v1/password` needs a login session; the `/v1/approvals*` routes (see [User approvals](#user-approvals)) show a user only their own approvals; the `/v1/notice-grants*` routes (see [User notice grants](#user-notice-grants)) show a user only their own notice grants and need a session or an approvals key; the `/v1/activity*` routes (see [Activity](#activity)) show a user only their own activity; `GET /v1/access-grants` and `GET /v1/usage` (see [Delegated access](#delegated-access)) show a user only their own data, and the `/v1/delegated/*` routes need a login session and show only what the caller's active grants cover.
- **Grant**: every other route needs one `admin:<resource>` grant, stated in its section or in the intro of its group. `GET` routes need
the `read` verb on it; everything that changes state needs `admin`. A holder of `admin` on a resource also has `read`.
`admin:*` covers every resource. The canonical resources are `admin:access_grants`, `admin:agent_profiles`, `admin:agent_runs`, `admin:approvals`, `admin:audit`, `admin:capabilities`,
`admin:channel_instances`, `admin:channel_tokens`, `admin:channels`, `admin:conversations`, `admin:exports`, `admin:groups`, `admin:quota`, `admin:registration`, `admin:roles`,
`admin:sandboxes`, `admin:schedules`, `admin:secrets`, `admin:services`, `admin:tasks`, `admin:tool_output_rules`, `admin:tools`, `admin:turns`, `admin:usage`, `admin:users` and `admin:volumes`
(underscores, not hyphens). A role created with any other `admin:<x>` grant is refused with a `400`.

Mutations that grant access (roles, bindings, group membership, password and identity changes, capability service-token
mint and rotate, and setting or changing a capability's `workload`) also refuse an actor who would gain or confer more than they hold: `403` with code `escalation_refused`.

### Authorization order

The admin listener checks a request in this order: authentication (`401`), then, on a grant-gated route, the route's grant (`403`), then the request itself (path, query and body validation and size and media-type limits: `400`, `413`, `415`, `422`; then `404`, `409` from the handler). Consequences:

- On every route except `POST /v1/session` an unauthenticated request gets `401` even when its path parameter, query or body is malformed, too large or of an unsupported media type. This includes `/v1/approvals*`, the API-key routes (`/v1/api-keys*`, `/admin/users/:username/api-keys*`), `DELETE /v1/session`, `GET /v1/session`, `POST /v1/password` and `GET /v1/audit`. The one exception is `/v1/activity/*`, which answers `404 activity_disabled` before authentication while the activity feature is off (last bullet).
- On a grant-gated route an unauthorized caller gets `403` for the same malformed requests, and the refused request still writes its one `authz_audit` deny row.
- For an authenticated caller the order on `/v1/approvals*`, `/v1/api-keys*`, `/v1/activity/*` and the session routes is unchanged: the request's own validation, then the route's own rule.
- An API key's `last_used_at` is updated when the key authenticates, so also for a request then refused with `403`.
- `/v1/activity*` answers `404 activity_disabled` before any authentication while the feature is off.
- Because authentication and the grant check run before the request body is read, a request whose body arrives slowly can complete after its sender's session was revoked, the user was disabled or the grant was removed. The window is bounded by the admin listener's request timeout (30 s, not configurable).

### Errors

Every non-2xx answer of the admin listener is one JSON body, whichever route, layer or extractor produced it:

```json
{"code": "invalid_ttl", "message": "ttl_secs must be between 1 and 86400 inclusive, got 0",
 "field": "ttl_secs"}
```

`code` is a stable `snake_case` string for programs, with ONE HTTP status across the whole API (the table below is the registry); `message` is for people and never carries a value of the request. `field` names the request field, query parameter or path parameter the error is about, when one input is at fault. A `403` for a missing grant adds `required_permission` (`admin:<x>`) and `required_verb` (`read` or `admin`); `409 not_pending` adds `status`; `409 orphans_changed` adds `current`. `kubeclaw-admin` prints the `message` followed by the `code` in parentheses, and starts a `404` with `not found: `.

The envelope is guaranteed at the router, below the handlers, so a route cannot escape it: an unmatched path is `404 not_found`, a method the path does not take is `405 method_not_allowed` with an `Allow` header (answered before authentication), the 30 second whole-request timeout is `408 request_timeout`, a body over the 2 MiB limit is `413 body_too_large`, a panic or any other server failure is `500 internal_error` (the panic is logged with the method and route, its payload never sent), and every extractor rejection (a malformed path parameter, query or body) is a specific `400` below. A route that builds an error body of its own is replaced too: the status is kept and the code is the net-level one for it (`403 forbidden`, `409 unexpected_conflict`, `429 rate_limited`, `502 bad_gateway`, `503 service_unavailable`, `504 gateway_timeout`; any other `4xx` keeps its status with `invalid_request`), with `Allow` and `Retry-After` kept, and the route is logged at warn; no route produces these today. `/healthz` is `text/plain` `ok` on success, the envelope on a wrong method, and on `503` the envelope plus its own keys (below). Not covered: the blob listener's plain-text `408` for a stalled upload and the gateway listener's own `/healthz` and `/readyz` answers (see the programme spec, "Not built"). **The one exception is the `401` of a failed `POST /v1/session`: it has no body at all, so that "unknown user" and "wrong password" cannot be told apart** (a login the server cannot complete, or a malformed login body, is an ordinary envelope). Every other `401` is `{"code": "unauthorized", ...}`.

**Strict input.** On every route an unknown query parameter is `400 unknown_parameter` and an unknown JSON field `400 unknown_field`, each with `field` naming it (`limits.zzz` for a nested one); a repeated parameter is `400 duplicate_parameter`, a missing required one `400 missing_parameter` or `400 missing_field`, an unparsable one `400 invalid_<name>` (for example `invalid_limit`, `invalid_since`), a body that is not JSON `400 invalid_json`, a wrong type `400 invalid_body`, a missing or non-JSON content type `400 invalid_content_type`. A route that takes no query takes no parameter at all: a typo such as `?staus=pending` is an error, never an unfiltered list. A route that takes no body refuses one: `400 unexpected_body`. **Malformed ids.** A malformed id on an operator route, or on a route whose ids the caller owns outright, is `400 invalid_<parameter>` naming that parameter (`invalid_id`, `invalid_turn_id`); on a route where the existence of another user's object must not be revealed (`/v1/approvals/:id*`, `/v1/delegated/**/:id`, `/v1/agent-runs/:id*`, `/v1/tool-calls/:id*`) it is the same `404 not_found` as a missing id. Authentication and the route's grant come first: an unauthenticated request is `401` and an unauthorized one `403` whatever its input.

**Open values.** Strictness applies to the fields of a request. Where a field is by design an open value, what is inside it is the callee's own: `arguments` of `POST /v1/tool-calls` (the tool's arguments), `args_json_schema` and `resources` of a tool manifest, `exec.paths` of an exec tool, `hook_config` and `tools.pins` / `tools.descriptions` of a capability manifest, `config` of a channel instance. Everything else in a body is closed, a sandbox's `commands` included (an unknown member is `400 unknown_field` with `field` `commands.<name>`). A test injects an unknown key at every object level of every body route except these.

**`Retry-After`.** Every `429` and every retryable `503` carries `Retry-After` (whole seconds): `login_throttled` (the remaining backoff), `too_many_streams`, `too_many_waiters`, `too_many_runs`, `quota_exceeded` (the seconds until the bucket yields one token, at most a day), `capacity_reached`, `export_limit`, `start_busy`, `agent_run_api_unavailable`, `owner_unavailable`, `kubernetes_unavailable` and `secret_store_unavailable`. The `503`s that retrying cannot cure carry none: `volumes_unavailable` (this coordinator has no PVC access), `unavailable` (token renewal is not enabled on the listener) and `not_healthy` (a dead loop does not heal: the pod is restarted).

The wrong-method and unknown-path answers, `408` and `413` are listed with the other codes. A body that is not valid JSON, lacks `Content-Type: application/json`, or has a mistyped or missing required field is a `400`.

### Error codes

Every code the admin listener answers, with its one status, its default `Retry-After` and its meaning. Codes built from an input name (`invalid_<parameter>`, `cannot_<action>_self`) are registered one by one; a test derives the names from the route table, the query structs and the user actions and fails listing any that is missing. The route-by-route triggers of the `409`s are in [409 conflict codes](#409-conflict-codes). The table is generated from `crates/coordinator/src/admin/codes.rs` and pinned against it by a test.

| `code` | Status | `Retry-After` | Meaning |
| --- | --- | --- | --- |
| `api_key_unsupported_user` | 400 | - | API keys are not available for this kind of user |
| `conflicting_parameters` | 400 | - | two query parameters exclude each other |
| `delegate_is_integration` | 400 | - | an integration user cannot be a delegate |
| `duplicate_parameter` | 400 | - | a query parameter given more than once |
| `empty_reason` | 400 | - | a grant needs a reason |
| `expiry_in_past` | 400 | - | the grant expiry is not in the future |
| `expiry_too_long` | 400 | - | the grant lasts longer than this install allows |
| `grantor_is_delegate` | 400 | - | an operator cannot grant themselves access to another user's data |
| `group_policy_not_applicable` | 400 | - | the channel type has no group policy |
| `invalid_active` | 400 | - | the `active` filter is not a boolean |
| `invalid_all` | 400 | - | the `all` parameter of a report is not a boolean |
| `invalid_after_id` | 400 | - | `after_id` is not a valid audit id |
| `invalid_agent_profile` | 400 | - | the agent profile does not validate |
| `invalid_approvals` | 400 | - | `approvals` is not a boolean |
| `invalid_arguments` | 400 | - | `arguments` does not validate for the tool |
| `invalid_attachments` | 400 | - | `attachments` is not valid |
| `invalid_bound_task` | 400 | - | `bound_task` is not valid |
| `invalid_auth` | 400 | - | the service auth position is not valid |
| `invalid_body` | 400 | - | the body has a field of the wrong type, or does not match the expected shape |
| `invalid_capacity` | 400 | - | the quota capacity is not valid |
| `invalid_channel_instance` | 400 | - | the channel instance does not validate |
| `invalid_content_type` | 400 | - | the body needs `Content-Type: application/json` |
| `invalid_capability` | 400 | - | the capability filter or path segment is not a capability name |
| `invalid_conversation` | 400 | - | the conversation filter is not valid |
| `invalid_cursor` | 400 | - | the cursor is not one this server issued for this list |
| `invalid_date` | 400 | - | a date is not `YYYY-MM-DD` |
| `invalid_days` | 400 | - | `days` is outside its range |
| `invalid_deadline_secs` | 400 | - | `deadline_secs` is outside its range |
| `invalid_decision` | 400 | - | the decision is not `approve` or `deny` |
| `invalid_entries` | 400 | - | the channel token entries are not valid |
| `invalid_expiry` | 400 | - | the expiry is not valid |
| `invalid_external_ref` | 400 | - | the external reference is not valid |
| `invalid_grantor_qualifies` | 400 | - | the `grantor_qualifies` filter is not a boolean |
| `invalid_group_by` | 400 | - | an unknown `group_by` |
| `invalid_group_name` | 400 | - | the group name does not match the naming rules |
| `invalid_id` | 400 | - | an id is not a UUID |
| `invalid_idempotency_key` | 400 | - | the `Idempotency-Key` header is not valid |
| `invalid_identity` | 400 | - | the identity does not validate |
| `invalid_include_cancelled` | 400 | - | `include_cancelled` is not a boolean |
| `invalid_json` | 400 | - | the body is not valid JSON |
| `invalid_kind` | 400 | - | an unknown secret or quota kind |
| `invalid_limit` | 400 | - | `limit` is outside its range |
| `invalid_manifest` | 400 | - | the manifest does not validate |
| `invalid_max_iterations` | 400 | - | `max_iterations` is not an integer from 1 to 100 or is above the profile's limit |
| `invalid_metric` | 400 | - | an unknown budget metric |
| `invalid_name` | 400 | - | a name does not match the naming rules |
| `invalid_needs_relink` | 400 | - | the `needs_relink` filter is not a boolean |
| `invalid_oidc` | 400 | - | the `oidc` override does not validate |
| `invalid_operator` | 400 | - | the `operator` filter is not a boolean |
| `invalid_password` | 400 | - | the password is shorter than 12 characters or longer than 1024 bytes |
| `password_unchanged` | 400 | - | the new password equals the current one |
| `invalid_period` | 400 | - | an unknown budget period |
| `invalid_permission` | 400 | - | a permission of the role does not validate |
| `invalid_principal` | 400 | - | the principal is not valid |
| `invalid_profile` | 400 | - | `profile` is not valid |
| `invalid_query` | 400 | - | the query string is not valid |
| `invalid_range` | 400 | - | the range starts after it ends |
| `invalid_reason` | 400 | - | an unknown egress reason |
| `invalid_refill` | 400 | - | the quota refill rate is not valid |
| `invalid_request` | 400 | - | the request is malformed |
| `invalid_resource` | 400 | - | an unknown admin resource |
| `invalid_role_name` | 400 | - | the role name is not valid |
| `invalid_rule` | 400 | - | the tool output rule does not validate |
| `invalid_run` | 400 | - | `run` is not an id |
| `invalid_sandbox` | 400 | - | the sandbox does not validate |
| `invalid_secret_mode` | 400 | - | exactly one of `secret` and `per_user` is required |
| `invalid_since` | 400 | - | `since` is not an RFC 3339 timestamp |
| `invalid_source` | 400 | - | an unknown usage, egress event or task source |
| `invalid_status` | 400 | - | an unknown status |
| `invalid_subject` | 400 | - | the subject names none or both of its alternatives, or does not exist as written |
| `invalid_subject_kind` | 400 | - | the subject kind is not `user` or `group` |
| `invalid_task` | 400 | - | `task` is not valid |
| `invalid_tool` | 400 | - | `tool` is not valid |
| `invalid_tools` | 400 | - | the tool scope is not valid |
| `invalid_ttl` | 400 | - | the TTL is outside its range |
| `invalid_turn_id` | 400 | - | the turn id is not a UUID |
| `invalid_unowned` | 400 | - | the `unowned` filter is not a boolean |
| `invalid_until` | 400 | - | `until` is not an RFC 3339 timestamp |
| `invalid_url` | 400 | - | the service URL is not valid |
| `invalid_username` | 400 | - | the username does not match the naming rules |
| `invalid_value` | 400 | - | the secret value is not valid |
| `invalid_verb` | 400 | - | an unknown permission verb |
| `invalid_verdict` | 400 | - | an unknown verdict |
| `invalid_volume` | 400 | - | the volume class does not validate |
| `invalid_wait` | 400 | - | `wait` is not an integer from 0 to 25 |
| `mandatory_guard_user_credentials` | 400 | - | a mandatory guard hook cannot use user credentials |
| `missing_field` | 400 | - | a required body field is absent |
| `missing_parameter` | 400 | - | a required query parameter is absent |
| `name_mismatch` | 400 | - | the URL name differs from the name in the body |
| `no_allowed_entries` | 400 | - | the channel token has no allowed entries |
| `no_scopes` | 400 | - | a grant needs at least one scope |
| `range_too_long` | 400 | - | the date range is longer than 400 days |
| `same_user` | 400 | - | the delegate and the target are the same user |
| `service_principal_refused` | 400 | - | a service principal cannot be used here |
| `unexpected_body` | 400 | - | the route takes no request body and one was sent |
| `unknown_admin_resource` | 400 | - | a grant names an admin resource that does not exist |
| `unknown_channel_type` | 400 | - | the channel type is not registered |
| `unknown_field` | 400 | - | a body field the route does not take (`field` names it) |
| `unknown_parameter` | 400 | - | a query parameter the route does not take (`field` names it) |
| `unknown_role` | 400 | - | the named role does not exist |
| `unknown_scope` | 400 | - | an unknown delegation scope |
| `unknown_secret` | 400 | - | the named secret does not exist |
| `unknown_workload` | 400 | - | the workload is not a declared capability workload |
| `verification_required` | 400 | - | the channel type needs `verification_credential` and `verification_namespace` |
| `verifier_not_configured` | 400 | - | the channel needs an install-wide verifier this coordinator does not have |
| `unauthorized` | 401 | - | missing, unknown, expired or revoked credentials |
| `agent_not_available` | 403 | - | the agent profile is not available to the caller |
| `api_key_cannot_mint` | 403 | - | an API key cannot create API keys |
| `api_not_permitted` | 403 | - | the caller lacks `invoke api:agent_runs` or `invoke api:tool_calls` |
| `approval_owner_interactive_only` | 403 | - | the approval can only be decided by its owner in their own session (a channel session or the approval UI session), not by an API key, an operator or a delegate |
| `approvals_key_required` | 403 | - | the route needs an API key with the approvals flag (`/v1/approvals*` and `/v1/notice-grants*`) |
| `approvals_key_self_only` | 403 | - | an approvals key may only be created for its own user |
| `escalation_refused` | 403 | - | the change would give or confer more than the caller holds |
| `forbidden` | 403 | - | the caller lacks the grant (`required_permission`, `required_verb`) |
| `key_scope` | 403 | - | a tool-call key used outside `/v1/tool-calls`, or for a tool it does not name |
| `scope_not_held` | 403 | - | the grantor does not hold a scope it grants |
| `session_required` | 403 | - | the route needs an interactive login, not an API key |
| `wrong_password` | 403 | - | the current password given to `POST /v1/password` is not correct (counted by the login throttle) |
| `tool_grant_required` | 403 | - | the delegate lacks a grant the approval needs |
| `tool_not_available` | 403 | - | the tool is not available to the caller |
| `task_not_permitted` | 403 | - | the caller may not bind a tool call to that capability's tasks (`invoke task_call:<capability>`, and an integration user for another user's task) |
| `activity_disabled` | 404 | - | the activity feature is off |
| `agent_run_api_disabled` | 404 | - | the agent runs API is off |
| `not_found` | 404 | - | no such resource or route |
| `method_not_allowed` | 405 | - | the route does not take this method (`Allow` lists the methods) |
| `request_timeout` | 408 | - | the request did not complete within the 30 second limit |
| `already_linked` | 409 | - | the identity is already linked |
| `anonymous_binding_refused` | 409 | - | the anonymous principal cannot be bound to a role |
| `anonymous_principal_protected` | 409 | - | the built-in anonymous principal cannot be changed this way |
| `api_key_name_taken` | 409 | - | the user already has a key with that name |
| `arguments_mismatch` | 409 | - | `arguments_sha256` does not match the pending arguments |
| `backend_cannot_store_keys` | 409 | - | the secret backend cannot store service keys |
| `backend_read_only` | 409 | - | the secret backend is read only |
| `binding_exists` | 409 | - | the binding exists |
| `cannot_approve_self` | 409 | - | the caller is the target of `approve` and may not approve their own account |
| `cannot_disable_self` | 409 | - | the caller is the target of `disable` and may not disable their own account |
| `cannot_enable_self` | 409 | - | the caller is the target of `enable` and may not enable their own account |
| `cannot_erase_self` | 409 | - | the caller is the target of `erase` and may not erase their own account |
| `capability_has_workload` | 409 | - | the capability declares `workload`: its token comes from the exchange |
| `conversation_already_owned` | 409 | - | the conversation already has an owner |
| `conversation_busy` | 409 | - | the conversation's turn slot could not be taken in time |
| `delegate_unavailable` | 409 | - | the delegate is disabled, erased or pending |
| `external_name` | 409 | - | the name is an external pointer |
| `foreground_run` | 409 | - | the run belongs to its turn: cancel the turn instead |
| `grant_exists` | 409 | - | an identical grant exists |
| `group_bound_by_roles` | 409 | - | a role is still bound to the group |
| `group_exists` | 409 | - | the group exists |
| `group_member_managed_by_idp` | 409 | - | the membership is written by identity-provider sync |
| `group_superuser_refused` | 409 | - | a group-bound role cannot hold `admin:*` |
| `hold_changed` | 409 | - | a newer restore marker replaced the hold |
| `idempotency_key_used` | 409 | - | the idempotency key belongs to another request |
| `in_use` | 409 | - | something still refers to the resource |
| `invalid_service_state` | 409 | - | the service is not in a state the action applies to |
| `last_admin_lockout` | 409 | - | it would remove the last active holder of `admin:*` |
| `limit_reached` | 409 | - | the maximum number of agent profiles exists |
| `managed_name` | 409 | - | the name is a managed secret |
| `no_hold` | 409 | - | no restore hold is on |
| `not_pending` | 409 | - | the approval is no longer pending |
| `oidc_override_changed` | 409 | - | the channel instance's OIDC override changed while this request was processed; read it again and retry |
| `orphans_changed` | 409 | - | the orphan set differs from the expected one |
| `protected_role` | 409 | - | the role is protected |
| `raced_with_service` | 409 | - | a service claimed the secret meanwhile |
| `request_in_progress` | 409 | - | a start with the same key is still in progress |
| `reserved_channel` | 409 | - | the channel type is reserved |
| `role_in_use` | 409 | - | a channel instance names the role as its ceiling |
| `run_not_terminal` | 409 | - | the run has not finished |
| `secret_referenced` | 409 | - | something still refers to the secret |
| `service_name_taken` | 409 | - | a service or credential with that name exists |
| `service_principal_disabled` | 409 | - | the capability's service principal is disabled |
| `target_unavailable` | 409 | - | the target is disabled, erased or pending |
| `too_many_rules` | 409 | - | the rule set is full |
| `type_immutable` | 409 | - | the type of an existing channel instance cannot change |
| `unexpected_conflict` | 409 | - | a layer answered 409 without a code of its own |
| `user_erased` | 409 | - | an erased user stays a disabled tombstone |
| `user_not_disabled` | 409 | - | the user is not disabled |
| `user_not_pending` | 409 | - | the user is not pending |
| `no_local_password` | 409 | - | the account has no local password to change (OIDC, service or anonymous principal) |
| `password_changed` | 409 | - | the password was changed while `POST /v1/password` was verifying the current one |
| `user_pending` | 409 | - | the user is pending approval |
| `username_taken` | 409 | - | the username exists (an erased user's tombstone keeps its name taken) |
| `verification_credential_in_use` | 409 | - | the verification credential is bound to another instance |
| `volume_has_instances` | 409 | - | instance rows still exist |
| `volume_immutable` | 409 | - | an immutable field changes while instances exist |
| `volume_in_use` | 409 | - | a manifest names the volume class |
| `workload_taken` | 409 | - | the workload `(namespace, service_account)` is declared by another capability |
| `body_too_large` | 413 | - | the request body is over the 2 MiB limit |
| `unsupported_media_type` | 415 | - | the request body has a media type the route does not read |
| `not_owner` | 421 | - | active mode only: the request names another coordinator instance than this one in the header a coordinator adds when it forwards a call (`x-kubeclaw-forward-to`; only on the three forwarded admin routes `GET /v1/activity/turns/:turn_id`, `GET /v1/activity/events` and `GET /v1/delegated/activity/events`, answered before authentication); a forwarded call that reached the wrong address |
| `erase_not_allowed` | 422 | - | the user may not be erased |
| `invalid_registration_policy` | 422 | - | the registration policy does not validate |
| `owner_not_allowed` | 422 | - | the user may not own the conversation |
| `unpriced_models` | 422 | - | the budget names models without a price |
| `capacity_reached` | 429 | 10 s | the deployment's capacity for runs is reached |
| `export_limit` | 429 | 5 s | the audit export cap is reached |
| `login_throttled` | 429 | 1 s | too many failed logins for this user or address |
| `quota_exceeded` | 429 | 60 s | a usage quota is exhausted |
| `rate_limited` | 429 | 5 s | a layer answered 429 without a code of its own |
| `too_many_runs` | 429 | 5 s | the caller has too many active runs |
| `too_many_streams` | 429 | 5 s | the stream cap of the process or the caller is reached |
| `too_many_waiters` | 429 | 1 s | the long-poll cap is reached |
| `internal_error` | 500 | - | server side failure; the cause is in the coordinator log |
| `metadata_not_recorded` | 500 | - | the secret was stored but its metadata could not be recorded |
| `not_supported` | 501 | - | the policy engine of this installation cannot answer a dry run (`POST /admin/authz/check`, effective permissions on a channel) |
| `admin_oidc_disabled` | 501 | - | admin OIDC login is not enabled |
| `bad_gateway` | 502 | - | an upstream service answered badly (net-level; no route produces it today) |
| `broker_refused` | 502 | - | the secret broker refused the write |
| `agent_run_api_unavailable` | 503 | 5 s | the `kubeclaw-api` instance is missing |
| `kubernetes_unavailable` | 503 | 5 s | the PVC listing failed |
| `owner_unavailable` | 503 | 2 s | active mode only: the coordinator that runs the turn could not be reached (`GET /v1/activity/turns/:turn_id`, `GET /v1/activity/events?turn=`, `GET /v1/delegated/activity/events?turn=`) |
| `not_healthy` | 503 | - | `GET /healthz`: a background loop of the coordinator has ended (`loops` names them); the kubelet restarts the pod |
| `secret_store_unavailable` | 503 | 5 s | the secret store cannot be reached |
| `service_unavailable` | 503 | 5 s | a layer answered 503 without a code of its own |
| `start_busy` | 503 | 2 s | every start slot stayed taken for the whole budget; also, on the volume instance erase routes, a volume erase raced a warm pod start; retry |
| `unavailable` | 503 | - | the feature is not enabled on this listener |
| `volumes_unavailable` | 503 | - | this coordinator cannot list or delete PVCs (no RBAC component) |
| `gateway_timeout` | 504 | - | an upstream service did not answer in time (net-level; no route produces it today) |

### 409 conflict codes

Every `409` the admin listener can answer, by `code`; every one is specific (there is no generic `conflict`). `kubeclaw-admin` prints the code in
parentheses after the message.

| `code` | Routes | Trigger |
| --- | --- | --- |
| `unexpected_conflict` | none (the net under the handlers) | a layer or a route answered `409` without a code of its own; no route produces it today |
| `username_taken` | `POST /admin/users` | the username exists (an erased user's tombstone keeps its name taken) |
| `anonymous_principal_protected` | `POST /admin/users/:username/password` | the target is the built-in anonymous principal |
| `last_admin_lockout` | `POST /admin/users/:username/disable`, `DELETE /admin/bindings/:role/:subject_kind/:subject` | it would disable the last active user holding `admin:*`, or remove the last direct user binding to `admin` |
| `group_exists` | `POST /admin/groups` | the group exists |
| `group_bound_by_roles` | `DELETE /admin/groups/:name` | a role is still bound to the group (the message names the roles) |
| `group_member_managed_by_idp` | `DELETE /admin/groups/:name/members/:username` | the only membership row was written by identity-provider sync |
| `group_superuser_refused` | `PUT /admin/roles/:name`, `POST /admin/bindings` | the change would give a group-bound role the `admin:*` grant |
| `anonymous_binding_refused` | `POST /admin/bindings` | the subject is the anonymous principal |
| `invalid_service_state` | `POST /admin/services/:id/approve`, `/reject`, `/disable` | the service is not in a state the action applies to (`cannot <action>: the service is <status>`) |
| `service_name_taken` | `POST /admin/services` | a service or a catalog credential with that name exists (operator or user service) |
| `workload_taken` | `PUT /admin/registry/capabilities/:name` | the `workload` `(namespace, service_account)` is already declared by another capability |
| `capability_has_workload` | `POST /admin/registry/capabilities/:name/service-token`, `/rotate` | the capability declares `workload` (its token comes from the exchange) |
| `service_principal_disabled` | `POST /admin/registry/capabilities/:name/service-token`, `/rotate` | the service principal is disabled (enable it first) |
| `type_immutable` | `PUT /admin/channel-instances/:id` | the instance exists with a different `type` (a type cannot change) |
| `verification_credential_in_use` | `PUT /admin/channel-instances/:id` | `verification_credential` is already bound to another instance |
| `oidc_override_changed` | `PUT`, `DELETE /admin/channel-instances/:id` | the instance's stored `oidc` override changed between the `admin:roles` check and the write (`the channel instance's OIDC override changed while this request was processed; read it again and retry`) |
| `cannot_approve_self`, `cannot_disable_self`, `cannot_enable_self`, `cannot_erase_self` | `POST /admin/users/:username/approve`, `/disable`, `/enable`, `/erase` | the caller is the target |
| `user_not_pending` | `POST /admin/users/:username/approve` | the user is not pending |
| `no_local_password` | `POST /v1/password` | the account has no local password to change |
| `password_changed` | `POST /v1/password` | the password was changed (by the user in another request, or by an operator reset) after this request read it; nothing was written, log in again and retry |
| `user_pending` | `POST /admin/users/:username/enable`, `POST /admin/users/:username/api-keys`, `POST /v1/api-keys` | the user is pending approval (approve or reject it first) |
| `user_erased` | `POST /admin/users/:username/enable` | an erased user stays a disabled tombstone |
| `user_not_disabled` | `POST /admin/users/:username/erase` | the user is not disabled (also when it was re-enabled during the erase) |
| `conversation_busy` | `DELETE /admin/conversations/:id`, `DELETE /v1/agent-runs/:id`, `DELETE /v1/tool-calls/:id`, `POST /admin/users/:username/erase` | the conversation's turn slot could not be taken in time; retry |
| `conversation_already_owned` | `PUT /admin/conversations/:id/owner` | the conversation already has an owner |
| `api_key_name_taken` | `POST /admin/users/:username/api-keys`, `POST /v1/api-keys` | the user already has a key with that name |
| `already_linked` | `POST /admin/identities` | the identity is already linked |
| `binding_exists` | `POST /admin/bindings` | the binding exists |
| `protected_role` | `PUT /admin/roles/:name`, `DELETE /admin/roles/:name` | the role is `admin` or `schedule-invoke-*`; `DELETE` also refuses `unverified-ceiling` and `attested-ceiling` (binding or unbinding a protected role is `protected_role` too) |
| `role_in_use` | `DELETE /admin/roles/:name` | a channel instance names the role as its `ceiling_role` |
| `in_use` | `DELETE /admin/registry/channels/:name`, `DELETE /admin/channel-instances/:id` | an instance of the type exists; a schedule still targets the instance |
| `not_pending` | `POST /v1/approvals/:id/decision`, `POST /admin/approvals/:id/deny` | the approval is no longer pending (body adds `status`) |
| `arguments_mismatch` | `POST /v1/approvals/:id/decision` | `arguments_sha256` does not match (`field` `arguments_sha256`) |
| `limit_reached` | `PUT /admin/agent-profiles/:name` | a 21st profile |
| `too_many_rules` | `PUT /admin/tool-output-rules/:name` | the rule set is full (disabled rules count) |
| `volume_immutable` | `PUT /admin/volumes/:name` | an immutable field changes while instances exist (`field` names it) |
| `volume_in_use` | `DELETE /admin/volumes/:name` | a tool or sandbox manifest names the class |
| `volume_has_instances` | `DELETE /admin/volumes/:name` | instance rows still exist |
| `no_hold` | `POST /admin/volume-orphans/release` | no restore hold is on (nothing was ever held, or the newest hold is already released) |
| `orphans_changed` | `POST /admin/volume-orphans/release` | `expected_orphans` differs from the number of orphan PVCs listed now, or `expected_names_sha256` is given and differs from the hash of the names listed now (the body carries `current`) |
| `foreground_run` | `POST /admin/agent-runs/:id/cancel` | the run is a foreground run (it has no task); the body carries `turn_id`: `POST /admin/turns/:turn_id/cancel` |
| `hold_changed` | `POST /admin/volume-orphans/release` | a newer restore marker replaced the hold the release read; list the orphans again |
| `external_name` | `PUT /admin/secrets/:name` | the name is an external pointer (also when it became one during the write) |
| `managed_name` | `POST /admin/secrets` | the name is a managed secret |
| `backend_read_only` | `PUT /admin/secrets/:name`, `DELETE /admin/secrets/:name` | the secret backend is the read-only `file` backend |
| `backend_cannot_store_keys` | `POST /admin/services` | the `file` secret backend cannot store service keys |
| `secret_referenced` | `DELETE /admin/secrets/:name` | a service references the secret (the message lists the service ids) |
| `raced_with_service` | `DELETE /admin/secrets/:name` | a service began using the secret while its backend value was deleted: the value is gone and must be set again |
| `reserved_channel` | `PUT /admin/registry/channels/api`, `DELETE /admin/registry/channels/api`, `PUT /admin/channel-instances/:id`, `POST /admin/channel-instances/kubeclaw-api/credential`, `POST /admin/channel-tokens` | the channel type `api` and the instance `kubeclaw-api` belong to the agent runs API: the type cannot be written or deleted, no other instance of type `api` can exist and `kubeclaw-api` cannot be created by hand or given another type (editing the existing instance with `"type": "api"` is allowed), and no credential or channel token can be issued for them |
| `idempotency_key_used` | `POST /v1/agent-runs`, `POST /v1/tool-calls` | the key's run no longer exists (deleted, erased, retention), or another start of the same key won the race for it; use a new key |
| `request_in_progress` | `POST /v1/agent-runs`, `POST /v1/tool-calls` | another start of the same user was still running after 10 seconds, so this start waited out its budget behind it (the message names no `Idempotency-Key`), or a concurrent start with the same `Idempotency-Key` has not made its run visible yet; retry |
| `delegate_unavailable`, `target_unavailable` | `POST /admin/access-grants` | the delegate or the target is disabled, erased, the anonymous principal or a service principal (`field` `delegate` or `target`) |
| `grant_exists` | `POST /admin/access-grants` | an active grant for the delegate and target exists (revoke it first; scopes change by revoke plus create) |
| `run_not_terminal` | `DELETE /v1/agent-runs/:id`, `DELETE /v1/tool-calls/:id` | the run or tool call has not ended; cancel it first |

### Pagination

Every list answers `{"items": [...], "next_cursor": <string|null>}` and takes `limit` (default 100, 1 to 500) and
`cursor`. `next_cursor` is `null` on the last page; otherwise pass it back as `cursor` with the same filters. The
cursor is opaque (keyset position, never an offset). A `limit` outside 1..=500 is a `400` naming `limit`; a cursor the
server did not issue is a `400` naming `cursor`.

Not every `GET` is a collection. These answer one object or a computed report and never use `items`: `GET /v1/session`,
`GET /admin/registration`, `GET /admin/users/:username`, `GET /admin/users/:username/effective-permissions`, `GET /admin/usage`, `GET /v1/usage`, `GET /v1/delegated/usage`,
`GET /admin/volume-orphans`, `GET /admin/retention/conversations/preview` and `GET /admin/registry/capabilities/:name/tools`.
`GET /admin/audit/authz/export` is a stream (NDJSON, oldest first, one audit row per line, resumed with `after_id`), not a
collection. The event streams are SSE. `GET /v1/activity/turns` and `GET /v1/delegated/activity/turns` page over the live
entries of the coordinator's memory (a snapshot, keyset on live first, then newest first, then turn id) and carry the hub's
`epoch` next to `items` and `next_cursor`; `GET /admin/turns` pages over the live turns as a whole list: in single mode from memory, keyed on the enqueue time then the turn id; in active mode from the unfinished `turn` rows, keyed on `queue_seq` (admission order) then the turn id, the same on every coordinator. A cursor does not carry across a change of mode. A list computed in
memory or from a small configuration table pages by its unique name or id exactly as the others do: nothing is cut off.

### Time and durations

Every timestamp of every admin-listener response is RFC 3339 in UTC with a `Z` suffix and exactly millisecond precision,
`2026-12-06T09:30:00.123Z`: in JSON bodies, in the frames of the approvals and activity streams, and in the NDJSON audit
export. A request that carries an instant (`since`, `until`, `expires_at`) accepts any RFC 3339 offset and any precision.
Calendar days are not instants: they are `YYYY-MM-DD` (UTC). Timestamps inside values that belong to somebody else (a tool's
arguments or result, a task's text, a manifest, a stored `config`) are never rewritten. A duration is an integer number of
seconds in a key ending `_secs` (`ttl_secs`, `deadline_secs`, `timeout_secs`, `age_secs`, `expires_in_secs`); a size ends `_bytes`
(`size_mib` of a volume class and the `*_days` of retention settings are operator-chosen units and keep their names).
The registry manifests of tools, sandboxes, capabilities and channels are documents authored against the published schemas
(`crates/proto/schemas/`) and keep their own key names (`timeout_seconds`, `background.deadline_seconds`).

Exceptions to these units: the registry manifest documents (tool, capability, sandbox) keep their published field names (`timeout_seconds`, `deadline_seconds`, `work_mib`, `max_seconds`, `idle_seconds`); `size_mib` and `*_days` are operator-chosen units and keep their names. The model-facing `start_agent` argument is `deadline_seconds`; the API field is `deadline_secs`. `since` is inclusive and `until` exclusive, compared at the stored (microsecond) precision while responses show milliseconds: a client paging by time uses cursors, not displayed timestamps. Action routes answer a report, not the resource: `POST .../erase`, `POST /admin/volume-orphans/release`, `POST /admin/identity-relinks/clear`; `POST /admin/secrets` is a named upsert; a cancel of an ended turn is `404` (turns are live objects); `DELETE /admin/volumes/:name/instances` answers `204` while the erasure completes asynchronously (list the instances with `status=erasing` for the count). Every key of a view is present: `warnings` is `[]` and `ceiling`, `credential`, `api_key` are `null` when empty (exempt: selector documents echoed back, `SubjectWire` and `QuotaSubjectWire`; the error envelope; and the registry documents: the manifests of tools, capabilities and channel types, whose PUT answers what the GET answers and adds `warnings` only when there are some, the sandbox manifest, whose unset optional members are absent, and a volume class, whose unset `size_mib`, `storage_class`, `idle_days`, `claim` and `retain_seconds` are absent). Body fields: `POST /admin/identity-relinks/clear` takes `channel_instance` (CLI `--channel-instance`); a service view names `origin_channel_instance`.

### Filters, identifiers and mutations

- One vocabulary on every route: `user=<username>`, `channel_instance=<id>`, `status=<lifecycle value>`, `since=`/`until=`
  (RFC 3339, half-open `[since, until)`) for instants and `from_date=`/`to_date=` (`YYYY-MM-DD`, both inclusive) for calendar
  ranges. `principal`, `owner`, `instance`, `state`, `from`, `to` and `created_after` are not parameters of any route
  (`400 unknown_parameter`).
- Per-user filters are `user=<username>`; an unknown username is a `404` naming `user`, on every route that takes one.
- A user in any role of an object is one reference, `{"id", "username", "integration"}`, under a role key (`user`, `decided_by`, `granted_by`, `delegate`, `target`, `created_by`, `cancelled_by`, `updated_by`). No reference is `null`; a user whose row cannot be read is `{"id": <id>, "username": null, "integration": false}` (the same rule on every route). The user resource itself (`/admin/users*`) carries its own `id` and `username`. A resource's own id is `id`, its lifecycle is `status`, its creation time `created_at`. Write routes take the username (the one exception: `subject.user` of a usage budget also accepts a user id, see [Usage and budgets](#usage-and-budgets)).
- Every resource has an item URL with `GET`. `DELETE` never takes a body.
- Mutations return the resource they changed, with the exceptions listed under convention 3 above. **Verbs (convention 3):** `PUT /x/:name` is an idempotent full replace, `201` when it creates and `200` when it replaces; `POST /x` creates with a server id and answers `201` with the resource (a run start answers `202`: the run finishes later, see `Location`; a minted credential, `POST /admin/channel-tokens` and `POST .../service-token`, is `201`); `POST /x/:id/<action>` is a state transition and answers the resource, `200` (`202` when it completes later); cancel is always `POST .../cancel`. `DELETE` removes or revokes and answers `204`, and repeating it answers `204` again: a thing that is gone and a thing that never existed cannot be told apart where nothing is kept, so both are `204`. A `DELETE` of something that does not exist is `204` as well (a hard-deleted row cannot be told from one that never existed) and is logged at `info` with the route template and the name or id, never audited, so a typo is visible to operators. `404` stays only where the row is kept after the delete and an unknown id can be told (an API key, an access grant: an id that never existed is `404`) and where the parent is missing (`DELETE /admin/volumes/:name/instances` of an unknown class). One stated exception: a repeated `DELETE /v1/session` is `401`, because the credential that would authenticate it is gone.

### Machine-readable reference

`GET /v1/openapi.json` serves, and `docs/openapi.json` stores, an OpenAPI 3.1 document: every route of the access table with its path, method, request and response schemas (JSON Schema 2020-12; shared objects are `components.schemas`, a restricted view of an object is its own component), query parameters, the error codes it can answer (from the registry above) and `security` (one bearer scheme; a session token or an API key). Two extensions say what OpenAPI cannot: `x-kubeclaw-access` is the access class of the operation (`public`, `authenticated`, or `<verb> <admin:resource>` for the grant the route needs) and `x-kubeclaw-stability` is `stable` for `/v1` (additions only, see the compatibility rule) and `may-change` for `/admin` and the probes. Streams are `text/event-stream` responses whose frames (event name and payload schema) are listed under `x-kubeclaw-events`. The document is generated, not written: `tests/docs_openapi.rs` fails when `docs/openapi.json` differs from the code (regenerate with `cargo test -p kubeclaw-coordinator --test docs_openapi regenerate -- --ignored`), and the traffic of the coordinator's route tests is validated against it (`admin/openapi/check.rs`), so a handler that drifts from its declared shape fails its own test. What is validated: the response bodies by status (the success schema, or the error envelope with a registered `code` of that status that is generic or listed by the route), the SSE frames (event name, `id`, payload) and the NDJSON lines; for an accepted (2xx) request the request body and the query parameter NAMES. What is not: parameter values, requests refused before routing (an unknown path, a refused credential), the cluster e2e suite, and any operation no route test drives (`scripts/openapi-coverage.sh` lists the operations that never saw a validated success; `crates/coordinator/tests/openapi_uncovered.txt` names the ones that legitimately have none and why). The document covers every route of the access table (`tests/openapi.rs` fails when a route has no declaration), with no exceptions: an operation lists its request body, each success status, and the error codes it can answer. The registry manifests (tools, sandboxes, capabilities, channel types and channel instances) are the published JSON Schemas of `crates/proto/schemas/` as request bodies, and the same structure without their value limits as responses (a manifest stored under an older, looser rule is still served). `/admin` routes carry `x-kubeclaw-stability: may-change`.

### Streams

Every event stream of the listener speaks one server-sent-events protocol (convention 10): `GET /v1/approval-events`, `GET /v1/activity/events`, their delegated forms (`/v1/delegated/approval-events`, `/v1/delegated/activity/events`) and the run streams (`GET /v1/agent-runs/:id/events`, `GET /v1/tool-calls/:id/events`). The routes below list only their own events and payloads. None is subject to the 30 second request timeout. Browsers: `EventSource` cannot send an `Authorization` header, so use `fetch` and read the body as a stream (the `Last-Event-ID` header is then yours to send).

- **Frames.** `event:` names the frame and `data:` is one line of JSON, always an object. The frames are `snapshot` (the state now), the resource events named `<resource>.<past participle>` (`approval.created`, `approval.resolved`, `turn.started`, `tool.finished`, `run.updated`, ...), and two control frames, `reset {"reason"}` and `session_expired {}`. A `: keepalive` comment every 15 seconds.
- **Ids.** Every data frame (`snapshot` and every resource event) carries an `id`: `<epoch>-<seq>` (`epoch` is chosen when the coordinator process starts and `seq` counts up within it) on the activity and run streams, and the decimal id of the stored approval event on the approval streams (below). A `snapshot` carries the position it reflects: a client that resumes with its id receives exactly the events after that point (at least once around the snapshot: an event that raced with it can be delivered again, so clients treat `approval.created` for an approval they already hold as a no-op). `reset` and `session_expired` carry no `id`, so they never move the client's `Last-Event-ID`.
- **Resume.** A request with `Last-Event-ID` (an id of the stream) receives the events after it, as the caller may see them NOW (the visibility rules, and for a delegate the grants, are applied when the events are replayed, so a revoked grant replays nothing of its target), without a `snapshot`. When the server cannot resume, it sends `reset {"reason"}` and then a `snapshot`, and the stream STAYS OPEN. Reasons: `unknown_id` (the id is not one of the stream's shape, or names an event the server never issued), `restart` (the epoch is another process's: the coordinator restarted; on an approval stream, an id of the old `<epoch>-<seq>` shape), `expired` (the point is older than what the server still holds: the approval events of the last 30 days; each activity turn's own buffer; nothing for a run stream), and `lagged`. A replay of more than 256 events of visible owners on a delegated approvals stream is also `expired` (reconnect cost is bounded; the snapshot that follows is the state). Without a `Last-Event-ID` the first frame is a `snapshot`.
- **Lag.** A client that reads too slowly misses events (the broadcast holds 256); the server then sends `reset {"reason": "lagged"}` and a fresh `snapshot` built from the state and the visibility rules of that moment, and the stream stays open. The approval streams read the stored events by id and never lag; a run stream never sends `lagged` either: it just re-reads its run. A client that stops reading altogether (nothing accepted for 60 seconds, keepalives included) has its stream closed by the server, and every stream ends promptly when the coordinator drains for shutdown (reconnect with the last id).
- **Ids.** The ids of `/v1/approval-events` and its delegated form are the decimal ids of the stored approval events (`Last-Event-ID` is 1 to 18 digits), one sequence for the whole deployment: the same wherever the stream is served, so a reconnect resumes anywhere and survives a restart. The spacing of the ids reflects the approval activity of the whole deployment, not of the caller's own user. Treat ids as opaque positions. Run streams use their own namespace, `run-<epoch>-<n>`, so an id of a run stream is never a position on `/v1/approval-events` (there it is `reset` `restart`), and run streams never resume: every `Last-Event-ID` there is a `reset` (`expired` for an id of this process's run streams, `restart` for another process's, `unknown_id` for anything else) and a `snapshot`.
- **Credential.** The credential is re-checked at each keepalive, so a revoked credential is noticed within one keepalive (up to 15 seconds), with one exception: arguments of an approval are never delivered without a fresh check (and, for a key, the written audit row): a run stream re-validates the credential right before it builds an `approval.created` carrying arguments, ends with `session_expired` if it has ended, and, when the check itself fails, sends no approval frame and tries again at the next poll. When it has ended (logout, a password change, the user disabled or erased, the API key revoked or expired) the server sends `session_expired {}` and closes the stream. A transient error of the check keeps the stream open. A stream whose caller is a delegate also reads the grant before each event and at each keepalive (D13 of the delegated-access spec): a grant that ended does not end the stream; events of that target simply stop and the visible set is reloaded at the next keepalive (the activity form then sends a new `snapshot`).
- **Caps.** At most 64 streams per coordinator process and 4 per principal, counted apart for the approval streams (owner and delegated), the activity streams and the run streams; at the cap the route answers `429 too_many_streams` with `Retry-After: 5`, before any audit row. Opening a delegated stream writes its read audit rows once, at open; events, keepalives, `reset` snapshots and resumes after the open write none.
- **Errors before the stream** are the ordinary JSON envelope (`401`, `403`, `404`, `400 unknown_parameter` for any query parameter the route does not take, `429`).

### No CORS: use a same-origin proxy

The admin listener sets no CORS headers, on purpose: a browser page on another origin cannot call it. A browser
admin UI must be served from, or reverse-proxied through, the same origin as the API (a same-origin proxy that
forwards `/admin/*` and `/v1/*` to port 9002). Never open the API to other origins with a permissive proxy
rule: the bearer token is all that protects it. The listener is plaintext HTTP unless listener TLS is configured; see
INSTALL.md.

### `external_ref` syntax

`POST /admin/secrets` registers a pointer to a secret that lives outside KubeClaw. `external_ref` is a string whose
prefix names the backend, and it must match the configured secret backend:

- `k8s:<secret-name>#<key>`: a key of a Kubernetes Secret in the coordinator namespace (backend `kubernetes`).
- `vault:<mount>/<path>#<field>`: a field of a Vault KV v2 secret (backend `vault`). It may not point into the
  managed area (`<mount>/<prefix>/...`), where KubeClaw keeps secrets it writes itself.

The `file` backend cannot hold managed secrets or services. A malformed value is a `400` with `field: "external_ref"`.

## Session

### POST /v1/session

No grant. Body, local user: `{"type": "local", "username": "...", "password": "..."}`; OIDC (needs the admin OIDC
verifier configured): `{"type": "oidc", "id_token": "..."}`. Response `201 {"token": "<bearer>", "session": {...}}`, where `session` is the object of [`GET /v1/session`](#get-v1session) for the new session. Any credentials
failure (unknown user, wrong password, a rejected `id_token`) is a `401` with no body at all, so an unknown user and a
wrong password cannot be told apart. A password longer than 1024 bytes is simply a failed login (the same bodiless `401`, counted by the limiter; the password check still runs against a dummy hash, so the timing does not change).

If the credentials are valid but the `session` object cannot be built (the user's grants or user row cannot be read), the login still succeeds: `201 {"token": "...", "session": null}`, and the coordinator logs the error. The client then calls `GET /v1/session`, which answers `500 internal_error` while the cause lasts. An operator must still be able to log in to repair a broken grant row.

When admin OIDC login is not enabled on the coordinator (`KUBECLAW_ADMIN_OIDC_AUDIENCE` is not set), a `type: oidc`
body is answered `501` with code `admin_oidc_disabled`, which is not a credentials failure:

```json
{"code": "admin_oidc_disabled", "message": "admin OIDC login is not enabled on this coordinator (KUBECLAW_ADMIN_OIDC_AUDIENCE is not set)"}
```

The `501` is decided before the login limiter runs, so it is not counted as a failed login and not audited. It does
tell an unauthenticated caller whether admin OIDC is enabled (accepted, PROJECT-STATE risk 273).

An OIDC login creates the user on first use. Its username is `oidc:<issuer>:<sub>` (the issuer URL and the token's
`sub`), which is the name every `/admin/users/:username` route and the CLI show for that user.

Too many failed logins are throttled: while the attempted username, or the TCP peer address, is backed off, the
request is refused before any password is checked with `429` and code `login_throttled`, plus a `Retry-After` header
(whole seconds). `X-Forwarded-For` is not consulted. The first four failures are free; from the fifth the backoff starts at one second and doubles with each further failure,
capped at 15 minutes. A successful login clears the username's counter; the peer address's failures are not cleared by a success and only expire with time, so one valid account cannot reset a password-spraying address. Refusals and failures are audited (never the password).

```json
{"code": "login_throttled", "message": "too many failed login attempts; retry later"}
```

### DELETE /v1/session

No grant (any valid session token). No body. Revokes the bearer session token at once: `204`, and the same token is
then a `401` everywhere. A missing, unknown or already-revoked token is `401 unauthorized`, so logging out is not repeatable with the same token. This is the stated exception to the rule that a repeated `DELETE` is `204`: the credential that would authenticate the repeat is gone. An API key is not a session:
`403 session_required` (revoke a key with `DELETE /v1/api-keys/:id`). `kubeclaw-admin logout`.

### GET /v1/session

No grant. Any session or API key, including a tool-call key (with `GET /v1/tools` and `GET /v1/openapi.json`, the only routes besides `/v1/tool-calls*` such a key reaches). No body, no query. Describes the caller:

```json
{
  "user": {"id": "<uuid>", "username": "alice", "integration": false},
  "credential": {"kind": "session", "id": null, "name": null, "approvals": null, "tools": null, "created_at": "2026-12-06T09:30:00.123Z"},
  "expires_at": "2026-12-06T10:30:00.123Z",
  "permissions": [{"resource": "tool:echo", "verb": "invoke"}],
  "is_operator": false,
  "features": {"agent_run_api": false, "tool_call_api": true, "run_events": true, "activity": true, "delegated_access": true, "local_login": true, "oidc_login": false},
  "version": "0.1.0"
}
```

- `credential` always has the same keys. `kind` is `session` or `api_key`; `created_at` is the session's issue time or the key's creation time; `id`, `name`, `approvals` (boolean) and `tools` (the tool scope of a tool-call key, `null` for an ordinary key) are the key's own and `null` for a session.
- A tool-scoped key gets a restricted view: `permissions` and `is_operator` are omitted (the key reaches only `/v1/tool-calls*`, `GET /v1/tools`, `GET /v1/openapi.json` and this route). Every other credential, sessions and plain and approvals keys included, gets the full object.
- `expires_at` is the instant the credential stops working: the fixed end of the session (one hour after login), or the key's expiry, `null` for a key that never expires.
- `permissions` are the caller's EFFECTIVE grants as the policy engine computes them for the admin listener: the user's own and their groups', with no channel ceiling (an admin call has no channel). Sorted by resource, then verb, each once: the user's grants BEFORE any channel ceiling, and resources may be wildcards (`tool:*`). A key calling `/v1/agent-runs` or `/v1/tool-calls` is further limited by the API channel's ceiling role and by the key's own `approvals` and `tools`, so the list is what the user holds, not what every route will allow that key. An API key authenticates with exactly its user's grants. `is_operator` is true when the caller holds any grant on an `admin:*` resource.
- `features` are the optional subsystems a client would otherwise find out by a `404` or `403`: `agent_run_api` (`KUBECLAW_AGENT_RUN_API`; while false a run start is `404 agent_run_api_disabled`), `tool_call_api` (always on), `run_events` (always on: `GET /v1/agent-runs/:id/events` and `GET /v1/tool-calls/:id/events`), `activity` (`KUBECLAW_ACTIVITY`; while false `/v1/activity/*` is `404 activity_disabled`), `delegated_access` (always on), `local_login` (always on) and `oidc_login` (admin OIDC is configured: `KUBECLAW_ADMIN_OIDC_AUDIENCE`). A client ignores keys it does not know. Reading it is not an authorization decision and writes no audit row.
- `version` is the coordinator's version.

`kubeclaw-admin session show` prints it; `kubeclaw-admin whoami` prints its `user` as `{"id", "username"}`.

### POST /v1/password

Changes the caller's own password (O11). Login session only: an API key is `403 session_required` (checked before the body). Body `{"current_password": "...", "new_password": "..."}` (an unknown field is `400 unknown_field`). Checks, in order: `409 no_local_password` for an account that has no local password (it signs in with OIDC, a service principal, the anonymous principal); the current password, under the same throttle as failed logins for that user and address (a wrong one is `403 wrong_password` and counts as a failed login, so the route cannot be used to guess the password; after five in a row the answer is `429 login_throttled` with `Retry-After`, before any password check, and a login is throttled too); the operator's password rules (`400 invalid_password`, field `new_password`: at least 12 characters), and a new password equal to the current one is `400 password_unchanged` (field `new_password`); then the change. Either password longer than 1024 bytes is `400 invalid_password` with its field (`current_password` or `new_password`) before any hashing. The change is a compare-and-swap on the stored hash the current password was verified against: if the password was changed meanwhile (another request of the user, or an operator reset) nothing is written and the answer is `409 password_changed`; log in again and retry. `204`.

A wrong current password counts as a failed login for that username and source address, so a stolen session can lock the user out of login for the limiter's window (as an unauthenticated attacker already can by guessing); a correct one resets the counter.

**Every session of the user ends, the caller's own included** (the password change stamps the user: a token issued before it is refused), so the client logs in again with the new password. API keys are kept. One audit row: principal the user, verb `admin`, resource `user:<username>`, reason `changed own password`; a wrong current password writes a deny row with reason `wrong current password`. Never a password. `kubeclaw-admin password change` reads the current password and the new one from stdin, one per line.

### GET /v1/audit

No grant. Session or API key (a tool-call key is `403 key_scope`). The caller's own `authz_audit` rows (principal = the caller), newest first: `{"items": [...], "next_cursor": ...}` with the item shape of [`GET /v1/delegated/audit`](#get-v1delegatedaudit) (`user` is the caller's reference). Query: `verdict` (`allow`|`deny`), `resource` (exact), `since` (inclusive) and `until` (exclusive) as RFC 3339, `limit`, `cursor`; an unknown parameter is `400 unknown_parameter` (so there is no `user` filter). Rows of other users and rows with no principal never appear. Rows written ABOUT the caller by others are shown: a delegate's decision or read (`via: delegate:<uuid>`) and an operator's action on the account; that is intended. Reading one's own audit writes no row. `kubeclaw-admin audit mine`.

### GET /v1/openapi.json

Any valid credential, a tool-scoped key too (it is on the confinement list on purpose: the document is the static shape of the API, the same for every caller, with nothing of the deployment in it). The OpenAPI 3.1 description of the admin listener, built from the route table and the schemas declared next to each handler (see "Machine-readable reference" under Conventions). `ETag` (a digest of the document) and `Cache-Control: private, no-cache` (a client revalidates with the tag every time, so it sees a new document right after an upgrade); a request whose `If-None-Match` lists the current tag (a comma-separated list, weak validators and `*` are accepted) answers `304`. The same document is checked in as `docs/openapi.json`.

### GET /healthz

No grant, no authentication, no body requirement. `200 ok` while the process serves requests and none of its supervised background
loops has ended unexpectedly; once one has, `503` with the JSON body `{"status":"loop_ended","loops":["retention"]}` (the loop names, sorted) extended with the error envelope keys, so a client reads it like any other error: `{"code":"not_healthy","message":"a background loop of the coordinator has ended","status":"loop_ended","loops":["retention"]}`. `not_healthy` carries no `Retry-After`: a dead loop does not heal, and the body is what the kubelet's liveness probe turns into a restart. Answered on the admin listener (and on the blob listener) outside the request
timeout and concurrency limits, so a busy server still answers probes. It does not report Postgres (that is `/readyz` on the blob listener).
The gateway listener's own `/healthz` stays a constant `200 ok`. Use it for liveness checks.

## Probes and metrics

Three unprefixed routes are for orchestrators and monitoring, not for API clients. They are **not part of the `/v1` compatibility promise** ([API compatibility](API-COMPATIBILITY.md)): their shape is stated here so that probes can be configured, and may change between minor versions. None needs a credential.

| Route | Listener | Answer |
| --- | --- | --- |
| `GET /healthz` | the admin listener (9002) and the blob listener (9001) | liveness: `200` `text/plain` `ok`, or `503` JSON `not_healthy` ([above](#get-healthz)) |
| `GET /readyz` | the blob listener (9001) only | readiness: `200` `text/plain` `ok`, or `503` `text/plain`: `database unavailable`, `starting: <phase>`, `starting: waiting for a full stop: ...` or `draining` |
| `GET /metrics` | its own opt-in listener, `KUBECLAW_METRICS_BIND` (plain HTTP, unset by default) | Prometheus text exposition, `200` `text/plain; version=0.0.4; charset=utf-8`, `Cache-Control: no-store` |

- **`/healthz`** is merged outside the request timeout and concurrency limits, so a busy server still answers. The gateway listener's own `/healthz` is a constant `200 ok` and is not a kubelet probe. A wrong method on the admin listener's `/healthz` is the error envelope (`405 method_not_allowed`).
- **`/readyz`** answers from state a background checker maintains (a `SELECT 1` every 3 seconds on its own one-connection pool; unready until the first success, after 3 consecutive failures, or when the last check is older than 3 intervals), so it never touches the database itself and a saturated pool never makes the pod unready. It is on the blob listener only. The plain-text bodies are not the error envelope (see "Not built" in the programme spec). The `503` bodies: `database unavailable` (the checker's last results); `starting: migrating` and `starting: starting` while the coordinator starts; `draining` once an active-mode coordinator has received its stop signal and is draining (INSTALL, "Running several coordinators (active mode)"; it wins over every other state); and, in place of the phase, one of three texts while a release or mode gate holds the coordinator not ready: `starting: waiting for a full stop: this release carries a migration; scale the coordinator to 0, apply, scale up` (a release whose migrations the running coordinators do not have), `starting: waiting for a full stop: a single-mode coordinator is running; scale to 0 before switching modes` (an active-mode coordinator beside a single-mode one) and `starting: waiting for a full stop: active-mode coordinators are running; scale to 0 before switching modes`. The last is seen only in a narrow case: a single-mode coordinator started beside an active fleet normally blocks on the singleton lock (the active leader holds it) before any listener is bound, so it answers no `/readyz` or `/healthz` at all and the startupProbe restarts it; only a single-mode coordinator that wins the lock during a leader change lets go of it and waits with that text. A coordinator whose database is newer than its binary does not wait: it exits with code 70 and says so in its log.
- **`/metrics`** serves every `kubeclaw_*` family (the catalogue is in INSTALL, "Metrics"). Only `GET` is allowed: any other method is `405` with `Allow: GET`; any other path on that listener is `404`. It is a separate listener so that the metrics port can be exposed to a scraper without exposing the admin API; do not publish it beyond the monitoring network.
- **Timeouts.** The admin listener cancels a request that has not completed in **30 seconds** (not configurable; `408 request_timeout`, the error envelope; the event streams and the audit export are exempt). The blob listener's whole-request timeout is **120 seconds** (not configurable); its `408` for a stalled upload is plain text (`request did not complete in time`), one of the blob listener's two plain-text refusals. A method a route does not take is `405 method_not_allowed` with `Allow`, answered before authentication.

## Users

Grant `admin:users`.

### GET /admin/users

Read. List of `{id, username, status, created_at, status_changed_at, integration}`, ordered by username. `status` is `active`,
`disabled` or `pending` (an older CLI prints `pending` verbatim). `created_at` is `null` for users that pre-date
registration policy (migration 0056 does not backfill); `status_changed_at` is the last status change. An OIDC user's
`username` is `oidc:<issuer>:<sub>`.

Query filters (compose with `limit`/`cursor`):

- `status=active|disabled|pending`: only users in that status. Anything else (including an empty or differently cased value) is `400 invalid_status` (field `status`), never an unfiltered list.
- `since=<RFC 3339>` and `until=<RFC 3339>`: only users whose `created_at` is in `[since, until)` (inclusive start, exclusive end; any offset and precision is accepted). Users with a `null` `created_at` never match. An unparseable value is `400 invalid_since` / `invalid_until` (field `since` / `until`). Percent-encode a `+` offset as `%2B` (a raw `+` arrives as a space and is refused), or use `Z`.

The CLI's `kubeclaw-admin users` (and `users list [--status S] [--since T] [--until T]`) prints this list as a bare JSON array of those
items (all pages merged; it is JSON, not tab-separated text, so a script parses it with `jq`). `kubeclaw-admin users approve <username>` calls `POST /admin/users/:username/approve` and prints the returned user as JSON. Every other `kubeclaw-admin` list command prints JSON too.

### POST /admin/users

Admin. Body `{"username": "...", "password": "..."}` (`password` optional: a user with none cannot log in locally).
`201` with the user. `409` when the username exists. An erased user's row stays as a disabled tombstone, so its username stays taken: a `POST` with it answers `409`.

### GET /admin/users/:username

Read. The user (same fields as the list items), or `404`.

### GET /admin/users/:username/effective-permissions

Grants `read admin:roles`, `read admin:users` and `read admin:groups` (the route's table entry is `admin:roles`; the handler also requires the other two, and `read admin:channel_instances` and `read admin:channels` when `channel_instance` is given). These are the reads an operator needs to work the answer out by hand (roles and bindings, the user, group memberships; a channel's ceiling and trust), so the route reveals nothing a holder of them cannot already read; an operator with only `admin:users` learns no role contents. Read-only; no audit row for the subject. Query: `channel_instance=<id>` (optional; an unknown id is `404 not_found`, field `channel_instance`).

A report, not a collection:

```json
{
  "user": {"id": "<uuid>", "username": "alice", "integration": false},
  "status": "active",
  "permissions": [{"verb": "invoke", "resource": "tool:echo", "via": [{"role": "echoers", "subject_kind": "group", "group": "support"}]}],
  "is_operator": false,
  "delegated": {"as_delegate": [{"id": "<uuid>", "target": {...}, "scopes": ["approvals_read"], "expires_at": null, "active": true}],
                "as_target": [{"id": "<uuid>", "delegate": {...}, "scopes": ["usage_read"], "expires_at": null, "active": true}], "truncated": false},   // null without read admin:access_grants
  "api_keys": {"count": 2, "approvals_count": 1, "tool_scoped_count": 0},
  "ceiling": null,
  "effective_on_channel": null
}
```

- `permissions` are the user's EFFECTIVE grants exactly as the policy engine computes them for the admin listener (`effective_grants`: the user's own and their groups', no ceiling), sorted by resource then verb. Each carries `via`: every role that holds the grant and the binding that reaches the user (`subject_kind` `user` with `group` `null`, or `group` with the group's name). The set of `(verb, resource)` equals the engine's set (a test pins it).
- A user who is not `active` (`disabled`, `pending`; an erased user keeps its row and shows `disabled`) is denied everything by `authorize`, so `permissions` is empty and `is_operator` false; `status` says why. The roles and bindings routes show what such a user would hold again once enabled.
- `is_operator` is true when an effective grant is on an `admin:*` resource. Operators holding `read admin:approvals`, `admin:turns`, `admin:agent_runs`, `admin:tasks`, `admin:usage`, `admin:audit`, `admin:conversations` or `admin:exports` see every user's data: [Who can see a user](#who-can-see-a-user) lists them.
- `delegated` lists the access grants of the user as delegate (`target`) and as target (`delegate`), active and past, newest first, at most 200 per side (`truncated` is true when a side has more: use `GET /admin/access-grants?delegate=` or `?target=`). Access grants are what `GET /admin/access-grants` serves under `read admin:access_grants`, so the section is included **only for a caller who holds that read**; for any other caller the key is present and `null`, because the report must not show counterpart usernames, scopes and expiry that the grants route would refuse (the equivalence rule above covers roles, bindings, users and groups, not grants). `api_keys` counts the keys in force (not revoked, not expired) and how many of them are approvals keys and tool-scoped keys; never a key or a name.
- With `channel_instance`: `ceiling` is `{channel_instance, roles, cap_role, permissions}` (the roles bound to the instance, the protected cap role of an unverified or attested channel or `null`, and the engine's ceiling: those roles' permissions narrowed by the cap) and `effective_on_channel` is `[{verb, resource}]`, the engine's own intersection of the user's grants with it (what the user may do through that channel instance). Both are `null` without it.

**The policy question only.** The report (like `POST /admin/authz/check`) says what the POLICY allows, not what a call would do: see [What a dry run does not say](#what-a-dry-run-does-not-say). The schedule self-resource exemption (a `schedule:<uuid>` that the channel's raw ceiling names exactly is exempt from the unverified or attested cap) is not modelled by `ceiling` and `effective_on_channel`, which list permissions and decide no request: such a grant is missing from that list although the real check allows it; `POST /admin/authz/check` with that resource models it. An engine without a dry run answers `501 not_supported` for the channel part.

`kubeclaw-admin user permissions <username> [--channel-instance <id>]`.

### GET /admin/users/:username/watchers

Who can see this user, answered completely: [Who can see a user](#who-can-see-a-user). Grants `read admin:roles` (the table entry), plus `read admin:users` and `read admin:groups` in the handler, the same reads as effective-permissions, because the answer shows which user holds which role. Query (strict): `all=true|false` (optional; include revoked, expired and inactive grants in `delegates`). `404 not_found` (field `username`) for an unknown user.

A report, not a collection:

```json
{
  "user": {"id": "<uuid>", "username": "alice", "integration": false},
  "delegates": [{"id": "<uuid>", "delegate": {...}, "target": {...}, "scopes": ["approvals_read"], "reason": "...", "granted_by": {...}, "created_at": "...", "expires_at": null, "revoked_at": null, "active": true, "grantor_qualifies": true}],
  "operators": [{"user": {"id": "<uuid>", "username": "ops", "integration": false},
                 "via": [{"role": "auditors", "subject_kind": "group", "group": "audit-team"}],
                 "sees": ["audit", "usage"]}],
  "truncated": false
}
```

- `delegates` are the access grants whose target is the user, as `GET /admin/access-grants?target=` shows them (in force now; with `all=true` every grant), newest first. It is `null` (the key is present) when the caller lacks `read admin:access_grants`, the grant that route needs: the report never shows what the grants route would refuse.
- `operators` are the **active** users (disabled, pending and erased users are left out) who see every user's data of some kind by role: bound, directly or through a group, to roles that grant `read` (or `admin`) on at least one of `admin:approvals`, `admin:turns`, `admin:agent_runs`, `admin:tasks`, `admin:usage`, `admin:audit`, `admin:conversations`, `admin:exports`, or on `admin:*` (the policy engine's own matching decides, so the wildcard covers all eight). `sees` names which of the eight the operator holds (without the `admin:` prefix, in that order); `via` is each role and binding that carries one of them (`subject_kind` `user` with `group` `null`, or `group` with its name), sorted, each once. Ordered by username.
- `truncated` is true when more than 500 operators or delegates existed; the lists hold the first 500. The operators part is one query over role permissions, bindings and memberships.

`kubeclaw-admin user watchers <username> [--all]`.

### POST /admin/authz/check

A dry run of the policy engine: would this request be allowed, and why. Grants as for effective-permissions (`read admin:roles` in the table, plus `read admin:users`, `read admin:groups`, and the two channel reads when `channel_instance` is given). Body (strict): `{"user": "<username>", "verb": "invoke"|"read"|"admin", "resource": "<kind>:<name>", "channel_instance": "<id>"?}`. Errors: `400 invalid_verb` (field `verb`), `400 invalid_resource` (field `resource`), `404 not_found` with field `user` or `channel_instance`.

`200` with
`{"user": {...}, "allowed": bool, "reason": "<code>", "matched": {"verb", "resource", "via": [...]}|null, "ceiling": {"roles": [...], "cap_role": ...|null, "allowed": bool}|null, "user_status": "active"|"disabled"|"pending"}`.
`reason` is one of `allowed`, `user_inactive` (disabled, pending or erased), `no_grant` (nothing the user or their groups hold covers the request: the verb hierarchy, wildcards and capability tool coverage apply as in the real check), `ceiling_denied` (the user holds a covering grant but the channel instance's ceiling does not permit it) and `cap_denied` (the ceiling would permit it but the protected unverified/attested cap role removes it). `matched` is the user's covering grant with its sources, `null` when there is none (it is present for `ceiling_denied` and `cap_denied`, so the answer reads "alice holds it, the channel stops it"). `ceiling` is `null` without `channel_instance` or for an inactive user.

The decision is the policy engine's own: `authorize` is the dry run plus one audit row, so they cannot disagree (a test drives both over a matrix: disabled users, wildcards, the capability hierarchy, group grants, ceilings and caps, the superuser grant). The dry run writes **no** `authz_audit` row for the subject, takes no quota and changes nothing (the operator's own access to this route is audited like any admin call). After the fact, `GET /admin/audit/authz?user=&verdict=deny` shows the same verdicts of real decisions: its `reason` is the engine's text (`principal has no grant for ...`, `channel ceiling does not permit ...`, `channel is unverified; unverified-ceiling does not permit ...`, `principal is disabled or does not exist`), which names the cause. `kubeclaw-admin authz check --user U --verb V --resource R [--channel-instance I]`.

#### What a dry run does not say

`POST /admin/authz/check` and the effective-permissions report answer the **policy** question only. `allowed: true` does not mean the call will run: the real call can still be refused by tool availability (only foreground registry tools are offered through the API), approval gating, argument guards, quotas and caps, the API-enabled switch (`KUBECLAW_AGENT_RUN_API`), and the agent-profile mode and model rules. The converse holds too: `allowed: false` is final for that request. To learn what a user could actually start, the user (or their key) lists it with `GET /v1/tools` and `GET /v1/agent-profiles`, which apply those further checks. A policy engine that cannot answer a dry run (`PolicyEngine::evaluate` is not implemented) is `501 not_supported`, never a `500`.

### POST /admin/users/:username/password

Admin. Body `{"password": "..."}`. Sets the password. `403 escalation_refused` unless the caller dominates the target's
grants, which for every user-target guard include the operator right of each scope of every in-force access grant the target
holds as delegate (INSTALL "Delegated access"). Ends every login session of the user issued before the change (also
when callers set their own password); API keys are not revoked. `404` for an unknown user.

### POST /admin/users/:username/disable

Admin. No body. Disables the user and ends their sessions. Idempotent. `409` when it would disable the last active
administrator (`409 last_admin_lockout`) or the caller themself (`409 cannot_disable_self`); `403 escalation_refused` as above. Returns the user. A real status change is announced to capabilities declaring `kubeclaw/on_principal_disabled` (capability author guide section 5m).

On a **pending** user this is the reject: `200`, status `disabled`, no `kubeclaw/on_principal_disabled` (consumers never saw the user enabled), audit reason `disable;from=pending`. Rejecting never trips the last-administrator guard. A later `enable` of the rejected user is allowed and fires `kubeclaw/on_principal_enabled`.

### POST /admin/users/:username/enable

Admin. No body. Re-enables the user (sessions issued before are not revived). Idempotent. Enabling your own account returns `409 cannot_enable_self`. Returns the user. Enabling a **pending** user returns `409 user_pending` (approve it, or reject it with `disable`). Every real status change (`enable`, `disable`, `approve`) writes one `authz_audit` row with resource `user:<username>`, the acting admin as principal, and reason `enable` / `disable` / `approve`; an unchanged call writes none. Enabling a user that was erased returns `409` with code `user_erased` (an erased user stays a disabled tombstone; this applies to erases completed after #99 shipped, and re-running erase on an older tombstone marks it). Real status changes and the first complete erase are announced to capabilities declaring the `kubeclaw/on_principal_*` hooks (capability author guide section 5m).

### POST /admin/users/:username/approve

Grant `admin:users` Admin. No body. `pending` to `active` only (the only way a pending user becomes active). Returns the user. `409 user_not_pending` for a user in any other status, `409 cannot_approve_self`, `403 escalation_refused` as for `enable`, `404` for an unknown user. Writes no grants; group-derived roles reconcile on the user's first approved sign-in. Fires `kubeclaw/on_principal_enabled`. Writes one `authz_audit` row (resource `user:<username>`, the acting admin as principal, reason `approve`).

### POST /admin/users/:username/erase

Grant `admin:users` Admin. No body. Erases the data held for a user who is **already disabled** (a pending user must be rejected first: `disable`, then erase) and keeps the user row as a disabled
tombstone (email and password hash cleared; identity rows kept so a re-login is refused, never re-provisioned). It cancels the
user's running and queued turns and running tasks, erases each conversation the user owns and each **direct** conversation only the user wrote in (the `DeleteConversation` erase; see below), deletes
the user's schedules, API keys, link codes, quota buckets, group memberships, role bindings, per-user services and secret metadata
and secret values, scrubs task content (rows kept), and replaces `message.native_identity` labels matching the user's identities with a fixed erased marker (so the history still shows an erased sender as a separate participant).
Retained: audit rows, messages in group and shared conversations, identity rows, the username and task shells (see INSTALL, "Retention").

Which conversations: those with `owner_principal` = the user (set only for `oidc_jwt` non-group conversations), and every conversation recorded as direct (`kind` 1; a conversation ever seen as a group, and one whose kind is unknown, is not) that holds at least one user message whose recorded sender is one of the user's linked identities on the conversation's own channel and no user message from any other non-empty sender. `message.native_identity` is written on every inbound user row, so this works for the `adapter_attested` and `none` channels, whose conversations have no owner (data governance spec, errata E1). A user's self-erase also erases the conversation the request was made in. Conversations that fail the test (a group, or a direct conversation another person also wrote in) stay, with only the sender label scrubbed. A user message without a recorded sender neither includes nor excludes a conversation, so a direct conversation where another person wrote without a recorded sender could be erased with the target's (rare; adapters that set the sender avoid it).
Tombstones are permanent and usernames are not reusable: there is no user delete, and the retained row is what makes a re-login refuse. A harness that creates users (an e2e suite, say) should give each one a unique username or reset its own database. Idempotent and re-runnable. Exactly one `authz_audit` row is written per accepted request. The first complete erase is announced to capabilities declaring `kubeclaw/on_principal_erased` (capability author guide section 5m).

`200` with the counts:

```json
{"conversations_erased": 2, "native_identity_scrubbed": 14, "schedules_removed": 1, "tasks_scrubbed": 3,
 "services_removed": 1, "secrets_removed": 1, "role_bindings_removed": 2, "volumes_pending": 0,
 "conversation_members_removed": 3, "rationale_scrubbed": 4, "access_grants_removed": 1, "delegate_decisions_cleared": 0}
```

`access_grants_removed` is the number of delegated-access grants the erase deleted, on either side (the user as delegate or as target; see [Delegated access](#delegated-access)). `delegate_decisions_cleared` is the number of approval records whose recorded delegate decider was this user and whose `decided_by` the erase cleared.

`conversation_members_removed` is the number of conversation roster rows of the user that the erase deleted (INSTALL "Operating activity"); the rows are removed at once and an open stream of the erased user ends within one keepalive (15 s). `rationale_scrubbed` is the number of the user's `authz_audit` and `approval_request` rows whose model-written tool-call rationale (free text that can paraphrase the user) this erase set to `NULL`; only rows that had one count, so a re-run reports 0. The audit facts (who, what, when) stay. The user's own erased conversations scrub their own rows first (their counts are in each conversation's audit row), and `kubeclaw-admin` prints the key in its summary. `volumes_pending` is the number of managed volumes (docs/specs/2026-11-26-v2-managed-volumes.md V10) whose rows this erase marked `erasing`; their PVCs are deleted by the coordinator and the rows dropped once each PVC is gone. It never counts as "something erased" (a re-run reports the rows still pending and writes no audit row).

| Status | `code` | When |
|---|---|---|
| 404 | `not_found` | no such user (`field` `username`) |
| 409 | `cannot_erase_self` | the caller is the target ("cannot erase your own account") |
| 409 | `user_not_disabled` | the user is still active: `POST /admin/users/:username/disable` first |
| 409 | `conversation_busy` | an owned conversation's turn slot could not be taken in time; nothing is lost, re-run the erase |
| 403 | `escalation_refused` | the target holds grants the caller does not (as for every user change) |
| 422 | `erase_not_allowed` | the target is the anonymous principal or a service principal |

### PUT /admin/users/:username/integration

Admin on `admin:users`. A field update of the user shaped as a named sub-resource: body `{"integration": true|false}` (an unknown field is `400 unknown_field`), idempotent, `200` with the user resource. Flags or unflags an integration user (a bot or service account that is a user row). The flag is the label `integration` on the user in delegated views, and an integration user can never be a delegate: a grant naming one is refused at creation, and a flagged user's existing grants as a delegate stop being active at once (the rows stay, and clearing the flag restores them). It does not restrict who can be a target. Returns the user (`integration` is also a field of every user object). `404` for an unknown user. `403 escalation_refused` unless the caller dominates the user's grants and delegated reach (as for the password route), and, when clearing the flag of a user who holds in-force grants as delegate, also holds `admin admin:access_grants`. Writes one `authz_audit` row in the transaction of the change (verb `admin`, resource `admin:users`, reason `user integration flag set: user=<name> integration=<bool>`).

## Delegated access

Spec: `docs/specs/2026-12-05-v2-delegated-access.md`. A **grant** lets a named delegate user see, and with `approvals_decide` decide, a named target user's data. Only operators create grants. The operator routes use the grant `admin:access_grants` (`read` for the list, `admin` for create and revoke). The user routes below are `Authenticated` routes whose handler scopes the answer. Delegated routes live under `/v1/delegated/*`, accept a **login session only** (an API key, of any kind, is `403 session_required`; the anonymous principal is `401`; the session check comes before any input check on every one of these routes) and show only what the caller's active grants cover. A tool-call key (`403 key_scope`) is refused on all of these routes.

A grant is **active** when it is not revoked, not expired, its delegate is enabled, not erased and not an integration user, and its target is enabled and not erased (a grant is inactive while its target is disabled and returns when the target is enabled). Every request reads the grants afresh. Scopes: `approvals_read`, `approvals_decide` (implies `approvals_read`), `activity`, `runs_read`, `usage_read`, `audit_read`; every scope has a delegated route (`audit_read`: [GET /v1/delegated/audit](#get-v1delegatedaudit)).

**The conventions these routes follow** (docs/specs/2026-12-06-v2-api-consistency.md section 3; every convention holds on every route of the listener):

- *Strict input.* An unknown query parameter is `400 unknown_parameter` and an unknown JSON field `400 unknown_field`, each with `field` naming it; a repeated parameter is `400 duplicate_parameter`, a missing required one `400 missing_parameter` or `400 missing_field`, an unparsable one `400 invalid_<name>` (for example `invalid_limit`, `invalid_since`), a body that is not JSON `400 invalid_json`, a wrong type `400 invalid_body`, a missing or non-JSON content type (anything but `application/json` or a `+json` type) `400 invalid_content_type`, a body over the 2 MiB extractor limit `413 body_too_large`. A malformed id in the path is `400 invalid_<parameter>` naming that path parameter (operator routes) or the one `404 not_found` (delegated routes). Every error is `{"code", "message", "field"?}` as JSON; the code is specific (never `bad_request`) and `field` names the one input at fault.
- *Lists.* Every collection answers `{"items": [...], "next_cursor": string|null}` and takes `limit` (1 to 500, default 100; anything else `400 invalid_limit`) and `cursor` (opaque; one that this server did not issue is `400 invalid_cursor`). Paging is by keyset, never by offset, and nothing is cut off silently: following `next_cursor` until it is `null` reaches every row. A page is full unless it is the last, whatever the filters. `GET /v1/usage` and `GET /v1/delegated/usage` are reports, not collections (`by_model`, `by_day`), and have no `items`.
- *Filters.* `user=<username>` (`404 not_found`, field `user`, for an unknown or invisible name), `status=` for a lifecycle value, `since=` (inclusive) and `until=` (exclusive), RFC 3339, `from_date=` and `to_date=` (both inclusive) for calendar days (`YYYY-MM-DD`, UTC). The same vocabulary holds on every route of the listener, the owner's and the operator's included (see "Filters, identifiers and mutations").
- *Objects.* A user is always `{"id", "username", "integration"}`, under `user`, `delegate`, `target`, `granted_by` or `decided_by`. A resource's own id is `id` and its creation time `created_at`. Every key of a view is always present (`null` or `[]` when empty); a restricted view omits the keys it withholds and never renames one. Timestamps are RFC 3339 in UTC with a `Z` and millisecond precision (`2026-12-06T09:30:00.123Z`), on every delegated-access route.
- *Verbs.* `POST` creates (`201` with the resource); `DELETE` revokes and answers `204` also when it already happened; `404` only for an id that never existed; a path id that is not a UUID is `400 invalid_id` on the operator route and, on the `/v1/delegated/*` routes, the same `404 not_found` as a missing id (they never say whether an id exists).

**Every delegated read is audited.** Every request to a `/v1/delegated/*` GET route writes, before it returns any data, one `authz_audit` row per TARGET whose data the response covers: principal the target, verb `read`, resource `delegated:<surface>` with surface `users` (the people list: one row per target on the returned page), `usage`, `approvals`, `activity`, `runs` or `audit`, verdict `allow`, `via` `delegate:<uuid>`, reason `delegated read (grant <grant id>)`. A list over several targets writes one row per target in the visible selection used for the query, even when a target contributed no items; a read of one object (`/approvals/:id`, `/runs/:id`) writes the row of that object's owner. Opening a stream (`/approval-events`, `/activity/events`) is one request: rows for the targets visible at open, none per event or keepalive, none when a `reset` re-sends a snapshot. Requests that return nothing of a target (a `404`, a `400`, a caller with no visible target) write nothing, and `GET /v1/access-grants` and `GET /v1/usage` are the caller's own data and write nothing. If the rows cannot be written the read is `500` and returns no data. The argument-delivery row (`approval:<id>`) and the decision rows are written as before. Because the target is the principal, an auditor's reads of a target appear in that target's audit, and `GET /v1/delegated/audit` returns its own just-written `delegated:audit` row on page 1 (the row is written first, then the query runs; later pages are keyset-stable because newer rows have larger ids).

A delegated object carries `user`: `{"id", "username", "integration"}`. A `?user=<username>` parameter names a target by username; an unknown name and a name the caller cannot see answer the same `404 not_found` (field `user`).

### Who can see a user

"Who can see user X" has two parts, and `GET /admin/users/:username/watchers` ([above](#get-adminusersusernamewatchers)) answers both in one report:

- **Delegates** (a person granted access to X's data): the access grants onto X, in force now (`all=true`: every grant). They are the same objects as `GET /admin/access-grants?target=<X>&active=true` (`delegate`, `scopes`, `reason`, `granted_by`, `created_at`, `expires_at`, `active`, `grantor_qualifies`). The key is `null` for a caller without `read admin:access_grants`. There is no separate alias route for the grants themselves: that query is the grants route.
- **Operators**: a holder of `read admin:approvals`, `admin:turns`, `admin:agent_runs`, `admin:tasks`, `admin:usage`, `admin:audit`, `admin:conversations` or `admin:exports` (or `admin:*`) sees every user's data of that kind without any grant. The report lists the active users who hold one, with the role and binding each came through and which resources they hold. `GET /admin/users/:username/effective-permissions` answers the same for one operator (`is_operator`, and the roles that give each grant).

`kubeclaw-admin user watchers <X>` prints both parts.

### The grant object

`GET /admin/access-grants` items and the `POST` answer: `id`, `delegate` and `target` (user references), `scopes`, `reason`, `granted_by` (a user reference), `created_at`, `expires_at` (`null` when the grant does not expire), `revoked_at` (`null` when not revoked), `active` (in force now, by the rule above) and `grantor_qualifies` (operator view only; see below). `GET /v1/access-grants` shows the same object without `target`, `granted_by` and `grantor_qualifies` (keys are omitted, never renamed).

### GET /admin/access-grants

Read on `admin:access_grants`. Query: `delegate=<username>`, `target=<username>` (an unknown username is `404` with that field), `active=true|false` (only grants in force now, or only the others: grants that are not in force: revoked, expired, a delegate who is disabled, erased or an integration, or a target who is disabled or erased; absent: all; applied before the page is cut), `grantor_qualifies=true|false` (see below), `limit`, `cursor`. Answers `{"items": [...], "next_cursor": ...}`, newest first (keyset on `created_at`, then `id`). `grantor_qualifies` is computed at read time per row (true when the creator is an enabled user who still holds `admin admin:access_grants` and the install-wide operator right of every scope of the grant; a superuser does), so the server reads on until the page is full or the grants end, but at most 20 batches per request. A page filtered by `grantor_qualifies` may therefore be shorter than `limit` (even empty) while `next_cursor` is set: follow `next_cursor` until it is null. A `limit` of 500 is honoured. A grant whose creator no longer qualifies stays active; the flag only lets an operator find it.

### POST /admin/access-grants

Admin on `admin:access_grants`. Body `{"delegate": "<username>", "target": "<username>", "scopes": ["usage_read"], "reason": "...", "expires_at": "<RFC 3339>"}` (`expires_at` optional; an unknown field is `400 unknown_field`). `201` with the grant object (`grantor_qualifies` is `true`: the caller just proved the rights). The caller must also hold, in their own effective grants, the install-wide operator right of every requested scope, else `403 scope_not_held` (the message names the scope; `required_permission` and `required_verb` name the right; a superuser holds them all):

| Scope | Operator right needed |
| --- | --- |
| `approvals_read` | `read admin:approvals` |
| `approvals_decide` | `admin admin:approvals` |
| `activity` | `read admin:turns` |
| `runs_read` | `read admin:agent_runs` |
| `usage_read` | `read admin:usage` |
| `audit_read` | `read admin:audit` |

Order: body shape and scope names (`400 unknown_scope`, `no_scopes`, both with field `scopes`), the operator rights (`403 scope_not_held`), the expiry, the users (`404 not_found`, field `delegate` or `target`), then the store's own refusals, each with its own code, one status per code, a message that says what to change and the `field` at fault:

| Code | Status | Field | Meaning |
| --- | --- | --- | --- |
| `no_scopes` | 400 | `scopes` | the scope list is empty |
| `unknown_scope` | 400 | `scopes` | a name that is not a scope |
| `empty_reason` | 400 | `reason` | the reason is empty or blank |
| `expiry_in_past` | 400 | `expires_at` | the expiry is not in the future |
| `expiry_too_long` | 400 | `expires_at` | the expiry is beyond `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS` |
| `same_user` | 400 | `target` | delegate and target are the same user |
| `grantor_is_delegate` | 400 | `delegate` | the caller may not be the delegate |
| `delegate_is_integration` | 400 | `delegate` | an integration user cannot be a delegate |
| `delegate_unavailable` | 409 | `delegate` | the delegate is disabled, erased, the anonymous principal or a service principal |
| `target_unavailable` | 409 | `target` | the same for the target |
| `scope_not_held` | 403 | `scopes` | the caller lacks the operator right of a scope |
| `grant_exists` | 409 | | the pair already has an active grant: change scopes by revoking and creating again |

An expired, unrevoked grant of the pair is revoked by the create.

`delegate_unavailable` and `target_unavailable` are told only to a caller who also holds `read admin:users`. A caller without it gets the same `404 not_found` (with `field` `delegate` or `target`) for an unavailable user as for an unknown username, so the route does not reveal which usernames exist.

Expiry: `expires_at` must be in the future (`400 expiry_in_past`). With `KUBECLAW_ACCESS_GRANT_MAX_TTL_SECS` set on the coordinator, a grant without `expires_at` gets now plus that many seconds and a later one is `400 expiry_too_long`; unset (the default), a grant without `expires_at` never expires.

Audit: besides the access check's own allow row, one `authz_audit` row (verb `admin`, resource `admin:access_grants`, verdict `allow`, via `admin`) names the grant id, delegate, target and scopes, with reason `access grant created: id=<uuid> delegate=<name> target=<name> scopes=<a,b>`. The free-text `reason` of the grant stays out of it.

### DELETE /admin/access-grants/:id

Admin on `admin:access_grants`. Revokes the grant (the row stays as history): `204`, and `204` again when it was already revoked (no second audit row). `404 not_found` (field `id`) for an id that never existed, `400 invalid_id` (field `id`) for one that is not a UUID. Writes one `authz_audit` row as for create, with reason `access grant revoked: id=<uuid> delegate=<name> target=<name> scopes=<a,b>`.

### GET /v1/access-grants

Session or API key (a tool-call key is refused). Who can see me: every grant, active and past, in which the caller is the target, newest first (keyset on `created_at`, then `id`; `limit`, `cursor`), as `{"items": [...], "next_cursor": ...}`: the grant object without `target`, `granted_by` and `grantor_qualifies`. The grantor is not shown. There is no consent step and no notification.

### GET /v1/usage

Session or API key. The caller's own usage from the daily rollup. A report: `{"user", "from_date", "to_date", "by_model": [...], "by_day": [...]}`, no `items`; `user` is the caller's own reference (`{id, username, integration}`), the shape `GET /v1/delegated/usage` answers. Query: `from_date`, `to_date` as UTC `YYYY-MM-DD`, both inclusive, default the first of this month to today, at most 400 days (`400 invalid_date`, `invalid_range`, `range_too_long`, each with the parameter as `field`; any other parameter is `400 unknown_parameter`; the owner-style `from` and `to` are not accepted). Each row has `key` (the model, or the day), `tokens`, `input_tokens`, `cache_creation_tokens`, `cache_read_tokens`, `output_tokens`, `cost_usd`, `calls` and `unpriced_calls`, as in `GET /admin/usage`. There is no per-call ledger.

### GET /v1/delegated/users

Login session only. The users the caller may act for: `{"items": [...], "next_cursor": ...}`, one item per active grant, ordered by username (keyset on username and grant id; `limit`, `cursor`): `user` (a user reference), `grant_id`, `scopes` (as granted) and `expires_at`. Empty for a caller without grants. The read audit writes a row per target on the returned page.

### GET /v1/delegated/usage

Login session only; scope `usage_read`. `?user=<username>` is required (`400 missing_parameter`, field `user`); the answer is the report of `GET /v1/usage` for that user, `user` being that user's reference. The date parameters are those of `GET /v1/usage`. `404 not_found` for a user that is unknown or not visible with this scope (no grant, a grant without `usage_read`, expired, revoked, a delegate turned integration user: all alike).

### GET /v1/delegated/approvals

Login session only; scope `approvals_read` (a grant with `approvals_decide` covers it). `?user=<username>` narrows to one visible target, else every visible target's approvals; `?status=pending|approved|denied|expired|cancelled` (`400 invalid_status`) and `limit`/`cursor`. The filter is `status` here and on the owner's `GET /v1/approvals` and the operator's `GET /admin/approvals`, and `status` is the lifecycle key of every approval object. Newest first; `status=pending` lists the live (registry) and the parked (stored) pending approvals, any other query reads the stored rows, both exactly as the owner route does. `status=expired` includes a pending approval past its `expires_at`; `status=pending` does not. Each item is the approval view of the operator route (`GET /admin/approvals`) in the delegated projection: `id`, `status`, `resolution`, `tool`, `source`, `reasons`, `rewritten_by`, `turn_id`, `channel_instance`, `conversation_ref`, `created_at`, `expires_at`, `decided_at`, `rationale`, `agent_run` with its API key, `parked`, `announced`, `started_via`, `parent_task`, plus `user` (a user reference, as on the operator route), `can_decide`, and `decided_by` once a delegate decided it, a user reference shown only to that delegate themself (`null` to every other delegate; the owner's and the operator's views always carry it). The item has NO `arguments_sha256` and no `arguments`, except where `can_decide` is `true`: then, and only then, it carries `arguments` and `arguments_sha256` exactly as the owner's `GET /v1/approvals/:id` shows them. `can_decide` is `true` only for a PENDING approval whose owner the caller holds `approvals_decide` on AND whose call the caller's own effective grants (user and groups, no channel ceiling) cover with `invoke` on EVERY resource the owner's call needed, as the gate recorded them on the approval: the tool (`tool:<name>`; `capability:<c>/<tool>` for a capability tool; `sandbox:<name>` for `kubeclaw/sandbox_exec`), for an agent start (`kubeclaw/run_agent`, `kubeclaw/start_agent`) also `agent:<profile>` and, when it passes attachments, `tool:kubeclaw/read_attachment`, and for any of them every declared credential (`credential:<id>`; a `network: none` sandbox has none) and every volume class (`volume:<class>`). An approval that records nothing (written before the record existed, or an agent start whose profile is not stored) is never decidable. Wildcards and the capability hierarchy are included; `can_decide` is computed on every delivery. The FIRST delivery of an approval's arguments to a given delegate writes one `authz_audit` row (principal the OWNER, verb `read`, resource `approval:<approval id>`, verdict `allow`, `via` `delegate:<delegate uuid>`, reason naming the grant id); if that row cannot be written the arguments are not delivered and `can_decide` is `false` in that answer. A caller's own approvals are not on this route (no self view). `404 not_found` (field `user`) for a username that is unknown or not visible with this scope.

### GET /v1/delegated/approvals/:id

Login session only; scope `approvals_read`. The object of the list (`can_decide`, `arguments` and `arguments_sha256` as there). `404 not_found` for an unknown or malformed id and for an approval whose stored owner is not a target the caller can see with this scope (no grant, wrong scope, another target, expired, revoked, delegate turned integration user): one body for all of them.

### GET /v1/delegated/approval-events

Login session only; scope `approvals_read`; no query parameters (any is `400 unknown_parameter`). The [stream protocol](#streams) with: a `snapshot` (`{"items": [...]}`: the visible pending approvals), then `approval.created` and `approval.resolved` frames (the list's objects, `can_decide` and the arguments decided per frame) for approvals of visible owners. The `id` is the stored approval event's decimal id, the same as on [GET /v1/approval-events](#get-v1approval-events). The grant is read again before EACH event is delivered, including the events of a replay (an owner that stops being visible gets nothing, the connection stays open) and at each keepalive, which also re-checks the session (the stream ends with `session_expired` when it fails) and reloads the candidate owners: a grant created while the stream is open starts delivering at the next keepalive. Streams count against the same caps as [GET /v1/approval-events](#get-v1approval-events) (`429 too_many_streams`).

### POST /v1/delegated/approvals/:id/decision

Login session only; scope `approvals_decide`. Body as the owner's route: `{"decision": "approve" | "deny", "arguments_sha256": "<64 lowercase hex>"}` (an unknown field is `400 unknown_field`), the digest taken from the object of a delegate with `can_decide` (the decision is bound to the arguments exactly as an owner's: `409 arguments_mismatch`). Foreground and parked approvals both. Checks, in this order: `403 session_required` (before any input check: an API key that also sends an unknown parameter is `403`, not `400`); the strict input (`400 unknown_parameter`, `invalid_content_type`, `invalid_json`, `unknown_field`, `missing_field`, `invalid_body`); the approval is loaded by id; the caller needs an active grant with `approvals_decide` on the approval's STORED owner, and an unknown id, no grant, a grant without the scope, an expired or revoked grant, a delegate turned integration user and the caller being the owner all answer the one `404 not_found` of a missing id; the caller's own effective grants must cover `invoke` on every resource the owner's call needed, as the gate recorded them on the approval (tool, capability tool or sandbox; agent profile; every credential; every volume class; an approval without the record is never delegate-decidable; see [GET /v1/delegated/approvals](#get-v1delegatedapprovals)) or the answer is `403 tool_grant_required`, for approve and deny alike (the approval is read-only to that delegate); `400 invalid_decision`; an approval that is no longer pending (also a `pending` row whose gate is gone and that is not parked, and a parked request past its deadline: `status` `expired`) is `409 not_pending` with `{"status": ...}`; the argument-delivery audit row of the (delegate, approval) pair is written before deciding (once per pair), and a decision whose row cannot be written is `500` and decides nothing; the first decider wins, the owner and the delegate included. `200` is the recorded object (as the list's, `can_decide` `false`, `resolution` `delegate`, `decided_by`), **Residual windows.** A parked decision re-reads the grant inside its own UPDATE (atomic with the write). A foreground decision re-checks the grant inside its own UPDATE as well. The delegate's own tool grant is a policy lookup and is not atomic with the write on either path.

The decision is recorded as a delegate's: `authz_audit` row on `approval:<tool>` with the OWNER as principal and `via` `delegate:<delegate uuid>`; `approval_request.resolution` `delegate` with the delegate and the grant id stored on the row; the turn or run then proceeds exactly as after an owner decision. The owner's `ApprovalResolved` frame carries `resolution` `delegate`, a parked request's resolved notice says only `... was approved (by an approver).` (no name: it may sit in a shared conversation; the owner reads `decided_by` on the approval object), and the model is told only `The user's designated approver declined this tool call.` for a deny (audit reason `delegate_denied` for a foreground deny); it is never given a name. An operator's `POST /admin/approvals/:id/deny` is unchanged and still the only thing an operator who is not a delegate can do.

A `link_device` approval is never decided by a delegate: the answer is `403 approval_owner_interactive_only` (a delegate without the tool grant still gets `403 tool_grant_required` first). A delegate can still see it in the lists.

### GET /v1/delegated/activity/turns

Login session only; scope `activity`. The mirror of the owner's `GET /v1/activity/turns` (the delegated side has no single-turn read). The activity list of the visible targets (`?user=<username>` narrows; `conversation=<uuid>`; `limit` 1 to 500, default 100, and `cursor`), live entries first, then newest first, as `{"epoch", "items": [...], "next_cursor": ...}` with `user` on every entry; the list is a snapshot of the in-memory hub, so an entry that ends between two pages can repeat or be missed. (The owner's list pages the same way.) Entries are ALWAYS at `level: "status"`: never detail, whatever the instance allows and even when the caller is also an operator (on these routes the caller acts as a delegate), and its approval events carry no approval `id`. The caller's own entries, roster membership and operator rights do not count here. One read audit row per target is written at the request (see "Every delegated read is audited" above); the status level itself carries no argument audit. `404 activity_disabled` while the activity hub is off.

### GET /v1/delegated/activity/events

Login session only; scope `activity`. The stream of [GET /v1/activity/events](#get-v1activityevents) (its ids, replay and events), restricted to entries owned by visible targets, at the status level, each frame with `user`; `?user=` and `?turn=` narrow, any other parameter is `400 unknown_parameter`. The grant is read again before each frame and at each keepalive (which also re-checks the session and sends a fresh `snapshot` when the visible owners changed). A replay is judged by the grants as they are now. After a lag the stream sends `reset` and a `snapshot` built from the grants as they are then; a failed reload leaves the stream open with nothing visible until a reload succeeds.

### GET /v1/delegated/runs

Login session only; scope `runs_read`. `?user=<username>` narrows; `limit`/`cursor`. API-started agent runs and direct tool calls of the visible targets, newest first: what the target sees on `GET /v1/agent-runs` and `GET /v1/tool-calls` (runs on the system `kubeclaw-api` channel instance only; chat-started and scheduled runs are not served, as on the owner routes). This is deliberately ONE collection where the owner has two: each item says which with `kind` (`agent_run` or `tool_call`). Each item is the owner's list item of its kind plus `kind`, `terminal` (whether the run has ended) and `user` (a user reference); instants are in the one timestamp format. A direct tool call shows its tool NAME, `status`, timestamps, `deadline_at`, `approvals`, `api_key`, `bound_task` and `subject` (the owner's list item keys; the subject by id only) only: its arguments and its result are withheld (and so is its pending approval id). No `wait`, no cancel, no delete.

### GET /v1/delegated/runs/:id

Login session only; scope `runs_read`. One run of a visible target: for `kind: "agent_run"` the owner's full view (`task`, `result`, `result_source`, with `kind`, `terminal` and `user`; never `pending_approval_id` or `last_approval`: a delegate gets no id that leads to a call's arguments; the task text and the result preview are model or user text and can quote content, accepted in D6); for `kind: "tool_call"` the list item above. `404 not_found` for an unknown, malformed or invisible id (one body).

### GET /v1/delegated/audit

Login session only; scope `audit_read`. The `authz_audit` rows whose principal is a visible target, newest first. `?user=<username>` narrows to one target (`404` when unknown or not visible); without it the rows of every target the caller's grants cover for `audit_read`, and an empty set is an empty page. Paging and filters are those of [GET /admin/audit/authz](#get-adminauditauthz): `limit`/`cursor` (keyset on the row id), `verdict=allow|deny` (`400 invalid_verdict`), `resource=` (exact match), `since=` (inclusive) and `until=` (exclusive), RFC 3339 (`400 invalid_since`, `invalid_until`); the principal restriction is applied in SQL and is not a filter. Each item has the operator row's fields (`id`, `resource`, `verb`, `verdict`, `reason`, `turn_id`, `via`, `rationale`, `agent_run_id`, `created_at`) with the target's `user` label (`{id, username, integration}`) in place of `user_id`/`username`.

Principal match only: a row that merely mentions the target (an operator's `admin:access_grants` row, whose principal is the operator) is not returned. Rows written about the target by delegates have the target as principal and ARE returned, so an auditor sees who decided or read: decision rows (`approval:<tool>`, `via` `delegate:<uuid>`) and the argument-delivery rows (`approval:<approval id>`, verb `read`, `via` `delegate:<uuid>`). `authz_audit` holds no tool arguments or results; `rationale` is model text (untrusted) and `resource` names a tool, capability, sandbox or approval, never an argument body. A row with no principal is never returned.

## Registration

The install-wide policy for never-seen OIDC sign-ins (modes `open`, `closed`, `approval`, plus optional group and
verified-email-domain gates). It takes effect on the next never-seen sign-in; existing users are never re-evaluated. `admin:registration` is a sensitive grant: setting `open` admits new active principals.

### GET /admin/registration

Grant `admin:registration`, read. Answers `{"mode", "allowed_groups", "allowed_email_domains", "pending_max", "updated_at", "updated_by"}`
(`updated_by` is a user reference, `{"id", "username", "integration"}`, of the acting admin, or `null` for the seeded default `open` / `1000`).

### PUT /admin/registration

Grant `admin:registration`, admin. Body `{"mode": "open|closed|approval", "allowed_groups": [..], "allowed_email_domains": [..], "pending_max": N}`.
`mode` and `pending_max` are required; unknown fields are refused. This is a full-document replace: omitted lists clear the gate.
Answers the stored document (same shape as `GET`).

Normalisation: lists are trimmed and de-duplicated (first occurrence wins) before the bound of 64 entries; each entry is 1 to 253 bytes.
Groups keep their case and must be non-empty after trimming. Groups must not contain control characters. Domains are lowercased and may contain only `a-z`, `0-9`, `.` and `-` (punycode for IDNs), with no
leading or trailing `.`; wildcards such as `*.corp.com` are refused (matching is exact). `pending_max` is
`1..=100000` (any non-integer or out-of-range number is a `422` on `pending_max`); lowering it below the current pending count leaves existing pending users alone and only affects new arrivals.

An invalid value is `422 {"code": "invalid_registration_policy", "field": "<field>", "message": "<field>: ..."}`:

| `field` | Refused when |
|---|---|
| `mode` | not exactly `open`, `closed` or `approval` (case-sensitive) |
| `allowed_groups` | an entry is empty after trimming, over 253 bytes or contains a control character, or more than 64 distinct entries |
| `allowed_email_domains` | an entry is empty, over 253 bytes, has a character outside `a-z0-9.-` (after lowercasing; this covers `@`, wildcards and non-ASCII), starts or ends with `.`, or more than 64 distinct entries |
| `pending_max` | outside `1..=100000` |

A body that is not a JSON object of the right shape is refused and nothing is applied: a missing `mode` or `pending_max` is `400 missing_field`, a non-numeric `pending_max` `400 invalid_body`, an unknown field `400 unknown_field`. Writes one `authz_audit` row (resource `admin:registration`, verb `admin`, the acting admin
as principal, reason `mode=..;groups=..;domains=..;pending_max=..`).

## Conversations

Grant `admin:conversations` (Read for the list, Admin for the changes). Conversations are created by channel adapters; these routes
let an operator find them, bind legacy ones to a user, and erase them. The `ref` returned is the adapter's `conversation_ref` and is
visible to admins only.

### GET /admin/conversations

Read. Query: `channel_instance` (channel instance id), `user` (the owner's username; an unknown one is `404 not_found` naming `user`), `unowned=true`
(conversations with **no** owner: legacy ones, and those created on schemes other than `oidc_jwt`; with `user` it is `400 conflicting_parameters`), `ref` (exact `conversation_ref`), plus
the usual `limit` and `cursor`. Returns a page of `{id, channel_instance, ref, user, created_at, retention_hold}`, where `user` is the owner as a user reference or `null` (unowned) and `retention_hold` is a boolean.
`kubeclaw-admin conversation ls [--channel-instance ID] [--user USER | --unowned] [--ref REF]`.

### GET /admin/conversations/:id

Read. Returns one `{id, channel_instance, ref, user, created_at, retention_hold}`, the same row the list shows. `400 invalid_id` (field `id`) if the id is
not a UUID; `404 not_found` for an unknown id. `kubeclaw-admin conversation get <id>`.

### DELETE /admin/conversations/:id

Admin. `204` once the conversation is erased (the same erase as `ChannelService.DeleteConversation`: messages, summaries, attachment
links, unreferenced blobs, conversation-derived task and schedule text), after cancelling its running and queued turns.
`400 invalid_id` (field `id`) if the id is not a UUID; `204` again for an id that is gone or never existed; `409 conversation_busy` if the turn slot
cannot be taken in 10 seconds (retry). `kubeclaw-admin conversation rm <id>`.

### PUT /admin/conversations/:id/owner

Admin. Body `{"username": "alice"}`. Binds a conversation that has **no owner** to that user; `200` with the conversation object (`user` is the new owner). It is never a transfer:
`409 conversation_already_owned` if the conversation already has an owner. `404 not_found` for an unknown conversation or username.
`422 owner_not_allowed` if the target is the anonymous principal, a service principal, or any user that is not active (disabled, or
an erased tombstone), and `422 owner_not_allowed` (field `id`) if the conversation's channel instance does not verify with
`oidc_jwt`: ownership never binds elsewhere, where it would lock out every sender in the room. `kubeclaw-admin conversation set-owner <id> <username>`.

### PUT /admin/conversations/:id/hold

Admin (`admin:conversations`). Body `{"hold": true}` or `{"hold": false}` (any other key is refused); `200` with the conversation object (as `GET /admin/conversations/:id`). A held
conversation is never erased by conversation retention; manual erase, `DeleteConversation` and user erase ignore the hold. Idempotent: only a
change writes an audit row (resource `conversation:<id>`, verb `admin`, `via` `admin`, reason `retention_hold false -> true`).
`400 invalid_id` (field `id`) for an id that is not a UUID; `404 not_found` for an unknown id. `kubeclaw-admin conversation hold <id>` and
`kubeclaw-admin conversation unhold <id>`.

### GET /admin/retention/conversations/preview

Read (`admin:conversations`). Query `days` (`1..=3650`: a hypothetical uniform age for every conversation in scope, per-instance overrides
ignored; absent: the effective policy per instance, its `conversation_retention_days` else `KUBECLAW_RETENTION_CONVERSATION_DAYS`) and
`channel_instance` (narrows the scope). Returns `{days, channel_instance, total, held, would_delete, oldest_last_activity,
newest_last_activity, upper_bound}`: `total` counts the conversations idle past the cutoff including held ones, `would_delete` is `total - held`
and an upper bound (the pass also skips busy conversations, open approvals, running tasks, agent runs and conversations with a live schedule), the two timestamps range over the
`would_delete` conversations (`null` when there are none). `400 invalid_days` for a bad `days`, `400 unknown_parameter` for an unknown parameter; `404 not_found` (field
`channel_instance`) for an unknown instance. `kubeclaw-admin retention conversations [--days N] [--channel-instance ID]`.

## API keys

Admin API keys (`kcak_` followed by 43 base64url characters). Two sets of routes, one set of rules:

- **The caller's own keys, `/v1/api-keys`** (no grant): [`GET /v1/api-keys`](#get-v1api-keys), [`POST /v1/api-keys`](#post-v1api-keys), [`GET /v1/api-keys/:id`](#get-v1api-keysid) and [`DELETE /v1/api-keys/:id`](#delete-v1api-keysid). A session or a key may list, read and revoke; only a session may create. A key of another user is `404 not_found` (field `id`), as a missing one.
- **An operator acting on a user, `/admin/users/:username/api-keys*`**: needs `admin:users` (`read` for the `GET` routes, `admin` to create or revoke), **even for the operator's own keys**: a caller without the grant gets `403 forbidden` there (before the user's existence is revealed, so also for a user that does not exist), and uses `/v1/api-keys` instead. Creating a key for another user passes the escalation guard; revoking all keys of a user is only here.

Only human users have keys (`400 api_key_unsupported_user` otherwise). The key objects have the same keys on both sets of routes.

A key row is `{id, name, prefix, approvals, tools, created_at, expires_at, last_used_at, revoked_at}` (`tools` is the scope of a tool-call key, `null` for an ordinary key): `prefix` is the first 8
characters of the random part, for recognising a key; the plaintext and its hash are never returned again.
`last_used_at` is recorded at most once a minute.

### POST /v1/api-keys

No grant; a login session (a key is `403 api_key_cannot_mint`). Body, rules, response and errors as [`POST /admin/users/:username/api-keys`](#post-adminusersusernameapi-keys) for the caller as the key's user (an approvals key is always allowed here: it is the user's own act). `kubeclaw-admin api-key create` without `--username`.

### GET /v1/api-keys

No grant; a session or a key. The caller's keys as a page ordered by `(created_at, id)`; `limit`, `cursor`. `kubeclaw-admin api-key list`.

### GET /v1/api-keys/:id

No grant; a session or a key. One of the caller's keys, or `404 not_found` (field `id`); a malformed id is `400 invalid_id`.

### DELETE /v1/api-keys/:id

No grant; a session or a key. Revokes the caller's key: `204`, repeatable for an existing key; `404 not_found` (field `id`) otherwise. Audited without the key. `kubeclaw-admin api-key revoke --id` without `--username`.

### POST /admin/users/:username/api-keys

Admin on `admin:users`. Body `{"name": "...", "expires_in_secs": 3600, "approvals": false}`: `name` is 1 to 64 characters without control characters (unique
per user, else `409 api_key_name_taken`); `expires_in_secs` is optional, 60 to 315360000 (ten years), absent = no
expiry; `approvals` is an optional boolean, default `false`: `true` makes the key an approvals key, which the `/v1/approvals` routes and the `/v1/notice-grants` routes accept (see [User approvals](#user-approvals) and [User notice grants](#user-notice-grants)), and only the user themself may set it (`403 approvals_key_self_only` for an `admin:users` holder minting for someone else; an API key can never mint, as above). `kubeclaw-admin api-key create --approvals`. `tools` is an optional array of 1 to 64 distinct tool names (each 1 to 128 characters): it makes the key a **tool-call key**, which authenticates only the [`/v1/tool-calls`](#tool-calls-api) routes, `GET /v1/session`, `GET /v1/tools` and `GET /v1/openapi.json` (every other route answers `403 key_scope`) and starts calls only for the tools it names. The scope narrows and never grants: the user's grants and the API channel's ceiling still decide. A key cannot carry both `approvals` and `tools` (a key that could call a gated tool and approve the call would defeat the approval). `kubeclaw-admin api-key create --tool <name> [--tool <name>...]`. `201 {id, name, prefix, approvals, tools, key, created_at, expires_at}`; `key` is the plaintext, **shown only here**; `tools` is `null` for an ordinary key. Errors:
`400 invalid_name` / `invalid_expiry` / `invalid_tools` (naming the field), `403 api_key_cannot_mint` when the caller authenticated with
an API key (authenticate with a session), `403 escalation_refused` when issuing a key for another user who holds grants
the caller lacks, `409 user_pending` when the user is pending approval, `404 not_found` (field `username`).

### GET /admin/users/:username/api-keys

Read on `admin:users`. A page of key rows ordered by `(created_at, id)`; takes `limit` and `cursor` as every list does.

### GET /admin/users/:username/api-keys/:id

Read on `admin:users`. One key row, or `404 not_found` (field `id`; also for a key id that belongs to another user).

### DELETE /admin/users/:username/api-keys/:id

Admin on `admin:users`. Revokes the key: `revoked_at` is set and the row stays for audit. `204`; idempotent for an
existing key; `404 not_found` (field `id`) otherwise. Creation and revocation are audited without the key.

### DELETE /admin/users/:username/api-keys

Admin on `admin:users` (a user revokes their own keys one by one with `DELETE /v1/api-keys/:id`). Revokes every unrevoked API key of the user in one transaction: `204`, also when the user has no live key, so repeating it is `204`. `404 not_found` with field `username` for an unknown user. The escalation guard of creating a key for another user applies (the caller must hold every grant the user holds and the operator right of every scope of the user's delegated grants, else `403 escalation_refused`); revoking one's own keys skips it. Writes one detail `authz_audit` row in the same transaction (verb `admin`, resource `user:<username>`, reason `revoked <n> api keys of "<username>"`), next to the access check's own row. Login sessions are not touched (a password reset ends them).

## Identities

Grant `admin:users`. An identity links a `(provider, subject)` pair, such as a chat-channel sender, to a user.

### GET /admin/identities

Read. List of identity rows (`user` (a user reference), `provider`, `subject`, `fingerprint_pinned`, `needs_relink`), ordered by
`(provider, subject)`. Filters: `needs_relink=true|false`, `channel_instance=<channel instance id>`. All rows are listed
unless filtered. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### POST /admin/identities

Admin. Body `{"provider": "channel:<instance>", "subject": "...", "username": "...", "fingerprint": "..."}`
(`fingerprint` optional: pins the sender's key). `201` with the identity row. `409 already_linked` if it exists;
`404` for an unknown username (`field: "username"`); `400 invalid_identity`; `403 escalation_refused` unless the
caller dominates the target user.

### GET /admin/identities/:provider/:subject

Read. One identity row, or `404`.

### DELETE /admin/identities/:provider/:subject

Admin. Unlinks. `204`, and `204` again when it is not linked; `403 escalation_refused` as for linking.

### POST /admin/identity-relinks/clear

Admin. Body `{"channel_instance": "<channel instance id>", "native_identity": "..."}` (`native_identity` optional: omit it to
clear a whole instance). Clears `needs_relink`, keeps fingerprints, writes one audit row.

## Registry (tools, capabilities, channel types)

Manifests are JSON documents validated against the manifest schemas; their fields are described in
`docs/tool-author-guide.md`, `docs/capability-author-guide.md` and `docs/channel-adapter-guide.md`. `PUT` is an upsert: `201` when created, `200` when
updated; the body may carry `warnings` (advisories that do not block the write). `DELETE` is `204` (also when the name does not exist); only a channel type answers `409 in_use` (while an instance of it exists), a tool or capability delete never conflicts. Reads need `read`, writes `admin`, on the grant shown.

### GET /admin/registry/tools

Grant `admin:tools`, read. List of tool manifests. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/registry/tools/:name

Grant `admin:tools`, admin. Body: the tool manifest (its `name` must equal `:name`). Returns the manifest. The optional boolean `requires_approval` (default `false`) holds every call of the tool until the user who started the turn answers `/approve <code>` ([tool author guide](tool-author-guide.md#requires_approval)); a non-boolean `requires_approval` is refused with `400`. The optional boolean `parallel_safe` (default `false`) lets calls of the tool run at the same time as other opted-in calls of one model reply ([tool author guide](tool-author-guide.md#parallel_safe)); a non-boolean is refused with `400`. A PUT returns the warnings `parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)` and `parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)` when it cannot take effect. The optional `network` (only `"profile"`; any other value is refused with `400`) declares that the tool needs an operator egress profile binding: until the operator's file binds the tool, every call is refused, and a PUT with no binding for the name returns the warning `network is profile but no egress profile binds tool '<name>'; calls will be refused until one does` ([tool author guide](tool-author-guide.md#11-tools-that-need-raw-network-access)); `GET` returns it only when it is set. The optional `exec` object (default absent: a wrapper tool) makes the tool a command-template tool, run by the platform's executor without a wrapper: `{"argv": [...], "stdin"?, "cwd"?, "timeout_seconds"?, "output_max_bytes"?, "allow_dash"?, "paths"?}` ([tool author guide](tool-author-guide.md#13-command-template-tools-no-wrapper), spec `docs/specs/2026-11-26-v2-exec-templates.md`); a malformed template, a slot the `args_json_schema` does not declare or an `exec.timeout_seconds` not below the Job deadline (`timeout_seconds`, or the background deadline) is refused with a field-specific `400`, and `GET` returns the object unchanged. For an exec tool the `arguments` of an approval (`/v1/approvals`, its SSE stream, the prompt and the parked notice) is an object `{"args": <the call arguments>, "command": [<the rendered argv>], "stdin_sha256": "<hex>" | null}` with the workspace shown as the literal `<workspace>`; `arguments_sha256` digests exactly that text, and a wrapper tool's `arguments` is unchanged. Inside `background`, `background.reporting` (optional boolean, default false; only valid next to `deadline_seconds`) lets the Job post progress notes and spill a large final output through the workload gateway; it adds no field to the task shape. The optional `volumes` list (default absent; `[{"class": "<name>", "path": "/data", "read_only"?: bool}]`, at most 4) mounts managed volumes ([tool author guide](tool-author-guide.md#managed-volumes-volumes), spec `docs/specs/2026-11-26-v2-managed-volumes.md`, section "Managed volumes" below): every class must be registered, naming a class the stored manifest did not name needs `admin:volumes` besides `admin:tools` (`403` otherwise) (likewise a changed `path`, or `read_only` flipped to writable; keeping, removing or tightening an entry needs only the base permission), and a path under a reserved directory, a duplicate class or path, `read_only: false` on a deployment class, `volumes` with `background`, or a `parallel_safe` tool with a writable volume is a `400` `invalid_volume` with `field` `volumes[<i>].<member>`; a deployment-scope entry is stored with `read_only: true`.

### GET /admin/registry/tools/:name

Grant `admin:tools`, read. The manifest, or `404`. `requires_approval` and `parallel_safe` are always present: a stored `false` is returned as false, never omitted.

### DELETE /admin/registry/tools/:name

Grant `admin:tools`, admin. `204`. Repeating it, or deleting a name that never existed, is `204` too.

### GET /admin/registry/capabilities

Grant `admin:capabilities`, read. List of capability manifests, each with a `health` view. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/registry/capabilities/:name

Grant `admin:capabilities`, admin. Body: the capability manifest. Refused when a capability declares a
`workload.namespace` equal to the coordinator's own namespace. An optional `user_credentials` array names operator per_user service templates (at most 16 distinct, valid service names; `400` otherwise).

The manifest fields. The [capability author guide](capability-author-guide.md) is the authority on what each field means
([`uses`](capability-author-guide.md#1-declare-uses), [`identity_claims`](capability-author-guide.md#5c-principal-claims-who-is-the-user),
[`credentials`](capability-author-guide.md#external-credentials), [`user_credentials`](capability-author-guide.md#per-user-credentials),
[`hooks`](capability-server-guide.md#6-hooks), [`endpoint` and `workload`](capability-author-guide.md#5h-deploying-your-capability-with-its-own-chart)); this table only lists what a `PUT` itself checks. Every refusal below is a `400` unless noted. The JSON schema is `crates/proto/schemas/manifest-capability.schema.json`,
and an unknown field is refused.

| Field | Type | Meaning | Refused with `400` when |
|---|---|---|---|
| `name` | string | the capability's name; the `aud` of its identity token | not `^[a-z0-9_]+$`, or `kubeclaw`, or starting `kubeclaw_` or `kubeclaw-`; also (a newly PUT name, including a re-PUT of a stored one) containing `__`, starting or ending with `_`, or longer than 61 characters (`400 invalid_name`, `field: name`) |
| `image` | string | digest-pinned image reference (provenance only, never verified) | not `<ref>@sha256:<64 hex>` |
| `endpoint` | string | the MCP URL the coordinator calls | not a valid URL, or a scheme other than `http`/`https`; with `workload`, see below |
| `credentials` | array of strings | broker catalog ids the capability may be minted tokens for | more than 16 entries, an id absent from the catalog (unless it names an operator service), or an id naming a tunnel or verify-only entry |
| `user_credentials` | array of strings | per-user service templates | more than 64 raw entries (schema `maxItems`), more than 16 distinct names, or a name not matching `^[a-z0-9][a-z0-9-]{0,62}$` |
| `hooks` | array of strings | reserved hook names the capability serves | a name that is not one of the ten reserved hooks (each in its two spellings, including `kubeclaw.on_task_complete` and `kubeclaw.on_tool_call`), or both spellings of one hook |
| `hook_config` | object | per-hook settings keyed by a declared hook name: `budget_secs` (1..=120; the turn hooks, `kubeclaw.on_tool_call` and `on_task_complete`), `mime` (`on_attachment`), `by_handle` (`on_attachment` only: also send attachments above 5 MiB, as a handle; default off; turning it on is logged as `admin registry hook by_handle widened`), `retain` (`on_attachment` only: store the text the hook returns in `_meta["kubeclaw/retain"]` so `kubeclaw/read_attachment` can return it later; default off; turning it on is logged as `admin registry hook retain widened`), `include_text`, `include_rich` (`on_turn_reply` only: send the turn's attachments and links, with the bytes that fit the payload budget; default off; turning it on is logged as `admin registry hook include_rich widened`; a PUT that declares `kubeclaw.on_turn_reply` without it returns the warning `on_turn_reply without include_rich: attachments and links in replies are delivered without this guard's review`, or for a `scope: "all"` hook `mandatory on_turn_reply without include_rich: attachments and links in replies bypass this mandatory review`), `on_error` (`on_turn_pre`, `on_turn_reply`, `on_tool_result` and `on_tool_call`; `on_tool_call` accepts only `budget_secs`, `on_error` and `scope`; declaring `kubeclaw.on_tool_call` makes the PUT return the warning `capability <name> now receives tool arguments: kubeclaw.on_tool_call sees every tool call's validated arguments before the approval prompt` and logs `admin registry hook on_tool_call widened`), `include_content`, `include_metadata`, and `include_result` (`on_task_complete` only: send the finished task's result text, at most 16,000 characters, to the hook; default off; turning it on is logged as `admin registry hook include_result widened`) | a key that is not a declared hook, the same hook keyed in both spellings, a member not allowed on that hook, or a non-boolean `include_result`, `include_rich` on a hook other than `kubeclaw.on_turn_reply` (`hook_config include_rich is only allowed on kubeclaw.on_turn_reply, not {hook}`), a non-boolean `include_rich`, or `by_handle` on a hook other than `kubeclaw.on_attachment` (`hook_config by_handle is only allowed on kubeclaw.on_attachment, not {hook}`), a non-boolean `retain`, or `retain` on a hook other than `kubeclaw.on_attachment` (`hook_config retain is only allowed on kubeclaw.on_attachment, not {hook}`) |
| `approval_tools` | array of strings | tools whose every call needs the user's approval: `"*"` (all model-visible tools) or the capability's own tool names; absent or `[]` gates nothing; `GET` always returns an array ([capability author guide](capability-author-guide.md#5f-1-approval-for-sensitive-tools-approval_tools)) | more than 64 items, duplicates, or an item not matching `^(\*|[A-Za-z0-9_-]{1,64})$` (so no `kubeclaw/` or `kubeclaw.` hook name, no empty string) |
| `parallel_tools` | array of strings | tools whose calls may run at the same time as other opted-in calls of one model reply: `"*"` or the capability's own tool names; absent or `[]` opts nothing in; `GET` always returns an array; a tool also in `approval_tools` runs alone, and a PUT then warns `parallel_tools item {item} is also in approval_tools; gated calls run alone` (not for `"*"` beside specific approval items). Tasks started by overlapping calls are created in completion order ([capability author guide](capability-author-guide.md#5f-2-parallel-calls-parallel_tools)) | more than 64 items, duplicates, or an item not matching `^(\*|[A-Za-z0-9_-]{1,64})$` |
| `tool_timeouts` | object | `{<raw tool name>: <seconds>}`: the `tools/call` timeout of each named tool, whole seconds `1..=3600` (below 120 shortens that tool's calls), up to 256 entries, keys matching `^[A-Za-z0-9_-]{1,64}$`; absent or `{}` keeps the 120 s default for every tool; echoed by `GET` and `PUT` and omitted from `GET` when empty. A value above the operator ceiling (`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`, default 120) is stored as submitted and limited to the ceiling when the call is made ([capability author guide](capability-author-guide.md#5i-what-the-coordinator-sends-you)). A manifest PUT through a coordinator older than this member refuses it | `400` with `code` `invalid_manifest` and `field` `tool_timeouts`: `tool_timeouts names <name>, which tools.allow does not list` (first offender in name order; checked only when `tools.allow` is present). A schema violation (a key outside the pattern, a value that is not an integer from 1 to 3600, more than 256 entries) is a plain `400`. Warnings, in name order: `tool_timeouts.<name> is <value> s, above the operator ceiling <ceiling> s; calls are limited to <ceiling> s`; `tool_timeouts.<name> names a tool the last listing does not contain` (against the last recorded tool surface, none when there is none or it is partial); and, for an `upstream` capability, once: `tool_timeouts on an upstream capability: the broker cuts a call that sends no data for 60 s; send progress notifications at least that often`. The coordinator logs `admin registry tool timeouts changed` (field `tool_timeouts`, the entry count) when the stored set changes |
| `upstream` | object | `{"credential": "<catalog Host entry id>"}`: reach the server through the broker, which stamps that entry's credential; echoed by `GET` and `PUT` ([capability author guide](capability-author-guide.md#5k-1-registering-an-external-mcp-server-upstream)) | `400` with `code` `invalid_manifest` and `field` `upstream`, first match in this order: `upstream credential <id> is not in the broker catalog`; `upstream credential <id> is a <kind> entry; upstream needs a host entry` (anything but a `Host` entry); `endpoint is not a valid URL`; `endpoint <scheme>://<host>:<port> does not match upstream credential <id> (<scheme>://<host>:<port>)` (port defaulting by scheme); `endpoint must not contain userinfo`; `endpoint must not contain a fragment`; `upstream cannot be combined with <field>` for the first of `hooks`, `user_credentials`, `credentials`, `uses`, `identity_claims`, `workload` that is present. A schema violation (a missing, empty or over-63-character `credential`, or another member) is a plain `400` |
| `tools` | object | `{"allow": [...], "pins": {tool: sha256}, "descriptions": {tool: text}}`: which of the server's tools the model may see and call, digest pins, description overrides; a PUT replaces the whole manifest, so absent means no policy, and `{}` equals absent after normalisation (`allow: []` is kept and allows nothing); echoed by `GET` and `PUT` ([capability author guide](capability-author-guide.md#5k-2-controlling-a-servers-tool-surface-tools)) | `400` with `code` `invalid_manifest` and `field` `tools`, first match in this order: `tools.pins names <name>, which tools.allow does not list` (first offender in name order); `tools.descriptions names <name>, which tools.allow does not list`. A schema violation (unknown member, bad name pattern, bad pin value, duplicate `allow` entry, description length) is a plain `400`. Warnings, computed from the last recorded surface read before the put and skipped when there is none or it is partial: `tools.allow names <name>, which the last listing does not contain`; `tools.pins.<name> names a tool the last listing does not contain`; `tools.descriptions.<name> names a tool the last listing does not contain`; `tools.pins.<name> does not match the last listing (<sha256>)`. Always: `approval_tools item <name> names a tool that tools.allow excludes` and `parallel_tools item <name> names a tool that tools.allow excludes` for each named item other than `*` when `allow` lacks it. A manifest-changing PUT clears the recorded surface, so a second PUT before the next probe gets no surface warnings |
| `identity_claims` | object | which principal claims the identity token carries (`username`, `email`, `groups`) | `groups` is an object with neither `prefixes` nor `sources` |
| `uses` | object | gateway access: `llm`, `embeddings`, `chat`, `attachments`, `tasks`, `agents`, `capabilities` | `capabilities` names the manifest's own name, a reserved name (`kubeclaw` and anything starting `kubeclaw_` or `kubeclaw-`), or a capability that is not registered; `agents` is an array of at most 20 entries, each a profile name (profile-name syntax; the profiles need not exist yet) or the object form `{"profile": "<name>", "tools": [..], "scoped": true}` (the `uses.agents` object form: 1 to 64 unique tool patterns, each an exact name, `*`, `<capability>__*`, `kubeclaw/run_agent` or `kubeclaw/sandbox_exec`; one entry per profile in either form; it narrows every capability-started run of that profile and never widens; removing it does not stop runs in flight; `scoped: true` is the operator's guarantee that every background run of that profile has a task target scope: a start while the task has none is `400 target_scope_required`, see INSTALL "Task target scopes"; an object entry must set `tools`, `approvals: true`, `scoped: true` or a combination) that the capability may start through `POST /v1/agent-runs` ([capability author guide 5q](capability-author-guide.md#5q-starting-subagent-runs-post-v1agent-runs)); `uses` denies unknown fields, so a coordinator older than this field (or older than the object form) refuses the manifest (roll every replica first, INSTALL "Operating subagents"). Listing a profile hands the capability that profile's whole tool set (operator review required) |
| `workload` | object | `namespace` and `service_account` of a capability that exchanges a ServiceAccount token | the namespace is the coordinator's own; the endpoint host is not exactly `<service>.<namespace>.svc.cluster.local`, has userinfo, or is an IP address; the pair belongs to another capability (`409`); `403 escalation_refused` when the change would give a ServiceAccount the grants the caller does not hold |

**`hook_config.scope` (mandatory guards).** `scope` is `"granted"` (the default), `"all"` or `"own_runs"` and is allowed only on `kubeclaw.on_turn_pre`, `kubeclaw.on_turn_reply`, `kubeclaw.on_tool_result` and `kubeclaw.on_tool_call` (`hook_config scope is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {hook}`; `own_runs` is allowed only on `kubeclaw.on_tool_call` and `kubeclaw.on_tool_result`, and on `kubeclaw.on_turn_pre` and `kubeclaw.on_turn_reply` it is refused: `hook_config scope own_runs is only allowed on kubeclaw.on_tool_call and kubeclaw.on_tool_result, not {hook}`; any other value: `hook_config scope must be "granted", "all" or "own_runs"`). An `all` guard runs for every principal, including the anonymous principal and unverified-channel senders. An `own_runs` guard runs like a `granted` one, only for the inner calls of runs the capability itself started (never for an ordinary turn, a run the model or another capability started, `POST /v1/tool-calls` or a nested `/mcp` call), and needs `admin:capabilities` only: it is not mandatory, so it adds no warning and no log line. Setting, keeping, changing or removing an `all` hook, replacing a capability that has one (any field) and `DELETE` of one require `admin admin:roles` as well as `admin:capabilities`; so does replacing or deleting a capability whose stored guard has a scope that cannot be read (an unknown value, a value that is not a string, or a `hook_config` entry or value that is not an object), which the registry shows as `{"scope": ""}` and the coordinator treats as a guard that fails closed (it is never called; its tool call is refused, its result or reply withheld or its turn refused). Without the permission the answer is `403` with code `escalation_refused` ("changing a capability with a mandatory (scope all) guard hook requires the `admin admin:roles` permission"). A manifest that declares `user_credentials` together with an `all` guard is `400` with code `mandatory_guard_user_credentials` (field `user_credentials`). Every PUT of a manifest with an `all` hook returns the warnings (each emitted once per mandatory hook) `hook {hook} is mandatory for all principals, including anonymous and unverified-channel senders`, `identity_claims disclose the declared username/email/groups of all principals on verified channels to capability {name} (hook {hook} has scope all)` (only when `identity_claims` is declared non-empty) and `hook {hook} is mandatory and capability {name} declares uses: its own gateway calls run as svc:{name}, which must exist and be active or the guard fails per its on_error` (when `uses` is non-empty); a hook that newly becomes `all` is logged as `admin registry hook scope all set`. An existing `all` hook stays in force if the admin who set it later loses `admin:roles`. What mandatory does not cover: Service-mode `/mcp` calls (a capability acting as itself) are guarded by `on_tool_call` guards, including `all` guards, as the capability's service principal `svc:<capability>` with no channel, and their results by `on_tool_result` guards. What stays open: a capability's own guard never guards its own calls or their results; a guard's `ask` is refused, because a service call has nobody to ask; a guard's notice on a nested result is dropped; no `/v1/messages` guard sees a service call; `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the old skip for both phases; and a guard's own chain of `/mcp` calls is bounded (hop limit 2, `guard_chain_too_deep`, and a guard must call through the delegation it was handed or is refused `guard_hops_required`). On `/mcp`, `on_tool_call` runs before the callee is dialled and `on_tool_result` after it answers (both with `turn_kind: "gateway"`). A mandatory (`scope: "all"`) `kubeclaw.on_turn_reply` guard reviews every model reply. It does not review capability notices (`kubeclaw/notice`): those are capability-authored, sanitised and attributed text that does not pass through `on_turn_reply`. An anonymous sender reaches a guard only if an `llm_turn` quota bucket exists for the anonymous principal or the channel instance; otherwise the turn is refused before any hook runs. Disabling or retiring the service principal `svc:<capability>` makes an `all` guard that declares `uses` follow its `on_error`: an open guard is skipped (with a warning in the coordinator log, not visible to the user), a closed guard refuses every covered operation. `on_attachment`, `on_turn_post` and `on_task_complete` stay grant-scoped, and `seed-e2e-fixture` (the env-gated test-only writer, exempt from the `admin:roles` check) and direct database edits are operator-trusted: `seed-e2e-fixture` resets `hook_config` to `{}` so it can clear an `all` scope (it never sets one), and a direct database edit can clear or set it.

These are the checks at `PUT` time. They are not re-run later, so a Service renamed or a catalog entry removed after the `PUT` is not noticed here.
A manifest with neither `workload` nor `upstream` gets the scheme check and, when the host is not a cluster service name or is an IP literal, the warning `endpoint host <host> is not a cluster service name: the KubeClaw identity token for this capability is sent to it; register an external server with upstream` (a warning, not a refusal, so existing deployments keep working); give it a fully qualified `<service>.<namespace>.svc.cluster.local` host anyway, because the coordinator's
resolver has no search domains and a short name fails at call time.

### GET /admin/registry/capabilities/:name

Grant `admin:capabilities`, read. The manifest and its health, or `404`.

### GET /admin/registry/capabilities/:name/tools

Grant `admin:capabilities` (read). The tools the health prober last saw the capability's server list, as the probe identity listed them, with the
policy's verdict for each. `404` `not_found` for an unknown capability; a known capability with no recorded surface answers
`{"checked_at": null, "changed_at": null, "partial": false, "tools": []}`.

```json
{"checked_at": "2026-11-09T10:00:30.000Z", "changed_at": "2026-11-09T09:12:00.000Z", "partial": false,
 "tools": [{"name": "echo", "sha256": "<64 hex>", "status": "admitted", "reason": null, "description": "Echo the text back.", "title": "Echo", "annotations": {"readOnlyHint": true}},
           {"name": "sleep", "sha256": "<64 hex>", "status": "dropped", "reason": "not_allowed", "description": "...", "title": null, "annotations": null}]}
```

`checked_at` is the health row's `last_ok_at` and is advisory (it may be non-null while the surface is null or older); `changed_at` is when the recorded
surface last changed. `status` is `admitted` or `dropped`; `reason` is `reserved_name`, `invalid_name`, `duplicate`, `not_allowed` or `pin_mismatch`
and null when admitted. `description` is the server's own text cut to 2048 characters. `title` is the server's MCP `title` cut the same way and `annotations` the server's MCP `annotations` object as listed; both are `null` when the server listed none (and `annotations` when it is over 4096 bytes serialized), both are untrusted hints for display, and neither is part of `sha256` or of any pin. The surface's `changed_at` moves once on the first probe after the upgrade that added these fields, and whenever a server changes only a tool's `title` or `annotations`; pins are unaffected. `partial` is true when the listing was not the server's whole listing. A cross-capability name `collision` is not recorded, so it
does not appear; a hook-named tool (`kubeclaw/...`) DOES appear, as `dropped` / `reserved_name`. `kubeclaw-admin registry tools <name>` prints this as a table.

A pin that no longer matches writes a `capability.tool_drift` audit row (verb `admin`, resource `capability:<name>`, reason `capability.tool_drift tool=<name> expected=<pin> seen=<sha256>`) when the prober stores the changed surface.

Accepted limits: any manifest-changing PUT clears the recorded surface, so the next probe re-audits a still-wrong pin once; if writing the drift audit row fails after the surface is stored, that audit is lost (failures only log); collisions are not shown in the admin view, `reserved_name` entries are; another coordinator replica may write a surface judged under the previous policy for up to one probe interval after a PUT, which can cause one spurious drift audit; a partial listing that drops a still-wrong pinned tool and a later listing that restores it re-audits once.

The workload gateway's `/mcp` `tools/call` adds these refusals (all `403`, `permission_error`, audited): `outside_run_scope` (the call is made inside an agent run and the qualified tool is not among the run's `effective_tools`; the direct tool-call profile is exempt) and `outside_key_scope` (the run was started with an API key whose `tool_scope` omits the tool), both before the breaker and the charge and relaxed to an allow audit row by `KUBECLAW_GATEWAY_RUN_SCOPE=audit`; `guard_hops_required` (a service-mode call, or a task-mode call on a task delegation fetched with the capability's own service token (depth 1), from a capability that declares an `on_tool_call` or `on_tool_result` hook of any scope, granted guards included, made with a token that carries no `guard_hops` claim, i.e. its own service token (or that task delegation) rather than the delegation a guard was handed; `403`, audited, before the charge; not applied in turn mode and only while `KUBECLAW_GATEWAY_SERVICE_GUARDS` is `on`), `guard_chain_too_deep` (an `isError` result, audited and counted as a tool exit: the call's `guard_hops` is above 2, refused before any guard runs), `tool_not_allowed` (the capability's `tools.allow` omits the tool; no quota consumed) and `tool_pin_unverified` (the tool is pinned and a fresh listing did not match it, could not be fetched or took over 4 seconds, so a pinned call to an unreachable capability ends here; refused before the charge, so no quota unit is spent). The check verifies the first entry of that name in the listing as fetched (an incomplete listing is not distinguished), and the server can change between the verifying listing and the call (time-of-check to time-of-use).

### DELETE /admin/registry/capabilities/:name

Grant `admin:capabilities`, admin. `204`. Repeating it, or deleting a name that never existed, is `204` too. The service principal is retired first, so a repeat still retires.

### GET /admin/registry/channels

Grant `admin:channels`, read. List of channel type manifests. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/registry/channels/:name

Grant `admin:channels`, admin. Body: the channel manifest (`type` equals `:name`; `credential_mode` is `local` or
`brokered`; `allowed_entries` is the catalog entries instances of the type may be issued tokens for).

The name `api` is reserved for the agent runs API's system channel type: `PUT` and `DELETE /admin/registry/channels/api` are `409 reserved_channel` ([Agent runs API](#agent-runs-api)).

### GET /admin/registry/channels/:name

Grant `admin:channels`, read. The manifest, or `404`.

### DELETE /admin/registry/channels/:name

Grant `admin:channels`, admin. `204` (repeatable); `409 in_use` while an instance of the type exists.

## Sandboxes

Exec sandboxes the model may run commands in through `kubeclaw/sandbox_exec` (spec `docs/specs/2026-11-26-v2-sandbox-exec.md`; field reference and guard rules in the [tool author guide](tool-author-guide.md#14-sandboxes-model-written-commands)). Grant `admin:sandboxes`: read for `GET`, admin for `PUT` and `DELETE`. This grant is separate from `invoke sandbox:<name>`, which lets a user's turns call a sandbox; neither implies the other. A sandbox is stored as `{name, image, description, commands, network, credentials, runtime_class, limits, approval, warm, run_as, volumes}` (the manifest document; `runtime_class`, `warm`, `run_as` and `volumes` are absent when not set) with every default made explicit. It carries no timestamps.

### GET /admin/sandboxes

Grant `admin:sandboxes`, read. A page of sandboxes (the usual `limit` and `cursor`), by name.

### PUT /admin/sandboxes/:name

Grant `admin:sandboxes`, admin. Body: the manifest; its `name` must equal `:name`. `201` when created, `200` when updated, with the stored sandbox plus `warnings` (always present, possibly empty): an interpreter or shell in an `approval: always` allowlist (the approval prompt is then the only control), more than 16 sandboxes registered (only 16 are offered per turn), `limits.work_mib` above the operator ceiling, `network: profile` with no egress profile bound to `sandbox:<name>` or bound to another image.

`warm` (optional, absent when not set) makes the sandbox keep one pod per conversation, or per background task (spec `docs/specs/2026-11-26-v2-warm-sandboxes.md`, `docs/specs/2026-12-23-v2-task-workspaces.md`; [tool author guide](tool-author-guide.md#warm-sandboxes-warm-and-approval-first_use)): `{"idle_seconds": 900, "max_seconds": 3600}`, with `idle_seconds` from `60` to `max_seconds` (default 900) and `max_seconds` from `300` to the operator ceiling `KUBECLAW_SANDBOX_WARM_MAX_SECONDS` (default 3600, at most 14400); the stored value always has both fields. `scope` is `conversation` (the default, never stored) or `task`: a task-scoped pod is shared by the sibling background runs of one task and stopped when the task ends. Its stored value is `{"idle_seconds", "max_seconds", "scope": "task"}`; its `max_seconds` is checked against `KUBECLAW_SANDBOX_WARM_TASK_MAX_SECONDS` (default and ceiling 86400, from `300`) and defaults to that ceiling when unset. A `warm.scope` other than `conversation` or `task` is refused (`warm.scope`). `approval` also accepts `first_use` (asks the first time each command is used in a pod). Refused as `invalid_sandbox`: `warm` together with `credentials` (`field: warm`, no long-lived tokens in a pod); `approval: first_use` without `warm`, with `commands.mode: any`, or with an interpreter or shell in the allowlist (`field: approval`); a `warm` field outside its bounds (`warm.idle_seconds`, `warm.max_seconds`). Registering `warm` works whether or not `KUBECLAW_SANDBOX_WARM` is on; with it off the sandbox runs per call.

`volumes` (optional, absent when not set) has the shape and rules of a tool manifest's `volumes` (spec `docs/specs/2026-11-26-v2-managed-volumes.md`; [tool author guide](tool-author-guide.md#managed-volumes-volumes)) and may use exactly `/work` as a `path`, which replaces the ephemeral work directory with the volume (files persist across calls and conversations). Naming a class the stored sandbox did not name needs `admin:volumes` besides `admin:sandboxes`; `volumes` together with `warm` is a `400` `invalid_sandbox` (`field: volumes`) unless `warm.scope` is `task`. A task-scoped warm sandbox may declare only `task` and `deployment` classes (`field: volumes[<i>].class` otherwise; a `principal` or `conversation` volume must not be held by a pod), and may use a task volume at `/work`; a deployment class stays read-only.

A refused manifest is a `400` with `{"code": "invalid_sandbox", "field": "<dotted path>", "message": "..."}`, for example `{"code": "invalid_sandbox", "field": "commands", "message": "commands.mode \"any\" lets the model run any program in the image; it requires approval \"always\" or a runtime_class"}`. `field` is the offending manifest path (`commands.allow`, `credentials`, `limits.cpu`, `name`); it is absent only when a schema error has no location. The guard rules are: `mode: any` needs `approval: always` or a `runtime_class`; an interpreter in the allowlist with `approval: never` needs a `runtime_class`; `credentials` need `network` `broker` or `profile` and `approval: always`, name only catalog credentials or operator services, and never a tunnel or verify-only entry; the image is pinned by digest. Without the `admin:sandboxes` admin grant: `403`.

### GET /admin/sandboxes/:name

Grant `admin:sandboxes`, read. The sandbox, or `404`.

### DELETE /admin/sandboxes/:name

Grant `admin:sandboxes`, admin. `204`. Repeating it, or deleting a name that never existed, is `204` too. A turn that listed the sandbox before the delete has its next call refused (`no such sandbox`).

An approval for a sandbox call has the approval source `sandbox` (`source.kind`) on `/v1/approvals` and `/admin/approvals`; its `arguments` is the canonical call `{sandbox, argv, stdin, cwd, timeout_seconds, settings}` (the argv already resolved to the absolute path) and its `reasons[].kind` includes `sandbox_approval` (plus `egress_profile` when a bound profile requires approval).


## Tool output rules

Operator-managed rules that redact, or withhold, text matching a literal or a regex in the output of the tools they name (spec `docs/specs/2026-11-29-v2-tool-output-rules.md`). Grant `admin:tool_output_rules`: read for `GET`, admin for `PUT` and `DELETE`; `admin:*` also implies it, and no other grant does. A rule is `{name, matcher: {kind, value}, action, tools, label, rich, enabled, apply_to_nested, created_at, updated_at}`. The matcher value is returned as stored to a reader of the grant. A write takes effect on the next tool result of the replica that answered (other replicas converge within seconds).

### GET /admin/tool-output-rules

Grant `admin:tool_output_rules`, read. A page of rules (the usual `limit` and `cursor`), by name. Each rule also carries `hits`: the matches since the answering replica started (a counter per rule that is never a metric label).

### GET /admin/tool-output-rules/:name

Grant `admin:tool_output_rules`, read. The rule with `hits`, or `404` `not_found`.

### PUT /admin/tool-output-rules/:name

Grant `admin:tool_output_rules`, admin. Body `{name, matcher: {kind, value}, action, tools, label?, rich?, enabled?, apply_to_nested?}`; `name` must equal `:name`. `201` when created, `200` when updated, with the stored rule plus `warnings` (always present, possibly empty): a `tools` entry that names an unregistered capability or registry tool, and a `withhold` rule with `rich: drop`. A refused rule is a `400` `{"code": "invalid_rule", "field": "<path>", "message": "..."}` (`field` is `name`, `matcher.kind`, `matcher.value`, `action`, `tools`, `tools[<i>]`, `label`, `rich`, `enabled`, `apply_to_nested` or an unknown field's own name); a 101st rule is `409` `too_many_rules`. Each write records one `authz_audit` row (verb `admin`, resource `tool_output_rule:<name>`, reason `created`, `updated: <changed field names>`, `unchanged` (an idempotent PUT that changes nothing still writes its row) or `deleted`; never a value).

Body fields and limits, as the server enforces them: `name` 1 to 64 characters from `a-z`, `0-9`, `_` and `-`, equal to `:name`. `matcher.kind` is `literal` or `regex`; `matcher.value` is 1 to 1024 bytes and, for `regex`, must compile (a regex error message is the regex engine's own text and never repeats the value otherwise). `action` is `redact` or `withhold`. `tools` is a list of 1 to 64 tool names (each 1 to 128 characters from `A-Z`, `a-z`, `0-9`, `_`, `.`, `/`, `:` and `-`), sorted and de-duplicated on store; `*` is only allowed alone (`["*"]`). `label` is optional (default none), 1 to 40 characters from `A-Z`, `a-z`, `0-9`, space, `_` and `-`; `null` means none. `rich` defaults to `keep` (the other value is `drop`). `enabled` defaults to `true`. `apply_to_nested` (boolean, default `false`, always present on a read; a PUT that omits it stores `false`) opts the rule in to nested results: a capability's `/mcp` result forwarded through the workload gateway to its caller. A rule without it never touches a nested result; every rule, flagged or not, still applies to model-facing results (the flag is ignored there), and a change to it appears in the audit reason as the field name `apply_to_nested`. Unknown fields are refused. At most 100 rules may exist and disabled rules count toward the limit (`409` `too_many_rules`); the set of enabled rules must also compile together, else `400` `invalid_rule` on `matcher.value`.

### DELETE /admin/tool-output-rules/:name

Grant `admin:tool_output_rules`, admin. `204`. Repeating it, or deleting a name that never existed, is `204` too. DELETE always works: it is the way back when the stored set cannot be edited (see "Rule set size" below).

### What a rule does

A rule applies to the text blocks of a tool result (text `resource` blocks, including the `uri` that names their attachment, and a `resource_link`'s `uri`, `title` and `name` included; a secret split across two blocks is not matched) that name a tool in `tools` (`["*"]` means every tool), before the model, the channel or a task row sees it. A `redact` rule replaces every match with `[redacted]`, or `[redacted: <label>]` when the rule has a `label` (the label is shown to the model and to viewers: it is not a secret). A `withhold` rule replaces the whole result with the error text `tool output withheld` (it names no rule, tool or count). `rich: drop` also removes the non-text blocks (images, audio, resources) of a result a rule matched; a result with only non-text blocks never matches. Images, audio, blob (binary) resources, files and attachment bytes are never scanned. A result already stored but not yet delivered is not rescanned when a rule is added or changed (cancel or delete the task to stop it), and each hit writes one audit row inline, so a `*` rule that matches often adds one insert per hit.

Order: rules run first, then `on_tool_result` guards see the redacted text (never a redacted span or a withheld original); a guard's `replace` text is filtered again before it is applied. Rules are not retroactive: a write applies to results produced after it, and stored results, conversation history and delivered task results keep what they held. A result stored by a task writer is filtered once, when stored; at delivery only the spill preview (the first 16 000 characters of a Job's spilled output file, including for `core_text` results) and a guard `replace` text are filtered again. A capability's `progress_note` text (the notes shown by `task_status` and `list_tasks`, and task events) is not filtered.

Where it shows: `result_filtered` on the task views, and `filtered` on `tool.finished` in [Activity](#activity) (the activity `result_text` is the redacted text). Both carry the status only. The model never sees a flag. Capabilities see a boolean only: `filtered` in the `kubeclaw.on_tool_result` arguments and `_meta["kubeclaw/filtered"]` on a nested `/mcp` result the rules changed (capability author guide 5n-1 and 5a). For a task its capability cancelled, `result_filtered` is what the rules did to the cancel reason.

### Rule set size

The enabled rules are compiled together. The check of the whole candidate set (the stored rules with this PUT applied) runs inside the store's transaction under the same lock as the write, so concurrent PUTs cannot together make the stored set uncompilable; an over-large set is refused `400 invalid_rule` (`field: matcher.value`) and the message names the number of enabled regex (or literal) rules. Unicode counted repeats such as `\w{n}` or `\d{n}` are expensive in the regex set (about 83 rules of `\w{16}` exhaust the size limit). Write `[A-Za-z0-9_]{16}` or `(?-u:\w){16}` instead. If the stored set is already over the limit by more than one rule, a PUT that only disables a rule can itself be rejected; DELETE always works, so delete rules until the set fits. A stored rule that cannot be compiled withholds the tools it names (fail closed) and is counted in `kubeclaw_tool_output_rule_build_errors_total`. A refresh that fails to read the stored rules keeps the replica's last good rules and is counted in `kubeclaw_tool_output_rule_refresh_failures_total`.

## Volumes

Managed volume classes (spec `docs/specs/2026-11-26-v2-managed-volumes.md`): persistent PVC storage that tools and per-call sandboxes mount through a `volumes` list. A class has a `scope`: `deployment` (the operator's own existing PVC, `claim`, always mounted read-only), `principal` (one coordinator-created PVC per user) or `conversation` (one per user per conversation). Grant `admin:volumes`; widening the `volumes` of a tool or sandbox manifest (naming a class it did not name, changing an entry's path, or flipping `read_only` to writable) also needs `admin:volumes`, besides `admin:tools` or `admin:sandboxes` (keeping, removing or tightening an entry does not). A refused class is a `400` with `{"code": "invalid_volume", "field": "<member>", "message": "..."}`.

### GET /admin/volumes

Grant `admin:volumes`, read. A page of classes (the usual `limit` and `cursor`), by name.

### PUT /admin/volumes/:name

Grant `admin:volumes`, admin. Body: `{name, scope, size_mib?, storage_class?, idle_days?, claim?, retain_seconds?, description?}`; `name` must equal `:name`. A `task` class (a volume that lives as long as one background task) requires `size_mib` and takes `storage_class` and `retain_seconds` (`0` to `86400`, default `0`: how long the volume is kept after its task ended; the stored value is absent when `0`); it takes no `idle_days` and no `claim`, and `retain_seconds` is refused for every other scope. A `principal` or `conversation` class requires `size_mib` (64 up to `KUBECLAW_VOLUME_MAX_MIB`) and takes `idle_days` (1 to 365, default 30) and optionally `storage_class` (absent = the cluster default); it takes no `claim`. A `deployment` class requires `claim` and takes none of the others; the claim must exist in the coordinator's namespace (`400` otherwise), offer `ReadOnlyMany` or `ReadWriteMany`, not start with `kc-vol-` and not carry the `kubeclaw.io/volume` label; with no Kubernetes access the answer is `503` `volumes_unavailable`. `201` when created, `200` when updated with the stored class. `size_mib`, `storage_class` and `scope` cannot change while the class has instances (`409` `volume_immutable`, `field` names the member); `idle_days`, `retain_seconds` and `description` can.

### GET /admin/volumes/:name

Grant `admin:volumes`, read. The class, or `404`.

### DELETE /admin/volumes/:name

Grant `admin:volumes`, admin. `204`. Repeating it, or deleting a name that never existed, is `204` too. `409` `volume_in_use` while a tool or sandbox manifest names the class, and `409` `volume_has_instances` while any instance row exists (erase them first; a row stays until its PVC is gone).

### GET /admin/volumes/:name/instances

Grant `admin:volumes`, read. A page of the class's instances: `id`, `class`, `scope`, `user` (a user reference), `conversation_id`, `pvc_name`, `size_mib`, `status` (`ready`, `busy` or `erasing`), `stop_reason`, `task_id` and `holder_warm_id` (both `null` unless the instance is task-scoped: the task it belongs to, and the warm sandbox row whose pod holds it), `created_at`, `last_used_at`. `404` for an unknown class. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### DELETE /admin/volumes/:name/instances

Grant `admin:volumes`, admin. Marks every live instance of the class `erasing` (`stop_reason` `operator`) and stops the warm pod that holds a task instance (`volume_erased`); the coordinator deletes the PVCs. `204` (repeatable), `404` for an unknown class, or `503` `start_busy` with `Retry-After: 2` when an erase lost a race with a warm pod start three times in a row (retry).

### DELETE /admin/volumes/:name/instances/:id

Grant `admin:volumes`, admin. Marks one instance `erasing` (`operator`) and stops the warm pod that holds it, if any. `204` (also when it is already erasing, gone, or never existed under that class), `400` for an id that is not a UUID, `503` `start_busy` with `Retry-After: 2` when the erase raced a warm pod start (retry).

### GET /admin/volume-orphans

Grant `admin:volumes`, read. The post-restore hold on orphan PVC deletion and the orphan candidates, read with the predicate the sweep uses: `{"held": bool, "restored_at": <RFC 3339>|null, "dump": <string>|null, "orphans": [{"name", "volume_id", "class", "size", "created_at", "age_secs"}], "names_sha256": <hex>}`, oldest first, not paginated. `names_sha256` is the hex SHA-256 of the orphan PVC names, sorted and joined by newlines (the empty list hashes the empty string). `503` `volumes_unavailable` when the coordinator cannot touch PVCs, `503` `kubernetes_unavailable` when the PVC listing fails. It is its own path, not a class: a volume class may be named `orphans` like any other.

### POST /admin/volume-orphans/release

Grant `admin:volumes`, admin. Body `{"expected_orphans": <non-negative integer>, "expected_names_sha256": <hex, optional>}`. Releases the hold after the operator reviewed the list: when `expected_names_sha256` is given it must equal the list's `names_sha256` (the reviewed SET, not only its size; `kubeclaw-admin volume orphans release --expected-names-sha256 <hex>`). Only the marker read at the start is released, and only while it is still the newest and unreleased. Refusals in order: `409` `no_hold`, `503` `volumes_unavailable`, `503` `kubernetes_unavailable` (a failed listing never releases), `409` `orphans_changed` (`{"current": n}`; the count or the names hash differs), `409` `hold_changed` (a newer restore marker appeared meanwhile) or `409` `no_hold` (released meanwhile). `200` `{"released": true, "orphans": n}`; one audit row (`volume-orphans:release`, `via` `admin`).

## Channel instances

Grant `admin:channel_instances`.

### GET /admin/channel-instances

Read. A page of instances (by `id`), each the object `GET /admin/channel-instances/:id` returns: `id`, `type`, `config`,
`group_policy` (`dm_only` or `members`) and `output` (every key filled in) are always present; `ceiling_role`,
`verification_credential`, `verification_namespace`, `oidc`, `conversation_retention_days` and `system_prompt` are present when set and omitted when
unset (operator configuration, not a secret). The adapter credential is never part of it. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/channel-instances/:id

Admin. Body, checked against the instance schema (`crates/proto/schemas/manifest-channel-instance.schema.json`; any key not
listed is refused with `400`):

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `id` | string, `^[a-z0-9-]+$` | yes | must equal `:id` |
| `type` | string, `^[a-z0-9-]+$` | yes | a registered channel type; it cannot change once the instance exists (`409 type_immutable`); an unknown type is `400` |
| `config` | object | no (stored as `{}`) | adapter configuration; the coordinator stores it and does not interpret it |
| `ceiling_role` | string, 1 or more characters | no | an existing role that replaces the install-wide trust-cap role for this instance (`400` for an unknown role; INSTALL "Per-instance ceiling role") |
| `verification_credential`, `verification_namespace` | string, 1 or more characters | no; required (both) when the type is `signed_webhook` (accepted, and stored, for any other type) | the broker catalog entry id of the signing secret, and the expected namespace value; a blank (whitespace-only) value counts as absent; a `verification_credential` already bound to another instance is `409 verification_credential_in_use` |
| `oidc` | object `{issuer, audience, jwks_url, groups?}`; the first three non-empty strings, `groups` an optional boolean (default `false`) | no | per-instance OIDC verifier for an `oidc_jwt` type; `jwks_url` must be an `http` or `https` URL with a host and `audience` must differ from `KUBECLAW_ADMIN_OIDC_AUDIENCE` (`400`). Setting, changing or clearing it, and a `PUT` that omits it on an instance that has one, needs `admin:roles` as well (`403 escalation_refused`, `required_permission` `admin:roles`), as does `DELETE` of an instance that has one; a change between that check and the write is `409 oidc_override_changed`. `issuer` must be an absolute `https` (or `http`) URL with an ASCII host and no `%`, userinfo, query or fragment, and not the install's channel OIDC issuer, the admin login issuer or another instance's override issuer (`400 invalid_oidc`, field `oidc.issuer`; texts below). Tokens it verifies carry group claims only with `groups: true`; every change purges the `oidc:<issuer>` group memberships it can no longer vouch for and is audited as `oidc override set: groups=<true\|false>, purged <n> group memberships` (INSTALL "Per-channel-instance override") |
| `system_prompt` | string | no | see below |
| `group_policy` | `dm_only` (default) or `members` | no | `members` admits group conversations and is `400 group_policy_not_applicable` (field `group_policy`) unless the type's verification is `adapter_attested`; a change is audited as an `admin` row on `channel_instance:<id>:group_policy`; `members` carries the warning `group_policy is members: in group conversations each sender's tool output is visible to every member of the group` |
| `output` | object | no | see below |
| `conversation_retention_days` | integer `0..=3650` | no | the instance's conversation retention override: idle days after which conversations are erased, `0` keeps them, absent means the deployment default (`KUBECLAW_RETENTION_CONVERSATION_DAYS`); a change is audited as an `admin` row on `channel_instance:<id>:conversation_retention`; a `PUT` that omits it clears a stored value (and warns) |

An optional `system_prompt` (the operator system prompt for the instance's turns) is at most 32768 UTF-8 bytes, not
whitespace-only, no NUL, otherwise `400` naming `system_prompt`. A `PUT` is a full replace, so a `PUT` without `system_prompt` clears it,
and so does every other optional field (`config`, `ceiling_role`, `verification_*`, `oidc`, `group_policy`, `output`, `conversation_retention_days`) that a `PUT` leaves out: it is cleared or reset to its default, not kept. `201` on create, with a one-time `credential` (the adapter's
bearer secret; stored only as a hash and never shown again); `200` on update. `400` for an unknown `type`, a body
`id` that differs from the URL, or a body that fails the schema. `409 type_immutable` for a type change and `409 verification_credential_in_use` for a signing secret another instance already uses (see [409 conflict codes](#409-conflict-codes)). A channel type whose
verification scheme this coordinator has no verifier for (`oidc_jwt` without the OIDC settings and without an
instance `oidc` override, `matrix_event` without the Matrix settings, `signed_webhook` without the signing
settings) is `400` with code `verifier_not_configured` and `field: "verification"`; the message names the settings to
configure. Configure the verifier first, then register the instance (an instance registered earlier keeps failing
closed with `identity_unavailable` until the verifier is configured). An `oidc` issuer the rules refuse is `400 invalid_oidc` with field `oidc.issuer` and one of: `the issuer is the install's own OIDC issuer; an instance override must name a different identity provider`, `the issuer is the admin login issuer; an instance override must name a different identity provider`, `the issuer is already used by another channel instance's override`, `oidc.issuer must be an absolute https (or http) URL with a host`, `oidc.issuer must not contain percent-encoding`, `oidc.issuer must not contain userinfo`, `oidc.issuer must not carry a query or a fragment` or `oidc.issuer must have an ASCII host`. Without `admin:roles` the answer is `403 escalation_refused`: `setting, changing or clearing a channel instance's OIDC override requires the `admin admin:roles` permission`. Re-send an override with `"groups": true` after an upgrade if its tokens' groups must keep applying (INSTALL "Per-channel-instance override").

Both `201` and `200` carry
`"warnings": ["no role is bound to this channel instance: its users get no tools"]` while no binding with
`subject_kind` `channel_instance` names the instance (the field is absent otherwise; the CLI prints it as `warning: ...` on stderr).

An optional `output` object caps what an adapter on the instance may receive of a turn's output (docs/specs/2026-11-27-v2-channel-output.md).
All keys are optional and unknown keys are refused (`400`): `reply_max` (`narrated` default, `final`, `summary`: the most the instance may
deliver; by exposure `narrated` > `final` > `summary`), `reply_default` (what an adapter that declares no `reply_mode` gets; defaults to
`reply_max`, and `400` when it exposes more than `reply_max`), `tool_activity_max` (`none` default, `status`, `detail`) and
`detail_in_groups` (boolean, default `false`: whether `detail` tool activity may be sent for a conversation not recorded as direct),
`thinking_max` (`none` default, `stream`: whether the model's thinking may be streamed live to an adapter that declares `thinking`; it only has an effect when the coordinator runs with `KUBECLAW_THINKING_BUDGET_TOKENS`, INSTALL "Operating thinking", and never on an instance whose verification is `none` or on a reply-hook-covered turn) and
`thinking_in_groups` (boolean, default `false`: whether thinking may be streamed for a conversation not recorded as direct; thinking can quote the system prompt, tool results and other participants' messages),
`activity_detail` (boolean, default `false`: whether the [Activity](#activity) API shows tool arguments, results and rationale of this instance's turns to the turn's owner and to admins; INSTALL "Operating activity") and
`activity_members` (boolean, default `false`: whether roster members may watch turns in this instance's group conversations at status level; it has an effect only on an `adapter_attested` instance with `group_policy: members` whose adapter reports conversation rosters). Both must be booleans on a `PUT` (unknown keys are still refused); a stored value that is absent or not a boolean reads as `false`.
`output` is a full replace like the rest of the body (absent or `null` = `{}` = every default = today's behaviour, with the warning `output was omitted: the stored output settings were reset to the defaults ...` when the stored value was not already the defaults). A stored value that cannot be understood (manual edit or downgrade) is read fail closed (unknown level: `summary` / `none` / `false`; not an object: the most restrictive settings) and logged at error, is read on every turn and every
`History` request (a change applies to the next one), and is returned by GET and LIST with every key filled in. A change is audited as an
`admin` row on `channel_instance:<id>:output`. A `PUT` leaving `tool_activity_max: detail` with `detail_in_groups: true` carries the warning
`output: tool_activity_max is detail and detail_in_groups is true: in group conversations each tool call's arguments and results are sent to the adapter and visible to every member of the group`. A `PUT` leaving `thinking_max: stream` with `thinking_in_groups: true` carries the warning
`output: thinking_max is stream and thinking_in_groups is true: in group conversations the model's thinking is sent to the adapter and visible to every member of the group`. A `PUT` leaving `activity_members: true` on an instance that is not `adapter_attested` with `group_policy: members` carries the warning
`output: activity_members is true but this instance is not adapter_attested with group_policy members: no conversation roster is accepted, so it has no effect` (a warning, not an error).

The instance `kubeclaw-api` (type `api`) is the agent runs API's anchor and is created by the coordinator at startup when `KUBECLAW_AGENT_RUN_API=true`. It can only be edited (send `"type": "api"` again; `ceiling_role` and `conversation_retention_days` are the useful fields); creating it by hand, giving it another type or creating any other instance of type `api` is `409 reserved_channel`.

### GET /admin/channel-instances/:id

Read. The instance, or `404`.

### DELETE /admin/channel-instances/:id

Admin. `204` (repeatable); `409 in_use` while a schedule still targets it (cancel the schedules first). A live session of the instance is ended. A message sent on a session of the deleted instance is refused with the coded End `session_revoked`.

### POST /admin/channel-instances/:id/credential

Admin. No body. Rotates the credential: the response carries the new one-time `credential`; the old one stops working
at once, including for an adapter that is connected (it is disconnected and must reconnect). A message sent on a session that still carries the old credential is refused with the coded End `session_revoked` and consumes nothing.

`kubeclaw-api` has no adapter and its credential is never shown: rotating it is `409 reserved_channel`.

## Roles, bindings, groups, quota

### GET /admin/roles

Grant `admin:roles`, read. List of `{name, permissions: [{verb, resource}]}`. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/roles/:name

Grant `admin:roles`, admin. Body `{"permissions": [{"verb": "invoke|read|admin", "resource": "..."}]}`. `201` on
create, `200` on update. `400` for an `admin:<x>` resource that is not canonical (the message lists them) and for a
protected role name; `403 escalation_refused` unless the caller dominates both the role's current permission set and the new one.

### GET /admin/roles/:name

Grant `admin:roles`, read. The role, or `404`.

### DELETE /admin/roles/:name

Grant `admin:roles`, admin. `204` (repeatable); same dominance guard as `PUT`; protected roles are refused.

### POST /admin/bindings

Grant `admin:roles`, admin. Body `{"role": "...", "subject_kind": "user|group|channel_instance", "subject": "..."}`
where `subject` is a username, a group name or a channel instance id. `201` with the binding
`{role, subject_kind, subject, user, warnings, ceiling}` (`user` is the bound user as a reference, `null` unless `subject_kind` is `user`; `warnings` is `[]` and `ceiling` `null` unless the subject is a channel instance whose trust cap narrows the role). `403 escalation_refused` unless the caller dominates the role.

### GET /admin/bindings

Grant `admin:roles`, read. List of bindings. Filters: `role=`, `subject=`. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### GET /admin/bindings/:role/:subject_kind/:subject

Grant `admin:roles`, read. One binding, or `404`.

### DELETE /admin/bindings/:role/:subject_kind/:subject

Grant `admin:roles`, admin. `204`. Same dominance guard as `POST`, plus a guard against removing the last
administrator binding.

### GET /admin/groups

Grant `admin:groups`, read. List of groups with local and IdP member counts. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### POST /admin/groups

Grant `admin:groups`, admin. Body `{"name": "..."}`. `201` with the group; `409` if it exists.

### GET /admin/groups/:name

Grant `admin:groups`, read. The group, or `404`.

### DELETE /admin/groups/:name

Grant `admin:groups`, admin. `204` (repeatable); `409` while a role is bound to it (the message names the roles).

### GET /admin/groups/:name/members

Grant `admin:groups`, read. List of `{user, source}` (`user` is a user reference; `source` is `local` or an IdP issuer). A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/groups/:name/members/:username

Grant `admin:groups`, admin. No body. Adds a local member; `201` the first time, `200` if already a member. `404` for
an unknown group or user; `403 escalation_refused` unless the caller dominates every role bound to the group.

### DELETE /admin/groups/:name/members/:username

Grant `admin:groups`, admin. Removes the local membership. `204`, and `204` again when not a member; `409` when the only
membership is IdP-sourced (the message names the issuer); same dominance guard as `PUT`.

### GET /admin/quota

Grant `admin:quota`, read. List of buckets `{subject: {user}|{channel_instance}, kind, capacity, refill_per_second,
tokens}`. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/quota

Grant `admin:quota`, admin. Body `{"subject": {"user": "<username>"} | {"channel_instance": "<id>"}, "kind": "...",
"capacity": <number > 0>, "refill_per_second": <number >= 0>}`. `201` on create, `200` on update, with the bucket.
`400` for both or neither subject, an unknown kind or a bad number; `404` for an unknown subject.

### GET /admin/quota/:subject_kind/:subject/:kind

Grant `admin:quota`, read. One bucket. `subject_kind` is `user` or `channel_instance`. `400` for an unknown subject
kind or quota kind; `404` when there is no bucket.

### DELETE /admin/quota/:subject_kind/:subject/:kind

Grant `admin:quota`, admin. `204`. Removing a named subject's bucket makes that kind unlimited again; removing the
anonymous user's bucket makes it denied.

## Tokens

### POST /admin/channel-tokens

Grant `admin:channel_tokens`, admin. Mints a tunnel token (channel type `credential_mode: local`) or a broker token
(`brokered`) for a channel adapter. Body:

| Field | Meaning |
| --- | --- |
| `channel_type` | a registered channel type |
| `entries` | optional non-empty, duplicate-free subset (at most 64) of the type's `allowed_entries`; omitted means all of them |
| `workload` | the id of an **existing channel instance**; the token is bound to it (`400`, `field: "workload"`, otherwise) |
| `principal` | a free-form label of 1 to 128 printable characters. It becomes the token's `sub` claim and is what the broker logs as `principal=` in its tunnel audit lines. It grants nothing and is not looked up anywhere; pick something that identifies the adapter in logs (`400`, `field: "principal"`, otherwise) |
| `ttl_secs` | optional lifetime, 1 to the configured maximum; omitted means the maximum |

The maximum is `KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS` (default 86400, minimum 60; an invalid value stops the
coordinator at startup). A larger `ttl_secs` is refused, not clamped: `400`, `code: "invalid_ttl"`,
`field: "ttl_secs"`. Response `{"token": "...", "expires_at": "<RFC 3339>"}` (the blob listener's renewal answer to an adapter keeps `expires_at` in unix seconds, the channel protocol's wire format). Entries unknown to the live catalog or
of the wrong kind for the type's `credential_mode` are a `400`. The mint writes an `authz_audit` row
(`resource = channel-token:<workload>`); the token itself is never logged or stored.

A running adapter renews its own token without an admin: see `POST /v1/channel-token` below.

A token for `channel_type` `api` or workload `kubeclaw-api` is `409 reserved_channel` (no adapter can attach to the agent runs API's instance).

### POST /admin/registry/capabilities/:name/service-token

Grant `admin:capabilities`, admin. Body (optional, may be empty): `{"ttl_secs": n}` in seconds (default 2592000, 30 days; maximum 7776000, 90 days).
Response `{"token": "..."}`. `404` for an unknown capability; `409` for a capability that declares `workload` (it
obtains tokens by exchange) or whose service principal is disabled. `400 invalid_name` when `svc:<name>` is not a valid principal name; `403 escalation_refused` unless the caller's grants dominate
those of `svc:<name>` (checked before any token is minted or the epoch is bumped).

### POST /admin/registry/capabilities/:name/service-token/rotate

Grant `admin:capabilities`, admin. Same body. Rotates the capability's token epoch, which invalidates every earlier
token. A legacy capability gets `{"token": "..."}`; a `workload` capability gets the new epoch and no token (`{"rotated": true, "epoch": n}`). The same `400` and `403` as minting.

## Secrets and services

### GET /admin/secrets

Grant `admin:secrets`, read. Metadata only, never a value: shared secrets (`kind: "shared"`, with `name`,
`updated_at`, `updated_by`, and the external pointer if any) first, then one entry per user who holds per-user keys
(`kind: "per_user"`, `user` (a user reference), `count`).

The two kinds have different fields (a per-user entry has no `name`), so **branch on `kind`** rather than on which
fields are present. The optional query parameter `kind=shared` or `kind=per_user` keeps only that kind (no `kind`
parameter is the mixed list above, unchanged); any other value is `400` with code `invalid_kind` and `field: "kind"`.
`limit` and `cursor` apply as on every list. A cursor is a position in the one ordering (all shared entries, then the
per-user ones), so it is not tied to the filter that produced it: it never returns an entry of the wrong kind, but
a cursor taken from one filter and sent with another can skip or end the list. Keep the same `kind` for a whole paging
run. The CLI is `kubeclaw-admin secret ls --kind shared|per_user`.

### POST /admin/secrets

Grant `admin:secrets`, admin. Body `{"name": "...", "external_ref": "..."}`. Registers (or updates) a pointer to a
secret held elsewhere; KubeClaw never writes or deletes it. `name` matches `^[a-z0-9][a-z0-9_-]{0,62}$`. See
`external_ref` syntax above. `201` when new, `200` when updated; `409 managed_name` when the name is a managed secret (delete it first).

### GET /admin/secrets/:name

Grant `admin:secrets`, read. One shared secret's metadata, or `404`.

### PUT /admin/secrets/:name

Grant `admin:secrets`, admin. Body `{"value": "..."}` (1 to 8192 bytes). Stores a managed secret in the backend.
`409 external_name` if the name is an external pointer, `409 backend_read_only` on the read-only `file` backend, `503
secret_store_unavailable` when the store is unreachable. The value is never returned or logged.

### DELETE /admin/secrets/:name

Grant `admin:secrets`, admin. `204`, repeatable (a name that is gone is `204`); `409 secret_referenced` while a service references the secret; `409 backend_read_only`; `409 raced_with_service` (see [409 conflict codes](#409-conflict-codes)).

### GET /admin/services

Grant `admin:services`, read. List of services. Filters: `user=<username>` or `operator=true` (not both),
`status=pending|active|disabled|rejected|deleting`. Each row has `id`, `name`, `user` (the owner as a user reference, `null` for an operator service), `scope`, `url`,
`host`, `port`, `path_prefix`, `position` (the parsed `auth`, e.g. `{"type": "header", "name": "..."}`),
`status`, `shared_secret`, `origin_channel_instance`, `origin_conversation`, `keys` (count of user keys), `created_by`, `created_at`. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### POST /admin/services

Grant `admin:services`, admin. Body `{"name": "...", "url": "https://...", "auth": "bearer|header:<Name>|basic:<user>|body:<field>|query:<param>|json:<field>",
"secret": "<shared secret name>", "per_user": false}`. Creates an operator service, active at once. The URL must be
https with a DNS host. `201` with the service; `400` for a bad URL, `auth` or an unknown secret; `409` for a
duplicate name.

### GET /admin/services/:id

Grant `admin:services`, read. The service, or `404`.

### DELETE /admin/services/:id

Grant `admin:services`, admin. `204` when deleted (and again when it is gone or never existed); `202 {"status": "deleting"}` when a backend failure left it for
the reaper to retry (calling again also retries).

### POST /admin/services/:id/approve

Grant `admin:services`, admin. `pending` or `disabled` to `active`. Returns the service; `409` from any other state.

### POST /admin/services/:id/reject

Grant `admin:services`, admin. `pending` to `rejected`. `409` from any other state.

### POST /admin/services/:id/disable

Grant `admin:services`, admin. `pending` or `active` to `disabled`. `409` from any other state.

## Schedules, tasks and turns

Cancels are soft and are recorded in the audit log with the operator. Cancelling a task or a schedule that is already over answers its object unchanged; a turn that has ended is no longer readable, so cancelling it is `404`.

### GET /admin/schedules

Grant `admin:schedules`, read. A page of schedules, newest first, each `{id, user, channel_instance, conversation_ref, trigger, next_fire_at, payload, status, failed_reason, pending_delivery, created_at, cancelled_at, cancelled_by}`: A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | UUID | the schedule |
| `user` | user reference | the owner |
| `channel_instance`, `conversation_ref` | string | where the schedule's turns are delivered |
| `trigger` | object | `{"cron": "<expression>"}` or `{"at": "<RFC 3339>"}` (a one-shot) |
| `next_fire_at` | RFC 3339 or `null` | the next firing; `null` for a one-shot that has fired |
| `payload` | string | the message the schedule sends, in full (the model's own view clips it) |
| `status` | string | `active`, `failed` (`failed_reason` is set) or `cancelled` (checked first: a schedule that is both reads `cancelled`) |
| `failed_reason` | string or `null` | why a firing was refused (for example a revoked grant); the schedule never fires again |
| `pending_delivery` | boolean | a firing's result is waiting to be delivered (at most one per schedule) |
| `created_at`, `cancelled_at` | RFC 3339, the latter `null` unless cancelled | |
| `cancelled_by` | user reference or `null` | the user who cancelled it: the operator, or the owner through their model; `null` when it is not cancelled or the system did it (`system:conversation_deleted` when its conversation was deleted or erased: only a schedule not already cancelled takes it) |

Filters: `user=<username>` (`404` when unknown), `include_cancelled=true`.

### GET /admin/schedules/:id

Grant `admin:schedules`, read. One schedule (cancelled ones included). `400` for a non-UUID id; `404`.

### POST /admin/schedules/:id/cancel

Grant `admin:schedules`, admin. Cancels the schedule (a soft cancel: the row stays, there is no hard delete) and answers `200` with the schedule object (as `GET /admin/schedules/:id`). Cancelling a schedule that is already cancelled answers the same object, unchanged, `200`. `400` for a non-UUID id; `404`. Replaces `DELETE /admin/schedules/:id`, which meant "cancel" and is gone.

### GET /admin/tasks

Grant `admin:tasks`, read. List of background tasks (no `result_content`). Filters: `user=<username>`, `status=`, `parent_task=<uuid>` (only the children of that task; `400 invalid_id` for a non-UUID), `source=capability|job|agent` (`400 invalid_source`), `capability=<name>` (`400 invalid_capability`; implies `source=capability` and is `400 conflicting_parameters` with `source=job` or `source=agent`; an unknown name is an empty page). Each task carries `parent_task` (`{id, external_id}` of the task a capability-started background run is a child of, else `null`), `group` (the task group id from `kubeclaw/join_tasks`, or `null`), `result_pruned_at` (`null`, or the time the retention loop cleared the result of an `undeliverable` or `refused` task, see INSTALL "Retention") and `result_filtered` (`none`, `redacted` or `withheld`, see [Tool output rules](#tool-output-rules)), `budget` (`null`, or `{"tokens": <n or null>, "cost_microusd": <n or null>}`: the model-spend ceiling of a capability task, see INSTALL "Task budgets") and `spent` (`null` for a task without a budget, else `{"tokens": <n>, "cost_microusd": <n>}`: what the task and everything started inside it has spent so far; the counter can lag the real spend and the ceiling can be overshot by the calls in flight), `progress` (the latest progress note a capability wrote with `POST /v1/tasks/<external_id>/progress`, or a note derived from a call's progress for a background run, else `null`; at most 200 characters of text a capability or tool wrote, so a client renders it as text and never as markup or a command), `progress_at` (when the note was written, or `null`) and `cancel_reason` (the stored reason a task was cancelled, such as `cancelled` (also for a capability that cancelled its own task, see `cancelled_by_capability`), `parent_ended`, `quota`, `task_limit` or `capability_removed`, or `null`; an open set, so treat a value you do not know as other). `cancelled_by_capability` (the name of the capability that cancelled its own task with `POST /v1/tasks/<external_id>/cancel`, or cancelled a child of its agent run through `POST /v1/agent-runs/<id>/cancel`, or `null`; always present) and `cancel_note` (the reason it gave, as the tool output rules left it, or `null`; always present; up to 200 characters of text a capability wrote, so a client renders it as text and never as markup or a command). `cancelled_by` stays a user reference and is `null` for such a cancel. A cancelled task whose capability cancelled it carries a `delivery`, as its follow-up turn is queued like a completion's. On the task of a direct tool call only `progress` and `progress_at` are omitted (`cancel_reason` stays), as `description` and `result_preview` already are. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)). A child of a capability's task is an agent task with `parent_task` set; when its parent ended while it ran, it is `cancelled`, and its durable `task.cancelled_by` is `task:<parent id>` with `cancel_reason` `parent_ended` plus an `authz_audit` row `task cancelled: parent task ended` (a conversation delete ends it as `system:conversation_deleted`, a principal erase may end it as `system:principal_erased`); the task view shows the stored `cancel_reason` as text (`parent_ended` here) and a `cancelled_by` user reference that is `null` for such a non-user actor, so recognise a cascade-cancelled child by `cancel_reason` `parent_ended`, or by `status: cancelled` with `parent_task` set and the parent ended, or find it in the audit row (NULL principal, `via` `agent:<profile>`). A disabled user ends children as `system:principal_disabled`. The model never sees these tasks (`kubeclaw/list_tasks`, `cancel_task`, `join_tasks`). The list shows the stored status: a running task past its deadline that the sweep has not yet written reads `running` here, with a `deadline_at` in the past, while the capability's own read and list (`GET /v1/tasks`) report it as `timed_out`. The list still shows the scrubbed row of an erased user.

### GET /admin/tasks/:id

Grant `admin:tasks`, read. One task, with its retained `result_content` and the same `progress`, `progress_at`, `cancel_reason`, `cancelled_by_capability` and `cancel_note` keys. `400` for a non-UUID id. The same `group` key and `result_pruned_at`: once `KUBECLAW_RETENTION_TASK_RESULT_DAYS` has cleared a result, `result_content` is absent and `result_pruned_at` is set, while `result_preview` and the rest of the row remain. Both views carry `result_filtered` (`none`, `redacted` or `withheld`): whether a [tool output rule](#tool-output-rules) changed the result when it was stored. An agent task on `/admin/tasks[/:id]` (`result_preview`, `result_content`) carries the run's unguarded result under `admin:tasks`; only `agent_run.result_preview` is guarded.

### GET /admin/tasks/:id/tree

Grants `admin:tasks`, read, AND `admin:agent_runs`, read: the route needs the first, and the handler checks the second before it reads any row (a malformed id still answers `400 invalid_id` first, as on other routes with a second grant; a caller without the second grant gets `403`). The task and its direct children in one answer, so the tree of a capability's job is one call instead of two filtered lists. `404` for an unknown id.

```json
{"task": { "...": "the task object, as GET /admin/tasks/:id" },
 "children": [
  {"task_id": "...", "run_id": "...", "kind": "agent_run", "profile": "worker",
   "status": "running", "run_status": "running", "cancel_reason": null,
   "created_at": "...", "ended_at": null,
   "progress": "indexing 3 of 12", "progress_at": "..."}],
 "truncated": false}
```

`children` has one entry per direct child task (a child of a child is read with the tree of that child), oldest first, each joined to its NEWEST run: `run_id` and `run_status` are `null` when it has none. `kind` is `agent_run` or `tool_call`, `status` is the task status and `run_status` the run status, `cancel_reason` the stored reason (`null` when not cancelled), `created_at` and `ended_at` times (`ended_at` `null` while running). `progress` and `progress_at` are omitted for a direct tool call (a child with `kind: "tool_call"`), and when the root itself is a direct tool call its `task` object omits them and its `description` and `result_preview` as `GET /admin/tasks/:id` does. At most 256 children are listed; `truncated` is `true` when there were more. A root that is not a capability task (a tool Job's task or an agent run's task), like a task with no children, answers `200` with `children: []`. The progress note and `cancel_reason` are text from capabilities and tools: show them as text.

### POST /admin/tasks/:id/cancel

Grant `admin:tasks`, admin. Cancels a running task and answers `200` with the task object (as `GET /admin/tasks/:id`). A task in any other status is answered as it is, unchanged, `200`. `400` for a non-UUID id; `404`. Replaces `DELETE /admin/tasks/:id`, which meant "cancel" and is gone.

### GET /admin/turns

Grant `admin:turns`, read. List of live turns (running or queued), oldest first. In single mode these are the turns of the coordinator that serves the request (its in-memory table). In active mode (several coordinators) every coordinator answers the same list: the unfinished turns of all of them, read from their `turn` rows, including turns that wait queued in their row (a queued turn enters a coordinator's memory only when it starts). A queued entry has `status` `queued`, `started_at` `null` and `created_at` its admission time; within one conversation the queued entries are in queue order. `cancelling` is `true` once a cancel is recorded on the turn's row (an admin cancel through any coordinator records one) or the serving coordinator is cancelling the turn itself. Filter: `user=<username>`. A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### GET /admin/turns/:turn_id

Grant `admin:turns`, read. One live turn `{id, channel_instance, conversation_ref, user, status, created_at, started_at, cancelling}`: `id` is the turn id, `status` is `running` or `queued`, `created_at` is when the turn was enqueued; `404` when unknown or already ended. In active mode any coordinator answers for a turn of any coordinator (from its row).

### POST /admin/turns/:turn_id/cancel

Grant `admin:turns`, admin. Cancels a running turn or removes a queued one. `202` with the turn object (`cancelling: true`): the turn ends within moments; `200` with the object when a cancellation is already under way. `404` only when the turn row is ended or unknown (turns are live objects: an ended turn is no longer readable). A turn that is not running here but is unfinished also answers `202`: the request is recorded on the turn row (`cancel_requested_at` and the requesting user) and the turn stops within about 2 s; asking again answers `200`. If the turn's process is gone, the request stays on the row. Replaces `DELETE /admin/turns/:turn_id`, which meant "cancel" and is gone.

## User approvals

Routes under `/v1/approvals` let a user (or the user's own client) read and decide the tool-call approvals of that
user's own turns (`docs/specs/2026-11-20-v2-structured-approvals.md` sections 4.5 and 6). They are served on the admin
listener (port 9002), need **no** `admin:*` grant, and are owner-only: an approval is visible to, and decidable by,
exactly the principal whose turn raised it.

- **Credentials.** The user's own session token (from `POST /v1/session`, local or OIDC) or a `kcak_` API key created
  with `"approvals": true`. Any other API key is refused `403 approvals_key_required`; a missing or unknown credential
  is `401`. The principal that runs a turn's tool calls (a tool Job, a workload gateway token) can never decide them:
  the admin listener accepts only sessions and API keys.
- **Audit.** A decision made here writes an `authz_audit` row (resource `approval:<tool>`) with `via` `api`.
- **Anonymous approvals are invisible here.** An approval owned by the anonymous principal never appears in any of
  these routes and cannot be decided through them; an operator can see and deny it through [Approvals](#approvals) (except for `kubeclaw/link_device`, which only its owner can decide).
- **Object.** `{id, status, resolution, tool, source, reasons, rewritten_by, arguments_sha256, turn_id, channel_instance, conversation_ref, created_at, expires_at, decided_at, rationale}`, and the subagent fields `{agent_run, parked, announced, decided_by, started_via, parent_task}` (`decided_by` is the delegate that decided it, as a user reference) (`source` and `reasons` are JSON values; `resolution`, `rewritten_by`, `decided_at` and `decided_by` are null while pending). Every key is always present. The owner's own view carries no `user`; the operator and delegated views add `user`, the owner as a user reference. `status` is the lifecycle key; the channel protocol's `Approval.state` is unchanged.
  `agent_run` is `null` for a call of the turn itself, else `{id, profile, mode}` of the subagent run the request was raised inside (`mode` is `foreground` or `background`; `null` again once the run row is erased). When that run is an API run or a direct tool call that was started with an API key, the object also carries `api_key`: `{id, name}` of that key (the name as it was at the start; never the key), so the person deciding sees which key asked; the member is absent otherwise. `parked` is `true` for a request that a background run parked (set when the run parks and never cleared: while the run is `waiting` on it the request is durable, survives a coordinator restart and is decided from the stored row, and after the run resumes it stays `true` on the decided or expired row), `false` for every foreground request. `announced` is `true` once the request's notice (carrying the code for `/deny`) was delivered in the run's conversation (`KUBECLAW_PARKED_APPROVAL_NOTICES`); it is always `false` for a foreground request, and the code is never part of any view. `decided_by` is the user reference of the delegate who decided the request when `resolution` is `delegate` (see [Delegated access](#delegated-access)), else `null`; it is `null` too once that user's erase cleared it, and the resolution then stays `delegate`.
  `started_via` is `capability:<name>` when a capability started the background run the request was raised in, else `null` (a turn's own call, a run the model started, or an erased run). `parent_task` is `{id, external_id}` of the capability's own task that the run belongs under (the task the capability started the run from), else `null`; it lets the person deciding see which capability job is waiting. Both appear on every approval view (owner, operator and delegated, lists, `GET` and the event streams) and are not part of the channel protocol's `Approval`.
  `status` is `pending`, `approved`, `denied`, `expired`, `cancelled` or, on the operator routes only, `refused`; `resolution` is `channel`, `api`, `admin`, `delegate`,
  `timeout`, `turn_cancelled`, `record_failed`, `coordinator_restart` or, with `refused`, `repeat_declined` or `approval_backlog`. A `refused` request is stored only when a capability-started background run loses the authoritative re-check inside the park (a backlog over the `KUBECLAW_CAPABILITY_PARKED_PER_*` and `KUBECLAW_CAPABILITY_PARKS_PER_HOUR` limits, or a repeat of a call a sibling run's denial already settled, decided between the gate's pre-check and the park); a refusal at the pre-check writes an audit row and a metric but no request. A `refused` request is born terminal, never asked of anyone, writes no event, and is visible to operators only (below). The owner's and delegates' routes never list it and answer `404 not_found` for its id. For a command-template (exec) tool `arguments` is the object `{args, command, stdin_sha256}` (see the registry tool manifest). `arguments` appear only on
  the single-approval route and only while the approval is pending.
- **`rationale`.** Always present: a string, or `null` when the model gave none (or the call has no model behind it). It is
  the assistant's own stated reason for the call (the optional `kubeclaw_rationale` property the coordinator adds to each
  tool definition; `KUBECLAW_TOOL_RATIONALE`, default `on`), sanitized to one line of at most 500 characters. It is
  **untrusted model text**: a prompt-injected model can lie in it, so show it as the assistant's claim ("unverified"), never as
  a fact, and never decide on it. It is **not part of `arguments_sha256`** and is never sent to the tool. It appears on
  the list, the detail, the decision response, the `snapshot`, `approval.created` and `approval.resolved` events, and stays on a
  resolved approval.
- **Code summary.** `401` credentials; `403 approvals_key_required`; `404 not_found` (identical for a missing id and
  another user's id); `409 not_pending` (body adds `status`); `409 arguments_mismatch`; `429 too_many_streams`;
  `400 invalid_body` / `invalid_decision` (a `decision` other than `approve` or `deny`) / `invalid_status` (a `status` filter that is not one of the five lifecycle values, on the user and the admin list alike) / `unknown_parameter` / `unknown_field` / `invalid_limit` / `invalid_cursor`.

Example, `GET /v1/approvals/:id` for a pending approval (`id` is a UUID, timestamps are RFC 3339 UTC,
`arguments_sha256` is 64 lowercase hex, the SHA-256 of the canonical argument string; `expires_at` is `created_at` plus
`KUBECLAW_APPROVAL_TIMEOUT_SECONDS`, default 120 s):

```json
{"id": "6f1c1a52-3b0e-4a41-9d0a-0c5f4d2a9b11", "status": "pending", "resolution": null,
 "tool": "files__delete", "source": {"kind": "capability", "capability": "files"},
 "reasons": [{"kind": "approval_tools"},
             {"kind": "guard_ask", "guard": "policy-guard", "message": "deletes data"}],
 "rewritten_by": null,
 "arguments_sha256": "2da8f644b5a37246621f16d3b6bd66fc321d40fca0e4387b88f240aabdaf7020",
 "rationale": "to remove the stale export you asked me to clean up",
 "turn_id": "0b5c7e9e-8f3a-4c1d-a2a4-5a9e8f1d7c33", "channel_instance": "web-1",
 "conversation_ref": "room-42",
 "created_at": "2026-11-20T10:00:00.000Z", "expires_at": "2026-11-20T10:02:00.000Z", "decided_at": null,
 "arguments": {"path": "/data/old.csv"}}
```

`source.kind` is `registry` (a registry tool), `capability` (with `capability` naming it; `tool` is then
`<capability>__<tool>`), `sandbox` (a `kubeclaw/sandbox_exec` call, [Sandboxes](#sandboxes)), `gateway` (a gated or guard-asked call a capability made through the workload gateway's `/mcp` during the user's live turn: `tool` is `<callee>__<tool>`, `capability` names the callee and `caller` the calling capability's `via`, `capability:<name>`; each approval is for that one call by that one caller) or `agent` (a `kubeclaw/run_agent` or `kubeclaw/start_agent` call that a guard asked on;
`profile` names the admitted agent profile; when files were passed to the run it also carries
`attachments`, an array of `{name, mime, size}` (`name` is the stored file name, at most 200 characters with control
characters removed, or null; the handle and hash are not shown; the key is absent when no files were passed, so older clients
stay valid). The kind is an open string, so clients render an unknown one
generically. Each `reasons[].kind` is `requires_approval` (the tool's registry flag), `egress_profile`,
`approval_tools` (the capability's list), `sandbox_approval` (the sandbox's `approval: always`) or `guard_ask` (a `kubeclaw.on_tool_call` guard asked; `guard` names it and
`message` is its sanitised reason) or `link_device` (a `kubeclaw/link_device` call, always approved per call; `identity` is a 12-hex-character hash of the channel instance and device identity asked for). A `link_device` approval can be decided only by its owner in their own session (the approval UI session or their own channel session): an API key (including one with `approvals`), an operator and a delegate are refused `403 approval_owner_interactive_only`. `rewritten_by` names the guard that rewrote the arguments, else null.


### GET /v1/approvals

Owner. The caller's approvals, newest first, in the standard `{items, next_cursor}` page (`limit`, `cursor` as every
list does). Filter with `status` (`pending`, `approved`, `denied`, `expired`, `cancelled`; anything else is `400 invalid_status`). Every status reads the stored rows (kept 30 days, pruned hourly); a pending row past its `expires_at` is listed under `status=expired`, never under `status=pending`. Items never
include `arguments`.

### GET /v1/approvals/:id

Owner. One approval. While it is pending the object includes `arguments` (the arguments under review, as shown in the
prompt; for an exec tool the object `{args, command, stdin_sha256}`); `arguments_sha256` is always present. Once resolved, `arguments` are gone (the coordinator stores only the digest). A missing id and
an id that belongs to someone else are the same `404 not_found`.

### POST /v1/approvals/:id/decision

Owner. Body `{"decision": "approve" | "deny", "arguments_sha256": "<64 lowercase hex>"}`. The digest binds the decision
to the arguments the user saw; fetch it with the object. Answers:

- `200` the recorded approval object. The decision is one atomic update of the approval's stored row, together with its audit row; the answer comes as soon as it is committed, and the waiting turn learns of it afterwards. There is no `202` answer (the schema still declares it for compatibility; the server does not produce it). A database error while deciding is `500` and the approval stays pending.
- `409 not_pending` with `{"status": ...}`: the approval has expired or resolved, a decision on it is already in progress
  (`status` `pending`), or its turn was cancelled (`status` `cancelled`).
- `409 arguments_mismatch`: the digest does not match; the approval stays pending.
- `404 not_found`; `400 invalid_decision` for a decision other than `approve` or `deny`, `400 invalid_body` for an unparseable body.
- `403 approval_owner_interactive_only` (`this approval can only be decided by its owner in their own session`) for a `link_device` approval (`reasons[].kind` `link_device`, tool `kubeclaw/link_device`) decided with an API key of any kind, an `approvals` key included; only the login session of the approval UI (and the owner's own channel session) may decide it. The check also refuses an approval whose stored reasons cannot be read. Each refusal is counted in `kubeclaw_approval_decisions_refused_total{reason="owner_interactive_only"}`.

A `pending` row whose waiting turn is gone reads as `pending` until its `expires_at` has passed, then as `expired` (a read never writes), until the coordinator's recovery closes it; a decision on it is refused as `409 not_pending` once its `expires_at` has passed.

An `approved` approval records the decision. If the turn ends before the call is released to run (it is cancelled, or the prompt could not be delivered), the approval stays `approved`, the audit log records an `authz_audit` row with reason `approved_not_run` on the same `approval:<tool>` resource, and the call does not run. The same holds when the turn was lost before the call was released (the turn was taken over or stopped elsewhere): an approved call never runs on a turn that no longer holds its lease. The audit row's `via` names the surface that decided the approval (the API, the channel, or a delegate); an operator can only deny, so it never names the operator console.

### GET /v1/approval-events

Owner. A Server-Sent Events stream of the caller's approvals (the [stream protocol](#streams)); the credential is a session, or a key with the `approvals` flag (re-checked at each keepalive: a key whose flag is gone, or that was revoked, ends the stream with `session_expired`).

- First frame `snapshot`, data `{"items": [...pending approval objects...]}`; then `approval.created` and `approval.resolved` (an approval object without `arguments`). Ids are the decimal ids of the stored approval events (every `approval.created` and `approval.resolved` of any user is one event, in commit order), and a resume replays the caller's own events of the last 30 days.
- Browsers: `EventSource` cannot send an `Authorization` header, so use `fetch` and read the response body as a stream.

A stream looks like this on the wire (`data` is one line of JSON):

```
id: 7f3a9c2e51d04b18-41
event: snapshot
data: {"items":[{"id":"6f1c1a52-3b0e-4a41-9d0a-0c5f4d2a9b11","status":"pending", ...}]}

: keepalive

id: 7f3a9c2e51d04b18-42
event: approval.resolved
data: {"id":"6f1c1a52-3b0e-4a41-9d0a-0c5f4d2a9b11","status":"approved","resolution":"api", ...}
```

## User notice grants

Spec: `docs/specs/2026-12-28-v2-notice-grants-page.md`. Routes under `/v1/notice-grants` let a user list and turn off their own capability notices (see INSTALL, "Capability notices"). They are served on the admin listener, need no `admin:*` grant, and are owner-only: a user sees and removes only their own grants, never another user's.

- **Access.** `Authenticated`, handler-enforced ("session or approvals key; own notice grants only"). The credential is the user's own session token or a `kcak_` key created with `"approvals": true`, as for [User approvals](#user-approvals). Any other non-tool key is `403 approvals_key_required` (the message names this API); a tool-scoped key is `403 key_scope`; no credential, an expired session and the anonymous principal are `401`. The handler checks the key first, then the path, then reads or deletes, so a plain key gets `403` even for a malformed path.
- **Granting is chat only.** There is no `POST`, `PUT` or `PATCH`: each is `405` with `Allow`. The API cannot create, renew or move a grant; only the user's own chat command does (INSTALL, "Capability notices").
- **Errors.** `401`, `403 approvals_key_required`, `403 key_scope`, `400 invalid_capability`, `400 unknown_parameter`, `405` and `500 internal_error`. There is no `404` and no `409`; every answer carries the standard error body.
- **Audit.** A delete writes one `authz_audit` row per ACTIVE grant it removed (resource `notice-grant:<capability>`, verb `invoke`, verdict `allow`, reason `notice_revoked`) with `via` `api`, in the transaction of the delete. An expired or missing row writes nothing. The same revoke from chat has `via` `self`.
- **Queued notices.** A delete only removes the grant. It stops sends exactly as the chat `off` does: the capability's next send is the empty `404`, and the worker drops a queued direct notice for that user and capability without sending it. The routes never create a grant and never touch hook notices.

### GET /v1/notice-grants

Owner. The caller's ACTIVE grants (those that have not expired, by the database clock), in capability-name order, as the standard page `{"items": [...], "next_cursor": null}` (`limit` and `cursor` as on every list; any other parameter is `400 unknown_parameter`). A user with no grant gets an empty `items`. Each item always has all five keys:

| Field | Type | Meaning |
|---|---|---|
| `capability` | string | the capability's lower-case name |
| `channel_instance` | string | the channel instance the user switched notices on in |
| `conversation_ref` | string | the adapter's reference of that conversation, as stored (it can be a phone number, not a name) |
| `created_at` | string | when the grant was made or last renewed, RFC 3339 UTC with milliseconds |
| `expires_at` | string | 90 days after `created_at`, same format |

### DELETE /v1/notice-grants/:capability

Owner. Turns off the caller's notices from one capability. `204` with no body whether or not a grant existed; a row that had already expired is removed too. The name is lower-cased and must be a capability name, else `400 invalid_capability` (`field` `capability`, message "`capability` is not a capability name") and nothing is touched. The word `all` is refused the same way: use the route below. No query parameters and no body.

### DELETE /v1/notice-grants

Owner. Turns off every one of the caller's notices. `204` with no body whether or not any grant existed. No query parameters and no body.

## Exports

The files a sandbox call left under `/work/out/` are moved to the export bucket and read by export id. The owning user reads their own exports with their own credential (a session or an API key; no `admin:*` grant, and delegated access grants never reach exports); an operator needs `admin:exports`. On the user routes and the content routes, an id that is unknown, belongs to another user, is not `ready` or is past its retention is the one `404 not_found`; the operator's item route shows a row in any state and answers `404` only for an unknown id. A malformed id is `400 invalid_id`. A content read answers `application/octet-stream` with `Content-Length`, `Cache-Control: no-store`, `X-Kubeclaw-Export-Sha256` and `X-Kubeclaw-Export-Path` (RFC 5987), takes a read permit (`429 rate_limited` with `Retry-After: 1` when the replica or the caller holds too many reads), writes its audit row before the first byte, and answers `502 bad_gateway` when the bucket fails before the first byte. The bytes are verified as they stream: a mismatch ends the connection early. `HEAD` is `405`. Exports are off unless the bucket is configured; the lists are then empty and an id is `404`.

An item is `{id, path, size, sha256, run_id, sandbox, created_at, expires_at, anchor, capability}`; the operator item adds `status` (`uploading`, `ready` or `erasing`) and `user`. The lists take `limit` and `cursor`, newest first, and the filters `task`, `run` (the run whose call moved the file; `400 invalid_run`) and `turn`; the operator list adds `user`, `capability` and `status`.

### GET /v1/exports

Owner. The caller's own `ready` exports within retention, newest first, with the filters `task`, `run` and `turn`.

### GET /v1/exports/:id

Owner. One of the caller's own readable exports (metadata).

### GET /v1/exports/:id/content

Owner. The bytes of one of the caller's own readable exports. Not subject to the 30 second request timeout; a read that makes no progress for 30 seconds is ended.

### GET /admin/exports

Grant `admin:exports`, read. Every export, every status unless `status` narrows it, with the filters `user` (a username; `404` when unknown), `task`, `run`, `turn`, `capability` and `status` (`400 invalid_status`).

### GET /admin/exports/:id

Grant `admin:exports`, read. One export in any status, or `404`.

### GET /admin/exports/:id/content

Grant `admin:exports`, read. The bytes of one `ready` export; the read is audited (`read`, via `admin`).

### DELETE /admin/exports/:id

Grant `admin:exports`, admin. `204`: the row goes to `erasing` with its path replaced by `[erased]` and the sweep deletes the object; audited (verb `delete`, via `admin`). A repeated or unknown id is `204` too, because the row is deleted after the sweep and a gone id cannot be told from one that never existed. Users have no delete.

## Activity

Routes under `/v1/activity` let a signed-in user watch what an agent is doing: which turns are running or recently ended, their model calls, tool calls, approvals, subagent runs and background tasks
(`docs/specs/2026-11-27-v2-activity.md`). They are served on the admin listener (port 9002) beside `/v1/approvals`, need **no** `admin:*` grant, and use the same JSON error shape. The view is built
in memory by an activity hub inside the coordinator process: its buffers are per process and a restart loses them (PROJECT-STATE risk 390). With several coordinators (active mode) the list is read from the database rows on every coordinator, a turn's detail and per-turn stream are answered by the coordinator that runs it, and only the unfiltered stream stays local (see each route below). It is not an audit log; the durable record
is the message store and `authz_audit`.

- **Credentials.** The user's own session token (from `POST /v1/session`, local or OIDC). An API key is refused `403 session_required`; a missing, unknown or anonymous credential is `401`.
- **Disabled.** With `KUBECLAW_ACTIVITY=off` every route answers `404 {"code":"activity_disabled"}`, before authentication.
- **What a caller sees** is decided on every read (a list, a get, a replay and each live event), never when the event is published. For a reader R and a turn entry E:

| R is | R sees E at |
|---|---|
| E's owner (the principal the turn runs as) | `detail` if the instance has `output.activity_detail: true`, else `status` |
| a holder of Read on `admin:turns` | `detail` if the instance has `output.activity_detail: true`, else `status` |
| a member of E's conversation roster, with `output.activity_members: true` on the instance | `status` |
| anyone else | nothing: the turn does not exist for R (404, absent from lists, snapshots and streams) |

  `status` is the full event timeline with names, outcomes and counts. `detail` adds `rationale`, `arguments_json` (cut at 4096 bytes; empty with `arguments_truncated: true` above that) and `result_text`
  (the guard-vetted result, cut at 4096 bytes on a character boundary, with `result_truncated`) to tool events. These texts are untrusted model and tool output and are **not** scrubbed (INSTALL "Operating
  activity"): `on_tool_result` guards vet results only, so `arguments_json` (the arguments after any `on_tool_call` rewrite, before the result) can be shaped only by an `on_tool_call` rewrite.
  An instance without `output.activity_detail` never has detail stored. The `approval.created` and `approval.resolved` events of the activity stream (and the same events in a turn's `events`) carry the approval as a RESTRICTED VIEW under the key `approval`: its keys are named and typed exactly as in the approval object of [Approvals](#approvals), a restricted view omits keys (no `arguments`, no digest, no reasons), and its `id` is shown only to the owner. The envelope's own `id` is the event id. A non-owner admin who first receives a turn at `detail` (on any route) causes one `authz_audit` row (verb `read`, resource `activity:turn:<turn_id>`,
  decision `allow`, via `admin`); later deliveries of that turn to that admin write none. A failed audit insert is logged, the read is still served and the row is retried at the next delivery.
  Status-level reads by admins are not audited. Conversation roster members come from the rosters adapters report (channel adapter guide section 6d): a report is believed for `KUBECLAW_ROSTER_MAX_AGE_SECS`
  (default 1800 s) after it arrives, and only on an `adapter_attested` instance with `group_policy: members`; an error looking it up means no member access for that read (fail closed). A member sees the turns of the
  conversation that started before they joined (access is decided at read time, not at the turn's start), and sees the tool name of a pending approval in a turn they did not start (never the approval's `id`).
  Roster members of a group conversation receive the owner's user reference `{id, username, integration}` on the entries they may see: intended, the id is not a secret.
  The stream reloads membership on a roster change and at each keepalive, and sends a fresh `snapshot` when the viewer's set of visible turns changed. A member removed by an adapter report loses access at once;
  worst case, an adapter that stops reporting leaves its members in place for `KUBECLAW_ROSTER_MAX_AGE_SECS`.

### GET /v1/activity/turns

`?conversation=<uuid>&limit=<1..500>&cursor=` (limit default 100). Answers `{"epoch", "items": [summary...], "next_cursor"}`: the caller's visible entries, live turns first, then newest first, then turn id. `conversation` filters by the
conversation id. The keyset is a snapshot of the in-memory hub: an entry that ends between two pages can repeat or be missed (owner and delegated lists alike); follow `next_cursor` until it is `null`. With several coordinators (active mode) every coordinator answers the list from the stored turn rows, so it shows every live and recently ended turn of the deployment whichever coordinator serves it, and the fields that need the live event buffer are `null` on a coordinator that does not buffer the entry (above). In active mode ended entries are ordered by `ended_at`; in single mode by `started_at`; when consecutive pages are served by different coordinators an entry whose live and stored times differ by a few milliseconds can repeat or be skipped. Errors: `400 invalid_conversation` (not a UUID), `400 invalid_limit` (outside 1..500), `400 invalid_cursor`, `400 unknown_parameter` (an unknown parameter) or `invalid_<name>` (a malformed one).

The summary: `id` (the turn id), `kind` (`inbound`, `scheduled`, `task_result`, `agent_run`), `parent_turn_id`, `run` (null, or `{id, profile, mode}` for an `agent_run`), `channel_instance`, `conversation_id`,
`conversation_ref`, `conversation_kind` (`direct`, `group`, `unknown`), `user` (the owner as a user reference), `model`, `status` (`running`, `ended`), `outcome` (null while running), `started_at`, `ended_at`,
`model_calls`, `input_tokens`, `output_tokens`, `context_window_tokens`, `last_input_tokens`, `open_tools` (started, not finished), `pending_approvals`, `dropped` and `level` (the reader's level, `status` or
`detail`). It is recomputed from the entry on every read. Fields that need the live event buffer (`model`, `model_calls`, `input_tokens`, `output_tokens`, `context_window_tokens`, `last_input_tokens`, `open_tools`, `pending_approvals`, `dropped`) are `null` when the answering coordinator does not buffer the entry; the list may include such an entry, always at `status` level.

### GET /v1/activity/turns/:turn_id

Answers `{"epoch", "turn": summary, "events": [event...], "dropped"}`: the buffered events, oldest first, projected to the caller's level. A turn the caller cannot see and a turn that does not exist both
answer `404 {"code":"not_found"}` with identical bodies. A background run has its own entry (kind `agent_run`, `parent_turn_id` set); a foreground run's events are in its parent turn's entry. With several coordinators (active mode) a request that reaches a coordinator other than the one that runs the turn is sent on to it with the caller's own credential (one extra hop on the admin listener), so the answer is the same from any coordinator; an ended turn or a finished background run is answered by its last owner while that coordinator's buffer retains it, and otherwise (its owner stopped, the entry expired, or a background run parked on an approval, whose owner is cleared until it resumes) answers `404 not_found` although the list still shows the turn. A forward that cannot reach the owner answers `503 owner_unavailable` (retry); a forwarded request that names another instance than the one it reached answers `421 not_owner`, which a client does not normally see.

### GET /v1/activity/events

A server-sent event stream (merged outside the request timeout). `?turn=<turn_id>` limits it to one turn; an invisible or unknown `turn` still opens the stream, with an empty snapshot (no existence
leak). Errors before the stream opens: `401`, `403 session_required`, `404 activity_disabled`, `400 unknown_parameter`, `429 too_many_streams` with `Retry-After: 5` (at most 64 streams per process and 4 per principal, counted
apart from the approvals streams).
With several coordinators (active mode) `?turn=<turn_id>` is sent on to the coordinator that runs the turn (the same forwarding rule as the detail, with the caller's `Last-Event-ID` and the extra answers `503 owner_unavailable` and `421 not_owner`), so one turn can be followed from any coordinator. The **unfiltered** stream (no `turn`) shows only the events of the coordinator that served it: there is no merge across coordinators, so follow a turn with the per-turn stream and use the list for the whole deployment. The same holds for `GET /v1/delegated/activity/events`.

1. **Snapshot or replay.** The [stream protocol](#streams) applies. The `id` is `<epoch>-<seq>` of the hub: `seq` is unique and increasing per process, a `snapshot` carries the hub's newest seq, and replay is bounded by each visible turn's own event buffer (a turn whose ring dropped events the client has not seen is `reset` with `expired`). A replayed event is projected for the caller's level NOW. The `snapshot` is `{"epoch", "items": [summary...]}`.
2. **Live events.** Each event of a visible turn is sent with `id:` `<epoch>-<seq>`, `event:` the kind and `data:` the projected JSON.
3. **Notices** (never stored, never replayed; their `id` is the seq of the newest stored event at that moment): `turn.dropped {"turn_id","count"}` (the turn's ring overflowed; `count` is its new total, equal for every viewer) and `turn.evicted {"turn_id"}` (the turn left the buffers; fetch history elsewhere). A notice that happened before a `snapshot` is not repeated after it. Because a notice carries the id of the newest stored event and is never replayed, a client that resumes at that id will not receive it again: treat notices as hints (a `turn.dropped` or `turn.evicted` it missed is visible as a gap, and the turn's history is read from `GET /v1/activity/turns/:turn_id`).
4. **Keepalive.** Every 15 seconds the credential is re-checked with the original headers and the caller's admin flag and member set are reloaded before a `: keepalive` comment is sent. Only an authentication failure (a revoked or expired session, `401` or `403`) ends the stream, with `session_expired {}`; any other error (a database or grant lookup failure) is logged and the stream keeps the previous levels.

An event is a JSON object: `id`, `turn_id` (the turn it belongs to), `at` (RFC 3339, milliseconds, UTC), `kind`, `run_id` (the subagent run it belongs to, else absent) and the kind's fields. `[detail]` marks fields present only at
`detail`.

| kind | fields |
|---|---|
| `turn.started` | `turn`: the summary |
| `turn.ended` | `outcome` (`completed`, `failed`, `refused`, `cancelled`, `timed_out`), `ended_at`, `model_calls`, `input_tokens`, `output_tokens` |
| `model.started` | `model_call` (1-based within its loop), `model` |
| `model.finished` | `model_call`, `input_tokens`, `output_tokens`, `stop_reason` (each may be null) |
| `tool.started` | `call_id`, `call_index` (null inside a run, and on a nested gateway call), `tool`; `via` (only on a call a capability made through the gateway's `/mcp`, `capability:<name>`; calls under a service-mode delegation, or a task-mode delegation without a turn id, publish no activity events); [detail] `rationale`, `arguments_json`, `arguments_truncated` |
| `tool.finished` | `call_id`, `call_index`, `tool`, `ok`, `code` (a failure code or null; open-ended: a nested gateway call carries its gateway outcome instead, such as `callee_error`, `cancelled`, `guard_refused` or `approval_required`), `via` (as on `tool.started`, present only on a nested gateway call), `refused_by` (`guard`, `policy`, `approval` or null), `filtered` (`none`, `redacted` or `withheld`), whether a [tool output rule](#tool-output-rules) changed the result (a status field, shown at both levels, with no rule name, count or content), `egress_denied` (present only on a failed tool Job the egress broker refused connections for, at both levels: `{"count": n, "items": [{"reason", "source"}]}`, plus `dest` in each item at the detail level only (it derives from the model's arguments; roster members and delegates read at status level and never see it), at most 5 items, most refused first; `items` is empty when only the folded row exists; `dest` is attacker-influenced text, so show it clipped and escaped; it is not tool output and a stripped detail does not remove it); [detail] `result_text`, `result_truncated` |
| `approval.created` | `approval`: `{id (the owner only), tool, status ("pending"), expires_at, parked}` |
| `approval.resolved` | `approval`: `{id (the owner only), tool, status, resolution}` |
| `run.started` | `run` (`id`, `profile`, `mode`), `parent_run_id` |
| `run.ended` | `status` (`completed`, `max_iterations`, `context_exhausted`, `timed_out`, `cancelled`, `failed`, `waiting`, `pending`), `model_calls`, `tool_calls`, `input_tokens`, `output_tokens` |
| `task.started` | `task_id`, `source` (`capability`, `job`, `agent`), `tool` |
| `task.settled` | `task_id`, `status` (`completed`, `failed`, `cancelled`, `timed_out`) |

`turn.ended` tells `timed_out` from `failed`. A foreground run dropped with its parent ends `run.ended` with `cancelled`; a background run parked on an approval ends its own entry `completed` with a last
`run.ended` of `waiting` (the resumed execution opens a new entry). A `run.ended` of `pending` means the execution ended and the run will resume (a capability run whose park was refused never waited: its entry ends `pending`, and the resume opens a new entry). Background-task settles from store-layer sweeps, a disabled principal or a removed capability are not reported (risk 391). A `task.settled` or `approval.resolved` (and the `tool.finished` of a call still open) that
arrives after its turn ended is shown while the turn is retained: it is added to the ended turn and streamed, and `turn.ended` does not change.

**Bounds.** A turn keeps its last 512 events; the process keeps 256 turns and about 32 MiB of event text. Ended turns are kept for `KUBECLAW_ACTIVITY_RETENTION_SECS` (default 900), then removed. Over the
caps, ended turns are evicted oldest first (`turn.evicted`); if live turns alone exceed the memory cap, the detail fields of the oldest events of the largest live turn are dropped and those events carry
the flag `detail_dropped` set to true at `detail` (risk 393). Publishing never blocks, fails or slows a turn. Metrics: `kubeclaw_activity_events_total{outcome}` (`stored`, `no_entry`) and
`kubeclaw_activity_entries_over_cap_total`.

## Approvals

Operator view of every user's approvals, behind the resource `admin:approvals` (`docs/specs/2026-11-20-v2-structured-approvals.md`
section 4.6). Views are the approval object (every field of [User approvals](#user-approvals), `agent_run`, `parked` and `announced` included)
plus `user` (the owner's current username, `anonymous` for the built-in anonymous principal; `null` once the user row is gone) and never
include `arguments`. They carry `rationale` (string or `null`) exactly as the user API does: the assistant's stated reason,
**untrusted model text** and not part of `arguments_sha256` (see [User approvals](#user-approvals)); the list, the detail
and the deny response all include it. Unlike the user API, operators see anonymous-principal approvals. There is deliberately no admin
approve: an operator can only refuse (except for `kubeclaw/link_device`, which only its owner can decide: an operator cannot decide that one at all).

### GET /admin/approvals

Read on `admin:approvals`. A page of approvals newest first (`limit`, `cursor`); filters `user` (a username; an unknown
one is `404 not_found` naming `user`) and `status` (`400 invalid_status` for an unknown value). `status=refused` is valid for operators only: it lists the `refused` requests of capability-started background runs, which no other listing shows. The owner's `GET /v1/approvals` and the delegated `GET /v1/delegated/approvals` answer `400 invalid_status` for it, and their by-id routes answer `404 not_found` for a refused request. An unfiltered operator list includes refused rows as well. `kubeclaw-admin approval list [--user U] [--status S]`. `status=expired` includes a pending approval past its `expires_at`; `status=pending` does not list it.

### GET /admin/approvals/:id

Read on `admin:approvals`. One approval view, or `404 not_found`. `kubeclaw-admin approval get <id>`.

### POST /admin/approvals/:id/deny

Admin on `admin:approvals`. Declines a pending approval. The model sees `An operator declined this tool call.` (failure
code `approval_declined`) and a repeat of the same call in the turn is refused the same way; the audit row has reason
`operator_denied` and `via` `admin:<principal uuid>`. `200` with the recorded view (never `202`), `409 not_pending` with `status` (for a refused request `status` is `refused`: it was never pending, so an operator cannot deny it), `404 not_found`. `kubeclaw-admin approval deny <id>`. An operator can neither approve nor deny a `link_device` approval: `403 approval_owner_interactive_only` (the request stays pending until it expires), on this route and on the parked-request route alike.

## Agent runs API

Routes under `/v1/agent-runs` let a user start a background subagent run and follow it (`docs/specs/2026-12-02-v2-agent-run-api.md`). They are served on the admin listener, need **no** `admin:*` grant, and are owner-only: a run is visible to, and controllable by, exactly the user who started it. Unless the coordinator runs with `KUBECLAW_AGENT_RUN_API=true`, a START answers `404 agent_run_api_disabled` (after authentication); get, list, cancel and delete keep working for the caller's own runs, so an owner can stop and remove a run the switch left behind.

- **Credentials.** The user's own session token or any API key of that user (an `approvals: true` key is a full key, so it works here too). A missing or unknown credential and the anonymous principal are `401`; there is no admin variant.
- **Authorization.** Only a start is authorized: `invoke api:agent_runs` and `invoke agent:<profile>`, both under the channel instance `kubeclaw-api`, so a start needs the user's own grants AND a role bound to `kubeclaw-api` AND that instance's `ceiling_role` (see INSTALL, "The agent runs API"). A start without any of the three is `403 api_not_permitted` and writes an audit row with `via` `api`. Reading, cancelling and deleting need only authentication and ownership.
- **One answer for foreign ids.** An id that does not exist, another user's run, a run started by chat or a capability, and a run of another channel are one `404 not_found`.
- **Object.** `{id, kind, user, profile, status, terminal, created_at, started_at, ended_at, deadline_at, iterations, tool_calls, model_calls, input_tokens, output_tokens, approvals, approval_count, pending_approval_id, last_approval, task, is_error, api_key, result, result_source}`; every key is always present, timestamps are RFC 3339 UTC. `api_key` is `{id, name}` of the API key that started it (the name as it was at the start, so it stays after the key is revoked; never the key), or `null` for a start with a session. `status` is a run status (the table under [GET /admin/agent-runs](#get-adminagent-runs)): `pending`, `running` and `waiting` are not terminal. `kind` is `agent_run`; `user` is the caller as a user reference; `terminal` is `true` for every final status (a client waits on it, not on a list of statuses). `approvals` is `true` for a run started with `approvals: true` (it may park on approvals); `approval_count` is how many times it parked. `pending_approval_id` names the approval a `waiting` run is parked on (the id only, never the arguments; decide it on [`/v1/approvals`](#user-approvals)). `last_approval` is the run's most recent approval request that is no longer pending, `{id, outcome, decided_at}` with `outcome` `approved`, `denied`, `expired`, `cancelled` or `refused` (refused by a limit, see capability run approvals), or `null`. `task` is the text the run was started with. `is_error` is `null` until the run ends, then `true` for `timed_out`, `cancelled` and `failed`. `result` is `null` until the run ends; then it is the report text (the text blocks of the run's task result, the framing header line removed, at most 16000 characters, cut with no flag in the object, already filtered by the tool output rules) with `result_source` `"task"`, or, when that text is gone (task-result retention cleared it) or was never written (a run cancelled, timed out or failed before it reported), the run's preview (at most 2000 characters) with `result_source` `"preview"`, or `null` and `null` when there is nothing. Files and links the run produced are not returned.
- **Headers.** Every response carries `Cache-Control: no-store`.
- **Code summary.** `401`; `404 agent_run_api_disabled` (start only), `404 not_found`; `400 invalid_idempotency_key` / `invalid_content_type` / `invalid_json` / `invalid_body` / `unknown_field` / `invalid_<field>` (`invalid_profile`, `invalid_task`, `invalid_deadline_secs`, `invalid_approvals`, `invalid_attachments`, `invalid_max_iterations`; `field` names it) / `unknown_parameter` / `unexpected_body` (cancel) / `invalid_wait` / `invalid_status` / `invalid_limit` / `invalid_cursor`; `403 api_not_permitted` / `agent_not_available`; `409 idempotency_key_used` / `request_in_progress` / `run_not_terminal` / `conversation_busy`; `429 too_many_runs` / `quota_exceeded` / `capacity_reached` / `too_many_waiters`; `503 agent_run_api_unavailable` / `start_busy`.

### GET /v1/agent-profiles

The agent profiles this caller could name on [`POST /v1/agent-runs`](#post-v1agent-runs) right now. No `admin:*` grant. Session, plain key or approvals key; a tool-call key is `403 key_scope` (it cannot start agent runs). Query: `limit`, `cursor`. `{"items": [...], "next_cursor": ...}` sorted by name. The same gates as a start (`401`, `404 agent_run_api_disabled`, `503 agent_run_api_unavailable`).

An item: `name`, `description`, `default_deadline_secs` and `tools` (the **registry** tools a run of that profile would be offered for this caller: the profile's tool list intersected with what the caller is granted under the API channel's ceiling, for a start without `approvals`; names only). The tools of a capability are known only by asking the capability, and this route contacts no capability and mints no token, so the tools a run is offered from a capability are **not enumerated here** (the run still offers them to its model). A profile appears when the start's own checks pass: the caller holds `invoke agent:<name>` (and `invoke api:agent_runs`) under the API ceiling, the profile allows background runs and its model is allowed. The reserved direct-call profile `kubeclaw-tool-call` never appears. Computed by the start's code under a non-auditing policy view (no audit row, no quota). **Not shown**: the system prompt, the model, the thinking budget, iteration and token limits, the timeout (operator configuration; the run object shows only the profile's name). `kubeclaw-admin agent-profiles mine`.

### POST /v1/agent-runs

Starts a background run as the authenticated user. Optional header `Idempotency-Key` (1 to 128 visible ASCII characters). Body, a strict JSON object (an unknown key is `400 unknown_field`; the body needs `Content-Type: application/json`): `profile` (string, an agent profile name that allows background mode), `task` (string, 1 to 16000 characters), `deadline_secs` (optional integer `30..=86400`, clamped to `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`, the profile's default when absent) and `approvals` (optional boolean, default `false`: `false` leaves every approval-gated tool out of the run, `true` lets a gated call park the run for a decision on `/v1/approvals`). `attachments` is refused (`400 invalid_attachments`, field `attachments`: `attachments are not supported by this API`). `max_iterations` (optional integer `1..=100`) lowers the profile's model-call limit for this run: above the profile's effective `max_iterations` (its value held to `KUBECLAW_AGENT_MAX_ITERATIONS`) is `400 invalid_max_iterations` (field `max_iterations`, text `max_iterations is above this profile's limit`, which does not say the limit); it can never raise it. The value is stored in the run's `profile_snapshot` (so a resumed run keeps it; `GET /admin/agent-runs/<id>` shows it there), and a replay of the same `Idempotency-Key` answers the existing run whatever `max_iterations` it sends.

Success is `202` with the run object (status `pending`, `result` `null`) and `Location: /v1/agent-runs/<id>`. With an `Idempotency-Key` the run id is derived from the user, the key and the profile: a repeat answers `200` with the CURRENT object of that run (the repeated body is not compared, so the same key and profile with another task returns the first run). A key stays used for good: after the run was deleted, erased or removed by retention the same key is `409 idempotency_key_used`. Without the header a start is not idempotent.

Refusals, in the order they are checked: `401`; `404 agent_run_api_disabled`; `400 invalid_idempotency_key` (field `Idempotency-Key`); `400 invalid_content_type` / `invalid_json` / `invalid_body` / `unknown_field` / `invalid_<field>` (`field` names the one at fault); `503 agent_run_api_unavailable` (no starter wired, or the `kubeclaw-api` instance does not exist); `403 api_not_permitted`; `409 idempotency_key_used`; `403 agent_not_available` (an unknown, forbidden or background-incapable profile, or a model that is no longer allowed: one answer for all); `400 invalid_max_iterations` (above the profile's limit); `429 too_many_runs` (`KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` non-terminal API runs); `429 quota_exceeded` (the `agent_run` or `task_create` quota); `429 capacity_reached` (20 running tasks for the user, or `KUBECLAW_AGENT_MAX_BACKGROUND`); `409 request_in_progress` (the start waited 10 seconds behind another start of the same user, in process or at the database lock; retry); `503 start_busy` with `Retry-After: 2` (all start slots of the process, a quarter of the database pool, stayed taken by other users' starts for the 10 seconds; retry); `500`. A start takes the user's own in-process turn first and a slot only after it, so one user's queued starts never hold slots other users need. A refusal before the run is created writes no task row and does not use the key; the exception is a `429 capacity_reached` whose text says the key is used up (a concurrent start of another source took the last running-task slot): after that, and after `409 idempotency_key_used`, retry with a new key. For an approval-gated run, the sequence of start, poll, read the request and decide it is worked in INSTALL "The agent runs API", "Approvals".

#### The workload gateway route

The same path on the workload gateway is a different route on a different listener, not this one: it is served on the workload gateway to a capability that holds a Turn-mode delegation (`x-kubeclaw-delegation`), and is listed here because its manifest key and its audit rows are an operator concern. Body `{profile, task, attachments?}` (strict, at most 64 KiB), response `{run_id, status, isError, content}` with `Cache-Control: no-store`; the call is synchronous and bounded by about 110 seconds. Refusals, in the order they are checked: `429 concurrency_cap` (pool of 8, at most 4 per capability; not audited), `401` (`no_token`, `invalid_token`, `turn_ended`), the usual session refusals (`depth_exceeded`; Turn mode does not check the user's status, so a disabled user is refused later by the `invoke` authorizations with the generic `agent profile not available`), `403 wrong_kind` (not a Turn-mode token, or `via` not `capability:`), `403` `subagent runs cannot start subagent runs` (a token minted inside a run), `400 invalid_request_error`/`413 request_too_large`/`408 request_timeout` (body, or a body not received in time), `403 not_declared` (the live manifest's `uses.agents`, or `uses.attachments` with attachments, does not allow it), `503 agent_runs_unavailable` (no launcher wired), `403` `the delegation expires too soon to start a subagent run` (less than 10 seconds of token life), `429 nested_budget_exceeded`, `403 agent profile not available` / `attachment not available` (the user lacks `invoke tool:kubeclaw/run_agent`, `invoke agent:<profile>` or `invoke tool:kubeclaw/read_attachment`, under the channel ceiling), `403 subagent limit reached for this turn`, `403 quota exceeded for agent_run; retry after <n>s` and, for an anonymous identity without access on the channel, `403 not permitted: this identity has no access on this channel`. Every refusal after the principal is known writes a deny row with `via` set to `capability:<name>`, except the 429 of the concurrency pool. The same path also starts BACKGROUND runs for a capability that holds a Task-mode delegation (`"background": true`, optional `deadline_seconds` and `Idempotency-Key`; `202` with the run object, run id = the child task id), with the sibling gateway routes `GET /v1/agent-runs`, `GET /v1/agent-runs/:id[?wait=0..25]` and `POST /v1/agent-runs/:id/cancel` for the capability's own runs; these are not in the OpenAPI document. A Turn token with `background: true` is `403 wrong_kind`. The new refusals are `409 task_not_running`, `409 task_deadline_too_close`, `409 idempotency_key_used`, `409 request_in_progress`, `429 too_many_runs`, `429 task_budget_exceeded`, `503 start_busy` and `503 database_busy`; a capacity refusal (the user's running-task limit, 20 by default, or the global cap) is audited with the code `concurrency_cap`, a route or waiter permit `429` is not. The audit rows of the start's authorization carry `via` `capability:<name>`, the child task's own rows `via` `agent:<profile>`. Full description: [capability author guide 5q](capability-author-guide.md#5q-starting-subagent-runs-post-v1agent-runs).

### GET /v1/agent-runs

The caller's API runs, newest first, in the standard `{items, next_cursor}` page (`limit`, `cursor` as every list). Filters: `status` (a run status, else `400 invalid_status`) and `profile`; an unknown parameter is `400 unknown_parameter`. An item is the run object without `task`, `result`, `result_source`, `pending_approval_id` and `last_approval`. (An operator reads the history of a run's approvals on `/admin/approvals`.)

### GET /v1/agent-runs/:id

The run object. `404 not_found` for an id that is not a UUID, as for any id that is not the caller's; `404` as above. `wait` (an integer `0..=25`, seconds; else `400 invalid_wait`, field `wait`; `0` and absent are the same) long-polls: a run that has ended answers at once, otherwise the server re-reads the run once a second until it ends or `wait` seconds passed and answers the object as it then is (a run that is still not terminal is a normal `200`: call again). A long-poll holds a permit, at most 4 per user and 64 per process, otherwise `429 too_many_waiters`; a read of a finished run never needs one.

### GET /v1/agent-runs/:id/events

The run as a [stream](#streams) (no `wait`; any query parameter is `400 unknown_parameter`; the same `404` and credentials as `GET /v1/agent-runs/:id`; no new permission). Frames: `snapshot` (the run object as `GET` shows it), then `run.updated` (the run object) whenever the observed status or pending approval changes, `approval.created` when the run parks on an approval and `approval.resolved` when it leaves it (the approval object, see below; an approval whose arguments can no longer be read, because it expired or the run left it before the frame was built, is not announced, although the run object still shows its `pending_approval_id` until the run leaves it), and, when the run ends, a final `run.updated` whose `terminal` is `true`, followed by a normal close of the stream. A run that is already over at open gets `snapshot` and that final `run.updated` straight away. A run that is deleted while followed sends `run.deleted {"id"}` and closes. A stream opened while the run is parked sends `approval.created` right after the snapshot. The run's status exists only in the database: the stream re-reads it every 500 ms (and at once when a decision is committed), so it reports the states it observes, not every transition (a run that parks and resumes within one interval shows neither). Ids are `run-<epoch>-<n>`, `n` counting the frames of this connection; nothing is kept for replay, so a `Last-Event-ID` is always `reset` (`expired` for an id of this process's run streams, `restart` for another process's, `unknown_id` for any other) followed by a `snapshot`. At most 4 per user and 64 per process (`429 too_many_streams`).

**The pending approval of a run, by credential (O10).** The approval object of `approval.created` and of the `approval` route is `GET /v1/approvals/:id`'s, so it can name the tool, the reasons and the arguments. The key that STARTED the run (`api_key` of the run object: a plain key, an `approvals` key or a tool-scoped key), an API key with the `approvals` flag, and the owner's session get the owner projection WITH `arguments` and `arguments_sha256`. Any other key of the same user (one that neither started the run nor has the `approvals` flag) gets NO approval frame on the stream at all (only `snapshot` and `run.updated`, whose run object shows `status: waiting` and `pending_approval_id` exactly as the plain `GET` does) and `404 not_found` from the `approval` route: runs started by another key or in a session are unchanged for it. The first time arguments are delivered to a KEY this way an `authz_audit` row is written (principal the owner, verb `read`, resource `approval:<id>`, `via` `api_key:<key id>`, once per key and approval, durable); if it cannot be written the arguments are not delivered (the `approval` route answers its error, the stream sends no approval frame and tries again at the next poll). A session is the owner's own reading and writes nothing. A key without the `approvals` flag never decides: `POST /v1/approvals/:id/decision` and `GET /v1/approvals/:id` stay `403 approvals_key_required` for it. `approval.resolved` never carries arguments.

### GET /v1/agent-runs/:id/approval

The approval a parked (`waiting`) run is waiting on, with `arguments` and `arguments_sha256`, for the credentials of the owner projection above. `404 not_found` for a run that is not parked, for a run that is not the caller's, and for a key outside the owner projection; `403 key_scope` for a tool-scoped key (this route is not a tool-call route).

### POST /v1/agent-runs/:id/cancel

Empty body. Cancels the run's task (`cancelled_by` `api:<user>`, one audit row `task:<id>`, `task cancelled via api`). `202` with the object when this call cancelled it (the status may still read `running` or `waiting`: the run ends within seconds, poll or `wait`); `200` with the object when the task had already ended (idempotent); `404 not_found` for an id that is gone (a cancel is not a delete).

### DELETE /v1/agent-runs/:id

Deletes a run that has ended, with its conversation and stored data; `204`, and `204` again once it is gone (an id that is not the caller's answers the same, so it tells nothing). A run that has not ended is `409 run_not_terminal` (`cancel the run first`); `409 conversation_busy` when the run's turn slot could not be taken in time (retry). The deletion writes one audit row (`conversation:<uuid>`, `via` `api`). The run's `Idempotency-Key` is burned. `404` as above, and for a run deleted meanwhile.

## Tool calls API

Routes under `/v1/tool-calls` let a user run ONE tool call with given arguments, with no model in between, and follow it (`docs/specs/2026-12-05-v2-tool-call-api.md`). A tool call is an API run of the reserved profile `kubeclaw-tool-call`, so it takes the same path as a tool call a model makes in a run: the user's grants and the API channel's ceiling, the argument schema, the `tool_invocation` quota, the argument guards, the approval gate, the Job behind the broker, the output rules and the audit. The routes are served on the admin listener, need **no** `admin:*` grant, are owner-only, and share the switch of the agent runs API: unless the coordinator runs with `KUBECLAW_AGENT_RUN_API=true`, a START answers `404 agent_run_api_disabled`; get, list, cancel and delete keep working for the caller's own calls.

- **Credentials.** The user's own session token, any ordinary API key of that user, or a **tool-call key** (a key created with `tools`, see [POST /admin/users/:username/api-keys](#post-adminusersusernameapi-keys)). A tool-call key authenticates these routes, `GET /v1/session`, `GET /v1/openapi.json` and `GET /v1/tools` (narrowed to its scope), and nothing else (every other route answers `403 key_scope`), and it starts calls only for the tools it names (`403 key_scope` otherwise, before anything is looked up); its reads, cancels and deletes cover all of the user's calls. A missing or unknown credential and the anonymous principal are `401`.
- **Authorization.** Only a start is authorized: `invoke api:tool_calls` under the channel instance `kubeclaw-api` (the user's own grant AND a role bound to `kubeclaw-api` AND that instance's `ceiling_role`, as for `api:agent_runs`; neither permission includes the other), else `403 api_not_permitted` with an audit row (`via` `api`). The tool itself must be one the user could be offered in an API run: granted to the user and inside the ceiling, a **foreground registry tool** (not a built-in, a capability tool, the sandbox tool or a background tool), and not approval-gated unless the start said `approvals: true`. Anything else is one answer, `403 tool_not_available` (`tool not available`), which writes and spends nothing.
- **Task-bound calls.** A start may bind the call to a running capability task with `bound_task` (`docs/specs/2027-01-01-v2-task-bound-tool-calls.md`): the caller then also needs `invoke task_call:<capability>` under `kubeclaw-api` (the user's grant AND the ceiling, audited with `via` `api`, checked before any task is read; nothing grants it by default, and `task_call:*` is every capability), else `403 task_not_permitted`. The task must be a `running` capability task of that capability inside its deadline whose user is an active human user; every other case (unknown, ended, another capability's, a job or agent task, a disabled or anonymous owner) is one `404 not_found` with `field` `bound_task` and one text. A task of ANOTHER user also needs the caller to be an integration user (`kubeclaw-admin user set-integration <u> on`), else `403 task_not_permitted`. The call runs under a copy of the task's target scope (scoped broker token, the task's per-task NetworkPolicy for a `network: profile` pod when `KUBECLAW_TASK_NETWORK_POLICIES` is on), never outlives the task (its deadline is at most the task's, and it ends `failed` with `the task this call was bound to is no longer running` when the task stops or its user is disabled), and, while the call's run row exists, a later target scope on that task is refused as too late. The task's user is the call's **subject**: the call counts against the subject's `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` and `agent_run` and `task_create` quotas (the `tool_invocation` quota and the running-task cap stay the caller's) and is erased with the subject. What may be called, the approval gate (decided by the caller, never the subject), the credentials and the audit principal stay the caller's. A task's host targets are reached only through the broker with the scoped token: there is no CONNECT path.
- **One answer for foreign ids.** An id that does not exist, another user's call and an agent run's id are one `404 not_found` (and a tool call's id is a `404` on `/v1/agent-runs`).
- **Object.** `{id, kind, user, tool, arguments, status, terminal, created_at, started_at, ended_at, deadline_at, approvals, api_key, pending_approval_id, last_approval, job_name, is_error, result, truncated, bound_task, subject}`; every key is always present, timestamps are RFC 3339 UTC. `bound_task` is `{capability, external_id}` of the task a task-bound call was bound to (the external id as the task stores it), else `null`. `subject` is `{id}` of that task's user, else `null`: the id only, never a username. `api_key` is `{id, name}` of the API key that started it (the name as it was at the start, so it stays after the key is revoked; never the key), or `null` for a start with a session. The approval of a parked call carries the same object as `agent_run.api_key`, so the person deciding sees which key asked. `status` is a run status (the table under [GET /admin/agent-runs](#get-adminagent-runs)). `kind` is `tool_call`; `terminal` is as on a run; `approvals` is whether the start asked for approvals (a call parks at most once, so there is no count). `pending_approval_id` names the approval a `waiting` call is parked on (decide it on [`/v1/approvals`](#user-approvals)); `last_approval` is as on a run. `job_name` is the name of the Kubernetes Job the call was registered under just before dispatch (its pod is `kubectl get pods -l job-name=<job_name>`); the Job may not exist if its creation failed or the runner is not `kubernetes`. It is `null` until the call is dispatched, when it never was (refused before dispatch, not approved), and after the registration is pruned (by retention, at the earliest about a week after the Job ended, or by an erase). `is_error` and `result` are `null` until the call ends. A call that `completed` carries the tool's own text as `result` and the tool's own error flag as `is_error`; a call that ended any other way (`timed_out`, `cancelled`, `failed`) has `is_error` `true` and the run's report (or `null`) as `result`. `truncated` is `true` when the tool's text was longer than a call can return (about 15000 characters of JSON) and was cut.
- **Limits.** `tool` and `arguments` together are at most 16000 characters. A call counts as an API run for `KUBECLAW_AGENT_RUN_API_MAX_PER_PRINCIPAL` and the `agent_run` and `task_create` quotas (of its subject when it is task-bound), and it is listed under [GET /admin/agent-runs](#get-adminagent-runs) with profile `kubeclaw-tool-call`. It makes no model request and records no tokens, but a usage budget that is already spent refuses it like any run.
- **Headers.** Every response carries `Cache-Control: no-store`.
- **Code summary.** `401`; `404 agent_run_api_disabled` (start only), `404 not_found`; `400 invalid_idempotency_key` / `invalid_content_type` / `invalid_json` / `invalid_body` / `unknown_field` / `invalid_<field>` (`invalid_profile`, `invalid_task`, `invalid_deadline_secs`, `invalid_approvals`, `invalid_attachments`, `invalid_bound_task`; `field` names it) / `unknown_parameter` / `unexpected_body` (cancel) / `invalid_wait` / `invalid_status` / `invalid_limit` / `invalid_cursor`; `403 key_scope` / `api_not_permitted` / `task_not_permitted` / `tool_not_available`; `409 idempotency_key_used` / `request_in_progress` / `run_not_terminal` / `conversation_busy`; `429 too_many_runs` / `quota_exceeded` / `capacity_reached` / `too_many_waiters`; `503 agent_run_api_unavailable` / `start_busy`.

### GET /v1/tools

What this caller could call through [`POST /v1/tool-calls`](#post-v1tool-calls) right now. No `admin:*` grant. Session, plain key, approvals key or a tool-call key (the key's scope narrows the list: a tool the key does not name never appears). Query: `name=<exact name>` (optional), `limit`, `cursor`; anything else is `400 unknown_parameter`. `{"items": [...], "next_cursor": ...}` sorted by name. The same gates as a start: `401`, `404 agent_run_api_disabled` while `KUBECLAW_AGENT_RUN_API` is off, `503 agent_run_api_unavailable`. `?name=` and a tool-call key's scope narrow the registry before anything is decided.

An item: `name`, `description`, `args_json_schema` (the argument schema as registered) and `requires_approval` (true when a call is gated: the start must say `approvals: true` and the owner decides on `/v1/approvals`; a gated tool is listed because a start with approvals would accept it). **The rule for gated tools is the same for every credential**: `approvals: true` on `POST /v1/tool-calls` is accepted from a login session, a plain key, an approvals key and a tool-call key alike (the call parks until its owner decides, through a session or an approvals key; whether the key may itself decide is the approvals flag and never part of starting), so a gated tool is listed with `requires_approval: true` for each of them, subject to the same grants, ceiling and a tool-call key's scope. A test starts every listed and unlisted tool with and without `approvals` under every credential kind.

**One decision with the start.** The list is computed by the code that decides a start (the user's grants intersected with the API channel's ceiling, foreground registry tools only, approval-gated tools only with `approvals`), under a non-auditing view of the policy engine that loads the caller's grants and the API channel's ceiling once per request (the decision is the engine's own, so the listing costs a bounded number of queries whatever the size of the registry): a listing writes no `authz_audit` row, spends no quota and takes no slot. A tool listed here is startable and a tool not listed answers `403 tool_not_available`, except for a race (a grant or the registry changing between the two requests). A caller without `invoke api:tool_calls` (user or ceiling) gets an empty page; its start answers `403 api_not_permitted`.

**Not shown**: images, resources, exec, volumes, the credentials a tool uses (the caller cannot learn credential names elsewhere), timeouts and every other operator-side manifest field. `kubeclaw-admin tools mine`.

### POST /v1/tool-calls

Starts a call as the authenticated user. Optional header `Idempotency-Key` (1 to 128 visible ASCII characters; the id is derived from the user and the key, a repeat answers `200` with the current object, and a key stays used for good as on `/v1/agent-runs`). Body, a strict JSON object (an unknown key is `400 unknown_field`; the body needs `Content-Type: application/json`): `tool` (string, 1 to 128 characters, the registered name), `arguments` (optional object, default `{}`), `deadline_secs` (optional integer `30..=86400`, default 300, clamped to `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`), `approvals` (optional boolean, default `false`: `true` lets an approval-gated tool park the call for a decision on `/v1/approvals`) and `bound_task` (optional object `{capability, external_id}`, both strings: a capability name and the task's external id, 1 to 128 of `A-Z a-z 0-9 . _ : -` starting with a letter or digit, matched case-insensitively; binds the call to that running capability task, see **Task-bound calls** above; malformed is `400 invalid_bound_task`, an unknown member `400 unknown_field` with `field` `bound_task.<name>`). A replay of an `Idempotency-Key` answers the first call whatever `bound_task` the repeat names.

Success is `202` with the object (status `pending`) and `Location: /v1/tool-calls/<id>`. Refusals, in the order they are checked: `401`; `404 agent_run_api_disabled`; `400 invalid_idempotency_key`; `400 invalid_content_type` / `invalid_json` / `invalid_body` / `unknown_field` / `invalid_<field>`; `403 key_scope` (a tool-call key that does not name the tool); `503 agent_run_api_unavailable`; `403 api_not_permitted`; `403 task_not_permitted` (the grant); `409 idempotency_key_used` (and the replay `200`); `404 not_found` (`field` `bound_task`); `403 task_not_permitted` (another user's task, the caller not an integration user); `403 tool_not_available`; then the run refusals of [POST /v1/agent-runs](#post-v1agent-runs) (`429 too_many_runs`, `429 quota_exceeded`, `429 capacity_reached`, `409 request_in_progress`, `503 start_busy`). `kubeclaw-admin tool-call start --tool <name> [--arguments '<json>'] [--approvals] [--bound-task-capability <capability> --bound-task <external_id>] [--wait N]`.

### GET /v1/tool-calls

The caller's tool calls, newest first, in the standard `{items, next_cursor}` page (`limit`, `cursor` as every list). Filter: `status` (a run status, else `400 invalid_status`); `profile` and any unknown parameter are `400 unknown_parameter`. An item is the call object without `arguments`, `result`, `is_error`, `truncated`, `pending_approval_id`, `last_approval` and `job_name`.

### GET /v1/tool-calls/:id

The call object. `404 not_found` for an id that is not a UUID, as for any id that is not the caller's; `404` as above. `wait` (an integer `0..=25`, seconds) long-polls exactly as [GET /v1/agent-runs/:id](#get-v1agent-runsid), under the same permits.

### GET /v1/tool-calls/:id/events

The call as a [stream](#streams), exactly as [GET /v1/agent-runs/:id/events](#get-v1agent-runsidevents) streams a run (frames, ids, the approval projection by credential, the 429 cap), for the credentials of `GET /v1/tool-calls/:id`, a tool-scoped key included: the key that started a parked call reads the tool and arguments it is waiting on.

### GET /v1/tool-calls/:id/approval

The approval a parked call is waiting on, as [GET /v1/agent-runs/:id/approval](#get-v1agent-runsidapproval): `arguments` and `arguments_sha256` for the key that started the call, an `approvals` key and the owner's session; `404 not_found` otherwise and when the call is not parked.

### POST /v1/tool-calls/:id/cancel

Empty body. Cancels the call as [POST /v1/agent-runs/:id/cancel](#post-v1agent-runsidcancel) cancels a run: `202` with the object when this call cancelled it, `200` when it had already ended; a tool Job that is running is stopped.

### DELETE /v1/tool-calls/:id

Deletes a call that has ended, with its stored data; `204`. `409 run_not_terminal` for a call that has not ended, `409 conversation_busy` when its slot could not be taken in time. The call's `Idempotency-Key` is burned. `404` as above.

## Subagents

Profiles and runs of coordinator-run subagent loops (`docs/specs/2026-11-21-v2-subagents.md` sections 4.2 and Q18).

### GET /admin/agent-profiles

Grant `admin:agent_profiles`, read. Paginated list of profiles ordered by name (at most 20 exist). A profile is
`{name, description, system_prompt, model, tools, max_iterations, effective_max_iterations, max_output_tokens, timeout_secs,
default_deadline_secs, modes, thinking_budget_tokens, updated_at}`; `effective_max_iterations` is read-only, the stored `max_iterations` held to
the operator ceiling `KUBECLAW_AGENT_MAX_ITERATIONS` (the most model calls a run of this profile makes; it differs from `max_iterations` only after the ceiling was lowered); `model`, `max_output_tokens` and
`thinking_budget_tokens` are `null` when they follow the coordinator (the last: inherit the deployment thinking budget). A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

### PUT /admin/agent-profiles/:name

Grant `admin:agent_profiles`, admin. Body: `description` (1 to 300 characters, no control characters, not blank),
`system_prompt` (1 to 32000 characters) and `tools` (array of at most 128 strings: an exact tool name, `"*"`, or
`"<capability>__*"`) are required. Optional: `model` (`null` or the coordinator model or one of
`KUBECLAW_GATEWAY_ALLOWED_MODELS`), `max_iterations` (1 to 25 by default, up to the operator ceiling `KUBECLAW_AGENT_MAX_ITERATIONS`, at most 100; default 10; a larger value is `400 invalid_agent_profile`, `field` `max_iterations`, `max_iterations must be an integer from 1 to <max>`), `max_output_tokens` (1 to
`KUBECLAW_MAX_OUTPUT_TOKENS`, default `null` = that value), `timeout_secs` (10 to 600, default 300),
`default_deadline_secs` (30 to 86400, default 3600), `modes` (`foreground`, `background` or `both`, default),
`thinking_budget_tokens` (`null` or absent = inherit `KUBECLAW_THINKING_BUDGET_TOKENS`, `0` = off, or an integer from 1024 to
below the profile's effective max output tokens, that is `max_output_tokens` capped by `KUBECLAW_MAX_OUTPUT_TOKENS`). Each `tools` item is `"*"` or 1 to 128 characters of `A-Z`, `a-z`, `0-9`, `_` and `-` (the model-visible tool-name charset), optionally ending in `__*`, or exactly `kubeclaw/run_agent` or `kubeclaw/sandbox_exec` (the sandbox tool is never selected by `"*"`); duplicates are refused. In a run under a target scope a capability tool is offered only when the profile's `tools` names it exactly (`<capability>__<tool>`); `*` and `<capability>__*` do not select it. Registry tools selected by `*` stay. `system_prompt` must not contain NUL.
`name` in the body, if present, must equal the URL name (lower-case letters, digits and single underscores, at most 61
characters); unknown fields are refused. `201` on create, `200` on update, with the stored profile plus `warnings` (an
array, present only when non-empty) naming `tools` items that match no registered tool or capability, and a profile that inherits a deployment thinking budget that is not below its effective max output tokens ("this profile inherits a thinking budget that does not fit its max_output_tokens; its runs will not think"), and, for each capability `Y` some item selects whose live `uses.capabilities` names a capability `Z` that no item selects a tool of, `capability <Y> calls capability <Z> through /mcp, but no item of this profile selects a tool of <Z>; such calls are refused in runs of this profile (KUBECLAW_GATEWAY_RUN_SCOPE=enforce)` (a `*` item selects every capability; the warning never blocks the write). `400
invalid_agent_profile` with `field` naming the first offending field (`body` for an unknown field); `409 limit_reached`
for a 21st profile.

### GET /admin/agent-profiles/:name

Grant `admin:agent_profiles`, read. One profile; `404` when absent.

### DELETE /admin/agent-profiles/:name

Grant `admin:agent_profiles`, admin. `204` (repeatable). A run already started keeps its snapshot.

### GET /admin/agent-runs

Grant `admin:agent_runs`, read. Note that this grant exposes other users' task text, profile snapshots and result previews, as `admin:tasks` does, with one exception: **operators never see the arguments or the output of a direct tool call.** For an item of `kind: "tool_call"` (here, on `GET /admin/agent-runs/:id`, in the cancel's answer, and on the task of such a run under `/admin/tasks*`) the view carries `tool` (the name), `bound_task` (`{id, capability, external_id}` of the task a task-bound call was bound to, else `null`) and `subject` (the user reference of that task's user, with the username, else `null`) and omits `task`, `result_preview`, `result`, `attachments`, `progress`, `progress_at` and, on the task, `description`, `result_preview`, `progress`, `progress_at` and `result_content`; only the owner (`/v1/tool-calls`) reads them. This is enforced in the operator projections (`admin/agent_routes.rs`, `admin/task_routes.rs`); the audit and usage rows are unaffected. Paginated, newest first. Query `user` (a username; an unknown one is `404` naming `user`),
`conversation` (UUID), `status` (any value of the table below), `profile`, `capability` (a capability name: only the runs that capability started, `started_via = capability:<name>`) and `parent_task` (a task UUID: only the runs whose task is a child of it); a bad `status` (`400 invalid_status`), `conversation` or `parent_task` (`400 invalid_id`) or `capability` (`400 invalid_capability`) is refused naming it. A run in a list is `{id, profile,
kind, user, status, terminal, mode, conversation_id, channel_instance, conversation_ref, parent_turn_id, parent_tool_use_id, task_id,
model, iterations, tool_calls, model_calls, input_tokens, output_tokens, approvals, approval_count, is_error, result_preview, created_at,
started_at, ended_at, deadline_at, started_by, started_via, parent_task, progress, progress_at, api_key}`: A page: `limit` and `cursor` as on every list ([Pagination](#pagination)).

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | UUID | the run |
| `profile` | string | the profile name the run was admitted with (its full snapshot is on the detail) |
| `mode` | string | `foreground` (inside the parent turn) or `background` (a task of its own) |
| `kind` | string | `agent_run`, or `tool_call` for a direct tool call (a run of the reserved profile `kubeclaw-tool-call`) |
| `user` | user reference | the owning user |
| `terminal` | boolean | `true` for every final status (the six terminal ones below), `false` for `pending`, `running` and `waiting` |
| `approvals` | boolean | whether the run may park on approvals (decided at admission and never recomputed: `true` when the parent turn has a user present who could be asked, or for a capability-started background run when the operator opted the capability and profile in with `approvals: true` in its `uses.agents` entry; otherwise the run's tools exclude every approval-gated tool) |
| `approval_count` | integer | how many times the run has parked on an approval |
| `is_error` | boolean or `null` | `null` until the run ends, then `true` for `timed_out`, `cancelled` and `failed` |
| `deadline_at` | RFC 3339 or `null` | the deadline of an API run's task; `null` for any other run |
| `conversation_id`, `channel_instance`, `conversation_ref` | UUID, string, string | the conversation the run belongs to |
| `parent_turn_id`, `parent_tool_use_id` | string | the turn and the model tool call that started it; `parent_tool_use_id` is `""` for a capability-started run |
| `task_id` | UUID or `null` | the background task row of a `background` run; `null` for a foreground run |
| `status` | string | see the status table below |
| `model` | string or `null` | the profile's `model` override at admission; `null` when the profile follows the coordinator model |
| `iterations`, `tool_calls`, `model_calls` | integers | usage so far |
| `input_tokens`, `output_tokens` | integers | token usage so far |
| `result_preview` | string | see below |
| `created_at`, `started_at`, `ended_at` | RFC 3339, the last two `null` until they happen | admission, first start, end |
| `started_by`, `started_via` | string, string or `null` | below |
| `parent_task` | object or `null` | `{id, external_id}` of the capability's task a capability-started background run is a child of; `null` for every other run |
| `progress`, `progress_at` | string or `null`, RFC 3339 or `null` | the latest progress note of the run's task and when it was written (text a capability or tool wrote, at most 200 characters: show it as text); both `null` for a run without a task note, and omitted on a direct tool call |
| `api_key` | object or `null` | `{id, name}` of the API key that started an `api` run or a direct tool call (the name as it was at the start; never the key); `null` for a start with a session and for every other `started_by` |

| `status` | Meaning |
| --- | --- |
| `pending` | a background run admitted with its task row and not yet started or claimed |
| `running` | executing; a background run has an owner and a lease (`owner_instance`, `lease_until` on the detail) |
| `waiting` | a background run **parked on an approval**: its tool call needs a decision, so the run has no owner and no lease and is never claimed, renewed or recovered until the approval is decided or expires (the detail's `pending_approval_id` names it; the request is `parked: true` in [Approvals](#approvals)). It is not terminal |
| `completed` | finished with a report |
| `max_iterations`, `context_exhausted`, `timed_out` | stopped by the profile's iteration cap, by running out of context, or by its timeout / deadline |
| `cancelled`, `failed` | cancelled before it finished, or failed (a model, tool, attachment or resume failure) |

`pending`, `running` and `waiting` are the non-terminal statuses; the other six are terminal. `started_by` is `model` (a `run_agent` or `start_agent` call), `capability` (`POST /v1/agent-runs` on the workload gateway) or `api` (`POST /v1/agent-runs` on this listener, [Agent runs API](#agent-runs-api); channel instance `kubeclaw-api`); `started_via` is `capability:<name>` for a capability-started run and `null` otherwise. For a capability-started run `parent_tool_use_id` is `""` and `result_preview` holds the report text as the capability received it (no parent guard ran over it). `result_preview` is at most 2000 characters: the text after the parent's redaction guards (no header), or a fixed core text when the run produced none; it is never the unguarded report. A stopped run keeps its recorded usage. An agent task on `/admin/tasks[/:id]` (`result_preview`, `result_content`) carries the run's unguarded result under `admin:tasks`; only `agent_run.result_preview` is guarded.

### GET /admin/agent-runs/:id

Grant `admin:agent_runs`, read. The run as above plus the keys below (`GET /admin/agent-runs/:id` is the full object; the list item is the same without them):

| Field | Type | Meaning |
| --- | --- | --- |
| `profile_snapshot` | object | the profile as it was at admission (a later `PUT` or `DELETE` of the profile does not change it) |
| `effective_tools` | array of strings | the tool names the run may call |
| `attachments` | array | the files the parent passed: `[{handle, sha256, mime, size, name}]`, `[]` when none; summaries only, no bytes |
| `task` | string | a foreground run's is stored only after the `on_tool_call` guards pass; a background run's is stored when the run is admitted, after those guards |
| `owner_instance` | UUID or `null` | the coordinator process instance that owns a `running` row; `null` for pending, waiting, recovered and older rows |
| `lease_until` | RFC 3339 or `null` | when that owner's lease lapses (database clock); a lapsed lease lets recovery re-queue the run |
| `resume_count` | integer | how many times recovery re-queued the run after a restart or lost lease |
| `compactions` | integer | how many times the run's transcript was compacted; counts only, no transcript content is ever shown |
| `run_depth` | integer | `0` for a top-level run, the calling run's depth plus 1 for a nested child |
| `parent_run_id` | UUID or `null` | the calling run of a nested child; `null` for a top-level run or once the parent was erased |
| `pending_approval_id` | UUID or `null` | the approval a `waiting` run is parked on, else `null`. The id only: the parked call and its arguments are never shown here |

In full: `attachments` (the files the parent passed: `[{handle, sha256, mime, size, name}]`, `[]` when none; summaries only, no bytes) and `task` are as the table says.

`400` for a non-UUID id, `404` when absent.

### POST /admin/agent-runs/:id/cancel

Grant `admin:agent_runs`, admin. The operator's cancel of an agent run, with the semantics of the owner's [`POST /v1/agent-runs/:id/cancel`](#post-v1agent-runsidcancel): the run's task is cancelled and the answer is the run's operator object (as `GET /admin/agent-runs/:id`), `202` while the run settles (its `status` becomes `cancelled` within seconds), `200` and the unchanged object when the run's task already ended. A foreground run has no task: it belongs to its turn, and the answer is `409 foreground_run` (the body carries the `turn_id`; cancel it with [`POST /admin/turns/:turn_id/cancel`](#post-adminturnsturn_idcancel)). `400` for a non-UUID id; `404` when absent. Audited only when a cancel was requested (`202`): `authz_audit` rows under `task:<id>` and `agent_run:<id>` naming the operator, and `cancelled_by = admin:<operator id>` on the task; a `200` or `409` writes none. `admin admin:agent_runs` can therefore cancel background runs. A direct tool call is answered in the operator's restricted view (see [GET /admin/agent-runs](#get-adminagent-runs)). `kubeclaw-admin agent-run cancel <id>`.

## Audit

### GET /admin/audit/authz

Grant `admin:audit`, read. The authorization audit log, newest first. A row carries `id`, `user`, `resource`, `verb`, `verdict`, `reason`, `rationale`, `created_at`, and
the lineage fields `turn_id`, `via` and `agent_run_id`; every key is always present:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | integer | the row id (the cursor is keyset on it, so paging stays correct while new rows arrive) |
| `user` | user reference or `null` | the acting principal; `null` for a row with no principal (a failed `POST /v1/session`, a system event); `username` inside it is `null` once the user is gone |
| `resource`, `verb`, `verdict`, `reason` | string | what was asked (`verb` is `invoke`, `read` or `admin`), `allow` or `deny`, and why |
| `turn_id` | string or `null` | the turn the row belongs to; set only on the rows written inside a turn's own flow: approval decisions (`approval:<tool>`), sandbox first-use pre-approvals, guard outcomes (`guard:<capability>`), hook notices (`notice:<capability>`) and turn cancels (`turn:<id>`). `null` on every other row, the ordinary authorization rows included |
| `via` | string or `null` | where the decision came from, never from request input; `null` for a plain turn, a scheduler refusal and a system event. Values: `admin` (an operator's mutation through this API), `admin_login` (a registration row written while an operator signs in with OIDC), `lifecycle` and `task_event` (coordinator workers), `tool_output_rules` (a tool-output rule applied to a result, verb `invoke`), `api` (a decision on `/v1/approvals`, or a notice revoke on `/v1/notice-grants`), `retention` (a conversation erased by the conversation retention policy), `self` (a user's own `/forget-me` flow: the request, the refusal, the confirmation and the erase it runs), `admin:<principal uuid>` (an operator's decision on an approval), `channel:<instance>` (anything done through that channel instance: an approval decision, an identity, key, link, `/secret` or service-grant event (on a `none` or `adapter_attested` instance a `/secret` message or a `service_add` or `service_remove` call without `invoke secret:user` in the instance's capped ceiling writes a `deny` row with reason `refused;reason=channel_not_verified`), a registration, a guard outcome of a turn, a hook notice (`notice:<capability>` rows), a channel-token renewal by the instance), `capability:<name>` (a call made under that capability's delegation, a gateway refusal, a capability-credential read, or a task call by a capability other than a tool or subagent), `tool:<name>` (a tool Job's task call), `agent:<profile>` (a subagent run's task call), `workload:<namespace>/<serviceaccount>` (a verified workload token exchange, allow or deny; a refusal before the ServiceAccount is verified has no `via`) and `gateway:<via>` (a guard outcome on the workload gateway's `/mcp`, where `<via>` is the delegation's own `via`, one of the `capability:`, `tool:` or `agent:` forms) |
| `rationale` | string or `null` | below |
| `agent_run_id` | string or `null` | below |
| `created_at` | RFC 3339 | when the row was written |

Filters: `user=<username>` (`404` when unknown), `verdict=allow|deny`, `resource=` (exact match), `since=<RFC 3339>` (at or after), `until=<RFC 3339>` (before).

### GET /admin/egress-events

Grant `admin:audit`, read. The outbound attempts the tool broker refused or that failed, and the egress a Cilium network policy dropped (INSTALL, "Egress events"; the ingest route `POST /v1/egress-events` is not part of this API: it is the gateway listener's, and takes `source: broker` from the broker's `egress-report` token and `source: cni` only from the flow reader's ServiceAccount token, `KUBECLAW_FLOW_READER_SERVICE_ACCOUNT`), aggregated: one row per source, attribution scope, `entry`, `dest` and `reason`, with a `count` and the first and last time seen. Newest id first, keyset-paged (`limit`, `cursor`; the same defaults and maximum as [GET /admin/audit/authz](#get-adminauditauthz)). A row carries these keys, always present:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | integer | the row id (the cursor is keyset on it) |
| `source` | string | `broker` (the egress broker) or `cni` (the Hubble flow reader, a Cilium policy drop: `entry` is `cni`, `dest` the backend pod `ip:port`, `reason` `network_policy`; the count is approximate, since Hubble can repeat a SYN) |
| `scope` | string | the attribution key: `job:<id>` (a registered tool Job or background task), `workload:<id>` (the broker token named a workload no row exists for yet), `turn:<id>`, `principal:<id>` or `unattributed` |
| `entry` | string | the broker entry the attempt came through (a catalog target name, or the proxy entry) |
| `dest` | string | `host:port` or `ip:port` only, lower-cased; `*` on a fold row |
| `reason` | string | `not_admitted`, `invalid_token`, `no_credential`, `deny_list`, `dns_failed`, `redirect_refused` (reserved: no broker site reports it yet), `cap_reached`, `dial_failed`, `upstream_error`, `tls_failed`, `not_ipv4`, `unsupported_position` (Envoy data plane only), `out_of_scope` (a task with a target scope reached outside it), `path_not_allowed` (a request rule of a catalog entry or of the task target scope refused the method or path), `job_ended`, `job_unknown`, `registry_unavailable`, `peer_mismatch` or `peer_unregistered` (a tool Job's token was refused: its Job ended or is unknown, the job registry was unreachable, the token came from another pod, or the Job's pod is not registered yet) or `network_policy` (a CNI drop, `source` `cni` only); `other` on a fold row |
| `workload` | string or `null` | the broker token's `workload` claim |
| `user` | user reference or `null` | the user (the table column is `principal`; the API key follows convention 8); `null` for an unattributed row; `username` inside it is `null` once the user is gone |
| `job_id`, `turn_id`, `call_id`, `tool`, `task_id`, `agent_run_id` | string or `null` | the attribution the job's registration gave (a mapping always wins over what the event itself said) |
| `count` | integer | how many attempts the row stands for |
| `first_seen`, `last_seen` | RFC 3339 | the earliest and the latest attempt |

A scope holds at most 50 distinct (`entry`, `dest`, `reason`) rows per job or turn, and 10,000 in `unattributed` and `workload:*` together; further attempts are added to one fold row of that scope (`entry` `*`, `dest` `*`, `reason` `other`, no workload). The route is admin-only (there is no `/v1` or delegated view), so the rows with no user (`scope` `unattributed` or `workload:*`) are visible only to a caller holding `admin:audit`. Filters: `user=<user id or username>` (`404` when a username is unknown), `turn=`, `tool=`, `reason=` (`400 invalid_reason`), `source=broker|cni` (`400 invalid_source`), `since=<RFC 3339>` (rows last seen at or after it, `400 invalid_since`). Unknown parameters are `400 unknown_parameter`. **Paging is not a snapshot:** the order is id descending and a walk by `cursor` is stable for the rows it has not reached, but a row can change between two pages: it gains a count and a later `last_seen` when more attempts arrive, and when a job's registration is first seen the rows stored under `workload:<id>` move to `job:<id>` (their `id` is kept, their `scope`, `user`, `turn_id` and the other attribution columns change). A row can therefore appear with newer values than the page before it showed, but it is not skipped or listed twice because of the move. Rows are deleted `KUBECLAW_EGRESS_EVENT_RETENTION_DAYS` days (default 30) after `last_seen`, and with the user's other data on a principal erase. `kubeclaw-admin egress-events list`.

### GET /admin/audit/authz/export

Grant `admin:audit`, read. The same rows as `GET /admin/audit/authz` as NDJSON (`application/x-ndjson`, one list item per line), oldest first, streamed in batches of 1000 outside the request timeout. Parameters: `since`, `until`, `user`, `verdict`, `resource` (as above) and `after_id` (a non-negative integer: only greater ids, `0` is the same as omitting it; resume with the last id received; a negative or non-numeric value is `400 invalid_after_id`). Rows younger than five seconds are left for the next pull. The cutoff is best effort: it is taken from the smallest id written in the last five seconds by transaction start time, so a transaction that inserted an audit row and commits more than five seconds later (a long transaction) can be skipped by an incremental pull that passed its id, and rows removed by audit retention between pulls are gone (INSTALL, "Audit export"). Errors before the body: `400`, `404` unknown `user`, `429` `export_limit` (at most 8 exports per process, 2 per principal). One audit row (`audit:export`, verb `read`, `via` `admin`) records the filters at the start. Before each batch the grant and the caller's active status are re-checked, and a revoked grant, a disabled caller or a database error ends the body with a broken (aborted) response. Batches are produced into a bounded buffer: a client that does not read for 60 seconds is cut off (the response is aborted and the export's slot is freed), so a stalled client cannot hold one of the 8 slots. The filter text in the start audit row is cut to 200 characters per filter.

Rows written for a call made under a subagent run's delegation, including nested gateway `/mcp` calls, refusals, approvals and attachment fetches, carry that run's id as `agent_run_id` (`null` otherwise).

`rationale` is always present: a string or `null`. It is the assistant's stated reason for a tool call (`KUBECLAW_TOOL_RATIONALE`),
**untrusted model text** (a prompt-injected model can lie in it; it is never used in an authorization decision and is not part of
the arguments digest). Only the rows written for a model's call carry it: the admit-time tool authorization row (resource
`tool:<name>` or `capability:<cap>/<tool>`) and the approval decision rows (resource `approval:<tool>`). Other rows for the same
resources, such as the one written when tools are listed for a turn, and every row of a gateway `/mcp` call, a schedule or a task, are `null`, so
look for a non-null value instead of counting rows.

## Usage and budgets

Model usage accounting and usage budgets (operator guide: [INSTALL.md](INSTALL.md), "Usage accounting and budgets"). Grant `admin:usage`: `read` for every `GET`,
`admin` for `PUT` and `DELETE`. A usage budget bounds consumption and grants nothing, so there is no escalation guard (like quota buckets). Order of checks on every route: credential
(`401`), grant (`403`), request shape (`400`), the price guard of a cost budget (`422`), then the subject lookup and the work (`404` for an unknown subject).

**Subjects.** A budget has exactly one subject, written in a body as `{"user": "<username or id>"}`, `{"group": "<name>"}` or `{"channel_instance": "<id>"}` and in a path as
`:subject_kind` (`user`, `group` or `channel_instance`) and `:subject`, percent-encoded (`svc:docs` may be written `svc%3Adocs`). Responses show names, never bare ids. The one leniency on input: `subject.user` (and the `:subject` of a `user` path) also accepts the user id; an unknown user is `404 not_found` with field `user`. The anonymous principal is the user
`anonymous`; a service principal is the user `svc:<capability>`.

**Limits and amounts.** `metric` is `tokens` or `cost_usd`; `period` is `day` or `month` (UTC calendar). A `tokens` limit is a positive JSON integer. A `cost_usd` limit is a JSON **string**
holding a positive USD decimal with at most 6 fraction digits (`"25.50"`, `"0.000001"`); it is stored exactly, in micro-USD. In responses `limit` and `spent` are integers for `tokens` and decimal
strings with 2 to 6 fraction digits for `cost_usd`.

### PUT /admin/usage/budgets

Grant `admin:usage`, admin. Creates or updates the budget `(subject, metric, period)`; an update replaces only the limit. Body:

| Field | Meaning |
| --- | --- |
| `subject` | exactly one of `user`, `group`, `channel_instance` (above) |
| `metric` | `tokens` or `cost_usd` |
| `period` | `day` or `month` |
| `limit` | an integer (`tokens`) or a decimal string (`cost_usd`), greater than zero |

`201` on create, `200` on update, with the budget as `GET` shows it. `400` for both or neither subject (`invalid_subject`), an unknown metric or period, or a limit of the wrong type, zero, negative,
with more than 6 fraction digits or too large (`invalid_limit`, `field: "limit"`); `404` for an unknown user, group or channel instance (`field` names which); `422` with code `unpriced_models` for a
`cost_usd` budget while a model the deployment can call has no price in `KUBECLAW_MODEL_PRICES` (the message lists them: `cost budgets need a price for every model the deployment can call; no price for: <m1>, <m2>`).
The models checked are `KUBECLAW_MODEL`, every stored agent profile's `model` and every model on the gateway's messages, chat and embeddings lists. The guard is a point-in-time check; a model added later is not
refused (see INSTALL.md). The change applies from the next model call and is logged by tracing (`admin usage budget set`).

### GET /admin/usage/budgets

Grant `admin:usage`, read. Every budget with its spend in the current period, in the list shape of "Conventions" (`items`, `next_cursor`, `limit`, `cursor`). A budget is:

| Field | Type | Meaning |
| --- | --- | --- |
| `subject` | object | `{"user": "alice"}`, `{"group": "eng"}` or `{"channel_instance": "<id>"}` |
| `metric`, `period` | string | `tokens` or `cost_usd`; `day` or `month` |
| `limit` | integer or string | the ceiling, in the metric's unit |
| `spent` | integer or string | usage so far in the current period, same unit as `limit`. `tokens` counts uncached input, cache-creation and output tokens, never cache reads; `cost_usd` counts priced calls only. A group's `spent` is the sum over its current members |
| `unpriced_calls` | integer | calls in the current period and scope whose model had no price (they add `0` to a cost budget) |
| `resets_at` | RFC 3339 | the next UTC midnight (`day`) or first of the next UTC month (`month`) |

### GET /admin/usage/budgets/:subject_kind/:subject/:metric/:period

Grant `admin:usage`, read. One budget, in the shape above. `400` for an unknown `subject_kind`, `metric` or `period` (`field` names it); `404` when there is no such budget or the subject does not exist.

### DELETE /admin/usage/budgets/:subject_kind/:subject/:metric/:period

Grant `admin:usage`, admin. No body. `204`; the budget stops applying from the next model call (recorded usage is kept). `400` as for `GET`; `204` also when there is no such budget. Logged by tracing (`admin usage budget removed`).

### GET /admin/usage

Grant `admin:usage`, read. The usage report, aggregated from the daily rollup. Query:

| Parameter | Meaning |
| --- | --- |
| `from_date`, `to_date` | UTC dates `YYYY-MM-DD`, both inclusive; default: the first of the current month to today. `400` for a malformed date (`invalid_date`), `from_date` after `to_date` (`invalid_range`), or a span over 400 days (`range_too_long`) |
| `group_by` | `user` (default), `group`, `channel_instance`, `model`, `day` or `source`; anything else is `400` `invalid_group_by` |
| `user`, `group`, `channel_instance`, `model`, `source` | filters; `user` is a username (an unknown one is `404 not_found` naming `user`), `group` keeps users currently in that group, `source` is `turn`, `agent`, `compaction` or `gateway` (`400` `invalid_source` otherwise) |

Response `{"from_date", "to_date", "group_by", "rows"}` (a report, no `items`). A row:

| Field | Type | Meaning |
| --- | --- | --- |
| `key` | string | the group key: a username (the user id as text when the account is gone), group name, channel instance id (`""` for calls without one), model, `YYYY-MM-DD` day or source |
| `tokens` | integer | `input_tokens + cache_creation_tokens + output_tokens` (what a token budget counts) |
| `input_tokens`, `cache_creation_tokens`, `cache_read_tokens`, `output_tokens` | integer | the four recorded classes (`input_tokens` is uncached input) |
| `cost_usd` | string | USD decimal over the priced calls only |
| `calls`, `unpriced_calls` | integer | recorded calls, and how many of them had no price |

Rows are ordered by `key` ascending for `group_by=day`, otherwise by `tokens` descending. `group_by=group` counts a user's usage in every group the user is currently in, so its rows overlap, and users in no group
add no row. The rollup is kept `KUBECLAW_RETENTION_USAGE_DAILY_DAYS` days.

### GET /admin/usage/calls

Grant `admin:usage`, read. Individual recorded model calls from the ledger, newest first, in the list shape of "Conventions" (`items`, `next_cursor`; `limit` 1 to 500, default 100; the cursor is keyset on the
creation time and id). Query filters: `since` (inclusive) and `until` (exclusive), RFC 3339 timestamps (`400` `invalid_since` / `invalid_until`; `since` after `until` is `400` `invalid_range`); `user` (a username; an unknown one is `404` naming `user`), `channel_instance`, `model`, `source`. A row:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | integer | the ledger row id |
| `created_at` | RFC 3339 | when the call was recorded (at its end) |
| `user` | user reference | the principal that made the call |
| `channel_instance`, `conversation_id`, `turn_id`, `agent_run_id`, `via` | string or `null` | where the call came from; `via` is the calling capability on a gateway call |
| `source` | string | `turn`, `agent`, `compaction` or `gateway` |
| `model` | string | the model id sent upstream |
| `input_tokens`, `cache_creation_tokens`, `cache_read_tokens`, `output_tokens` | integer | the four recorded classes |
| `cost_usd` | string or `null` | USD decimal, `null` for an unpriced model |

Only the ledger window exists: rows older than `KUBECLAW_RETENTION_USAGE_DAYS` (default 90) are gone, while `GET /admin/usage` still reads the longer-lived rollup.

## Blob listener (port 9001)

The blob listener is for channel adapters and is authenticated by a channel instance's own credential, not an admin
session. It is reachable only from channel pods. Its errors use the same JSON body as above, except the two blob
routes' plain-text refusals.

### POST /v1/blobs

Channel credential. Uploads an attachment: `x-kubeclaw-channel-instance: <instance id>` and
`x-kubeclaw-channel-credential: <channel credential>` (the older `x-kubeclaw-instance` with `Authorization: Bearer` is
still accepted when neither channel-prefixed header is present; never a mix), `Content-Type` an allowed image, `audio/*` or document type, raw bytes (at most 5 MiB) as the body. See
`docs/channel-adapter-guide.md`.

### GET /v1/blobs/:sha256

Channel credential. Fetches a stored attachment by the SHA-256 hex digest the upload returned.

### POST /v1/channel-token

Renews a channel adapter's own tunnel (or broker) token, so a long-running adapter never needs an admin credential.

Headers (the same credential check as the gRPC `Session`):

- `x-kubeclaw-channel-credential: <the instance's channel credential>`
- `x-kubeclaw-channel-instance: <the instance id>`

Body (optional): `{"ttl_secs": n, "entries": ["..."]}`. `ttl_secs` is 1 to `KUBECLAW_CHANNEL_TOKEN_MAX_TTL_SECS`; omitted
means the maximum. `entries` is a non-empty, duplicate-free subset of the channel type's `allowed_entries`; omitted means
all of them. An entry outside the set is `400 invalid_entries` with `field: "entries"`. Renewal does not remember how the
original token was minted: an adapter whose token was minted narrow must pass the same `entries` when it renews, or the
renewed token names every allowed entry.

Response `200 {"token": "...", "expires_at": <unix seconds>}`. The token is for **that instance only**
(`workload` and `principal` are the instance id) and names the entries in its channel type's `allowed_entries`; the
credential mode decides the token kind exactly as for the admin mint. A missing, wrong or foreign credential, or an
unknown instance, is `401 unauthorized` and mints nothing. `400 invalid_ttl` (`field: "ttl_secs"`) when `ttl_secs` is
above the maximum. Every renewal writes an `authz_audit` row (`resource = channel-token:<instance>`,
`via = channel:<instance>`). There is no extra rate limit.

An adapter should renew before expiry (for example at 80% of the token's lifetime) and re-read its token file or
reload the token in memory; the old token stays valid until its own expiry, and a tunnel already open is not cut
when its token expires (a token is checked when a tunnel is opened). The reference adapters re-read their token files
(IRC on every connection, web on every request) but do not renew by themselves: see the channel adapter guide,
section 16.
