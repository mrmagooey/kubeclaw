# Broker credential positions: named header, query parameter, JSON body field

Status: approved (auto-develop; coherence review passed 2026-10-21 with fixes folded in). Cycle A of the
interface-gaps programme. Branch `feat/cred-positions` off v2 @ 61d12ce0.

## 1. Problem

The broker can place a credential only as `Authorization: Bearer` (static catalog `"header"`), a form-encoded
body field, or HTTP Basic. Dynamic services add a named header. Many vendor APIs want the key in a named header
(static catalog cannot), a query parameter (`?api_key=`), or a JSON body field (`{"api_key": ...}`). A tool or
capability cannot work around this without holding the key, which the platform forbids.

## 2. Goals and non-goals

Goals: three new positions, available to every entry that has a `position` today (static Host entries, Range
(cidr) entries, dynamic services, operator per-user templates). Interface only; no vendor knowledge in core.

Non-goals: nested JSON paths (JSON Pointer); header value prefixes other than none/Bearer; secrets in the URL path;
credentials for tunnel or verify-only entries (they have no `position` and stay unchanged).

## 3. Positions

### 3.1 Static catalog (`crates/broker/src/catalog.rs`, `crates/proto/schemas/catalog.schema.json`)

| JSON | Stamps |
|---|---|
| `"header"` (unchanged) | `Authorization: Bearer <secret>` |
| `{"type":"header","name":"X-Subscription-Token"}` (new) | `<name>: <secret>`, raw value, no prefix |
| `{"type":"query","param":"api_key"}` (new) | `?api_key=<percent-encoded secret>` |
| `{"type":"json_body","field":"api_key"}` (new) | top-level JSON member `"api_key": "<secret>"` |
| `{"type":"body",...}`, `{"type":"basic",...}` | unchanged |

The schema's `position` stays a `oneOf` of the bare string `"header"` and tagged objects. Docs state plainly:
`"header"` with no name means `Authorization: Bearer`; the object form names a header and sends the raw secret.
`CredentialPosition` gains `NamedHeader { name }`, `Query { param }`, `JsonBody { field }`; the hand-written
(de)serializer keeps rejecting unknown `type` values and unknown bare strings (fail closed).

### 3.2 Dynamic services (`crates/broker/src/token.rs` `ServicePosition`, `crates/coordinator/src/secrets/service_spec.rs`)

`ServicePosition` gains `Query { param }` and `JsonBody { field }` (serde `type` tags `query`, `json_body`).
`parse_auth` accepts `query:<param>` and `json:<field>`; the usage text lists all six forms. The existing
`header:<Name>` already stamps the raw value; static `NamedHeader` matches it.

### 3.3 Names

`param` and `field`: 1..=64 characters of `[A-Za-z0-9._-]` (the existing body-field rule, because the name appears
in the `/secret` preview). Empty names are refused. Static `NamedHeader.name` uses `header_name_allowed_for_auth`
(forbids hop-by-hop, `Host`, `Cookie`, `proxy-*`, `x-kubeclaw-*`) and the 1..=64 `[A-Za-z0-9-]` rule services use.
Catalog load refuses an invalid name (the broker refuses to start, as for any invalid catalog).

## 4. Stamping rules

Common: the credential is stamped after inbound `Authorization`/`Host` stripping, exactly where it is today. The
stamping function returns the (possibly rewritten) query alongside body and headers, so URL construction in
`proxy.rs` (~1124), `websocket.rs` (~529) and `dynamic.rs` (~826) uses the stamped query, never the raw one.

### 4.1 Named header

Remove every caller-supplied value of that header (case-insensitive name), insert the secret as a sensitive
`HeaderValue`. A secret that is not a valid header value fails as today ("secret unavailable").

### 4.2 Query parameter

The broker must remove every caller pair that an upstream could read as the credential parameter:
- Split the raw query into segments on both `&` and `;`, keeping each segment's original bytes and separator.
- For each segment, take the key (bytes before the first `=`, or the whole segment if there is no `=`),
  replace `+` with space, percent-decode (lossy), and compare to `param` **ASCII case-insensitively**.
  Drop matching segments, including duplicates and empty-value or no-`=` forms.
- Keep every other segment byte-for-byte; rejoin with the original separators (dropping a separator orphaned at
  the start or end).
- Append `<param>=<secret>` with the secret percent-encoded (`application/x-www-form-urlencoded` component set),
  joined with `&` (or `?` if no query remains).

### 4.3 JSON body field

- `Content-Type`: absent → set `application/json`. Present → must be `application/json` or a `+json` type
  (parameters ignored); anything else → 400 "request malformed" with the operator detail naming the entry.
- Body: empty → treated as `{}` (any method, including GET; documented). Otherwise it must parse as a JSON
  object; anything else (invalid JSON, array, scalar) → 400 "request malformed". Never forwarded without the key.
- Rewrite: remove every member whose key equals `field` (exact, case-sensitive — JSON keys are case-sensitive and
  every duplicate is removed); insert `"<field>": "<secret>"` as a JSON string. Every other member's key and value
  text are preserved verbatim and in order (no number reformatting or precision loss). Remove `Content-Length`.

### 4.4 WebSocket entries

Allowed: `"header"`, named header, query. Refused at catalog load as today for `body`, `basic`, and the new
`json_body`.

## 5. Leakage

- Redirects stay disabled (`Policy::none()`); a 3xx is returned to the caller as-is, so a query secret is never
  forwarded to another host. A test pins this for a query-position entry.
- The broker never logs the outbound URL or query. Upstream transport errors are logged and returned with the URL
  removed (`reqwest::Error::without_url` or equivalent). Audit lines carry the path, never the stamped query. A test
  captures broker logs for a query-position request, including an upstream connection failure, and asserts the
  secret is absent.
- The upstream may echo the URL (a `Location` header, an error body) back to the caller. That is the vendor's
  design; the tool-author and capability-author guides say a query-position key can come back in responses and
  must not be logged or shown by the tool.

## 6. Display

The `/secret` preview and the admin/user service listings render the new positions as `query:<param>` and
`json:<field>`, the same way they render `header:<Name>` today. No secret value is ever rendered.

## 7. Compatibility

Additive. Existing catalogs and stored services deserialize unchanged. Coordinator and broker ship together; an
older broker given a token descriptor with a new position refuses it (serde rejects the unknown tag) — a test pins
the rejection for both enums. CHANGELOG [0.1.0] Added entry.

## 8. Tests

Unit (broker, coordinator):
- (De)serialization round trip for every position; unknown `type` and unknown bare string refused; schema accepts
  the new objects and refuses missing/empty/invalid names; websocket + `json_body` refused.
- Query strip: encoded key (`api%5Fkey`), `+` in key, mixed case, duplicates, no-`=` key, `;`-separated hidden key,
  empty query, query that is only the param; other pairs byte-identical; secret percent-encoded.
- JSON: empty body, duplicate keys, nested/other members verbatim (big number `12345678901234567890123`, float
  text `1.0`), non-object, invalid JSON, wrong content type, `+json` type.
- `parse_auth` `query:`/`json:` accepted and refused cases; preview rendering.
- Version skew: `ServicePosition` and `CredentialPosition` reject an unknown tag.

Integration (broker tests against a recording fake upstream): each new position on a Host entry, a Range entry
and a dynamic service — upstream receives the secret in the right place and never the caller's value; redirect
returned as-is; log capture shows no secret, including on an upstream connection error.

E2e (real cluster): a catalog entry with `query` and one with `json_body` (and a named header) pointed at a
request-echoing upstream, called by a tool Job through the broker; a user service created with `query:` called
the same way. Assert the upstream saw the secret in the declared place and the tool's response path/logs did not
expose it beyond what the upstream echoed. A docs-gate test pins the doc claims.

The full e2e gate runs on the branch before merge, split in two chunks.

## 9. Docs

`docs/INSTALL.md` catalog section (position table, the `"header"` vs named-header wording, Range entries),
`docs/tool-author-guide.md` (positions, the echo-back warning), `docs/capability-author-guide.md`
(`user_credentials` auth forms), `CHANGELOG.md` [0.1.0].
