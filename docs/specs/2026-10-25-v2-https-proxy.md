# v2 HTTPS_PROXY: standard CONNECT proxying to `public` catalog entries

Status: design approved by the auto-develop coherence review (2026-10-25, conditions C1-C8 folded in below).
Date 2026-10-25. Branch `feat/https-proxy` off v2 @ e56fd429. Tool-pod programme item 2 of 5.

## 1. Problem

A `public` catalog entry (docs/specs/2026-10-24-v2-public-egress.md) is reachable only by path addressing,
`http://broker:8443/<id>/<host>[:port]/<path>`: the broker makes the https request itself and the tool must rewrite every URL.
Off-the-shelf clients cannot be pointed at that: `git clone https://...`, `pip install`, `curl https://...`, Go/Python/Node SDKs,
package managers. They all know one standard instead: an `HTTPS_PROXY` URL and the HTTP `CONNECT` method.

The broker already speaks CONNECT (`crates/broker/src/connect.rs`), but only for `Tunnel` entries held by channel adapters with a
`typ: tunnel` token. A tool Job has no `HTTPS_PROXY` and the broker ignores `Proxy-Authorization`.

The proxy-options investigation (2026-10-25) compared Envoy, Squid, Smokescreen and Istio against extending the broker and chose the
broker: the policy (tokens, catalog, SSRF, audit) is ~83 % of its code and would be rewritten under any other option.

## 2. Goals and non-goals

Goals:
- A tool (or any `typ: broker` token holder) opens `CONNECT host:port` to the broker, authenticated by `Proxy-Authorization: Basic`
  (or `x-kubeclaw-token`), and gets a raw byte pipe to an address the token's `public` entries admit, with the public entries'
  SSRF deny-list and a pinned dial. TLS is end to end, between the tool and the public host.
- The coordinator gives each tool Job that names a public entry the standard `HTTPS_PROXY` / `https_proxy` env, with the token
  sourced from the Job's existing token Secret, never written into the Job object.
- Per-connection audit (open with host, close with bytes and duration).

Non-goals (other cycles or out of scope):
- Plain-HTTP proxying (absolute-form `GET http://...`, `HTTP_PROXY`): decided in tool-pod item 5: not built (docs/specs/2026-10-27-v2-tool-pod-small.md M11).
- Raw TCP to operator `host:port`/CIDR lists (`tcp` entries): item 3. Operator egress profiles (UDP, ICMP, NET_RAW): item 4.
- IPv6 upstreams (as for public path mode). TLS interception, SNI inspection, content policy, caching. HTTP/2 to the proxy.
- Injecting CA certificates into tools: a tool trusts public CAs itself (its image's trust store); a private CA is the tool
  author's or operator's matter.
- Setting `NO_PROXY`, `HTTP_PROXY`, `ALL_PROXY`.

## 3. Decisions

| # | Decision |
|---|---|
| H1 | **CONNECT only.** No absolute-form plain HTTP (item 5 decided not to build it: docs/specs/2026-10-27-v2-tool-pod-small.md M11). |
| H2 | **Authorization is the existing broker token.** A `typ: broker` token (`keyring.verify`) whose `creds` names a `public` entry may CONNECT to what that entry admits (public spec F6: whoever can name the entry). `Tunnel` entries still require `typ: tunnel` (`verify_tunnel`), unchanged, so a broker token never opens a Tunnel and a tunnel token never opens a public CONNECT (it fails `verify`). No new token type. |
| H3 | **Credential presentation.** `x-kubeclaw-token` if present, else `Proxy-Authorization: Basic base64(<user>:<token>)` with the username ignored. A non-Basic scheme, invalid base64, invalid UTF-8 or no `:` is "no credential". `Proxy-Authorization` is read ONLY on CONNECT; path-mode requests keep stripping it (`drop_proxy_authorization`), unchanged. |
| H4 | **Entry selection (C1).** Candidates are the catalog's `Public` entries, in catalog order, whose id is in the token's `creds` and whose `hosts`/`any_public` and `ports` admit `host:port`. For each candidate in order, resolve and filter with THAT entry's `allow_private_cidrs`; the first candidate with a surviving address is used and is the audited entry. If no candidate admits host:port, or every candidate's filter leaves no address, the CONNECT is refused. (So an `any_public` entry without an allow list cannot shadow a narrower entry that opens a private /32.) The lookup runs once; each candidate filters the same answer set. |
| H5 | **Tunnel first.** If the authority matches a `Tunnel` entry, the existing Tunnel code path runs, byte for byte, including its 404/401/403 answers. The public path is reached only when no Tunnel entry matches. |
| H6 | **407 challenge (C3).** On the public path (no Tunnel match) a request with no credential gets `407 Proxy Authentication Required` with `Proxy-Authenticate: Basic realm="kubeclaw"`. This is a deliberate change from today's 404 for credential-less CONNECTs to non-Tunnel authorities; it is the standard proxy challenge and the same for every authority, so it reveals no catalog content. A Tunnel-matching authority without a token keeps its 401 (pinned by test). |
| H7 | **Host and port rules.** The CONNECT authority must have an explicit port (`normalize_authority`, unchanged). The host is lowercased with one trailing dot stripped, must be a DNS name (`dynamic::validate_host`), never an IP literal for a public entry; a literal is admitted only by a tcp entry's `cidrs` (docs/specs/2026-10-26-v2-tcp-entries.md T3, T14), and is matched with the public globs (`ServicePolicy::admits_host`-equivalent used by path mode, no second definition); the port must be in the entry's `ports`. |
| H8 | **SSRF.** Resolve with the broker's connect `Resolver`, filter with `dynamic::filter_dynamic_addrs(addrs, internal_ranges, api_server, entry.allow_private_cidrs)` (E6 list, `KUBECLAW_INTERNAL_RANGES`, API server, private/shared space minus the entry's own allow list; every IPv6 answer discarded), dial the first surviving address, pinned, with no second lookup. |
| H9 | **Concurrency (C4).** A separate `TunnelConcurrency` instance on `AppState` (`public_connect_concurrency`) keyed by `<entry-id>\n<sub>`, cap `MAX_PUBLIC_CONNECTS_PER_PRINCIPAL = 32` (a named constant, not configurable). Permits are RAII (the existing `TunnelPermit` drop decrements); a key whose count reaches 0 is removed so the map cannot grow without bound. `sub` is the token's principal, so concurrent Jobs of one principal share the cap (documented). Exhausted: 503. |
| H10 | **Lifetime.** Reuse `copy_with_idle_timeout` and `tunnel_idle_timeout` (300 s true idle). An open tunnel survives its token's later expiry, as Tunnel does (T8). Connect timeout 10 s. |
| H11 | **Audit (C8).** Reuse `audit_tunnel` / `audit_tunnel_close` (same `emit` sink and escaping), with the requested host added to every public line, denials included: open line `kind=public principal=<sub|anonymous> entry=<id|unknown> host=<host:port> dest=<ip:port|-> decision=<allowed|denied> reason=<..>`, close line with sent/received bytes and duration. Exact format is fixed in the plan; Tunnel's lines are unchanged. |
| H12 | **Coordinator injection.** New coordinator variable `KUBECLAW_BROKER_PROXY_URL` (`http://<host>:<port>`; scheme http, a host, an explicit port, no userinfo, path empty or `/`, no query; otherwise a startup error). Unset = no injection. `deploy/base` sets `http://broker.kubeclaw.svc.cluster.local:8443`. When set and at least one of the Job token's `creds` is a `Public` catalog entry, foreground and background tool Jobs get the env in H13. If the catalog has public entries and the variable is unset, the coordinator logs one WARN at startup. |
| H13 | **Token stays out of the Job object.** Env, appended in this order: `KUBECLAW_PROXY_TOKEN` from `secretKeyRef` (the Job's token Secret, key `token`), then `HTTPS_PROXY` and `https_proxy` = `http://kubeclaw:$(KUBECLAW_PROXY_TOKEN)@<host>:<port>` (Kubernetes dependent-variable expansion; the token var must precede). |
| H14 | **Reserved names (C6).** `KUBECLAW_PROXY_TOKEN`, `HTTPS_PROXY`, `https_proxy` are reserved only when injected: a catalog `base_url_envs` entry with one of these names is dropped from that Job's env (as HOME/TMPDIR), so each name appears once. No `NO_PROXY`: every in-cluster URL a tool uses is `http://` and so never proxied; a tool talking `https://` to an in-cluster name would be refused by the proxy (documented). |
| H15 | **Other holders.** Capabilities (delegation-minted broker tokens) and brokered channels with a public id may CONNECT the same way; only tool Jobs get the env injected. |
| H16 | **Accepted: opaque stream (C5).** The bound is on the dialled address chosen from the CONNECT host; the broker never sees the TLS stream, so it cannot stop SNI/Host domain fronting through a CDN inside an admitted host, and with `any_public` a tool may tunnel any protocol (not only TLS) to any listed port of any public host. Both are the operator's `hosts`/`ports` choice; docs recommend `hosts` over `any_public`. |
| H17 | **Ports.** The entry's `ports` (default `[443]`) bound CONNECT exactly as they bound path mode. |
| H18 | **Token echo (C7).** The proxy URL in the env can be echoed by a tool (verbose clients, env dumps) into its output and so into the model's context. No new authority (the token is already readable from the mounted file) and it expires with the Job; recorded as a risk note. |

## 4. Design

### 4.1 Broker (`crates/broker/src/connect.rs`, helpers in `public.rs`/`catalog.rs`/`proxy.rs`)

`connect::handle(state, req)`:
1. Authority -> `normalize_authority` (400 when absent or no port), unchanged.
2. `find_tunnel_entry` matches -> the existing Tunnel flow, unchanged.
3. Otherwise `public_connect(state, req, host, port)`:
   a. `connect_credential(headers) -> Option<String>`: H3. None -> 407 + `Proxy-Authenticate`, audit denied (anonymous, unknown).
   b. `keyring.verify(&token)` -> Err: 403, audit denied (anonymous, unknown).
   c. Host validation (H7) -> failure: 403, audit denied (sub, unknown).
   d. `public_candidates(catalog, &claims.creds, host, port) -> Vec<&CatalogEntry>` (H4); empty: 403, audit denied.
   e. One lookup `state.resolver.lookup(host, port)`; DNS failure: 403 reason `dns_failed`. For each candidate:
      `filter_dynamic_addrs(...)`; first non-empty wins. None: 403, reason `denied` (or `not_ipv4` when every answer was IPv6).
   f. Permit (H9) -> 503 when exhausted.
   g. `TcpStream::connect` with 10 s timeout -> 502 on failure, audit denied.
   h. 200, audit allowed, spawn the existing upgrade + `copy_with_idle_timeout` + close audit.

Responses are `plain_response(status)` as Tunnel's, plus the 407 header. `AppState` gains `public_connect_concurrency`.
Every `AppState` constructor (binary, test helpers) sets it.

### 4.2 Coordinator (`crates/coordinator/src/config.rs`, `jobs/k8s.rs`, `bin`)

- `Config.broker_proxy_url: Option<ProxyAuthority>` parsed from `KUBECLAW_BROKER_PROXY_URL` (H12), stored as `host:port`.
- Job spec construction (both foreground and background) appends H13's three env vars when `broker_proxy_url` is `Some` and
  the Job's token creds contain a `Public` entry of the catalog the Job was built with; names reserved per H14.
- Startup WARN per H12.
- `deploy/base` coordinator Deployment env gains `KUBECLAW_BROKER_PROXY_URL`.

### 4.3 Deploy

No NetworkPolicy change: tool Jobs already reach broker:8443; the broker's public egress NetworkPolicy (INSTALL section 8,
`broker-egress-public`) already admits what public path mode needs and CONNECT dials the same addresses and ports.
The e2e overlay's catalog keeps `public-probe` / `public-open`.

## 5. Errors

| Case | Status | Audit |
|---|---|---|
| no authority / no port | 400 | none (unchanged) |
| Tunnel-matching authority, any outcome | unchanged | unchanged Tunnel lines |
| no credential | 407 + `Proxy-Authenticate: Basic realm="kubeclaw"` | denied, anonymous, unknown |
| invalid / expired / wrong-typ token (incl. a tunnel token) | 403 | denied, anonymous, unknown |
| invalid DNS name; an IP literal when no tcp entry in creds admits it (T14: `not_admitted`, `kind=tcp`) | 403 | denied, sub |
| no public entry in creds admits host:port | 403 | denied, sub |
| DNS failure | 403 | denied, reason dns_failed |
| every candidate's filter empty | 403 | denied, reason denied / not_ipv4 |
| cap reached | 503 | denied |
| dial failure / timeout | 502 | denied |

## 6. Security

- Same authority as path mode (H2), same host/port bound, same SSRF filter and pinned dial, per entry (H4, H8).
- Tunnel isolation (T19) unchanged in both directions.
- Opaque stream accepted (H16). Exfiltration bound is the entry's `hosts`, as for path mode.
- Token never in the Job object (H13); token echo risk (H18).
- `Proxy-Authorization` is still stripped on every forwarded path-mode request.
- Unauthenticated callers get 407 for every non-Tunnel authority: no catalog information leaks.

## 7. Testing

**Unit (broker):** `connect_credential` (x-kubeclaw-token wins; Basic with any username; Bearer, bad base64, non-UTF-8, no colon
-> None); `public_candidates` (catalog order, creds filter, globs, `any_public`, port not listed, Tunnel/Host/Range ignored);
the shadowing case of H4 (an `any_public` entry without allow list before a `hosts` entry with a private /32: the second is
used); address pick (deny-list, allow list, IPv6-only); the concurrency map removes zeroed keys.
**Unit (coordinator):** config parse (valid, missing port, https scheme, userinfo, path, query, unset); Job spec env present
only with a public cred AND the variable set, in order (token var first, `secretKeyRef` name/key), both foreground and
background, reserved-name drop; existing assertions about `secretKeyRef` absence updated deliberately.
**Integration (`crates/broker/tests/public_connect.rs`):** the `public_egress.rs` technique: a real TLS upstream whose certificate
is issued by a throwaway CA for `*.pub.test`-style names, DNS faked with `HostMapResolver` (names resolve to this host's
non-loopback address, which an entry opens as a /32 when it is private/shared space), the real `broker_service` dispatch.
Cases: CONNECT with Basic
-> 200 and a TLS round trip; with `x-kubeclaw-token`; 407 without credential (and the header); 403 for host outside `hosts`,
a token not naming the entry, a tunnel token, an IP literal (admitted only by a tcp entry, T14); Tunnel entries unchanged (401 without token); the H4 fallback;
per-principal cap 503; audit open/close lines. A real client: `reqwest` with `Proxy::https("http://k:<token>@<broker>")` and
the upstream's CA proves standard Basic preemption works end to end.
**E2E (`e2e/tests/https_proxy.rs`):** (1) a stock `curlimages/curl` probe Job (raw manifest, as `public_egress.rs`) mounting the
`dynamic-ca` Secret, `HTTPS_PROXY=http://k:<token>@broker:8443`, `curl --cacert` to `https://api.acme.test:8443/get` (200, body
from go-httpbin) and to a host outside `public-probe`'s `hosts` (refused, curl exit 56 / CONNECT 403); audit lines asserted.
(2) A coordinator-launched tool Job: a reference tool vehicle (`tool-http-get` or the nearest) gains an optional `ca_pem` argument
(vehicle-only) and uses its HTTP client's default env-proxy support; the tool manifest names `public-probe`; the test asserts the
fetch succeeded through the proxy (the broker's public CONNECT audit line for the tool's principal) and that the Job object holds
no token (`kubectl get job -o json` contains `secretKeyRef`, not the token text).
**Docs pins:** `e2e/tests/docs_https_proxy.rs`, section-scoped, as `docs_tool_scratch.rs`.

## 8. Docs

- `docs/tool-author-guide.md`: proxy env (names, when present), which clients work (curl, git, pip, Go, Python, Node with an
  env-proxy agent), https only, the tool trusts public CAs itself, 403/407 meanings, in-cluster https is refused, token echo caution.
- `docs/INSTALL.md`: `KUBECLAW_BROKER_PROXY_URL`, the startup WARN, the H16 accepted risks, per-principal cap.
- `docs/capability-author-guide.md`: a capability holding a broker token naming a public entry can use CONNECT with Basic auth.
- `CHANGELOG.md` `[0.1.0]`: one entry. `docs/PROJECT-STATE.md`: an un-numbered note "merged to `v2`"
  (changed to "merged to `v2`" at merge) with the accepted risks.

## 9. Open questions

None.
