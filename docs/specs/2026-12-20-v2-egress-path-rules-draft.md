# v2 egress path rules (DRAFT follow-up)

Status: draft, not started. Follows the Envoy egress programme (`programme/envoy-egress`, spec `docs/specs/2026-12-19-v2-envoy-egress.md`), which split the broker's request decision into a shared module (`crates/broker/src/decision/`) used by both the Rust plane and the Envoy plane.

Amended by `docs/specs/2026-12-24-v2-task-target-scope.md`: sections 1 to 5 are built there as decided (no path in logs or events; the dynamic-service rules and the manifest scopes of section 6a stay deferred); this draft stays as the record.

## 1. Problem

Today the broker decides per catalog entry, not per request path. A request `/<entry-id>/<rest>` is allowed when the entry exists, the caller's token names the entry (`Claims.creds`), and the entry's destination policy admits the resolved address (host patterns, ports, deny-list, service policy for `/s/`). `<rest>` and the HTTP method are forwarded unchecked (only `.` segments are removed).

So a workload that may use the `github` entry can call any GitHub API path with the stamped credential: read a repo, but also delete one. Operators cannot express "this entry may only `GET /repos/acme/*`" or "never `DELETE`".

## 2. Goal

Per-entry method and path rules in the catalog, enforced in the shared decision module so the Rust plane and the Envoy plane enforce the same rules, proved by the conformance suite.

Non-goals:
- Body inspection (GraphQL operation names, JSON fields).
- Per-user or per-token path scopes (section 6, option C, deferred).
- Rules on CONNECT, `tcp`, `range` and `tunnel` entries. These carry opaque TLS or TCP, so the broker never sees a path.
- Human approval of individual HTTP requests. Structured approvals stay at the tool-call level in the coordinator.

## 3. Proposed catalog shape

An optional `requests` block on path-mode entries: `host`, `public` in path mode, and dynamic services.

```json
{
  "id": "github",
  "host": "api.github.com", "port": 443,
  "credential_ref": {"name": "github-token"},
  "requests": {
    "allow": [
      {"methods": ["GET", "HEAD"], "path": "/repos/acme/**"},
      {"methods": ["POST"], "path": "/repos/acme/*/issues"},
      {"methods": ["*"], "path": "/rate_limit"}
    ],
    "deny": [
      {"methods": ["*"], "path": "/repos/acme/secrets-repo/**"}
    ]
  }
}
```

Semantics:
- **No `requests` block:** today's behaviour (allow every path and method). Existing catalogs are unchanged.
- **Allow and deny lists; deny wins (user decision 2026-12-20).** A request matching any `deny` rule is refused, even if an `allow` rule also matches. Rule order does not matter.
- **Unmatched requests (controller's call; confirm):**
  - If `allow` is present and non-empty, it is an allow-list: a request matching no allow rule is refused.
  - If `allow` is absent, everything not denied is allowed. A deny-only block blocks specific endpoints, such as "no `DELETE`" on this entry.
  - An empty `allow: []` is a schema error, so that "deny everything" is never written by accident. To refuse all requests, remove the entry.
- **No catalog-wide rules (user decision 2026-12-20):** rules exist only per entry.
- **`methods`:** upper-case tokens or `*`. `HEAD` is not implied by `GET`.
- **`path`:** matched against the upstream path the decision already computes, after entry-id removal and `.`-segment removal, with no query. `*` matches one segment and `**` matches zero or more segments. No regex in v1, so both planes match identically with one matcher.
- **Query:** not matched in v1.
- **WebSocket entries:** the handshake path and `GET` are matched like any request.
- **Verify entries (`/verify/{id}`):** out of scope (no upstream).

## 4. Decision and observable behaviour

- **Where it runs:** a new step in `decision::path` after token and entry checks, before address resolution and credential stamping. A denied request never resolves or dials, and never touches a secret.
- **Status and body:** 403, body `request not allowed by entry policy`.
- **Reason:** new egress Reason `path_not_allowed`. It is additive to the `/v1` enum, like `unsupported_position` in N3. Its closed-set consumers are `Reason::ALL`, the coordinator phrase table, `docs/openapi.json`, ADMIN-API, the channel-adapter guide and the proto comment.
- **Audit and events:** one audit line and one egress event, carrying method and path. The path is logged without the query, so a query-position credential can never reach the log.
- **Metrics:** `requests_total{entry=<id>, outcome="denied"}`. Rejected requests are counted under the entry's own label.
- **Envoy plane:** nothing Envoy-specific. ext_authz already sends method and `:path` to the decision service, so the adapter only maps the new Deny.

## 5. Matching pitfalls to settle in the spec

- **Encoded separators:** `%2F` and `%2E` must not let a request escape a prefix. Options: (a) refuse any request whose path contains `%2F`, `%5C` or `%2E` once rules apply; (b) match on the percent-decoded path. Envoy is configured `path_with_escaped_slashes_action: KEEP_UNCHANGED`, and the Rust plane forwards raw. Recommendation: (a), which fails closed and gives identical results on both planes.
- **Case:** paths are case-sensitive.
- **Trailing slash:** a trailing slash is significant. `/a/b` and `/a/b/` are different paths; `**` covers both.
- **Duplicate slashes:** same issue as trailing slashes. `merge_slashes` is false on Envoy, and the Rust plane keeps them too. Decide whether to refuse duplicate slashes when rules apply.
- **Method overrides:** the method is matched as sent. `X-HTTP-Method-Override` is a known bypass on some APIs, so either strip it when rules apply or document it.
- **Upstream redirects:** already refused (`redirect_refused`), so a redirect cannot route around a rule.

## 6. Options considered

- **A. Catalog rules evaluated in the shared decision (recommended).** One definition and both planes enforce it, provable by conformance cases. The operator owns policy in the catalog, alongside the credential.
- **B. Envoy-native route matchers or the RBAC filter.** Cheap on Envoy, but the Rust plane would not enforce the rules, which breaks the "planes are equivalent" contract. Rejected.
- **C. Path scopes inside the capability token** (for example `creds: [{entry, paths}]`). Per-workload or per-tool narrowing on top of A. It needs a token format change, and the coordinator would have to mint scopes, which raises who decides them. Deferred until A exists. A is the operator ceiling; C could later narrow per tool.

## 6a. Per-tool scopes: manifest-declared only (user decision 2026-12-20)

- **Declaring scopes:** a tool or capability manifest may declare `requests` rules (`allow` and/or `deny`, same semantics as section 3) per credential it asks for. It uses the same matcher and syntax as section 3. For example, an issues tool: `{"github": [{"methods":["POST"],"path":"/repos/*/*/issues"},{"methods":["GET"],"path":"/repos/**"}]}`.
- **Carrying scopes:** the coordinator copies the declared rules into the signed broker token beside the entry id: `creds: [{entry, rules?}]`, the same way `Effective.services` descriptors are carried today. With no rules declared, access stays entry-level as today, so old tokens and manifests keep working.
- **Enforcement:** the broker requires a request to pass both the catalog rules (the operator ceiling) and the token rules (the tool scope). Both are checked in the shared decision module, so both planes enforce them. The denial says which layer refused: `path_not_allowed` with `layer: catalog|tool` in the audit line.
- **Mint paths:** every place that mints a token either carries the manifest scopes or is explicitly scope-less. These are tool exchange, MCP child tokens, and channel, service and audio tokens; each is listed and tested.
- **Visibility:** the approval UI and the activity view show a tool's declared scopes and any scope denials.
- **Not in this step:** per-person or per-team path grants in the policy engine; approval-flow escalation for out-of-scope requests.
- **Sequencing:** catalog rules (option A) come first; manifest scopes follow, covering the token claim, the coordinator plumbing, the mint-path audit, and conformance and e2e cases with a scoped tool.

## 7. Testing

- **Unit:** the matcher (segments, `*`, `**`, methods, deny-wins over allow, the allow-list and deny-only modes, empty `allow` rejected) and the encoded-separator refusals.
- **Conformance:** shared cases (Scope all) for allow, deny-by-rule, deny-by-default, an encoded-slash escape attempt, duplicate slash, method mismatch, and the query not logged. These run on both planes with no allow-list line expected.
- **e2e:** one catalog entry with rules in `e2e/manifests` checks a 403, `path_not_allowed` in the audit line and the egress event, and the approval UI rendering the reason verbatim.
- **Docs:** the INSTALL catalog reference, the reason lists and the CHANGELOG.

## 8. Open questions for the user

1. ~~Deny-by-default or deny-lists?~~ Decided 2026-12-20 by the user: both allow and deny lists, with deny winning on conflict (section 3).
2. ~~Catalog-wide rules?~~ Decided 2026-12-20 by the user: no, per-entry rules only.
3. ~~Is option C wanted soon?~~ Decided 2026-12-20 by the user: manifest-declared scopes only (section 6a); per-person policy grants deferred.

## 9. Rough size

About 4 cycles: 3 for catalog rules as below, then 1 for manifest scopes (section 6a).
1. Matcher, catalog schema and decision step, with unit tests and the Reason plumbing.
2. Conformance cases on both planes, e2e and docs.
3. Optional: the encoded-path and method-override hardening, if not folded into cycle 1.
