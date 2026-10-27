# v2 public egress: a catalog destination for hosts the model picks

Status: approved decisions F2-F7 (rulings recorded in section 3); design for implementation.
Date 2026-10-24. Branch `feat/public-egress` off v2 @ 8a2be6fe.

## 1. Problem

A registry tool Job cannot fetch an https URL on a host the model chooses. Each existing mechanism misses:

- A Job pod has no public DNS and no public route. The broker is its only egress.
- A `Host` entry names one host and port, fixed by the operator at catalog-authoring time.
- A `Range` entry (M2d) takes a literal IPv4 address (E7), so TLS cannot validate a certificate against a name.
- Dynamic services (`/s/<uuid>`) fix one host per user service, need a user secret, and are reachable only on direct turns.

The platform has no interface for "this tool may reach any public https host the model names, under an operator-written bound".
This spec adds that interface to the broker and nothing else. It is a foundation: core ships no fetch tool and no content
handling. Any fetch tool (including a third-party one) is a vehicle that uses the interface.

## 2. Goals and non-goals

Goals:

- A fifth catalog destination, the `public` arm: operator-declared, no `credential_ref`, bounded by host globs (or an
  explicit `any_public: true`) and a port list.
- Path addressing `/<id>/<dns-name>[:port]/<rest>`; https only; TLS validated against the DNS name.
- The dynamic resolver's post-resolution deny-list, with the connection pinned to the validated address.
- Reuse of the existing token rules: whoever can name catalog entries today can name a public entry.
- One audit line per request, with upstream status, never carrying the path or query.
- Fail-closed startup: a public entry with `KUBECLAW_INTERNAL_RANGES` unset refuses to start.

Non-goals:

- A fetch tool, content extraction, HTML-to-text, size or content-type policy, caching, robots handling. None in core.
- IPv6 upstreams (an AAAA-only host is refused, as for dynamic services). Item 5 of the tool-pod programme decided to keep it so: docs/specs/2026-10-27-v2-tool-pod-small.md M10.
- Following redirects (the caller decides and re-requests through the broker, E14).
- Credentials toward public hosts (no `credential_ref`; the broker stamps nothing). A user token for a public site is
  the dynamic-service feature.
- WebSocket, CONNECT or raw TCP to public hosts.
- A NetworkPolicy generator. The broker egress clause is operator-applied (section 4.9).
- Per-tool or per-principal host lists. The grant `credential:<id>` is the unit of authorisation, as for `Range`.

## 3. Decisions

| # | Decision |
|---|---|
| F1 | **Foundations only.** Broker interface and coordinator acceptance. No fetch tool, no content logic, nothing under `reference/`. |
| F2 | **A new operator-declared catalog destination, the "public" arm, with no `credential_ref`.** `Destination` stays `#[serde(untagged)]`, arms told apart by field shape. The JSON shape is `{"id": "...", "public": {"hosts": ["*.example.org", "exact.name"], "any_public": true, "ports": [443], "allow_private_cidrs": ["a.b.c.d/nn"]}}`. `ports` defaults to `[443]`. Exactly one of a non-empty `hosts` or `any_public: true` is required; neither, or both, is a catalog validation error. `any_public: true` logs a warning at broker startup. `crates/proto/schemas/catalog.schema.json` gains a fifth `oneOf` arm (four today: Host, Range, Tunnel, Verify) with `additionalProperties: false`. |
| F3 | **Addressing:** `/<id>/<dns-name>[:port]/<rest>`. The name is validated with the existing `is_dns_name` / `dynamic::validate_host`; IP literals are refused. The port must be in `ports`. The upstream is https only, with TLS validated against the name. The same post-parse scheme/host/port check as `dynamic::handle` runs before the send. |
| F4 | **SSRF.** Resolution goes through the dynamic resolver's post-resolution deny-list (E6 list, `KUBECLAW_INTERNAL_RANGES`, API server, private space), IPv4 only, so an AAAA-only host is refused. The connection is pinned to the validated IP with no second lookup (defeats DNS rebinding). No redirect is followed; a redirect is returned to the caller unfollowed. The broker refuses to start with any public entry when `KUBECLAW_INTERNAL_RANGES` is unset (inside `validate_ranges`). The static http client is never used for `Public` (it lacks the private-space deny-list). **Private space ruling:** the entry does NOT inherit the dynamic `ServicePolicy`'s `allow_private_cidrs`. It may declare its own optional `allow_private_cidrs` with the same semantics and validation as `ServicePolicy`'s. The non-overridable denials can never be opened: loopback, metadata, link-local, cluster/internal ranges, API server, IPv6. Integration tests and e2e use it to reach local fixtures. (Dual-stack was weighed and not built: docs/specs/2026-10-27-v2-tool-pod-small.md M10.) |
| F5 | **Host allow-list** uses the existing glob code (`ServicePolicy::admits_host` / `matches_wildcard` / `validate_pattern`), factored to `pub(crate)` and reused, not duplicated. |
| F6 | **Who may use it:** whoever can name catalog entries today, under the same manifest and token rules. Token `creds` must contain the entry id; a tool Job's creds come from its manifest `credentials`. `auth_required()` returns `true` for `Public`. |
| F7 | **Audit:** one broker line per request: principal, entry id, host, port, decision, upstream status; never the path or query. A new function `public_audit_line`; the existing `audit_line` is untouched. |
| F8 | **Judgment (beyond the rulings):** the public arm carries `base_url_envs` (optional) and no other shared field (`scheme`, `position`, `credential_ref`, `websocket` are schema-rejected). See 4.1. |
| F9 | **Judgment:** one reqwest client per public entry, built at startup, because the resolver closes over the entry's own `allow_private_cidrs`. See 4.3. |
| F10 | **Judgment:** an absent `:port` means 443, and 443 must then be in `ports`. There is no "first of `ports`" rule. See 4.2. |
| F11 | **Judgment:** the CA bundle `KUBECLAW_DYNAMIC_CA_BUNDLE` (extra roots on top of webpki) also feeds public clients. No new variable. See 4.3. |

## 4. Design

### 4.1 The catalog arm (`crates/broker/src/catalog.rs`, `crates/proto/schemas/catalog.schema.json`)

```rust
pub enum Destination {
    Host { .. }, Range { .. }, Tunnel { .. }, Verify { .. },     // unchanged
    Public { public: PublicPolicy },                              // appended LAST
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicPolicy {
    #[serde(default)] pub hosts: Vec<String>,
    #[serde(default)] pub any_public: bool,
    #[serde(default = "default_public_ports")] pub ports: Vec<u16>,        // vec![443]
    #[serde(default)] pub allow_private_cidrs: Vec<ipnet::Ipv4Net>,
}
```

`Public` is last in the untagged enum so existing arms keep winning for existing shapes; the schema (which runs first)
guarantees an entry matches exactly one arm, so order is not load-bearing for correctness.

Schema: a fifth `oneOf` arm (the fifth after Host, Range, Tunnel, Verify) in `entries.items.oneOf`:

```json
{ "type": "object", "required": ["id", "public"], "additionalProperties": false,
  "properties": {
    "id": { "type": "string", "pattern": "^[a-z0-9-]+$" },
    "public": { "type": "object", "additionalProperties": false, "properties": {
        "hosts":  { "type": "array", "items": { "type": "string", "minLength": 1 } },
        "any_public": { "type": "boolean" },
        "ports": { "type": "array", "minItems": 1, "items": { "type": "integer", "minimum": 1, "maximum": 65535 } },
        "allow_private_cidrs": { "type": "array", "items": { "type": "string", "pattern": "^([0-9]{1,3}\\.){3}[0-9]{1,3}/[0-9]{1,2}$" } } } },
    "base_url_envs": { "type": "object", "additionalProperties": { "type": "string" } } } }
```

(`base_url_envs` copies the Host arm's definition verbatim.) F8: `base_url_envs` is kept because the tool Job learns its broker
base URL from it (`jobs/k8s.rs` `resolve_base_url_envs_skipping`); the tool appends `/<host>[:port]/<path>`. `scheme` is
rejected (always https), `position` and `credential_ref` are rejected (nothing is stamped), `websocket` is rejected
(Host-only). `hosts` and `any_public` carry no schema `oneOf`: the XOR is enforced in Rust (below) for a legible message.

Validation, a new `Catalog::validate_public_entries(&self) -> anyhow::Result<()>` called from `Catalog::from_json` after
`validate_websocket_position`. Error strings (all prefixed `entry '<id>': `):

| Condition | Message |
|---|---|
| neither | `public entry must set a non-empty hosts or any_public: true` |
| both | `public entry sets both hosts and any_public: true; choose one` |
| `hosts` contains `*` alone | `host pattern '*' is not allowed in hosts; use any_public: true` (checked in `validate_public_entries` BEFORE `validate_pattern` runs, because `validate_pattern` accepts a bare `*`; the order is pinned by a test) |
| bad pattern | the existing `validate_pattern` text (uppercase, IP literal, mid-label `*`, port, scheme) |
| `ports` contains 0 | `public ports must be in 1..=65535` |

`allow_private_cidrs` is validated in `validate_ranges` (below), because it needs the internal ranges, exactly as
`validate_allow_private_cidrs` is called by `DynamicEgress::new` today.

`CatalogEntry::auth_required()` becomes `credential_ref.is_some() || matches!(destination, Range { .. } | Public { .. })`.
A unit test pins `true` for `Public`; without it a public entry would be an unauthenticated open egress.

`legible_catalog_entry_error`: add `PUBLIC_ONLY_KEYS = ["public"]` and `"public"` to `CATALOG_ENTRY_ALLOWED_KEYS`; the
mixed-shape message covers `public` + `host`/`cidr`; add a special case: an entry with `public` and `credential_ref` yields
`entry '<id>': a public entry carries no credential_ref (nothing is stamped toward a public host)`. The key-drift test and the
"exactly four oneOf branches" assertion become five as required (the assertion's message lists Public).

New predicates: `Catalog::has_public_entries()`, and `Catalog::needs_internal_ranges() = has_range_entries() || has_public_entries()`
as the single shared predicate.

### 4.2 Path addressing

`Catalog::route` is unchanged (first segment = id). New, beside `resolve_range_destination`:

```rust
pub enum PublicError { Malformed, HostNotAllowed, PortNotAllowed }
impl CatalogEntry {
    /// `rest` is `/<dns-name>[:port][/<more>]`, still `/`-prefixed. Returns (host, port, upstream_path).
    /// Panics on a non-Public entry (guarded by ServableCatalog, as for Range).
    pub fn resolve_public_destination(&self, rest: &str) -> Result<(String, u16, String), PublicError>;
}
```

Algorithm:

1. `rest` must start with `/`; reject if it contains `\` (dynamic::handle does the same; `proxy_handler` does not) -> `Malformed`.
2. Split at the next `/`: `dest`, `path_rest` (`/` when absent, else `/<more>`).
3. `dest.split_once(':')`: no colon -> `(dest, 443)`; else the port text must be 1-5 ASCII digits only (no `+`), `u16`, nonzero, else `Malformed`. Any extra colon (an IPv6 form `[::1]:443`) leaves a non-digit port text or a `[` host -> `Malformed`.
4. Host: `dynamic::validate_host(host)` (IP literal -> `Malformed`; `is_dns_name` false -> `Malformed`). `validate_host` returns `DescriptorRefusal`; map any `Err` to `Malformed`. Uppercase, trailing dot, userinfo, `%` all fail `is_dns_name`.
5. Host policy: `any_public` or `host_matches_patterns(&hosts, host)` else `HostNotAllowed`.
6. Port: must be in `ports` else `PortNotAllowed`.

Order matters: shape, then host, then port, so a wrong host never leaks whether the port was fine. All three map to the same
wire response (4.4). `has_dotdot_segment` still runs on the whole upstream path before auth, exactly as today.

Factoring for F5, in `service_policy.rs`: `validate_pattern` and a new `pub(crate) fn host_matches_patterns(patterns: &[String], host: &str) -> bool`
(the body of today's `admits_host`: lowercase, `is_dns_name`, `*` / `*.suffix` via `matches_wildcard` / exact). `ServicePolicy::admits_host`
delegates to it, so a behaviour test on `ServicePolicy` guards both users. `matches_wildcard` stays private to that module.

### 4.3 The egress client seam (`crates/broker/src/dynamic.rs`)

Public must work with no dynamic `ServicePolicy`. `DynamicResolver` has private fields and is built only inside
`DynamicEgress::new`. The minimal seam, three small changes:

```rust
impl DynamicResolver {
    pub(crate) fn new(lookup: Arc<dyn Resolver>, internal_ranges: &[Ipv4Net],
                      api_server: Option<Ipv4Addr>, allow_private: &[Ipv4Net]) -> Self;
}
/// The builder `DynamicEgress::new` already contains, extracted unchanged: hardened_client_builder (no redirect, no proxy),
/// .dns_resolver(resolver), https_only(true), connect_timeout(10s), read_timeout(DYNAMIC_READ_TIMEOUT), extra roots.
pub(crate) fn build_dynamic_client(resolver: DynamicResolver, extra_roots_pem: Option<&[u8]>) -> anyhow::Result<reqwest::Client>;
```

`lookup` is `Arc<dyn crate::connect::Resolver>` (the lookup trait the dynamic path already injects; `HostMapResolver` implements it),
not reqwest's `Resolve`: the filtering lives in `DynamicResolver::resolve`, and it must wrap the injected lookup, so the seam is the
inner trait. `DynamicEgress::new` is refactored to call these two and its behaviour and signature do not change (its tests are the
regression guard).

A new type in a new `crates/broker/src/public.rs` (or beside `DynamicEgress`):

```rust
pub struct PublicEgress { clients: HashMap<String, reqwest::Client> }     // key = entry id
impl PublicEgress {
    pub fn new(catalog: &Catalog, internal_ranges: &[Ipv4Net], api_server: Option<Ipv4Addr>,
               extra_roots_pem: Option<&[u8]>, lookup: Arc<dyn Resolver>) -> anyhow::Result<Self>;
    pub(crate) fn client(&self, entry_id: &str) -> Option<&reqwest::Client>;
}
```

`new` builds one client per `Public` entry with that entry's own `allow_private_cidrs` (F9: the resolver closes over it; separate
clients also keep connection pools per entry). It does not read `ServicePolicy`, so the dynamic boundary's `allow_private_cidrs`
is never inherited. An entry with no client in the map (impossible after `new`) is a 500-class opaque error, never a fallback to
`state.http`.

`AppState` gains `pub public: Option<Arc<PublicEgress>>`. Every `AppState { .. }` literal needs the field (`kubeclaw-broker.rs`,
`connect::spawn_test_broker`, `tests/proxy.rs`, `tests/dynamic.rs`, others the compiler finds); tests pass `None`. In
`kubeclaw-broker.rs` it is built unconditionally, after `into_servable`, with `Arc::new(TokioResolver)` and the same
`dynamic_ca` bytes that feed `DynamicEgress::new` (F11). `None` or a missing entry client with a `Public` request is a 500
`opaque_error` (fail closed).

### 4.4 Request flow in `proxy_handler`

Unchanged up to and including the token check: body read, `/s/` delegation, `route`, `has_dotdot_segment`, header stripping,
`auth_required` -> `verify_capability_token(headers, keyring, &entry.id)`. A token failure is audited with
`public_audit_line(principal_or_anonymous, id, "-", None, Denied, None)` (the destination is unauthenticated input and is not
parsed before auth, so a caller cannot probe the host list without a token, matching Range's guarantee).

Audit-dest match (`proxy.rs:1019`, the exhaustive `match &entry.destination` on the token-failure path): its `Public` arm does NOT produce a `dest` for `audit_line`; it emits `public_audit_line(principal_or_anonymous, &entry.id, "-", None, Denied, None)` itself (so the 401/403 line is `kind=public host=- port=- decision=denied status=-`) and then returns the existing 401/403 response. The `Range`, `Host`, `Tunnel`, `Verify` arms are unchanged.

`is_range_entry` (`proxy.rs:999`, used at ~1135 to decide that a failed `stamp_credential`/late denial is audited with `audit_line`) is `false` for `Public`. Consequence: no `Public` path may rely on it; every `Public` denial and error is emitted explicitly through `public_audit_line` inside the `Public` arm (steps 1-6 below), and the shared late-denial block at ~1135 is unreachable for `Public` (a public entry has no `credential_ref`, so `stamp_credential` never runs). A test asserts that a `Public` request produces exactly one line and that it has `kind=public`, never an `audit_line`-format line.

Ordering note: the `\` rejection and every other `resolve_public_destination` refusal run deliberately AFTER the token check, so an unauthenticated caller can never distinguish a malformed, disallowed or valid destination (all get 401). `has_dotdot_segment` is the one pre-auth check, as it is today for every entry.

Then, for `Destination::Public`:

1. `resolve_public_destination(&upstream_path)`. On any `PublicError`: audit `denied` (host: the validated name if step 4 passed, else `-`; port as parsed or `-`); respond `opaque_error(403, <detail>, "destination not allowed")`. Nothing is dialled.
2. `public.client(&entry.id)`.
3. Build `https://<host>:<port><path>[?query]` with the scheme hardcoded `https` (the entry has no scheme field). Parse with `reqwest::Url::parse` and re-check `scheme() == "https" && host_str() == Some(host) && port_or_known_default() == Some(port)` as `dynamic::handle` does (belt and braces). A mismatch -> audit denied, 403 opaque.
4. `client.request(method, url).headers(out_headers).body(body).send()`. No credential stamping (`credential_ref` is `None`).
5. `Ok(resp)`: status 101 -> audit `denied` with `status=101`, 502 opaque (an upgrade is never relayed; the `Upgrade` header was stripped, so this is a hostile upstream). Otherwise audit `allowed` with `status=<n>` and `relay_upstream_response(resp)` (a 3xx and its `Location` pass through unfollowed).
6. `Err(e)`: `dns_filter::is_resolver_denied(&e)` -> audit `denied`, 403 `destination not allowed`. Anything else (NXDOMAIN, connect refused, TLS failure including a cert for another name, plaintext upstream, timeout) -> audit `error`, `opaque_error(502, <e.without_url()>, "upstream request failed")`.

The existing `proxy.rs` audit-dest match (~1005) and dial match (~1040) each get a `Public` arm; the rest of `proxy_handler` is
not forked. `websocket.rs:324` already refuses non-Host entries; `Public` falls out automatically. `/verify/<id>` already refuses
non-Verify ids.

Request headers: the existing inbound strip (Host, `x-kubeclaw-token`, Authorization, hop-by-hop, Sec-WebSocket-*) applies, and for `Public` the broker additionally strips `Proxy-Authorization` (it is meant for a proxy hop, never for the third party; test `proxy_authorization_is_not_forwarded_to_a_public_host`, plus a unit case on the header-strip helper). Every OTHER tool-supplied header passes to the third party unchanged: `Cookie`, `X-Forwarded-*`, `Forwarded`, `Referer`, custom headers, and the rest. The broker adds nothing and removes nothing further. A tool that holds a cookie or an internal header can therefore send it to the admitted host; this is part of the exfiltration warning (section 6) and is stated in the guides.
Because Authorization is stripped, a tool cannot send its own bearer to a public host through this entry; that is by design
(credentialed upstreams are `Host` entries or dynamic services).

### 4.5 SSRF containment, in one place

| Threat | Defence |
|---|---|
| Name resolves to cluster, metadata, loopback, link-local, API server, private space | `DynamicResolver` post-resolution deny-list (`dynamic_ipv4_denied`) -> `ResolverDenied` -> 403 |
| Mixed A answer, some denied | `filter_dynamic_addrs` keeps only survivors; reqwest dials only those |
| AAAA only, or v4-mapped v6 | `filter_dynamic_addrs` drops every V6 -> no survivors -> 403 |
| DNS rebinding (answer changes between check and dial) | no check-then-dial: reqwest connects only to the addresses the resolver hook returned; there is no second lookup |
| IP-literal host (hyper skips the resolver for literals) | refused in the path parser by `validate_host`, before any client is used |
| Octal/hex/short IP forms | `is_dns_name` requires a letter-initial last label |
| Redirect to an internal address | `Policy::none()`; the 3xx is returned to the caller |
| Plaintext downstream | `https_only(true)` plus hardcoded scheme; a plaintext server fails the handshake |
| Wrong certificate name | the URL host drives SNI and certificate checking, never the IP |
| Backslash/encoded dot-dot in the path | `\` rejected; `has_dotdot_segment` runs on the full path |
| Broker's own static client used by mistake | `Public` never reads `state.http`; tested (section 7) |
| Mis-declared `KUBECLAW_INTERNAL_RANGES` | startup refusal when unset; an incorrect value narrows protection (accepted, as in m2d risk 5) |

### 4.6 Startup (`Catalog::validate_ranges`, `kubeclaw-broker.rs`)

`validate_ranges` computes `if !self.needs_internal_ranges() { return Ok(()) }`, and the empty-ranges bail reads:

`catalog contains a Range or public entry but KUBECLAW_INTERNAL_RANGES is unset or empty -- refusing to start without a declared cluster range to protect`

The old phrase has no test that quotes it in full. The tests that exercise this path match only the substring `KUBECLAW_INTERNAL_RANGES` and keep passing unchanged: `catalog.rs` `a_catalog_with_a_range_entry_and_no_declared_internal_ranges_fails_to_load` (~1432, `contains("KUBECLAW_INTERNAL_RANGES")`) and its control `the_same_catalog_with_declared_ranges_set_loads_fine`; `kubeclaw-broker.rs` `a_hostname_api_server_with_a_range_entry_fails_closed` (~423, a different message from `resolve_api_server`, untouched). The historical `docs/plans/2026-09-24-v2-m2d-egress.md` quotes the old string and is deliberately NOT edited (a plan records what was built then). The new public tests assert on the substring `Range or public entry` plus `KUBECLAW_INTERNAL_RANGES`. After the Range loop it
checks each public entry's `allow_private_cidrs` with `dynamic::validate_allow_private_cidrs(&allow, internal_ranges, api_server)`,
so an overlapping or non-private CIDR refuses to start with the existing error text, and `into_servable` (the only route to a
`ServableCatalog`) inherits both checks: the type-level fail-closed guarantee covers Public for free.

`kubeclaw-broker.rs`: the `resolve_api_server(.., must_resolve)` predicate becomes `catalog.needs_internal_ranges() || dynamic_services_active(..)`
(a public entry must also never reach the API server, so the address must resolve). After `validate_ranges`, for each public
entry log `kubeclaw-broker: accepted public entry '<id>' hosts=<..> any_public=<bool> ports=<..> allow_private_cidrs=<..>` (the one
fact an operator compares with their NetworkPolicy, m2d E10). For `any_public: true` additionally log:

`kubeclaw-broker: WARN public entry '<id>' has any_public=true: every principal granted credential:<id> can reach any public DNS name on ports <ports>; prefer hosts`

### 4.7 Audit (F7)

New `fn public_audit_line(principal: &str, entry_id: &str, host: &str, port: Option<u16>, decision: PublicDecision, status: Option<u16>)`
in `proxy.rs`, `enum PublicDecision { Allowed, Denied, Error }`. Format, through the existing `log_line` sink (so `LOG_LINES` captures it):

`kubeclaw-broker: audit principal=<esc> entry=<id> kind=public host=<esc> port=<n|-> decision=<allowed|denied|error> status=<n|->`

- A separate function, not an added field on `audit_line`: existing tests grep `entry=<id> dest=<ip>:<port> decision=allowed`
  (`tests/proxy.rs:1796` and the audit tests it neighbours), and Range, Host and dynamic lines keep their exact format. The `kind=public`
  token also lets `grep 'kind=public'` select these lines.
- `principal` and `host` go through `escape_for_audit_line`; `host` is additionally truncated to 253 bytes before escaping.
  `host` is `-` when parsing failed before a valid name existed.
- `decision=error` means admitted but the upstream failed (dial, TLS, timeout); `status` is then `-`. `denied` is a policy or
  deny-list refusal. `allowed` always carries the upstream status.
- Exactly one line per request on every path. The path, query, headers and body are never passed to the function.

### 4.8 Coordinator

Every site that matches `Destination` or catalog kinds, with its behaviour (compile errors will find exhaustive matches; wildcard
matches need the explicit decision here):

| Site | Behaviour for `Public` |
|---|---|
| `gateway/credentials.rs:55` `classify` | `Usable`. A capability may declare a public entry in `credentials`; the delegation exchange mints a broker token naming it, subject to the D0 grant `credential:<id>`. Add `Destination::Public { .. }` to the Host/Range arm. |
| `jobs/mod.rs:336` `credential_ids_skipping` | No change: only Tunnel/Verify are refused, so a manifest `credentials` list naming a public id passes and the Job token's `creds` contains it. A test pins this so a later "refuse everything but Host/Range" edit fails loudly. |
| `admin/validation.rs:284` `tunnel_or_verify_credential_ids` | No change: a manifest (tool or capability) naming a public entry is valid at registration. |
| `admin/validation.rs:345` `mode_mismatched_allowed_entries` | No change: `brokered` channels may name any non-Tunnel entry (so Public), `local` channels only Tunnels (so a Public id is a mismatch there). Pinned by test. |
| `gateway/mod.rs:306` `check_upstream_catalog` | Public is refused (the model-provider upstream must be a Host entry, a provider URL is operator-fixed). Only the message changes: `must name a Host catalog entry (not a Range, Public, Tunnel or Verify entry)`. |
| `admin/catalog_drift.rs:91` | No change (Verify-only check). |
| `jobs/k8s.rs` `resolve_base_url_envs_skipping` | No change: a public entry with `base_url_envs` sets the Job's env vars like any entry; with `{}` it sets none. |
| `turn/tools.rs:269` `authorize_credential` / `turn/mod.rs` | No change: per declared credential, resource `credential:<id>`, verb Invoke. A principal without the grant gets a tool-visible error and no Job. |
| `admin/channel_token_routes.rs:85` `mint_for_entries` | No change: a brokered channel may carry a public id in `allowed_entries`. |
| Credential stamping | A public entry never stamps: the broker has no `credential_ref` to read and the coordinator holds no secret. |

Tunnel and Verify refusals are unchanged byte for byte.

### 4.9 Deploy

- `deploy/base/broker.yaml` ships NO public entry. A default install has no open egress.
- `deploy/base/networkpolicy.yaml` is unchanged and NO reference file is added (`deploy/reference/broker-egress-public.yaml` is not created). `docs/INSTALL.md` section 8 carries the NetworkPolicy as a YAML snippet: a second additive NetworkPolicy `broker-egress-public` selecting the broker pods, one egress rule TCP 443 to `ipBlock: cidr: 0.0.0.0/0` with `except:` set to exactly the broker deny-list ranges: `0.0.0.0/8`, `10.0.0.0/8`, `100.64.0.0/10`, `127.0.0.0/8`, `169.254.0.0/16`, `172.16.0.0/12`, `192.0.0.0/24`, `192.168.0.0/16`, `198.18.0.0/15`, `224.0.0.0/4`, `240.0.0.0/4` (the E6 list plus the dynamic private/shared space) and the operator's own `KUBECLAW_INTERNAL_RANGES` values (placeholders `<pod-cidr>`, `<service-cidr>`). NetworkPolicies are additive, so applying it widens `broker-egress` without editing it and deleting it restores the default. The `except` list is operator-kept in step with `KUBECLAW_INTERNAL_RANGES` (a fourth place in the coupling of INSTALL section 8, accepted; the broker's per-request check still refuses internal addresses if the policy is looser). A docs-gate needle pins that the snippet lists those ranges.
- The e2e overlay `e2e/manifests/broker-catalog-patch.yaml` carries the entries the tests need. `broker-egress-patch.yaml` already allows TCP 8443 to `192.168.58.13/32` (the secret-backends fixture, ~line 82): that clause is reused and NO duplicate is added.

## 5. Errors

| Where | Status | Client text | Logged |
|---|---|---|---|
| no / unverifiable token | 401 | existing `verify_capability_token` text | `audit ... host=- decision=denied status=-` |
| token `creds` lacks the id | 403 | `credential not authorized` | same |
| malformed destination, IP literal, host outside `hosts`, port outside `ports`, scheme/host/port recheck failure, backslash | 403 | `destination not allowed` | `denied`, validated host if any |
| every resolved address denied; AAAA only | 403 | `destination not allowed` | `denied` (+ the resolver's `WARN dynamic dns host=.. discarded_denied_addresses=n`) |
| NXDOMAIN, refused, TLS failure, plaintext peer, timeout | 502 | `upstream request failed` | `error`; `without_url()` so no query |
| upstream 101 | 502 | `upstream request failed` | `denied status=101` |
| upstream 3xx | as received | relayed with `Location` | `allowed status=3xx` |
| path traversal | 400 | `path traversal is not allowed` | unchanged |
| no client for a public entry | 500 | opaque | `error` |

## 6. Security

- **Exfiltration channel (accepted, documented).** Anything a tool holds (the model's arguments, files it reads, tool results) can be
  sent to any host the entry admits. Under prompt injection the model chooses the host. `hosts` bounds it to a set the operator
  trusts; `any_public: true` removes the bound, which is why it warns at startup and the docs recommend `hosts`. The broker does not
  inspect content (foundations, not features). Compose with `kubeclaw.on_tool_result` / `on_turn_pre` guard hooks if content policy is
  wanted.
- Non-tool callers with the grant (a capability, a brokered channel token) have the same reach; the grant is the unit.
- Unauthenticated callers learn nothing about the host list: the token check precedes destination parsing.
- Audit content discipline: principal, entry, host, port, decision, status. A host name can itself carry data a hostile model
  encodes (`secret.attacker.example`); logging it is the point (it is the forensic trail), and `hosts` is the mitigation.
- **Trust roots (F11).** Public clients trust the webpki roots PLUS whatever is in `KUBECLAW_DYNAMIC_CA_BUNDLE`, the same extra roots dynamic services trust. An operator who puts a private CA there makes that CA valid for every admitted public host; the INSTALL docs say so and recommend leaving the bundle unset in production unless private-CA upstreams are needed.
- **Headers pass through.** Tool-supplied headers other than the stripped set (Host, `x-kubeclaw-token`, Authorization, Proxy-Authorization, hop-by-hop, Sec-WebSocket-*) reach the third party unchanged, including Cookie and X-Forwarded-*. The broker adds none.
- No secret is ever stamped toward a public host; the broker holds no credential for this entry.
- Response bodies are relayed as streamed with no size cap beyond the 60 s read gap (`DYNAMIC_READ_TIMEOUT`); callers must bound
  their own reads. Not new risk class: dynamic services behave identically.
- Accepted risks: (1) the NetworkPolicy `except` list and `KUBECLAW_INTERNAL_RANGES` must agree (operator job); (2) a hostile
  public server can be slow or large; (3) a name controlled by an attacker inside an admitted wildcard (`*.example.org` where
  subdomains are user-claimable, e.g. a hosting domain) is admitted; choose globs accordingly.

## 7. Testing

Every negative test has a positive control differing only in the property under test; each containment property names the
one-line mutation that must make its test fail.

### 7.1 Unit

`crates/broker/src/catalog.rs` (`#[cfg(test)]`):

- `public_arm_parses_hosts_and_defaults_ports_to_443`; `public_arm_parses_any_public`.
- `public_neither_hosts_nor_any_public_is_rejected` and `public_both_is_rejected` (exact strings from 4.1); `public_star_in_hosts_is_rejected`; `public_uppercase_or_ip_or_port_pattern_is_rejected`; `public_zero_port_is_rejected`.
- `public_with_credential_ref_is_rejected_legibly`; `public_with_scheme_position_or_websocket_is_rejected`; `public_mixed_with_host_is_rejected`.
- `schema_has_five_oneof_branches` (the existing `branches.len(), 4` assertion at ~catalog.rs:1159 becomes 5 and its message lists Public) and the key-drift test with `public`. The `ALLOWED_KEYS` list gains `public`.
- `public_auth_required_is_true` (mutation: drop `Public` from `auth_required` -> fails).
- Path table for `resolve_public_destination`: `/example.org/x` -> (`example.org`, 443, `/x`); `/example.org:8443/x`; no trailing path -> `/`; `/1.2.3.4/x`, `/127.1/`, `/0x7f.1/`, `/[::1]:443/`, `/Example.org/`, `/example.org./`, `/a@b.org/`, `/exa%6dple.org/`, `/example.org:+443/`, `/example.org:0/`, `/example.org:99999/`, `//x`, a backslash anywhere -> `Malformed`; `/evil.net/` with `hosts:["*.example.org"]` -> `HostNotAllowed`; `/example.org:80/` with `ports:[443]` -> `PortNotAllowed`; `/example.org/` with `ports:[8443]` (default 443 not listed) -> `PortNotAllowed`.
- Glob admission through the entry: `*.example.org` admits `a.example.org` and `a.b.example.org`, not `example.org` or `badexample.org`; exact names; `any_public` admits any `is_dns_name` host.
- `has_public_entries`, `needs_internal_ranges`; `public_without_internal_ranges_fails_validate_ranges` with the control that setting ranges loads the same catalog; `public_allow_private_cidrs_overlapping_internal_range_is_rejected`; `public_allow_private_cidrs_outside_private_space_is_rejected`; `into_servable_refuses_a_public_catalog_without_ranges`.
- `crates/broker/src/service_policy.rs`: the existing `admits_host` tests unchanged and green after the factoring; `host_matches_patterns` table.
- `crates/broker/src/dynamic.rs`: `dynamic_egress_new_behaviour_unchanged_after_extraction`; `public_resolver_denies_cluster_private_and_v6` using `DynamicResolver::new(Arc::new(HostMapResolver(..)), ..)`; `public_resolver_allow_private_opens_only_private_space_not_internal` (a /32 in `allow_private` opens a private address but not one inside `internal_ranges`, nor loopback, nor metadata).
- `crates/broker/src/proxy.rs`: `public_requests_strip_proxy_authorization_and_keep_cookie` (unit on the header helper); `public_audit_line_format_and_no_path_or_query` (the function's signature cannot take a path; the test also feeds a hostile host with `=` and spaces and checks escaping); `audit_line_format_unchanged`.
- `crates/broker/src/bin/kubeclaw-broker.rs`: the `must_resolve` predicate covers a public-only catalog; the any_public WARN text.

`crates/coordinator`: `classify` returns `Usable` for Public (credentials.rs tests); `credential_ids_skipping` returns the public id and still refuses Tunnel/Verify (jobs); `tunnel_or_verify_credential_ids` does not list a public id; `mode_mismatched_allowed_entries` brokered/local table with a Public entry; `check_upstream_catalog` refuses Public with the new message.

### 7.2 Integration

New `crates/broker/tests/public_egress.rs`, following `tests/dynamic.rs`: rcgen PKI (`make_pki`), `spawn_tls_upstream` (with a hit counter and optional redirect), `HostMapResolver`, `local_non_loopback_ipv4()` opened via the entry's own `allow_private_cidrs` (`<ip>/32`, as `dynamic.rs`'s `test_policy` does). The broker is built from a Rust `Catalog` through `into_servable`, `AppState { dynamic: None, public: Some(PublicEgress::new(..)) }`, `internal_ranges = ["203.0.113.0/24", "10.96.0.0/12"]`. Tests:

- `allowed_host_fetch_returns_the_upstream_body_over_validated_tls`; control for every later refusal.
- `host_outside_the_globs_is_refused_before_dialling` (upstream hit counter stays 0, audit `decision=denied`).
- `ip_literal_host_is_refused` (`/id/127.0.0.1:443/`, `/id/<local-ip>:port/`; counter 0).
- `a_name_resolving_to_a_denied_range_is_refused_with_an_audit_line` (cluster IP `10.96.0.5`, metadata, loopback, and a private-space address not covered by `allow_private_cidrs`; each 403 + `decision=denied` line).
- `allow_private_cidrs_never_opens_a_non_overridable_range` (entry declaring `127.0.0.0/8` fails `into_servable`; an entry opening a /32 does not open a sibling).
- `an_aaaa_only_name_is_refused`.
- `a_mixed_answer_dials_only_the_surviving_address`.
- `a_redirect_is_returned_to_the_caller_unfollowed` (302 with `Location` to an internal URL; target counter 0).
- `no_token_is_401_and_wrong_creds_is_403` (token naming another entry); `a_valid_token_for_the_entry_is_allowed`; unauthenticated caller gets the same 401 for a valid and an invalid destination.
- `a_port_outside_ports_is_refused` and `a_plaintext_upstream_is_refused` (plain-HTTP axum on an allowed port: 502, plaintext hit counter 0 because the TLS ClientHello is not a request).
- `a_certificate_for_another_name_is_refused` (resolve `other.test` to the `api.acme.test` fixture: 502).
- `the_audit_line_names_principal_entry_host_port_decision_status_and_never_the_path_or_query` (request `/id/host/secret-path?token=s3cret`; scan all `LOG_LINES` for the two strings; one line for the request).
- `proxy_authorization_is_not_forwarded_to_a_public_host` (the TLS upstream echoes headers: control `X-Custom` and `Cookie` arrive, `Proxy-Authorization` does not).
- `the_static_client_is_never_used_for_public` (`state.http` is a client with `.resolve()` overrides and `danger_accept_invalid_certs(true)` that WOULD reach the fixture, and a name resolving to an un-opened private address: expect 403 and counter 0; mutation: route Public through `state.http` -> 200).
- `tool_manifest_naming_a_public_entry_gets_the_id_in_creds` goes in coordinator: `crates/coordinator/tests/` (the file holding the existing tool Job token tests): register a tool whose `credentials` is `["web-public"]` against a catalog with that entry, build the Job, assert the minted token's `creds == ["web-public"]`; same for a capability manifest accepted by `registry put` validation (no `tunnel_or_verify` rejection, no unknown-credential warning).
- `crates/broker/tests/public_startup.rs` (pattern: `dynamic_startup.rs`): run the `kubeclaw-broker` binary with a catalog holding one public entry and `KUBECLAW_INTERNAL_RANGES` unset -> non-zero exit, stderr contains `Range or public entry but KUBECLAW_INTERNAL_RANGES is unset`; control: same catalog with the variable set boots (or reaches the listener); `any_public: true` stderr contains `WARN public entry`; a `hosts` entry does not.

### 7.3 e2e

New `e2e/tests/public_egress.rs`, probe Jobs from raw manifests as `range_egress.rs` does (`keyring()`, `mint`, `probe_manifest`, `wait_for_job`, `job_logs`, `broker_url`). Precondition: `bash e2e/secret-backends-up.sh pre` (the same TLS fixture, CA Secret `dynamic-ca` and `KUBECLAW_DYNAMIC_CA_BUNDLE` on the broker that `secret_backends.rs` uses). Reuse the fixture; do not add a second TLS server.

Harness change (e2e, required): the fixture leaf cert from `gen_certs` in `e2e/secret-backends-up.sh` (~line 40) has SANs `DNS:api.acme.test,DNS:other.acme.test` only, so TLS to `pub.acme.test` / `x.pub.acme.test` would fail name validation. Amend `gen_certs` to `subjectAltName=DNS:api.acme.test,DNS:other.acme.test,DNS:pub.acme.test,DNS:x.pub.acme.test`. `pre()` regenerates only when the files are missing (~line 47), so an existing checkout would keep the old leaf: `pre()` additionally inspects the leaf (`openssl x509 -in server.pem -noout -ext subjectAltName`) and, if `pub.acme.test` is absent, reissues ONLY the leaf (new key, CSR, `openssl x509 -req ... -CA ca.pem -CAkey ca-key.pem`) from the EXISTING CA, then restarts the `acme-https-ext` fixture container so it loads the new leaf. `ca.pem` is unchanged, so the `dynamic-ca` Secret and the broker's `KUBECLAW_DYNAMIC_CA_BUNDLE` stay valid and no broker restart is needed. The existing `secret_backends.rs` tests are the regression guard (they must still pass with the wider SAN set); the TLS-name test in 7.2 has its e2e twin: `public_certificate_name_mismatch_is_refused` (a name whose A record points at the fixture but is not in the SANs, e.g. `bad.pub.acme.test` added to the zone, returns 502).

Manifests:

- `e2e/manifests/fake-public-dns.yaml`: add to the `acme.test` zone `192.168.58.13 pub.acme.test x.pub.acme.test bad.pub.acme.test` (same fixture IP; `private.acme.test` and `cluster.acme.test` already exist).
- `e2e/manifests/broker-catalog-patch.yaml`: `public-probe` = `{"id":"public-probe","public":{"hosts":["api.acme.test","*.pub.acme.test"],"ports":[8443],"allow_private_cidrs":["192.168.58.13/32"]}}` and `public-open` = `{"id":"public-open","public":{"any_public":true,"ports":[8443],"allow_private_cidrs":["192.168.58.13/32"]}}` (the second shows the warning and lets the deny-list tests run without a glob in the way).
- `e2e/manifests/broker-egress-patch.yaml`: unchanged. The existing clause TCP 8443 to `192.168.58.13/32` is reused (no duplicate). The production 443 to `0.0.0.0/0 except` shape is exercised by the docs gate only, since the e2e cluster cannot reach the internet.

Every test calls `ensure_control_plane()`; every probe Job and any mutated Deployment state is held by a Drop guard (panic-safe), as `RestoreInternalRanges` does. Tests (each with its control):

- `public_allowed_fetch_succeeds` (`/public-probe/api.acme.test:8443/get` returns the fixture JSON; also `x.pub.acme.test`).
- `public_host_outside_globs_is_refused` (`other.acme.test` on `public-probe`: 403; the control is the same name on `public-open` succeeding).
- `public_internal_and_cluster_names_are_refused` (on `public-open`: `cluster.acme.test` -> 10.96.0.60 refused, `private.acme.test` -> 192.168.58.14 refused, an IP literal refused; broker logs contain `kind=public ... decision=denied`).
- `public_redirect_is_not_followed` (the fixture's go-httpbin `/redirect-to?url=<cluster URL>` (the fixture is `HTTPBIN_IMAGE=mccutchen/go-httpbin:v2.15.0`; `range_egress.rs:601` already uses `/redirect-to`) returns the 302 to the probe; the probe sees 302 and the `Location`; the echo-upstream hit counter is 0.).
- `public_missing_or_wrong_token_is_refused` (no token 401; a token minted for `range-probe` 403).
- `public_certificate_name_mismatch_is_refused` (on `public-probe`: `bad.pub.acme.test` is admitted by the `*.pub.acme.test` glob and resolves to the fixture, but is not in the leaf SANs, so the request returns 502 `upstream request failed` with a `kind=public ... decision=error` audit line; the control is `x.pub.acme.test` on the same entry succeeding).
- `public_audit_line_in_broker_logs_has_no_path_or_query` (grep the broker pod log).
- `public_any_public_warns_at_startup` (broker log contains `WARN public entry 'public-open'`).
- The startup refusal is NOT an e2e test: the e2e catalog already holds a `Range` entry, so the existing `broker_refuses_to_start_without_declared_internal_ranges` cannot distinguish it. The process-level test in 7.2 covers it; add a note in that e2e test's doc comment.

New `e2e/tests/docs_public_egress.rs`, in the shape of `docs_hook_extensions.rs` (`read_norm`, `assert_mentions`), no cluster. Needles:

- `docs/INSTALL.md`: `"public"` entry JSON with `hosts` and `any_public`; `ports` defaults to `[443]`; `KUBECLAW_INTERNAL_RANGES` required for a public entry; the NetworkPolicy clause for 443 to `0.0.0.0/0` except the internal ranges; the exfiltration warning (`any data it holds`); `prefer hosts`; `KUBECLAW_DYNAMIC_CA_BUNDLE`; `broker-egress-public`; the `except` ranges (`100.64.0.0/10`, `169.254.0.0/16`); and that `deploy/reference/broker-egress-public.yaml` is NOT mentioned.
- `docs/capability-author-guide.md`: `plain Host, Range or public entry`; the `/<id>/<dns-name>[:port]/<rest>` form.
- `docs/tool-author-guide.md`: the same addressing form and the https-only, no-redirect, IPv4-only facts, and that Cookie, X-Forwarded-* and other headers pass through unchanged.
- `CHANGELOG.md`: a `public` entry under `[0.1.0]` `### Added`, and absent from `[Unreleased]`.
- `docs/specs/2026-09-24-v2-m2d-egress.md`: the amended out-of-scope line.
- Stale phrase absent from the capability guide: `must exist and be a plain `Host` or `Range` entry`.

## 8. Docs

- `docs/capability-author-guide.md` (~line 1119, "Third-party credentials"): replace "plain `Host` or `Range` entry" with "plain `Host`, `Range` or `public` entry"; add a short subsection: a public entry needs no secret, is named in `credentials` like any other, the tool/capability addresses `<BASE>/<host>[:port]/<path>` (the env var from `base_url_envs`), https-only/no-redirect/IPv4-only, the operator's host list is the bound, an exfiltration warning; headers other than the stripped set (Cookie, X-Forwarded-*) pass through unchanged.
- `docs/tool-author-guide.md` (credentials and `base_url_envs` section): the same addressing form and error table (401/403/403/502).
- `docs/INSTALL.md` section 8, new step "A `public` entry (open https egress)": entry JSON, `hosts` vs `any_public`, ports, `allow_private_cidrs` (what it can and cannot open), `KUBECLAW_INTERNAL_RANGES` required, the NetworkPolicy snippet (a second additive `broker-egress-public` policy, TCP 443 to `0.0.0.0/0` except the broker deny-list ranges and `KUBECLAW_INTERNAL_RANGES`), the startup `accepted public entry` / `WARN` lines to check, that public clients trust the `KUBECLAW_DYNAMIC_CA_BUNDLE` extra roots, that tool-supplied headers (Cookie, X-Forwarded-*) pass through unchanged, and the warning: a tool using a public entry can send any data it holds to any allowed host, an exfiltration channel under prompt injection; recommend `hosts` over `any_public`, and list the grant `credential:<id>` that gates who may use it. Section 9 gets a paragraph: a `public` entry applies the dynamic deny-list (including private space) rather than the `Host` entry's, and does not inherit the dynamic boundary policy's `allow_private_cidrs`. Section 13 "Verifying the network policy": one line to test the public clause.
- `CHANGELOG.md`: under `## [0.1.0]` `### Added`, newest first: "Public egress: a catalog entry `{"id": "...", "public": {"hosts": [...] | "any_public": true, "ports": [443], "allow_private_cidrs": []}}` lets a tool Job fetch an https URL on an operator-bounded set of hosts through the broker at `/<id>/<dns-name>[:port]/<rest>` ... (schema `oneOf` gains a fifth arm; broker refuses to start with a public entry and no `KUBECLAW_INTERNAL_RANGES`; `auth_required` is true; new audit line `kind=public ... status=`; ship the broker and coordinator together)". Not under `[Unreleased]`.
- `docs/specs/2026-09-24-v2-m2d-egress.md`: the "Out of scope" sentence lists "hostname destinations"; append: "Superseded in part: hostname destinations on public hosts are `public` entries (`2026-10-24-v2-public-egress.md`); `Range` still refuses hostnames (E7)."
- `docs/PROJECT-STATE.md`: a pointer line only. Do not add a numbered risk unless the `install_render.rs` risk tripwire (currently 288) is bumped in the same commit.

## 9. Compatibility

Additive. Existing catalogs parse unchanged (no `public` key). A catalog with no public entry has unchanged startup behaviour
(`needs_internal_ranges` equals `has_range_entries`). The schema gains a fifth arm, so a new catalog read by an old broker fails at the
schema gate with an unknown-key error, never silently: ship the broker and coordinator together. `AppState` gains a field (internal
API, crate-local churn only). `audit_line` is untouched.

## 10. Review Focus

The five most likely untested failure modes:

1. **`Public` falling through to `state.http`.** A new match arm that is `_ =>` or reuses the Host dial path would silently use the static client, which lacks the private-space deny-list (a `10.x` upstream would be dialled). Only the "static client never used" test catches it; check it has an upstream that would answer.
2. **`auth_required()` or the token check ordering.** If destination parsing or the host-list check runs before `verify_capability_token`, an unauthenticated caller can enumerate the operator's host list, and if `auth_required` is false the entry is open egress. Confirm both a 401 for an invalid and a valid destination and that the audit line for the token failure has `host=-`.
3. **Pinning under connection reuse and multi-A answers.** The no-second-lookup property is argued from reqwest's connector behaviour, not tested against a resolver that flips its answer between calls. A resolver test returning a public answer first and a denied one second, with a pooled keep-alive connection, is the missing rebinding test. Also check that per-entry clients each carry their own `allow_private_cidrs` (an entry with a /32 must not open a sibling entry's request).
4. **The `validate_ranges` widening.** Any code path that builds a `ServableCatalog` or dials without `into_servable` (test constructors such as `spawn_test_broker`) bypasses the fail-closed gate; the process-level startup test is the only end-to-end proof, and it is not an e2e test. Also verify `resolve_api_server` really resolves for a public-only catalog, otherwise the API server is not in the deny-list.
5. **Audit one-line invariant and leakage.** A path that emits two lines (denied then error) or none (a `?`-early-return before the audit), or an `opaque_error` log detail interpolating the URL (reqwest errors embed the full URL including the query unless `without_url()` is applied on every branch). Grep the full `LOG_LINES` and stderr for the path and query across each failure branch, not only the success path.
