# conformance/egress

The egress contract of `docs/specs/2026-12-19-v2-envoy-egress.md` section 4 as named, plane-agnostic cases. A case
talks HTTP/1.1 and raw CONNECT to `PlaneHandle.workload` against harness-owned upstreams on this host's non-loopback
IPv4 address, and observes the plane only through `Observe` (audit lines, egress events, metrics text, log text). Each
plane (today only the in-process Rust broker, `RustPlane`) runs every case; `AcceptAllPlane` is a deliberately broken
stub that must fail them.

N1 characterizes: where today's behaviour differs from the spec the case pins today's and tags the line `SPEC-DELTA`.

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

Measured constants live in `contract.rs` (`REQUEST_HEAD_LIMIT_BYTES`, the limits and timeouts, checked against the
broker by a unit test) and `cases/headers.rs` (`EXPECTED_STATIC_UPSTREAM_HEADERS`). `grep -rn SPEC-DELTA` lists every
place where today's behaviour differs from the spec; the case pins today's.

## CI

The Rust-plane suite runs inside `scripts/ci.sh test-core` (it is a workspace member). N3 adds a `conformance-envoy` job
to `scripts/ci.sh` that runs the same cases against the Envoy plane; N1 adds no job.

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

## Allow-list

`allowlist::DIVERGENCES` entries name a plane, a case and a non-empty reason. The case is skipped for that plane and
listed in the report. The list for `rust` stays empty. Entries naming an unknown plane or case fail a test.
