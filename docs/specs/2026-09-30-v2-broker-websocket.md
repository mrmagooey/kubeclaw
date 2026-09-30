# KubeClaw v2 — Broker WebSocket upgrade stamping (gap D3)

STATUS: IMPLEMENTED (2026-09-30)

Base: `v2` @ `bea2f136`. Binding authority: `docs/specs/2026-09-12-v2-architecture-design.md` §5.1.

Decision log (binding, W1–W17 + assembled design, three coherence-review
rounds, round 3 `coherent: true`): `.superpowers/sdd/gap-closure/d3-decision-log.md`.
Research with file:line facts: `.superpowers/sdd/gap-closure/d3-ws-design-input.md`.
Coherence reviews: `d3-coherence-review.md`, `-r2.md`, `-r3.md` (same directory).

Note on PROJECT-STATE risk numbering: D4 (`docs/specs/2026-09-29-v2-unverified-ceiling.md`)
and D5 used risks 87–91 on their own branches, not yet merged to `v2` as of
this spec. This spec's accepted risks continue numbering after 91 (92+); the
implementer renumbers at merge time if a gap has closed by then.

## 1. Why

Architecture spec §5.1 says: *"A workload calls `http://broker/anthropic/v1/messages`
presenting its capability token; the broker verifies the signature, checks
`anthropic` is in the allowed set, reads the real key from its Secret, stamps
the credential, originates TLS to `api.anthropic.com`, and streams the
response back. WebSocket upgrades are stamped at the handshake, after which
the connection is a byte pipe."*

The 2026-09-27 gap audit (`broker-topology.md` §2) found this unimplemented.
Tracing the code: `proxy_handler` (`crates/broker/src/proxy.rs:489-754`)
extracts the request body as `axum::body::Bytes` before any handler code
runs, which discards the `OnUpgrade` handle `hyper::upgrade::on` needs.
Headers pass through unstripped, but `reqwest` (what `proxy_handler` dials
upstream with) has no client-side upgrade API — a `101 Switching Protocols`
reply either breaks inside `reqwest` or is relayed to the workload as an
ordinary response with no actually-hijacked connection underneath it. There
is no code path that produces the spec's promised behavior. The one existing
byte-pipe mechanism, the CONNECT tunnel (`crates/broker/src/connect.rs`), is
uncredentialled by design (spec §5.5's `credential_mode: local` exception)
and matched by exact CONNECT authority, not by catalog path — the wrong
shape for a credentialled, path-routed WS entry.

## 2. Decisions

| # | Decision | Why |
|---|---|---|
| W1 | A third parallel branch in `BrokerService::call` (`crates/broker/src/lib.rs`), alongside the existing CONNECT branch, taken before axum's `Router`/extractor stack ever sees the request. It authenticates, resolves the destination, stamps the credential, dials upstream over `hyper::client::conn::http1`, and on `101` upgrades both sides and runs a byte copy. | Matches §5.1's "stamped at the handshake, then a byte pipe" literally. Mirrors the existing CONNECT branch. Needs no new crates (`reqwest` has no client-side upgrade API). |
| W2 | Websocket eligibility is an explicit per-entry opt-in: `websocket: bool` on a catalog entry, `#[serde(default)] = false`. | Fail closed by construction (the M2d part 3 precedent). A byte pipe has different limits and lifetime than a request; a client-supplied header must not silently change which limits apply to an entry the operator never opted in. |
| W3 | Only `Host` entries may opt in. `Range` and `Tunnel` entries refuse an upgrade with an opaque 4xx and an audit line. | Range is CIDR-scoped egress to arbitrary IPs; Tunnel is already a byte pipe. Extend later if a consumer needs it. |
| W4 | No maximum pipe lifetime. Idle timeout and a per-entry concurrency cap still apply. Recorded as accepted risk (R92): the token is checked once, at the handshake, and a pipe outlives its token's later expiry or revocation. | Matches the Tunnel T8 precedent (`docs/specs/2026-09-24-v2-m2e-tunnel.md`) and PROJECT-STATE risks 58/59. A long-lived realtime/gateway socket is exactly what this feature exists for. |
| W5 | Only `CredentialPosition::Header` (or an equivalent query-position, if the catalog gains one later) may pair with `websocket: true`. An entry combining `websocket: true` with `position: body` or `position: basic` is rejected at catalog load. | A WS handshake is a bodyless GET; `Body`/`Basic` stamp into a form body that doesn't exist on this path. Fail at config time, not confusingly at request time. |
| W6 | A non-`101` upstream reply is relayed to the workload as an ordinary response (status, headers, body), with the same response header filtering as `proxy_handler`. | Matches `proxy_handler`'s existing semantics. The workload sees the upstream's real refusal; the credential is never echoed back (it is only ever a request header). |
| W7 | `Upgrade`, `Connection: upgrade`, and `Sec-WebSocket-*` (Key, Version, Protocol, Extensions) pass through unmodified in both directions. The token header, `Authorization`, and `Host` are stripped/replaced the same way `proxy_handler` does. The broker never inspects frames; WS extensions/compression are the endpoints' business. | This is what "byte pipe" means. |
| W8 | Both `ws` and `wss` are supported, following the entry's existing `UpstreamScheme` (`Http`/`Https`) — no new enum variant. | Symmetric with ordinary Host entries; no extra code path. |
| W9 | Two audit events per pipe — open and close — reusing `connect.rs`'s `audit_tunnel`/`audit_tunnel_close` shape (promoted to `pub(crate)`). Bytes and duration go on the close event. A non-`101` relay gets one `"relayed"` event, not the two-event shape (no pipe was opened). | Matches the existing Tunnel audit shape; a long-lived pipe with no close-time line would be a real audit gap. |
| W10 | A separate `ws_concurrency: Arc<connect::TunnelConcurrency>` field on `AppState`, independent of `tunnel_concurrency`. | Catalog entry ids are not proven unique across `Destination` kinds; two independent counter maps avoid any cross-kind collision ambiguity for free. |
| W11 | Tests at all three levels, each refusal with a positive control (see §3). | Project convention. |
| W12 | Docs: an "Amended 2026-09-30" note on arch §5.1, PROJECT-STATE accepted risks, catalog docs for the new field. | Constraints. |
| W13 | The outbound `Host` header and the TLS `ServerName` are rebuilt from the catalog entry's configured upstream hostname — never from the workload's request, never from the dialed IP. `Host` is `host[:port]`, dropping the default port for the entry's scheme. Certificates are verified against that hostname (not the dialed IP). The broker dials exactly the address `resolve_and_check` already approved; it never re-resolves (closes a DNS-rebinding gap a second resolve would open). | A name-based, publicly-CA-signed `wss://` upstream (the actual target this feature exists for — a realtime LLM endpoint) is otherwise either unreachable (no `Host` header) or has its certificate validated against the wrong name (the dialed IP). This is new code: unlike the byte-opaque Tunnel (T9), the WS branch originates its own TLS and constructs its own HTTP/1.1 request line. |
| W14 | The new branch is taken only for a well-formed handshake: `GET`, `Upgrade: websocket` (case-insensitive), `Connection` containing `upgrade`, `Sec-WebSocket-Version: 13`, and a `Sec-WebSocket-Key` present. A request that takes this branch but carries `Content-Length > 0` or any `Transfer-Encoding` is refused with `400` before dialing. Anything that doesn't satisfy this gate falls through to `proxy_handler` unchanged (see W15). | Keeps the handshake bodyless by construction. The branch runs ahead of `router.oneshot`, so it never gets axum's `DefaultBodyLimit` for free — this gate is what stands in for it. A spoofed header pair on a non-GET or non-WS-shaped request gets no new path. |
| W15 | `proxy_handler` is hardened independently of the new branch: it strips the RFC 9110 §7.6.1 hop-by-hop request headers (`Connection`, every header `Connection` names, `Upgrade`, `Keep-Alive`, `Proxy-Connection`, `TE`, `Trailer`, `Transfer-Encoding`) plus `Sec-WebSocket-*`, on both the request and the response. If the upstream still replies `101`, `proxy_handler` turns it into an opaque `502` with an audit line — a `101` is never relayed through this path. | Without this, W2's opt-in gate only governs the *new* branch; a request that fails W14's gate (wrong method, old WS version, no key) still reaches `proxy_handler` unstripped, and a lenient upstream replying `101` there produces an uncontrolled, uncredentialled byte pipe on **any** Host entry, including one with `websocket: false`. This closes a pre-existing latent defect (never triggered in production, since no upstream today replies 101), not just a new-code risk. |
| W16 | Production's WS-dialer `rustls::ClientConfig` is built once, from the identical root set `reqwest`'s `rustls-tls` feature already uses: `webpki-roots` (confirmed against `Cargo.lock`/`reqwest`'s own `Cargo.toml`: broker's `reqwest` dependency requests `rustls-tls` with `default-features = false`, which resolves to `rustls-tls-webpki-roots`, not native-roots). No env var, file, CLI flag, or catalog field can change it. A cargo feature `test-support` (off by default, not activated by any production build) exposes one constructor taking a caller-supplied `rustls::ClientConfig`/root store, reachable only through a self `[dev-dependencies]` edge (`kubeclaw-broker = { path = ".", features = ["test-support"] }`) — safe under the workspace's `resolver = "2"` (dev-dependency-only feature activation does not leak into a normal build of the same package in the same invocation). `crates/broker/Dockerfile` builds `cargo build --release -p kubeclaw-broker` with no `--features` flag; an install-render/e2e-compile-time guard asserts this stays true. | Real certificate validation, hostname checked, is testable (closing round 2's finding that no such hook existed) without adding a production trust-store knob — honoring `catalog.rs:130-142`'s existing "no custom CA trust in the production client" ruling rather than reopening it. |
| W17 | No new header-size cap. Bounded by the broker listener's existing hyper 1.11 HTTP/1 defaults, which already govern every request the broker accepts (CONNECT and `proxy_handler` included): `DEFAULT_MAX_HEADERS = 100` headers per request (`hyper::proto::h1::role::DEFAULT_MAX_HEADERS`), `DEFAULT_MAX_BUFFER_SIZE = 8192 + 4096*100 = 417792` bytes (~408 KiB) as the whole-request read-buffer ceiling before hyper closes the connection (`hyper::proto::h1::io::DEFAULT_MAX_BUFFER_SIZE`); hyper 1.11 has no `h1_max_header_size` support yet (unimplemented, confirmed against the vendored source). Neither `axum::serve` nor this broker's listener construction overrides either default. | A WS handshake is no worse, header-size-wise, than any other request the broker already accepts. Verified against the vendored hyper 1.11.1 source, not assumed. |

### Assembled design

`BrokerService::call` gains a third branch, taken when `websocket::is_websocket_upgrade(&req)` is true (W14). Before any body extraction it runs the same steps as `proxy_handler`, via shared helpers rather than copies: token verification, catalog routing to a `Host` entry, the I10 literal-IP deny-list and resolve-and-check (`connect::resolve_and_check`, promoted `pub(crate)`). The upgrade is refused (opaque `403` + audit line) unless the routed entry is a `Host` destination with `websocket: true` (W2/W3). Otherwise the broker:

1. stamps the credential header onto the handshake (`proxy::stamp_credential`, reused);
2. dials the IP `resolve_and_check` approved, wrapping it in TLS for `https`/`wss` entries with `Host`/SNI rebuilt from the entry's configured hostname and certificate validation against that hostname (W13, W16);
3. sends the handshake over `hyper::client::conn::http1` with upgrades enabled.

On a `101` reply: returns `101` to the workload with the upstream's `Sec-WebSocket-Accept`/protocol/extension headers, upgrades both sides via `hyper::upgrade::on`, runs `connect::copy_with_idle_timeout` (reused) under the per-entry `ws_concurrency` cap (W10), and writes an open audit line at `101` and a close line with bytes/duration (W9). A non-`101` reply is relayed as an ordinary response (W6). Every error is opaque to the workload (`proxy::opaque_error`, reused). `proxy_handler` is independently hardened (W15) so the opt-in gate holds even for a request that never reaches the new branch.

## 3. Tests

Every refusal/negative test has a positive control in the same file proving the path isn't vacuously passing.

### Unit (`crates/broker/src/websocket.rs`, `crates/broker/src/proxy.rs`)

- `is_websocket_upgrade`: true for a well-formed handshake (`GET` + `Upgrade: websocket` + `Connection: upgrade` + `Sec-WebSocket-Version: 13` + `Sec-WebSocket-Key`); false for each individually-missing/wrong piece (wrong method, missing key, `Connection` without `upgrade`, wrong version) — one test per property, plus the positive control.
- `host_header_value`: drops the default port for `https`/443 and `http`/80; keeps a non-default port; both directions.
- `proxy.rs`'s new hop-by-hop-and-WS header-stripping set: given `Connection: x-custom`, `Upgrade: websocket`, `Sec-WebSocket-Key`, `X-Custom`, `Content-Type`, asserts the strip set contains the first four (by name) and not the last — proving both the fixed RFC 9110 list and the dynamically-`Connection`-named extra are covered.
- Catalog: `websocket: true` combined with `position: body`/`basic` is rejected by `Catalog::from_json` with a legible message naming the entry id (W5); a `websocket: true` + `position: header` entry parses (positive control). `websocket: true` on a `Range`/`Tunnel`-shaped entry is rejected by schema validation (the field doesn't exist in those `oneOf` branches) — asserted via `Catalog::from_json`'s existing fallback-error path.

### Integration (`crates/broker/tests/proxy.rs`, `crates/broker/tests/websocket_dial.rs`, `crates/broker/tests/websocket.rs`)

- **`proxy_handler` hardening (W15):** a fake upstream that replies `101` to any request carrying `Upgrade: websocket` gets its `101` turned into an opaque `502` with an audit line, for a `Host` entry with no `websocket` opt-in. Positive control: an ordinary request to the same entry is unaffected (still `200`, still streams).
- **TLS dialer (W13/W16):** a real TLS upstream signed by a throwaway test CA, for hostname `ws.upstream.test`, resolved to `127.0.0.1` via `connect::FixedResolver`. `websocket::dial_upstream` (exercised directly, not through the full handler) trusts that CA only through the `test-support` feature's constructor, with certificate validation ON — asserts the upstream received both the correct SNI and the correct `Host` header. Negative: a certificate whose SAN doesn't match the configured hostname fails the handshake. Positive control: a matching hostname/cert pair succeeds.
- **Full WS path (W1/W2/W6/W7/W9/W10/W14):** a real broker (`BrokerService`, the production dispatch) in front of a WS-echo upstream (axum's `ws` feature, dev-only). A workload with a valid token gets `101`, exchanges frames end-to-end, and the upstream's hit counter/observed headers prove the broker's stamped credential arrived and the workload's own (forged or absent) credential did not. A non-opted-in entry (`websocket: false`/absent) is refused before the upstream is ever dialed (upstream hit-counter asserts zero hits) — positive control: the opted-in entry works. An invalid/missing token against a credentialled WS entry is denied before dialing. A `Range`/`Tunnel`-shaped destination never reaches the WS branch (caught at catalog load per W3/W5's unit tests, so no separate runtime test is needed here). Idle timeout tears the pipe down; active traffic within the idle window keeps it open (mirrors `connect.rs`'s own two tests, adapted to the full broker). A non-`101` upstream reply is relayed as an ordinary response, not treated as a denial.

### E2E (`e2e/tests/websocket.rs`)

- `reference/fake-llm` gains a `/ws-echo` route (axum's `ws` feature) that echoes the text it receives and records the headers it saw (same `last_headers`-style pattern `/debug/headers` already uses for `/v1/messages`).
- `e2e/manifests/broker-catalog-patch.yaml` gains a credentialled catalog entry, `websocket: true`, pointing at `fake-llm`'s `/ws-echo` route.
- A positive-path test mints a real capability token naming that entry, performs a real WS upgrade through the live broker Service, sends a message, and asserts the echo comes back — proving the byte pipe works end-to-end through the real NetworkPolicy/DNS/broker topology. It also asserts (via a second HTTP call to fake-llm's own debug endpoint, or an equivalent header-echo in the WS reply) that the upstream saw the broker-stamped credential and never saw the workload's own token header.
- A negative test: an unauthenticated/wrongly-scoped token is denied before the upstream is ever dialed.
- `e2e/tests/install_render.rs` gains a guard: `crates/broker/Dockerfile`'s build command never contains `--features` (W16) — with `crates/coordinator/Dockerfile` (which also path-depends on `kubeclaw-broker`) checked the same way as a second assertion in the same test, since it shares the identical flagless `cargo build --release -p <crate>` shape.
- The e2e crate does not gain a new dependency: the test client performs the WS handshake and one text-frame round-trip by hand over a `tokio::net::TcpStream` (mirroring `e2e/tests/irc.rs`'s existing hand-rolled-protocol style, not a new WS client crate) and does not itself verify `Sec-WebSocket-Accept` cryptographically — only that a `101` with a well-formed set of the expected headers arrived (the byte-for-byte header pass-through property is already pinned at the unit/integration levels above).

### Mutation checks

- Remove the `websocket: true` opt-in check in `websocket::handle` → the non-opted-in integration/e2e negative must fail.
- Remove W15's `101`→`502` rewrite in `proxy_handler` → the hardening integration test must fail.
- Skip the credential-stamping step in `websocket::handle` → the integration test asserting the upstream saw the stamped credential must fail.
- Make `host_header_value`/SNI use the dialed IP instead of the catalog hostname → the TLS dialer integration test's SNI/Host assertion must fail.

## 4. Accepted risks

- **R92.** The capability token is checked once, at the handshake. A pipe outlives its token's later expiry or revocation — mirrors the existing Tunnel risk (PROJECT-STATE risks 58/59) for the identical reason: there is no clean point to interleave a re-auth check into a raw, byte-opaque, bidirectional copy without moving toward frame-awareness (Option B, rejected in the design-input research).
- **R93.** Only `Host` entries may opt in; `Range` and `Tunnel` entries cannot carry a WS upgrade even if an operator wanted one. Narrower than the spec strictly requires; extend later if a consumer needs it.
- **R94.** No maximum pipe lifetime, only an idle timeout and a per-entry concurrency cap. A legitimate long-lived consumer (a realtime LLM session, a chat-gateway socket) is exactly what this feature exists for; an operator wanting a hard ceiling has none today.
- **R95.** The broker never inspects WS frames or extensions once the pipe is open — network-layer opaque egress, the same class of risk as the Tunnel (PROJECT-STATE risk covering T9), sized on its own terms: the bound is the destination allow-list, the idle timeout, and the concurrency cap, not content inspection.
- **R96.** Handshake header size/count is bounded only by the broker listener's existing, shared hyper 1.11 HTTP/1 defaults (100 headers, ~408 KiB read buffer — W17), not a WS-specific cap. No worse than any other request the broker already accepts, but not independently tunable either.

## 5. Docs

- Architecture spec §5.1: an "Amended 2026-09-30" note after the WebSocket sentence, pointing at this spec and summarizing W1–W17's scope (Host-only, explicit opt-in, no max lifetime, header-only credential position).
- `docs/PROJECT-STATE.md`: a new "From the broker WebSocket milestone" risks section (R92–R96 above, renumbered to continue from whatever D4/D5 land at by merge time), a status-row update, and current test-count numbers once run.
- Catalog docs (wherever `credential_ref`/`position`/`scheme` are documented for operators — `crates/broker/src/catalog.rs`'s own module/struct doc comments, and any standalone catalog-format doc under `docs/`): the new `websocket: bool` field, its Host-only/header-position-only restrictions, and a worked example entry.

## 6. Implementation deltas

Rulings and fix-round changes, made during Tasks 1–5, that deviate from
the design text above (§2's decision table and assembled design). Recorded
here rather than silently left as an unexplained diff between spec and code.

- **Runtime Host re-check (defense in depth alongside W3).** The design
  table treats Host-only as a schema-level gate. The shipped
  `websocket::handle` additionally re-checks `entry.destination` at
  request time and refuses (opaque `403`) if it is not `Destination::Host`
  — a `Catalog` constructed directly in Rust, bypassing
  `Catalog::from_json`'s schema validation, could otherwise carry
  `websocket: true` on a non-Host entry in memory. Belt-and-suspenders,
  not a change to the Host-only policy itself.
- **`101` response headers relayed via a 5-header allow-list, not
  "unmodified."** W7 says the `Sec-WebSocket-*` set (and `Upgrade`/
  `Connection`) "pass through unmodified in both directions." The request
  leg does exactly that. The response leg, on a `101`, instead relays
  only an explicit allow-list of five headers (`Upgrade`, `Connection`,
  `Sec-WebSocket-Accept`, `Sec-WebSocket-Protocol`,
  `Sec-WebSocket-Extensions`) rather than the upstream's full header set —
  a quality-review finding: an upstream's `101` reply could carry a
  `Set-Cookie` or other header never intended to reach the workload, and
  W6/W7 together only ever promised the handshake-confirmation fields
  themselves, not "whatever else the upstream happened to send."
- **Resolve policy: exempt parameter, and stricter-than-HTTP on a mixed
  DNS answer.** Not present in the original design table at all — added
  in a Task 5 spec-review fix round after the e2e review found the WS
  path (as first implemented) would deny any `.svc.cluster.local` target,
  unlike the identical entry's ordinary HTTP traffic. `connect::
  resolve_and_check` gained an `exempt: bool` parameter; `websocket::
  handle` passes `dns_filter::is_cluster_local_exempt(host)`, matching the
  HTTP path's exemption. The two paths still diverge on one edge case:
  `resolve_and_check` refuses the whole resolution if any address in a
  mixed DNS answer is denied or non-IPv4, where `dns_filter::
  FilteringResolver` (the HTTP path) keeps the surviving addresses. Both
  are fail-closed; the WS path is simply the stricter of the two here.
- **Test-only dial access via a `test_support` wrapper module, not a
  public `dial_upstream`.** A spec-review finding (Task 3) flagged that a
  plain `pub fn dial_upstream` accepting an arbitrary `rustls::
  ClientConfig` would let any dependent crate bypass certificate
  validation, regardless of `test-support`. Fixed by keeping
  `websocket::dial_upstream` `pub(crate)` and adding a `#[cfg(feature =
  "test-support")] pub mod test_support` wrapper (return-type-erased to
  `impl AsyncRead + AsyncWrite`) as the only cross-crate entry point,
  reachable only via this crate's own `[dev-dependencies]` self-edge.
  `client_config_with_roots` is gated the same way, for the same reason.
