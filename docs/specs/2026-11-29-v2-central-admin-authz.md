# v2 central admin authorization

Status: approved r2 (auto-develop; coherent at round 2, r2 notes applied). Cycle 2 of the 2026-11-29 architectural-review
programme (integration branch `programme/arch-review`).

## 1. Request

User, verbatim: "Deliver all the architectural fixes using auto-develop, then fix all the docs, then sequentially fix the
partial and absent status scenarios". Finding addressed: "Admin authorization is per handler, not central: about 136
`require_*` calls. No bypass was found, but a new route is unprotected unless its author remembers the call." Related:
"The route sync test is substring-based and one-directional, and it skips `/v1/activity*`."

Constraint: no change to who may do what. Grants (`admin:<resource>`, verbs Read and Admin), the policy engine and its one
audit row per decision stay as they are.

## 2. Decision log

| # | Question | Chosen | Why | Conf. |
|---|---|---|---|---|
| A1 | Where is authorization enforced? | One axum middleware applied with `.route_layer` to each of the two admin routers (the main router, which also carries the approvals and activity list/get routes, and the streams router holding the two SSE routes) before they are merged, driven by a declarative access table. `.route_layer`, not `.layer`, so unmatched paths keep axum's 404 and never reach the middleware. | Fails closed for a route nobody annotated | high |
| A2 | How are routes declared? | A builder in `admin/access.rs`: each registration takes the path and, per method, the handler and its `Access`, and records `RouteSpec { method, path, access }`. The middleware looks up (method, `MatchedPath` template). `admin::route_table()` exposes the specs. A unit test scans the admin sources and fails on `.route(`, `.route_service(`, `.nest(` or `.merge(` outside `access.rs` and the router constructors. | A route cannot exist without an access entry | high |
| A3 | Access kinds | `Public` (`POST /authenticate` only; `/healthz` is outside the middleware), `Authenticated { handler_enforced: Option<&'static str> }` (any valid credential; the string names the rule the handler enforces itself), `Grant { resource, verb }`. | Matches the code's three patterns | medium |
| A4 | Matched path, method not in the table | The middleware answers 405 itself with an `Allow` header and never calls the inner service. HEAD is looked up as GET. No CORS layer sits inside the router. | Fail closed, 405 semantics preserved | high |
| A5 | In-handler grant checks on Grant routes | The middleware authenticates once (`authenticated_principal_with_kind`), authorizes once with today's request shape (same resource string and verb; channel, via, rationale, agent_run all `None`) and inserts `Authed { principal, credential }` as a request extension. Handlers take the `Authed` extractor in place of the authenticate and grant pair. On `Authenticated` routes the middleware authenticates and handlers also take `Authed`. SSE handlers keep their periodic credential re-check. | One check, one audit row, as today | high |
| A6 | Runtime-dependent checks | Enumerated. Handler-enforced: (1) the self-service API-key routes (`self, or admin:users with the route's verb`; `admin:api_keys` is only the label of the mutation audit row, not a grant); (2) `/v1/approvals`, `/v1/approvals/:id`, `/v1/approvals/:id/decision`, `/v1/approvals/events` (`session or approvals key; own approvals only`); (3) `/v1/activity/*` (`own activity only`). Plain `Authenticated`: `POST /admin/logout`, `GET /admin/whoami`. Routes that are `Grant` and also make a second in-handler authorize call (the registry mandatory-scope role check and any escalation check found in user, group or role routes) are listed in a test constant. Any other handler whose authorization cannot be a static `Grant` is a stop-and-report. | Exceptions are conscious and test-pinned | medium |
| A7 | Ordering | Authentication (401) now precedes every extractor rejection (path, query, body: 400, 413, 415, 422) on EVERY table route that is not `Public`: Grant routes, the handler-enforced routes (`/v1/approvals*`, the API-key routes, `/v1/activity/*`) and the plain `Authenticated` routes (`logout`, `whoami`). On Grant routes the grant check (403) also precedes those rejections. For an authenticated caller nothing changes on handler-enforced and plain `Authenticated` routes (extractors, then the handler's own rule). 404 for an unknown object already followed the grant check and is unchanged. 401 and 403 bodies are unchanged. Documented in CHANGELOG and ADMIN-API.md. | Unauthorised callers learn less | medium |
| A8 | Proof | Table-driven integration test over `route_table()`, with a concrete path built from each template: (1) no credentials gives 401 on every non-Public route; (2) an authenticated principal with no grants gets 403 naming the resource and verb on every Grant route, with exactly one `authz_audit` row (that resource and verb, null `via`, `rationale` and `agent_run_id`) on every Grant route, second-check routes included, because the middleware refuses a principal without the primary grant before the handler's second check can run; a principal holding the primary grant who then fails a second check on a route in the second-check constant gets two rows; (3) every table route answers other than 404 or 405 for its method; (4) every Grant resource is `admin:<x>` with x in `grants::ADMIN_RESOURCES`; (5) the handler-enforced set and the plain-`Authenticated` set each equal a pinned constant; (6) one ordering test per kind. | Covers every route, including future ones | high |
| A9 | Docs sync | `crates/coordinator/tests/docs_admin_api.rs` reads `route_table()`: every (method, path) must appear in `docs/ADMIN-API.md` as an exact `### METHOD /path` heading, and every such heading must be in the table or in a pinned allow-list of other listeners' routes documented there. Field-level corrections stay in the docs phase. | One source of truth, two-directional, exact | medium |
| A10 | Scope | Admin listener (9002) only. | The finding is about admin authorization | high |
| A11 | Rollout | Commit 1: `access.rs`, builder, middleware, `Authed`; all routes registered through the builder as `Authenticated { handler_enforced: Some("migration: handler checks") }`, so behaviour is unchanged. Later commits migrate files in groups. The final commit leaves no migration marker (A8.5 enforces). | Every commit green | medium |

## 3. Round notes

Round 1 (not coherent): exception set under-specified; audit equivalence not asserted; credential kinds and SSE re-check;
`.layer` would turn 404 into 403 on axum 0.7; no router introspection. Round 2 (coherent): all resolved; notes applied:
`whoami` listed, second-check constant with a two-row assertion, ordering test per kind, HEAD and CORS, wider source scan,
pinned doc allow-list.

## 4. Implementation notes

- API-key `last_used_at`: `authenticate_key` does a throttled, idempotent, best-effort `UPDATE admin_api_key SET last_used_at`.
  After this change the middleware is the authentication point, so the touch happens there, and it also fires for a request
  the middleware then refuses with 403 (a valid key was presented and authenticated). Decided by the programme owner.
  Session authentication is read-only (in-memory lookup plus a `SELECT` on `"user"`).
- The two stream routes are one router layered once; the main router already contains the approvals and activity list/get
  routes. Both get `.route_layer(enforce)` before the merges, and `/healthz` stays outside.
- Final handler-enforced list (`Authenticated { handler_enforced: Some(..) }`): the four self-service API-key routes
  (`GET|POST /admin/users/:username/api-keys`, `GET|DELETE /admin/users/:username/api-keys/:id`; the rule is "self, or `admin:users` with
  the route's verb": the grant behind it is `admin:users`, not `admin:api_keys`, which is only the audit label); `GET /v1/approvals`,
  `GET /v1/approvals/:id`, `POST /v1/approvals/:id/decision`, `GET /v1/approvals/events`; `GET /v1/activity/turns`,
  `GET /v1/activity/turns/:turn_id`, `GET /v1/activity/events`. Plain `Authenticated { handler_enforced: None }`: `POST /admin/logout`
  (also reads the bearer token itself to refuse API keys), `GET /admin/whoami`. Pinned in `admin_access_table.rs`.
- `SECOND_CHECK_ROUTES` (Grant routes whose handler authorizes again): `PUT` and `DELETE /admin/registry/capabilities/:name`
  (`admin:roles`/Admin, the mandatory-scope check, refusal is `escalation_refused`), `PUT /admin/registry/tools/:name` and
  `PUT /admin/sandboxes/:name` (`admin:volumes`/Admin via `may_add_classes`, only when the manifest names volume classes, never a
  refusal, it only decides whether new classes may be added). A caller without the primary grant is refused by the middleware first,
  so one audit row; a holder of the primary grant produces two (`admin_registry.rs`, the mandatory-scope test).
- Ordering changes: extractors run inside the handler, after the route layer, and no layer outside the middleware rejects a body
  (the request timeout layer aside), so on every table route that is not `Public` an unauthenticated request now gets 401 before any
  path, query or body rejection (400, 413, 415, 422). That includes the handler-enforced routes (`/v1/approvals*`, the API-key
  routes such as `POST|GET /admin/users/:username/api-keys`) and the plain `Authenticated` routes, whose handlers used to run their
  extractors before authenticating. On Grant routes 403 additionally precedes those rejections. An authenticated caller sees no
  change on handler-enforced and plain `Authenticated` routes (a valid session still gets the extractor's 400, then the handler's own rule). The `/v1/activity` routes
  keep "404 `activity_disabled` before any authentication": the middleware asks `activity_api::pre_auth_gate` before it authenticates.
  Helper functions that carried the authenticate and grant pair for several routes (`user_routes::set_user_status_route`,
  `service_routes::transition`) now take the already authenticated principal. The audit log lists its own reads, so a test that walks
  pages of `/admin/audit/authz` after rejected requests sees the extra rows.
- Revocation window: authentication and the grant check now run in the middleware before the request body is read; before this change
  they ran after the body was read. A request whose body arrives slowly can therefore complete after its sender's session was revoked,
  the user was disabled or the grant was removed, because the decision was taken when the headers arrived. Accepted and documented, no
  code change. The window is bounded by the admin listener's whole-request timeout (`AdminState::request_timeout`, default
  `DEFAULT_REQUEST_TIMEOUT` = 120 s, not configurable in production; the long-lived event stream routes have no body and sit outside it).
- Method-not-allowed: axum 0.7's `route_layer` also wraps a `MethodRouter`'s method-not-allowed fallback, so an unlisted method on a listed
  path reaches the middleware (checked: the integration test sees the middleware's own answer). The middleware answers 405 with `Allow`
  before authentication (`Decision::Miss`, unit-tested through `decide`, integration-tested in `admin_access_table.rs`).
