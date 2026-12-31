# conformance/egress

The egress contract of `docs/specs/2026-12-19-v2-envoy-egress.md` section 4 as named, plane-agnostic cases. A case
talks HTTP/1.1 and raw CONNECT to `PlaneHandle.workload` against harness-owned upstreams on this host's non-loopback
IPv4 address, and observes the plane only through `Observe` (audit lines, egress events, metrics text, log text). Each
plane (today only the in-process Rust broker, `RustPlane`) runs every case; `AcceptAllPlane` is a deliberately broken
stub that must fail them.

N1 characterizes: where today's behaviour differs from the spec, a separate `<area>_today_<what>` case pins today's and
tags the assertion `SPEC-DELTA`; the rest of the cases assert only spec-true behaviour (see "Today cases").

## Run

    CARGO_INCREMENTAL=0 cargo test -j 2 -p kubeclaw-conformance-egress

Needs one outbound-routable non-loopback IPv4 interface. Tests hold `plane::serial()` because the broker's metrics and
log sinks are process-global.

## Case areas

| Area | Module | What it pins |
|---|---|---|
| `Path` | `cases/path.rs` | the `/<entry>/<tail>` form on static and range entries: stamping positions, deny-list, redirects, 101, unreachable upstream |
| `Public` | `cases/public.rs` | `/<entry>/<host>:<port>/..`: admitted hosts, TLS per name, address policy, no plaintext fallback |
| `Dynamic` | `cases/dynamic.rs` | `/s/<uuid>`: per-user services, stamping, prefix, coded errors |
| `Connect` | `cases/connect.rs` | CONNECT for tunnel, public and tcp entries: credentials, 407, caps, idle timeout |
| `WebSocket` | `cases/websocket.rs` | upgrades: stamping, 101 header allow-list, refusals, cap, idle |
| `Errors` | `cases/errors.rs` | statuses and bodies of every refusal, token reading, body and head limits, hop-by-hop |
| `Headers` | `cases/headers.rs` | request-target forms, the exact upstream header set, internal-looking client headers, strips |
| `Observability` | `cases/observe.rs` | audit line formats, egress events, metric deltas, no secret or token in any log, event or audit line |
| `Scope` | `cases/scope.rs` | the task target scope and catalog request rules on every route (static, range, public path, dynamic, WebSocket, public and tcp CONNECT, tunnel): `out_of_scope` and `path_not_allowed` with the fixed bodies, the audit-line tail (`scope_root=`, `layer= method= rule=`), no path or query in any line, the hygiene refusals, method-override header removal |
| `Errors` (codec) | `cases/codec.rs` | what the HTTP codec answers for malformed or odd request bytes before any handler (`errors_codec_*`) |
| `Envoy` | `cases/envoy.rs` | Envoy-only (`Scope::Only(&["envoy"])`): client routing headers ignored, SAN per name, resolver before dial, stats listener, no stamped credential in logs or the access-log wire, Envoy's codec answers pinned |

Client `x-envoy-*`, `x-kubeclaw-cluster`, `x-kubeclaw-slot` and `Connection`-nominated request headers are stripped on
every route (R10); other `x-kubeclaw-*` headers (such as `x-kubeclaw-delegation`) and `x-request-id` are forwarded on
BOTH planes (the Envoy HCM has `generate_request_id: false` and `preserve_external_request_id: true`; the slot is minted
by the decision service, so a client-chosen request id is harmless).

Measured constants live in `contract.rs` (`REQUEST_HEAD_LIMIT_BYTES`, the limits and timeouts, checked against the
broker by a unit test) and `cases/headers.rs` (`EXPECTED_STATIC_UPSTREAM_HEADERS`). `grep -rn SPEC-DELTA` lists every
place where today's behaviour differs from the spec; each sits in a `_today_` case.

## CI

The Rust-plane suite runs inside `scripts/ci.sh test-core` (it is a workspace member). The `conformance-envoy` job
(`scripts/ci.sh conformance-envoy`, needs docker and the pre-pulled `envoyproxy/envoy:distroless-v1.40.2`) runs the same
cases against the Envoy plane (`planes/envoy.rs`, tests `tests/envoy_plane.rs`, all `#[ignore]`): the decision service
runs in the test process, Envoy in a `kc-n3-*` container on free loopback ports, and the plane is ready only when Envoy
`/ready` is 200 and the gRPC port accepts. A missing docker fails the job, it never skips. The job runs the ten
`envoy_plane_*` area tests (the nine areas and `Envoy`), `tests/envoy_carries.rs` (the synthesized trust anchors of an
ECDSA and an RSA CA, the control route's access-log entry, Envoy's own 413, a handshake with a body) and the Envoy
acceptance and config-lint tests of the broker crate.

The Envoy plane differs from the Rust plane in when it knows things: the access log reaches the decision service after
the client has its response, so `EnvoyObs::metrics()` waits (bounded) until two samples 10 ms apart agree, and a start
sends one `GET /healthz` so the access-log stream is open before a case's first request ends. Envoy's own local replies
(a codec refusal, the 413 of the body cap, a CONNECT refusal) are shaped by `local_reply_config` and the response Lua
filter of `crates/broker/envoy/envoy.yaml` to carry the Rust plane's status and body.

## Add a case

1. Write `fn name(plane: &dyn DataPlane) -> BoxFuture<'_, ()>` in the area's module under `src/cases/`.
2. Build entries with ids suffixed by `slug(name)` (the sinks are shared), start the plane with `Fixtures`, assert on the
   wire and on `Observe`; a case panics (`assert!`) on failure.
3. Register it in that module's `cases()`.
4. Give it a positive control, and check the stub run fails it.

## Implement a plane

- `DataPlane::start(&self, Fixtures)` takes plain data (entries, secrets, resolver, CA PEM, service policy, ranges,
  idle timeout, keyring); `&self` so a plane may keep long-lived state and swap decisions per case.
- `PlaneHandle.workload` is just the listener's `SocketAddr`; upstreams are reachable from a host-network container.
- `Observe` is read through process globals (Rust) or recorded decision/ALS/stdout (Envoy); `log_text()` is where a
  plane adds its own output.
- `Fixtures.idle_timeout` is honoured by the plane.
- Plane-specific behaviour uses `Scope::Only(&["rust"])` or the allow-list, never an edit of a shared case.
- The Rust plane listens on 127.0.0.1; an Envoy plane must reach the harness upstreams at `local_ip()` (default route
  needed, host networking shares it).

## Plane obligations

What any plane (N3 Envoy) must honour without editing a case:

- **`Fixtures` is live state.** Cases keep the `Arc`s (`fx.resolver`, `fx.secrets`) and mutate them after `start`
  (`resolver.set`, `secrets.set_unavailable`, `secrets.put_*`), then assert on counters (`resolver.lookups(..)`,
  `secrets.reads()`). The plane's decision path must read DNS and secrets through those same `Arc`s on every request:
  no caching across requests, and the decision service (not Envoy's own DNS) does the lookup, or `lookups >= 1`
  fails. `secrets.reads() == 0` on refusals pins the order: owner check and path check before any secret read on the
  dynamic route.
- **CONNECT refusals carry empty bodies** (no body or `content-length: 0`); configure local replies accordingly.
- **Event `dest` values are pinned**, including for `invalid_token`, `no_credential` and `not_admitted` (they carry the
  allowed entry's `host:port`).
- **`Observe::metrics`** must expose the broker's text series `kubeclaw_broker_requests_total{entry,outcome}`,
  `kubeclaw_broker_token_rejections_total{reason}`, `kubeclaw_broker_dns_denied_total` and
  `kubeclaw_broker_tunnels_active`; **`audit_lines`** must keep the `kubeclaw-broker: audit ` and
  `kubeclaw-broker: tunnel_audit ` prefixes and field formats.
- **Response framing**: an upstream's `content-length` is relayed and frames the body (`path_response_headers_stripped`);
  a reply without one is chunked. A 204 never carries one, whatever the upstream sent (`path_204_reply_carries_no_content_length`;
  Envoy's HTTP/1 codec drops it, the Rust plane does not relay it).
- **Concurrent start:** `entry_ids_isolate_parallel_cases` starts two planes at once; `start` must support that.
- **One test binary per plane.** `EVENTS` and `LOG_LINES` are process-global and keyed by entry id, so each plane's
  tests live in their own `tests/*.rs`.

## Today cases

Cases named `<area>_today_<what>` (registered in `cases::TODAY_CASES`, checked by `tests/allowlist.rs`) each pin one
assertion where today's Rust behaviour differs from the spec (`SPEC-DELTA`). For each, N3 decides: match it, or add one
allow-list line with a reason. The cases:

- `websocket_today_101_carries_date`
- `websocket_today_cluster_local_loopback_dialled`
- `observe_today_public_dns_denied_not_counted`
- `dynamic_today_without_policy_403_not_404`
- `headers_today_dot_segment_removed`
- `headers_today_static_proxy_authorization_forwarded`
- `headers_today_dynamic_proxy_authorization_forwarded`
- `headers_today_verify_unknown_entry_401`

## Allow-list

`allowlist::DIVERGENCES` entries name a plane, a case and a non-empty reason. The case is skipped for that plane and
listed in the report. The list for `rust` stays empty. Entries naming an unknown plane or case fail a test. Every line
says in its reason whether the spec 6.3 allow-list (or a controller ruling) approved it or it is a NEW-DIVERGENCE that
needs review. The list for `envoy` as it stands:

| Case | Why Envoy differs |
|---|---|
| `path_body_form_stamped`, `path_basic_stamped`, `path_json_body_stamped`, `dynamic_body_positions_stamped` | body credential positions: ext_authz never sees the body, so the request is refused 403 `unsupported_position` (spec 6.3, D4; pre-approved); the refusal itself (control, 403 body, audit line, event, untouched upstream) is pinned on the real Envoy by the Envoy-only `envoy_unsupported_positions_are_refused_untouched`. The dynamic header, basic and query positions run on both planes in `dynamic_positions_stamped` |
| `error_request_header_limit_recorded` | `max_request_headers_kb: 496` measures 507 828 bytes on Envoy against the contract's 507 904 (pre-approved ruling: fail closed; the Rust plane of the harness enforces the 507 904 itself because hyper's own limit varies with how the bytes are read, while the shipped Rust server refuses a head over 64 KiB with `431`, covered by a test in the broker crate) |
| `path_upstream_101_with_bare_websocket_upgrade_becomes_502` | a non-handshake `Upgrade: websocket` cannot be refused before ext_authz; its upstream 101 is answered 502 only when the upstream stream ends (NEW-DIVERGENCE) |
| `errors_codec_laxity_differences` | Envoy's codec reads missing/odd `Host`, `content-length` with `chunked`, `HTTP/2.0` (served as 1.0), double spaces, broken chunks and asterisk-form differently from hyper; pinned by `envoy_codec_answers_are_pinned` (NEW-DIVERGENCE) |
| `websocket_handshake_chunked_body_is_refused` | the codec hides `transfer-encoding: chunked` from ext_authz and ext_authz does not buffer an upgrade's body (NEW-DIVERGENCE) |
| `envoy_query_stamped_value_absent_from_access_log_wire` | Envoy puts the request path as it ends (the query-stamped one) into the access-log entry it sends to the decision service on loopback; no setting omits it (NEW-DIVERGENCE) |

Known limit: an upstream 101 to a request that is not a WebSocket handshake is answered 502 on both planes, but on Envoy the 502 arrives when the upstream stream ends (Lua cannot answer from the response flow), so an upstream that answers 101 and keeps the socket open delays it up to the 300 s HCM stream idle timeout (Rust: at once). A request with an `Upgrade` Envoy has no type for (`foo`) is refused 403 by Envoy itself (no dial) and mapped to the same 502 body. A bare `Upgrade: websocket` (no key or version) must be let through to ext_authz, so its upstream 101 is the delayed case above (allow-listed: `path_upstream_101_with_bare_websocket_upgrade_becomes_502`).

The multi-address fallback has no line and no case: Envoy dials the single address the decision picked (ORIGINAL_DST), so a name with several A records whose first address is dead works on the Rust plane and answers 502 on Envoy. Spec section 6.3 records it as a documented divergence (allow-list entry 2) and the N1 suite has no case for it. The 503 `overloaded` and the cap-restart cases are Envoy-only cases (`Scope::Only`) and need no allow-list line.
