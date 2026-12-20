# V2 Envoy egress data plane (option B)

Status: design, 2026-12-19. Nothing here is built. Written against `main` 3fbe0058 (branch `programme/envoy-egress`). Code was read, not run, except the Envoy spike (section 5.1), which ran Envoy `distroless-v1.40.2` against a tonic decision service. Paths are relative to `crates/broker/src/` unless they start with `crates/`, `deploy/`, `docs/`, `conformance/`, `charts/` or `e2e/`. Decision ids: `D` = first design round, `R` = round-2 review resolutions, `M` = round-3 minors, `U` = user-facing summary rule. Where a later table changed an earlier decision, only the final decision is stated here.

**User request (verbatim, "B" as agreed in the exchange before it, "B sounds good"):** "Deliver B using auto-develop". B:

> Split the decision service from the data plane. Extract `authorize` (token, catalog, destination policy, secret lookup) as a library and a gRPC service that speaks Envoy's ext_authz protocol. The Rust broker becomes the default proxy that calls it in-process, and Envoy is a second proxy that calls it over gRPC. The conformance suite is required for both, and the KubeClaw-specific logic still lives in one place.

Also asked: standalone Envoy (no mesh) on the existing Cilium setup, as an optional kustomize component or chart option; keep the caller token by default; keep credential stamping at the proxy; "consider" a network-trusted entry kind for tool Jobs to secretless destinations (Cilium toFQDNs). Earlier answers: "destination checking must be decided explicitly before writing any Envoy config"; "keep the mesh optional"; "keep enforcement in policy objects KubeClaw ships"; "use the existing Cilium e2e clusters".

## 1. Intent and why

Operators who already run Envoy want the egress data plane to be Envoy, with its connection handling, observability and operational tooling, without giving up KubeClaw's per-request policy. The 2026-10-25 https-proxy spec (section 1) compared Envoy, Squid, Smokescreen and Istio against extending the broker and chose the broker, because the policy (tokens, catalog, SSRF, audit) is about 83 % of the broker's code and would be rewritten under any other option. That finding stands and this spec does not reverse it. Option B keeps the policy in Rust, in one module, and swaps only the pipe: the broker decides (token, catalog entry, destination policy, secret lookup, stamping instructions, one dial address), and Envoy moves bytes to exactly the address the decision names. Nothing is rewritten as Envoy config: the Envoy configuration is static and catalog-independent (D11). The Rust plane stays the default and the reference; the Envoy plane is selected per install (D10) and proven equivalent by one conformance suite that both planes must pass (D14). Where Envoy cannot be made equivalent, the difference is a named, reasoned allow-list entry (section 6.3) and, for the two that change what operators or users see, a ratification item (section 3).

## 2. Goals, non-goals, anti-goals

**Goals.**
- G1. One decision implementation (`decision/`, D13) used in-process by the Rust plane and over loopback gRPC by Envoy. Token, catalog, address policy, secret lookup and stamping exist once.
- G2. Envoy as a second data plane in the broker pod, selected by `KUBECLAW_BROKER_DATA_PLANE=envoy`, delivered as the kustomize component `deploy/components/envoy-egress` and the chart value `broker.dataPlane: rust|envoy` (D10).
- G3. The same client contract on both planes: modes, token headers, error statuses and bodies, limits, audit and egress events (section 4), except the allow-listed divergences.
- G4. A conformance suite (`conformance/egress`) required for both planes, in CI (D14).
- G5. No new network policy beyond what the Envoy plane itself needs (`envoy-stats-ingress`); workloads see the same Service, ports and pod labels.

**Non-goals.**
- NG1. A split Envoy Deployment (egress gateway) (D2): it would need mTLS on the authz channel and new policies; see R6 in section 3.1.
- NG2. A service mesh. Envoy is standalone; mTLS between workloads and the broker stays "the mesh's job" if the operator has one.
- NG3. HTTP/2 from clients (D20). The listener speaks HTTP/1.1 only, like the broker.
- NG4. IPv6. IPv4 only, like the broker.
- NG5. ext_proc body stamping (D4): body, basic and json_body positions are denied on the Envoy plane. A written follow-up, not built.
- NG6. The network-trusted entry kind (Cilium toFQDNs) (D19); section 8.
- NG7. Broker HA. The broker Deployment has `replicas: 1`; Envoy scales and rolls with it.
- NG8. Hot reload of catalog or keyring. Both are load-once on both planes.

**Anti-goals** (properties that must hold, each with a mechanism and a pinning test in section 7).
- AG1. Nothing a workload sends may choose the address Envoy dials.
- AG2. A secret never leaves the pod: not on the network, not in a log, not in access-log, stats or error output.
- AG3. Envoy never does DNS for a request. Names are resolved only by the decision service, with the existing resolvers and deny-lists.

## 3. Deviations and limits the user must ratify

These are the places where the delivered design differs from the request or from the Rust plane in a way the user sees. They are listed first so they can be accepted or rejected before cycle N3.

### 3.1 D2: Envoy runs in the broker pod, not as a separate Deployment (deviation from the request)

The request said "Envoy is a second proxy that calls it over gRPC" and "standalone". This spec reads "standalone" as "no mesh" and places Envoy as a second container in the broker pod, talking to the decision service over loopback.

Why: secrets returned by ext_authz (stamped credentials) never cross a network, so no mTLS is needed on the authz channel; workloads keep the same Service, pod labels and NetworkPolicies; the broker's existing egress policies already permit exactly what Envoy must dial; Envoy scales with the broker. A separate Deployment would add a new secret-bearing hop and new policies for no user benefit. Confidence: medium. Consequence: Envoy scales and rolls with the broker (replicas 1 today).

**If the user rejects same-pod placement (R6).** N1 and N2 are unaffected. N3 adds mTLS on the authz and access-log channel and a non-loopback bind for the gRPC service. N4 becomes a separate Deployment with its own Service, NetworkPolicies (workload to Envoy, Envoy to the internet with the private-range exclusions, Envoy to broker authz) and the coordinator's `KUBECLAW_BROKER_PROXY_URL` and catalog `base_url_envs` repointed. D24 (loopback bind) and the pod port plan (R1, section 5.9) are replaced.

### 3.2 D4: body credential positions are denied on the Envoy plane (limit)

Entries whose credential position needs the request body (`body`, `basic` with the username read from the form body, `json_body`) cannot be stamped by ext_authz header and query mutation. In Envoy mode:
- At startup the broker logs one WARN per such catalog entry (the catalog is fixed at start, so each is listed exactly once). It does not refuse to start: a crash would let one entry take down all egress.
- Every request to such an entry is denied with 403, body `credential position not supported by this data plane`, audit/egress Reason `unsupported_position` (new, additive; see 5.12 and N4).
- The conformance allow-list names the three positions as the only functional divergence of this kind. ext_proc support is a written follow-up (section 8).

Confidence: medium. The e2e catalog (`e2e/manifests/broker-catalog-patch.yaml`, conduit) has body-position entries; under the Envoy e2e profile the tests that use them expect the 403 (R5), and at least one header-position stamping test must run green (M9).

### 3.3 Smaller divergences (U1)

1. **Single-address dial (D5, R7).** Envoy dials the first checked address only. The static HTTP path loses reqwest's try-next-address fallback on the Envoy plane. The Rust plane keeps it.
2. **Cap fail-open after a broker-only restart, about 3 s (R2, M7).** If only the broker container restarts, per-principal tunnel and WebSocket caps under-count until the access-log refresh re-adopts open streams: about 3 s (2 s flush interval plus about 1 s access-log batching). Envoy-container death releases that stream's slots (its tunnels died with it).
3. **503 `overloaded` shedding under memory pressure (D16).** The Envoy buffer filter holds up to 8 MiB per request in memory. Under heap pressure Envoy sheds new requests with 503 `overloaded` instead of being OOM-killed. The Rust plane has no equivalent (it also buffers request bodies up to 8 MiB, but has no shed threshold).

Items 1 to 3 and the body positions are the complete divergence allow-list (section 6.3), plus anything N3 finds that cannot be configured away (R4 item 5), which is added with a reason and reviewed.

## 4. Today (broker contract inventory)

Source: the broker map of `crates/broker` at main 3fbe0058. This is the contract the conformance suite pins.

### 4.1 Process and listeners

| Item | Today |
|---|---|
| Binary | `bin/kubeclaw-broker.rs` `main()` |
| 8443 | `BrokerService` (`lib.rs:67-124`): CONNECT to `connect::handle`; GET WebSocket upgrade to `websocket::handle`; else the axum router (`proxy::build_router`, `proxy.rs:206`). CONNECT and WS are branched before axum because `hyper::upgrade::on` needs an unconsumed request. Plain HTTP/1, no TLS acceptor. |
| Router | `GET /keys`, `GET /keys.jwks` (verify-only keyring, unauthenticated), `GET /healthz`, `POST /verify/:entry_id` (coordinator only), fallback `proxy_handler` with an 8 MiB body limit (`proxy.rs:204-214`) |
| 8444 | internal router (`internal.rs:385`): `PUT/DELETE /internal/secrets`, single-use `secret-admin` token, 16 KiB cap; control plane, stays Rust, coordinator-only by NetworkPolicy |
| Metrics | `metrics.rs:278`, `GET /metrics` only, bound when `KUBECLAW_BROKER_METRICS_BIND` is set (component `metrics` uses 9005) |
| Config | all immutable after start: catalog, keyring (`KUBECLAW_KEYRING_PATH`, loaded once, no hot reload), service policy |
| Deploy | `deploy/base/broker.yaml`: Deployment `broker`, replicas 1, nonroot 65532, read-only rootfs, ports `http` 8443 and `internal` 8444, probes `GET /healthz:8443`; Service `broker` 8443 + 8444; `automountServiceAccountToken: false` |

### 4.2 Request modes

| Mode | Entry | Auth | Destination |
|---|---|---|---|
| Host path `/<id>/<path>` | `proxy_inner` (`proxy.rs:1044-1420`) | `x-kubeclaw-token`; token required iff `entry.auth_required()` (credential_ref set, or Range/Public/Tcp); passthrough Host entries need none (e.g. `kubeclaw-gateway`) | static `host:port` from the entry |
| Range `/<id>/<ipv4>:<port>/rest` | same | same | parsed from the path, CIDR and port checked (`catalog.rs:579`) |
| Public `/<id>/<dns-name>[:port]/<path>` | `public::handle` (`public.rs:82-205`) | same, after verify; no credential stamping | `public_admits` (host patterns, ports default 443); https hard-coded |
| Dynamic `/s/<uuid>[/rest]` | `dynamic::handle` (`dynamic.rs:793`) | token verified inside; `claims.svc` must contain the uuid; descriptor owner must equal `claims.pri` | descriptor host, port, path prefix; https |
| CONNECT tunnel entry | `connect::handle` (`connect.rs:603`) | `x-kubeclaw-token` only (Proxy-Authorization not read), `typ=tunnel`, creds name the entry | entry's exact `tunnel_host:port` |
| CONNECT public/tcp | `public_connect` (`connect.rs:807-933`) | `x-kubeclaw-token` first, else `Proxy-Authorization: Basic base64(user:token)` (user ignored; token after the first colon), `typ=broker` | candidates from Public and Tcp entries admitting the authority |
| WebSocket | `websocket::handle` (`websocket.rs:297`) | like a Host path; entry must have `websocket: true` | static host, address pinned |

Request leg: the body is fully buffered (limit 8 MiB); the response body streams. Redirects are never followed; 3xx and `Location` are relayed verbatim. Upstream 101 on a non-upgrade path becomes 502 `upstream request failed`.

### 4.3 Token

Raw JWT in header `x-kubeclaw-token` (`proto::TOKEN_HEADER`), not Bearer. Verification: `kid` required, EdDSA/Ed25519 only, zero leeway, `typ` must be `broker` (or `tunnel` for tunnel CONNECT); `svc.len() <= 16`; `svc_exp` clears `svc` once passed. Claims: `sub`, `workload`, `creds[]`, `exp`, `typ`, `pri`, `svc[]`, `svc_exp`, `tid`. Failures on path modes: absent 401 `missing capability token`; invalid 401 `invalid token`; entry not in `creds` 403 `credential not authorized`. Keyring file loaded once; rotation is a new Secret plus restart.

### 4.4 Credential positions

| Position | Effect | Needs body |
|---|---|---|
| bearer (`header`) | `Authorization: Bearer <secret>` | no |
| named header | raw secret in the named header | no |
| query | param set, caller pairs for it removed (`position.rs:47`) | no (URL rewrite) |
| body | form field, caller's dropped, Content-Length removed | yes |
| basic | `Authorization: Basic base64(<form field>:<secret>)` | yes |
| json_body | JSON field (`position.rs:162,174`) | yes |

Dynamic services use `ServicePosition` (`token.rs:102`): Bearer, Header, Basic (literal username), Body, Query, JsonBody; header names pass `header_name_allowed_for_auth` (`dynamic.rs:256-280`). Secrets come from `SecretStore` (async; file read per request, kubernetes and vault over the network; per-user values never cached; shared values cached 60 s, `KUBECLAW_SECRET_CACHE_SECONDS`).

### 4.5 Address policy (four variants)

| # | Where | Behaviour |
|---|---|---|
| 1 | Static Host/Range HTTP: `FilteringResolver` in reqwest (`dns_filter.rs:317-350`) | drops denied IPv4 and all IPv6, keeps survivors of a mixed answer; reqwest tries each; `.svc.cluster.local` exempt from the IPv4 deny list; IP-literal hosts pre-checked (`literal_host_denied`) |
| 2 | Public path and dynamic: `DynamicResolver` (`dynamic.rs:629-690`) | same filter plus the private-shared-space set, re-openable per entry by `allow_private_cidrs` |
| 3 | CONNECT tunnel and WS: `connect::resolve_and_check` (`connect.rs:485`) | any denied or non-IPv4 address fails the whole attempt; returns one pinned `SocketAddr` (WS exempts `.svc.cluster.local`) |
| 4 | CONNECT public/tcp: `pick_connect_dial` (`public.rs:321`) | per-candidate filter, first survivor pinned |

Deny list: `deny_list()` (`catalog.rs:803`): non-overridable networks, `KUBECLAW_INTERNAL_RANGES`, the API server address. Path traversal (`has_dotdot_segment`, single-percent-decoded) is a decision-layer check before the dial.

### 4.6 Limits

| Limit | Value |
|---|---|
| Request body | 8 MiB (8 388 608 accepted, +1 gives 413 `request too large`); internal 16 KiB |
| Concurrency | public/tcp CONNECT 32 per `<entry>\n<sub>` (`connect.rs:81`); tunnel 8 per entry (`connect.rs:79`); WebSocket 8 per entry (separate map) |
| Timeouts | public and dynamic clients: connect 10 s, read gap 60 s; public CONNECT dial 10 s; static HTTP, tunnel dial, WS dial: none; CONNECT/tunnel/WS pipe idle 300 s (no max lifetime) |
| Redirects | never followed |

### 4.7 Error contract

Path modes: 400 `path traversal is not allowed` / `request malformed` / `bad request body`; 401; 403 `credential not authorized` / `destination not allowed` / `service not authorized`; 404 `no catalog entry for this path`; 413 `request too large`; 424, 403, 503 coded JSON `{"error","code"}` on `/s/` (`secret_missing`, `binding_mismatch`, `secret_store_unavailable`, `destination_denied`); 503 `secret_store_unavailable` JSON on static; 500 `secret unavailable` / `upstream request failed`; 502 `upstream request failed` / `secret unavailable`. WS cap: 503 `too many open websocket pipes for this entry`. CONNECT refusals are empty-body statuses: 400, 401, 403, 404, 407 (+ `Proxy-Authenticate: Basic realm="kubeclaw"`), 502 dial failure, 503 cap. Response headers: hop-by-hop, `Content-Length` and `Transfer-Encoding` dropped; WS 101 copies back only `Upgrade`, `Connection`, `Sec-WebSocket-{Accept,Protocol,Extensions}`. Request headers always stripped: `Host`, `x-kubeclaw-token`, `Authorization`, hop-by-hop set, `Sec-WebSocket-*`, names in `Connection`; `Proxy-Authorization` on public. No `Via` or `X-Forwarded-*` added.

### 4.8 Audit, events, metrics

One audit line per request to stderr (`kubeclaw-broker: audit principal= workload= entry= dest= decision= reason=`; format pinned by tests; variants for public, tunnel/ws/public-connect with bytes and ms, dynamic). `egress_report` (`egress_report.rs`): `Reporter` with dedupe-and-count queues (attributed cap 1024, anonymous 256, batches of 100) and `Sink` trait; `HttpSink` posts to `KUBECLAW_EGRESS_REPORT_URL`. `Reason` has 12 values: `not_admitted, invalid_token, no_credential, deny_list, dns_failed, redirect_refused, cap_reached, dial_failed, upstream_error, tls_failed, not_ipv4, network_policy` (the last is coordinator/CNI only; `redirect_refused` is never emitted). Events are for denied and failed only. Dial, TLS and upstream failures and tunnel byte counts are emitted inline in the data plane today. Metrics families: `kubeclaw_broker_requests_total{entry,outcome}`, `kubeclaw_broker_tunnels_active`, `kubeclaw_broker_token_rejections_total{reason}`, `kubeclaw_broker_dns_denied_total`, `kubeclaw_broker_egress_events_dropped_total{kind}`.

### 4.9 Consumers

Workloads receive `base_url_envs` pointing at `broker.<ns>.svc.cluster.local:8443/<id>`; coordinator `KUBECLAW_BROKER_PROXY_URL` yields `HTTPS_PROXY=http://kubeclaw:$TOKEN@<host>:<port>`; capability pods and channels use tunnel CONNECT; the coordinator calls `/verify`, `/keys`. All of it addresses the Service by name and port 8443, which is why the Envoy plane must keep one workload port.

### 4.10 Tests today

`crates/broker/tests` spawn the real `BrokerService` (`connect::spawn_test_broker[_with]`, `connect.rs:935-990`) with an injectable `Resolver`. e2e: `egress.rs`, `egress_events.rs`, `egress_profiles.rs`, `egress_cni.rs`, `range_egress.rs`, `public_egress.rs`, `tcp_entries.rs`, `websocket.rs`, `tool_direct_egress.rs`. The only `conformance/` crates are `channel`, `capability`, `tool` (driver + reference + broken stub); there is none for the broker.

## 5. Design

### 5.1 Evidence: the spike

The spike ran Envoy `envoyproxy/envoy:distroless-v1.40.2` (`--network host`) against a tonic ext_authz and access-log server. Its findings (`FINDINGS.md`, kept with the planning notes; the working config is `envoy.yaml`) are cited below as "spike item N". Results this spec rests on:

| Spike item | Result |
|---|---|
| 1 | ext_authz OK sets `:path`/`:authority`, removes headers, sets query params (`decoder_header_mutation_rules: allow_all_routing, allow_envoy`; `clear_route_cache: true`; `append_action = OVERWRITE_IF_EXISTS_OR_ADD`). Setting `:path` replaces the whole path and query; the decision must put every query pair it wants kept into `:path` itself. |
| 2 | `cluster_header` routing to ORIGINAL_DST clusters with `use_http_header: true`; `x-envoy-original-dst-host` set by authz; TLS `auto_sni` + `auto_san_validation` follow the rewritten authority (SAN mismatch fails). Route-level header removal breaks routing; upstream-filter removal does not. |
| 3 | `local_reply_config` mapper on flag UF gives 502 `upstream request failed`, exact body. UH (no healthy upstream) is not mapped. |
| 4 | Denied 401/403/407 (+`Proxy-Authenticate`)/413 pass through with exact bodies. |
| 5 | CONNECT termination; ext_authz sees `proxy-authorization`; destination chosen by authz header; idle timeout works. |
| 6 | WebSocket works; the buffer filter must be disabled per route for upgrades. |
| 7 | Buffer filter `max_request_bytes: 8388608`: 8 388 000-byte POST ok, 8 388 609 gives 413. Exact boundary not probed (a conformance case, 6.4). |
| 8 | `http_grpc` access log to the same tonic server, structured response flags. |
| R2-1 | A `header_mutation` filter placed first removes client `x-kubeclaw-cluster` and `x-envoy-original-dst-host`. A `cluster_header` route with authz disabled is steerable (the initial route is resolved before the chain runs); fixed clusters for non-authz routes. |
| R2-2 | Upstream HTTP filters on each cluster (`header_mutation`, `upstream_codec`) remove internal headers without affecting routing, TLS, WS, CONNECT or the 502 mapping. |
| R2-3 | TLS pools are keyed by SNI/SAN: an `a.test` connection is never reused for `b.test` (observed with `--concurrency 1`). |
| R2-4 | CONNECT to a closed port gives 503 text (`flags=UF`); the UF to 502 mapper must be configured on the CONNECT path too. |
| R2-5 | Access log with `access_log_flush_interval: 2s`, `flush_log_on_tunnel_successfully_established: true`: entries at establishment, every 2 s with cumulative bytes, and at close. Killing Envoy mid-tunnel gives a stream error and no close entry. |
| R2-6 | Envoy runs with no `admin` block; admin on a unix socket works; a stats listener routing only exact `/stats/prometheus` to the admin cluster refuses everything else. |
| R2-7 | Default `http_grpc` config logs no request headers; the entry holds authority, rewritten path with query, ids, byte counts, code and flags. `additional_request_headers_to_log: [authorization]` would log the stamped secret and is forbidden. |

### 5.2 Decision module and `Verdict` (D13, R7)

New module `crates/broker/src/decision/`. Entry point `async fn decide(meta: RequestMeta, state: &DecisionState) -> Verdict`. `RequestMeta` carries method, authority, path-and-query, the request headers needed for the decision, the mode hint (path, CONNECT, WS), and the peer. It is async because secret lookup is (4.4). It contains token verification, catalog routing, traversal checks, destination resolution under the four address policies (4.5), cap bookkeeping, secret lookup and stamping instructions. It performs no network dial and no body I/O.

```text
Verdict::Allow {
    entry, principal (sub, workload, turn id), cap_ticket,
    dial: Vec<SocketAddr>,        // FULL list of checked addresses, in the order the Rust plane would try them
    scheme_class: Plain | Tls | Tcp, public: bool,   // selects the Envoy cluster (5.4)
    authority: String, path_and_query: String,       // after traversal check, public-form rewrite, dynamic prefix join
    set_headers, remove_headers, query_set,          // stamping and stripping, secrets inside
    slot: Slot { entry id, principal, turn id, cap kind },   // encoded into x-kubeclaw-slot (5.8)
}
Verdict::Deny { status, body (or empty for CONNECT), headers, reason: Reason }
```

- The Verdict carries every address that passed the policy, not one (R7). The first is what Envoy dials. The Rust plane dials through a pinned resolver (`PinnedResolver`) that returns exactly `Verdict.dial` and never re-resolves, which preserves reqwest's try-next-address fallback and the "dial what was checked" property of the CONNECT and WS paths. N2 is behaviour-preserving, proven by the N1 suite and the existing broker tests.
- Each of the four address policies keeps its own semantics inside the module (mixed-answer handling differs: variants 1, 2, 4 keep survivors; variant 3 fails whole). Unifying them is out of scope.
- Handlers (`proxy.rs`, `public.rs`, `dynamic.rs`, `connect.rs`, `websocket.rs`) call `decide` first and then only pipe. The ext_authz adapter maps the same `Verdict`.
- Body-position entries produce `Verdict::Allow` with a `needs_body` marker on the Rust plane (the Rust handlers stamp the buffered body as today). In Envoy mode the adapter converts that into the D4 deny (`unsupported_position`) before any secret is read.
- Token semantics are identical on Envoy (D25): same headers, same precedence (`x-kubeclaw-token`, then `Proxy-Authorization: Basic` on public/tcp CONNECT only; tunnel CONNECT ignores Proxy-Authorization), same `typ` rules, zero leeway. On Allow the response removes `x-kubeclaw-token`, `authorization` (before stamping), `proxy-authorization` and the hop-by-hop list exactly as the Rust plane does. The keyring is loaded at start; rotation is a restart.

### 5.3 The gRPC service (D3, D12, D24, D26, R9)

- tonic server in the broker binary, enabled only when `KUBECLAW_BROKER_DATA_PLANE=envoy`. Services: `envoy.service.auth.v3.Authorization`, `envoy.service.accesslog.v3.AccessLogService`, and `grpc.health.v1.Health` from `tonic-health` (R9; not part of the vendored closure).
- Bind: `127.0.0.1:18081` only. The broker refuses to start in Envoy mode if the configured authz bind address is not loopback (D24). The listener is never in the Service; secret-bearing responses never leave the pod.
- Also in Envoy mode the broker binds its router (`/keys`, `/keys.jwks`, `/healthz`, `/verify/:id`) on `127.0.0.1:18443` and a health-only listener (`GET /healthz` only) on pod port 9008. It does not bind 8443. Internal 8444 and metrics 9005 are unchanged.
- ext_authz mapping: Allow returns `OkHttpResponse` with headers (all `OVERWRITE_IF_EXISTS_OR_ADD`), `headers_to_remove`, and `query_parameters_to_set`; `:path` and `:authority` are set as pseudo-headers; `x-envoy-original-dst-host: <first dial addr>`, `x-kubeclaw-cluster: <cluster>` and `x-kubeclaw-slot` are always set. Deny returns a non-OK `CheckResponse.status` with `DeniedHttpResponse` carrying the exact status, body and headers of the Rust plane (spike item 4). CONNECT denies use empty bodies and `407` with `Proxy-Authenticate`.
- Failure of the service: `failure_mode_allow: false`, `status_on_error: 503` (D17). Pod readiness requires both containers (5.10).
- Vendored proto closure (D26): the 21 files below plus the well-known types (`google/protobuf/{any,descriptor,duration,struct,timestamp,wrappers}.proto`, supplied by `protoc-bin-vendored`), under `crates/broker/proto/envoy/`, compiled by the broker's `build.rs` like `kubeclaw-proto`. The README there records the source repository and commit for each group: Envoy files at tag v1.40.2 `api/`; cncf/xds, protoc-gen-validate and googleapis at the commits Envoy v1.40.2 itself pins (the spike used HEAD of those three and noted they must be pinned when vendoring). tonic 0.12 / prost 0.13 / tonic-build 0.12 as in the spike; server code only (`build_client(false)`). The module tree must declare `xds::core::v3` and `google::rpc` at the crate root (spike note).

```text
envoy/annotations/deprecation.proto
envoy/config/core/v3/{address,backoff,base,extension,http_uri,socket_option}.proto
envoy/data/accesslog/v3/accesslog.proto
envoy/service/accesslog/v3/als.proto
envoy/service/auth/v3/{attribute_context,external_auth}.proto
envoy/type/v3/{http_status,percent,semantic_version}.proto
google/rpc/status.proto                      (googleapis)
udpa/annotations/{migrate,status,versioning}.proto   (cncf/xds)
validate/validate.proto                      (bufbuild/protoc-gen-validate)
xds/annotations/v3/status.proto              (cncf/xds)
xds/core/v3/context_params.proto             (cncf/xds)
```

### 5.4 Destination checking: the explicit decision (D5)

The requirement was that destination checking be decided explicitly before any Envoy config. The decision: the decision service resolves, with the existing resolvers and deny-lists, and returns the checked addresses; Envoy dials exactly the first one through an ORIGINAL_DST cluster with `use_http_header: true` and `x-envoy-original-dst-host=IP:port`, and does no DNS (AG3). NetworkPolicy stays as defence in depth, not the only guard. The `kubeclaw-gateway` entry resolves to the coordinator's private address through the static resolver exactly as today. The rejected alternative (Envoy resolves through a dynamic forward proxy, NetworkPolicy as the only guard) loses the dial-what-was-checked guarantee.

Hostname-aware TLS: for `tls` clusters SNI and SAN validation follow the rewritten `:authority` (spike item 2), so a connection to a shared IP is validated per name (R2-3).

### 5.5 Envoy static configuration (D11, D15, D16, R3, R4, M2, M3, M6, M8)

One static, catalog-independent config in a ConfigMap. Every per-request choice comes from the ext_authz response. Rules, all mandatory and each pinned by a conformance or acceptance test:

**Listeners.** One listener on 8443 with ONE HTTP connection manager serving path routes and CONNECT (`connect_matcher`), if N3 Task 1 proves it (R1). Fallback (M6): a second listener on a new pod port 8445 `proxy`; the Service gains that port, `KUBECLAW_BROKER_PROXY_URL` changes to it in the Envoy overlay, and the workload NetworkPolicies admit it. A stats listener on 9006 and a health listener on 9007 (5.9, 5.10).

**Filter chain, in this order.**
1. `envoy.filters.http.header_mutation` (strip-first): removes every client-sent `x-envoy-*` header, the internal names `x-kubeclaw-cluster` and `x-kubeclaw-slot` (`x-request-id` is NOT stripped: ruled in N3 planning — both planes forward the client's value; Envoy runs with `generate_request_id: false`, `preserve_external_request_id: true`; slots are keyed by a decision-minted slot id carried in `x-kubeclaw-slot`, never by the request id) (the spike's two-header list is widened by R3; narrowed in N2 Task 9 so that application `x-kubeclaw-*` headers such as `x-kubeclaw-delegation` still reach the `kubeclaw-gateway` entry). The authz service therefore never sees client copies of internal headers.
2. `envoy.filters.http.ext_authz`: `grpc_service` cluster `authz`, timeout 2 s, `clear_route_cache: true`, `failure_mode_allow: false`, `status_on_error: 503`, `decoder_header_mutation_rules {allow_all_routing, allow_envoy}`. No `with_request_body`.
3. `envoy.filters.http.buffer`: `max_request_bytes: 8388608` (413 on overflow). Disabled per route (`BufferPerRoute disabled: true`) for the WebSocket route. The exempt route matches exactly: method GET + `upgrade: websocket` + the authz-selected WS cluster (M3). A POST with `Upgrade` and a body over 8 MiB therefore gets 413 on both planes (conformance case). Buffer is also disabled on CONNECT routes.
4. `envoy.filters.http.router`.

**Routes.**
- Routes for authz-governed traffic use `cluster_header: x-kubeclaw-cluster` with `timeout: 0s` and `idle_timeout: 0` (M2). Route match on the cluster header value selects the timeout class (R3): `*_public` clusters get route `idle_timeout: 60s`; static, tunnel and WS routes get no timeout (`idle_timeout: 0`).
- Every route that does not go through ext_authz (`/keys`, `/keys.jwks`, `/healthz`, `/verify/*`) uses a FIXED static cluster to `127.0.0.1:18443` with `ExtAuthzPerRoute disabled`. A `cluster_header` route without authz is steerable (R2-1 case c) and is forbidden by config rule and by a conformance case.
- CONNECT route: `connect_matcher`, `upgrade_configs: [{upgrade_type: CONNECT, connect_config: {}}]`, `idle_timeout: 300s`, cluster from the cluster header (tcp, tcp_public). HCM `stream_idle_timeout` is set explicitly (M2): 300 s on the CONNECT route's behalf; for the no-timeout routes the route `idle_timeout: 0` overrides it. The spike could not isolate which of the two is authoritative, so both are set and the per-class acceptance test pins the observed behaviour.
- The tunnel-entry CONNECT versus public/tcp CONNECT timeouts are reconciled from the Rust code in N3 (Rust: tunnel dial has no timeout, public/tcp dial 10 s, both pipes 300 s idle) and any mismatch becomes a reasoned allow-list entry (M2).

**Clusters (R3).** All ORIGINAL_DST, `lb_policy: CLUSTER_PROVIDED`, `original_dst_lb_config: {use_http_header: true}`:

| Cluster | Transport | connect_timeout | Used for |
|---|---|---|---|
| `plain` | none | see note | static Host/Range http, WS (ws) |
| `plain_public` | none | 10 s | public-class plain HTTP (no mode uses it today, public and dynamic are https only; kept so the matrix is complete) |
| `tls` | UpstreamTlsContext, roots from the written PEM, `auto_sni`, `auto_san_validation` | see note | static https, WS wss |
| `tls_public` | same | 10 s | public path, dynamic `/s/` (https only) |
| `tcp` | none (raw) | see note | tunnel entry CONNECT |
| `tcp_public` | none (raw) | 10 s | public/tcp CONNECT |

Note on the matrix: the Rust plane applies connect 10 s only to the public and dynamic clients and to public CONNECT; every other dial has no timeout (4.6). Envoy requires a `connect_timeout` on every cluster, so the non-public clusters get a long explicit value chosen in N3 (the Rust plane's OS-level connect behaviour is the real bound); that value and any resulting difference are read from the code in N3 and recorded in the allow-list if it cannot match exactly. `*_public` clusters carry `connect_timeout: 10s`. Each HTTP cluster uses `explicit_http_config: {http_protocol_options: {}}` (HTTP/1.1 only, D20), and its `http_filters` are, in order, `header_mutation` removing `x-kubeclaw-cluster`, `x-envoy-original-dst-host`, `x-kubeclaw-slot` and `x-request-id` (D15, R3, M1), then `upstream_codec`. The raw tunnel clusters send no HTTP headers upstream. The `authz` cluster is STATIC `127.0.0.1:18081`, HTTP/2 (`http2_protocol_options`), with an active gRPC health check. `max_connections` circuit breakers are set on every cluster as a backstop (D8).

**Request-mutation rules (R4, M8)** (HCM): `normalize_path: false`, `merge_slashes: false`, `path_with_escaped_slashes_action: KEEP_UNCHANGED`, `suppress_envoy_headers: true`, `server_header_transformation: PASS_THROUGH`, `use_remote_address: false`, `skip_xff_append: true`, `preserve_external_request_id: false`, no `x-forwarded-proto` added, HTTP/1.1 only, `max_request_headers_kb` set to the Rust plane's hyper limit (read in N3). `x-forwarded-proto` and any other Envoy-added upstream header found by the identical-header-set case is removed in the upstream filter or gets a reasoned allow-list entry (M8).

**`local_reply_config`** (spike items 3 and R2-4), on the single HCM, in this order so the first match wins: (1) flag UF with `:method: CONNECT` gives 502 with an empty body, matching the Rust plane's empty-body CONNECT dial failure; (2) flag UF gives 502, body `upstream request failed`, `text/plain`. UH is not mapped. The 413 from the buffer filter is a plain Envoy local reply; its body must equal `request too large` through a mapper on `response_code_details: request_payload_too_large` (conformance case on the exact body). If one HCM cannot carry path routes, CONNECT and both mapping sets, the M6 fallback applies. N3 Task 1 proves it.

**Access log**: `http_grpc` only, to cluster `authz` (5.8). Envoy has NO file or stdout access log (D9), so no log line from Envoy can contain a path or header. `additional_request_headers_to_log` is `[x-kubeclaw-slot]` and nothing else; configuring `authorization` or any credential-bearing header is forbidden by a config lint test (AG2).

**Memory and connections (D16).** Container memory limit 1536 MiB. Overload manager: `fixed_heap` resource monitor `max_heap_size_bytes` = 1280 MiB; actions `envoy.overload_actions.stop_accepting_requests` at 90 % (new requests get 503 `overloaded`, a local-reply mapper body) and `envoy.overload_actions.shrink_heap` at 95 %; global `downstream_connections` limit 1024 as a backstop. All values are configurable through the component and the chart and documented in INSTALL.

**Admin (D23).** Admin bound to a unix socket in an emptyDir (`address: {pipe: {path: /sock/admin.sock, mode: 384}}`); no TCP admin port. Stats listener 9006: exact `GET /stats/prometheus` routed to a STATIC cluster whose endpoint is the admin pipe; `direct_response 404` for everything else (a `:method: GET` matcher refuses other methods). `/quitquitquit`, `/stats`, `/config_dump`, `/logging`, `/healthcheck/fail` are unreachable (spike R2-6). Operators watch `http.*.ext_authz.error`, upstream resets and overload actions.

**Process.** Envoy runs as UID 65532 with a read-only root filesystem, `--disable-hot-restart`, and a writable emptyDir for the admin socket (M6, proven in N3 Task 1).

### 5.6 Slots and caps (D8, R2, M7)

The decision service owns the concurrency caps (public/tcp CONNECT 32 per principal+entry; tunnel 8 per entry; WS 8 per entry; same maps and keys as `TunnelConcurrency` today, now part of the decision state).
1. On every Allow for a capped kind a slot is taken at Check time, keyed by Envoy's request id (`x-request-id`, which clients cannot choose: it is in the strip-first list and `preserve_external_request_id: false`). The ext_authz response sets `x-kubeclaw-slot` on every Allow: an opaque encoding of {entry id, principal, turn id, cap kind}, no secret.
2. The access log logs exactly that one request header. Envoy flushes open tunnels and WebSockets every 2 s (`access_log_flush_interval: 2s`, `flush_log_on_tunnel_successfully_established: true`), with cumulative bytes, and once at close.
3. A refresh refreshes the slot's expiry; the close entry releases it. A slot not refreshed for 3 intervals expires. An access-log stream break with Envoy dead releases every slot of that stream (R2-5: the tunnels died with it).
4. After a broker-only restart the counters are empty. Refresh entries re-adopt unknown request ids from the slot header, so the counters rebuild within one flush interval. The documented fail-open window is about 3 s (2 s flush plus about 1 s access-log batching; M7). N3 tests the expiry and re-adoption timing for CONNECT and WS (the spike covered CONNECT only).
5. M1: the access-log entry must still carry `x-kubeclaw-slot` and the request id after the upstream filter has removed them. Task 1 of N3 verifies it. If the log loses them, the slot is carried through ext_authz dynamic metadata or filter state and logged with `%DYNAMIC_METADATA%`/filter-state formatters instead.
6. Envoy-native backstops: the overload manager's downstream connection limit and cluster `max_connections`.

### 5.7 Audit, events and metrics from the access log (D9, R2)

Decision-time refusals are reported by the decision service exactly as today (same `Reporter`, same `Reason`, same audit line format, same metric families). Data-plane outcomes come from the access-log stream:
- Response flags and the transport failure reason map to `Reason`: UF with a TLS verification detail to `tls_failed`; UF connection failure to `dial_failed`; upstream reset or timeout flags to `upstream_error`; tunnel close entries produce the tunnel close audit line with bytes sent and received and the duration.
- Entry, principal and turn come from the slot header on the log entry, so no per-request correlation table exists (R2).
- The consumer reads only response flags, response code and details, byte counts, the request id, the authority and the slot header. It never stores or logs the path: the path can carry a query-stamped secret (spike R2-7).
- Egress events and the failed-tool-call tagging of the egress visibility programme keep working in Envoy mode.
- New Reason `unsupported_position` (D4): emitted for body-position denials on the Envoy plane.

### 5.8 Trust roots (D6)

An initContainer, from the broker image, runs `kubeclaw-broker write-roots /roots/ca.pem` and writes the webpki-roots PEM, the same root set the Rust plane uses, to an emptyDir mounted read-only in Envoy. If `KUBECLAW_DYNAMIC_CA_BUNDLE` is set, its roots are appended, matching the Rust public/dynamic clients. Envoy cannot start without the file: a missing file is a config load failure and the container crashes, never an empty trust store. The `tls` and `tls_public` clusters reference the path with `trusted_ca: {filename: ...}`. Per-host CA selection is not possible in this design; trust is one bundle plus per-name SAN validation (spike item 2).

### 5.9 Pod port plan (R1, M4, M5, M6)

| Container | Port | Name | Purpose |
|---|---|---|---|
| envoy | 8443 | `http` | workload path routes and CONNECT (one HCM); the Service's numeric targetPort 8443 reaches Envoy with no Service change |
| envoy | 9006 | `envoy-stats` | exact `GET /stats/prometheus`, 404 otherwise |
| envoy | 9007 | `envoy-health` | `/ready` (readiness, HTTP); liveness is a TCP connect (see 5.10) |
| broker | 18443 (loopback) | none | router: `/keys`, `/keys.jwks`, `/healthz`, `/verify` |
| broker | 18081 (loopback) | none | ext_authz + access log + `grpc.health.v1` |
| broker | 8444 | `internal` | unchanged |
| broker | 9005 | `metrics` | unchanged |
| broker | 9008 | `broker-health` | GET `/healthz` only |

The broker no longer binds 8443. The component deletes the broker container's `http` 8443 containerPort with an explicit `$patch: delete` and adds the `broker-health` port, so container port names are unique across the two containers (M4). The component patches the broker container's probes to 9008 and gives Envoy probes on 9007. Kubelet probes reach pod ports through Cilium's default host allowance, the same reliance today's 8443 probes already have. The 9006 stats listener always exists; its reachability is owned by the `metrics` component (M5): when both `metrics` and `envoy-egress` are applied, the NetworkPolicy `envoy-stats-ingress` (shipped in the envoy component) admits 9006 from the same peer selector as `broker-metrics-ingress`. It is documented that the two are edited together. Without the metrics component nothing admits 9006 beyond default deny; the chart renders the policy only when both are enabled. No policy admits 9007, 9008, 18443 or 18081 from anything but the kubelet, host and loopback.

### 5.10 Readiness and health (D22)

- Envoy readiness: `GET /ready` on 9007 (a `health_check` filter plus `direct_response`, pod IP, not in the Service), returning 200 only while the ext_authz cluster (active gRPC health check on 127.0.0.1:18081 against `grpc.health.v1`) is healthy. Liveness: a TCP connect to 9007 (not an HTTP `/live`): while `stop_accepting_requests` is active every HCM sheds, and measured on `distroless-v1.40.2` `/live`, `/ready` and the 9006 stats all answer 503 `envoy overloaded` while a TCP connect to 9007 is still accepted, so an HTTP liveness probe would restart Envoy exactly when it is shedding to survive (`envoy_acceptance::health_listener_sheds_http_but_accepts_tcp_while_stop_accepting_requests_is_active`). `/live` still exists for manual checks.
- Broker readiness and liveness: `GET /healthz` on 9008. The workload-facing `/healthz` on 8443 is routed by Envoy to the broker's loopback router over a fixed cluster, so its meaning for workloads is unchanged.
- The pod is Ready only when both containers are Ready. No probe depends on kubelet reaching loopback.

### 5.11 Rollout and rollback (D21)

Adding the component changes the broker Deployment's pod template (new container, initContainer, env, ports, probes) and nothing else the coordinator sees: the Service name, ports (by numeric 8443 and 8444), `KUBECLAW_BROKER_PROXY_URL` and catalog `base_url_envs` are unchanged. With `replicas: 1` a switch is one pod replacement: in-flight requests and tunnels drop (documented; the same as any broker restart). Rollback is removing the component and re-applying; the previous plane starts from the same catalog and keyring. (Fallback M6 changes the proxy URL in the overlay; that fallback is the only case in which the coordinator is touched.)

### 5.12 Selection and public contract (D10, R5)

- Component `deploy/components/envoy-egress`: Envoy container (image from D18), initContainer, static config ConfigMap, emptyDirs (roots, admin socket), `KUBECLAW_BROKER_DATA_PLANE=envoy` and the loopback bind variables on the broker container, port and probe patches, `envoy-stats-ingress`.
- Chart value `broker.dataPlane: rust|envoy` (default `rust`), with an `envoy.image` value; `rust` renders exactly today's output.
- Image: `envoyproxy/envoy:distroless-v1.40.2`, overridable by kustomize `images` or the chart value (D18).
- `KUBECLAW_BROKER_DATA_PLANE` accepts `rust` (default) or `envoy`; anything else is a startup error.
- `unsupported_position` is an additive change to the `/v1` egress-event `Reason` enum (R5): regenerate `docs/openapi.json`, extend the coordinator's closed set (`activity/event.rs`, `turn/egress_tag.rs` and the store), CHANGELOG `[Unreleased]` and INSTALL. The approval UI (`kc-approval-ui`, a separate repository) is checked for how it renders new reasons; if it maps reasons explicitly, a one-line UI change is part of N4.

## 6. Conformance suite (D14, R4, R8, M3, M8)

### 6.1 Shape

A driver crate `conformance/egress` (workspace member, like `conformance/{channel,capability,tool}`): named cases that are the documented contract (section 4), and a harness trait:

```text
trait DataPlane { async fn start(&mut self, fixtures: &Fixtures) -> PlaneHandle; /* addresses of the workload listener, fake upstreams, audit sink */ }
```

`Fixtures` provides fake upstreams (plain, TLS with several SANs, WebSocket echo, closed port), an injectable resolver, a catalog and keyring, and an audit/egress-event sink. Cases speak only HTTP/1.1 and raw CONNECT over the plane's workload address, so they are plane-agnostic. Each case may carry an allow-list entry for a plane.

### 6.2 How it runs

1. **Rust plane, in-process.** The harness spawns the real `BrokerService` with an injected resolver (as `spawn_test_broker_with` does today). This runs in the normal test jobs (N1 builds it against today's broker; it must be green before any refactor).
2. **Envoy plane, host-level in docker.** The harness starts the pinned Envoy image with `--network host` and the static config rendered for free ports, plus the decision service in-process in the test. Runs as a new `scripts/ci.sh` job `conformance-envoy` (R8): it pre-pulls the pinned image, picks free ports dynamically for Envoy and the fake upstreams, and fails (does not skip) without docker. It is its own job, so the existing jobs gain no docker dependency; developers run it on demand.
3. **Deployed shape, e2e.** The e2e egress files run under an Envoy e2e profile on `kubeclaw-e2e-2`, the only check of the deployed shape (N4).

A nonconforming stub (deliberately broken plane, like the other conformance crates) proves the suite fails when it should.

### 6.3 Divergence allow-list (exhaustive; each entry reasoned)

| # | Divergence | Cases | Reason |
|---|---|---|---|
| 1 | body, basic, json_body positions denied (403 + `unsupported_position`) | the three position cases | no body rewrite in ext_authz (D4) |
| 2 | single-address dial | multi-address fallback case | Envoy dials one address (D5, R7) |
| 3 | 503 `overloaded` under memory pressure | Envoy-only test | overload manager (D16) |
| 4 | cap fail-open of about 3 s after a broker-only restart | cap restart case | slot rebuild window (R2, M7) |
| 5 | anything N3 finds that cannot be configured away | to be added with a reason and reviewed | R4 item 5 |

No other divergence is allowed. Timeouts, header sets, path forms and bodies are made identical by configuration (5.5) or are failures.

### 6.4 Required cases

Contract: every mode of 4.2 allowed and denied (statuses and bodies per 4.7); both token headers and their precedence; tunnel CONNECT ignores Proxy-Authorization; 407 with `Proxy-Authenticate` on CONNECT; header stamping for each header and query position; stripping per 4.7; response header stripping; 101 handling; redirects relayed verbatim; audit line and event per refusal; byte counts on tunnel close; caps (8 and 32) and their release on close; the exact 8 MiB boundary (8 388 608 accepted, +1 gives 413); POST with `Upgrade` and a body over 8 MiB gives 413 on both planes (M3); CONNECT to a closed port (Envoy's 503 mapped to the Rust plane's 502 on the CONNECT path).

Security cases (section 7): client-sent routing headers ignored; no client-sent `x-envoy-*` header or internal routing name (`x-kubeclaw-cluster`, `x-kubeclaw-slot`) influences routing or reaches the upstream, while application `x-kubeclaw-*` headers are forwarded (generic, R3 as narrowed in N2); internal headers never reach the upstream; non-authz routes are not steerable; SAN mismatch per name on a shared IP (R2-3); stamped credentials never in any log line; an Envoy config lint (no `additional_request_headers_to_log` other than the slot header, no file or stdout access log, no `cluster_header` route with authz disabled).

Equivalence cases (R4, M8): path forms (dot segments, `%2F`, `//`) reach the upstream byte-identical on both planes; the full set of request headers the upstream sees is identical on both planes.

## 7. Security analysis

**AG1: nothing a workload sends chooses the dialed address.**
Mechanism: (a) the strip-first filter removes every client `x-envoy-*`, `x-kubeclaw-cluster` and `x-kubeclaw-slot` before ext_authz (implemented as an inline Lua filter because `header_mutation` removes exact names only); (b) the authz Allow always sets `x-kubeclaw-cluster` and `x-envoy-original-dst-host`, with `OVERWRITE` action; (c) every route without authz uses a fixed static cluster, since a `cluster_header` route is resolved before the filter chain runs (spike R2-1 case c); (d) the dial address is the decision service's checked address (D5), never the request's authority; (e) the authz service is not reachable from outside the pod (loopback, D24). Tests: conformance "client-sent routing headers ignored"; "non-authz routes not steerable" (client sends both headers to `/keys`, `/healthz`, `/verify`); config lint forbids a `cluster_header` route with authz disabled; the spike's cases (a) to (e) as regression cases.

**AG2: secrets never leave the pod.**
Mechanism: the authz channel is loopback and plain (no network hop); the access log carries no request headers except `x-kubeclaw-slot`; the log consumer never stores or logs the path (the path may carry a query-stamped secret); Envoy has no file or stdout log; the upstream filter removes the internal headers; the stats listener serves only `/stats/prometheus` (metric names carry cluster names, not request data) and admin is a unix socket; the token and `authorization` are removed on Allow. Tests: "stamped credentials never in any log line" (scan Envoy stdout/stderr, ALS payloads recorded by the harness and broker logs after a stamped request, for the secret and the token); config lint on `additional_request_headers_to_log`; refusal to start when the authz bind is not loopback (D24 test); the `/stats` and `/config_dump` 404 cases.

**AG3: Envoy never does DNS.**
Mechanism: every upstream cluster is ORIGINAL_DST; there is no `STRICT_DNS`, `LOGICAL_DNS` or dynamic forward proxy cluster; the `authz` and stats clusters are STATIC with literal addresses. Name resolution happens only in the decision service, through the four existing address policies, against the deny list. Envoy runs in a pod whose DNS is the dedicated broker-dns as today, but needs none. Tests: config lint (only ORIGINAL_DST and STATIC cluster types; no `dns_*` fields); conformance with a resolver that counts lookups and a name that resolves to a denied address (403, no dial recorded at the fake upstream); `SAN mismatch per name on a shared IP`.

## 8. Considered, not built

- **Network-trusted entry kind (Cilium toFQDNs) (D19).** A catalog entry kind for tool Jobs to secretless destinations, enforced by generated CiliumNetworkPolicies on the Job pods, bypassing the broker. Considered and deferred: it bypasses both data planes, so it is not part of the plane split; it needs per-entry Job labels, generated CiliumNetworkPolicies and its own security review (it takes the audit, token and address-policy guarantees away from those destinations and leans on the CNI's FQDN resolution and L3 policy). It is recorded as a follow-up pointer in `docs/PROJECT-STATE.md` (N4) so it is not lost.
- **ext_proc (D3, D4).** Would allow body-position stamping on Envoy. Not built: the body would cross a second protocol, the 8 MiB buffer story changes, and the three body positions are rare in the shipped catalogs. A written follow-up.
- **A split Envoy Deployment (D2).** See 3.1. Needs mTLS on the authz and access-log channel, new policies and a repointed `KUBECLAW_BROKER_PROXY_URL`.
- **Envoy-side DNS (D5).** A dynamic forward proxy cluster would leave resolution and the dial inseparable inside Envoy and make NetworkPolicy the only guard.
- **Catalog-generated Envoy config or xDS (D11).** No control plane; the catalog changes never touch Envoy.
- **HTTP/2 to clients (D20), IPv6.** Parity with the broker.

## 9. Cycles

Order: N1, N2, N3, N4. N2 needs N1; N3 needs N2; N4 needs N3. Each cycle merges into the integration branch `programme/envoy-egress` on its own, with the gate green and the Rust plane's behaviour unchanged. Repo rules for every cycle: the CHANGELOG `[Unreleased]` section is updated in the cycle that changes user-visible behaviour; no migrations are expected (the Reason enum is text, the egress-event store has no new column; N4 confirms this before merge); merging `programme/envoy-egress` into `main` and pushing are the user's acts. e2e runs only on `kubeclaw-e2e-2`.

### N1. Conformance suite against the Rust plane (D1, D14)
- **Scope.** Crate `conformance/egress` (workspace member), the `DataPlane` trait, fixtures, the Rust-plane harness (in-process `BrokerService`), the full case list of 6.4 that applies to the Rust plane, the nonconforming stub, and the allow-list scaffolding. No production code changes. This characterizes the contract before anything is refactored.
- **Gate.**
  - [ ] All cases green against today's broker; the stub fails every case it should.
  - [ ] The Rust-plane timeouts (4.6), the hyper request-header limit, and the tunnel versus public/tcp CONNECT behaviour are recorded in the cases as read from code (inputs for N3).
  - [ ] Runs in the normal test jobs; no docker dependency.
  - [ ] Existing broker tests unchanged.

### N2. Decision extraction, behaviour-preserving (D13, R7)
- **Scope.** `crates/broker/src/decision/` with `RequestMeta`, `Verdict`, `decide`; the Rust handlers call it first and then pipe; `PinnedResolver` carrying the full checked address list; `unsupported_position` is not added yet. No Envoy code. **One deliberate behaviour change (R10, ruled after N1):** the decision's header-removal list strips every client-sent `x-envoy-*` header, the Envoy plane's internal routing names `x-kubeclaw-cluster` and `x-kubeclaw-slot`, and every header named in the request's `Connection` header, on both planes (amended in N2 Task 9: other `x-kubeclaw-*` names are application headers workloads legitimately send through the broker — `x-kubeclaw-delegation` to the coordinator's workload gateway via the `kubeclaw-gateway` entry — and keep being forwarded), so the planes converge on the safe behaviour instead of an allow-list entry for a routing-relevant header class. The N1 cases `headers_today_client_routing_headers_forwarded` and `errors_today_connection_nominated_header_forwarded` become spec-true cases asserting the stripping; CHANGELOG gets an operator-change line.
- **Gate.**
  - [ ] N1 suite green with only the two R10 cases changed; the existing broker tests (`crates/broker/tests`) green unchanged, including audit-line format tests.
  - [ ] Token, catalog, address policy and secret lookup each exist once (grep-level check: no second copy of the four address policies).
  - [ ] The Verdict carries every checked address and the Rust plane dials exactly that list in order (a test with a multi-address answer and a refused first address).
  - [ ] Single-replica, default config: no behaviour change other than R10.

### N3. ext_authz, access log, Envoy config, host conformance (D3, D5 to D9, D12, D14 to D17, D24 to D26)
- **Task 1 (first): acceptance tests with the pinned Envoy image**, each a small harness test that must pass before the rest of the cycle is built:
  - R1: one HCM on 8443 serves path routes and CONNECT with both `local_reply` mapping sets; if not, take the M6 fallback (second listener on 8445) and record it here.
  - R3: per-class route selection and idle timeouts (route and HCM `stream_idle_timeout`; per-cluster connect timeout); tunnel versus public/tcp CONNECT timeouts reconciled from the Rust code (M2).
  - M1: the access-log entry still carries `x-kubeclaw-slot` and the request id after the upstream filter removes them (fallback: dynamic metadata or filter state).
  - M2: no-timeout routes with `idle_timeout: 0` and an explicit HCM `stream_idle_timeout`.
  - M6: Envoy runs as UID 65532 with a read-only root filesystem and `--disable-hot-restart`, and `/ready` and `/live` work (health_check filter plus direct_response).
  - M7: slot expiry and re-adoption timing after a broker-only restart, for CONNECT and for WebSocket (R2: WS refresh).
  - R2-3, M3: SAN per name on a shared IP; WebSocket route exemption from the buffer filter and the POST-with-Upgrade 413.
- **Scope.** The tonic service (ext_authz, access log, `tonic-health`) on loopback; the ext_authz adapter (Allow and Deny mapping, slot header, D25 stripping); the access-log consumer (audit, metrics, slot refresh and release, Reason mapping); the vendored proto closure with the pinned-commit README; `KUBECLAW_BROKER_DATA_PLANE`, the loopback-only refusal, the router on 18443 and health on 9008; `kubeclaw-broker write-roots`; the body-position deny with `unsupported_position` and the startup WARNs; the static Envoy config and its lint test; the Envoy harness for the conformance suite and the `conformance-envoy` job in `scripts/ci.sh`.
- **Gate.**
  - [ ] Task 1 acceptance tests green; any M6 fallback recorded in this spec.
  - [ ] The conformance suite is green against the Envoy plane in docker with the allow-list of 6.3 and no other divergence; any new entry has a reason and is reviewed.
  - [ ] The Rust plane is still green; the default (`rust`) is unchanged.
  - [ ] Security cases of section 7 green; the config lint passes.
  - [ ] `conformance-envoy` fails without docker and passes with it; the existing ci jobs gain no docker dependency.
  - [ ] No secret, token or query-stamped value appears in any Envoy or broker log in the Envoy conformance run.
  - [ ] CHANGELOG `[Unreleased]`: new data plane (opt-in), `unsupported_position`.

### N4. Component, chart, e2e profile, docs (D10, D18, D21 to D23, R5, M4, M5, M9)
- **Scope.** `deploy/components/envoy-egress` (container, initContainer, ConfigMap, emptyDirs, env, port and probe patches with `$patch: delete` for the broker `http` port, `envoy-stats-ingress`); chart `broker.dataPlane` and image values, with `envoy-stats-ingress` rendered only when metrics is also enabled; an Envoy e2e profile on `kubeclaw-e2e-2` running the e2e egress files (`egress.rs`, `egress_events.rs`, `egress_profiles.rs`, `range_egress.rs`, `public_egress.rs`, `tcp_entries.rs`, `websocket.rs`, `tool_direct_egress.rs`); docs: INSTALL (operating the Envoy data plane, the divergences of section 3, memory and shedding, rollout and rollback, the stats policy, `unsupported_position`), CHANGELOG `[Unreleased]`, `docs/PROJECT-STATE.md` (state plus the follow-up pointer for the network-trusted entry kind and ext_proc); regenerate `docs/openapi.json` for the new Reason (R5); extend the coordinator's closed Reason set (`activity/event.rs`, `turn/egress_tag.rs`, store); check `kc-approval-ui` for explicit reason maps and make the one-line change there if needed (separate repo, user pushes).
- **Gate.**
  - [ ] Envoy e2e profile green on `kubeclaw-e2e-2` (fresh cluster refresh), including the e2e egress files; the tests that use body-position entries observe the documented 403 and `unsupported_position` (profile-specific expectation, not an exclusion; R5).
  - [ ] At least one header-position stamping test runs green under the Envoy profile (M9).
  - [ ] Kustomize build of the component and the chart with `broker.dataPlane=envoy` render the port plan of 5.9 with unique container port names (M4); with `rust` the render is unchanged (diff check); `check-packaging.sh` and the chart lint pass.
  - [ ] Rollout (rust to envoy) and rollback (envoy to rust) on the e2e cluster are one pod replacement each, with the coordinator unchanged (D21).
  - [ ] Pod Ready only when both containers are Ready; killing the broker container makes the pod unready and Envoy denies with 503 meanwhile (D17, D22).
  - [ ] `scripts/openapi-coverage.sh` and the docs tests pass with the new Reason; the approval UI renders the new reason or is documented as unchanged.
  - [ ] INSTALL, CHANGELOG and PROJECT-STATE updated; no migration needed (confirmed).
  - [ ] Full gate green on the Rust plane (default profile) and on the Envoy profile.

## 10. As built

(Filled in as each cycle merges into `programme/envoy-egress`.)

- [x] N1 conformance suite vs the Rust plane: built on `programme/envoy-egress`, commits d9d7fa14..691da182. Crate `conformance/egress` (8 areas, Rust plane + broken stub, empty Rust allow-list, README "Plane obligations"). Measured: `REQUEST_HEAD_LIMIT_BYTES` 507904 (total request head), `EXPECTED_STATIC_UPSTREAM_HEADERS`. Ten `_today_` cases pin today's behaviour where this spec assumed otherwise: WS 101 carries `date`; WS `.svc.cluster.local` names skip the deny-list including loopback (spec §4.5 to be read that way); public denied DNS does not move `kubeclaw_broker_dns_denied_total`; `/s/` without a service policy is 403 `service not authorized`; `/a/./b` reaches the upstream as `/a/b`; `Proxy-Authorization` is forwarded on static and dynamic routes (stripped on public only); client `x-kubeclaw-*`/`x-envoy-*`/`x-request-id` forwarded (R10 changes this in N2); `/verify` without a token is 401 before entry lookup; `Connection`-nominated headers forwarded (R10 changes this in N2). N3 must match each or take one reasoned allow-list line.
- [x] N2 decision extraction: built on `programme/envoy-egress`, commits b9fea2ec (plan)..d73523fc. `crates/broker/src/decision/` owns every per-request decision (`decide` → `Verdict`, one function per mode); handlers dial only the verdict's checked list through a PER-CLIENT-INSTANCE `PinnedResolver` (static client, each public entry's client, the dynamic client; fails closed when nothing is pinned); FilteringResolver/DynamicResolver and duplicated policy code deleted; Debug of Allow/Deny/RequestMeta/CapSlot redacts secrets, tokens and the query. R10 shipped NARROWED (spec amended 34947931): client `x-envoy-*`, `x-kubeclaw-cluster`, `x-kubeclaw-slot` and every `Connection`-nominated header are stripped on every route; other `x-kubeclaw-*` (e.g. `x-kubeclaw-delegation` via `kubeclaw-gateway`) and `x-request-id` are forwarded. Operator-only log text for DNS failures now reads `dns error: <e>`. The static path resolves through `AppState.resolver`. **Carried to N3 (final review):** the WebSocket `Host` header is built by the handler, not carried in the verdict; `TimeoutClass` is informational — connect/idle/read-gap timeouts are handler constants; metrics entry labels are computed in handlers (`Deny.entry_label` only on the capped CONNECT 503); the TLS name is implied by the authority host; data-plane audit outcomes are emitted by handlers (Envoy plane: from the access log); `x-request-id` forwarded by Rust vs stripped by the 5.5 strip-first list (decide: forward on Envoy too, or one allow-list line); `needs_body` with an empty dial list means the adapter must send the body or fail closed; `Allow` holds a live `CapSlot` permit (a wire struct is needed); `Deny::opaque`/`coded` log at construction; a pooled connection may be reused after its address leaves the verdict (Rust plane, unchanged).
- N3 planning rulings (41fd9fde): `x-request-id` forwarded on both planes; slot key = decision-minted slot id in `x-kubeclaw-slot`; strip-first is an inline Lua filter (fallback: enumerated list); idle timeouts by route (CONNECT/WS 300 s, `*_public` 60 s, static 0); query-position credentials are written into `:path`; the decision removes dot segments so both planes send identical paths; `unsupported_position` (Reason enum, coordinator closed set, openapi regeneration) lands in N3 because the coordinator iterates `Reason::ALL` — INSTALL, approval-UI check and e2e stay in N4.
- [x] N3 ext_authz, access log, Envoy config, host conformance: built on `programme/envoy-egress`, commits 82d615a5..065e3877 plus the gate commit (`docs: envoy egress N3 changelog and as built`). Task 1 (acceptance tests against the real `envoyproxy/envoy:distroless-v1.40.2`, `crates/broker/tests/envoy_acceptance.rs`, run `cargo test -p kubeclaw-broker --test envoy_acceptance -- --ignored --test-threads=1`) is DONE; the M6 fallback (second listener 8445) was NOT needed, one HCM on 8443 serves paths and CONNECT (`LAYOUT = SingleHcm`). Outcomes:

  | Test | Outcome | Measured / decided |
  |---|---|---|
  | `r1_one_hcm_serves_paths_connect_and_both_local_replies` | PASS | UF gives 502 `upstream request failed` (`text/plain`); CONNECT to a closed port gives 502 with an empty body; control routes reach the fixed router cluster with ext_authz untouched and a client `x-kubeclaw-cluster` ignored |
  | `r3_route_selection_and_idle_timeouts_by_class` | PASS | the ROUTE `idle_timeout` governs a CONNECT tunnel, the HCM `stream_idle_timeout` does not (route 3 s / HCM 30 s closes at about 4.0 s; route 30 s / HCM 3 s stays open for 7 s); WS idles out at route 300 s with flag SI in the access log; a `plain` response paused 5 s completes (route `idle_timeout: 0`); a `tls_public` response paused 4 s is cut (60 s class rendered 2 s); `connect_timeout` read from the config dump: `plain`/`tls`/`tcp` 127 s, `*_public` 10 s |
  | `m1_slot_header_and_request_id_survive_upstream_stripping_in_the_access_log` | FALLBACK `SLOT_CARRIER = DynamicMetadata` | the upstream `header_mutation` removes headers from the same map the access log reads, so a logged `x-kubeclaw-slot` request header is empty. `x-request-id` survives (client value). The slot rides `CheckResponse.dynamic_metadata` field `slot`, which ext_authz files under `envoy.filters.http.ext_authz` and the `http_grpc` log carries in `common_properties.metadata`. The upstream still never sees the slot header |
  | `m2_no_timeout_classes_keep_idle_zero_with_explicit_hcm_stream_idle` | PASS | with HCM `stream_idle_timeout` 2 s a 4 s request-body gap and a 4 s upstream pause both succeed on the no-timeout classes |
  | `m6_uid_65532_read_only_root_disable_hot_restart_ready_and_live` | PASS | uid 65532, read-only root, `--disable-hot-restart`; `/live` 200 at once; `/ready` 503 until the decision service is up, 200 about 1.0 s after, 503 about 0.9 s after it stops; admin pipe mode 0600; `/stats` 404, `/stats/prometheus` 200, `/quitquitquit` 404 (GET and POST). Finding: the gRPC health check needs `no_traffic_interval`, `no_traffic_healthy_interval` and `unhealthy_interval` of 1 s (default `no_traffic_interval` is 60 s, so a broker that starts after Envoy was not noticed for a minute); set in `envoy.yaml` |
  | `m7_slot_refresh_cadence_for_connect_and_websocket_and_readoption_window` | PASS (`WS_REFRESH = true`) | CONNECT and WS both log `DownstreamTunnelSuccessfullyEstablished`, then `DownstreamPeriodic` about every 2 s with cumulative bytes, then `DownstreamEnd`; a decision-service restart on the same port re-adopts the slot in about 1.4 s (bound 4 s); killing Envoy errors the access-log stream and produces no close entry |
  | `r2_3_and_m3_san_per_name_on_a_shared_ip_and_ws_buffer_exemption` | PASS | per-name TLS pool entries on one IP (`--concurrency 1`: a, a reuse, b new, b reuse); a name outside the SAN list gives 502 `upstream request failed`; GET + `upgrade: websocket` handshake completes and echoes; POST + `upgrade` with an 8 388 609-byte body gives 413 `request too large` and the upstream sees nothing; a WS handshake toward `tls_public` does not complete (held by the buffer, upstream untouched) |
  | `strip_first_removes_every_client_x_envoy_and_internal_header_on_every_route` | PASS (`STRIP_MODE = Lua`) | the inline Lua filter removes every `x-envoy-*`, `x-kubeclaw-cluster` and `x-kubeclaw-slot`; ext_authz, the upstream and the control-route upstream see none; `x-kubeclaw-delegation` is forwarded |
  | `request_id_is_forwarded_and_never_generated` | PASS | `generate_request_id: false` + `preserve_external_request_id: true`: no client id gives none upstream, a client value is forwarded verbatim and reaches ext_authz |
  | `probe_h_duplicate_headers_reach_authz_unjoined` | PASS | `encode_raw_headers: true` keeps two `x-kubeclaw-token` entries apart in `header_map` (the `headers` map is then not used). A `connection` header is consumed by Envoy's HTTP/1 codec and is not visible to ext_authz at all |
  | `h1_request_head_limit_matches_the_measured_rust_limit` | DIFFERS, 496 KiB kept | Envoy counts header names plus values (pseudo-headers and headers it adds included), not wire bytes: with `max_request_headers_kb: 496` it accepts a total head of up to 507 808 bytes for the conformance request shape (3 header lines), 96 bytes STRICTER than the Rust plane's 507 904. Granularity is 1 KiB, so 497 would be about 900 bytes looser; fail-closed 496 stays. The difference depends on the number of header lines: **allow-list candidate 5** (Task 10) |
  | `expect_100_continue_over_limit_gets_413_without_reaching_the_upstream` | PASS | 413 `request too large`, upstream untouched |

  Config facts found while building `crates/broker/envoy/envoy.yaml`: `suppress_envoy_headers` is a Router option, not an HCM field; `response_code_details_filter` does not exist in v1.40.2, so the 413 `request too large` local-reply mapper matches on status 413 (it therefore also rewrites the body of an ext_authz-denied 413, which equals the Rust plane's text); YAML anchors, the overload manager and `encode_raw_headers` load; the Envoy admin API needs HTTP/1.1.
  **N3 decisions 1 to 9 (plan 41fd9fde): all resolved as planned.** (1) Slot key is the decision-minted 128-bit id inside `x-kubeclaw-slot` (`SlotInfo`), carried in `CheckResponse.dynamic_metadata` (`SLOT_CARRIER = DynamicMetadata`); the request id is not used for correlation. (2) `x-request-id` is forwarded on both planes (`generate_request_id: false`, `preserve_external_request_id: true`). (3) Strip-first is the inline Lua filter (`STRIP_MODE = Lua`). (4) The authorised `:path` carries the final query; the adapter sets only `:path`. (5) Idle timeouts by route: CONNECT and WS 300 s, `*_public` 60 s, static 0. (6) `unsupported_position` and its closed-set consumers landed in N3. (7) The decision removes `.` segments (both planes send `/a/b`; the Rust WS path changed too). (8) The 18443 router serves only the control routes and binds loopback. (9) `crates/broker/envoy/envoy.yaml` is the production file; `# @<tag>` comments mark test-substitutable values.

  **Carried gaps from N2, resolved:** WS `Host` (`Allow::host_header`); timeouts (`decision::timeouts`, shared by both planes); metrics label (`decision::metrics_entry`); TLS name (the `:authority` host via `host_header`); `needs_body` protocol (the adapter denies, `unsupported_position`); `CapSlot` wire form (`SlotInfo`); `Deny::opaque` logging at construction (kept: the decision service logs in-process, same stderr); pooled-connection reuse (Rust plane only, unchanged); `x-request-id` (forwarded on both planes).

  **Final allow-list** (`conformance/egress/src/allowlist.rs`, plane `envoy`; the `rust` list is empty). Pre-approved lines (spec 6.3 / controller ruling) and NEW-DIVERGENCE lines (not in 6.3; each controller-ruled during Task 10):

  | Case | Status | Reason |
  |---|---|---|
  | `path_body_form_stamped` | pre-approved (D4) | ext_authz never sees the body, so a `body` position cannot be stamped: 403 `unsupported_position`; the broker warns at start |
  | `path_basic_stamped` | pre-approved (D4) | `basic` builds the header from a body form field: 403 `unsupported_position` |
  | `path_json_body_stamped` | pre-approved (D4) | `json_body` rewrites a body member: 403 `unsupported_position` |
  | `dynamic_body_positions_stamped` | pre-approved (D4) | the dynamic-service `body` and `json_body` positions are refused as above; the header, basic and query positions run on both planes in `dynamic_positions_stamped` |
  | `error_request_header_limit_recorded` | pre-approved (controller ruling) | `max_request_headers_kb: 496` accepts a request head of 507 828 bytes for the suite shape, 76 fewer than hyper's 507 904 (Envoy counts names and values, not framing; the figure depends on the number of header lines). Fail-closed, stricter, kept at 496 |
  | `websocket_handshake_chunked_body_is_refused` | NEW-DIVERGENCE (ND2, controller-ruled, accepted) | Envoy's codec hides `transfer-encoding: chunked` from ext_authz and ext_authz does not buffer an upgrade body, so a WS handshake with a chunked body is upgraded and the body bytes are tunnel data. When the upstream answers anything but 101 Envoy closes the upstream connection (`c4b_non_101_answer_to_a_chunked_handshake_closes_the_upstream`), so the bytes are never parsed there as a further request. A content-length handshake is still refused. Credential stamping is header-only, so no exposure beyond what the client may send after a 101 |
  | `path_upstream_101_with_bare_websocket_upgrade_becomes_502` | NEW-DIVERGENCE (ND4, accepted) | a non-handshake-shaped request with `Upgrade: websocket` is a path request on Rust (upstream 101 gives an immediate 502). Envoy must let it upgrade before ext_authz can classify it (the 413 of `error_post_with_upgrade_over_8_mib_is_413` needs that), so an upstream 101 holds the stream until the upstream ends or the 300 s idle. Needs a hostile operator-configured upstream; harms only the client's own connection |
  | `errors_codec_laxity_differences` | NEW-DIVERGENCE (ND1, accepted; HTTP/1.0 fixed in config, not allow-listed) | Envoy refuses a missing or malformed `Host` and `content-length` with `chunked` with 400 (stricter, fail-closed); reads the non-existent `HTTP/2.0` request line as HTTP/1.0 and serves it (hyper: 400; with `accept_http_10: true`, as ruled, Envoy cannot refuse it); normalises a request line with two spaces and serves it (hyper: 400); a broken chunk header is an empty 400 (hyper: `bad request body`); an asterisk-form target is an empty 404/400. Pinned by `envoy_codec_answers_are_pinned`; no routing or credential effect. HTTP/1.0 itself, with or without `Host`, matches Rust |
  | `envoy_query_stamped_value_absent_from_access_log_wire` | NEW-DIVERGENCE (ND3, accepted, surface to the user with D2/D4) | the ext_authz answer replaces `:path` with the query-stamped one and Envoy copies the request path into the ALS entry sent to the decision service over loopback, so a query-position secret crosses 127.0.0.1 inside the pod to the process that already holds it. It appears in no log line, metric, event or audit line and the consumer keeps nothing of the path. Envoy has no setting to omit the path from an entry |

  Related rulings: ALS `buffer_size_bytes: 0` (one message per finished request; the 2 s flush interval is still set); `rust-cache` removed from the `conformance-envoy` job (the CI workflow test allows it only on lint, docs, packaging); slot-less Envoy local replies (413, authz error) are metered from the first path segment only, parsed in memory and never stored; the multi-address fallback line of 6.3 is not in the allow-list because that case does not exist in the suite.

  **Trust roots confirmed.** `kubeclaw-broker write-roots` synthesises one minimal X.509 certificate per webpki trust anchor (no new lock package). Task 10 proved Envoy accepts the synthesized anchor for both an ECDSA P-256 and an RSA-2048 CA (a leaf signed by the real CA key verifies through `trusted_ca`) and refuses an unrelated CA, so the image's system bundle fallback (D6 amended) was not needed.

  **Known limits (N3).**
  - An upstream 101 to a non-upgrade request is answered 502 only when the upstream stream ends, up to the 300 s stream idle (Lua cannot answer from the response flow; same mechanism as ND4).
  - Envoy local 503s from the overload family (`UO`, `UH`, `NC`: upstream overflow, no healthy upstream, no cluster) are answered as `overloaded` (the Rust plane's cap/overload text); decision 503s (cap reached, unsupported cap, authz error) and upstream-reset 503s keep their own bodies (a `UC`/`URX` reset is 502 `upstream request failed`, as on Rust).
  - The decision service's gRPC server is capped at 2 s on shutdown, so ALS entries for requests that finish more than 2 s after SIGTERM are lost (an audit gap; no slot leaks, slots expire after 6 s).
  - The spec 6.3 multi-address fallback case does not exist in the N1 suite, so no case covers it on either plane: an open question for the final review (is one owed?).
  - Also deferred to the final review: the 403-to-502 mapper matches on status only (safe, the UAEX pass-through mapper runs first and is lint-asserted); the authz cluster `max_requests` default may cap concurrent ext_authz streams under load (done in N4 task 1); bare-websocket requests to public-class clusters get idle 0 instead of 60 s after authz.

- [ ] N4 component, chart, e2e profile, docs: built; Envoy-profile gate green; the three agent-turn files pass on the branch at low iowait and fail only under host disk stalls; the full 3-cluster Rust-plane gate was not rerun end to end (see the last gate item).

  **N4 as built.**
  - Task 1 (decision 6, items 1 to 4): `envoy.yaml` carries `ignore_global_conn_limit: true` on the `stats` and `health` listeners (the kubelet's liveness probe and the scrape still answer while 1024 idle workload connections hold the overload manager's connection limit); the `authz` cluster has explicit `max_requests` and `max_pending_requests` of 4096 beside `max_connections` 1024; the connection limit line is tagged `# @n:conn_limit` for tests. `KUBECLAW_BROKER_DATA_PLANE=""` selects the Rust plane. `GET /healthz` on 9008 answers 503 `not ready` until the gRPC listener is bound and every service reports SERVING (the listener is bound once and handed to tonic; no probe-bind-then-rebind). The access-log "established" discriminator is the response code that opens the tunnel (101 on WebSocket routes, 200 on CONNECT routes), so a WebSocket answered without 101 and held open is `relayed`, as on the Rust plane. The conformance slow-dial case hangs for 2 s (about 1 s clear of the 3 s SYN retransmit on both sides).
  - Load check (decision 8): with the authz stub holding every `Check` for 1 s, 1100 concurrent clients produced a measured peak of 1024 concurrent ext_authz calls (the listener's 1024-connection cap bounds it; 76 clients were refused at accept), no `overloaded` answer, and `cluster.authz.upstream_rq_pending_overflow` and `circuit_breakers.default.rq_open` stayed 0.
  - Commits: task 1 d1264072, 1716cc10; task 2 1aa22943, d4c1c60f (component); task 3 ca692e9a (chart); task 4 1974bbab, 2aa8d2bd (e2e overlay, selector, image loading); task 5 0f211a4e, 65964098 (`envoy_data_plane.rs`); task 6 26b295b3, 1c8bcb64, 0e6a27cb; task 7 7e48295d (docs); task 8 158ee643 (security-text pins).
  - Run record (task 6 and task 8, HEAD 158ee643 for the final runs). Envoy profile, each file once, attempt 1, no reruns: on `kubeclaw-e2e` (host fixtures) `egress_profiles` 5, `public_egress` 9, `range_egress` 10, `tcp_entries` 5 (29 passed); on `kubeclaw-e2e-2` `cred_positions` 2, `egress` 4, `egress_events` 1, `envoy_data_plane` 7, `tool_direct_egress` 1, `websocket` 2 (17 passed). The same ten files on the Rust overlay passed on attempt 1 as well (29 and 17 passed; `envoy_data_plane` took its skip path). During task 6 the overlay listed `envoy` before `broker`, which broke the harness (it reads `containers[0]` for the backend) and decision 3; fixed in 26b295b3 by listing `broker` first, pinned by a render test. The kill test is built so the broker stays down: on a fresh pod the first kill restarts the broker at once and gRPC on 18081 returns inside Envoy's 1 s health interval, so after 3 s without a `/ready` 503 the test kills the restarted container again (at most 3 kills); the Ready=false watch and restart-count assertions are unchanged.
  - D22 amendment. Envoy `/ready` reflects a broker outage only for outages longer than the 1 s authz health-check interval; requests fail closed (503) immediately either way, because the ext_authz call itself fails. Section 5.10 is to be read with that bound.
  - N1 readiness check (a broker pod that is older than the test and fails): after the Envoy refresh and before any file, `range_egress` and `tcp_entries` were run on `kubeclaw-e2e` (containers `broker envoy`, pod 2/2). Both passed on the first run (they had each failed once after a refresh in task 6 with a 6 s old broker; not reproduced, cause not isolated).
  - No migration: `crates/store/migrations/0109_egress_events.sql` stores `reason` as `TEXT NOT NULL` with no CHECK, so `unsupported_position` needs none.
  - Gate list:
    - [x] Envoy e2e profile green, including the egress files and the profile-specific 403 `unsupported_position` expectation: the two runs above; `envoy_data_plane::unsupported_position_is_reported_for_a_json_body_entry`. Run on `kubeclaw-e2e` and `kubeclaw-e2e-2` (the spec said `-e2e-2` only; the four fixture files need the host fixtures, which only `kubeclaw-e2e` has).
    - [x] Header-position stamping under Envoy (M9): `cred_positions` 2 passed under the Envoy profile (header case sends `X-Subscription-Token: attacker`, expects the raw secret).
    - [x] Render with unique port names and `rust` unchanged: `install_render` (including `envoy_component_port_plan_matches_spec_5_9`) and `chart_test.sh` parity; default render diff of `deploy/overlays/production`, the chart default and `e2e/manifests` against 3fbe0058: identical, except the one ruled difference (the broker metrics `containerPort` lost its explicit `protocol: TCP` in `e2e/manifests`); `check-packaging.sh` printed `packaging ok`; `helm lint`: 1 chart linted, 0 failed.
    - [x] Rollout and rollback, one pod replacement each: `envoy_data_plane::rollback_leaves_no_envoy_residue_in_the_pod_and_a_second_apply_changes_nothing` (7 of 7 passed under Envoy). The coordinator-unchanged half is by construction (section 5.11; no coordinator manifest differs) and not separately asserted by a test.
    - [x] Pod Ready only with both containers, killing the broker makes the pod unready and Envoy answers 503: `envoy_data_plane::pod_is_ready_only_when_both_containers_are_ready_and_traffic_flows` and the kill test, 3 of 3 passes after the fix in task 6 (the `/ready` bound is the D22 amendment above).
    - [ ] `openapi-coverage.sh` and docs tests with the new Reason: done (`operations 177, with a validated 2xx 177, without 0`; `scripts/ci.sh docs` ALL PASSED, `docs_envoy_egress` and the `docs_*` files ok in the single-shard run). The approval UI (`kc-approval-ui`, separate repository) was NOT checked in task 8: not proven that it renders `unsupported_position`; the controller owns that check.
    - [x] INSTALL, CHANGELOG, PROJECT-STATE updated (task 7, pins in 158ee643); no migration (above).
    - [ ] Full gate green on the Rust plane and on the Envoy profile: PARTLY proven, not waived. Step 1 (lint, test-core, test-coordinator-lib, four coordinator-it shards, conformance-envoy, docs) is green. The full 3-cluster e2e gate on the Rust overlay did not complete: host disk stalls (etcd `slow fdatasync` of 1 to 200 s, apiserver restarts) gave OUTAGE on three clusters and REAL_FAIL on `activity`, `agent_run_api` and `agent_run_approvals` on one. Those three files were then isolated, one at a time, on `kubeclaw-e2e`:
      - Branch HEAD 0c24e927 (isolation, before the fixes below): `activity` PASS; `agent_run_api` FAIL twice and `agent_run_approvals` FAIL, iowait average 16 to 20 %, peak 74 %. Cause chain in the coordinator log: Postgres `UPDATE agent_run SET lease_until` statements of 1.3 to 7.1 s against a 2.5 s heartbeat timeout and a 15 s lease, then LeaseLost, re-queue, and the in-flight tool call closed with the "coordinator restarted" text (the marker the test reads is lost). No etcd stall, no pod restart.
      - Control on main 3fbe0058 (same host, same cluster, Rust overlay): `agent_run_api` FAIL once at iowait 23 % avg / 75 % peak (Postgres writes up to 5 s, heartbeat timeouts, admin login timeout; a different assertion, no LeaseLost line), then PASS at 2 %; `agent_run_approvals` PASS 2 of 2 at under 1 %.
      - One real branch defect found while isolating: `crates/broker/build.rs` passed tonic-build proto paths that do not exist relative to the crate, so cargo reran the script and recompiled broker, store, policy and coordinator on every build (10 to 70 s of disk writes per call; `coordinator_binary()` builds inside these tests). Fixed in 60c754b9 (a second build is now a 0.12 s no-op). It added disk load inside the tests; it did not change any product behaviour or the lease path.
      - Branch at the fix HEAD (3d065c8d plus 60c754b9, same images), `kubeclaw-e2e`, Rust overlay, one file at a time: `agent_run_api` FAIL at iowait 23.8 % avg / 59 % peak (first run after the refresh and the rebuild), then PASS 3 of 3 at 2.2 % / 9 %; `agent_run_approvals` PASS 4 of 4 at 1.2 % / 9 % and PASS 4 of 4 at 0.8 % / 9 %. Before the fix, seven runs of the two files at iowait 11 to 31 % all failed (five api, two approvals). On the Envoy overlay `envoy_data_plane` 7 of 7 and `range_egress` 10 of 10 passed at under 1 % iowait after the liveness change.
      - Conclusion, as far as the evidence goes: the three agent-turn files pass on the branch whenever the host's iowait is low and fail, with the same Postgres write-stall signature, whenever it is high, exactly as on main. That is evidence for a host cause and against a branch regression in these files; it is not a proof (the high-iowait branch runs overlapped the build.rs rebuild defect, now fixed, and no main run was made under the same high load after the fix). The full 3-cluster gate on a quiet host has still not been run end to end; the main merge gate in kubeclaw-core must record its result.
